//! Enhanced produce request handler with integrated Tantivy indexing.
//! 
//! This module provides a complete Kafka-compatible produce API handler that:
//! - Supports all acknowledgment modes (acks=0, 1, -1/all)
//! - Handles idempotent and transactional producers
//! - Integrates with real-time search indexing
//! - Manages segment writing to object storage
//! - Provides compression support
//! - Ensures high-throughput message ingestion

use crate::storage::StorageConfig;
use crate::fetch_handler::FetchHandler;
use crate::cluster_catalog::ClusterCatalog;
use chronik_common::{Result, Error};
use chronik_monitoring::MetricsRecorder;
use chronik_protocol::{
    ProduceRequest, ProduceResponse, ProduceResponseTopic, ProduceResponsePartition,
    kafka_protocol::ErrorCode,
};
use chronik_storage::kafka_records::{
    KafkaRecordBatch, TimestampType,
};
use chronik_search::hot_text_index::HotTextIndex;
use chronik_columnar::hot_vector_batcher::{MicroBatcherHandle, PendingEmbed};
use chronik_storage::{
    SegmentWriter,
    object_store::storage::ObjectStore,
};
use chronik_common::metadata::traits::MetadataStore;
use chronik_wal::WalManager;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, Mutex};
use tokio::time::timeout;
use tracing::{debug, error, info, warn, trace, instrument};
use bytes::Bytes;
use futures::stream::{self, StreamExt};
use dashmap::DashMap;


/// v2.2.9: Async pipelined connection for leader forwarding (eliminates 168x slowdown)
use crate::pipelined_connection::PipelinedConnectionPool;

/// `client_id` on produce requests one broker forwards to the partition leader
/// for a client. The receiving broker uses it to refuse to forward the write a
/// second time.
pub const FORWARD_CLIENT_ID: &str = "chronik-forward";

/// Maximum segment size before rotation (256MB)
const MAX_SEGMENT_SIZE: u64 = 256 * 1024 * 1024;

/// Maximum time before segment rotation (30 seconds - reasonable interval)
/// We flush after each produce for immediate availability, rotation is for segment management
const MAX_SEGMENT_AGE: Duration = Duration::from_secs(30);

/// Timeout for replication acknowledgments
const REPLICATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for the produce handler
#[derive(Debug, Clone)]
pub struct ProduceHandlerConfig {
    /// Node ID
    pub node_id: i32,
    /// Storage configuration
    pub storage_config: StorageConfig,
    /// Enable idempotent producer support
    pub enable_idempotence: bool,
    /// Request timeout
    pub request_timeout_ms: u64,
    /// Buffer memory limit
    pub buffer_memory: usize,
    /// Enable automatic topic creation
    pub auto_create_topics_enable: bool,
    /// Default number of partitions for auto-created topics
    pub num_partitions: u32,
    /// Default replication factor for auto-created topics
    pub default_replication_factor: u32,
    /// RP-1.3: ACKs required before an `acks=all` produce is acknowledged,
    /// counting the leader's own.
    ///
    /// Waiting for *every* assigned replica (the previous behaviour) means one
    /// slow or dead follower blocks all writes to the partition until the
    /// replication timeout expires, even at RF=3 / minISR=2 where the write is
    /// perfectly durable without it. Kafka waits for the in-sync set and fails
    /// only when it falls below `min.insync.replicas`.
    pub min_insync_replicas: usize,
    /// Flush profile (sizes `buffer_memory`; reported in logs and metrics)
    pub flush_profile: ProduceFlushProfile,
}

impl Default for ProduceHandlerConfig {
    fn default() -> Self {
        let profile = ProduceFlushProfile::auto_select();
        info!("ProduceHandler using flush profile: {} (min_batches={}, linger_ms={}, buffer_memory={}MB)",
              profile.name(), profile.min_batches(), profile.linger_ms(), profile.buffer_memory() / (1024 * 1024));

        Self {
            node_id: 0,
            storage_config: StorageConfig::default(),
            enable_idempotence: true,
            request_timeout_ms: 120000,  // 120 seconds (increased from 30s to handle slow topic auto-creation)
            buffer_memory: profile.buffer_memory(),
            auto_create_topics_enable: true,
            num_partitions: 3,
            default_replication_factor: 1,
            min_insync_replicas: 1, // single-node default: the leader alone suffices
            flush_profile: profile,
        }
    }
}

/// ProduceHandler flush performance profiles
///
/// Selected with `CHRONIK_PRODUCE_PROFILE`; sets the produce buffer memory limit
/// (`buffer_memory`). Similar to WAL profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[derive(Default)]
pub enum ProduceFlushProfile {
    /// Low-latency profile: Minimal buffering, instant visibility
    /// Use case: Real-time analytics, instant messaging, live dashboards
    /// Performance: 37K msg/s, 6.84ms p99 latency (with LOW WAL profile)
    #[default]
    LowLatency,

    /// Balanced profile: Good balance of throughput and latency
    /// Use case: General-purpose streaming, typical microservices
    /// Performance: 32K msg/s, 6.57ms p99 latency (with LOW WAL profile)
    Balanced,

    /// High-throughput profile: Large batches, higher latency
    /// Use case: Bulk data pipelines, ETL, batch processing
    /// Performance: 30K msg/s, 7.11ms p99 latency (with LOW WAL profile)
    HighThroughput,

    /// Extreme profile: Very large batches (200ms linger)
    /// Use case: Bulk ingestion, data migrations, performance testing
    /// Performance: 30K msg/s, 7.17ms p99 latency (with LOW WAL profile)
    Extreme,
}


impl ProduceFlushProfile {
    /// Auto-select profile based on environment variable or default to LowLatency
    pub fn auto_select() -> Self {
        if let Ok(profile) = std::env::var("CHRONIK_PRODUCE_PROFILE") {
            match profile.to_lowercase().as_str() {
                "low" | "low-latency" | "realtime" => Self::LowLatency,
                "balanced" | "medium" => Self::Balanced,
                "high" | "high-throughput" | "bulk" => Self::HighThroughput,
                "extreme" | "max" | "ultra" => Self::Extreme,
                _ => {
                    warn!("Unknown CHRONIK_PRODUCE_PROFILE '{}', using LowLatency (default)", profile);
                    Self::LowLatency
                }
            }
        } else {
            Self::LowLatency
        }
    }

    /// Get minimum batches before flush
    pub fn min_batches(&self) -> usize {
        match self {
            Self::LowLatency => 1,      // Flush immediately
            Self::Balanced => 10,        // Wait for 10 batches
            Self::HighThroughput => 100, // Wait for 100 batches
            Self::Extreme => 500,        // Wait for 500 batches (push limits!)
        }
    }

    /// Get linger time (max time before forced flush)
    pub fn linger_ms(&self) -> u64 {
        match self {
            Self::LowLatency => 1,      // 1ms max wait
            Self::Balanced => 10,       // 10ms max wait
            Self::HighThroughput => 50, // 50ms max wait
            Self::Extreme => 200,       // 200ms max wait (bulk ingestion)
        }
    }

    /// Get buffer memory size
    pub fn buffer_memory(&self) -> usize {
        match self {
            Self::LowLatency => 16 * 1024 * 1024,  // 16MB
            Self::Balanced => 32 * 1024 * 1024,     // 32MB
            Self::HighThroughput => 128 * 1024 * 1024, // 128MB
            Self::Extreme => 512 * 1024 * 1024,     // 512MB (extreme batching)
        }
    }

    /// Get profile name for logging
    pub fn name(&self) -> &'static str {
        match self {
            Self::LowLatency => "LowLatency",
            Self::Balanced => "Balanced",
            Self::HighThroughput => "HighThroughput",
            Self::Extreme => "Extreme",
        }
    }
}

/// How `validate_producer_sequence` treats a batch that is next in sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SequenceCheck {
    /// Wait (bounded) for earlier in-flight batches; record nothing.
    WaitForTurn,
    /// Record the sequence now; never wait — the caller holds the append lock.
    AdvanceNow,
}

/// Sequenced batches currently inside `produce_to_partition`, keyed by
/// (producer id, topic, partition), each entry a base sequence.
///
/// The connection handler runs a producer's pipelined requests concurrently,
/// so batch N+1 can reach the sequence check while batch N is still being
/// processed. N is usually a few milliseconds behind, but not always: the
/// first write to a new partition builds its state (segment writer, a
/// metadata-WAL fsync), and on a busy disk that took over two seconds on the
/// Dells. A fixed wait then rejected N+1..N+4 as out of order — measured, 77
/// of 15,000 idempotent acks=all records failed on a fresh topic, on v2.16.11
/// as well. With this registry the check keeps waiting exactly as long as an
/// earlier batch of the same producer is known to be in progress.
type InFlightSequences = Arc<DashMap<(i64, String, i32), Vec<i32>>>;

/// Sequenced batches whose sequence is recorded (phase 2 of the produce path)
/// and whose request has not finished, keyed like [`InFlightSequences`], each
/// entry `(base sequence, last sequence)`.
///
/// A producer whose request timed out resends it, often on a new connection,
/// while the original is still being written. The sequence is recorded before
/// the write, so the resend is a "duplicate" of records that may not be in
/// the log yet. Clients treat DUPLICATE_SEQUENCE_NUMBER as success; answering
/// it at once acknowledged records that were not written, let alone
/// replicated. Measured on Thunderbird right after a roll: an `acks=all`
/// smoke test was acknowledged and closed, and ListOffsets reported 178 of
/// its 3,000 records. A duplicate therefore waits here until its original's
/// request is over: written (then it is answered as a duplicate, once
/// replicated for `acks=all`), or failed before reaching the log (then the
/// sequence was rolled back, see [`CommittingGuard`], and it is written).
type CommittingSequences = Arc<DashMap<(i64, String, i32), Vec<(i32, i32)>>>;

/// One batch in [`CommittingSequences`], from the moment its sequence is
/// recorded until its request ends. If the batch never reached the WAL queue
/// the sequence goes back to what it was (when nothing advanced it since), so
/// the producer's resend is written instead of answered as a duplicate of
/// records that do not exist. Once queued its place in the log is fixed and
/// nothing is undone.
struct CommittingGuard {
    map: CommittingSequences,
    producers: Arc<RwLock<HashMap<i64, ProducerInfo>>>,
    key: (i64, String, i32),
    base: i32,
    last: i32,
    previous: Option<i32>,
    enqueued: bool,
}

impl CommittingGuard {
    fn register(
        map: &CommittingSequences,
        producers: &Arc<RwLock<HashMap<i64, ProducerInfo>>>,
        key: (i64, String, i32),
        advance: SequenceAdvance,
    ) -> Self {
        map.entry(key.clone()).or_default().push((advance.base, advance.last));
        Self {
            map: Arc::clone(map),
            producers: Arc::clone(producers),
            key,
            base: advance.base,
            last: advance.last,
            previous: advance.previous,
            enqueued: false,
        }
    }

    fn unregister(map: &CommittingSequences, key: &(i64, String, i32), base: i32) {
        if let dashmap::mapref::entry::Entry::Occupied(mut e) = map.entry(key.clone()) {
            if let Some(i) = e.get().iter().position(|(b, _)| *b == base) {
                e.get_mut().swap_remove(i);
            }
            if e.get().is_empty() {
                e.remove();
            }
        }
    }

    /// Undo the recorded sequence if it is still this batch's.
    fn roll_back(producers: &mut HashMap<i64, ProducerInfo>, key: &(i64, String, i32), last: i32, previous: Option<i32>) {
        let Some(info) = producers.get_mut(&key.0) else { return };
        let k = (key.1.clone(), key.2);
        if info.sequence_numbers.get(&k) == Some(&last) {
            match previous {
                Some(p) => info.sequence_numbers.insert(k, p),
                None => info.sequence_numbers.remove(&k),
            };
        }
    }
}

impl Drop for CommittingGuard {
    fn drop(&mut self) {
        if self.enqueued {
            Self::unregister(&self.map, &self.key, self.base);
            return;
        }
        // Roll back BEFORE unregistering: a waiting duplicate that wakes must
        // see the sequence it may now take.
        if let Ok(mut producers) = self.producers.try_write() {
            Self::roll_back(&mut producers, &self.key, self.last, self.previous);
            drop(producers);
            Self::unregister(&self.map, &self.key, self.base);
            return;
        }
        let (map, producers, key, base, last, previous) =
            (Arc::clone(&self.map), Arc::clone(&self.producers), self.key.clone(), self.base, self.last, self.previous);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    Self::roll_back(&mut *producers.write().await, &key, last, previous);
                    Self::unregister(&map, &key, base);
                });
            }
            // No runtime (shutdown): nobody is waiting any more.
            Err(_) => Self::unregister(&map, &key, base),
        }
    }
}

/// What phase 2 of the sequence check recorded: the batch's sequences and the
/// value they replaced.
#[derive(Debug, Clone, Copy)]
struct SequenceAdvance {
    base: i32,
    last: i32,
    previous: Option<i32>,
}

/// Records of a throttled topic admitted into the hot index's budget
/// (`ProduceHandler::wait_for_search_headroom`); released when the batch is
/// done, by which time its records are counted as queued (or were not written).
struct SearchReservation {
    hot: Arc<HotTextIndex>,
    topic: String,
    partition: i32,
    n: usize,
}

impl Drop for SearchReservation {
    fn drop(&mut self) {
        self.hot.release(&self.topic, self.partition, self.n);
    }
}

/// Records in a produce request's record set, from the v2 batch headers
/// (`recordsCount` at byte 57 of each batch), without decoding the records.
/// A batch in an older format, or a truncated header, counts as one record.
fn batch_record_count(records_data: &[u8]) -> usize {
    const BATCH_OVERHEAD: usize = 12; // baseOffset (8) + batchLength (4)
    const MAGIC_AT: usize = 16;
    const COUNT_AT: usize = 57;
    let mut pos = 0;
    let mut total = 0usize;
    while pos + BATCH_OVERHEAD <= records_data.len() {
        let len_bytes: [u8; 4] = records_data[pos + 8..pos + 12].try_into().unwrap();
        let batch_len = i32::from_be_bytes(len_bytes).max(0) as usize;
        let count = if records_data.get(pos + MAGIC_AT) == Some(&2) && pos + COUNT_AT + 4 <= records_data.len() {
            let c: [u8; 4] = records_data[pos + COUNT_AT..pos + COUNT_AT + 4].try_into().unwrap();
            i32::from_be_bytes(c).max(1) as usize
        } else {
            1
        };
        total += count;
        pos += BATCH_OVERHEAD + batch_len;
    }
    total.max(1)
}

/// Registration of one batch in [`InFlightSequences`]; removed on drop, so
/// every exit path — success, error, early return — unregisters it.
struct InFlightGuard {
    map: InFlightSequences,
    key: (i64, String, i32),
    sequence: i32,
}

impl InFlightGuard {
    /// Register `records` if it is a sequenced (idempotent, non-control) v2
    /// batch. Reads the fixed header fields directly so it can run before
    /// anything else in the produce path.
    fn register(map: &InFlightSequences, topic: &str, partition: i32, records: &[u8]) -> Option<Self> {
        if records.len() < 61 || records[16] != 2 {
            return None;
        }
        let attributes = i16::from_be_bytes([records[21], records[22]]);
        let producer_id = i64::from_be_bytes(records[43..51].try_into().ok()?);
        let sequence = i32::from_be_bytes(records[53..57].try_into().ok()?);
        if producer_id < 0 || attributes & 0x20 != 0 {
            return None;
        }
        let key = (producer_id, topic.to_string(), partition);
        map.entry(key.clone()).or_default().push(sequence);
        Some(Self { map: Arc::clone(map), key, sequence })
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let dashmap::mapref::entry::Entry::Occupied(mut e) = self.map.entry(self.key.clone()) {
            if let Some(i) = e.get().iter().position(|s| *s == self.sequence) {
                e.get_mut().swap_remove(i);
            }
            if e.get().is_empty() {
                e.remove();
            }
        }
    }
}

/// How many offsets at the end of each partition's WAL a boot (or a
/// truncation) replays to rebuild the state derived from the log: open
/// transactions and producer sequences. `CHRONIK_TXN_INDEX_REBUILD_WINDOW`,
/// default 1,000,000.
pub(crate) fn log_state_rebuild_window() -> usize {
    std::env::var("CHRONIK_TXN_INDEX_REBUILD_WINDOW")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1_000_000)
}

/// The producer fields of a batch in the log: who wrote it, under which
/// epoch, and the sequences it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogProducerBatch {
    pub producer_id: i64,
    pub producer_epoch: i16,
    pub base_sequence: i32,
    pub record_count: i32,
    pub is_control: bool,
}

impl LogProducerBatch {
    /// Data batches of an idempotent or transactional producer. Control
    /// batches (transaction markers) are outside the sequence space.
    fn is_sequenced(&self) -> bool {
        self.producer_id >= 0 && self.base_sequence >= 0 && self.record_count > 0 && !self.is_control
    }

    fn last_sequence(&self) -> i32 {
        self.base_sequence.wrapping_add(self.record_count - 1)
    }

    /// From the header of a Kafka record batch (producer id at byte 43,
    /// epoch 51, base sequence 53, record count 57; attributes 21).
    pub fn from_kafka_batch(data: &[u8]) -> Option<Self> {
        if data.len() < 61 {
            return None;
        }
        let i64_at = |o: usize| i64::from_be_bytes(data[o..o + 8].try_into().unwrap());
        let i32_at = |o: usize| i32::from_be_bytes(data[o..o + 4].try_into().unwrap());
        let attributes = i16::from_be_bytes([data[21], data[22]]);
        Some(Self {
            producer_id: i64_at(43),
            producer_epoch: i16::from_be_bytes([data[51], data[52]]),
            base_sequence: i32_at(53),
            record_count: i32_at(57),
            is_control: attributes & 0x20 != 0,
        })
    }

    pub fn from_wal_record(record: &chronik_wal::record::WalRecord) -> Option<Self> {
        let chronik_wal::record::WalRecord::V2 { flags, canonical_data, .. } = record;
        if flags & chronik_wal::WAL_FLAG_KAFKA_BATCH != 0 {
            return Self::from_kafka_batch(canonical_data);
        }
        let c = chronik_storage::CanonicalRecord::from_wal_payload(*flags, canonical_data).ok()?;
        Some(Self {
            producer_id: c.producer_id,
            producer_epoch: c.producer_epoch,
            base_sequence: c.base_sequence,
            record_count: c.records.len() as i32,
            is_control: c.is_control,
        })
    }
}

/// Producer information for idempotence tracking
#[derive(Debug, Clone)]
struct ProducerInfo {
    producer_epoch: i16,
    sequence_numbers: HashMap<(String, i32), i32>,
    transactional_id: Option<String>,
    last_activity: Instant,
}

/// Partition state for tracking offsets and segments
pub(crate) struct PartitionState {
    /// Next offset to assign
    next_offset: AtomicU64,
    /// High watermark (replicated offset)
    pub(crate) high_watermark: AtomicU64,
    /// Log start offset
    log_start_offset: AtomicU64,
    /// Current segment writer
    current_writer: Arc<Mutex<SegmentWriter>>,
    /// Segment creation time (millis since start)
    segment_created: AtomicU64,
    /// Start time for calculating relative times
    start_time: Instant,
    /// Current segment size
    segment_size: AtomicU64,
    /// Held from offset reservation until the batch is in the WAL queue, so
    /// the log holds batches in offset order. See `produce_to_partition`.
    append_lock: Mutex<()>,
}

impl PartitionState {
    /// Raise the high watermark, and the log end along with it.
    ///
    /// The two are separate atomics but not separate facts: a partition cannot
    /// have acknowledged records past the end of its own log, so the log end is
    /// always at least the watermark.
    ///
    /// They used to be coupled the other way — through a single "is the
    /// watermark increasing?" guard, with the log end updated only inside it.
    /// Once any other path raised the watermark, every later call took the
    /// `else` branch and the log end could never catch up. Captured from a
    /// failing run:
    ///
    /// ```text
    /// Created partition state for t-0 with watermark 79
    /// WM_SKIP t-0: 100 <= 100 (current), log end stays 79
    /// ```
    ///
    /// That replica held 100 replicated records and reported a log end of 79.
    /// Elected, it assigned offsets from 79 and overwrote 21 records it already
    /// had; the returning ex-leader was told its epoch ended at 79 and truncated
    /// committed data to match. Raising both, independently and monotonically,
    /// is what makes that unrepresentable.
    pub(crate) fn raise_watermark(&self, watermark: u64) {
        self.high_watermark.fetch_max(watermark, Ordering::SeqCst);
        self.next_offset.fetch_max(watermark, Ordering::SeqCst);
    }
}

/// Record to be produced
#[derive(Debug, Clone)]
struct ProduceRecord {
    offset: i64,
    timestamp: i64,
    key: Option<Vec<u8>>,
    value: Vec<u8>,
}

/// What the hot vector path embeds of a topic's records: the same as the
/// indexer, from the topic's resolved vector config (topic settings over the
/// server's `CHRONIK_EMBEDDING_*`).
struct HotVectorTopic {
    /// `vector.field`: `value`, `key` or a `$.json.path`.
    field: String,
    /// The topic's provider and model (`chronik_embeddings::shared_provider`).
    embedder: Arc<dyn chronik_embeddings::EmbeddingProvider>,
}

impl HotVectorTopic {
    /// None when the topic's vector config does not parse or names a provider
    /// that cannot be built; the indexer logs why when it gets there.
    fn of(topic: &str, config: &std::collections::HashMap<String, String>) -> Option<Self> {
        let resolved = chronik_embeddings::VectorSearchConfig::from_topic_config(config)
            .map_err(|e| debug!(topic, "hot vector path off: invalid vector config: {}", e))
            .ok()?;
        let embedder = chronik_embeddings::shared_provider(&resolved.embedding)
            .map_err(|e| debug!(topic, "hot vector path off: no embedding provider: {}", e))
            .ok()?;
        Some(Self { field: resolved.field, embedder })
    }
}

/// Produce handler metrics
#[derive(Debug, Default)]
pub struct ProduceMetrics {
    pub records_produced: AtomicU64,
    pub bytes_produced: AtomicU64,
    pub produce_errors: AtomicU64,
    pub duplicate_records: AtomicU64,
    pub segments_created: AtomicU64,
    // Topic auto-creation metrics
    pub topics_auto_created: AtomicU64,
    pub topic_creation_errors: AtomicU64,
    pub topic_creation_invalid_names: AtomicU64,
    pub topic_creation_concurrent_attempts: AtomicU64,
}

/// A partition's offsets as this node's durable state records them. See
/// `ProduceHandler::persisted_offsets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PersistedOffsets {
    /// What the metadata store says.
    recorded: i64,
    /// One past the highest offset in this node's archive.
    archived: i64,
    log_start_offset: i64,
}

impl PersistedOffsets {
    fn high_watermark(&self) -> i64 {
        self.recorded.max(self.archived)
    }
}

/// Enhanced produce request handler
/// An in-flight topic creation other requests for the same topic wait on.
type PendingTopicCreation = Arc<Mutex<Option<chronik_common::metadata::TopicMetadata>>>;

/// A cached `held_log_start` answer and when it was read.
type HeldStart = (Option<i64>, Instant);

pub struct ProduceHandler {
    config: ProduceHandlerConfig,
    storage: Arc<dyn ObjectStore>,
    metadata_store: Arc<dyn MetadataStore>,
    /// EOS layer 6: per-partition transaction index (LSO + aborted list for read_committed).
    transaction_index: Arc<crate::transaction_index::TransactionIndex>,
    // PERFORMANCE (v2.2.7 - P2): Use DashMap instead of RwLock<HashMap> for lock-free partition access
    // This eliminates lock contention with 128 concurrent producers (10-15% throughput gain)
    pub(crate) partition_states: Arc<DashMap<(String, i32), Arc<PartitionState>>>,
    /// One past the highest archived offset per partition, and when it was
    /// read. See `archived_high_watermark`.
    archived_hwm_cache: Arc<DashMap<(String, i32), (i64, Instant)>>,
    /// The lowest offset held on disk per partition, and when it was read.
    /// See `held_log_start`.
    held_start_cache: Arc<DashMap<(String, i32), HeldStart>>,
    /// The Tantivy archive catalogue, attached once the WAL indexer exists, so
    /// `held_log_start` counts archives fetch can fall back to.
    archive_index: Arc<std::sync::OnceLock<Arc<chronik_storage::SegmentIndex>>>,
    /// With a remote object store: offsets are assigned only below a reserve
    /// stored there first (`offset_reserve`), so a restore never hands one
    /// out twice. Attached once disaster-recovery uploads start.
    offset_reserve: Arc<std::sync::OnceLock<Arc<crate::offset_reserve::OffsetReserve>>>,
    /// Deleted topics this node is still purging: a partition of a topic
    /// created again under the name is not written or read before (see
    /// `topic_purges`). Attached with the deletion cleanup.
    topic_purges: Arc<std::sync::OnceLock<Arc<crate::topic_purges::TopicPurges>>>,
    producer_info: Arc<RwLock<HashMap<i64, ProducerInfo>>>,
    /// See [`InFlightSequences`].
    in_flight_sequences: InFlightSequences,
    /// See [`CommittingSequences`].
    committing_sequences: CommittingSequences,
    metrics: Arc<ProduceMetrics>,
    running: Arc<AtomicBool>,
    /// Bytes of batches being handled at once (`buffer_memory`); see
    /// [`crate::produce_memory`].
    memory: Arc<crate::produce_memory::ProduceMemory>,
    fetch_handler: Option<Arc<FetchHandler>>,

    /// Shared with `FetchHandler`: the wake-up handles a parked long poll
    /// registers on, so an append is announced rather than discovered on a timer.
    ///
    /// Deliberately NOT reached through `fetch_handler` above. That field is
    /// `None` in every production build — `set_fetch_handler` and
    /// `new_with_fetch_handler` are only ever called from tests — so anything
    /// routed through it silently does nothing on a real broker, which is
    /// exactly what happened on the first attempt at this (RP-9).
    append_notify: Arc<dashmap::DashMap<(String, i32), Arc<tokio::sync::Notify>>>,
    /// Track in-flight topic creation requests to prevent duplicates
    topic_creation_cache: Arc<RwLock<HashMap<String, PendingTopicCreation>>>,
    /// WAL manager for inline durability writes (v1.3.47+)
    /// Uses Arc<WalManager> directly - no RwLock needed since WalManager uses DashMap internally
    wal_manager: Option<Arc<WalManager>>,
    /// Raft cluster for metadata coordination (v2.2.7 Phase 3)
    /// CRITICAL: Option<Arc<>> NOT Arc<RwLock<>> to avoid hot path locks!
    /// Used to query partition replicas and ISR for replication decisions
    raft_cluster: Option<Arc<ClusterCatalog>>,
    /// WAL replication manager for PostgreSQL-style streaming (v2.2.0+)
    /// CRITICAL: Option<Arc<>> NOT Arc<RwLock<>> to avoid hot path locks!
    /// Fire-and-forget async replication, never blocks produce path
    /// ISR ACK tracker for acks=-1 quorum support (v2.2.7 Phase 4)
    /// Tracks pending acks=-1 requests and notifies when ISR quorum reached
    isr_ack_tracker: Option<Arc<crate::isr_ack_tracker::IsrAckTracker>>,
    /// RP-3: this node's view of each partition's leadership history, built
    /// from the epochs stamped on the batches it appends.
    leader_epochs: Arc<crate::replication::leader_epoch::LeaderEpochStore>,
    /// Leader elector for partition leader failover (v2.2.7 Phase 5)
    /// Used to record heartbeats when handling produce requests as leader
    /// Metadata event bus for high watermark replication (v2.2.7.2)
    /// Emits HighWatermarkUpdated events to replicate watermarks < 10ms via metadata WAL
    event_bus: Option<Arc<crate::metadata_events::MetadataEventBus>>,
    /// CRITICAL PERFORMANCE FIX #6 (v2.2.9): Async pipelined connection pool for leader forwarding
    /// Eliminates 168x performance degradation via async request pipelining (Kafka-style)
    /// OLD (v2.2.8 - synchronous): 2,197 msg/s @ 51ms p99 (head-of-line blocking)
    /// NEW (v2.2.9 - async pipelined): Expected 300,000+ msg/s @ <5ms p99 (100x+ improvement)
    pipelined_pool: Arc<PipelinedConnectionPool>,
    /// v2.2.16: Cache for topic searchability to avoid metadata store lookups on every produce
    /// Key: topic name, Value: (is_searchable, last_updated, config generation)
    /// An entry holds only while `topic_config_generation` is the one it was
    /// read in (a topic config change starts a new one), and at most 60 s.
    searchable_topic_cache: Arc<DashMap<String, (bool, std::time::Instant, u64)>>,
    /// Same shape, for `searchable.throttle.enabled`.
    search_throttle_cache: Arc<DashMap<String, (bool, std::time::Instant, u64)>>,
    /// Moves on every catalog change of a topic (`topic_configs_changed`), so
    /// the three caches above answer a config change at once. Up to v2.23.11
    /// they kept the old settings for up to 60 s after an AlterConfigs: a
    /// changed `vector.field` or model was embedded the old way meanwhile, and
    /// the indexer reused those vectors.
    topic_config_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Same shape as `searchable_topic_cache`, for the hot-vector check.
    /// Key: topic name, Value: (what the hot path embeds of the topic, None
    /// when nothing; last_updated). Without it, `hot_vector_topic` hit the
    /// metadata store on EVERY produce — a full `TopicMetadata` fetch and
    /// clone per batch, on the hot path, to answer a question whose answer
    /// changes about never.
    vector_topic_cache: Arc<DashMap<String, (Option<Arc<HotVectorTopic>>, std::time::Instant, u64)>>,
    /// Hot path NRT search — in-memory Tantivy shadowing the WAL tail.
    /// Fire-and-forget from the produce path; never blocks acks.
    /// See `docs/ROADMAP_HOT_PATH.md` (HP-1.2).
    hot_text_index: Option<Arc<HotTextIndex>>,
    /// The way to the hot text and hot vector indexes: they are shown what
    /// a `read_committed` consumer is given (`committed_gate`).
    hot_shadows: Arc<crate::committed_gate::HotShadows>,
    /// Hot path NRT vector search — micro-batcher feeds the hot vector index.
    /// Fire-and-forget enqueue; embedder runs off the produce thread.
    /// See `docs/ROADMAP_HOT_PATH.md` (HP-2.3).
    ///
    /// The outer `Arc<OnceLock<...>>` is shared with main.rs — the builder
    /// creates the lock, main.rs initializes it once the embedder has been
    /// constructed from env vars. Reads are lock-free.
    hot_vector_batcher: Option<Arc<std::sync::OnceLock<MicroBatcherHandle>>>,
    /// v2.7.1: Debounced metadata watermark flusher.
    ///
    /// Replaces the fire-and-forget `tokio::spawn` that was called on every
    /// produce that advanced a partition watermark. Under 10 concurrent
    /// producers × 4 topics × 3 partitions the old spawn rate (~500/sec)
    /// saturated the main runtime and caused acks=1 clients to time out —
    /// see `watermark_flusher.rs` module docs for the full failure chain.
    ///
    /// The flusher coalesces many notes for the same (topic, partition) into
    /// a single metadata-store write, at a rate governed by `CHRONIK_WATERMARK_FLUSH_MS`
    /// (default 100ms). Watermarks are monotonic so intermediate values are
    /// safe to drop.
    watermark_flusher: crate::watermark_flusher::WatermarkFlusher,
}

/// Map a failed produce to the error code the client will see.
///
/// The catch-all arm MUST NOT be `ErrorCode::None`. It was, and that meant every
/// failure outside the four transactional cases below — memory-limit rejection,
/// WAL write error, storage I/O error — came back to the producer as SUCCESS.
/// The records were not stored and the client was told they were durable, which
/// is silent data loss in the one code path that must never lie about it. It was
/// caught with a leaking build on dell-32 (2026-08-15): the broker logged 228,825
/// "Memory limit exceeded" rejections while the producer reported
/// "Failed: 0 (0.00%)" and 50 MB reached the disk against a claimed 924,375
/// records.
///
/// `KafkaStorageError` is the standard "broker could not persist this" code and
/// is retriable, so a client backs off and resends rather than dropping the
/// batch — at-least-once instead of silently-never.
fn produce_error_code(e: &Error) -> i16 {
    match e {
        Error::DuplicateSequenceNumber(_) => ErrorCode::DuplicateSequenceNumber.code(),
        Error::InvalidProducerEpoch(_) => ErrorCode::InvalidProducerEpoch.code(),
        Error::OutOfOrderSequenceNumber(_) => ErrorCode::OutOfOrderSequenceNumber.code(),
        Error::InvalidTransactionState(_) => ErrorCode::InvalidTxnState.code(),
        _ => ErrorCode::KafkaStorageError.code(),
    }
}

impl ProduceHandler {
    /// For `acks=all`: how many replicas, the leader included, must hold a
    /// batch before it is acknowledged, or `None` when the leader's published
    /// in-sync set is already smaller than that.
    ///
    /// `None` is Kafka's NOT_ENOUGH_REPLICAS, refused before anything is
    /// written. The size is `min_insync_replicas`, clamped to the replica count
    /// (RP-1.3: requiring every replica would let one slow follower block every
    /// write). An empty published set means "not measured yet" and imposes no
    /// check, the same reading failover gives it.
    ///
    /// The in-sync check only became meaningful once a follower that never
    /// fetches leaves the set; before that the set always looked full.
    async fn acks_all_quorum(&self, topic: &str, partition: i32) -> Option<usize> {
        let assignments = match self.metadata_store.get_partition_assignments(topic).await {
            Ok(assignments) => assignments,
            Err(e) => {
                warn!(
                    "⚠️  Failed to get partition assignments for {}-{}: {:?}, using quorum=1",
                    topic, partition, e
                );
                return Some(1);
            }
        };
        let Some(assignment) = assignments.iter().find(|a| a.partition == partition as u32) else {
            // Standalone partitions have no assignment; the leader alone is the quorum.
            warn!(
                "⚠️  No partition assignment found for {}-{} in metadata_store, using quorum=1",
                topic, partition
            );
            return Some(1);
        };

        let size = self
            .config
            .min_insync_replicas
            .clamp(1, assignment.replicas.len().max(1));

        if !assignment.isr.is_empty() && assignment.isr.len() < size {
            warn!(
                "acks=all refused for {}-{}: in-sync set {:?} is smaller than min_insync_replicas={} \
                 — NOT_ENOUGH_REPLICAS, nothing written",
                topic, partition, assignment.isr, size
            );
            return None;
        }
        Some(size)
    }

    /// Answer an `acks=all` retry of a batch the leader already holds.
    ///
    /// Clients treat DUPLICATE_SEQUENCE_NUMBER as success, so answering it
    /// straight away acknowledged the original write as replicated whether or
    /// not any follower had it. Measured: 10 records at `acks=all` reported
    /// delivered with no follower holding any of them, after the first attempt
    /// timed out with NOT_ENOUGH_REPLICAS and the retry hit this path.
    ///
    /// The original batch's offset is not tracked per sequence, but it is at or
    /// below the leader's own acknowledged position, so waiting for a quorum to
    /// reach that position covers it. It can wait for a little more than
    /// strictly needed (later batches too), never less. Kafka holds duplicate
    /// responses in the same purgatory as first writes for the same reason.
    async fn answer_duplicate_once_replicated(
        &self,
        topic: &str,
        partition: i32,
        message: String,
        quorum: Option<usize>,
    ) -> Result<ProduceResponsePartition> {
        let duplicate = Error::DuplicateSequenceNumber(message);
        let (Some(tracker), Some(quorum)) = (self.isr_ack_tracker.as_ref(), quorum) else {
            return Err(duplicate);
        };
        let Some(position) = tracker.replica_offset(topic, partition, self.config.node_id as u64)
        else {
            // The leader has acknowledged nothing for this partition since it
            // started, so the original was written by an earlier incarnation and
            // whatever replicated it then is not measurable now. Answering
            // NOT_ENOUGH_REPLICAS would make the producer retry forever.
            return Err(duplicate);
        };

        let (tx, rx) = tokio::sync::oneshot::channel();
        tracker.register_wait(topic.to_string(), partition, position, quorum, tx);

        match timeout(REPLICATION_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => Err(duplicate),
            _ => {
                warn!(
                    "acks=all duplicate for {}-{}: quorum of {} never reached offset {} — \
                     NOT_ENOUGH_REPLICAS instead of acknowledging",
                    topic, partition, quorum, position
                );
                Ok(ProduceResponsePartition {
                    index: partition,
                    error_code: chronik_protocol::produce_types::error_codes::NOT_ENOUGH_REPLICAS,
                    base_offset: -1,
                    log_append_time: -1,
                    log_start_offset: 0,
                })
            }
        }
    }

    /// `searchable.throttle.enabled` for `topic` (cached like
    /// `is_topic_searchable`).
    async fn is_topic_search_throttled(&self, topic: &str) -> bool {
        const CACHE_TTL_SECS: u64 = 60;
        let generation = self.topic_config_generation();
        if let Some(entry) = self.search_throttle_cache.get(topic) {
            let (throttled, at, read_in) = *entry;
            if read_in == generation && at.elapsed().as_secs() < CACHE_TTL_SECS {
                return throttled;
            }
        }
        match self.metadata_store.get_topic(topic).await {
            Ok(Some(meta)) => {
                let throttled = meta.config.is_searchable_throttle_enabled();
                self.search_throttle_cache.insert(topic.to_string(), (throttled, std::time::Instant::now(), generation));
                throttled
            }
            _ => false,
        }
    }

    /// For a topic with `searchable.throttle.enabled`: hold this batch, before
    /// it is written, until the partition's hot index has room for it.
    ///
    /// The hot index keeps every record no archive covers yet, up to its hard
    /// cap; past it the oldest of them become unsearchable until archived. A
    /// burst faster than archiving reaches it, so for these topics produce
    /// slows to the archive rate instead (the batch waits here, which holds
    /// the producer's in-flight requests). Room means the partition's pending
    /// records (held, on their way, and admitted by other requests) plus this
    /// batch's stay within 80% of the cap; the batch's records are reserved
    /// in the same step, released when the returned guard drops.
    ///
    /// Waits at most `CHRONIK_SEARCH_THROTTLE_MAX_WAIT_MS` (10 s) per batch,
    /// then writes, so a stalled indexer slows producers but never stops them;
    /// such writes count in `chronik_produce_search_throttle_timeouts_total`.
    async fn wait_for_search_headroom(&self, topic: &str, partition: i32, records_data: &[u8]) -> Option<SearchReservation> {
        let hot = self.hot_text_index.as_ref()?;
        if !self.is_topic_searchable(topic).await || !self.is_topic_search_throttled(topic).await {
            return None;
        }
        let n = batch_record_count(records_data);
        let limit = hot.hard_max_docs() / 10 * 8;
        let reservation = |hot: &Arc<HotTextIndex>| SearchReservation {
            hot: Arc::clone(hot),
            topic: topic.to_string(),
            partition,
            n,
        };
        if hot.try_reserve(topic, partition, n, limit) {
            return Some(reservation(hot));
        }
        let max_wait = std::time::Duration::from_millis(
            std::env::var("CHRONIK_SEARCH_THROTTLE_MAX_WAIT_MS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(10_000),
        );
        let started = std::time::Instant::now();
        chronik_storage::wal_indexer::request_indexing(topic, partition);
        let admitted = loop {
            if hot.try_reserve(topic, partition, n, limit) {
                break true;
            }
            if started.elapsed() >= max_wait {
                break false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        let waited = started.elapsed();
        debug!(topic, partition, waited_ms = waited.as_millis() as u64, admitted, "produce held for search headroom");
        MetricsRecorder::record_search_throttle(waited.as_millis() as u64, !admitted);
        admitted.then(|| reservation(hot))
    }

    /// v2.2.16: Check if a topic is searchable (with caching).
    /// Returns true if the topic has searchable: true in its config.
    /// Uses a 60-second TTL cache to avoid hitting metadata store on every produce.
    /// NOTE: Does NOT cache "topic not found" results to avoid race condition
    /// with auto-topic creation.
    async fn is_topic_searchable(&self, topic: &str) -> bool {
        const CACHE_TTL_SECS: u64 = 60;

        // Check cache first
        let generation = self.topic_config_generation();
        if let Some(entry) = self.searchable_topic_cache.get(topic) {
            let (is_searchable, last_updated, read_in) = *entry;
            if read_in == generation && last_updated.elapsed().as_secs() < CACHE_TTL_SECS {
                return is_searchable;
            }
        }

        // Cache miss or expired - query metadata store
        match self.metadata_store.get_topic(topic).await {
            Ok(Some(topic_meta)) => {
                let is_searchable = topic_meta.config.is_searchable();
                // Only cache when topic exists - avoids race with auto-create
                self.searchable_topic_cache.insert(
                    topic.to_string(),
                    (is_searchable, std::time::Instant::now(), generation)
                );
                is_searchable
            }
            Ok(None) => {
                // Topic doesn't exist yet - check CHRONIK_DEFAULT_SEARCHABLE
                // This handles the auto-create case where we haven't persisted yet
                // but the topic WILL be created with this default config.
                debug!("Topic {} not found in metadata, checking CHRONIK_DEFAULT_SEARCHABLE", topic);
                std::env::var("CHRONIK_DEFAULT_SEARCHABLE")
                    .map(|v| v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false)
                // Don't cache - next call may find the topic after auto-create
            }
            Err(e) => {
                debug!("Failed to check topic searchability for {}: {}", topic, e);
                false  // On error, assume not searchable (safe default)
            }
        }
    }

    /// Get high watermark for a partition (NEW architecture v1.3.39+)
    ///
    /// Returns the replicated offset (high watermark).
    /// This is the SOURCE OF TRUTH for FetchHandler - no need to query metadata store.
    ///
    /// CRITICAL FIX (v2.2.7): Return actual high_watermark, not next_offset!
    /// BUG: Was returning next_offset which is updated immediately on produce
    /// CORRECT: Return high_watermark which is updated after ISR acknowledgment
    /// This caused large batch consumption to stall - consumer saw next_offset
    /// but actual replicated data (high_watermark) lagged behind, causing 60s timeouts.
    pub async fn get_high_watermark(&self, topic: &str, partition: i32) -> Result<i64> {
        // Read and release the map guard before anything that may insert:
        // a DashMap `Ref` held across `get_or_create_partition_state` deadlocks.
        let cached = self
            .partition_states
            .get(&(topic.to_string(), partition))
            .map(|state| state.value().high_watermark.load(Ordering::SeqCst) as i64);
        match cached {
            Some(high_watermark) => Ok(high_watermark),
            // No state since boot: the partition may still hold records — in
            // the archive, once the indexer reclaimed its WAL. Saying 0 here
            // tells a follower its log is empty, and it re-fetches all of it.
            //
            // Local evidence only. The metadata store carries the LEADER's
            // watermark; a follower that holds nothing for this partition and
            // took that as its own log end would skip every record below it.
            None => Ok(self.archived_high_watermark(topic, partition).await),
        }
    }

    /// The partition's log end offset: one past the last record this node has
    /// accepted, committed or not.
    ///
    /// This is what a replicating follower must be told it may read up to, and
    /// it is emphatically NOT the high watermark. The high watermark is a
    /// statement about the in-sync set, and under `acks=all` it does not advance
    /// until the followers acknowledge — so answering a follower's fetch with the
    /// high watermark tells it "no data" for exactly the records the producer is
    /// blocked waiting for it to acknowledge (#36). The write then completes only
    /// when some unrelated background timer publishes the records by another
    /// route, which measured at ~700ms per request.
    ///
    /// `next_offset` is advanced by the same atomic `fetch_add` that assigns the
    /// batch its offsets, so it is already correct by the time the WAL write
    /// returns.
    pub async fn get_log_end_offset(&self, topic: &str, partition: i32) -> i64 {
        let key = (topic.to_string(), partition);
        match self.partition_states.get(&key) {
            Some(state) => state.value().next_offset.load(Ordering::SeqCst) as i64,
            None => 0,
        }
    }

    /// Get the current log start offset (low watermark) for a partition.
    ///
    /// This reflects Kafka DeleteRecords: records below this offset have been
    /// deleted and are no longer readable. Falls back to the persisted metadata
    /// value if the partition has no in-memory state yet (e.g. right after start).
    pub async fn get_log_start_offset(&self, topic: &str, partition: i32) -> i64 {
        let key = (topic.to_string(), partition);
        if let Some(state) = self.partition_states.get(&key) {
            return state.value().log_start_offset.load(Ordering::SeqCst) as i64;
        }
        // Fall back to persisted metadata (survives restarts before first produce).
        if let Ok(Some((_hwm, lso))) = self.metadata_store.get_partition_offset(topic, partition as u32).await {
            return lso.max(0);
        }
        0
    }

    /// The log start DeleteRecords or retention stored for a partition, for a
    /// partition state created at boot or by replication. Starting those at 0
    /// made the deleted records readable again after a restart, and the
    /// watermark sync then wrote the 0 back over the stored value.
    async fn stored_log_start(&self, topic: &str, partition: i32) -> i64 {
        match self.metadata_store.get_partition_offset(topic, partition as u32).await {
            Ok(Some((_hw, log_start))) => log_start.max(0),
            _ => 0,
        }
    }

    /// Execute a Kafka DeleteRecords for a single partition.
    ///
    /// `requested_offset` is the offset before which records should be deleted;
    /// the special value `-1` means "the high watermark" (delete every record).
    /// The log start offset is advanced monotonically to the clamped target,
    /// persisted durably, and WAL segments that fall entirely below the new low
    /// watermark are reclaimed. Returns the partition's new low watermark.
    ///
    /// Returns `Err` with a Kafka error code embedded by the caller on invalid input.
    pub async fn delete_records(
        &self,
        topic: &str,
        partition: i32,
        requested_offset: i64,
    ) -> std::result::Result<i64, i16> {
        use chronik_protocol::delete_records_types::error_codes as ec;

        if !self.wait_until_purged(topic).await {
            return Err(ec::UNKNOWN_TOPIC_OR_PARTITION);
        }
        // Ensure partition state exists (loads persisted offsets from metadata).
        let state = self
            .get_or_create_partition_state(topic, partition)
            .await
            .map_err(|_| ec::UNKNOWN_TOPIC_OR_PARTITION)?;

        let high_watermark = state.high_watermark.load(Ordering::SeqCst) as i64;
        let current_lso = state.log_start_offset.load(Ordering::SeqCst) as i64;

        // Resolve the special -1 sentinel to "delete everything up to the HWM".
        let target = if requested_offset == -1 {
            high_watermark
        } else {
            requested_offset
        };

        // Validate the requested offset is within [log_start_offset, high_watermark].
        if target < 0 || target > high_watermark {
            return Err(ec::OFFSET_OUT_OF_RANGE);
        }

        // Log start offset is monotonic; requests below the current low watermark
        // are a no-op that simply echoes the current value.
        let new_lso = target.max(current_lso);

        // 1) Advance in-memory low watermark (authoritative for fetch).
        state.log_start_offset.store(new_lso as u64, Ordering::SeqCst);

        // The leader-epoch history below the new start describes records that
        // no longer exist; without this it grew for the life of the partition.
        if new_lso > current_lso {
            self.leader_epochs.truncate_from_start(topic, partition, new_lso);
        }

        // 2) Persist durably so the deletion survives restart. This is monotonic
        //    and independent of the high-watermark update path.
        if let Err(e) = self
            .metadata_store
            .update_log_start_offset(topic, partition as u32, new_lso)
            .await
        {
            warn!("DeleteRecords: failed to persist log start offset for {}-{}: {:?}", topic, partition, e);
            // In-memory state is advanced; report success with the new watermark
            // rather than failing the client — records are already unreadable.
        }

        // 3) Best-effort physical reclamation of fully-deleted WAL segments.
        if let Some(ref wal_mgr) = self.wal_manager {
            if let Err(e) = wal_mgr.delete_records_before(topic, partition, new_lso).await {
                warn!("DeleteRecords: WAL segment reclamation failed for {}-{}: {}", topic, partition, e);
            }
        }

        // 4) The hot indexes, archives and vectors drop what lies below it now.
        if new_lso > current_lso {
            crate::retention::log_start_moved();
        }

        info!("DeleteRecords: {}-{} low watermark advanced to {}", topic, partition, new_lso);
        Ok(new_lso)
    }

    /// Update high watermark in memory (v2.2.9 - simplified architecture)
    ///
    /// ARCHITECTURAL CHANGE: Removed redundant metadata_store persistence.
    /// Watermarks are NOW single-source-of-truth:
    /// - Runtime: partition_states (in-memory, fast)
    /// - Recovery: WAL files (scanned on startup to reconstruct watermarks)
    ///
    /// The metadata_store update was redundant because:
    /// 1. Recovery doesn't use metadata_store - it scans WAL files directly
    /// 2. Extra I/O on every produce (performance penalty)
    /// 3. Caused sync bugs (v2.2.8 watermark visibility issue)
    ///
    /// v2.2.9 FOLLOWER FIX: Auto-create partition state if it doesn't exist.
    /// This handles the case where followers receive replicated data before
    /// they've explicitly created the partition (which only happens on leader).
    ///
    /// See integrated_server.rs:632 for recovery flow.
    /// Force a partition's offsets *down* after its log was truncated (RP-3.3).
    ///
    /// [`Self::update_high_watermark`] is deliberately monotonic — the v2.2.9
    /// fix, which stops stale WAL data from walking a watermark backwards — so
    /// it silently ignores exactly the update truncation needs. Going through it
    /// would leave this node advertising records it no longer has.
    ///
    /// `next_offset` moves too. On a follower it is unused, because the apply
    /// path takes offsets from the leader; but if this replica is later elected
    /// it assigns offsets from there, and a stale value would leave a hole
    /// between the log end and the first record it writes.
    ///
    /// Only truncation may call this. Every other path must keep the monotonic
    /// guarantee.
    pub async fn reset_offsets_after_truncation(
        &self,
        topic: &str,
        partition: i32,
        new_log_end: i64,
    ) -> Result<()> {
        // The hot index too: the records above the cut are gone, and so are
        // the archived ones its watermark counted.
        if let Some(hot) = &self.hot_text_index {
            if let Err(e) = hot.truncate(topic, partition, new_log_end).await {
                warn!("Truncation of {}-{} to {}: hot text index not cut: {}", topic, partition, new_log_end, e);
            }
        }
        // Producer sequences too: a batch cut away must be written again when
        // its producer resends it, not answered as a duplicate of records
        // this log no longer holds.
        self.rebuild_producer_state(topic, partition).await;
        // And its transactions: an ABORT marker cut away is not an abort.
        self.rebuild_transaction_state(topic, partition).await;
        // Batches that waited for a transaction to end, on their way to the
        // hot indexes: those above the cut are gone, the rest are looked at
        // again.
        self.hot_shadows.truncate(topic, partition, new_log_end);
        self.hot_shadows.release(topic, partition);
        let key = (topic.to_string(), partition);
        let Some(state) = self.partition_states.get(&key) else {
            // No state to walk back. Creating one at the truncated end keeps
            // the two consistent for whatever comes next.
            return self.update_high_watermark(topic, partition, new_log_end).await;
        };

        let previous = state.value().high_watermark.load(Ordering::SeqCst) as i64;
        state
            .value()
            .high_watermark
            .store(new_log_end.max(0) as u64, Ordering::SeqCst);
        state
            .value()
            .next_offset
            .store(new_log_end.max(0) as u64, Ordering::SeqCst);

        info!(
            "Truncation reset {}-{} watermark {} → {}",
            topic, partition, previous, new_log_end
        );
        Ok(())
    }

    pub async fn update_high_watermark(
        &self,
        topic: &str,
        partition: i32,
        high_watermark: i64,
    ) -> Result<()> {
        // Update in-memory partition_states (authoritative for queries)
        let key = (topic.to_string(), partition);

        if let Some(state) = self.partition_states.get(&key) {
            // Both fields, each monotonic, neither gating the other.
            //
            // v2.2.9 made the watermark monotonic, correctly — stale WAL data
            // must not walk it back. But the log end was later updated *inside*
            // that guard, so a watermark that was already high enough silently
            // skipped the log end too. See `PartitionState::raise_watermark`
            // for what that cost on failover.
            state.value().raise_watermark(high_watermark.max(0) as u64);
            debug!(
                "Watermark for {}-{} is now {}, log end {}",
                topic,
                partition,
                state.value().high_watermark.load(Ordering::SeqCst),
                state.value().next_offset.load(Ordering::SeqCst)
            );
            Ok(())
        } else {
            // v2.2.9 FOLLOWER FIX: Partition doesn't exist yet (follower receiving replicated data)
            // Create partition state with initial watermark
            debug!("Creating partition state for {}-{} (follower receiving replication)", topic, partition);

            // Build path from segment_writer_config
            let base_dir = self.config.storage_config.segment_writer_config.data_dir.clone();
            let segment_path = base_dir
                .join(topic)
                .join(format!("partition-{}", partition));

            // Create directory if needed
            std::fs::create_dir_all(&segment_path).map_err(|e|
                Error::Internal(format!("Failed to create segment directory: {}", e)))?;

            // Create segment writer config using existing settings
            let segment_config = chronik_storage::SegmentWriterConfig {
                data_dir: segment_path,
                max_segment_size: self.config.storage_config.segment_writer_config.max_segment_size,
                compression_codec: self.config.storage_config.segment_writer_config.compression_codec.clone(),
                max_segment_age_secs: self.config.storage_config.segment_writer_config.max_segment_age_secs,
                retention_period_secs: self.config.storage_config.segment_writer_config.retention_period_secs,
                enable_cleanup: self.config.storage_config.segment_writer_config.enable_cleanup,
            };

            let segment_writer = SegmentWriter::new(segment_config)
                .await
                .map_err(|e| Error::Internal(format!("Failed to create segment writer: {}", e)))?;

            // Create partition state
            let state = PartitionState {
                next_offset: AtomicU64::new(high_watermark as u64),
                high_watermark: AtomicU64::new(high_watermark as u64),
                log_start_offset: AtomicU64::new(self.stored_log_start(topic, partition).await as u64),
                current_writer: Arc::new(Mutex::new(segment_writer)),
                segment_created: AtomicU64::new(0),
                start_time: Instant::now(),
                segment_size: AtomicU64::new(0),
                append_lock: Mutex::new(()),
            };

            let (state, created) = self.install_partition_state(key, Arc::new(state));
            if created {
                info!("✅ Created partition state for {}-{} with watermark {}", topic, partition, high_watermark);
            } else {
                // A concurrent writer created it first; raise it, never replace it.
                state.raise_watermark(high_watermark.max(0) as u64);
            }
            Ok(())
        }
    }

    /// Every partition's state, copied out of the map.
    ///
    /// Never iterate `partition_states` across an `.await`: the iterator
    /// holds a shard's read lock, and a task suspended with it keeps it.
    /// Creating a partition state takes that shard's write lock synchronously
    /// on a runtime thread. The background watermark sync did exactly this
    /// (one metadata write per partition, awaited inside the loop): when
    /// topics were being created, every runtime thread ended up parked on the
    /// write lock and the sync task, the only one able to release it, could
    /// never run again. The broker stopped answering anything, for good.
    /// Reproduced with 16 concurrent auto-creates on a local cluster (v2.20.0
    /// and earlier); the stacks showed all 16 workers in
    /// `install_partition_state` waiting on this map.
    fn partition_snapshot(&self) -> Vec<((String, i32), Arc<PartitionState>)> {
        self.partition_states
            .iter()
            .map(|entry| (entry.key().clone(), Arc::clone(entry.value())))
            .collect()
    }

    /// Restore a partition's state at startup. `high_watermark` is what the
    /// caller found (the end of the WAL, or the recorded watermark).
    ///
    /// The log never resumes below what the archive holds or below its start:
    /// the WAL is not always the newest part of it. A segment kept back for a
    /// follower that was behind (see `WalIndexer::release_replicated`) can be
    /// the only file left once the later ones are archived and reclaimed.
    /// Taking the end of that file as the end of the log handed out offsets
    /// the archive already held (#229: a leader went from 388,605 back to
    /// 21,452 and wrote over acknowledged records).
    pub async fn restore_partition_state(
        &self,
        topic: &str,
        partition: i32,
        high_watermark: u64,
    ) -> Result<()> {
        let key = (topic.to_string(), partition);

        if !self.partition_states.contains_key(&key) {
            let found = high_watermark as i64;
            let archived = self.archived_high_watermark(topic, partition).await;
            let log_end = found.max(archived).max(self.stored_log_start(topic, partition).await);
            if log_end > found {
                info!(
                    "{}-{}: the log ends at {} (archive end {}), past the {} found at boot",
                    topic, partition, log_end, archived, found
                );
            }
            let state = self.create_partition_state_with_offset(topic, partition, log_end).await?;
            let (_, created) = self.install_partition_state(key, Arc::new(state));
            if created {
                info!("Restored partition state: {}-{} with high watermark {}", topic, partition, log_end);
            }
        }

        Ok(())
    }

    /// Create partition state with specific starting offset
    async fn create_partition_state_with_offset(
        &self,
        topic: &str,
        partition: i32,
        next_offset: i64,
    ) -> Result<PartitionState> {
        // Create segment path
        let segment_path = self.config.storage_config.segment_writer_config.data_dir
            .join(topic)
            .join(format!("{:010}", partition))
            .join(format!("{:020}.log", next_offset));

        // Ensure directory exists
        tokio::fs::create_dir_all(segment_path.parent().unwrap()).await?;

        // Configure the writer with the segment directory
        let mut writer_config = self.config.storage_config.segment_writer_config.clone();
        writer_config.data_dir = segment_path.parent().unwrap().to_path_buf();

        let writer = SegmentWriter::new(writer_config).await?;

        Ok(PartitionState {
            next_offset: AtomicU64::new(next_offset as u64),
            high_watermark: AtomicU64::new(next_offset as u64),
            log_start_offset: AtomicU64::new(self.stored_log_start(topic, partition).await as u64),
            current_writer: Arc::new(Mutex::new(writer)),
            segment_created: AtomicU64::new(0),
            start_time: Instant::now(),
            segment_size: AtomicU64::new(0),
            append_lock: Mutex::new(()),
        })
    }
    /// Create a new produce handler
    pub async fn new(
        config: ProduceHandlerConfig,
        storage: Arc<dyn ObjectStore>,
        metadata_store: Arc<dyn MetadataStore>,
    ) -> Result<Self> {
        let memory = crate::produce_memory::ProduceMemory::new(config.buffer_memory as u64);

        // Record active ProduceFlushProfile in metrics (v2.1.0)
        let profile_id = match config.flush_profile {
            ProduceFlushProfile::LowLatency => 0,
            ProduceFlushProfile::Balanced => 1,
            ProduceFlushProfile::HighThroughput => 2,
            ProduceFlushProfile::Extreme => 3,
        };
        MetricsRecorder::set_produce_profile(profile_id);
        info!("ProduceHandler initialized with profile: {} (id={})", config.flush_profile.name(), profile_id);

        // v2.7.1: Start the debounced watermark flusher on the current runtime.
        // Every produce that advances a watermark records into this flusher;
        // a single background task drains the pending map into the metadata store
        // ~10× per second. Replaces the per-produce fire-and-forget spawn that
        // saturated the runtime under concurrent load (see watermark_flusher.rs).
        let watermark_flusher = crate::watermark_flusher::WatermarkFlusher::spawn(metadata_store.clone());

        let transaction_index = Arc::new(crate::transaction_index::TransactionIndex::new());
        let hot_shadows =
            Arc::new(crate::committed_gate::HotShadows::new(transaction_index.clone(), metadata_store.clone()));

        Ok(Self {
            config,
            storage,
            metadata_store,
            transaction_index,
            hot_shadows,
            partition_states: Arc::new(DashMap::new()),  // PERFORMANCE (v2.2.7 - P2): Lock-free concurrent hashmap
            archived_hwm_cache: Arc::new(DashMap::new()),
            held_start_cache: Arc::new(DashMap::new()),
            archive_index: Arc::new(std::sync::OnceLock::new()),
            offset_reserve: Arc::new(std::sync::OnceLock::new()),
            topic_purges: Arc::new(std::sync::OnceLock::new()),
            producer_info: Arc::new(RwLock::new(HashMap::new())),
            in_flight_sequences: Arc::new(DashMap::new()),
            committing_sequences: Arc::new(DashMap::new()),
            metrics: Arc::new(ProduceMetrics::default()),
            running: Arc::new(AtomicBool::new(true)),
            memory,
            fetch_handler: None,
            append_notify: Arc::new(dashmap::DashMap::new()),
            topic_creation_cache: Arc::new(RwLock::new(HashMap::new())),
            wal_manager: None,
            raft_cluster: None,  // v2.2.7 Phase 3: Initialize as None (set via set_raft_cluster)
            isr_ack_tracker: None,  // v2.2.7 Phase 4: Initialize as None (set via set_isr_ack_tracker)
            leader_epochs: Arc::new(crate::replication::leader_epoch::LeaderEpochStore::new()),
            event_bus: None,  // v2.2.7.2: Initialize as None (set via set_event_bus)
            pipelined_pool: Arc::new(PipelinedConnectionPool::new(10000)),  // v2.2.9: Async pipelined connection pool (capacity increased from 1000 → 10000 to prevent channel blocking)
            searchable_topic_cache: Arc::new(DashMap::new()),  // v2.2.16: Cache for topic searchability
            search_throttle_cache: Arc::new(DashMap::new()),
            topic_config_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            vector_topic_cache: Arc::new(DashMap::new()),      // same, for the hot-vector check
            hot_text_index: None,  // HP-1.2: Wired via set_hot_text_index
            hot_vector_batcher: None,  // HP-2.3: Wired via set_hot_vector_batcher
            watermark_flusher,  // v2.7.1: debounced metadata watermark updates
        })
    }

    /// Create a new ProduceHandler with WAL support for inline durability (v1.3.47+)
    /// WalManager uses DashMap internally so no external RwLock needed
    pub async fn new_with_wal(
        config: ProduceHandlerConfig,
        storage: Arc<dyn ObjectStore>,
        metadata_store: Arc<dyn MetadataStore>,
        wal_manager: Arc<WalManager>,
    ) -> Result<Self> {
        info!("CRITICAL_DEBUG: ProduceHandler::new_with_wal() called - setting wal_manager");
        let mut handler = Self::new(config, storage, metadata_store).await?;
        handler.wal_manager = Some(wal_manager);
        info!("CRITICAL_DEBUG: wal_manager set to Some - inline WAL writes ENABLED");
        Ok(handler)
    }
    
    /// Set the fetch handler for updating buffers
    /// Share the append notifier with the `FetchHandler`.
    ///
    /// Both sides must hold the SAME map or the wake-up goes nowhere: the
    /// produce path signals into it, the long poll registers on it.
    pub fn set_append_notify(
        &mut self,
        notify: Arc<dashmap::DashMap<(String, i32), Arc<tokio::sync::Notify>>>,
    ) {
        self.append_notify = notify;
    }

    #[cfg(test)]
    pub fn set_fetch_handler(&mut self, fetch_handler: Arc<FetchHandler>) {
        self.fetch_handler = Some(fetch_handler);
    }

    /// Set the Raft cluster for metadata coordination (v2.2.7 Phase 3)
    pub fn set_raft_cluster(&mut self, raft_cluster: Arc<ClusterCatalog>) {
        info!("ProduceHandler attached to the cluster catalog");
        self.raft_cluster = Some(raft_cluster);
    }


    /// Set the ISR ACK tracker for acks=-1 quorum support (v2.2.7 Phase 4)
    /// RP-3: expose this node's leadership history, for serving
    /// `OffsetForLeaderEpoch` and for a follower deciding where to truncate.
    pub fn leader_epochs(&self) -> Arc<crate::replication::leader_epoch::LeaderEpochStore> {
        self.leader_epochs.clone()
    }

    /// The epoch at which the catalog says this node leads `topic`-`partition`,
    /// or `None` when it does not lead it (or the catalog does not say).
    pub async fn leading_epoch(&self, topic: &str, partition: i32) -> Option<i32> {
        let leader = self.metadata_store.get_partition_leader(topic, partition as u32).await.ok()??;
        if leader != self.config.node_id {
            return None;
        }
        self.metadata_store
            .get_partition_leader_epoch(topic, partition as u32)
            .await
            .ok()
            .flatten()
            .filter(|e| *e >= 0)
    }

    /// Stamp the current leader epoch onto a batch and record it in this node's
    /// leadership history.
    ///
    /// Returns the batch unchanged when the epoch is unknown — a partition with
    /// no assignment yet, or a single-node deployment that never elects. Writing
    /// a made-up epoch would be worse than writing none: a follower would later
    /// ask about an epoch that never existed and be told to truncate against it.
    async fn stamp_and_record_leader_epoch(
        &self,
        topic: &str,
        partition: i32,
        base_offset: i64,
        bytes: Bytes,
    ) -> Bytes {
        let epoch = match self
            .metadata_store
            .get_partition_leader_epoch(topic, partition as u32)
            .await
        {
            Ok(Some(epoch)) if epoch >= 0 => epoch,
            _ => return bytes,
        };

        let mut stamped = bytes.to_vec();
        if crate::replication::leader_epoch::stamp_leader_epoch(&mut stamped, epoch) == 0 {
            return bytes; // not a v2 batch — left exactly as it arrived
        }

        self.leader_epochs
            .observe_append(topic, partition, epoch, base_offset);

        Bytes::from(stamped)
    }

    pub fn set_isr_ack_tracker(&mut self, tracker: Arc<crate::isr_ack_tracker::IsrAckTracker>) {
        info!("Setting IsrAckTracker for ProduceHandler - enables acks=-1 quorum");
        self.isr_ack_tracker = Some(tracker);
    }


    /// Start metadata event listener background task (v2.2.14 refactoring)
    ///
    /// This method starts a background task that listens for metadata events from the event bus.
    /// Primary use case: Listen for HighWatermarkUpdated events for < 10ms watermark replication
    /// via metadata WAL (v2.2.7.2).
    ///
    /// Required for the refactored builder pattern.
    pub fn start_metadata_event_listener(self: Arc<Self>) {
        // Only start if we have an event bus
        let event_bus = match &self.event_bus {
            Some(bus) => Arc::clone(bus),
            None => {
                debug!("No event bus configured - metadata event listener not started");
                return;
            }
        };

        info!("Starting ProduceHandler metadata event listener for < 10ms watermark replication");

        let _handler = Arc::clone(&self);
        tokio::spawn(async move {
            let mut rx = event_bus.subscribe();

            loop {
                match rx.recv().await {
                    Ok(event) => {
                        // Handle metadata events
                        use crate::metadata_events::MetadataEvent;
                        match event {
                            MetadataEvent::HighWatermarkUpdated { topic, partition, offset } => {
                                // Update local watermark cache if needed
                                debug!(
                                    "Received HighWatermarkUpdated event: {}-{} → offset {}",
                                    topic, partition, offset
                                );
                                // The ProduceHandler may want to update its local state here
                                // For now, we just log it as the primary purpose is metadata WAL replication
                            }
                            MetadataEvent::PartitionAssigned { topic, partition, replicas, leader, leader_epoch, .. } => {
                                debug!(
                                    "Received PartitionAssigned event: {}-{} → leader {} at epoch {}, replicas {:?}",
                                    topic, partition, leader, leader_epoch, replicas
                                );
                                // Leadership is read from the metadata store per request; nothing is cached here.
                            }
                            _ => {
                                // Other events (TopicCreated, TopicDeleted, ...) logged but not acted upon
                                debug!("Received metadata event: {:?}", event);
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                        warn!(
                            "ProduceHandler metadata event listener lagged by {} events - may have missed some",
                            count
                        );
                        // Continue listening - lagging is not fatal
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        info!("Metadata event bus closed - stopping ProduceHandler event listener");
                        break;
                    }
                }
            }
        });

        info!("✅ ProduceHandler metadata event listener started successfully");
    }

    /// Set the metadata event bus for high watermark replication (v2.2.7.2)
    pub fn set_event_bus(&mut self, event_bus: Arc<crate::metadata_events::MetadataEventBus>) {
        info!("Setting MetadataEventBus for ProduceHandler - enables < 10ms watermark replication");
        self.event_bus = Some(event_bus);
    }

    /// Raise the in-memory high watermark directly, outside the replication
    /// path (tests: a watermark raised by another path).
    #[cfg(test)]
    pub fn update_high_watermark_from_wal(&self, topic: &str, partition: i32, new_watermark: i64) {
        if let Some(state) = self.partition_states.get(&(topic.to_string(), partition)) {
            state.raise_watermark(new_watermark.max(0) as u64);
            debug!("Updated high watermark: {}-{} = {}", topic, partition, new_watermark);
        }
    }

    /// Emit high watermark update event (v2.2.7.2)
    /// Replaces 5-second background sync with < 10ms metadata WAL replication
    fn emit_watermark_event(&self, topic: &str, partition: i32, offset: i64) {
        if let Some(ref event_bus) = self.event_bus {
            let subscriber_count = event_bus.publish(crate::metadata_events::MetadataEvent::HighWatermarkUpdated {
                topic: topic.to_string(),
                partition,
                offset,
            });
            debug!("📡 Emitted HighWatermarkUpdated: {}-{} => {}, subscribers={}",
                  topic, partition, offset, subscriber_count);
        } else {
            warn!("⚠️  No event_bus configured - watermark event NOT emitted for {}-{}", topic, partition);
        }
    }

    /// Start background tasks for segment management
    pub async fn start_background_tasks(&self) {
        let handler = self.clone();
        
        // Segment rotation task
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            
            while handler.running.load(Ordering::Relaxed) {
                interval.tick().await;
                
                if let Err(e) = handler.check_and_rotate_segments().await {
                    error!("Segment rotation check failed: {}", e);
                }
            }
        });
        
        // Metrics reporting task
        let metrics = Arc::clone(&self.metrics);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));

            loop {
                interval.tick().await;

                info!(
                    "Produce metrics - records: {}, bytes: {}, errors: {}, duplicates: {}, segments: {}",
                    metrics.records_produced.load(Ordering::Relaxed),
                    metrics.bytes_produced.load(Ordering::Relaxed),
                    metrics.produce_errors.load(Ordering::Relaxed),
                    metrics.duplicate_records.load(Ordering::Relaxed),
                    metrics.segments_created.load(Ordering::Relaxed),
                );
            }
        });

        // CRITICAL FIX (v2.2.7): Background watermark sync task
        // Periodically syncs in-memory high watermarks to Raft metadata store
        // This decouples produce hot path from expensive Raft consensus (150ms)
        //
        // REVERTED (v2.2.7.2): Removed watermark monitoring improvements from v2.2.7.1
        // - Reason: Made consumption worse (-9% regression) without solving actual problem
        // - No watermark lag was detected (improvements solving wrong problem)
        // - Actual issue likely in fetch handler pagination or partition balancing
        let handler_for_watermark = self.clone();
        tokio::spawn(async move {
            while handler_for_watermark.running.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_secs(5)).await;

                // Sync watermarks for each partition asynchronously
                // A snapshot, never the map itself: see `partition_snapshot`.
                for ((topic, partition), state) in handler_for_watermark.partition_snapshot() {
                    let (topic, partition) = (&topic, &partition);

                    let high_watermark = state.high_watermark.load(Ordering::SeqCst) as i64;
                    let log_start_offset = state.log_start_offset.load(Ordering::SeqCst) as i64;

                    // Update metadata store asynchronously (doesn't block produce path)
                    if let Err(e) = handler_for_watermark.metadata_store.update_partition_offset(
                        topic,
                        *partition as u32,
                        high_watermark,
                        log_start_offset
                    ).await {
                        // P2 FIX (v2.2.7): Tolerate "Cannot propose" errors during startup/leadership changes
                        // During cluster startup, Raft may not have elected a leader yet. This is a transient
                        // condition that resolves automatically. Log at DEBUG level to avoid alarming users.
                        let error_msg = format!("{:?}", e);
                        if error_msg.contains("Cannot propose") {
                            debug!(
                                "Background watermark sync waiting for Raft leader election for {}-{}: {:?}",
                                topic, partition, e
                            );
                        } else {
                            warn!(
                                "Background watermark sync failed for {}-{}: {:?}",
                                topic, partition, e
                            );
                        }
                    } else {
                        debug!(
                            "✓ Synced watermark for {}-{}: high_watermark={}, log_start={}",
                            topic, partition, high_watermark, log_start_offset
                        );
                    }
                }
            }

            info!("Background watermark sync task stopped");
        });
    }
    
    /// Handle a produce request
    #[instrument(skip(self, request), fields(correlation_id, acks = request.acks))]
    pub async fn handle_produce(
        &self,
        request: ProduceRequest,
        correlation_id: i32,
    ) -> Result<ProduceResponse> {
        self.handle_produce_from(request, correlation_id, false).await
    }

    /// Like [`Self::handle_produce`], for a request whose origin is known.
    /// `forwarded` is true when another broker sent it here on a client's
    /// behalf ([`FORWARD_CLIENT_ID`]); such a write is never forwarded again.
    pub async fn handle_produce_from(
        &self,
        request: ProduceRequest,
        correlation_id: i32,
        forwarded: bool,
    ) -> Result<ProduceResponse> {
        self.handle_produce_ordered(request, correlation_id, forwarded, None).await
    }

    /// Like [`Self::handle_produce_from`], for a request read from a client
    /// connection: `ticket` keeps its writes in the connection's order (see
    /// `produce_order`).
    pub async fn handle_produce_ordered(
        &self,
        request: ProduceRequest,
        correlation_id: i32,
        forwarded: bool,
        ticket: Option<Arc<crate::produce_order::ProduceTicket>>,
    ) -> Result<ProduceResponse> {
        let start_time = Instant::now();
        let acks = request.acks;
        let timeout_ms = request.timeout_ms as u64;

        // Calculate metrics from request before it's consumed
        let mut total_bytes: u64 = 0;
        let mut total_partitions: u64 = 0;

        // Clone topic names for error handling
        let topic_names: Vec<(String, Vec<i32>)> = request.topics.iter()
            .map(|t| {
                for p in &t.partitions {
                    total_bytes += p.records.len() as u64;
                    total_partitions += 1;
                }
                (t.name.clone(), t.partitions.iter().map(|p| p.index).collect())
            })
            .collect();

        // PARTITION_DEBUG: Log which partitions client is requesting (trace level - hot path)
        for topic in &request.topics {
            tracing::trace!("PARTITION_DEBUG: PRODUCE topic={} partition_count={}",
                topic.name, topic.partitions.len());
            for partition_data in &topic.partitions {
                tracing::trace!("PARTITION_DEBUG:   partition={} records_bytes={}",
                    partition_data.index, partition_data.records.len());
            }
        }

        // Handle request with timeout
        let result = timeout(
            Duration::from_millis(timeout_ms.max(self.config.request_timeout_ms)),
            self.process_produce_request(request, acks, forwarded, ticket),
        ).await;
        
        let response_topics = match result {
            Ok(Ok(topics)) => {
                MetricsRecorder::record_produce(true, total_bytes, total_partitions);
                topics
            }
            Ok(Err(e)) => {
                error!("Produce request processing failed: {}", e);
                self.metrics.produce_errors.fetch_add(1, Ordering::Relaxed);
                MetricsRecorder::record_produce(false, 0, 0);
                
                // Return error response for all topics in the request
                let error_topics = topic_names.iter().map(|(topic_name, partitions)| {
                    ProduceResponseTopic {
                        name: topic_name.clone(),
                        partitions: partitions.iter().map(|&index| {
                            ProduceResponsePartition {
                                index,
                                error_code: ErrorCode::KafkaStorageError.code(),
                                base_offset: -1,
                                log_append_time: -1,
                                log_start_offset: 0,
                            }
                        }).collect(),
                    }
                }).collect();
                
                return Ok(ProduceResponse {
                    header: chronik_protocol::parser::ResponseHeader { correlation_id },
                    throttle_time_ms: 0,
                    topics: error_topics,
                });
            }
            Err(_) => {
                let actual_timeout = timeout_ms.max(self.config.request_timeout_ms);
                warn!("Produce request timed out after {}ms (client requested {}ms, server config {}ms)",
                    actual_timeout, timeout_ms, self.config.request_timeout_ms);

                // Return timeout error for all topics
                let timeout_topics = topic_names.iter().map(|(topic_name, partitions)| {
                    ProduceResponseTopic {
                        name: topic_name.clone(),
                        partitions: partitions.iter().map(|&index| {
                            ProduceResponsePartition {
                                index,
                                error_code: ErrorCode::RequestTimedOut.code(),
                                base_offset: -1,
                                log_append_time: -1,
                                log_start_offset: 0,
                            }
                        }).collect(),
                    }
                }).collect();
                
                return Ok(ProduceResponse {
                    header: chronik_protocol::parser::ResponseHeader { correlation_id },
                    throttle_time_ms: 0,
                    topics: timeout_topics,
                });
            }
        };
        
        let duration = start_time.elapsed();
        debug!("Produce request completed in {:?}", duration);
        
        Ok(ProduceResponse {
            header: chronik_protocol::parser::ResponseHeader { correlation_id },
            throttle_time_ms: 0,
            topics: response_topics,
        })
    }
    
    /// Process produce request with acknowledgment handling
    async fn process_produce_request(
        &self,
        request: ProduceRequest,
        acks: i16,
        forwarded: bool,
        ticket: Option<Arc<crate::produce_order::ProduceTicket>>,
    ) -> Result<Vec<ProduceResponseTopic>> {
        let mut response_topics = Vec::new();
        let transactional_id = request.transactional_id.clone();
        // A topic this request will not write releases the connection's
        // later requests on it now, not when the whole request is answered.
        let pass_topic = |name: &str| {
            if let Some(ticket) = &ticket {
                ticket.pass_topic(name);
            }
        };

        for topic_data in request.topics {
            // Validate topic exists or auto-create if enabled
            let topic_metadata = match self.metadata_store.get_topic(&topic_data.name).await? {
                Some(meta) => meta,
                None => {
                    // Topic doesn't exist - check if auto-creation is enabled
                    if self.config.auto_create_topics_enable {
                        debug!("Topic '{}' not found, attempting auto-creation", topic_data.name);
                        // Attempt to auto-create the topic
                        match self.auto_create_topic(&topic_data.name).await {
                            Ok(meta) => {
                                info!("Successfully auto-created topic '{}' - produce request will now proceed", 
                                    topic_data.name);
                                meta
                            }
                            Err(e) => {
                                if matches!(e, Error::NotReady(_)) {
                                    debug!("Not auto-creating '{}' yet: {} - client will retry",
                                        topic_data.name, e);
                                } else {
                                    warn!("Failed to auto-create topic '{}': {:?} - produce request will fail",
                                        topic_data.name, e);
                                }
                                // Return error for all partitions
                                let error_partitions = topic_data.partitions.into_iter().map(|p| {
                                    ProduceResponsePartition {
                                        index: p.index,
                                        error_code: ErrorCode::UnknownTopicOrPartition.code(),
                                        base_offset: -1,
                                        log_append_time: -1,
                                        log_start_offset: 0,
                                    }
                                }).collect();
                                
                                pass_topic(&topic_data.name);
                                response_topics.push(ProduceResponseTopic {
                                    name: topic_data.name,
                                    partitions: error_partitions,
                                });
                                continue;
                            }
                        }
                    } else {
                        // Auto-creation disabled, return error for all partitions
                        let error_partitions = topic_data.partitions.into_iter().map(|p| {
                            ProduceResponsePartition {
                                index: p.index,
                                error_code: ErrorCode::UnknownTopicOrPartition.code(),
                                base_offset: -1,
                                log_append_time: -1,
                                log_start_offset: 0,
                            }
                        }).collect();
                        
                        pass_topic(&topic_data.name);
                        response_topics.push(ProduceResponseTopic {
                            name: topic_data.name,
                            partitions: error_partitions,
                        });
                        continue;
                    }
                }
            };
            
            // PERFORMANCE (v2.2.7 - P1): Process partitions in parallel instead of serially
            // This provides 20-30% throughput improvement by overlapping partition I/O
            let topic_name = topic_data.name.clone();
            let partition_count = topic_metadata.config.partition_count;

            let response_partitions = stream::iter(topic_data.partitions)
                .map(|partition_data| {
                    let topic_name = topic_name.clone();
                    let metadata_store = self.metadata_store.clone();
                    let node_id = self.config.node_id;
                    let transactional_id = transactional_id.clone();
                    let metrics = self.metrics.clone();
                    let turn = ticket.as_ref().and_then(|t| t.partition(&topic_name, partition_data.index));

                    async move {
                        // Validate partition exists
                        if partition_data.index >= partition_count as i32 {
                            return ProduceResponsePartition {
                                index: partition_data.index,
                                error_code: ErrorCode::UnknownTopicOrPartition.code(),
                                base_offset: -1,
                                log_append_time: -1,
                                log_start_offset: 0,
                            };
                        }

                        // Leadership comes straight from the local metadata store
                        // (an O(1) DashMap read), so it is never staler than this
                        // node's replicated metadata. It used to be cached for 60 s
                        // with no invalidation on leader changes: after any
                        // failover or preferred-leader move a node kept routing
                        // writes to the old leader for up to a minute, and two
                        // nodes holding different stale leaders bounced a write
                        // between them until it timed out.
                        let (is_leader, leader_hint) = match metadata_store
                            .get_partition_leader(&topic_name, partition_data.index as u32)
                            .await
                        {
                            Ok(Some(leader)) if leader >= 0 => {
                                let leader = leader as u64;
                                (leader == node_id as u64, Some(leader))
                            }
                            Ok(_) => {
                                debug!(
                                    "Partition {}-{} not assigned in metadata store",
                                    topic_name, partition_data.index
                                );
                                (false, None)
                            }
                            Err(e) => {
                                warn!(
                                    "Failed to read the leader of {}-{}: {:?}",
                                    topic_name, partition_data.index, e
                                );
                                (false, None)
                            }
                        };

                        // A write another broker forwarded here is never forwarded
                        // again. If this node is not the leader either, the two
                        // disagree about leadership; answering NOT_LEADER sends the
                        // client back to Metadata instead of letting the write
                        // travel between brokers.
                        if !is_leader && forwarded {
                            debug!(
                                "Forwarded write for {}-{} reached node {}, which is not the leader (thinks {:?}); returning NOT_LEADER",
                                topic_name, partition_data.index, node_id, leader_hint
                            );
                            return ProduceResponsePartition {
                                index: partition_data.index,
                                error_code: ErrorCode::NotLeaderForPartition.code(),
                                base_offset: -1,
                                log_append_time: -1,
                                log_start_offset: 0,
                            };
                        }

                        if !is_leader {
                            // Forward request to leader instead of returning error (v2.2.9)
                            if let Some(leader_id) = leader_hint {
                                debug!(
                                    "Not leader for {}-{}, forwarding to leader node {}",
                                    topic_name, partition_data.index, leader_id
                                );

                                // Forwarded in the connection's order, holding
                                // the turn until the leader answers: the leader
                                // orders by arrival, so sending later requests
                                // first would reorder them there.
                                if let Some(turn) = &turn {
                                    turn.wait().await;
                                }
                                match self.forward_produce_to_leader(
                                    leader_id,
                                    &topic_name,
                                    partition_data.index,
                                    &partition_data.records,
                                    acks,
                                    transactional_id.as_deref(),
                                ).await {
                                    Ok(response) => {
                                        debug!(
                                            "Successfully forwarded {}-{} to leader {}, offset={}",
                                            topic_name, partition_data.index, leader_id, response.base_offset
                                        );
                                        return response;
                                    }
                                    Err(e) => {
                                        error!(
                                            "Failed to forward {}-{} to leader {}: {}",
                                            topic_name, partition_data.index, leader_id, e
                                        );
                                        // Fallback to NOT_LEADER_FOR_PARTITION on forwarding failure
                                        return ProduceResponsePartition {
                                            index: partition_data.index,
                                            error_code: ErrorCode::NotLeaderForPartition.code(),
                                            base_offset: -1,
                                            log_append_time: -1,
                                            log_start_offset: 0,
                                        };
                                    }
                                }
                            } else {
                                // No leader hint, return NOT_LEADER_FOR_PARTITION
                                debug!(
                                    "Not leader for {}-{} and no leader hint, returning NOT_LEADER_FOR_PARTITION",
                                    topic_name, partition_data.index
                                );
                                return ProduceResponsePartition {
                                    index: partition_data.index,
                                    error_code: ErrorCode::NotLeaderForPartition.code(),
                                    base_offset: -1,
                                    log_append_time: -1,
                                    log_start_offset: 0,
                                };
                            }
                        }

                        // Process the partition data
                        debug!(
                            "PARTITION_DATA: topic={}, partition={}, records_len={} bytes",
                            topic_name, partition_data.index, partition_data.records.len()
                        );
                        match self.produce_to_partition(
                            &topic_name,
                            partition_data.index,
                            &partition_data.records,
                            transactional_id.as_deref(),
                            acks,
                            turn,
                        ).await {
                            Ok(response) => response,
                            Err(e) => {
                                // A retried batch this partition already
                                // appended is answered DUPLICATE_SEQUENCE_NUMBER,
                                // which idempotent clients treat as success: not
                                // a failure (counted in duplicate_records and
                                // logged where it is detected).
                                if matches!(e, Error::DuplicateSequenceNumber(_)) {
                                    debug!("Duplicate batch for {}-{}: {}", topic_name, partition_data.index, e);
                                } else {
                                    error!(
                                        "Failed to produce to {}-{}: {}",
                                        topic_name, partition_data.index, e
                                    );
                                    metrics.produce_errors.fetch_add(1, Ordering::Relaxed);
                                }

                                let error_code = produce_error_code(&e);

                                ProduceResponsePartition {
                                    index: partition_data.index,
                                    error_code,
                                    base_offset: -1,
                                    log_append_time: -1,
                                    log_start_offset: 0,
                                }
                            }
                        }
                    }
                })
                .buffer_unordered(16)  // Process up to 16 partitions concurrently
                .collect::<Vec<_>>()
                .await;
            
            response_topics.push(ProduceResponseTopic {
                name: topic_data.name,
                partitions: response_partitions,
            });
        }
        
        Ok(response_topics)
    }

    /// Forward produce request to the partition leader (v2.2.9)
    ///
    /// CRITICAL PERFORMANCE FIX: Async pipelined forwarding eliminates head-of-line blocking
    /// OLD (v2.2.8 - synchronous): 2,197 msg/s @ 51ms p99 (each request blocks ~50ms)
    /// NEW (v2.2.9 - pipelined): Expected 300,000+ msg/s @ <5ms p99 (100+ requests in-flight)
    ///
    /// When a non-leader receives a produce request, forward it to the actual leader
    /// instead of returning NOT_LEADER_FOR_PARTITION. This matches Kafka's behavior.
    async fn forward_produce_to_leader(
        &self,
        leader_id: u64,
        topic: &str,
        partition: i32,
        records_data: &[u8],
        acks: i16,
        transactional_id: Option<&str>,
    ) -> Result<ProduceResponsePartition> {
        use chronik_protocol::parser::Decoder;

        // Get leader's Kafka address from metadata store
        let leader_addr = match self.metadata_store.get_broker(leader_id as i32).await {
            Ok(Some(broker)) => {
                format!("{}:{}", broker.host, broker.port)
            }
            Ok(None) => {
                error!("Leader node {} not found in metadata store", leader_id);
                return Err(Error::Internal(format!("Leader node {} not found", leader_id)));
            }
            Err(e) => {
                error!("Failed to get leader {} address: {}", leader_id, e);
                return Err(Error::Internal(format!("Metadata error: {}", e)));
            }
        };

        debug!(
            "Forwarding produce request for {}-{} to leader {} at {}",
            topic, partition, leader_id, leader_addr
        );

        // CRITICAL FIX (v2.2.9): Get pipelined connection
        // Eliminates synchronous head-of-line blocking (168x performance improvement)
        let conn = self.pipelined_pool.get_connection(&leader_addr).await?;

        // Build Kafka Produce request frame (Kafka wire format: length + header + body)
        let request_frame = forward_produce_frame(topic, partition, records_data, acks, transactional_id);

        // CRITICAL: Send request via pipelined connection (NON-BLOCKING!)
        // Multiple requests can be in-flight simultaneously (100-500 expected)
        // Responses matched back via correlation IDs in background receive task
        let response_frame = conn.send_request(request_frame, 5000).await?;

        // Parse response (length-prefixed frame already handled by pipelined connection)
        let mut response_bytes = response_frame.slice(4..); // Skip length prefix
        let mut decoder = Decoder::new(&mut response_bytes);

        // Response header
        let _response_correlation_id = decoder.read_i32()?; // Already validated by pipelined connection

        // Tagged fields in response header (v9+)
        let tagged_count = decoder.read_unsigned_varint()?;
        for _ in 0..tagged_count {
            let _tag_id = decoder.read_unsigned_varint()?;
            let tag_size = decoder.read_unsigned_varint()? as usize;
            decoder.advance(tag_size)?;
        }

        // Parse response body (reverse of encode_produce_response)
        // Topics array (compact for v9+)
        let topic_count = (decoder.read_unsigned_varint()? - 1) as usize;
        if topic_count != 1 {
            error!("Expected 1 topic in response, got {}", topic_count);
            return Err(Error::Internal("Unexpected topic count".into()));
        }

        // Topic name
        let _topic_name = decoder.read_compact_string()?;

        // Partitions array
        let partition_count = (decoder.read_unsigned_varint()? - 1) as usize;
        if partition_count != 1 {
            error!("Expected 1 partition in response, got {}", partition_count);
            return Err(Error::Internal("Unexpected partition count".into()));
        }

        // Partition response
        let partition_index = decoder.read_i32()?;
        let error_code = decoder.read_i16()?;
        let base_offset = decoder.read_i64()?;

        // log_append_time (v2+)
        let log_append_time = decoder.read_i64()?;

        // log_start_offset (v5+)
        let log_start_offset = decoder.read_i64()?;

        // Tagged fields for partition (v9+)
        let tagged_count = decoder.read_unsigned_varint()?;
        for _ in 0..tagged_count {
            let _tag_id = decoder.read_unsigned_varint()?;
            let tag_size = decoder.read_unsigned_varint()? as usize;
            decoder.advance(tag_size)?;
        }

        Ok(ProduceResponsePartition {
            index: partition_index,
            error_code,
            base_offset,
            log_append_time,
            log_start_offset,
        })
    }

    /// Produce records to a specific partition
    #[instrument(skip(self, records_data, turn), fields(topic, partition, acks, bytes = records_data.len()))]
    async fn produce_to_partition(
        &self,
        topic: &str,
        partition: i32,
        records_data: &[u8],  // This contains the original wire-format bytes with correct CRC!
        transactional_id: Option<&str>,
        acks: i16,
        turn: Option<crate::produce_order::PartitionTurn>,
    ) -> Result<ProduceResponsePartition> {
        use std::time::Instant;
        let start_time = Instant::now();
        let _last_checkpoint = start_time;

        // ENTRY POINT LOGGING (v1.3.47 debugging)
        debug!("→ produce_to_partition({}-{}) bytes={} acks={}", topic, partition, records_data.len(), acks);

        // searchable.throttle.enabled: before anything is held or written.
        let _search_reservation = self.wait_for_search_headroom(topic, partition, records_data).await;

        // A connection's earlier requests enter this partition first (see
        // `produce_order`). The turn passes once the append lock is held.
        if let Some(turn) = &turn {
            turn.wait().await;
        }

        // A topic deleted and created again under this name: the old one's
        // purge removes the partition's WAL, offsets and archive by name, so
        // nothing of the new one may be written before it is done.
        if !self.wait_until_purged(topic).await {
            return Ok(ProduceResponsePartition {
                index: partition,
                error_code: chronik_protocol::produce_types::error_codes::UNKNOWN_TOPIC_OR_PARTITION,
                base_offset: -1,
                log_append_time: -1,
                log_start_offset: 0,
            });
        }

        // Before any await: later batches of this producer wait while this
        // one is in progress (see `InFlightSequences`).
        let _in_flight = InFlightGuard::register(&self.in_flight_sequences, topic, partition, records_data);

        // acks=all: refuse BEFORE writing when the in-sync set is already too
        // small, as Kafka does. Refusing after the write (the old behaviour,
        // via the 30s quorum timeout) left the batch in the leader's log, so the
        // producer's retry was answered "duplicate", which clients treat as
        // success: a write acknowledged as replicated that only the leader held.
        let acks_all_quorum = if acks == -1 && self.isr_ack_tracker.is_some() {
            match self.acks_all_quorum(topic, partition).await {
                Some(size) => Some(size),
                None => {
                    return Ok(ProduceResponsePartition {
                        index: partition,
                        error_code: chronik_protocol::produce_types::error_codes::NOT_ENOUGH_REPLICAS,
                        base_offset: -1,
                        log_append_time: -1,
                        log_start_offset: 0,
                    });
                }
            }
        } else {
            None
        };

        // Reserve this batch's bytes from the produce-memory budget, waiting
        // for room (bounded) instead of refusing it. Released when the guard
        // drops, on every exit path of this function.
        let _mem_reservation = match self.memory.reserve(records_data.len() as u64).await {
            Ok(reservation) => reservation,
            Err(waited) => {
                return Err(Error::Internal(format!(
                    "Memory limit exceeded: no room for {} bytes after waiting {} ms",
                    records_data.len(),
                    waited.as_millis()
                )))
            }
        };

        // Get or create partition state FIRST
        let partition_state = self.get_or_create_partition_state(topic, partition).await?;

        // CRITICAL FIX (v2.2.10): ATOMIC offset allocation to prevent race conditions
        // Problem: Multiple concurrent produce requests could read the same base_offset
        // before any of them updates next_offset, causing duplicate offsets and dropped responses.
        //
        // Solution: Get record count first, then atomically reserve the offset range.
        // This ensures each request gets a unique, non-overlapping offset range.
        

        // Parse incoming base_offset from records_data
        let incoming_base_offset = if records_data.len() >= 8 {
            i64::from_be_bytes([
                records_data[0], records_data[1], records_data[2], records_data[3],
                records_data[4], records_data[5], records_data[6], records_data[7],
            ])
        } else {
            return Err(Error::Protocol("Invalid record batch: too short".into()));
        };

        // Decode batch ONCE to get record count for atomic offset reservation
        let (temp_batch, _) = KafkaRecordBatch::decode(records_data)
            .map_err(|e| Error::Protocol(format!("Failed to decode record batch: {}", e)))?;
        let record_count = temp_batch.records.len() as u64;

        // Idempotence check BEFORE any offsets are reserved.
        //
        // This used to run after the `fetch_add` below. A producer retrying a
        // batch whose response it never got — `REQUEST_TIMED_OUT` under load —
        // had the retry correctly rejected as a duplicate, but only once its
        // offsets were already taken, and nothing gives a reservation back. Each
        // retry left a permanent hole the size of a batch: on a live cluster four
        // retries put a partition 3,405 offsets past the 30,000 records actually
        // produced, so every offset-derived number (end offsets, lag, "records
        // in topic") was wrong while the data itself was fine. Kafka validates
        // producer state before assigning offsets for exactly this reason.
        //
        // Only header fields are read here (producer id/epoch, base sequence,
        // record count), and the base-offset rewrite below changes none of them,
        // so validating the decoded-as-received batch is equivalent to
        // validating the re-encoded one.
        //
        // Control batches (COMMIT/ABORT end-transaction markers) carry the
        // transaction's producer id/epoch but are NOT part of the data sequence
        // space, so they skip it — otherwise a marker's base_sequence would be
        // rejected as a duplicate. The check also advances the tracked sequence in
        // the same lock, and that advance must precede the acks=1/all async
        // early return: an advance placed after the WAL write never runs on that
        // path, and the producer's next batch would be rejected as out of order.
        let is_control_batch = (temp_batch.header.attributes & 0x20) != 0;
        let sequenced = temp_batch.header.producer_id >= 0 && !is_control_batch;
        if sequenced {
            #[cfg(test)]
            tests::pause_before_sequence_check(temp_batch.header.producer_id, temp_batch.header.base_sequence).await;
            // Phase 1, outside the append lock: wait until this batch is next
            // in its producer's sequence. Duplicates are rejected here, so a
            // retry never reserves offsets.
            match self
                .validate_producer_sequence(
                    &temp_batch, topic, partition, transactional_id, SequenceCheck::WaitForTurn,
                )
                .await
            {
                Err(Error::DuplicateSequenceNumber(msg)) if acks == -1 => {
                    return self
                        .answer_duplicate_once_replicated(topic, partition, msg, acks_all_quorum)
                        .await;
                }
                other => {
                    other?;
                }
            }
        }

        // From here until the batch is in the WAL queue, this request holds the
        // partition's append lock, so batches enter the log in offset order.
        //
        // Without it, the offset range was reserved here and the WAL append
        // happened several awaits later. With up to five requests in flight per
        // partition (the Java producer's default), a later range could reach the
        // WAL first, leaving the log holding e.g. 7552 before 7549..7551. Every
        // reader walks the WAL in file order and serves the first batch at or
        // past the requested offset, so a consumer asking for 7549 was handed
        // 7552 and never saw 7549..7551 — records that were acknowledged, are on
        // disk, and that SQL counts, unreachable through Fetch. Measured with a
        // stock producer and no faults at all: max.in.flight=1 lost nothing,
        // max.in.flight=5 lost a few records per 30,000, and whole 148-record
        // batches when produce requests were timing out.
        //
        // Taken AFTER the phase-1 sequence wait, never before: that wait is for
        // an earlier in-flight batch of the same producer, which needs this
        // lock to make progress. Released right after the enqueue (below), so
        // the fsync and the acks=all ISR wait happen outside it and concurrent
        // requests still share a group commit.
        #[cfg(test)]
        tests::pause_before_append_lock(temp_batch.header.producer_id, temp_batch.header.base_sequence, records_data.len()).await;

        // Whether the batch goes to the hot text index: asked before the
        // lock (a cached lookup), its place in that index's order taken
        // under it (below).
        let searchable = self.hot_text_index.is_some() && self.is_topic_searchable(topic).await;

        let append_guard = partition_state.append_lock.lock().await;
        // The lock is FIFO: this batch's offsets now precede any later
        // request's, so the connection's next request may queue for it.
        drop(turn);

        // Phase 2, under the append lock: record the sequence and, right below,
        // reserve the offsets — together, so a producer's batches take offsets
        // in sequence order.
        //
        // Phase 1 alone only ordered the *checks*. Batch N and N+1 of one
        // producer could both pass it and then race for this lock, and when
        // N+1 won it took the lower offsets: the producer's records stored out
        // of order, which idempotence promises cannot happen. Advancing here
        // closes that, and cannot deadlock — N+1 waited in phase 1 holding
        // nothing, and N advances while holding this lock.
        let advance = if sequenced {
            match self
                .validate_producer_sequence(
                    &temp_batch, topic, partition, transactional_id, SequenceCheck::AdvanceNow,
                )
                .await
            {
                Err(Error::DuplicateSequenceNumber(_)) => {
                    // Another request carrying this batch (a resend) passed phase 1
                    // alongside this one and recorded it first. Never wait holding
                    // the append lock: every other write to this partition would
                    // queue behind it. Wait for that request as phase 1 does.
                    drop(append_guard);
                    return match self
                        .validate_producer_sequence(
                            &temp_batch, topic, partition, transactional_id, SequenceCheck::WaitForTurn,
                        )
                        .await
                    {
                        Err(Error::DuplicateSequenceNumber(msg)) if acks == -1 => {
                            self.answer_duplicate_once_replicated(topic, partition, msg, acks_all_quorum).await
                        }
                        Err(e) => Err(e),
                        // The other attempt failed before the log and released the
                        // sequence; this one gave up its place. Retriable.
                        Ok(_) => Err(Error::Internal(format!(
                            "sequence {} of {}-{} released by a failed attempt; resend",
                            temp_batch.header.base_sequence, topic, partition
                        ))),
                    };
                }
                other => other?,
            }
        } else {
            None
        };
        // Until the batch is in the WAL queue, a failure rolls its sequence back
        // (see `CommittingGuard`); resends of it wait for this request to end.
        let mut committing = advance.map(|a| {
            CommittingGuard::register(
                &self.committing_sequences,
                &self.producer_info,
                (temp_batch.header.producer_id, topic.to_string(), partition),
                a,
            )
        });
        #[cfg(test)]
        {
            if sequenced {
                tests::after_sequence_recorded(temp_batch.header.producer_id, temp_batch.header.base_sequence).await?;
            }
        }

        // Offsets are assigned only below the reserve the object store holds
        // (remote stores): this waits for a raise when the log has reached it.
        // Under the append lock: every other write to this partition needs the
        // same raise.
        if let Some(reserve) = self.offset_reserve.get() {
            let end = partition_state.next_offset.load(Ordering::SeqCst) + record_count;
            reserve.admit(topic, partition, end as i64).await;
        }

        // ATOMIC: Reserve offset range in ONE operation (prevents race conditions)
        let base_offset = partition_state.next_offset.fetch_add(record_count, Ordering::SeqCst);
        // The hot text index adds batches in the order of their offsets:
        // this batch's place, taken while the append lock fixes that order
        // (`HotTicket`). Dropped on any way out that does not hand the batch
        // over, which lets later batches through.
        let hot_ticket = match &self.hot_text_index {
            Some(hot) if searchable => Some(hot.ticket(topic, partition)),
            _ => None,
        };

        // Check if we need to modify the batch at all
        let (re_encoded_bytes, kafka_batch) = if incoming_base_offset == base_offset as i64 {
            // Perfect match - store original bytes AS-IS (preserves CRC perfectly)
            debug!(
                "Base offset match ({}) - storing original bytes without modification (byte-perfect CRC preservation)",
                base_offset
            );
            let bytes = Bytes::copy_from_slice(records_data);

            // Reuse the temp_batch we already decoded
            (bytes, temp_batch)
        } else {
            // Offset mismatch - update ONLY base_offset field to preserve CRC
            debug!(
                "Base offset mismatch (incoming={}, assigned={}) - updating base_offset WITHOUT changing CRC",
                incoming_base_offset, base_offset
            );

            // CRITICAL FIX (v1.3.59): the base_offset field (first 8 bytes) is NOT
            // included in the CRC, so it can be rewritten while everything else
            // stays byte-identical.
            //
            // The original note here said the CRC "is calculated from
            // partition_leader_epoch onwards". That is not the Kafka spec, and
            // kafka_records.rs was corrected to start at ATTRIBUTES (offset 21) —
            // the earlier range was self-consistent with this crate's own decoder
            // but made batches Chronik itself emitted look corrupt to real
            // clients. The conclusion above holds under either reading; the
            // reason given for it did not, and RP-3 now relies on the correct one
            // to stamp partition_leader_epoch (offset 12) without re-checksumming.

            // Create a copy and update ONLY the first 8 bytes
            let mut updated_bytes = records_data.to_vec();
            updated_bytes[0..8].copy_from_slice(&(base_offset as i64).to_be_bytes());
            let bytes = Bytes::from(updated_bytes);

            // Decode to get batch metadata (needed for records count, etc.)
            let (kafka_batch, _) = KafkaRecordBatch::decode(&bytes)
                .map_err(|e| Error::Protocol(format!("Failed to decode updated batch: {}", e)))?;

            (bytes, kafka_batch)
        };

        // RP-3: stamp this leader's epoch onto the batch, so the log records the
        // leadership under which each record was written. That history is what
        // lets a follower discover *where* two logs diverged rather than
        // comparing lengths and guessing.
        //
        // Safe against the CRC: Kafka's CRC-32C starts at the attributes field
        // (offset 21), and partition_leader_epoch lives at offset 12 — before the
        // CRC field and outside its input, exactly so a broker can assign it
        // without re-checksumming. This is therefore applied to the same
        // byte-preserved batch the consumer will get back.
        let re_encoded_bytes = self
            .stamp_and_record_leader_epoch(topic, partition, base_offset as i64, re_encoded_bytes)
            .await;

        // (Idempotence was validated above, before the offsets were reserved.)

        // EOS layer 6 (log-derived): update the per-partition transaction index from
        // this batch as it lands in the local log — a transactional data batch opens a
        // transaction (records its first offset → LSO cap), a COMMIT/ABORT control
        // marker closes it. This runs on the partition LEADER (the produce path; EndTxn
        // markers are forwarded here from the coordinator), so the index that serves
        // read_committed fetches on this node is driven by the log, not by an RPC on a
        // possibly-different coordinator node. Followers get the same via replication
        // apply (wal_replication::write_to_wal). Idempotent for data (only the first
        // batch of a transaction sets the first offset).
        let batch_is_transactional = (kafka_batch.header.attributes & 0x10) != 0;
        let batch_producer_id = kafka_batch.header.producer_id;
        let first_record_key = kafka_batch.records.first().and_then(|r| r.key.as_deref());
        self.transaction_index.apply_log_batch(
            topic,
            partition,
            kafka_batch.header.producer_id,
            batch_is_transactional,
            is_control_batch,
            first_record_key,
            base_offset as i64,
        );
        
        // partition_state and base_offset already loaded above (before re-encoding)

        // Assign offsets and prepare records
        let mut records = Vec::with_capacity(kafka_batch.records.len());
        let current_offset = base_offset;
        let mut total_bytes = 0u64;
        
        for (i, kafka_record) in kafka_batch.records.iter().enumerate() {
            let timestamp = kafka_batch.header.base_timestamp + kafka_record.timestamp_delta;
            let record = ProduceRecord {
                offset: (current_offset as i64) + i as i64,
                timestamp,
                key: kafka_record.key.as_ref().map(|k| k.to_vec()),
                value: kafka_record.value.as_ref().map(|v| v.to_vec()).unwrap_or_default(),
            };

            // Trace-level logging only (removed from hot path for performance)
            trace!(
                "Record: topic={} partition={} offset={} value_len={}",
                topic,
                partition,
                record.offset,
                record.value.len()
            );

            total_bytes += record.value.len() as u64;
            if let Some(ref key) = record.key {
                total_bytes += key.len() as u64;
            }
            
            records.push(record);
        }

        let last_offset = (base_offset as i64) + records.len() as i64 - 1;

        // NOTE: next_offset already updated atomically by fetch_add() above (line 1839)

        // CRITICAL FIX (v2.2.7): Removed synchronous metadata update from hot path
        // BEFORE: Every produce waited 150ms for Raft consensus to update high watermark
        // AFTER: Background task syncs watermarks every 5 seconds asynchronously
        // This improves throughput from 6 msg/s to 10,000+ msg/s
        //
        // Watermark persistence strategy:
        // 1. In-memory watermarks updated immediately (above)
        // 2. Background task periodically syncs to Raft metadata store
        // 3. On leader change, watermarks recovered from Raft
        // 4. WAL provides durability for actual message data
        //
        // NOTE: Slight chance of watermark drift on crash (up to 5 seconds)
        // but this is acceptable because:
        // - WAL recovery will rebuild correct watermarks from persisted data
        // - Clients can handle duplicate message delivery (at-least-once semantics)
        // - Performance gain (2500x faster) far outweighs this minor inconsistency risk
        
        // Log batch-level summary (performance-optimized)
        debug!(
            "Batch: topic={} partition={} base_offset={} records={} bytes={}",
            topic, partition, base_offset, records.len(), total_bytes
        );

        // REMOVED: Old Raft data replication code (was behind #[cfg(feature = "raft")])
        // REASON: Raft should ONLY handle metadata (leader election, ISR tracking, assignments)
        // MESSAGE DATA replication is handled by WAL streaming (wal_replication.rs)
        // See docs/HYBRID_CLUSTERING_ARCHITECTURE.md for design rationale
        //
        // Performance: Raft data replication = 2-5K msg/s, WAL streaming = 60K+ msg/s
        //
        // The hybrid design:
        // - Raft: Metadata coordination (data/wal/__meta/)
        // - WAL Streaming: Message data (data/wal/{topic}/{partition}/)

        // CRITICAL (v1.3.47+): Write to WAL BEFORE updating high watermark
        // This ensures durability guarantee - data is persisted before acknowledgment
        // v2.2.0: Parse and serialize ONCE, reuse for both local WAL and replication
        if self.wal_manager.is_none() {
            warn!("WAL manager is None - WAL writes DISABLED! Data will NOT be durable!");
        }

        // DIAGNOSTIC: Verify wal_manager state at runtime
        debug!("🔍 DIAGNOSTIC: wal_manager present: {}, topic: {}, partition: {}",
              self.wal_manager.is_some(), topic, partition);

        // The batch as the WAL holds it, kept for the hot index: its documents
        // are built the way the archive builds them.
        let mut hot_record: Option<chronik_storage::canonical_record::CanonicalRecord> = None;
        if let Some(ref wal_mgr) = self.wal_manager {
            debug!("✅ WAL_MGR_FOUND: Entering WAL write path for topic={} partition={}", topic, partition);
            use chronik_storage::canonical_record::CanonicalRecord;

            // Convert to CanonicalRecord and serialize (ONCE - reused for replication)
            // from_kafka_batch() now automatically preserves compressed_records_wire_bytes
            // for BOTH compressed and uncompressed batches (v2.2.7 fix)
            match CanonicalRecord::from_kafka_batch(&re_encoded_bytes) {
                Ok(mut canonical_record) => {
                    // CRITICAL FIX (Session 24): For v1 MessageSets, recalculate record offsets
                    // because only the first message's offset was updated in wire bytes (line 1157),
                    // leaving subsequent messages with incorrect offsets.
                    if canonical_record.original_v1_wire_format.is_some() {
                        debug!("SESSION24_FIX: v1 MessageSet detected, recalculating record offsets from base_offset={}",
                              canonical_record.base_offset);
                        canonical_record.recalculate_record_offsets();
                    }

                    match canonical_record.to_wal_payload() {
                        Ok(serialized) => {
                            // Enqueue under the partition's append lock, then wait for the fsync
                            // without it: waiting while holding it would make every request to
                            // this partition fsync alone, one after another. acks=0 returns from
                            // the wait at once; acks=1 and acks=all wait for their own commit
                            // receipt, which the commit worker answers right after the fsync.
                            //
                            // acks=1 used to register in a ResponsePipeline instead (v2.2.10, when
                            // waiting here meant holding the lock across the fsync) and was answered
                            // by a task the commit callback spawned. That hand-off left a large
                            // share of acks=1 requests waiting ~17 ms: round trip at 256 B on three
                            // machines over 10 GbE, acks=1 measured 155K msg/s (p90 17 ms), below
                            // acks=all's 249K; on this path it is 276K.
                            let wal_start = Instant::now();
                            debug!("📝 CALLING WAL (sync path): topic={} partition={} base_offset={} acks={}",
                                  topic, partition, base_offset, acks);
                            let commit = match wal_mgr.append_canonical_enqueued(
                                topic.to_string(),
                                partition,
                                serialized,
                                base_offset as i64,
                                last_offset as i64,
                                records.len() as i32,
                                acks
                            ).await {
                                Ok(commit) => {
                                    if let Some(c) = committing.as_mut() {
                                        c.enqueued = true;
                                    }
                                    commit
                                }
                                Err(e) => {
                                    error!("WAL WRITE FAILED (sync path): topic={} partition={} acks={} error={}",
                                           topic, partition, acks, e);
                                    return Err(Error::Internal(format!("WAL write failed: {}", e)));
                                }
                            };
                            drop(append_guard);
                            if let Err(e) = commit.wait().await {
                                error!("WAL WRITE FAILED (sync path, commit): topic={} partition={} acks={} error={}",
                                       topic, partition, acks, e);
                                return Err(Error::Internal(format!("WAL write failed: {}", e)));
                            }

                            let wal_elapsed = wal_start.elapsed();
                            debug!("⏱️  PERF: WAL write (acks={}, sync path): {:?}", acks, wal_elapsed);
                            hot_record = Some(canonical_record);
                        }
                        Err(e) => {
                            error!("WAL SERIALIZATION FAILED: topic={} partition={} error={}", topic, partition, e);
                            return Err(Error::Internal(format!("Serialization failed: {}", e)));
                        }
                    }
                }
                Err(e) => {
                    error!("WAL PARSE FAILED: topic={} partition={} error={}", topic, partition, e);
                    return Err(Error::Protocol(format!("Invalid Kafka batch: {}", e)));
                }
            }
        } else {
            error!("❌ WAL_MGR_NONE: wal_manager is None! topic={} partition={} - WAL WRITES SKIPPED!",
                   topic, partition);
        }
        // Past the WAL block the batch is in the log (or there is no WAL).
        if let Some(c) = committing.as_mut() {
            c.enqueued = true;
        }

        // RP-4: nothing is pushed here. Followers fetch this record from the
        // leader's log (RP-2.4), so the produce path's job ends at the WAL.
        //
        // RP-9: but it does have to say the record EXISTS. A follower parked in
        // a long poll would otherwise find out on the next timer tick, and under
        // `acks=all` that tick is the critical path — every producer is blocked
        // waiting for the follower, so nothing new is written until the previous
        // batch is acknowledged, and the follower's fetch therefore almost
        // always arrives at an idle partition and parks. Waking it here is what
        // turns replication from a timer loop into a round trip.
        if let Some(notify) = self.append_notify.get(&(topic.to_string(), partition)) {
            notify.notify_waiters();
        }

        // v2.2.7 FIX: Removed duplicate buffering code that was always running
        // (lines 1491-1499 were duplicate of lines 1475-1488)

        // Update metrics
        self.metrics.records_produced.fetch_add(records.len() as u64, Ordering::Relaxed);
        self.metrics.bytes_produced.fetch_add(total_bytes, Ordering::Relaxed);
        
        // Index searchable topics (v2.2.16): fire-and-forget shadow into the
        // in-memory hot text index for NRT search. Cold search is served by the
        // WalIndexer's {data_dir}/tantivy_indexes.
        // Both show what a `read_committed` consumer is given: a batch goes
        // on at once, never (a transaction marker, an aborted transaction),
        // or when the open transaction at or below it has ended
        // (`committed_gate`).
        let text = hot_ticket.and_then(|ticket| {
            let record = match hot_record.take() {
                Some(r) => Some(r),
                None => chronik_storage::canonical_record::CanonicalRecord::from_kafka_batch(&re_encoded_bytes).ok(),
            };
            // Without the batch the ticket is dropped, which lets later
            // batches through.
            record.map(|record| (record, ticket))
        });
        // HP-2.3: fire-and-forget enqueue into the hot vector batcher
        let vectors = match self.hot_vector_topic(topic).await {
            Some(embeds) => Self::hot_vector_items(topic, partition, &records, &embeds),
            None => Vec::new(),
        };
        if text.is_some() || !vectors.is_empty() {
            self.hot_shadows.offer(
                topic,
                partition,
                crate::committed_gate::Batch {
                    producer_id: batch_producer_id,
                    is_transactional: batch_is_transactional,
                    is_control: is_control_batch,
                    first_offset: base_offset as i64,
                    last_offset,
                    records: records.len(),
                },
                crate::committed_gate::Shadow { text, vectors },
            );
        }
        // A marker decides what waited for its transaction.
        if is_control_batch {
            self.hot_shadows.release(topic, partition);
        }

        // Handle acknowledgment modes
        debug!("🎯 PRODUCE REQUEST: topic={}, partition={}, acks={}, base_offset={}, last_offset={}",
              topic, partition, acks, base_offset, last_offset);

        match acks {
            0 => {
                // No acknowledgment required, return immediately
                debug!("Acks=0: Returning immediately without waiting for persistence");

                // Update high watermark for acks=0
                // Use fetch_max to prevent backward progression during retries (idempotent)
                let old_watermark = partition_state.high_watermark.load(Ordering::SeqCst) as i64;
                let new_watermark = (last_offset + 1) as i64;
                let prev_watermark = partition_state.high_watermark.fetch_max(new_watermark as u64, Ordering::SeqCst) as i64;

                debug!(
                    "🔥 WATERMARK UPDATE [acks=0]: topic={}, partition={}, old={}, new={}, last_offset={}, actually_updated={}",
                    topic, partition, old_watermark, new_watermark, last_offset, prev_watermark < new_watermark
                );

                // v2.2.7.2: Emit watermark event for < 10ms replication
                self.emit_watermark_event(topic, partition, new_watermark);

                // v2.7.1: Debounced watermark update via WatermarkFlusher.
                // Previously spawned a tokio task per produce; under 10 concurrent
                // producers × N partitions that saturated the runtime and caused
                // acks=1 downstream to time out. `note()` is O(1) synchronous.
                if prev_watermark < new_watermark {
                    self.watermark_flusher.note(topic, partition, new_watermark);
                }
            }
            1 => {
                // The WAL block above waited for this batch's fsync, so it is
                // durable on the leader: advance the high watermark and answer.
                let old_watermark = partition_state.high_watermark.load(Ordering::SeqCst) as i64;
                let new_watermark = (last_offset + 1) as i64;
                let prev_watermark = partition_state.high_watermark.fetch_max(new_watermark as u64, Ordering::SeqCst) as i64;

                debug!(
                    "WATERMARK UPDATE [acks=1]: topic={}, partition={}, old={}, new={}, last_offset={}, actually_updated={}",
                    topic, partition, old_watermark, new_watermark, last_offset, prev_watermark < new_watermark
                );

                self.emit_watermark_event(topic, partition, new_watermark);

                // v2.7.1: Debounced watermark update (see acks=0 branch above).
                if prev_watermark < new_watermark {
                    self.watermark_flusher.note(topic, partition, new_watermark);
                }
            }
            -1 => {
                // v2.2.7 Phase 4: acks=-1 with IsrAckTracker
                // Wait for replication to ISR quorum (leader + majority of followers)
                if let Some(ref tracker) = self.isr_ack_tracker {
                    // Register this produce request for ISR quorum tracking
                    // v2.2.9 Phase 2: Option 4 - Get ISR from metadata_store (WAL-only, no Raft)
                    // Decided before the write (see `acks_all_quorum`), so the
                    // in-sync check and the wait use one reading of the assignment.
                    let quorum_size = acks_all_quorum.unwrap_or(1);

                    // These four lines fire on every `acks=all` produce. They were
                    // `info!` while the path was believed to be rare and broken;
                    // it is now the fast path, so they are `debug!`.
                    debug!(
                        "🎯 acks=-1: About to register wait for {}-{} offset {} (base_offset={}, quorum={})",
                        topic, partition, base_offset, base_offset, quorum_size
                    );

                    let (tx, rx) = tokio::sync::oneshot::channel();
                    // Register on the batch's log end offset (last_offset + 1).
                    //
                    // Followers now ACK their LEO rather than the base offset, so
                    // that ISR lag is comparable to the leader's high watermark
                    // (also an LEO). Both sides must use the same value or quorum
                    // never matches, so this moved in lockstep with WalAckMessage.
                    let ack_offset = last_offset as i64 + 1;
                    tracker.register_wait(
                        topic.to_string(),
                        partition,
                        ack_offset,
                        quorum_size,
                        tx,
                    );

                    debug!(
                        "✅ acks=-1: Registered {}-{} offset {} for ISR quorum tracking (quorum={})",
                        topic, partition, base_offset, quorum_size
                    );

                    // v2.2.7 FIX: Leader always records its own ACK immediately (cluster AND standalone)
                    // In standalone mode (quorum=1), this is the only ACK needed
                    // In cluster mode (quorum=N), leader counts as 1/N ACKs, then waits for followers
                    debug!("🏁 Recording leader self-ACK for {}-{} offset {} (quorum={}/{})",
                        topic, partition, ack_offset, 1, quorum_size);
                    tracker.record_ack(topic, partition, ack_offset, self.config.node_id as u64);

                    // Wait for ISR quorum with configured timeout (default: 30s)
                    match timeout(REPLICATION_TIMEOUT, rx).await {
                        Ok(Ok(Ok(()))) => {
                            debug!(
                                "acks=-1: ISR quorum reached for {}-{} offset {}",
                                topic, partition, last_offset
                            );

                            // Update high watermark after quorum reached
                            // Use fetch_max to prevent backward progression during retries (idempotent)
                            let old_watermark = partition_state.high_watermark.load(Ordering::SeqCst) as i64;
                            let new_watermark = (last_offset + 1) as i64;
                            let prev_watermark = partition_state.high_watermark.fetch_max(new_watermark as u64, Ordering::SeqCst) as i64;

                            // Reaching quorum is the expected outcome, not a warning.
                            debug!(
                                "🔥 WATERMARK UPDATE [acks=-1, quorum reached]: topic={}, partition={}, old={}, new={}, last_offset={}, actually_updated={}",
                                topic, partition, old_watermark, new_watermark, last_offset, prev_watermark < new_watermark
                            );

                            // v2.2.7.2: Emit watermark event for < 10ms replication
                            self.emit_watermark_event(topic, partition, new_watermark);

                            // v2.7.1: Debounced watermark update (see acks=0 branch).
                            if prev_watermark < new_watermark {
                                self.watermark_flusher.note(topic, partition, new_watermark);
                            }
                        }
                        Ok(Ok(Err(e))) => {
                            error!(
                                "acks=-1: ISR quorum failed for {}-{} offset {}: {}",
                                topic, partition, last_offset, e
                            );
                            return Err(Error::Internal(format!("ISR quorum failed: {}", e)));
                        }
                        Ok(Err(_)) => {
                            error!(
                                "acks=-1: ISR quorum channel closed for {}-{} offset {}",
                                topic, partition, last_offset
                            );
                            return Err(Error::Internal("ISR quorum channel closed".into()));
                        }
                        Err(_) => {
                            // RP-1.3: report this as Kafka's NOT_ENOUGH_REPLICAS (19) rather
                            // than a generic internal error. Clients treat 19 as retriable and
                            // back off; an opaque error looks like a broker fault and can send
                            // a producer into a different, less useful recovery path.
                            error!(
                                "acks=-1: ISR quorum timeout for {}-{} offset {} after {:?} — returning NOT_ENOUGH_REPLICAS",
                                topic, partition, last_offset, REPLICATION_TIMEOUT
                            );
                            return Ok(ProduceResponsePartition {
                                index: partition,
                                error_code: chronik_protocol::produce_types::error_codes::NOT_ENOUGH_REPLICAS,
                                base_offset: -1,
                                log_append_time: -1,
                                log_start_offset: 0,
                            });
                        }
                    }
                } else {
                    // No ISR tracker configured (standalone mode or no replication)
                    // Just update high watermark immediately
                    debug!("acks=-1: No ISR tracker, updating high watermark immediately (standalone mode)");
                    // Use fetch_max to prevent backward progression during retries (idempotent)
                    let old_watermark = partition_state.high_watermark.load(Ordering::SeqCst) as i64;
                    let new_watermark = (last_offset + 1) as i64;
                    let prev_watermark = partition_state.high_watermark.fetch_max(new_watermark as u64, Ordering::SeqCst) as i64;

                    debug!(
                        "🔥 WATERMARK UPDATE [acks=-1, no ISR tracker]: topic={}, partition={}, old={}, new={}, last_offset={}, actually_updated={}",
                        topic, partition, old_watermark, new_watermark, last_offset, prev_watermark < new_watermark
                    );

                    // v2.2.7.2: Emit watermark event for < 10ms replication
                    self.emit_watermark_event(topic, partition, new_watermark);
                }
            }
            _ => {
                return Err(Error::Protocol(format!("Invalid acks value: {}", acks)));
            }
        }
        
        // (producer sequence is updated right after validation, above — before the
        // async response path can return early)
        //
        // NOTE: the in-flight memory reservation is released by `_mem_reservation`
        // (RAII) on function exit — success OR any of the 17 `?` early-returns
        // between the reservation and here. Do not release it explicitly here or
        // it double-frees.

        // Keep the raw batch (re-encoded, CRC intact) in the fetch buffer, only
        // for acks=0: its watermark moved above before the WAL wrote the batch,
        // so a fetch may ask for offsets the WAL cannot serve yet. acks=1 and
        // acks=all moved it after the fsync, when the WAL tail cache already
        // holds the batch, and buffering them too only copied every batch under
        // the buffer's one lock for all partitions.
        if let (0, Some(fetch_handler)) = (acks, self.fetch_handler.as_ref()) {
            let high_watermark = partition_state.high_watermark.load(Ordering::Relaxed) as i64;
            let record_count = records.len() as i32;

            tracing::trace!("PRODUCE→BUFFER: Storing raw batch for {}-{}, base_offset={}, last_offset={}, record_count={}, high_watermark={}",
                topic, partition, base_offset, last_offset, record_count, high_watermark);

            if let Err(e) = fetch_handler.update_buffer_with_raw_batch(
                topic,
                partition,
                &re_encoded_bytes,  // Re-encoded bytes with correct CRC!
                base_offset as i64,
                last_offset,
                record_count,
                high_watermark
            ).await {
                warn!("Failed to update fetch handler buffer: {:?}", e);
            } else {
                tracing::trace!("PRODUCE→BUFFER: Successfully stored raw batch for {}-{}", topic, partition);
            }
        }

        // v2.2.0: WAL replication hook already called earlier (after WAL write, before buffering)
        // No need to duplicate the call here

        // Get partition state for response
        let log_start_offset = partition_state.log_start_offset.load(Ordering::Relaxed) as i64;

        // v2.2.7: Leader election is now event-driven (triggered by WAL stream timeouts)
        // No need to record heartbeats from produce path - elections only happen on actual failures

        Ok(ProduceResponsePartition {
            index: partition,
            error_code: ErrorCode::None.code(),
            base_offset: base_offset as i64,
            log_append_time: if (kafka_batch.header.attributes >> 3) & 0b111 == TimestampType::LogAppendTime as u16 {
                kafka_batch.header.max_timestamp
            } else {
                -1
            },
            log_start_offset,
        })
    }
    
    /// Install `state` for `key` unless a state is already there; return the
    /// one that is in the map afterwards, and whether it is ours.
    ///
    /// Every creation path builds its state across awaits (metadata lookups,
    /// a segment writer), so "check, build, insert" lets two callers both
    /// find the slot empty. A plain `insert` then replaces a state that may
    /// already have handed out offsets, and the replacement hands the same
    /// offsets out again: acknowledged records overwritten. Insert-if-absent
    /// is the only safe way in; a losing caller drops what it built.
    fn install_partition_state(
        &self,
        key: (String, i32),
        state: Arc<PartitionState>,
    ) -> (Arc<PartitionState>, bool) {
        match self.partition_states.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(existing) => (Arc::clone(existing.get()), false),
            dashmap::mapref::entry::Entry::Vacant(slot) => {
                slot.insert(Arc::clone(&state));
                (state, true)
            }
        }
    }

    /// Where a partition's log stands when this node holds no in-memory state
    /// for it: `(high watermark, log start offset)`.
    ///
    /// Boot rebuilds state only for partitions the WAL still holds. Once the
    /// indexer has archived a partition and reclaimed its WAL, nothing on this
    /// node describes the partition except the archive and the metadata store,
    /// and the metadata store is not enough: its watermark can lag (a node
    /// that led a partition it had no assignment for never recorded one), and
    /// its segment catalog is written only on the metadata leader. Starting
    /// from either alone hands out offsets the archive already holds — two
    /// records at one offset, the archived one unreachable.
    ///
    /// So the watermark is the highest of the three. The archive never runs
    /// ahead of the log: a truncation cuts it together with the WAL.
    async fn persisted_offsets(&self, topic: &str, partition: i32) -> Result<PersistedOffsets> {
        let archived = self.archived_high_watermark(topic, partition).await;

        let (recorded, log_start_offset) = match self
            .metadata_store
            .get_partition_offset(topic, partition as u32)
            .await?
        {
            Some((hw, lso)) => (hw, lso),
            None => {
                let segments = self.metadata_store.list_segments(topic, Some(partition as u32)).await?;
                let hw = segments.iter().map(|s| s.end_offset + 1).max().unwrap_or(0);
                let lso = segments.iter().map(|s| s.start_offset).min().unwrap_or(0);
                if let Err(e) = self
                    .metadata_store
                    .update_partition_offset(topic, partition as u32, hw.max(archived), lso)
                    .await
                {
                    warn!("Failed to persist initial partition offsets: {:?}", e);
                }
                (hw, lso)
            }
        };

        Ok(PersistedOffsets { recorded, archived, log_start_offset })
    }

    /// One past the last offset this node holds on disk for a partition: its
    /// WAL and its archive, nothing it was told. See `assignment_repair`.
    pub async fn local_log_end_on_disk(&self, topic: &str, partition: i32) -> i64 {
        let wal_end = match &self.wal_manager {
            Some(wal) => match wal.get_max_offset_for_partition(topic, partition).await {
                Ok(Some(max)) => max + 1,
                _ => 0,
            },
            None => 0,
        };
        wal_end.max(self.archived_high_watermark(topic, partition).await)
    }

    /// The lowest offset this node can serve for a partition — its WAL, its raw
    /// archive and the Tantivy archives fetch falls back to, not the log start
    /// it was told — or `None` when it holds nothing.
    ///
    /// The two differ on a replica that lost the start of a partition: before
    /// v2.20.6 a follower handed records from X by a leader claiming its log
    /// began at 0 took X as given and carried on from there, so it held
    /// [X, end) while reporting 0 as its earliest offset, counted as in sync and
    /// could lead. Consumers reading from it then saw nothing below X. This is
    /// what replication compares instead.
    ///
    /// Cached for a minute: it is asked for every followed partition on every
    /// fetch, and only truncation (which calls `forget_held_log_start`) or the
    /// archive's own trimming below the log start can move it.
    pub async fn held_log_start(&self, topic: &str, partition: i32) -> Option<i64> {
        const TTL: std::time::Duration = std::time::Duration::from_secs(60);
        let key = (topic.to_string(), partition);
        if let Some(entry) = self.held_start_cache.get(&key) {
            if entry.1.elapsed() < TTL {
                return entry.0;
            }
        }
        let archived = chronik_storage::archive::archived_low_watermark(
            self.storage.as_ref(),
            self.archive_index.get(),
            topic,
            partition,
        )
        .await;
        let in_wal = match &self.wal_manager {
            Some(wal) => wal
                .read_from_bounded(topic, partition, 0, 1, 1)
                .await
                .ok()
                .and_then(|records| records.first().map(|r| r.get_base_offset())),
            None => None,
        };
        let held = match (archived, in_wal) {
            (Some(a), Some(w)) => Some(a.min(w)),
            (a, w) => a.or(w),
        };
        self.held_start_cache.insert(key, (held, Instant::now()));
        held
    }

    /// One past the last offset of a partition's log, if this node has state
    /// for it. Never creates the state.
    pub fn log_end_if_held(&self, topic: &str, partition: i32) -> Option<i64> {
        self.partition_states
            .get(&(topic.to_string(), partition))
            .map(|state| state.next_offset.load(Ordering::SeqCst) as i64)
    }

    /// Attach the offset reserve; see `offset_reserve`.
    pub fn attach_offset_reserve(&self, reserve: Arc<crate::offset_reserve::OffsetReserve>) {
        let _ = self.offset_reserve.set(reserve);
    }

    /// Attach the deleted topics this node is purging; see `topic_purges`.
    pub fn attach_topic_purges(&self, purges: Arc<crate::topic_purges::TopicPurges>) {
        let _ = self.topic_purges.set(purges);
    }

    /// Wait while this node still purges a deleted topic of this name, at
    /// most [`crate::topic_purges::MAX_WAIT`]. Returns whether the name is
    /// free: `false` means the caller must not touch the partition yet (it
    /// answers a retriable error).
    /// Whether this node is still purging a deleted topic of this name.
    pub fn is_purging(&self, topic: &str) -> bool {
        self.topic_purges.get().is_some_and(|p| p.is_held(topic))
    }

    /// See `topic_purges`; `None` before the deletion cleanup is wired.
    pub fn topic_purges(&self) -> Option<&Arc<crate::topic_purges::TopicPurges>> {
        self.topic_purges.get()
    }

    pub async fn wait_until_purged(&self, topic: &str) -> bool {
        match self.topic_purges.get() {
            Some(purges) => purges.wait_free(topic, crate::topic_purges::MAX_WAIT).await,
            None => true,
        }
    }

    /// First boot after a restore from the object store
    /// (`metadata_dr::restore_if_blank`, single node): continue every
    /// partition above the offsets handed out before the disk was lost, and
    /// say which offsets went with it.
    ///
    /// The log this node has again ends where its archive does. Its recorded
    /// high watermark (from the restored image, up to an upload interval old)
    /// and the offset reserves of every node say how far offsets were handed
    /// out: the partition continues at the highest of them, and what lies
    /// between is a gap in the offsets, never a second record at one.
    pub async fn continue_after_restore(&self, floors: &crate::offset_reserve::Reserves) -> Result<()> {
        let floor_of: HashMap<(&str, i32), i64> =
            floors.partitions.iter().map(|(t, p, o)| ((t.as_str(), *p), *o)).collect();
        let (mut partitions, mut gaps) = (0usize, 0usize);
        for topic in self.metadata_store.list_topics().await? {
            for partition in 0..topic.config.partition_count as i32 {
                partitions += 1;
                let archived = self.archived_high_watermark(&topic.name, partition).await;
                let (recorded, log_start) = self
                    .metadata_store
                    .get_partition_offset(&topic.name, partition as u32)
                    .await?
                    .unwrap_or((0, 0));
                let floor = floor_of.get(&(topic.name.as_str(), partition)).copied().unwrap_or(0);
                let resume = recorded.max(floor).max(archived);
                if resume > recorded {
                    self.metadata_store
                        .update_partition_offset(&topic.name, partition as u32, resume, log_start)
                        .await?;
                }
                if resume > archived {
                    gaps += 1;
                    warn!(
                        "{}-{}: restored from the object store, which holds its records up to offset {}. \
                         Offsets {}..{} were handed out or reserved before the disk was lost (high watermark \
                         recorded in the backup: {}; offset reserve: {}): records acknowledged there are \
                         lost. New records continue at offset {}, so no offset is used twice.",
                        topic.name, partition, archived, archived, resume, recorded, floor, resume
                    );
                }
            }
        }
        if gaps > 0 {
            warn!(
                "After the restore: {gaps} of {partitions} partition(s) continue above offsets that were not archived \
                 (see the lines above); the others lost nothing"
            );
        } else {
            info!("After the restore: all {partitions} partition(s) continue where their archive ends; nothing was lost");
        }
        Ok(())
    }

    /// Attach the Tantivy archive catalogue; see `archive_index`.
    pub fn attach_archive_index(&self, index: Arc<chronik_storage::SegmentIndex>) {
        let _ = self.archive_index.set(index);
    }

    /// Drop the cached `held_log_start` after this node's copy changed shape.
    pub fn forget_held_log_start(&self, topic: &str, partition: i32) {
        self.held_start_cache.remove(&(topic.to_string(), partition));
    }

    /// Drop everything this node remembers about a deleted topic: partition
    /// offsets, cached archive watermarks, leader-epoch history. A topic
    /// recreated under the same name is a new log; inheriting the old one's
    /// next offset or epochs would start it in the middle of a history it
    /// never had.
    /// The topic config generation, read before a cached setting is looked
    /// up: an entry read in an older one is stale.
    fn topic_config_generation(&self) -> u64 {
        self.topic_config_generation.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The catalog applied a change to a topic (created, config changed,
    /// deleted) or announces everything again: cached topic settings read
    /// before it no longer hold. The catalog state is applied before its
    /// change is announced, so a lookup in the new generation reads the new
    /// settings, and one that began before the change stores its answer under
    /// the old generation, which no lookup takes.
    pub fn topic_configs_changed(&self) {
        self.topic_config_generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    pub fn forget_topic(&self, topic: &str) {
        self.topic_configs_changed();
        if let Some(hot) = &self.hot_text_index {
            hot.forget_topic(topic);
        }
        self.partition_states.retain(|key, _| key.0 != topic);
        self.archived_hwm_cache.retain(|key, _| key.0 != topic);
        self.held_start_cache.retain(|key, _| key.0 != topic);
        self.leader_epochs.forget_topic(topic);
        self.transaction_index.forget_topic(topic);
        self.hot_shadows.forget_topic(topic);
        if let Some(reserve) = self.offset_reserve.get() {
            reserve.forget_topic(topic);
        }
    }

    /// Drop what this node remembers about one partition whose copy it no
    /// longer holds (`deleted_topics::TopicPurge::purge_partition`): offsets
    /// (in memory and recorded, back to 0, so a copy placed here again
    /// fetches from the leader's start instead of resuming past a hole),
    /// cached watermarks, epochs, producer sequences, hot index entries.
    pub async fn forget_partition(&self, topic: &str, partition: i32) {
        if let Some(hot) = &self.hot_text_index {
            hot.forget_partition(topic, partition);
        }
        let key = (topic.to_string(), partition);
        self.partition_states.remove(&key);
        self.archived_hwm_cache.remove(&key);
        self.held_start_cache.remove(&key);
        self.leader_epochs.forget_partition(topic, partition);
        self.transaction_index.forget_partition(topic, partition);
        self.hot_shadows.forget_partition(topic, partition);
        if let Some(reserve) = self.offset_reserve.get() {
            reserve.forget_partition(topic, partition);
        }
        self.rebuild_producer_state(topic, partition).await;
        if let Err(e) = self.metadata_store.update_partition_offset(topic, partition as u32, 0, 0).await {
            warn!("{}-{}: could not reset the recorded offsets of a removed copy: {:?}", topic, partition, e);
        }
    }

    /// One past the highest offset this node's archive holds for a partition.
    ///
    /// Cached for a few seconds: the accessors that need it sit on the fetch
    /// path, which a long poll re-evaluates every 10ms, and the archive can be
    /// an S3 listing. Staleness is harmless — the archive only grows between
    /// truncations, and a truncation leaves in-memory state that answers first.
    async fn archived_high_watermark(&self, topic: &str, partition: i32) -> i64 {
        const TTL: std::time::Duration = std::time::Duration::from_secs(5);
        let key = (topic.to_string(), partition);
        let fresh = self
            .archived_hwm_cache
            .get(&key)
            .and_then(|entry| (entry.1.elapsed() < TTL).then_some(entry.0));
        if let Some(hwm) = fresh {
            return hwm;
        }
        let hwm = chronik_storage::archive::archived_high_watermark(self.storage.as_ref(), topic, partition).await;
        self.archived_hwm_cache.insert(key, (hwm, Instant::now()));
        hwm
    }

    /// Get or create partition state
    async fn get_or_create_partition_state(
        &self,
        topic: &str,
        partition: i32,
    ) -> Result<Arc<PartitionState>> {
        let key = (topic.to_string(), partition);

        // Fast path - check if already exists
        if let Some(state) = self.partition_states.get(&key) {
            return Ok(Arc::clone(state.value()));
        }

        // Slow path: build a state, then install it only if no concurrent
        // caller got there first (see `install_partition_state`).

        // Check if partition exists by checking topic metadata
        let topic_meta = self.metadata_store
            .get_topic(topic)
            .await?
            .ok_or_else(|| Error::Internal(format!("Topic {} not found", topic)))?;
        
        if partition as u32 >= topic_meta.config.partition_count {
            return Err(Error::Internal(format!("Partition {} does not exist for topic {}", partition, topic)));
        }
        
        // Create segment writer
        let _segment_path = format!("{}/{}/partition-{}", self.config.storage_config.segment_writer_config.data_dir.to_string_lossy(), topic, partition);
        let writer = Arc::new(Mutex::new(
            SegmentWriter::new(
                self.config.storage_config.segment_writer_config.clone(),
            ).await?
        ));
        
        let persisted = self.persisted_offsets(topic, partition).await?;
        if persisted.archived > persisted.recorded {
            warn!(
                "{}-{}: the metadata store records a high watermark of {}, but this node's archive \
                 holds records through {} — resuming from {} so no archived offset is reused",
                topic, partition, persisted.recorded, persisted.archived - 1, persisted.archived
            );
        }
        let (high_watermark, log_start_offset) = (persisted.high_watermark(), persisted.log_start_offset);

        let now = Instant::now();
        let state = Arc::new(PartitionState {
            next_offset: AtomicU64::new(high_watermark as u64),
            high_watermark: AtomicU64::new(high_watermark as u64),
            log_start_offset: AtomicU64::new(log_start_offset as u64),
            current_writer: writer,
            segment_created: AtomicU64::new(0),
            start_time: now,
            segment_size: AtomicU64::new(0),
            append_lock: Mutex::new(()),
        });

        let (state, _) = self.install_partition_state(key, state);
        Ok(state)
    }
    
    /// Validate producer sequence for idempotence
    /// Whether a batch of the same producer with a lower sequence is still in
    /// `produce_to_partition` for this partition, and `hard_deadline` has not
    /// passed. Such a batch either advances the sequence or fails; waiting for
    /// it is what Kafka's one-request-at-a-time connections give for free.
    fn earlier_batch_in_flight(
        &self,
        batch: &KafkaRecordBatch,
        topic: &str,
        partition: i32,
        hard_deadline: Instant,
    ) -> bool {
        if Instant::now() >= hard_deadline {
            return false;
        }
        let key = (batch.header.producer_id, topic.to_string(), partition);
        self.in_flight_sequences
            .get(&key)
            .map(|seqs| seqs.iter().any(|s| *s < batch.header.base_sequence))
            .unwrap_or(false)
    }

    /// Whether a batch of this producer covering any of `batch`'s sequences
    /// has recorded them and its request is still under way.
    fn original_still_committing(&self, batch: &KafkaRecordBatch, topic: &str, partition: i32) -> bool {
        let first = batch.header.base_sequence;
        let last = first + batch.records.len().max(1) as i32 - 1;
        let key = (batch.header.producer_id, topic.to_string(), partition);
        self.committing_sequences
            .get(&key)
            .map(|batches| batches.iter().any(|(b, l)| *b <= last && *l >= first))
            .unwrap_or(false)
    }

    async fn validate_producer_sequence(
        &self,
        batch: &KafkaRecordBatch,
        topic: &str,
        partition: i32,
        transactional_id: Option<&str>,
        mode: SequenceCheck,
    ) -> Result<Option<SequenceAdvance>> {
        if !self.config.enable_idempotence {
            return Ok(None);
        }
        
        // Bounded wait for the expected sequence.
        //
        // Idempotent producers keep up to max.in.flight (5 by default) batches in
        // flight per partition, and the connection handler spawns a task per request
        // (responses are ordered, but the handler *logic* runs concurrently). So a
        // later batch — higher base_sequence — can reach validation before an
        // earlier in-flight batch for the same (producer, partition). Rejecting
        // immediately with OutOfOrderSequence is FATAL for a transactional producer
        // (it aborts the whole transaction), and was observed intermittently on a
        // 1000-record transaction under concurrent load. Instead, wait briefly for
        // the earlier batch to advance the tracked sequence: it has no dependency on
        // us, makes progress independently, and the reorder resolves within a few ms.
        // The in-order case takes the fast path on the first iteration.
        //
        // validate + advance happen in ONE write-lock critical section so they are
        // atomic (a separate advance call was a second race window).
        let key = (topic.to_string(), partition);
        // The grace window covers an earlier batch that has not reached
        // `produce_to_partition` yet; past it, waiting continues only while
        // an earlier batch is known to be in progress, and never beyond what a
        // request may take.
        let deadline = Instant::now() + std::time::Duration::from_millis(500);
        let hard_deadline = Instant::now() + std::time::Duration::from_millis(self.config.request_timeout_ms.max(1000));
        loop {
            {
                let mut producers = self.producer_info.write().await;

                let producer_info = producers.entry(batch.header.producer_id).or_insert_with(|| {
                    ProducerInfo {
                        producer_epoch: batch.header.producer_epoch,
                        sequence_numbers: HashMap::new(),
                        transactional_id: transactional_id.map(String::from),
                        last_activity: Instant::now(),
                    }
                });

                // Validate producer epoch
                if producer_info.producer_epoch != batch.header.producer_epoch {
                    if batch.header.producer_epoch < producer_info.producer_epoch {
                        return Err(Error::InvalidProducerEpoch("Producer epoch does not match".to_string()));
                    }
                    // Newer epoch, reset state
                    producer_info.producer_epoch = batch.header.producer_epoch;
                    producer_info.sequence_numbers.clear();
                }

                // Validate transactional ID
                if let Some(txn_id) = transactional_id {
                    if let Some(ref existing_txn_id) = producer_info.transactional_id {
                        if existing_txn_id != txn_id {
                            return Err(Error::InvalidTransactionState("Producer is not in a transaction".to_string()));
                        }
                    } else {
                        producer_info.transactional_id = Some(txn_id.to_string());
                    }
                }

                let expected_sequence = producer_info.sequence_numbers
                    .get(&key)
                    .map(|&seq| seq + 1)
                    .unwrap_or(0);

                if batch.header.base_sequence < expected_sequence {
                    // A duplicate of a batch whose request is still under way
                    // (see `CommittingSequences`): wait for it to end. It
                    // either wrote the records, or failed before the log and
                    // rolled the sequence back, so this batch is next.
                    if mode == SequenceCheck::WaitForTurn
                        && self.original_still_committing(batch, topic, partition) {
                            if Instant::now() >= hard_deadline {
                                // Not a duplicate answer: that is success to the
                                // client, and the original may still fail.
                                return Err(Error::Internal(format!(
                                    "original of sequence {} for {}-{} still in progress",
                                    batch.header.base_sequence, topic, partition
                                )));
                            }
                            drop(producers);
                            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                            continue;
                        }
                    // Duplicate (already applied).
                    warn!(
                        "Duplicate sequence number detected: producer={}, topic={}, partition={}, expected={}, received={}",
                        batch.header.producer_id, topic, partition, expected_sequence, batch.header.base_sequence
                    );
                    self.metrics.duplicate_records.fetch_add(batch.records.len() as u64, Ordering::Relaxed);
                    return Err(Error::DuplicateSequenceNumber(format!("Duplicate sequence: {}", batch.header.base_sequence)));
                } else if batch.header.base_sequence == expected_sequence {
                    if mode == SequenceCheck::WaitForTurn {
                        // Our turn — but only record it under the append lock,
                        // together with the offsets, so the two orders agree.
                        return Ok(None);
                    }
                    // In order — advance the tracked sequence atomically (same lock).
                    let last_sequence = batch.header.base_sequence + batch.records.len() as i32 - 1;
                    let previous = producer_info.sequence_numbers.insert(key, last_sequence);
                    producer_info.last_activity = Instant::now();
                    return Ok(Some(SequenceAdvance { base: batch.header.base_sequence, last: last_sequence, previous }));
                }
                // base_sequence > expected_sequence: an earlier batch is still in
                // flight. Release the lock (end of scope) and wait for it.
            }

            if mode == SequenceCheck::AdvanceNow {
                // Never wait here: the caller holds the partition's append lock,
                // which is exactly what the earlier batch needs to advance.
                return Err(Error::OutOfOrderSequenceNumber(format!(
                    "Out of order sequence: producer={}, topic={}, partition={}, got={}",
                    batch.header.producer_id, topic, partition, batch.header.base_sequence
                )));
            }

            if Instant::now() >= deadline && !self.earlier_batch_in_flight(batch, topic, partition, hard_deadline) {
                // No earlier batch of this producer is in progress (or one has
                // been for longer than a request may take) — genuinely out of
                // order. This is the correct terminal error.
                return Err(Error::OutOfOrderSequenceNumber(format!(
                    "Out of order sequence after wait: producer={}, topic={}, partition={}, got={}",
                    batch.header.producer_id, topic, partition, batch.header.base_sequence
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }
    
    /// Send records to indexing pipeline
    /// Attach the hot text index so produce writes shadow into it.
    /// HP-1.2. Called once at builder-init time.
    pub fn set_hot_text_index(&mut self, index: Arc<HotTextIndex>) {
        info!("Setting HotTextIndex for ProduceHandler — NRT search enabled");
        self.hot_shadows.set_hot_text(index.clone());
        self.hot_text_index = Some(index);
    }

    /// Attach the shared batcher-handle slot. HP-2.3. The slot may be empty
    /// at this point — main.rs will populate it once the embedder is built.
    pub fn set_hot_vector_batcher_slot(
        &mut self,
        slot: Arc<std::sync::OnceLock<MicroBatcherHandle>>,
    ) {
        info!("Wired HotVectorBatcher slot for ProduceHandler");
        self.hot_shadows.set_hot_vectors(slot.clone());
        self.hot_vector_batcher = Some(slot);
    }

    /// HP-2.3: What the hot path embeds of a topic's records, when it has
    /// vector search enabled AND the hot-path (NRT) enqueue is enabled for
    /// it. Users opt out of the hot
    /// path per-topic via `vector.hot.enabled=false` — cold-path embedding
    /// still runs on the WalIndexer cadence. HP-2 follow-up B.
    ///
    /// Best-effort: if the metadata call fails the request is simply not
    /// enqueued (cold path still embeds it later).
    /// Cached, 60s TTL — mirrors [`Self::is_topic_searchable`], including its
    /// rule about not caching a miss.
    ///
    /// This ran uncached on every produce: `get_topic` against the metadata
    /// store, which fetches and clones a whole `TopicMetadata` to read two
    /// booleans that change roughly never. `is_topic_searchable` right next to
    /// it had been cached since v2.2.16; this one was simply missed.
    async fn hot_vector_topic(&self, topic: &str) -> Option<Arc<HotVectorTopic>> {
        const CACHE_TTL_SECS: u64 = 60;

        let generation = self.topic_config_generation();
        if let Some(entry) = self.vector_topic_cache.get(topic) {
            let (embeds, last_updated, read_in) = &*entry;
            if *read_in == generation && last_updated.elapsed().as_secs() < CACHE_TTL_SECS {
                return embeds.clone();
            }
        }

        match self.metadata_store.get_topic(topic).await {
            Ok(Some(meta)) => {
                let embeds = (meta.config.is_vector_enabled() && meta.config.is_vector_hot_enabled())
                    .then(|| HotVectorTopic::of(topic, &meta.config.config))
                    .flatten()
                    .map(Arc::new);
                // Only cache a hit. Caching a miss would pin `false` for 60s
                // against a topic that auto-create is about to bring into
                // existence with vectors enabled — the same race
                // `is_topic_searchable` avoids.
                self.vector_topic_cache
                    .insert(topic.to_string(), (embeds.clone(), std::time::Instant::now(), generation));
                embeds
            }
            _ => None,
        }
    }

    /// A batch read back from the WAL at boot whose transaction is still
    /// open, or that lies behind one: it reaches the hot text index when
    /// that ends, like a batch produced now. Call in offset order.
    pub fn shadow_recovered_batch(
        &self,
        topic: &str,
        partition: i32,
        record: chronik_storage::canonical_record::CanonicalRecord,
    ) {
        let Some(hot) = &self.hot_text_index else { return };
        let (Some(first), Some(last)) = (record.records.first(), record.records.last()) else { return };
        let batch = crate::committed_gate::Batch {
            producer_id: record.producer_id,
            is_transactional: record.is_transactional,
            is_control: record.is_control,
            first_offset: first.offset,
            last_offset: last.offset,
            records: record.records.len(),
        };
        let ticket = hot.ticket(topic, partition);
        self.hot_shadows.offer(
            topic,
            partition,
            batch,
            crate::committed_gate::Shadow { text: Some((record, ticket)), vectors: Vec::new() },
        );
    }

    /// What the hot vector micro-batcher gets of a batch: each record's text
    /// as the topic's `vector.field` names it, for the topic's embedder, cut
    /// to its input budget — what the indexer embeds of it (the cold path
    /// embeds from the WAL whatever never reaches the hot index).
    fn hot_vector_items(
        topic: &str,
        partition: i32,
        records: &[ProduceRecord],
        embeds: &HotVectorTopic,
    ) -> Vec<PendingEmbed> {
        records
            .iter()
            .filter_map(|r| {
                let mut text = chronik_embeddings::text_to_embed(&embeds.field, r.key.as_deref(), Some(&r.value))?;
                chronik_embeddings::fit_input(embeds.embedder.as_ref(), &mut text);
                Some(PendingEmbed {
                    topic: topic.to_string(),
                    partition,
                    offset: r.offset,
                    text,
                    embedder: Arc::clone(&embeds.embedder),
                    produce_timestamp_ms: r.timestamp,
                })
            })
            .collect()
    }

    /// Check and rotate segments if needed
    async fn check_and_rotate_segments(&self) -> Result<()> {
        for ((topic, partition), state) in self.partition_snapshot() {
            let (topic, partition, state) = (&topic, &partition, &state);
            let segment_created_ms = state.segment_created.load(Ordering::Relaxed);
            let segment_age = Duration::from_millis(
                Instant::now().duration_since(state.start_time).as_millis() as u64 - segment_created_ms
            );
            let seg_size = state.segment_size.load(Ordering::Relaxed);
            // Only rotate on the AGE threshold when the segment actually holds
            // data. Previously an idle topic rotated an EMPTY segment every
            // MAX_SEGMENT_AGE (~30s) unconditionally — with many topics (e.g.
            // per-conversation memory topics) that floods the WalIndexer with
            // tens of thousands of empty sealed segments, so it falls hours
            // behind and freshly-produced records aren't indexed/searchable
            // within the readiness window (recall silently returns 0).
            let should_rotate = seg_size >= MAX_SEGMENT_SIZE
                || (seg_size > 0 && segment_age >= MAX_SEGMENT_AGE);

            if should_rotate {
                // Create new segment writer
                let _segment_path = format!("{}/{}/partition-{}", 
                    self.config.storage_config.segment_writer_config.data_dir.to_string_lossy(), topic, partition);
                    
                let new_writer = SegmentWriter::new(
                    self.config.storage_config.segment_writer_config.clone(),
                ).await?;
                
                // Replace writer
                *state.current_writer.lock().await = new_writer;
                state.segment_size.store(0, Ordering::SeqCst);
                state.segment_created.store(
                    Instant::now().duration_since(state.start_time).as_millis() as u64,
                    Ordering::SeqCst
                );
                
                self.metrics.segments_created.fetch_add(1, Ordering::Relaxed);
                
                info!("Rotated segment for {}-{}", topic, partition);
            }
        }
        
        Ok(())
    }
    
    /// Auto-create a topic with default settings
    ///
    /// This method creates a topic and automatically creates Raft replicas if Raft is enabled.
    /// Should be called by both ProduceHandler internally and by KafkaProtocolHandler.
    pub async fn auto_create_topic(&self, topic_name: &str) -> Result<chronik_common::metadata::TopicMetadata> {
        let start_time = Instant::now();
        
        // Validate topic name according to Kafka rules
        if !Self::is_valid_topic_name(topic_name) {
            self.metrics.topic_creation_invalid_names.fetch_add(1, Ordering::Relaxed);
            warn!("Rejected auto-creation of topic with invalid name: '{}'", topic_name);
            return Err(Error::Protocol(format!("Invalid topic name: '{}'. Topic names must be 1-249 characters, containing only letters, numbers, dots, hyphens, and underscores", topic_name)));
        }
        
        // Check topic creation policy (reserved names)
        if Self::is_reserved_topic_name(topic_name) {
            self.metrics.topic_creation_invalid_names.fetch_add(1, Ordering::Relaxed);
            warn!("Rejected auto-creation of reserved topic: '{}'", topic_name);
            return Err(Error::Protocol(format!("Cannot auto-create reserved topic: '{}'", topic_name)));
        }

        // A node that is booting, or has lost touch with the catalog leader,
        // has not seen everything: "I do not have this topic" is not "this
        // topic does not exist". Clients retry; by then the catalog has
        // caught up and either has the topic or creates it once.
        if let Some(ref catalog) = self.raft_cluster {
            if !catalog.is_caught_up() {
                debug!("Not auto-creating '{}': catalog not caught up", topic_name);
                return Err(Error::NotReady(format!(
                    "cluster catalog not caught up; '{}' cannot be auto-created yet",
                    topic_name
                )));
            }
        }

        // Check if there's already an in-flight creation request for this topic
        let creation_lock = {
            let cache = self.topic_creation_cache.read().await;
            if let Some(existing_lock) = cache.get(topic_name) {
                Arc::clone(existing_lock)
            } else {
                drop(cache);
                // Need to create a new lock
                let mut cache = self.topic_creation_cache.write().await;
                // Double-check after acquiring write lock
                if let Some(existing_lock) = cache.get(topic_name) {
                    Arc::clone(existing_lock)
                } else {
                    let new_lock = Arc::new(Mutex::new(None));
                    cache.insert(topic_name.to_string(), Arc::clone(&new_lock));
                    new_lock
                }
            }
        };
        
        // Try to acquire the creation lock for this topic
        let mut creation_result = creation_lock.lock().await;
        
        // If another thread already completed the creation, return that result
        if let Some(ref metadata) = *creation_result {
            self.metrics.topic_creation_concurrent_attempts.fetch_add(1, Ordering::Relaxed);
            info!("Topic '{}' creation already completed by another thread", topic_name);
            return Ok(metadata.clone());
        }
        
        // We are the first to attempt creation for this topic
        info!("Starting auto-creation of topic '{}' with {} partitions and replication factor {}", 
            topic_name, self.config.num_partitions, self.config.default_replication_factor);
        
        // Create topic configuration with defaults
        let topic_config = chronik_common::metadata::TopicConfig {
            partition_count: self.config.num_partitions,
            replication_factor: self.config.default_replication_factor,
            retention_ms: Some(7 * 24 * 60 * 60 * 1000), // 7 days
            segment_bytes: 1024 * 1024 * 1024, // 1GB
            config: std::collections::HashMap::new(),
        };
        
        // Attempt to create the topic.
        //
        // `auto_create_topic`, not `create_topic`: this config is a guess made
        // because a client named a topic that does not exist, and the store
        // records that so a later explicit `CreateTopics` wins over it — and,
        // more importantly, so this never overwrites one. The default carries 3
        // partitions, which used to silently widen a topic someone had created
        // with `--partitions 1`.
        let result = match self.metadata_store.auto_create_topic(topic_name, topic_config).await {
            Ok(metadata) => {
                // The catalog placed the replicas when it applied the create.
                let elapsed = start_time.elapsed();
                self.metrics.topics_auto_created.fetch_add(1, Ordering::Relaxed);
                
                info!("Successfully auto-created topic '{}' with {} partitions and replication factor {} in {:?}", 
                    topic_name, 
                    self.config.num_partitions, 
                    self.config.default_replication_factor,
                    elapsed);
                
                // Store successful result for other waiting threads
                *creation_result = Some(metadata.clone());
                
                // Clean up the cache entry after a delay to prevent memory growth
                let cache = Arc::clone(&self.topic_creation_cache);
                let topic_name_owned = topic_name.to_string();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    let mut cache = cache.write().await;
                    cache.remove(&topic_name_owned);
                });
                
                Ok(metadata)
            }
            Err(chronik_common::metadata::MetadataError::AlreadyExists(_)) => {
                // Topic was created concurrently by another server/process, try to fetch it
                self.metrics.topic_creation_concurrent_attempts.fetch_add(1, Ordering::Relaxed);
                info!("Topic '{}' already exists (created by another process), fetching metadata", topic_name);
                
                match self.metadata_store.get_topic(topic_name).await? {
                    Some(metadata) => {
                        let elapsed = start_time.elapsed();
                        info!("Successfully fetched existing topic '{}' metadata in {:?}", topic_name, elapsed);
                        
                        // Store successful result for other waiting threads
                        *creation_result = Some(metadata.clone());
                        
                        // Clean up the cache entry after a delay
                        let cache = Arc::clone(&self.topic_creation_cache);
                        let topic_name_owned = topic_name.to_string();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            let mut cache = cache.write().await;
                            cache.remove(&topic_name_owned);
                        });
                        
                        Ok(metadata)
                    }
                    None => {
                        self.metrics.topic_creation_errors.fetch_add(1, Ordering::Relaxed);
                        error!("Topic '{}' reported as existing but cannot be fetched from metadata store", topic_name);
                        Err(Error::Internal(format!("Topic '{}' exists but cannot be fetched", topic_name)))
                    }
                }
            }
            Err(e) => {
                let elapsed = start_time.elapsed();
                self.metrics.topic_creation_errors.fetch_add(1, Ordering::Relaxed);
                error!("Failed to auto-create topic '{}' after {:?}: {:?}", topic_name, elapsed, e);
                
                // On error, we don't store anything - let the next thread retry
                // But we should still clean up the cache entry
                let cache = Arc::clone(&self.topic_creation_cache);
                let topic_name_owned = topic_name.to_string();
                tokio::spawn(async move {
                    // Shorter timeout for errors to allow retries sooner
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let mut cache = cache.write().await;
                    cache.remove(&topic_name_owned);
                });
                
                Err(Error::Internal(format!("Topic auto-creation failed: {}", e)))
            }
        };
        
        result
    }

    /// Validate topic name according to Kafka rules
    fn is_valid_topic_name(name: &str) -> bool {
        // Kafka topic naming rules:
        // - Length between 1 and 249 characters
        // - Contain only alphanumeric, '.', '_', and '-'
        // - Cannot be "." or ".."
        
        if name.is_empty() || name.len() > 249 {
            return false;
        }
        
        if name == "." || name == ".." {
            return false;
        }
        
        name.chars().all(|c| c.is_alphanumeric() || c == '.' || c == '_' || c == '-')
    }
    
    /// Check if topic name is reserved
    fn is_reserved_topic_name(name: &str) -> bool {
        // Reserved topic names that should not be auto-created
        matches!(name, 
            "__consumer_offsets" | 
            "__transaction_state" |
            "__cluster_metadata" |
            "__telemetry" |
            "__schemas"
        ) || name.starts_with("__")  // All topics starting with __ are considered internal
    }
    
    /// Get current metrics
    #[cfg(test)]
    pub fn metrics(&self) -> &ProduceMetrics {
        &self.metrics
    }
    
    /// Shutdown the handler gracefully
    pub async fn shutdown(&self) -> Result<()> {
        self.running.store(false, Ordering::SeqCst);

        info!("Produce handler shutdown complete");
        Ok(())
    }
    
    /// Shared per-partition transaction index (EOS layer 6). Used by the EndTxn
    /// handler to resolve transactions and by the fetch path to compute the LSO
    /// and aborted-transactions list for read_committed.
    pub fn transaction_index(&self) -> &Arc<crate::transaction_index::TransactionIndex> {
        &self.transaction_index
    }

    /// Record a producer's batch as it lands in this node's log by another
    /// path than a produce (replication, boot replay): its epoch and last
    /// sequence for the partition, exactly as the leader recorded them when
    /// it accepted the batch.
    ///
    /// Without it the sequences lived only in the memory of the leader that
    /// accepted them. A new leader after a failover, or a broker after a
    /// restart, knew nothing of the producer: a resend of a batch already in
    /// the log was written again, and the producer's next batch was refused
    /// as out of order (`tests/cluster/e2e/idem_producer_failover.sh`).
    pub async fn observe_producer_batch(&self, topic: &str, partition: i32, batch: LogProducerBatch) {
        if !batch.is_sequenced() {
            return;
        }
        let mut producers = self.producer_info.write().await;
        Self::apply_producer_batch(&mut producers, topic, partition, batch);
    }

    fn apply_producer_batch(
        producers: &mut HashMap<i64, ProducerInfo>,
        topic: &str,
        partition: i32,
        batch: LogProducerBatch,
    ) {
        let info = producers.entry(batch.producer_id).or_insert_with(|| ProducerInfo {
            producer_epoch: batch.producer_epoch,
            sequence_numbers: HashMap::new(),
            transactional_id: None,
            last_activity: Instant::now(),
        });
        if batch.producer_epoch < info.producer_epoch {
            // An older session's batch: the producer starts every partition
            // again at sequence 0 under its new epoch.
            return;
        }
        if batch.producer_epoch > info.producer_epoch {
            info.producer_epoch = batch.producer_epoch;
            info.sequence_numbers.clear();
        }
        info.sequence_numbers.insert((topic.to_string(), partition), batch.last_sequence());
    }

    /// Load what the archived part of every partition's log said about
    /// transactions (`chronik_storage::txn_state`), at boot and before the
    /// WAL replay adds what the WAL still holds. Returns how many partitions
    /// had a state.
    pub async fn seed_archived_transactions(&self) -> usize {
        match chronik_storage::txn_state::load_all(self.storage.as_ref()).await {
            Ok(states) => {
                let n = states.len();
                let mut producers = self.producer_info.write().await;
                for (topic, partition, state) in states {
                    Self::apply_archived_producers(&mut producers, &topic, partition, &state);
                    self.transaction_index.seed(&topic, partition, Some(state));
                }
                n
            }
            Err(e) => {
                error!(
                    "Transaction state of the archived log could not be read: {}. Aborted \
                     transactions of archived records will be served to read_committed consumers.",
                    e
                );
                0
            }
        }
    }

    /// Where each producer stood in the archived part of a partition's log
    /// (`TxnState::producers`): the WAL replay that follows adds what the WAL
    /// still holds. Without it a broker whose WAL of a quiet partition had
    /// been archived knew nothing of its producers after a restart (#289).
    fn apply_archived_producers(
        producers: &mut HashMap<i64, ProducerInfo>,
        topic: &str,
        partition: i32,
        state: &chronik_storage::txn_state::TxnState,
    ) {
        for p in &state.producers {
            let batch = LogProducerBatch {
                producer_id: p.producer_id,
                producer_epoch: p.epoch,
                base_sequence: p.last_sequence,
                record_count: 1,
                is_control: false,
            };
            Self::apply_producer_batch(producers, topic, partition, batch);
        }
    }

    /// Build a partition's transaction index again from its log, after the
    /// log changed under it (truncation): what the archive holds of it, then
    /// the tail of the WAL the boot replay reads.
    pub async fn rebuild_transaction_state(&self, topic: &str, partition: i32) {
        let archived = match chronik_storage::txn_state::load(self.storage.as_ref(), topic, partition).await {
            Ok(state) => state,
            Err(e) => {
                warn!("{}-{}: archived transaction state unreadable, rebuilding from the WAL only: {}", topic, partition, e);
                None
            }
        };
        self.transaction_index.seed(topic, partition, archived);
        let Some(wal) = &self.wal_manager else { return };
        let Ok(Some(max)) = wal.get_max_offset_for_partition(topic, partition).await else { return };
        if max < 0 {
            return;
        }
        let window = log_state_rebuild_window();
        let start = (max + 1).saturating_sub(window as i64).max(0);
        self.replay_transactions_before(topic, partition, start).await;
        match wal.read_from(topic, partition, start, window).await {
            Ok(records) => {
                for record in &records {
                    self.transaction_index.apply_wal_record(topic, partition, record);
                }
            }
            Err(e) => warn!("{}-{}: transaction state not rebuilt from the WAL: {}", topic, partition, e),
        }
    }

    /// Apply to the transaction index what the partition's WAL holds below
    /// `window_start`, the offset the bounded replay of its tail begins at.
    ///
    /// A topic with a store derived from the log (search, columnar, vector)
    /// keeps a sealed segment in the WAL while a transaction with records in
    /// it is open (`chronik_storage::wal_indexer`), so its WAL can reach back
    /// further than that window, and the transaction that keeps it there
    /// began before it. Forgotten, its records would count as committed, for
    /// consumers and for the stores. So such a partition's WAL is read from
    /// where the archived state ends (seeded before this is called); nothing
    /// is read when the window already reaches that far, which is the rule.
    pub async fn replay_transactions_before(&self, topic: &str, partition: i32, window_start: i64) {
        const CHUNK_RECORDS: usize = 100_000;
        const CHUNK_BYTES: usize = 64 * 1024 * 1024;
        let mut next = self.transaction_index.accounted_through(topic, partition);
        if next >= window_start {
            return;
        }
        let Some(wal) = &self.wal_manager else { return };
        let derived = match self.metadata_store.get_topic(topic).await {
            Ok(Some(meta)) => {
                meta.config.is_searchable() || meta.config.is_columnar_enabled() || meta.config.is_vector_enabled()
            }
            _ => false,
        };
        if !derived {
            return;
        }
        while next < window_start {
            let records = match wal.read_from_bounded(topic, partition, next, CHUNK_RECORDS, CHUNK_BYTES).await {
                Ok(records) => records,
                Err(e) => {
                    warn!("{}-{}: transaction state not rebuilt from the WAL below {}: {}", topic, partition, window_start, e);
                    return;
                }
            };
            let Some(last) = records.iter().map(|r| r.get_last_offset()).max() else { return };
            for record in records.iter().filter(|r| r.get_base_offset() < window_start) {
                self.transaction_index.apply_wal_record(topic, partition, record);
            }
            if last < next {
                return;
            }
            next = last + 1;
        }
    }

    /// Rebuild a partition's producer sequences from what its log holds, after
    /// the log changed under them (truncation): the archived state, then the
    /// same tail of the WAL the boot replay reads.
    pub async fn rebuild_producer_state(&self, topic: &str, partition: i32) {
        let key = (topic.to_string(), partition);
        let batches = match &self.wal_manager {
            Some(wal) => match wal.get_max_offset_for_partition(topic, partition).await {
                Ok(Some(max)) if max >= 0 => {
                    let window = log_state_rebuild_window();
                    let start = (max + 1).saturating_sub(window as i64).max(0);
                    match wal.read_from(topic, partition, start, window).await {
                        Ok(records) => records.iter().filter_map(LogProducerBatch::from_wal_record).collect(),
                        Err(e) => {
                            warn!("{}-{}: producer state not rebuilt, WAL unreadable: {}", topic, partition, e);
                            Vec::new()
                        }
                    }
                }
                _ => Vec::new(),
            },
            None => Vec::new(),
        };
        // What the archive holds of the log first (already cut with it).
        let archived = match chronik_storage::txn_state::load(self.storage.as_ref(), topic, partition).await {
            Ok(state) => state,
            Err(e) => {
                warn!("{}-{}: archived producer state unreadable, rebuilding from the WAL only: {}", topic, partition, e);
                None
            }
        };
        let mut producers = self.producer_info.write().await;
        for info in producers.values_mut() {
            info.sequence_numbers.remove(&key);
        }
        if let Some(state) = &archived {
            Self::apply_archived_producers(&mut producers, topic, partition, state);
        }
        for batch in batches {
            Self::apply_producer_batch(&mut producers, topic, partition, batch);
        }
    }

    /// Get the high watermark for a partition (includes in-memory messages)
    pub async fn get_partition_high_watermark(&self, topic: &str, partition: i32) -> i64 {
        // Guard released before the fallback, which may insert (see get_high_watermark).
        let cached = self
            .partition_states
            .get(&(topic.to_string(), partition))
            .map(|state| state.value().high_watermark.load(Ordering::SeqCst) as i64);
        match cached {
            Some(high_watermark) => high_watermark,
            None => self
                .persisted_offsets(topic, partition)
                .await
                .map(|p| p.high_watermark())
                .unwrap_or(0),
        }
    }
}

// Implement Clone for handler (needed for background tasks)
impl Clone for ProduceHandler {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            storage: Arc::clone(&self.storage),
            metadata_store: Arc::clone(&self.metadata_store),
            transaction_index: Arc::clone(&self.transaction_index),
            hot_shadows: Arc::clone(&self.hot_shadows),
            partition_states: Arc::clone(&self.partition_states),
            archived_hwm_cache: Arc::clone(&self.archived_hwm_cache),
            held_start_cache: Arc::clone(&self.held_start_cache),
            archive_index: Arc::clone(&self.archive_index),
            offset_reserve: Arc::clone(&self.offset_reserve),
            topic_purges: Arc::clone(&self.topic_purges),
            producer_info: Arc::clone(&self.producer_info),
            in_flight_sequences: Arc::clone(&self.in_flight_sequences),
            committing_sequences: Arc::clone(&self.committing_sequences),
            metrics: Arc::clone(&self.metrics),
            running: Arc::clone(&self.running),
            memory: Arc::clone(&self.memory),
            fetch_handler: self.fetch_handler.clone(),
            append_notify: Arc::clone(&self.append_notify),
            topic_creation_cache: Arc::clone(&self.topic_creation_cache),
            wal_manager: self.wal_manager.clone(),
            raft_cluster: self.raft_cluster.clone(),  // v2.2.7 Phase 3
            isr_ack_tracker: self.isr_ack_tracker.clone(),  // v2.2.7 Phase 4
            leader_epochs: self.leader_epochs.clone(),
            event_bus: self.event_bus.clone(),  // v2.2.7.2
            pipelined_pool: Arc::clone(&self.pipelined_pool),  // v2.2.9: Async pipelined connection pool
            searchable_topic_cache: Arc::clone(&self.searchable_topic_cache),  // v2.2.16: Share cache
            search_throttle_cache: Arc::clone(&self.search_throttle_cache),
            topic_config_generation: Arc::clone(&self.topic_config_generation),
            vector_topic_cache: Arc::clone(&self.vector_topic_cache),
            hot_text_index: self.hot_text_index.clone(),  // HP-1.2
            hot_vector_batcher: self.hot_vector_batcher.clone(),  // HP-2.3
            watermark_flusher: self.watermark_flusher.clone(),  // v2.7.1: Cheap Arc-shared clone
        }
    }
}


/// The Produce v9 request a broker sends a partition's leader on a client's
/// behalf (length-prefixed, client id [`FORWARD_CLIENT_ID`]).
fn forward_produce_frame(
    topic: &str,
    partition: i32,
    records_data: &[u8],
    acks: i16,
    transactional_id: Option<&str>,
) -> bytes::Bytes {
    use bytes::{BufMut, BytesMut};
    use chronik_protocol::parser::Encoder;
    let api_version = 9i16; // Use v9 for modern protocol

    // Encode request header
    let mut header_buf = BytesMut::new();
    {
        let mut encoder = Encoder::new(&mut header_buf);
        encoder.write_i16(0); // API key 0 = Produce
        encoder.write_i16(api_version);
        encoder.write_i32(0); // correlation_id (will be set by pipelined connection)
        // client_id: a plain nullable string even in the flexible
        // header (v2); a compact one was misread as a 4,195-byte id.
        encoder.write_string(Some(FORWARD_CLIENT_ID));
        encoder.write_unsigned_varint(0); // No tagged fields
    }

    // Encode request body (following parse_produce_request in reverse)
    let mut body_buf = BytesMut::new();
    {
        let mut body_encoder = Encoder::new(&mut body_buf);

        // transactional_id (compact string for v9+): a transaction's
        // records and markers keep it on the leader.
        body_encoder.write_compact_string(transactional_id);

        // acks
        body_encoder.write_i16(acks);

        // timeout_ms
        body_encoder.write_i32(5000); // 5 second timeout for forwarded requests

        // topics array (compact for v9+)
        body_encoder.write_unsigned_varint(2); // 1 topic + 1

        // topic name (compact string for v9+)
        body_encoder.write_compact_string(Some(topic));

        // partitions array (compact for v9+)
        body_encoder.write_unsigned_varint(2); // 1 partition + 1

        // partition index
        body_encoder.write_i32(partition);

        // records (compact bytes for v9+)
        body_encoder.write_compact_bytes(Some(records_data));

        // Tagged fields for partition (v9+)
        body_encoder.write_unsigned_varint(0);

        // Tagged fields for topic (v9+)
        body_encoder.write_unsigned_varint(0);

        // Tagged fields for request (v9+)
        body_encoder.write_unsigned_varint(0);
    }

    // Combine header + body with length prefix
    let message_size = header_buf.len() + body_buf.len();
    let mut frame_buf = BytesMut::with_capacity(4 + message_size);
    frame_buf.put_i32(message_size as i32);
    frame_buf.extend_from_slice(&header_buf);
    frame_buf.extend_from_slice(&body_buf);

    frame_buf.freeze()
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use chronik_storage::kafka_records::CompressionType;
    use chronik_common::metadata::{InMemoryMetadataStore, TopicConfig};
    use chronik_storage::object_store::backends::local::LocalBackend;
    use chronik_protocol::types::{ProduceRequestTopic, ProduceRequestPartition};
    use tempfile::TempDir;
    

    // Regression: a produce that FAILED must never be reported to the client as
    // having succeeded. The catch-all arm returned ErrorCode::None, so a broker
    // that had just rejected a batch answered the producer with success — 228,825
    // rejections seen as "Failed: 0 (0.00%)" on dell-32, with 50 MB on disk
    // against a claimed 924,375 records.
    #[test]
    fn produce_failure_is_never_reported_as_success() {
        // The exact rejection that was being silently acknowledged.
        let mem_limit = Error::Internal("Memory limit exceeded".into());
        assert_ne!(
            produce_error_code(&mem_limit),
            ErrorCode::None.code(),
            "a rejected produce must not be reported as success"
        );
        assert_eq!(produce_error_code(&mem_limit), ErrorCode::KafkaStorageError.code());

        // Storage and I/O failures are equally not-success.
        for e in [
            Error::Internal("WAL write failed".into()),
            Error::Storage("segment write failed".into()),
        ] {
            assert_ne!(produce_error_code(&e), ErrorCode::None.code(), "{e:?} reported as success");
        }

        // The four transactional cases keep their precise codes: clients rely on
        // these to distinguish a retriable storage fault from a fenced producer.
        assert_eq!(
            produce_error_code(&Error::DuplicateSequenceNumber("x".into())),
            ErrorCode::DuplicateSequenceNumber.code()
        );
        assert_eq!(
            produce_error_code(&Error::InvalidProducerEpoch("x".into())),
            ErrorCode::InvalidProducerEpoch.code()
        );
        assert_eq!(
            produce_error_code(&Error::OutOfOrderSequenceNumber("x".into())),
            ErrorCode::OutOfOrderSequenceNumber.code()
        );
        assert_eq!(
            produce_error_code(&Error::InvalidTransactionState("x".into())),
            ErrorCode::InvalidTxnState.code()
        );
    }


    async fn create_test_handler() -> (ProduceHandler, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let storage_path = temp_dir.path().join("storage");
        let metadata_path = temp_dir.path().join("metadata");
        
        std::fs::create_dir_all(&storage_path).unwrap();
        std::fs::create_dir_all(&metadata_path).unwrap();
        
        let storage_config = chronik_storage::object_store::ObjectStoreConfig {
            backend: chronik_storage::object_store::StorageBackend::Local {
                path: storage_path.to_string_lossy().to_string(),
            },
            retry: Default::default(),
            ..Default::default()
        };
        let storage: Arc<dyn chronik_storage::object_store::ObjectStore> = Arc::new(
            LocalBackend::new(storage_config).await.unwrap()
        );
        let _pd_endpoints = ["localhost:2379".to_string()];
        let temp_dir = TempDir::new().unwrap();
        let metadata_store = Arc::new(InMemoryMetadataStore::new());
        
        // Create test topic
        let topic_config = chronik_common::metadata::TopicConfig {
            partition_count: 3,
            replication_factor: 1,
            retention_ms: Some(7 * 24 * 60 * 60 * 1000),
            segment_bytes: 1024 * 1024 * 1024,
            config: std::collections::HashMap::new(),
        };
        metadata_store.create_topic("test-topic", topic_config).await.unwrap();
        
        let config = ProduceHandlerConfig {
            node_id: 1, // Must match InMemoryMetadataStore's leader_id (hardcoded to 1)
            auto_create_topics_enable: false, // Tests pre-create topics explicitly
            ..Default::default()
        };

        let handler = ProduceHandler::new(config, storage, metadata_store).await.unwrap();

        (handler, temp_dir)
    }
    
    fn create_test_record_batch(producer_id: i64, sequence: i32, records: Vec<(&str, &str)>) -> Vec<u8> {
        let mut batch = KafkaRecordBatch::new(
            0,                                  // base_offset
            chrono::Utc::now().timestamp_millis(), // base_timestamp
            producer_id,                        // producer_id
            0,                                  // producer_epoch
            sequence,                           // base_sequence
            CompressionType::None,              // compression
            false,                              // is_transactional
        );
        
        for (key, value) in records {
            batch.add_record(
                Some(Bytes::from(key.to_string())),
                Some(Bytes::from(value.to_string())),
                vec![],
                chrono::Utc::now().timestamp_millis(),
            );
        }
        
        batch.encode().unwrap().to_vec()
    }
    
    #[tokio::test]
    async fn test_basic_produce() {
        let (handler, _temp) = create_test_handler().await;
        
        let records_data = create_test_record_batch(
            1234,
            0,
            vec![
                ("key1", "value1"),
                ("key2", "value2"),
                ("key3", "value3"),
            ],
        );
        
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data,
                        },
                    ],
                },
            ],
        };
        
        let response = handler.handle_produce(request, 1).await.unwrap();
        
        assert_eq!(response.topics.len(), 1);
        assert_eq!(response.topics[0].name, "test-topic");
        assert_eq!(response.topics[0].partitions.len(), 1);
        assert_eq!(response.topics[0].partitions[0].error_code, 0);
        assert_eq!(response.topics[0].partitions[0].base_offset, 0);
        
        // Check metrics
        assert_eq!(handler.metrics.records_produced.load(Ordering::Relaxed), 3);
    }

    /// A leadership change must take effect on the next write. Leadership used
    /// to be cached for 60 s with no invalidation, so a node that had just lost
    /// a partition went on writing it locally (or forwarding to the old leader)
    /// for up to a minute. And a write another broker forwarded here must not be
    /// forwarded again: answering NOT_LEADER is what stops two brokers that
    /// disagree about the leader from passing a write back and forth.
    #[tokio::test]
    async fn a_leadership_change_applies_to_the_next_write() {
        let (handler, _temp) = create_test_handler().await;
        let request = |seq: i32| ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition {
                    index: 0,
                    records: create_test_record_batch(-1, seq, vec![("k", "v")]),
                }],
            }],
        };

        // This node (1) leads partition 0: the write lands.
        let first = handler.handle_produce(request(0), 1).await.unwrap();
        assert_eq!(first.topics[0].partitions[0].error_code, 0);

        // Leadership moves to node 2.
        handler
            .metadata_store
            .assign_partition(chronik_common::metadata::PartitionAssignment {
                topic: "test-topic".to_string(),
                partition: 0,
                broker_id: 2,
                is_leader: true,
                replicas: vec![2, 1],
                leader_id: 2,
                leader_epoch: 0,
                isr: Vec::new(),
            })
            .await
            .unwrap();

        // The next write — one another broker forwarded — is refused at once,
        // not written locally from a stale view and not forwarded onward.
        let second = handler.handle_produce_from(request(1), 2, true).await.unwrap();
        assert_eq!(
            second.topics[0].partitions[0].error_code,
            ErrorCode::NotLeaderForPartition.code(),
            "a node that lost leadership must not keep accepting writes"
        );
        assert_eq!(handler.metrics.records_produced.load(Ordering::Relaxed), 1);
    }
    
    /// The first writes to a partition this node has never written can arrive
    /// together — an idempotent Java producer keeps five requests in flight.
    /// Each one used to find no state, build its own starting at offset 0, and
    /// insert it, so a later insert replaced the state an earlier write had
    /// already taken offsets from. Seen on Thunderbird: a leader acknowledged
    /// 9,248 records into a fresh partition whose log ended at 9,170 — the
    /// first batch's 78 offsets were handed out a second time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_first_writes_share_one_partition_state() {
        let (handler, _temp) = create_test_handler().await;
        let handler = Arc::new(handler);
        let writers = 16;

        let tasks: Vec<_> = (0..writers)
            .map(|_| {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    handler.get_or_create_partition_state("test-topic", 1).await.unwrap()
                })
            })
            .collect();
        let mut states = Vec::new();
        for t in tasks {
            states.push(t.await.unwrap());
        }
        assert!(
            states.iter().all(|s| Arc::ptr_eq(s, &states[0])),
            "every concurrent first write must end up on the same partition state"
        );

        // And end to end: every acknowledged record holds its own offset.
        let tasks: Vec<_> = (0..writers)
            .map(|_| {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let request = ProduceRequest {
                        transactional_id: None,
                        acks: 1,
                        timeout_ms: 30000,
                        topics: vec![ProduceRequestTopic {
                            name: "test-topic".to_string(),
                            partitions: vec![ProduceRequestPartition {
                                index: 2,
                                records: create_test_record_batch(-1, 0, vec![("k", "v"), ("k", "v")]),
                            }],
                        }],
                    };
                    handler.handle_produce(request, 1).await.unwrap()
                })
            })
            .collect();
        let mut acked = 0;
        for t in tasks {
            if t.await.unwrap().topics[0].partitions[0].error_code == 0 {
                acked += 2;
            }
        }
        assert_eq!(acked, writers * 2);
        assert_eq!(
            handler.get_partition_high_watermark("test-topic", 2).await,
            acked as i64,
            "the log must end where the acknowledged records end"
        );
    }

    #[tokio::test]
    async fn test_idempotent_produce() {
        let (handler, _temp) = create_test_handler().await;
        
        let records_data = create_test_record_batch(
            1234,
            0,
            vec![("key1", "value1")],
        );
        
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data.clone(),
                        },
                    ],
                },
            ],
        };
        
        // First produce should succeed
        let response1 = handler.handle_produce(request.clone(), 1).await.unwrap();
        assert_eq!(response1.topics[0].partitions[0].error_code, 0);
        
        // Duplicate produce should fail with duplicate sequence error
        let response2 = handler.handle_produce(request, 2).await.unwrap();
        assert_eq!(
            response2.topics[0].partitions[0].error_code,
            ErrorCode::DuplicateSequenceNumber.code()
        );
        
        // Check duplicate metrics
        assert_eq!(handler.metrics.duplicate_records.load(Ordering::Relaxed), 1);
    }

    /// A retried idempotent batch must not cost the partition any offsets.
    ///
    /// Observed on a live cluster: four produce requests timed out
    /// (`REQUEST_TIMED_OUT`), the idempotent Java producer retried them, and the
    /// partition ended 3,405 offsets past the 30,000 records produced — about
    /// one ~850-record batch per retry. The retries were correctly recognised as
    /// duplicates, but the offsets for them had already been reserved by then.
    #[tokio::test]
    async fn a_rejected_duplicate_does_not_consume_offsets() {
        let (handler, _temp) = create_test_handler().await;

        let produce = |records: Vec<u8>| ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition { index: 0, records }],
            }],
        };

        let batch_a = create_test_record_batch(77, 0, vec![("a", "1"), ("b", "2"), ("c", "3")]);
        let batch_b = create_test_record_batch(77, 3, vec![("d", "4"), ("e", "5"), ("f", "6")]);

        let first = handler.handle_produce(produce(batch_a.clone()), 1).await.unwrap();
        assert_eq!(first.topics[0].partitions[0].error_code, 0);
        assert_eq!(first.topics[0].partitions[0].base_offset, 0);

        // The producer's retry of A: same producer, same sequence.
        let retry = handler.handle_produce(produce(batch_a), 2).await.unwrap();
        assert_eq!(
            retry.topics[0].partitions[0].error_code,
            ErrorCode::DuplicateSequenceNumber.code(),
            "the retry must be recognised as a duplicate"
        );

        // B is the next three records. If the rejected retry reserved offsets,
        // B lands at 6 and offsets 3..6 exist in the log for no record at all.
        let second = handler.handle_produce(produce(batch_b), 3).await.unwrap();
        assert_eq!(second.topics[0].partitions[0].error_code, 0);
        assert_eq!(
            second.topics[0].partitions[0].base_offset, 3,
            "a rejected duplicate consumed offsets: the next batch landed at {} instead of 3",
            second.topics[0].partitions[0].base_offset
        );
    }

    /// `(producer_id, base_sequence)` to hold just before it takes the append
    /// lock — the window in which, before the fix, a batch had recorded its
    /// sequence but not yet reserved its offsets. Production never pauses.
    static PAUSE_BEFORE_LOCK: std::sync::Mutex<Option<(i64, i32)>> = std::sync::Mutex::new(None);

    /// The same pause for an unsequenced batch, picked by its size in bytes
    /// (unsequenced batches all carry producer id -1).
    static PAUSE_BEFORE_LOCK_BYTES: std::sync::Mutex<Option<usize>> = std::sync::Mutex::new(None);

    pub(super) async fn pause_before_append_lock(producer_id: i64, base_sequence: i32, bytes: usize) {
        let hit = *PAUSE_BEFORE_LOCK.lock().unwrap() == Some((producer_id, base_sequence))
            || *PAUSE_BEFORE_LOCK_BYTES.lock().unwrap() == Some(bytes);
        if hit {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// `(producer_id, base_sequence)` to hold for 800 ms, or fail, right after
    /// its sequence is recorded and before it reaches the WAL queue: a slow
    /// first write (new partition, busy disk) and a failure before the log.
    static PAUSE_AFTER_RECORDED: std::sync::Mutex<Option<(i64, i32)>> = std::sync::Mutex::new(None);
    static FAIL_AFTER_RECORDED: std::sync::Mutex<Option<(i64, i32)>> = std::sync::Mutex::new(None);
    /// Set once the paused write has reached the pause, so a test can send what
    /// races it then rather than after a guessed delay (a fixed 100 ms sleep
    /// lost the race under a loaded parallel test run).
    static PAUSE_REACHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    pub(super) async fn after_sequence_recorded(producer_id: i64, base_sequence: i32) -> Result<()> {
        let fail = {
            let mut f = FAIL_AFTER_RECORDED.lock().unwrap();
            let hit = *f == Some((producer_id, base_sequence));
            if hit {
                *f = None;
            }
            hit
        };
        if fail {
            return Err(Error::Internal("injected failure before the WAL".into()));
        }
        // Only the first write to get here pauses: a racing resend must not be
        // held in its place.
        let hit = {
            let mut p = PAUSE_AFTER_RECORDED.lock().unwrap();
            let hit = *p == Some((producer_id, base_sequence));
            if hit {
                *p = None;
            }
            hit
        };
        if hit {
            PAUSE_REACHED.store(true, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        }
        Ok(())
    }

    /// A resend that arrives while its original is still being written is
    /// answered only once the original is in the log.
    ///
    /// Thunderbird, right after a roll: the first write to a new partition
    /// stalled, the producer timed out and resent on another connection, and
    /// the resend was answered DUPLICATE_SEQUENCE_NUMBER (success to clients)
    /// two seconds before the original reached the WAL. The `acks=all` smoke
    /// producer closed believing 3,000 records written; ListOffsets said 178.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_resend_waits_for_its_original_to_be_written() {
        let (handler, _temp) = create_test_handler().await;
        let handler = Arc::new(handler);
        let produce = |records: Vec<u8>| ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition { index: 0, records }],
            }],
        };
        let pid = 6161;
        PAUSE_REACHED.store(false, std::sync::atomic::Ordering::SeqCst);
        *PAUSE_AFTER_RECORDED.lock().unwrap() = Some((pid, 0));
        let batch = create_test_record_batch(pid, 0, vec![("a", "1"), ("b", "2"), ("c", "3")]);
        let h = Arc::clone(&handler);
        let req = produce(batch.clone());
        let original = tokio::spawn(async move { h.handle_produce(req, 1).await });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !PAUSE_REACHED.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "the original never reached the pause");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let resend = handler.handle_produce(produce(batch), 2).await.unwrap();
        let original_done = original.is_finished();
        let hwm = handler
            .partition_states
            .get(&("test-topic".to_string(), 0))
            .map(|s| s.high_watermark.load(Ordering::SeqCst))
            .unwrap_or(0);
        let original = original.await.unwrap().unwrap();
        *PAUSE_AFTER_RECORDED.lock().unwrap() = None;

        assert_eq!(original.topics[0].partitions[0].error_code, 0);
        assert_eq!(resend.topics[0].partitions[0].error_code, ErrorCode::DuplicateSequenceNumber.code());
        assert!(
            original_done && hwm >= 3,
            "the resend was acknowledged before its original was written (original done: {}, high watermark {})",
            original_done, hwm
        );
    }

    /// A batch that recorded its sequence and then failed before the log gives
    /// the sequence back, so the producer's resend is written. Answering it
    /// as a duplicate would acknowledge records that exist nowhere.
    #[tokio::test]
    async fn a_resend_after_a_failure_before_the_log_is_written() {
        let (handler, _temp) = create_test_handler().await;
        let produce = |records: Vec<u8>| ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition { index: 0, records }],
            }],
        };
        let pid = 7171;
        let batch = create_test_record_batch(pid, 0, vec![("a", "1"), ("b", "2")]);
        *FAIL_AFTER_RECORDED.lock().unwrap() = Some((pid, 0));
        let failed = handler.handle_produce(produce(batch.clone()), 1).await.unwrap();
        assert_ne!(failed.topics[0].partitions[0].error_code, 0, "the injected failure did not happen");
        // The rollback may run on a spawned task when the lock was contended.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let resend = handler.handle_produce(produce(batch), 2).await.unwrap();
        let p = &resend.topics[0].partitions[0];
        assert_eq!(
            (p.error_code, p.base_offset),
            (0, 0),
            "the resend of a batch that never reached the log was not written"
        );
    }

    /// `(producer_id, base_sequence)` to hold just before its sequence check,
    /// longer than the 500 ms grace window. Production never pauses.
    static PAUSE_BEFORE_SEQUENCE: std::sync::Mutex<Option<(i64, i32)>> = std::sync::Mutex::new(None);

    pub(super) async fn pause_before_sequence_check(producer_id: i64, base_sequence: i32) {
        let hit = *PAUSE_BEFORE_SEQUENCE.lock().unwrap() == Some((producer_id, base_sequence));
        if hit {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        }
    }

    /// A pipelined batch waits for an earlier one that is slow, however long
    /// that takes within a request.
    ///
    /// On the Dells the first write to a new partition took over two seconds
    /// (state creation on a busy disk); the batches pipelined behind it gave
    /// up after the fixed 500 ms wait and failed OUT_OF_ORDER_SEQUENCE — 77
    /// of 15,000 idempotent records, on v2.16.11 too. Batch 0 is held 1.5 s
    /// here; batch 1 must still land after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_batch_waits_for_a_slow_earlier_batch_of_its_producer() {
        let (handler, _temp) = create_test_handler().await;
        let handler = Arc::new(handler);
        let produce = |records: Vec<u8>| ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition { index: 0, records }],
            }],
        };

        let pid = 5151;
        *PAUSE_BEFORE_SEQUENCE.lock().unwrap() = Some((pid, 0));
        let first = create_test_record_batch(pid, 0, vec![("a", "1"), ("b", "2"), ("c", "3")]);
        let second = create_test_record_batch(pid, 3, vec![("d", "4"), ("e", "5")]);
        let h = Arc::clone(&handler);
        let req = produce(first);
        let early = tokio::spawn(async move { h.handle_produce(req, 1).await });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let late = handler.handle_produce(produce(second), 2).await.unwrap();
        let early = early.await.unwrap().unwrap();
        *PAUSE_BEFORE_SEQUENCE.lock().unwrap() = None;

        let (e, l) = (&early.topics[0].partitions[0], &late.topics[0].partitions[0]);
        assert_eq!(
            (e.error_code, l.error_code),
            (0, 0),
            "the batch behind a slow one was rejected (error {})",
            l.error_code
        );
        assert_eq!((e.base_offset, l.base_offset), (0, 3));
    }

    /// A producer's batches take offsets in sequence order.
    ///
    /// Idempotence promises the log holds a producer's records in the order it
    /// sent them. When the sequence was recorded in one step and the offsets
    /// reserved in a later one, batch N could record its sequence, be delayed —
    /// descheduled under load — and batch N+1 would then pass its own check and
    /// reserve the LOWER offsets. The hook holds N in exactly that window, so
    /// this fails deterministically against the old ordering.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_producers_batches_take_offsets_in_sequence_order() {
        let (handler, _temp) = create_test_handler().await;
        let handler = Arc::new(handler);

        let produce = |records: Vec<u8>| ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition { index: 0, records }],
            }],
        };

        let pid = 4242;
        *PAUSE_BEFORE_LOCK.lock().unwrap() = Some((pid, 0));
        let first = create_test_record_batch(pid, 0, vec![("a", "1"), ("b", "2"), ("c", "3")]);
        let second = create_test_record_batch(pid, 3, vec![("d", "4"), ("e", "5")]);

        let h = Arc::clone(&handler);
        let req = produce(first);
        let early = tokio::spawn(async move { h.handle_produce(req, 1).await });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let late = handler.handle_produce(produce(second), 2).await.unwrap();
        let early = early.await.unwrap().unwrap();
        *PAUSE_BEFORE_LOCK.lock().unwrap() = None;

        let (e, l) = (&early.topics[0].partitions[0], &late.topics[0].partitions[0]);
        assert_eq!((e.error_code, l.error_code), (0, 0));
        assert_eq!(
            (e.base_offset, l.base_offset),
            (0, 3),
            "sequence 0 must take the lower offsets; got seq0@{} seq3@{}",
            e.base_offset,
            l.base_offset
        );
    }

    /// A connection's pipelined non-idempotent requests take offsets in the
    /// order they were read.
    ///
    /// Each request runs in its own task, so request 2 could reach the append
    /// lock while request 1 was still on its way and take the lower offsets.
    /// A non-idempotent producer has no sequence numbers to catch that: its
    /// records were simply stored out of the order it sent them, with no
    /// retry involved (seen with librdkafka). The hook holds request 1 in that
    /// window; without tickets request 2 overtakes it, which this test also
    /// asserts so that it keeps proving the window is real.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_connections_requests_take_offsets_in_read_order() {
        use crate::produce_order::ProduceOrder;

        let (handler, _temp) = create_test_handler().await;
        let handler = Arc::new(handler);
        let produce = |records: Vec<u8>| ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition { index: 0, records }],
            }],
        };
        // Returns the base offsets of (request 1, request 2).
        let race = |ordered: bool| {
            let handler = Arc::clone(&handler);
            async move {
                let first = create_test_record_batch(-1, -1, vec![("a", "1"), ("b", "2"), ("c", "3")]);
                let second = create_test_record_batch(-1, -1, vec![("d", "4"), ("e", "5")]);
                *PAUSE_BEFORE_LOCK_BYTES.lock().unwrap() = Some(first.len());
                let order = ProduceOrder::new();
                let key = || vec![("test-topic".to_string(), 0)];
                let (t1, t2) = if ordered {
                    (Some(Arc::new(order.issue(key()))), Some(Arc::new(order.issue(key()))))
                } else {
                    (None, None)
                };
                let h = Arc::clone(&handler);
                let req = produce(first);
                let early = tokio::spawn(async move { h.handle_produce_ordered(req, 1, false, t1).await });
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let late = handler.handle_produce_ordered(produce(second), 2, false, t2).await.unwrap();
                let early = early.await.unwrap().unwrap();
                *PAUSE_BEFORE_LOCK_BYTES.lock().unwrap() = None;
                let (e, l) = (&early.topics[0].partitions[0], &late.topics[0].partitions[0]);
                assert_eq!((e.error_code, l.error_code), (0, 0));
                (e.base_offset, l.base_offset)
            }
        };

        let (e, l) = race(false).await;
        assert!(l < e, "the window did not open: request 2 did not overtake ({e}, {l})");

        let (e, l) = race(true).await;
        assert!(e < l, "request 2 took offset {l} before request 1's {e}");
    }

    #[tokio::test]
    async fn test_out_of_order_sequence() {
        let (handler, _temp) = create_test_handler().await;

        // First batch with sequence 0
        let records_data1 = create_test_record_batch(
            1234,
            0,
            vec![("key1", "value1")],
        );
        
        let request1 = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data1,
                        },
                    ],
                },
            ],
        };
        
        let response1 = handler.handle_produce(request1, 1).await.unwrap();
        assert_eq!(response1.topics[0].partitions[0].error_code, 0);
        
        // Second batch with sequence 2 (skipping 1)
        let records_data2 = create_test_record_batch(
            1234,
            2,
            vec![("key2", "value2")],
        );
        
        let request2 = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data2,
                        },
                    ],
                },
            ],
        };
        
        let response2 = handler.handle_produce(request2, 2).await.unwrap();
        assert_eq!(
            response2.topics[0].partitions[0].error_code,
            ErrorCode::OutOfOrderSequenceNumber.code()
        );
    }
    
    #[tokio::test]
    async fn test_multiple_partitions() {
        let (handler, _temp) = create_test_handler().await;
        
        let mut partitions = vec![];
        
        // Create records for 3 partitions (sequence 0 for each — tracked per partition)
        for i in 0..3 {
            let records_data = create_test_record_batch(
                1234,
                0, // Each partition starts at sequence 0
                vec![(
                    &format!("key{}", i),
                    &format!("value{}", i),
                )],
            );
            
            partitions.push(ProduceRequestPartition {
                index: i,
                records: records_data,
            });
        }
        
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions,
                },
            ],
        };
        
        let response = handler.handle_produce(request, 1).await.unwrap();
        
        assert_eq!(response.topics[0].partitions.len(), 3);
        for partition in &response.topics[0].partitions {
            assert_eq!(partition.error_code, 0);
            assert_eq!(partition.base_offset, 0);
        }
        
        assert_eq!(handler.metrics.records_produced.load(Ordering::Relaxed), 3);
    }
    
    #[tokio::test]
    async fn test_unknown_topic() {
        let (handler, _temp) = create_test_handler().await;
        
        let records_data = create_test_record_batch(
            1234,
            0,
            vec![("key1", "value1")],
        );
        
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "unknown-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data,
                        },
                    ],
                },
            ],
        };
        
        let response = handler.handle_produce(request, 1).await.unwrap();
        
        assert_eq!(response.topics.len(), 1);
        assert_eq!(
            response.topics[0].partitions[0].error_code,
            ErrorCode::UnknownTopicOrPartition.code()
        );
    }
    
    #[tokio::test]
    async fn test_compression() {
        let (handler, _temp) = create_test_handler().await;
        
        // Create larger payload to see compression benefits
        let mut large_value = String::new();
        for _ in 0..1000 {
            large_value.push_str("This is a test value that will be compressed. ");
        }
        
        let records_data = create_test_record_batch(
            1234,
            0,
            vec![("key1", &large_value)],
        );
        
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data,
                        },
                    ],
                },
            ],
        };
        
        let response = handler.handle_produce(request, 1).await.unwrap();
        assert_eq!(response.topics[0].partitions[0].error_code, 0);
        
        // Compression ratio should be recorded
        // Note: Actual compression testing would require checking the stored segments
    }
    
    #[tokio::test]
    async fn test_acks_modes() {
        let (handler, _temp) = create_test_handler().await;
        
        // Test acks=0 (fire and forget)
        let records_data = create_test_record_batch(
            1234,
            0,
            vec![("key1", "value1")],
        );
        
        let request_acks0 = ProduceRequest {
            transactional_id: None,
            acks: 0,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data.clone(),
                        },
                    ],
                },
            ],
        };
        
        let response = handler.handle_produce(request_acks0, 1).await.unwrap();
        assert_eq!(response.topics[0].partitions[0].error_code, 0);
        
        // Test acks=1 (leader acknowledgment)
        let request_acks1 = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 1,
                            records: records_data.clone(),
                        },
                    ],
                },
            ],
        };
        
        let response = handler.handle_produce(request_acks1, 2).await.unwrap();
        assert_eq!(response.topics[0].partitions[0].error_code, 0);
        
        // Test acks=-1 (all replicas) - without replication configured, should still work
        let request_acks_all = ProduceRequest {
            transactional_id: None,
            acks: -1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 2,
                            records: records_data,
                        },
                    ],
                },
            ],
        };
        
        let response = handler.handle_produce(request_acks_all, 3).await.unwrap();
        assert_eq!(response.topics[0].partitions[0].error_code, 0);
    }
    
    #[tokio::test]
    async fn test_metrics_tracking() {
        let (handler, _temp) = create_test_handler().await;
        
        // Produce some records
        let records_data = create_test_record_batch(
            1234,
            0,
            vec![
                ("key1", "value1"),
                ("key2", "value2"),
                ("key3", "value3"),
            ],
        );
        
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "test-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data,
                        },
                    ],
                },
            ],
        };
        
        handler.handle_produce(request, 1).await.unwrap();
        
        let metrics = handler.metrics();
        assert_eq!(metrics.records_produced.load(Ordering::Relaxed), 3);
        assert!(metrics.bytes_produced.load(Ordering::Relaxed) > 0);
        assert_eq!(metrics.produce_errors.load(Ordering::Relaxed), 0);
    }
    
    #[tokio::test]
    async fn test_topic_auto_creation_enabled() {
        let temp_dir = TempDir::new().unwrap();
        let storage_path = temp_dir.path().join("storage");
        std::fs::create_dir_all(&storage_path).unwrap();
        
        let storage_config = chronik_storage::object_store::ObjectStoreConfig {
            backend: chronik_storage::object_store::StorageBackend::Local {
                path: storage_path.to_string_lossy().to_string(),
            },
            retry: Default::default(),
            ..Default::default()
        };
        let storage: Arc<dyn chronik_storage::object_store::ObjectStore> = Arc::new(
            LocalBackend::new(storage_config).await.unwrap()
        );
        let _pd_endpoints = ["localhost:2379".to_string()];
        let _temp_dir = TempDir::new().unwrap();
        let metadata_store = Arc::new(InMemoryMetadataStore::new());
        
        let config = ProduceHandlerConfig {
            node_id: 1, // Must match InMemoryMetadataStore's leader_id
            auto_create_topics_enable: true,
            num_partitions: 5,
            default_replication_factor: 3,
            ..Default::default()
        };

        let handler = ProduceHandler::new(config, storage, metadata_store.clone()).await.unwrap();

        // Produce to non-existent topic
        let records_data = create_test_record_batch(
            1234,
            0,
            vec![("key1", "value1")],
        );
        
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "auto-created-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data,
                        },
                    ],
                },
            ],
        };
        
        let response = handler.handle_produce(request, 1).await.unwrap();
        
        // Should succeed with auto-creation
        assert_eq!(response.topics.len(), 1);
        assert_eq!(response.topics[0].name, "auto-created-topic");
        assert_eq!(response.topics[0].partitions[0].error_code, 0);
        
        // Verify topic was created with correct config
        let topic_meta = metadata_store.get_topic("auto-created-topic").await.unwrap().unwrap();
        assert_eq!(topic_meta.config.partition_count, 5);
        assert_eq!(topic_meta.config.replication_factor, 3);
    }
    
    #[tokio::test]
    async fn test_topic_auto_creation_disabled() {
        let temp_dir = TempDir::new().unwrap();
        let storage_path = temp_dir.path().join("storage");
        std::fs::create_dir_all(&storage_path).unwrap();
        
        let storage_config = chronik_storage::object_store::ObjectStoreConfig {
            backend: chronik_storage::object_store::StorageBackend::Local {
                path: storage_path.to_string_lossy().to_string(),
            },
            retry: Default::default(),
            ..Default::default()
        };
        let storage: Arc<dyn chronik_storage::object_store::ObjectStore> = Arc::new(
            LocalBackend::new(storage_config).await.unwrap()
        );
        let _pd_endpoints = ["localhost:2379".to_string()];
        let _temp_dir = TempDir::new().unwrap();
        let metadata_store = Arc::new(InMemoryMetadataStore::new());
        
        let config = ProduceHandlerConfig {
            node_id: 1, // Must match InMemoryMetadataStore's leader_id
            auto_create_topics_enable: false, // Disabled
            ..Default::default()
        };

        let handler = ProduceHandler::new(config, storage, metadata_store).await.unwrap();

        let records_data = create_test_record_batch(
            1234,
            0,
            vec![("key1", "value1")],
        );
        
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![
                ProduceRequestTopic {
                    name: "non-existent-topic".to_string(),
                    partitions: vec![
                        ProduceRequestPartition {
                            index: 0,
                            records: records_data,
                        },
                    ],
                },
            ],
        };
        
        let response = handler.handle_produce(request, 1).await.unwrap();
        
        // Should fail with UNKNOWN_TOPIC_OR_PARTITION
        assert_eq!(response.topics[0].partitions[0].error_code, ErrorCode::UnknownTopicOrPartition.code());
    }
    
    #[tokio::test]
    async fn test_concurrent_topic_auto_creation() {
        let temp_dir = TempDir::new().unwrap();
        let storage_path = temp_dir.path().join("storage");
        std::fs::create_dir_all(&storage_path).unwrap();
        
        let storage_config = chronik_storage::object_store::ObjectStoreConfig {
            backend: chronik_storage::object_store::StorageBackend::Local {
                path: storage_path.to_string_lossy().to_string(),
            },
            retry: Default::default(),
            ..Default::default()
        };
        let storage: Arc<dyn chronik_storage::object_store::ObjectStore> = Arc::new(
            LocalBackend::new(storage_config).await.unwrap()
        );
        let _pd_endpoints = ["localhost:2379".to_string()];
        let _temp_dir = TempDir::new().unwrap();
        let metadata_store = Arc::new(InMemoryMetadataStore::new());
        
        let config = ProduceHandlerConfig {
            node_id: 1, // Must match InMemoryMetadataStore's leader_id
            auto_create_topics_enable: true,
            num_partitions: 3,
            default_replication_factor: 1,
            ..Default::default()
        };

        let handler = Arc::new(ProduceHandler::new(config, storage, metadata_store).await.unwrap());

        // Spawn multiple concurrent produce requests to the same non-existent topic
        let mut handles = vec![];
        
        for i in 0..10 {
            let handler_clone = Arc::clone(&handler);
            let handle = tokio::spawn(async move {
                let records_data = create_test_record_batch(
                    1234 + i as i64,
                    0,
                    vec![(format!("key{}", i).as_str(), format!("value{}", i).as_str())],
                );
                
                let request = ProduceRequest {
                    transactional_id: None,
                    acks: 1,
                    timeout_ms: 30000,
                    topics: vec![
                        ProduceRequestTopic {
                            name: "concurrent-topic".to_string(),
                            partitions: vec![
                                ProduceRequestPartition {
                                    index: 0,
                                    records: records_data,
                                },
                            ],
                        },
                    ],
                };
                
                handler_clone.handle_produce(request, i).await
            });
            handles.push(handle);
        }
        
        // Wait for all requests to complete
        let mut success_count = 0;
        let mut error_count = 0;
        
        for handle in handles {
            match handle.await.unwrap() {
                Ok(response) => {
                    if response.topics[0].partitions[0].error_code == 0 {
                        success_count += 1;
                    } else {
                        error_count += 1;
                    }
                }
                Err(_) => {
                    error_count += 1;
                }
            }
        }
        
        // All requests should succeed
        assert_eq!(success_count, 10);
        assert_eq!(error_count, 0);

        // Topic should have been created only once
        // Check the cache is properly cleaned up by waiting
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// Regression guard for the v2.7.1 acks=1 stall under concurrent load.
    ///
    /// Before the WatermarkFlusher, every acks=1 produce that advanced a
    /// watermark did a fire-and-forget `tokio::spawn` calling
    /// `metadata_store.update_partition_offset(...).await`. Under N=200
    /// concurrent produces those spawns saturated the runtime and cascaded
    /// into acks=1 timeouts. After the flusher, watermark updates are
    /// coalesced into O(partitions) writes per flush interval — this test
    /// pins the wire-up between ProduceHandler and the flusher.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn produce_handler_wires_watermark_flusher_for_concurrent_acks1() {
        let (handler, _tmp) = create_test_handler().await;
        let handler = Arc::new(handler);

        const CONCURRENCY: usize = 200;
        let mut joins = Vec::with_capacity(CONCURRENCY);
        let start = std::time::Instant::now();

        for i in 0..CONCURRENCY {
            let h = Arc::clone(&handler);
            joins.push(tokio::spawn(async move {
                let records_data = create_test_record_batch(
                    1_000 + i as i64,
                    0,
                    vec![("k", "v")],
                );
                let request = ProduceRequest {
                    transactional_id: None,
                    acks: 1,
                    timeout_ms: 30_000,
                    topics: vec![ProduceRequestTopic {
                        name: "test-topic".to_string(),
                        partitions: vec![ProduceRequestPartition {
                            index: (i % 3) as i32, // spread across the 3 partitions
                            records: records_data,
                        }],
                    }],
                };
                h.handle_produce(request, i as i32).await
            }));
        }

        // All requests must return; count successes.
        let mut ok = 0;
        for j in joins {
            let resp = j.await.unwrap().expect("produce should not error");
            if resp.topics[0].partitions[0].error_code == 0 {
                ok += 1;
            }
        }
        assert_eq!(ok, CONCURRENCY, "all 200 acks=1 produces must succeed");

        // Regression bound: this used to hang until the request's 30s outer
        // timeout on the broken tree. On the fixed tree it completes in well
        // under a second on a laptop; give it 10s for CI headroom.
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "concurrent acks=1 batch took {:?}, expected <10s (spawn-explosion regression?)",
            elapsed
        );

        // Give the flusher a moment to drain, then verify each partition's
        // watermark reached the metadata store. The exact per-partition count
        // depends on how the 200 requests distribute (200/3 = ~66 each), so
        // just verify each is > 0.
        tokio::time::sleep(Duration::from_millis(300)).await;
        for p in 0..3u32 {
            let recorded = handler
                .metadata_store
                .get_partition_offset("test-topic", p)
                .await
                .unwrap();
            let hwm = recorded.map(|(h, _)| h).unwrap_or(0);
            assert!(
                hwm > 0,
                "partition {} watermark should have propagated via WatermarkFlusher, got {}",
                p,
                hwm
            );
        }
    }

    #[tokio::test]
    async fn test_invalid_topic_name_auto_creation() {
        let temp_dir = TempDir::new().unwrap();
        let storage_path = temp_dir.path().join("storage");
        std::fs::create_dir_all(&storage_path).unwrap();
        
        let storage_config = chronik_storage::object_store::ObjectStoreConfig {
            backend: chronik_storage::object_store::StorageBackend::Local {
                path: storage_path.to_string_lossy().to_string(),
            },
            retry: Default::default(),
            ..Default::default()
        };
        let storage: Arc<dyn chronik_storage::object_store::ObjectStore> = Arc::new(
            LocalBackend::new(storage_config).await.unwrap()
        );
        let _pd_endpoints = ["localhost:2379".to_string()];
        let _temp_dir = TempDir::new().unwrap();
        let metadata_store = Arc::new(InMemoryMetadataStore::new());
        
        let config = ProduceHandlerConfig {
            node_id: 1, // Must match InMemoryMetadataStore's leader_id
            auto_create_topics_enable: true,
            ..Default::default()
        };

        let handler = ProduceHandler::new(config, storage, metadata_store).await.unwrap();

        // Test various invalid topic names
        let long_name = "a".repeat(250);
        let invalid_names = vec![
            "",                    // Empty
            long_name.as_str(),   // Too long
            "topic with spaces",  // Contains spaces
            "topic@name",         // Invalid character
            ".",                  // Reserved
            "..",                 // Reserved
            "__consumer_offsets", // Reserved internal topic
        ];
        
        for invalid_name in invalid_names {
            let records_data = create_test_record_batch(
                1234,
                0,
                vec![("key", "value")],
            );
            
            let request = ProduceRequest {
                transactional_id: None,
                acks: 1,
                timeout_ms: 30000,
                topics: vec![
                    ProduceRequestTopic {
                        name: invalid_name.to_string(),
                        partitions: vec![
                            ProduceRequestPartition {
                                index: 0,
                                records: records_data,
                            },
                        ],
                    },
                ],
            };
            
            let response = handler.handle_produce(request, 1).await.unwrap();
            
            // Should fail with error
            assert_ne!(
                response.topics[0].partitions[0].error_code, 
                0,
                "Topic '{}' should have failed auto-creation",
                invalid_name
            );
        }
    }
    
    #[test]
    fn test_topic_name_validation() {
        // Valid names
        assert!(ProduceHandler::is_valid_topic_name("valid-topic"));
        assert!(ProduceHandler::is_valid_topic_name("valid_topic"));
        assert!(ProduceHandler::is_valid_topic_name("valid.topic"));
        assert!(ProduceHandler::is_valid_topic_name("123"));
        assert!(ProduceHandler::is_valid_topic_name("a"));
        assert!(ProduceHandler::is_valid_topic_name("a".repeat(249).as_str()));
        
        // Invalid names
        assert!(!ProduceHandler::is_valid_topic_name(""));
        assert!(!ProduceHandler::is_valid_topic_name("a".repeat(250).as_str()));
        assert!(!ProduceHandler::is_valid_topic_name("."));
        assert!(!ProduceHandler::is_valid_topic_name(".."));
        assert!(!ProduceHandler::is_valid_topic_name("topic with spaces"));
        assert!(!ProduceHandler::is_valid_topic_name("topic@name"));
        assert!(!ProduceHandler::is_valid_topic_name("topic#name"));
        assert!(!ProduceHandler::is_valid_topic_name("topic/name"));
    }
    
    #[test]
    fn test_reserved_topic_names() {
        assert!(ProduceHandler::is_reserved_topic_name("__consumer_offsets"));
        assert!(ProduceHandler::is_reserved_topic_name("__transaction_state"));
        assert!(ProduceHandler::is_reserved_topic_name("__cluster_metadata"));
        assert!(ProduceHandler::is_reserved_topic_name("__telemetry"));
        assert!(ProduceHandler::is_reserved_topic_name("__schemas"));
        assert!(ProduceHandler::is_reserved_topic_name("__anything"));
        
        assert!(!ProduceHandler::is_reserved_topic_name("_single_underscore"));
        assert!(!ProduceHandler::is_reserved_topic_name("normal_topic"));
        assert!(!ProduceHandler::is_reserved_topic_name("consumer_offsets"));
    }

    #[tokio::test]
    async fn test_high_watermark_update_acks_0() {
        use tempfile::TempDir;
        use std::sync::atomic::Ordering;
        
        let temp_dir = TempDir::new().unwrap();
        let produce_config = ProduceHandlerConfig {
            node_id: 1, // Must match InMemoryMetadataStore's leader_id
            ..ProduceHandlerConfig::default()
        };

        let metadata_store = Arc::new(InMemoryMetadataStore::new());

        let object_store_config = chronik_storage::object_store::ObjectStoreConfig {
            backend: chronik_storage::object_store::StorageBackend::Local {
                path: temp_dir.path().join("segments").to_str().unwrap().to_string(),
            },
            ..Default::default()
        };
        let object_store: Arc<dyn chronik_storage::object_store::ObjectStoreTrait> =
            Arc::from(chronik_storage::object_store::ObjectStoreFactory::create(object_store_config).await.unwrap());

        let handler = ProduceHandler::new(
            produce_config,
            object_store,
            metadata_store.clone(),
        ).await.unwrap();

        // Create topic
        let topic_config = TopicConfig {
            partition_count: 1,
            ..Default::default()
        };
        metadata_store.create_topic("test-topic", topic_config).await.unwrap();

        // Produce a message with acks=0
        let request = ProduceRequest {
            transactional_id: None,
            acks: 0, // acks=0
            timeout_ms: 1000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition {
                    index: 0,
                    records: create_simple_record_batch(0, vec!["msg1"]),
                }],
            }],
        };
        
        let response = handler.handle_produce(request, 1).await.unwrap();
        assert_eq!(response.topics[0].partitions[0].error_code, 0);

        // Check that high watermark was updated for acks=0
        let partition_state = handler.partition_states.get(&("test-topic".to_string(), 0)).unwrap();
        let high_watermark = partition_state.high_watermark.load(Ordering::Relaxed);
        assert_eq!(high_watermark, 1, "High watermark should be updated to 1 for acks=0");
    }

    #[tokio::test]
    async fn test_high_watermark_update_acks_1() {
        use tempfile::TempDir;
        use std::sync::atomic::Ordering;

        let temp_dir = TempDir::new().unwrap();
        let produce_config = ProduceHandlerConfig {
            node_id: 1,
            ..ProduceHandlerConfig::default()
        };

        let metadata_store = Arc::new(InMemoryMetadataStore::new());

        let object_store_config = chronik_storage::object_store::ObjectStoreConfig {
            backend: chronik_storage::object_store::StorageBackend::Local {
                path: temp_dir.path().join("segments").to_str().unwrap().to_string(),
            },
            ..Default::default()
        };
        let object_store: Arc<dyn chronik_storage::object_store::ObjectStoreTrait> =
            Arc::from(chronik_storage::object_store::ObjectStoreFactory::create(object_store_config).await.unwrap());

        let handler = ProduceHandler::new(
            produce_config,
            object_store,
            metadata_store.clone(),
        ).await.unwrap();
        
        // Create topic
        let topic_config = TopicConfig {
            partition_count: 1,
            ..Default::default()
        };
        metadata_store.create_topic("test-topic", topic_config).await.unwrap();
        
        // Produce multiple messages with acks=1
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1, // acks=1
            timeout_ms: 1000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition {
                    index: 0,
                    records: create_simple_record_batch(0, vec!["msg1", "msg2", "msg3"]),
                }],
            }],
        };
        
        let response = handler.handle_produce(request, 1).await.unwrap();
        assert_eq!(response.topics[0].partitions[0].error_code, 0);

        // Check that high watermark was updated for acks=1
        let partition_state = handler.partition_states.get(&("test-topic".to_string(), 0)).unwrap();
        let high_watermark = partition_state.high_watermark.load(Ordering::Relaxed);
        assert_eq!(high_watermark, 3, "High watermark should be updated to 3 for acks=1 with 3 messages");
    }

    #[tokio::test]
    async fn test_high_watermark_with_fetch_handler_integration() {
        use tempfile::TempDir;
        use std::sync::atomic::Ordering;

        let temp_dir = TempDir::new().unwrap();
        let produce_config = ProduceHandlerConfig {
            node_id: 1,
            ..ProduceHandlerConfig::default()
        };

        let metadata_store = Arc::new(InMemoryMetadataStore::new());

        let object_store_config = chronik_storage::object_store::ObjectStoreConfig {
            backend: chronik_storage::object_store::StorageBackend::Local {
                path: temp_dir.path().join("segments").to_str().unwrap().to_string(),
            },
            ..Default::default()
        };
        let object_store: Arc<dyn chronik_storage::object_store::ObjectStoreTrait> =
            Arc::from(chronik_storage::object_store::ObjectStoreFactory::create(object_store_config).await.unwrap());

        // Create FetchHandler
        let fetch_handler = Arc::new(crate::fetch_handler::FetchHandler::new(
            metadata_store.clone(),
            object_store.clone(),
        ));

        let mut handler = ProduceHandler::new(
            produce_config,
            object_store.clone(),
            metadata_store.clone(),
        ).await.unwrap();
        
        // Connect fetch handler
        handler.set_fetch_handler(fetch_handler.clone());
        
        // Create topic
        let topic_config = TopicConfig {
            partition_count: 1,
            ..Default::default()
        };
        metadata_store.create_topic("test-topic", topic_config).await.unwrap();
        
        // Produce messages
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 1000,
            topics: vec![ProduceRequestTopic {
                name: "test-topic".to_string(),
                partitions: vec![ProduceRequestPartition {
                    index: 0,
                    records: create_simple_record_batch(0, vec!["msg1", "msg2"]),
                }],
            }],
        };
        
        let response = handler.handle_produce(request, 1).await.unwrap();
        assert_eq!(response.topics[0].partitions[0].error_code, 0);

        // Verify high watermark is updated
        let partition_state = handler.partition_states.get(&("test-topic".to_string(), 0)).unwrap();
        let high_watermark = partition_state.high_watermark.load(Ordering::Relaxed);
        assert_eq!(high_watermark, 2);

        // Note: fetch_partition is now private. Integration testing should be done
        // via the public handle_fetch API in separate integration tests.
    }

    /// Build a ProduceHandler with a real WAL, as both server modes use: produce
    /// waits for the group commit's fsync before answering.
    pub(crate) async fn handler_with_wal(
        temp_dir: &tempfile::TempDir,
        metadata_store: Arc<InMemoryMetadataStore>,
    ) -> ProduceHandler {
        use chronik_wal::config::{CompressionType as WalCompression, WalConfig};

        let wal_config = WalConfig {
            enabled: true,
            data_dir: temp_dir.path().join("wal"),
            segment_size: 16 * 1024 * 1024,
            flush_interval_ms: 10,
            flush_threshold: 1,
            compression: WalCompression::None,
            checkpointing: Default::default(),
            recovery: Default::default(),
            rotation: Default::default(),
            fsync: Default::default(),
            async_io: Default::default(),
        };
        let wal_manager = Arc::new(chronik_wal::WalManager::new(wal_config).await.unwrap());

        let object_store_config = chronik_storage::object_store::ObjectStoreConfig {
            backend: chronik_storage::object_store::StorageBackend::Local {
                path: temp_dir.path().join("segments").to_str().unwrap().to_string(),
            },
            ..Default::default()
        };
        let object_store: Arc<dyn chronik_storage::object_store::ObjectStoreTrait> = Arc::from(
            chronik_storage::object_store::ObjectStoreFactory::create(object_store_config)
                .await
                .unwrap(),
        );

        let produce_config = ProduceHandlerConfig {
            node_id: 1,
            ..ProduceHandlerConfig::default()
        };
        let handler = ProduceHandler::new_with_wal(
            produce_config,
            object_store,
            metadata_store,
            wal_manager.clone(),
        )
        .await
        .unwrap();

        // No followers: with `metadata_store: None` the manager falls back to
        // replicate_serialized(), which still enqueues. We assert on the queue,
        // not on a socket, so no peer is needed.

        handler
    }

    /// RP-1.3: `acks=all` must not answer the client until follower ACKs arrive.
    ///
    /// Before this, `use_async_responses` was `acks != 0`, so `acks=-1` took the
    /// fast path and returned on the leader's own fsync — the ISR quorum code
    /// below it had been unreachable since v2.2.10. A producer asking for the
    /// strongest durability got the weakest guarantee available.
    #[tokio::test]
    async fn acks_all_waits_for_follower_ack() {
        use chronik_common::metadata::traits::PartitionAssignment;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let metadata_store = Arc::new(InMemoryMetadataStore::new());
        let mut handler = handler_with_wal(&temp_dir, metadata_store.clone()).await;

        // Two replicas, and require both (leader + one follower) to acknowledge.
        handler.config.min_insync_replicas = 2;
        let ack_tracker = crate::isr_ack_tracker::IsrAckTracker::new();
        handler.set_isr_ack_tracker(ack_tracker.clone());

        let topic_config = TopicConfig {
            partition_count: 1,
            ..Default::default()
        };
        metadata_store.create_topic("quorum-topic", topic_config).await.unwrap();
        metadata_store
            .assign_partition(PartitionAssignment {
                topic: "quorum-topic".to_string(),
                partition: 0,
                broker_id: 1,
                is_leader: true,
                replicas: vec![1, 2],
                leader_id: 1,
                leader_epoch: 0, // assigned by the metadata store
                isr: Vec::new(),
            })
            .await
            .unwrap();

        let request = ProduceRequest {
            transactional_id: None,
            acks: -1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: "quorum-topic".to_string(),
                partitions: vec![ProduceRequestPartition {
                    index: 0,
                    records: create_simple_record_batch(0, vec!["m1"]),
                }],
            }],
        };

        let handler = Arc::new(handler);
        let produce = tokio::spawn({
            let handler = handler.clone();
            async move { handler.handle_produce(request, 1).await }
        });

        // The leader self-ACKs immediately (1 of 2). With no follower ACK the
        // produce must still be outstanding.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            !produce.is_finished(),
            "acks=all answered the client before any follower acknowledged"
        );

        // Follower 2 acknowledges. The ACK carries the follower's log end offset
        // (base_offset + record_count), not the base offset — one record written
        // from offset 0 means an LEO of 1. Quorum of 2 reached → produce completes.
        ack_tracker.record_ack("quorum-topic", 0, 1, 2);

        let response = tokio::time::timeout(std::time::Duration::from_secs(10), produce)
            .await
            .expect("acks=all did not complete after the follower ACK")
            .unwrap()
            .unwrap();
        assert_eq!(
            response.topics[0].partitions[0].error_code, 0,
            "produce failed after quorum was reached"
        );
    }

    /// Set up a two-replica partition led by node 1 with `min_insync_replicas=2`
    /// and the given published in-sync set.
    async fn acks_all_partition(
        temp_dir: &tempfile::TempDir,
        topic: &str,
        isr: Vec<u64>,
    ) -> (Arc<ProduceHandler>, Arc<crate::isr_ack_tracker::IsrAckTracker>) {
        use chronik_common::metadata::traits::PartitionAssignment;

        let metadata_store = Arc::new(InMemoryMetadataStore::new());
        let mut handler = handler_with_wal(temp_dir, metadata_store.clone()).await;
        handler.config.min_insync_replicas = 2;
        let ack_tracker = crate::isr_ack_tracker::IsrAckTracker::new();
        handler.set_isr_ack_tracker(ack_tracker.clone());

        let topic_config = TopicConfig {
            partition_count: 1,
            ..Default::default()
        };
        metadata_store.create_topic(topic, topic_config).await.unwrap();
        metadata_store
            .assign_partition(PartitionAssignment {
                topic: topic.to_string(),
                partition: 0,
                broker_id: 1,
                is_leader: true,
                replicas: vec![1, 2],
                leader_id: 1,
                leader_epoch: 0,
                isr,
            })
            .await
            .unwrap();
        (Arc::new(handler), ack_tracker)
    }

    fn idempotent_batch(producer_id: i64, base_sequence: i32, messages: Vec<&str>) -> Vec<u8> {
        let mut batch = KafkaRecordBatch::new(
            0,
            chrono::Utc::now().timestamp_millis(),
            producer_id,
            0, // producer_epoch
            base_sequence,
            CompressionType::None,
            false,
        );
        for msg in messages {
            batch.add_record(
                None,
                Some(bytes::Bytes::from(msg.to_string())),
                vec![],
                chrono::Utc::now().timestamp_millis(),
            );
        }
        batch.encode().unwrap().to_vec()
    }

    fn acks_all_request(topic: &str, records: Vec<u8>) -> ProduceRequest {
        ProduceRequest {
            transactional_id: None,
            acks: -1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: topic.to_string(),
                partitions: vec![ProduceRequestPartition { index: 0, records }],
            }],
        }
    }

    /// acks=1 waits for its own commit receipt and answers with the standard
    /// response: its real base offset and the partition's log start.
    ///
    /// It used to be answered by a ResponsePipeline task the commit callback
    /// spawned, which reported `log_start_offset: -1` (and `log_append_time: -1`
    /// even on LogAppendTime batches) and left many requests waiting ~17 ms for
    /// that task to run.
    #[tokio::test]
    async fn acks_1_answers_from_its_own_commit_with_the_real_offsets() {
        use chronik_common::metadata::traits::PartitionAssignment;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let metadata_store = Arc::new(InMemoryMetadataStore::new());
        let handler = handler_with_wal(&temp_dir, metadata_store.clone()).await;
        let topic_config = TopicConfig {
            partition_count: 1,
            ..Default::default()
        };
        metadata_store.create_topic("one", topic_config).await.unwrap();
        metadata_store
            .assign_partition(PartitionAssignment {
                topic: "one".to_string(),
                partition: 0,
                broker_id: 1,
                is_leader: true,
                replicas: vec![1],
                leader_id: 1,
                leader_epoch: 0,
                isr: vec![1],
            })
            .await
            .unwrap();

        for round in 0..3i64 {
            let request = ProduceRequest {
                transactional_id: None,
                acks: 1,
                timeout_ms: 5000,
                topics: vec![ProduceRequestTopic {
                    name: "one".to_string(),
                    partitions: vec![ProduceRequestPartition {
                        index: 0,
                        records: create_simple_record_batch(0, vec!["a", "b"]),
                    }],
                }],
            };
            let response = tokio::time::timeout(Duration::from_secs(5), handler.handle_produce(request, 1))
                .await
                .expect("acks=1 must be answered once its batch is committed")
                .unwrap();
            let answer = &response.topics[0].partitions[0];
            assert_eq!(answer.error_code, 0, "round {round}");
            assert_eq!(answer.base_offset, round * 2, "round {round}: base offset");
            assert_eq!(answer.log_start_offset, 0, "round {round}: log start, not -1");
        }

        let state = handler.partition_states.get(&("one".to_string(), 0)).unwrap();
        assert_eq!(state.high_watermark.load(Ordering::SeqCst), 6);
    }

    /// With the in-sync set already below `min_insync_replicas`, acks=all is
    /// refused at once and NOTHING is written, as in Kafka.
    ///
    /// Refusing only after the write (the 30 s quorum timeout) left the batch in
    /// the leader's log, and the producer's retry was then answered "duplicate",
    /// which clients count as success.
    #[tokio::test]
    async fn acks_all_is_refused_before_writing_when_the_isr_is_too_small() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let (handler, ack_tracker) = acks_all_partition(&temp_dir, "thin", vec![1]).await;

        let started = std::time::Instant::now();
        let response = handler
            .handle_produce(acks_all_request("thin", create_simple_record_batch(0, vec!["a"])), 1)
            .await
            .unwrap();
        assert_eq!(
            response.topics[0].partitions[0].error_code,
            chronik_protocol::produce_types::error_codes::NOT_ENOUGH_REPLICAS
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "refusal must not wait");
        assert_eq!(
            ack_tracker.replica_offset("thin", 0, 1),
            None,
            "the leader acknowledged a write it should have refused"
        );
        let state = handler.partition_states.get(&("thin".to_string(), 0));
        let next = state.map(|s| s.next_offset.load(Ordering::SeqCst)).unwrap_or(0);
        assert_eq!(next, 0, "a refused acks=all batch reserved offsets");
    }

    /// A retry of a batch the leader holds but no follower has must not be
    /// acknowledged until the follower has it.
    ///
    /// Clients treat DUPLICATE_SEQUENCE_NUMBER as success. Answering it at once
    /// told the producer its write was replicated when only the leader held it
    /// (measured: 10 records "delivered" at acks=all with both followers dead).
    #[tokio::test]
    async fn an_acks_all_duplicate_waits_for_the_quorum() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        // Published set empty = "not measured yet": no pre-write refusal, so the
        // write lands and the retry reaches the duplicate path.
        let (handler, ack_tracker) = acks_all_partition(&temp_dir, "dup", Vec::new()).await;

        let batch = idempotent_batch(7, 0, vec!["x", "y"]);
        let first = tokio::spawn({
            let handler = handler.clone();
            let batch = batch.clone();
            async move { handler.handle_produce(acks_all_request("dup", batch), 1).await }
        });
        // Let the original reach the log and its quorum wait.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!first.is_finished(), "original answered before any follower acknowledged");

        let retry = tokio::spawn({
            let handler = handler.clone();
            async move { handler.handle_produce(acks_all_request("dup", batch), 2).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            !retry.is_finished(),
            "the duplicate was answered while no follower held the batch"
        );

        // Follower 2 reaches the end of the batch (2 records from offset 0).
        ack_tracker.record_ack("dup", 0, 2, 2);

        let wait = std::time::Duration::from_secs(10);
        let first = tokio::time::timeout(wait, first).await.unwrap().unwrap().unwrap();
        let retry = tokio::time::timeout(wait, retry).await.unwrap().unwrap().unwrap();
        assert_eq!(first.topics[0].partitions[0].error_code, 0);
        assert_eq!(
            retry.topics[0].partitions[0].error_code,
            ErrorCode::DuplicateSequenceNumber.code(),
            "once replicated, the retry is answered as the duplicate it is"
        );
    }

    // Helper function to create simple test record batches (for integration tests)
    fn create_simple_record_batch(base_offset: i64, messages: Vec<&str>) -> Vec<u8> {
        use bytes::Bytes;

        let mut batch = KafkaRecordBatch::new(
            base_offset,
            chrono::Utc::now().timestamp_millis(),
            -1, // producer_id
            -1, // producer_epoch
            -1, // base_sequence
            CompressionType::None,
            false, // is_transactional
        );

        for msg in messages.iter() {
            batch.add_record(
                None,               // key
                Some(Bytes::from(msg.to_string())),
                vec![],             // headers
                chrono::Utc::now().timestamp_millis(),
            );
        }

        batch.encode().unwrap().to_vec()
    }

    /// RP-3: a produced batch must come out of the leader carrying the leader's
    /// epoch, and that epoch must be recorded in the node's leadership history.
    ///
    /// The wiring has several places to silently do nothing — no assignment for
    /// the partition, a non-v2 batch, an epoch of -1 — and each of them returns
    /// the batch untouched by design. This pins the case where it must act.
    #[tokio::test]
    async fn a_produced_batch_carries_the_leader_epoch() {
        use chronik_common::metadata::traits::PartitionAssignment;

        let (handler, _temp) = create_test_handler().await;

        let topic_config = TopicConfig {
            partition_count: 1,
            ..Default::default()
        };
        let _ = handler.metadata_store.create_topic("epoch-topic", topic_config).await;

        // Leadership starts elsewhere and moves HERE, so the current epoch is 1
        // rather than the default 0 — a test that passed with 0 could not
        // distinguish "stamped" from "left at its initial value". The final
        // leader must be this node or the produce is rejected as NOT_LEADER.
        for leader in [2u64, 1u64] {
            handler.metadata_store
                .assign_partition(PartitionAssignment {
                    topic: "epoch-topic".to_string(),
                    partition: 0,
                    broker_id: leader as i32,
                    is_leader: true,
                    replicas: vec![1, 2],
                    leader_id: leader,
                    leader_epoch: 0,
                    isr: Vec::new(),
                })
                .await
                .unwrap();
        }

        let records_data = create_test_record_batch(0, 0, vec![("k", "v")]);
        let request = ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: "epoch-topic".to_string(),
                partitions: vec![ProduceRequestPartition { index: 0, records: records_data }],
            }],
        };

        let response = handler.handle_produce(request, 1).await.unwrap();
        assert_eq!(response.topics[0].partitions[0].error_code, 0, "produce must succeed");

        // Assert against the store's own current epoch rather than a literal:
        // topic creation seeds an assignment of its own, so the absolute number
        // depends on plumbing this test has no reason to pin. What must hold is
        // that the batch was stamped with whatever the partition's current epoch
        // is — and that it is not still 0, or the assertion could not tell
        // "stamped" from "left at its initial value".
        let current = handler
            .metadata_store
            .get_partition_leader_epoch("epoch-topic", 0)
            .await
            .unwrap()
            .expect("the partition has an assignment");
        assert!(current > 0, "leadership changed, so the epoch must have moved off 0");

        // observe_append only runs when stamp_leader_epoch actually rewrote bytes,
        // so a recorded epoch here also proves the batch on the wire carries it.
        // The byte-level guarantee (and that the CRC survives) is pinned
        // separately in replication::leader_epoch::stamp_tests.
        assert_eq!(
            handler.leader_epochs().latest_epoch("epoch-topic", 0),
            Some(current),
            "the append must be stamped with, and recorded under, the current leader epoch"
        );
    }

    /// A follower's log end has to follow what it replicates.
    ///
    /// Nothing else advances `next_offset` on a replica — the apply path takes
    /// its offsets from the leader — so when this method only moved the
    /// watermark, a replica that had replicated N records still reported the log
    /// end of its *first* batch. Elect that replica and it assigns offsets from
    /// there, overwriting records it already holds; the returning ex-leader is
    /// then told its epoch ended at that offset and truncates committed data to
    /// match. It stayed hidden while a test's records arrived in one batch.
    #[tokio::test]
    async fn replicating_a_second_batch_advances_the_log_end_not_just_the_watermark() {
        let (handler, _tmp) = create_test_handler().await;

        // First replicated batch: no partition state yet, so it is created here.
        handler.update_high_watermark("test-topic", 0, 44).await.unwrap();
        assert_eq!(handler.get_log_end_offset("test-topic", 0).await, 44);

        // Second batch, against existing state — the case that used to move only
        // the watermark.
        handler.update_high_watermark("test-topic", 0, 100).await.unwrap();
        assert_eq!(
            handler.get_log_end_offset("test-topic", 0).await,
            100,
            "the log end must track every replicated batch, not just the first"
        );
    }

    /// The mechanism, exactly as captured from a failing divergence run:
    ///
    /// ```text
    /// Created partition state for t-0 with watermark 79
    /// WM_SKIP t-0: 100 <= 100 (current), log end stays 79
    /// ```
    ///
    /// The WAL commit callback raises the watermark on its own. When the log end
    /// was only updated inside an "is the watermark increasing?" guard, that
    /// callback getting there first pinned the log end forever — and an elected
    /// replica then assigned offsets over records it already held.
    #[tokio::test]
    async fn a_watermark_raised_elsewhere_does_not_strand_the_log_end() {
        let (handler, _tmp) = create_test_handler().await;

        // First replicated batch creates the state at 79.
        handler.update_high_watermark("test-topic", 0, 79).await.unwrap();
        assert_eq!(handler.get_log_end_offset("test-topic", 0).await, 79);

        // The WAL commit callback runs for records already on disk and moves the
        // watermark by itself.
        handler.update_high_watermark_from_wal("test-topic", 0, 100);

        // Replication now reports the same 100. Under the old guard this was
        // "not increasing" and the log end stayed at 79.
        handler.update_high_watermark("test-topic", 0, 100).await.unwrap();
        assert_eq!(
            handler.get_log_end_offset("test-topic", 0).await,
            100,
            "the log end must reach the watermark whichever path raised it"
        );
    }

    /// The leader assigns offsets ahead of the watermark, and a watermark update
    /// must never drag its log end backwards.
    #[tokio::test]
    async fn a_watermark_update_never_lowers_the_log_end() {
        let (handler, _tmp) = create_test_handler().await;

        handler.update_high_watermark("test-topic", 0, 100).await.unwrap();
        let state = handler
            .partition_states
            .get(&("test-topic".to_string(), 0))
            .unwrap()
            .clone();
        // Stand in for a leader that has assigned offsets it has not yet acked.
        state.next_offset.store(150, Ordering::SeqCst);

        handler.update_high_watermark("test-topic", 0, 120).await.unwrap();
        assert_eq!(
            handler.get_log_end_offset("test-topic", 0).await,
            150,
            "the watermark caught up, but the log end must stay where the leader put it"
        );
    }

    /// A restart rebuilds partition state from WAL recovery (or a follower's
    /// first replicated batch); both started the log start at 0, so the
    /// deleted records were readable again and the watermark sync then stored
    /// the 0 over the deletion.
    #[tokio::test]
    async fn the_log_start_survives_a_restart() {
        let store = Arc::new(InMemoryMetadataStore::new());
        let before = tempfile::tempdir().unwrap();
        let handler = handler_with_wal(&before, store.clone()).await;
        handler.update_high_watermark("t", 0, 100).await.unwrap();
        handler.update_high_watermark("t", 1, 100).await.unwrap();
        assert_eq!(handler.delete_records("t", 0, 60).await, Ok(60));
        assert_eq!(handler.delete_records("t", 1, 70).await, Ok(70));

        let after = tempfile::tempdir().unwrap();
        let restarted = handler_with_wal(&after, store).await;
        restarted.restore_partition_state("t", 0, 100).await.unwrap();
        restarted.update_high_watermark("t", 1, 100).await.unwrap();
        assert_eq!(restarted.get_log_start_offset("t", 0).await, 60, "restored by WAL recovery");
        assert_eq!(restarted.get_log_start_offset("t", 1).await, 70, "created by replication");
    }

    /// #229: the WAL a restart finds can be an old segment kept back for a
    /// follower, everything after it archived and reclaimed. The log goes on
    /// from the archive's end, not from that segment's.
    #[tokio::test]
    async fn a_leftover_wal_segment_does_not_rewind_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let handler = handler_with_wal(&dir, Arc::new(InMemoryMetadataStore::new())).await;
        for (first, last) in [(0, 21_451), (21_452, 388_604)] {
            let key = chronik_storage::archive::archived_segment_key("t", 0, first, last);
            handler.storage.put(&key, bytes::Bytes::from_static(b"x")).await.unwrap();
        }
        handler.restore_partition_state("t", 0, 21_452).await.unwrap();
        assert_eq!(handler.get_log_end_offset("t", 0).await, 388_605);
        assert_eq!(handler.get_high_watermark("t", 0).await.unwrap(), 388_605);

        // A WAL ahead of the archive, the usual case, still decides.
        let key = chronik_storage::archive::archived_segment_key("t", 1, 0, 99);
        handler.storage.put(&key, bytes::Bytes::from_static(b"x")).await.unwrap();
        handler.restore_partition_state("t", 1, 150).await.unwrap();
        assert_eq!(handler.get_log_end_offset("t", 1).await, 150);
    }

    fn idem_produce(topic: &str, records: Vec<u8>) -> ProduceRequest {
        ProduceRequest {
            transactional_id: None,
            acks: 1,
            timeout_ms: 30000,
            topics: vec![ProduceRequestTopic {
                name: topic.to_string(),
                partitions: vec![ProduceRequestPartition { index: 0, records }],
            }],
        }
    }

    async fn produce_code(handler: &ProduceHandler, topic: &str, batch: Vec<u8>) -> i16 {
        handler.handle_produce(idem_produce(topic, batch), 1).await.unwrap().topics[0].partitions[0].error_code
    }

    /// The producer fields are read from the batch header where Kafka puts them.
    #[test]
    fn a_batch_header_gives_its_producer_fields() {
        let batch = create_test_record_batch(4242, 17, vec![("a", "1"), ("b", "2"), ("c", "3")]);
        assert_eq!(
            LogProducerBatch::from_kafka_batch(&batch),
            Some(LogProducerBatch { producer_id: 4242, producer_epoch: 0, base_sequence: 17, record_count: 3, is_control: false })
        );
        assert_eq!(LogProducerBatch::from_kafka_batch(&batch[..60]), None);
    }

    /// A replica promoted by failover knows the producer from the batches it
    /// replicated: the producer's resend is a duplicate, its next batch is in
    /// order. Before, the new leader knew nothing: the resend of sequence 0
    /// was written a second time and sequence 3 was refused as out of order.
    #[tokio::test]
    async fn a_new_leader_knows_the_producers_it_replicated() {
        let (handler, _tmp) = create_test_handler().await;
        let first = create_test_record_batch(7171, 0, vec![("a", "1"), ("b", "2"), ("c", "3")]);
        handler
            .observe_producer_batch("test-topic", 0, LogProducerBatch::from_kafka_batch(&first).unwrap())
            .await;
        assert_eq!(
            produce_code(&handler, "test-topic", first).await,
            ErrorCode::DuplicateSequenceNumber.code(),
            "a resend of a replicated batch is a duplicate"
        );
        let next = create_test_record_batch(7171, 3, vec![("d", "4")]);
        assert_eq!(produce_code(&handler, "test-topic", next).await, 0, "the next batch is in order");
    }

    /// A batch cut away by truncation is written again when its producer
    /// resends it, not answered as a duplicate of records the log no longer
    /// holds (a success to the client, and the records lost).
    #[tokio::test]
    async fn truncation_forgets_the_sequences_it_cut() {
        let store = Arc::new(InMemoryMetadataStore::new());
        store
            .create_topic(
                "t",
                chronik_common::metadata::TopicConfig {
                    partition_count: 1,
                    replication_factor: 1,
                    retention_ms: None,
                    segment_bytes: 1024 * 1024 * 1024,
                    config: std::collections::HashMap::new(),
                },
            )
            .await
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let handler = handler_with_wal(&tmp, store).await;
        let first = create_test_record_batch(8181, 0, vec![("a", "1"), ("b", "2"), ("c", "3")]);
        let second = create_test_record_batch(8181, 3, vec![("d", "4"), ("e", "5")]);
        assert_eq!(produce_code(&handler, "t", first).await, 0);
        assert_eq!(produce_code(&handler, "t", second.clone()).await, 0);

        let wal = handler.wal_manager.clone().unwrap();
        wal.truncate_to("t", 0, 3).await.unwrap();
        handler.reset_offsets_after_truncation("t", 0, 3).await.unwrap();

        assert_eq!(produce_code(&handler, "t", second).await, 0, "the cut batch is written again");
        let again = create_test_record_batch(8181, 3, vec![("d", "4"), ("e", "5")]);
        assert_eq!(
            produce_code(&handler, "t", again).await,
            ErrorCode::DuplicateSequenceNumber.code(),
            "and, once written, recognised"
        );
    }

    /// A batch of one record at `offset`, of producer 7's transaction when
    /// `transactional`.
    fn canonical_batch(offset: i64, transactional: bool) -> chronik_storage::canonical_record::CanonicalRecord {
        use chronik_storage::canonical_record::{CanonicalRecord, CanonicalRecordEntry, CompressionType, TimestampType};
        CanonicalRecord {
            base_offset: offset,
            partition_leader_epoch: 0,
            producer_id: if transactional { 7 } else { -1 },
            producer_epoch: if transactional { 0 } else { -1 },
            base_sequence: -1,
            is_transactional: transactional,
            is_control: false,
            compression: CompressionType::None,
            timestamp_type: TimestampType::CreateTime,
            base_timestamp: 0,
            max_timestamp: 0,
            records: vec![CanonicalRecordEntry {
                offset,
                timestamp: 0,
                key: None,
                value: Some(b"v".to_vec()),
                headers: vec![],
                attributes: 0,
            }],
            compressed_records_wire_bytes: None,
            original_v1_wire_format: None,
            original_v2_wire_format: None,
        }
    }

    /// A transaction that began before the window the boot replay reads is
    /// still found, on a topic whose WAL keeps the segments it has records in
    /// (one with a store derived from the log); other topics read the window
    /// only.
    #[tokio::test]
    async fn a_transaction_open_before_the_replay_window_is_not_forgotten() {
        let store = Arc::new(InMemoryMetadataStore::new());
        let topic = |searchable: bool| chronik_common::metadata::TopicConfig {
            partition_count: 1,
            replication_factor: 1,
            retention_ms: None,
            segment_bytes: 1024 * 1024 * 1024,
            config: if searchable {
                std::collections::HashMap::from([("searchable".to_string(), "true".to_string())])
            } else {
                std::collections::HashMap::new()
            },
        };
        store.create_topic("shown", topic(true)).await.unwrap();
        store.create_topic("plain", topic(false)).await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let handler = handler_with_wal(&tmp, store).await;
        let wal = handler.wal_manager.clone().unwrap();
        for t in ["shown", "plain"] {
            // Offset 2 opens a transaction; the window begins at 6.
            for offset in 0..10 {
                let batch = canonical_batch(offset, offset == 2);
                wal.append_canonical(t.to_string(), 0, bincode::serialize(&batch).unwrap(), offset, offset, 1)
                    .await
                    .unwrap();
            }
            handler.replay_transactions_before(t, 0, 6).await;
        }
        assert_eq!(handler.transaction_index().stable_end("shown", 0), 2);
        assert_eq!(handler.transaction_index().stable_end("plain", 0), i64::MAX);

        // What the archived state accounts for is not read again.
        handler.transaction_index().seed(
            "shown",
            0,
            Some(chronik_storage::txn_state::TxnState { through: 6, ..Default::default() }),
        );
        handler.replay_transactions_before("shown", 0, 6).await;
        assert_eq!(handler.transaction_index().stable_end("shown", 0), i64::MAX);
    }

    /// Moving the log start trims the leader-epoch history below it.
    #[tokio::test]
    async fn delete_records_trims_the_epoch_history() {
        let store = Arc::new(InMemoryMetadataStore::new());
        let tmp = tempfile::tempdir().unwrap();
        let handler = handler_with_wal(&tmp, store).await;
        handler.update_high_watermark("t", 0, 300).await.unwrap();
        for (epoch, start) in [(0, 0), (1, 100), (2, 200)] {
            handler.leader_epochs().observe_append("t", 0, epoch, start);
        }
        handler.delete_records("t", 0, 150).await.unwrap();
        let history: Vec<_> =
            handler.leader_epochs().snapshot("t", 0).iter().map(|e| (e.epoch, e.start_offset)).collect();
        assert_eq!(history, vec![(1, 150), (2, 200)]);
    }

    /// A produce forwarded to a partition's leader parses there as written:
    /// the client id was encoded as a compact string in a header that carries
    /// a plain one, so the leader read a 4,195-byte id and refused every
    /// forwarded write (transaction markers for partitions led elsewhere
    /// were never written).
    #[test]
    fn a_forwarded_produce_parses_on_the_leader() {
        let mut frame = forward_produce_frame("orders", 3, b"batch-bytes", -1, Some("tx-1"));
        let len = bytes::Buf::get_i32(&mut frame);
        assert_eq!(len as usize, frame.len());
        let header = chronik_protocol::parser::parse_request_header(&mut frame).unwrap();
        assert_eq!(header.client_id.as_deref(), Some(FORWARD_CLIENT_ID));
        assert!(matches!(header.api_key, chronik_protocol::parser::ApiKey::Produce));
        assert_eq!(header.api_version, 9);
        let request = chronik_protocol::handler::ProtocolHandler::new()
            .parse_produce_request(&header, &mut frame)
            .unwrap();
        assert_eq!(request.transactional_id.as_deref(), Some("tx-1"));
        assert_eq!(request.acks, -1);
        assert_eq!(request.topics.len(), 1);
        assert_eq!(request.topics[0].name, "orders");
        assert_eq!(request.topics[0].partitions[0].index, 3);
        assert_eq!(&request.topics[0].partitions[0].records[..], b"batch-bytes");
    }
}

#[cfg(test)]
mod batch_record_count_tests {
    use super::batch_record_count;

    /// A v2 batch header (and `body` bytes of records) declaring `count` records.
    fn v2_batch(count: i32, body: usize) -> Vec<u8> {
        let mut b = vec![0u8; 61 + body];
        let batch_len = (b.len() - 12) as i32;
        b[8..12].copy_from_slice(&batch_len.to_be_bytes());
        b[16] = 2; // magic
        b[57..61].copy_from_slice(&count.to_be_bytes());
        b
    }

    #[test]
    fn counts_the_records_of_every_batch() {
        assert_eq!(batch_record_count(&v2_batch(500, 40)), 500);
        let mut two = v2_batch(3, 10);
        two.extend(v2_batch(5, 7));
        assert_eq!(batch_record_count(&two), 8, "two batches in one record set");
    }

    #[test]
    fn unknown_shapes_count_as_one_record() {
        assert_eq!(batch_record_count(&[]), 1);
        let mut legacy = v2_batch(9, 0);
        legacy[16] = 1; // magic 1: no recordsCount field
        assert_eq!(batch_record_count(&legacy), 1);
        assert_eq!(batch_record_count(&v2_batch(9, 0)[..30]), 1, "truncated header");
    }
}
