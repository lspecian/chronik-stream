//! Hot Buffer for In-Memory SQL Queries (v2.2.23)
//!
//! Provides sub-second SQL query latency by maintaining an in-memory cache
//! of recent records that haven't yet been written to Parquet files.
//!
//! ## Architecture
//!
//! ```text
//! Producer → WAL (sync) → HotDataBuffer (in-memory) → Immediately queryable
//!                      → [30-60s] → Parquet files → Cold data queryable
//!
//! SQL Query = UNION(hot_data, cold_data) with offset-based deduplication
//! ```
//!
//! ## How It Works
//!
//! 1. HotDataBuffer reads recent records from WAL using WalManager.read_from()
//! 2. Decodes each WAL V2 batch (see [`WalBatchDecoder`])
//! 3. Converts each record to Arrow RecordBatch (using DataFusion's arrow types)
//! 4. Creates a DataFusion MemTable for zero-copy querying
//!
//! ## Configuration
//!
//! ```bash
//! CHRONIK_HOT_BUFFER_ENABLED=true           # default: true
//! CHRONIK_HOT_BUFFER_MAX_BYTES=2GB          # per node; default: 1/16 of the memory, at most 512MB
//! CHRONIK_HOT_BUFFER_MAX_RECORDS=100000     # per partition of a topic without Parquet
//! CHRONIK_HOT_BUFFER_REFRESH_MS=1000        # default: 1000ms
//! ```

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use dashmap::DashMap;
use tracing::{debug, warn};

// Use DataFusion's re-exported arrow types to avoid version conflicts
// DataFusion 44 uses arrow 53.x, while direct arrow deps are 54.x
use datafusion::arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, Int32Array, Int64Array, Int8Array, RecordBatch,
    StringBuilder, TimestampMillisecondArray,
};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use datafusion::catalog::Session;
use datafusion::datasource::{TableProvider, TableType};
use datafusion::logical_expr::{Operator, TableProviderFilterPushDown};
use datafusion::error::Result as DFResult;
use datafusion::datasource::memory::MemorySourceConfig;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::prelude::*;

use chronik_wal::{WalManager, WalRecord};

// ============================================================================
// WAL batch decoding
// ============================================================================

/// One record of a WAL batch, as the hot buffer needs it, in the batch's own
/// bytes: it is copied once, into its column.
#[derive(Debug, Clone, Copy)]
pub struct WalRow<'a> {
    pub offset: i64,
    pub timestamp_ms: i64,
    /// 0 = CreateTime, 1 = LogAppendTime.
    pub timestamp_type: i8,
    pub key: Option<&'a [u8]>,
    /// `None`: the record has no value (a tombstone), which is not an empty one.
    pub value: Option<&'a [u8]>,
}

/// Hands each record of a V2 WAL payload (`flags`, `canonical_data`) to the
/// function given, in offset order.
///
/// The payload is a Kafka batch or a bincode `CanonicalRecord`
/// (`chronik_wal::WAL_FLAG_KAFKA_BATCH`); decoding either needs
/// chronik-storage, which depends on this crate, so the server passes
/// chronik-storage's decoder in.
pub type WalBatchDecoder =
    Arc<dyn Fn(u8, &[u8], &mut dyn FnMut(WalRow<'_>)) -> Result<()> + Send + Sync>;

/// Says of each batch of the log whether a `read_committed` consumer is given
/// it (`chronik_common::txn::Fate`): the hot buffer serves those batches and
/// no other, as Parquet holds them. The server passes its transaction index.
pub trait CommittedBatches: Send + Sync {
    /// The fate of the batch in a V2 WAL payload (`flags`, `canonical_data`).
    fn fate(&self, topic: &str, partition: i32, flags: u8, payload: &[u8]) -> chronik_common::txn::Fate;
}

/// Hot rows' memory when nothing says otherwise; the server passes a share of
/// the memory it may use.
pub const DEFAULT_MAX_BYTES: usize = 512 << 20;

/// Configuration for the hot buffer
#[derive(Debug, Clone)]
pub struct HotBufferConfig {
    /// Whether hot buffer is enabled
    pub enabled: bool,
    /// Newest messages kept per partition of a topic that is not written to
    /// Parquet: the hot buffer is all `/_sql` has of it. A topic that is
    /// (`columnar.enabled`) keeps every record waiting for Parquet, within
    /// `max_bytes`. 0 keeps nothing of either.
    pub max_records_per_partition: usize,
    /// Memory for hot rows on this node, over every topic queried lately. A
    /// partition nearing it is written to Parquet early ([`EarlyFlush`]); at
    /// it, a partition's newest records wait until that has made room, so what
    /// a query sees of a partition has no holes (#247).
    pub max_bytes: usize,
    /// Refresh interval in milliseconds (how often to check for new records)
    pub refresh_interval_ms: u64,
}

impl Default for HotBufferConfig {
    fn default() -> Self {
        Self {
            enabled: std::env::var("CHRONIK_HOT_BUFFER_ENABLED")
                .map(|v| v.to_lowercase() == "true")
                .unwrap_or(true), // Enabled by default
            max_records_per_partition: std::env::var("CHRONIK_HOT_BUFFER_MAX_RECORDS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(100_000),
            max_bytes: std::env::var("CHRONIK_HOT_BUFFER_MAX_BYTES")
                .ok()
                .and_then(|_| chronik_common::env::bytes("CHRONIK_HOT_BUFFER_MAX_BYTES"))
                .map_or(DEFAULT_MAX_BYTES, |b| b as usize),
            refresh_interval_ms: std::env::var("CHRONIK_HOT_BUFFER_REFRESH_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000),
        }
    }
}

/// Key for topic-partition identification
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct TopicPartition {
    pub topic: String,
    pub partition: i32,
}

impl TopicPartition {
    pub fn new(topic: impl Into<String>, partition: i32) -> Self {
        Self {
            topic: topic.into(),
            partition,
        }
    }
}

/// Rows of one partition read from the WAL in one go, in offset order.
#[derive(Debug, Clone)]
struct HotChunk {
    batch: RecordBatch,
    first: i64,
    last: i64,
    bytes: usize,
}

/// One partition's hot rows: its records above `bound`, in offset order.
///
/// Kept between queries and only added to: a refresh reads what the log
/// gained since `last` instead of everything unflushed again. Up to v2.23.9
/// it was one batch of at most the newest 100,000 records, read anew by a
/// query every second.
#[derive(Debug, Default)]
struct HotPartition {
    chunks: Vec<HotChunk>,
    /// Parquet serves up to here (and nothing is served below the log start);
    /// `None`: nothing flushed.
    bound: Option<i64>,
    /// The WAL's truncation epoch the rows were read in.
    epoch: u64,
    /// The highest offset read from the log so far, whether it gave a row or
    /// not (transaction markers and aborted records give none).
    scanned: Option<i64>,
    refreshed_ms: u64,
    /// When a query last read it.
    used_ms: u64,
    bytes: usize,
}

impl HotPartition {
    fn last(&self) -> Option<i64> {
        self.chunks.last().map(|c| c.last)
    }

    /// Forget the rows, and how far the log was read.
    fn clear(&mut self) {
        self.chunks.clear();
        self.scanned = None;
    }

    fn rows(&self) -> usize {
        self.chunks.iter().map(|c| c.batch.num_rows()).sum()
    }

    /// Drop the rows at or below `bound`.
    fn trim_to(&mut self, bound: i64) {
        self.chunks.retain(|c| c.last > bound);
        if let Some(c) = self.chunks.first_mut().filter(|c| c.first <= bound) {
            let below = offsets_of(&c.batch).map_or(0, |o| o.values().partition_point(|&o| o <= bound));
            c.drop_front(below);
        }
    }

    /// Drop the oldest rows until at most `max` are left.
    fn trim_rows(&mut self, max: usize) {
        let mut extra = self.rows().saturating_sub(max);
        while extra > 0 {
            let first = &mut self.chunks[0];
            if first.batch.num_rows() <= extra {
                extra -= first.batch.num_rows();
                self.chunks.remove(0);
            } else {
                first.drop_front(extra);
                extra = 0;
            }
        }
    }

    /// Add newer rows, joined to the last chunk while that is small: a slow
    /// topic gains a few rows per refresh.
    fn push(&mut self, chunk: HotChunk) -> Result<()> {
        if let Some(last) = self.chunks.last_mut().filter(|l| l.batch.num_rows() < CHUNK_MESSAGES / 2) {
            let schema = last.batch.schema();
            last.batch = datafusion::arrow::compute::concat_batches(&schema, [&last.batch, &chunk.batch])?;
            last.last = chunk.last;
            last.bytes += chunk.bytes;
        } else {
            self.chunks.push(chunk);
        }
        Ok(())
    }
}

impl HotChunk {
    fn drop_front(&mut self, rows: usize) {
        let kept = self.batch.num_rows() - rows;
        self.bytes = self.bytes * kept / self.batch.num_rows().max(1);
        self.batch = self.batch.slice(rows, kept);
        if let Some(first) = offsets_of(&self.batch).filter(|o| !o.is_empty()).map(|o| o.value(0)) {
            self.first = first;
        }
    }
}

fn offsets_of(batch: &RecordBatch) -> Option<&Int64Array> {
    batch.column_by_name("_offset").and_then(|c| c.as_any().downcast_ref())
}

/// Messages read from the WAL per step (a batch is never split, so a step may
/// return a little more).
const CHUNK_MESSAGES: usize = 8_192;
/// And at most this many bytes of them (always one batch).
const CHUNK_BYTES: usize = 8 << 20;

/// Hot rows not read by any query for this long are dropped; the next query
/// reads them from the WAL again.
const IDLE_MS: u64 = 60_000;

/// Writes a partition's records to Parquet before the indexer's next run
/// would, to make room in the hot buffer. Must not block.
pub trait EarlyFlush: Send + Sync {
    fn request(&self, topic: &str, partition: i32);
}

/// A partition's hot rows worth writing early: fewer would leave Parquet with
/// many small files (Kudu's KUDU-2318).
const EARLY_FLUSH_BYTES: usize = 64 << 20;

/// What one read of the log gave the hot buffer.
struct Decoded {
    /// Its rows, when it has any.
    chunk: Option<HotChunk>,
    /// The highest offset of the batches looked at, `None` when none was.
    through: Option<i64>,
    /// It stopped at a batch behind an open transaction.
    undecided: bool,
}

/// What the hot buffer serves for one topic at one moment, and where Parquet
/// takes over: for each partition with a bound, the hot table holds its
/// records above the bound and Parquet the ones up to it.
///
/// A query reads both sides against one such snapshot. Read separately, a
/// flush between the two reads put its records in neither: the hot side had
/// already dropped them and the cold side had not yet listed their file (#201).
#[derive(Debug, Clone)]
pub struct TopicHotSnapshot {
    /// The hot rows, every partition the buffer holds (ownership is applied
    /// by the reader). `None` when the buffer holds nothing for the topic.
    pub table: Option<PartitionedMemTable>,
    /// Per partition, the offset Parquet serves up to; -1 when nothing has
    /// been flushed (Parquet serves none of it). A partition without an
    /// entry (its WAL could not be read) is not bounded: Parquet serves all
    /// of it.
    pub bounds: HashMap<i32, i64>,
    /// The topic's flush generation when the snapshot was taken (see
    /// [`HotDataBuffer::flush_generation`]): a Parquet listing taken at or
    /// after it holds every file at or below the bounds.
    pub generation: u64,
}

// ============================================================================
// PartitionedMemTable: custom TableProvider with _partition filter pushdown
// ============================================================================

/// A partition-aware in-memory table that supports `_partition` filter pushdown.
///
/// Unlike DataFusion's MemTable which stores all batches in a flat list,
/// this stores per-partition RecordBatches and only scans partitions that
/// match `WHERE _partition = N` or `WHERE _partition IN (...)` predicates.
///
/// At 43.9M records across 24 partitions (~1.8M per partition), this reduces
/// scan size by ~24x for single-partition queries.
#[derive(Debug, Clone)]
pub struct PartitionedMemTable {
    schema: SchemaRef,
    partition_batches: HashMap<i32, Vec<RecordBatch>>,
}

impl PartitionedMemTable {
    /// Create a new partitioned mem table from per-partition batches.
    pub fn new(schema: SchemaRef, partition_batches: HashMap<i32, Vec<RecordBatch>>) -> Self {
        Self { schema, partition_batches }
    }

    /// Drop every partition this node does not answer for.
    ///
    /// See [`PartitionOwnership`]: a distributed query must read each partition
    /// exactly once, and every replica holds every partition it replicates.
    pub fn retaining(mut self, owned: &std::collections::HashSet<i32>) -> Self {
        self.partition_batches.retain(|partition, _| owned.contains(partition));
        self
    }

    /// Partitions this table will scan. Exposed for tests and diagnostics.
    pub fn partitions(&self) -> Vec<i32> {
        let mut ids: Vec<i32> = self.partition_batches.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Message values of the rows above the offsets in `seen`, at most `max`,
    /// and `seen` moved past them: called again and again, every row that stays
    /// long enough is returned once.
    pub fn values_after<'a>(&'a self, seen: &mut HashMap<i32, i64>, max: usize) -> Vec<&'a [u8]> {
        let mut out = Vec::new();
        for p in self.partitions() {
            let batches = &self.partition_batches[&p];
            let Some(last) = batches.last().and_then(offsets_of).and_then(|o| o.values().last().copied()) else {
                continue;
            };
            // Behind what was seen: another topic of this name, from the start.
            let from = seen.get(&p).copied().filter(|&s| s <= last).unwrap_or(-1);
            for batch in batches {
                let (Some(offsets), Some(values)) = (
                    offsets_of(batch),
                    batch.column_by_name("_value").and_then(|c| c.as_any().downcast_ref::<BinaryArray>()),
                ) else {
                    continue;
                };
                let start = offsets.values().partition_point(|&o| o <= from);
                for i in start..offsets.len() {
                    if out.len() == max {
                        return out;
                    }
                    if !values.is_null(i) {
                        out.push(values.value(i));
                    }
                    seen.insert(p, offsets.value(i));
                }
            }
        }
        out
    }
}

#[async_trait::async_trait]
impl TableProvider for PartitionedMemTable {
    fn schema(&self) -> SchemaRef { self.schema.clone() }

    fn table_type(&self) -> TableType { TableType::Temporary }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        _limit: Option<usize>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        // Extract _partition = N from filters
        let target_partitions = extract_partition_filters(filters);

        let batches: Vec<RecordBatch> = if target_partitions.is_empty() {
            // No partition filter — scan all
            self.partition_batches.values().flatten().cloned().collect()
        } else {
            target_partitions.iter()
                .filter_map(|p| self.partition_batches.get(p))
                .flatten()
                .cloned()
                .collect()
        };

        debug!(
            "PartitionedMemTable scan: {} target partitions, {} batches of {} partitions",
            if target_partitions.is_empty() { "all".to_string() } else { format!("{:?}", target_partitions) },
            batches.len(),
            self.partition_batches.len()
        );

        // Large scans over several threads, one share of the batches each.
        let rows: usize = batches.iter().map(|b| b.num_rows()).sum();
        let shares = (rows / (8 * CHUNK_MESSAGES)).clamp(1, state.config().target_partitions().max(1)).min(batches.len().max(1));
        let mut parts: Vec<Vec<RecordBatch>> = vec![Vec::new(); shares];
        for (i, batch) in batches.into_iter().enumerate() {
            parts[i % shares].push(batch);
        }
        MemorySourceConfig::try_new_exec(&parts, self.schema.clone(), projection.map(<[usize]>::to_vec))
            .map(|e| e as Arc<dyn ExecutionPlan>)
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DFResult<Vec<TableProviderFilterPushDown>> {
        // Return Inexact for all filters — DataFusion still applies them post-scan
        // but our scan() uses them for partition pruning (loading fewer batches).
        // Using Exact would skip post-scan filtering, which is risky if our
        // extract_partition_filters misses an edge case.
        Ok(filters.iter().map(|_| TableProviderFilterPushDown::Inexact).collect())
    }
}

// ============================================================================
// LiveHotTableProvider: always-current view of the hot buffer
// ============================================================================

/// A [`TableProvider`] that reads the hot buffer **at scan time**.
///
/// [`PartitionedMemTable`] is a snapshot: whatever rows the WAL held when it
/// was built are the rows it returns forever. Registering one in the DataFusion
/// catalog therefore freezes `{topic}_hot` at its registration moment, which
/// silently caps every later `COUNT(*)`/`SELECT` on the topic (issue #19).
///
/// This provider registers **once** and resolves the snapshot on every scan, so
/// the catalog entry — and any VIEW built on top of it — stays current without
/// re-registration. Freshness is bounded by
/// [`HotBufferConfig::refresh_interval_ms`], which the buffer's own cache
/// enforces, so scanning per query costs at most one WAL read per interval.
/// Which partitions of a topic this node answers for in a distributed query.
///
/// # Why a query needs this at all
///
/// With replication, every replica of a partition holds that partition's
/// records — that is the point of replication. But a distributed query must read
/// each partition exactly **once**: read it zero times and rows go missing, read
/// it on two nodes and every row is counted twice. `COUNT(*)` at RF=3 returns
/// three times the truth.
///
/// So a query needs an ownership rule, and holding a replica is not one. The
/// rule here is **leadership**: a node answers for the partitions it leads, which
/// partitions exactly one node at a time by construction.
///
/// Returning `None` means "all of them" — a single node, or a deployment with no
/// cluster, where there is nobody to double-count with.
#[async_trait::async_trait]
pub trait PartitionOwnership: Send + Sync + std::fmt::Debug {
    async fn owned_partitions(&self, topic: &str) -> Option<std::collections::HashSet<i32>>;
}

pub struct LiveHotTableProvider {
    buffer: Arc<HotDataBuffer>,
    topic: String,
    schema: SchemaRef,
    /// Resolved on every scan, not at registration: leadership moves, and a
    /// provider that pinned it would keep serving a partition it no longer leads
    /// (double-counting) or keep skipping one it now does (missing rows).
    ownership: Option<Arc<dyn PartitionOwnership>>,
}

impl LiveHotTableProvider {
    /// Create a live provider for `topic` backed by `buffer`.
    ///
    /// Serves every partition present in the buffer. Correct for single-node;
    /// use [`Self::with_ownership`] in a cluster.
    pub fn new(buffer: Arc<HotDataBuffer>, topic: impl Into<String>) -> Self {
        Self {
            buffer,
            topic: topic.into(),
            schema: Arc::new(HotDataBuffer::hot_buffer_schema()),
            ownership: None,
        }
    }

    /// Serve only the partitions `ownership` says this node answers for.
    pub fn with_ownership(
        buffer: Arc<HotDataBuffer>,
        topic: impl Into<String>,
        ownership: Arc<dyn PartitionOwnership>,
    ) -> Self {
        Self {
            buffer,
            topic: topic.into(),
            schema: Arc::new(HotDataBuffer::hot_buffer_schema()),
            ownership: Some(ownership),
        }
    }

    /// The fixed schema every hot table exposes.
    pub fn schema_ref() -> SchemaRef {
        Arc::new(HotDataBuffer::hot_buffer_schema())
    }

    /// Empty scan result honouring the requested projection.
    fn empty_scan(&self, projection: Option<&[usize]>) -> DFResult<Arc<dyn ExecutionPlan>> {
        MemorySourceConfig::try_new_exec(&[vec![]], self.schema.clone(), projection.map(<[usize]>::to_vec))
            .map(|e| e as Arc<dyn ExecutionPlan>)
    }
}

impl std::fmt::Debug for LiveHotTableProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveHotTableProvider")
            .field("topic", &self.topic)
            .finish()
    }
}

#[async_trait::async_trait]
impl TableProvider for LiveHotTableProvider {
    fn schema(&self) -> SchemaRef { self.schema.clone() }

    fn table_type(&self) -> TableType { TableType::Base }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        // The query's snapshot of the topic, so the Parquet side reads up to
        // exactly where these rows start (#201); without a per-query view,
        // a snapshot of its own.
        let view = crate::hot_cold_view::HotColdView::of(state);
        let snapshot = match &view {
            Some(view) => view.topic(&self.topic).await.map(Ok),
            None => None,
        };
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => self.buffer.snapshot_topic(&self.topic).await.map(Arc::new),
        };
        match snapshot.map(|s| s.table.clone()) {
            Ok(Some(table)) => {
                // Restrict to the partitions this node answers for, resolved now
                // rather than at registration so a leadership change takes effect
                // on the next query.
                let table = match &self.ownership {
                    Some(ownership) => match ownership.owned_partitions(&self.topic).await {
                        Some(owned) => table.retaining(&owned),
                        None => table,
                    },
                    None => table,
                };
                table.scan(state, projection, filters, limit).await
            }
            Ok(None) => self.empty_scan(projection),
            Err(e) => {
                // Missing partition directories are already handled per
                // partition inside get_topic_mem_table, so reaching this arm
                // means a genuine data problem (e.g. a CanonicalRecord that
                // will not deserialize). Serve cold-only rather than failing
                // the query, but say so loudly — hot rows are missing.
                warn!(
                    "Hot buffer unavailable for '{}': {} — serving cold data only",
                    self.topic, e
                );
                self.empty_scan(projection)
            }
        }
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DFResult<Vec<TableProviderFilterPushDown>> {
        Ok(filters.iter().map(|_| TableProviderFilterPushDown::Inexact).collect())
    }
}

/// Extract partition IDs from WHERE _partition = N or WHERE _partition IN (a, b, c).
fn extract_partition_filters(filters: &[Expr]) -> Vec<i32> {
    let mut partitions = Vec::new();
    for filter in filters {
        match filter {
            Expr::BinaryExpr(binary) => {
                if let (Expr::Column(col), Expr::Literal(lit, _)) = (binary.left.as_ref(), binary.right.as_ref()) {
                    if col.name == "_partition" && binary.op == Operator::Eq {
                        if let Some(val) = scalar_to_i32(lit) {
                            partitions.push(val);
                        }
                    }
                }
                // Also handle N = _partition (reversed)
                if let (Expr::Literal(lit, _), Expr::Column(col)) = (binary.left.as_ref(), binary.right.as_ref()) {
                    if col.name == "_partition" && binary.op == Operator::Eq {
                        if let Some(val) = scalar_to_i32(lit) {
                            partitions.push(val);
                        }
                    }
                }
            }
            Expr::InList(in_list) => {
                if let Expr::Column(col) = &*in_list.expr {
                    if col.name == "_partition" && !in_list.negated {
                        for val in &in_list.list {
                            if let Expr::Literal(lit, _) = val {
                                if let Some(v) = scalar_to_i32(lit) {
                                    partitions.push(v);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    partitions
}

/// Convert a DataFusion ScalarValue to i32 (handles Int32, Int64, UInt32 etc.)
fn scalar_to_i32(scalar: &datafusion::scalar::ScalarValue) -> Option<i32> {
    use datafusion::scalar::ScalarValue;
    match scalar {
        ScalarValue::Int32(Some(v)) => Some(*v),
        ScalarValue::Int64(Some(v)) => Some(*v as i32),
        ScalarValue::UInt32(Some(v)) => Some(*v as i32),
        ScalarValue::Int16(Some(v)) => Some(*v as i32),
        ScalarValue::Int8(Some(v)) => Some(*v as i32),
        _ => None,
    }
}

// ============================================================================
// HotDataBuffer
// ============================================================================

/// Hot Data Buffer for in-memory SQL queries
///
/// Reads recent records from WAL and converts them to Arrow format
/// for immediate SQL querying before Parquet files are created.
///
/// **JSON columns**: When the WalIndexer infers a JSON schema for a topic,
/// Parquet files include typed JSON columns (e.g., `name`, `age`).
/// The hot buffer provides base columns only (`_value` as binary).
/// Users can query `{topic}_cold` for typed columns, or use
/// `json_extract()` UDFs on `{topic}_hot` for the same data.
pub struct HotDataBuffer {
    /// WAL manager to read recent records from
    wal_manager: Arc<WalManager>,
    /// The rows held, per partition. The lock is held while a query brings
    /// one up to date, so queries at once read the log once.
    partitions: DashMap<TopicPartition, Arc<tokio::sync::Mutex<HotPartition>>>,
    /// Bytes of rows held over all partitions.
    held_bytes: std::sync::atomic::AtomicUsize,
    early_flush: std::sync::OnceLock<Arc<dyn EarlyFlush>>,
    /// Configuration
    config: HotBufferConfig,
    /// Highest offset per topic-partition already written to Parquet
    /// (inclusive). Updated by the WalIndexer when Parquet files are created.
    /// Absent means nothing has been flushed yet — hot starts at offset 0.
    flushed_offsets: DashMap<TopicPartition, i64>,
    /// Per topic, bumped before every flushed-offset change (see
    /// [`Self::flush_generation`]).
    flush_generations: DashMap<String, u64>,
    /// Decodes WAL batch payloads (see [`WalBatchDecoder`]).
    decoder: WalBatchDecoder,
    /// Each partition's log start (see [`Self::attach_log_starts`]).
    log_starts: std::sync::OnceLock<Arc<dyn crate::LogStartSource>>,
    /// Which batches a `read_committed` consumer is given (see
    /// [`Self::attach_committed`]).
    committed: std::sync::OnceLock<Arc<dyn CommittedBatches>>,
}

impl HotDataBuffer {
    /// Create a new hot data buffer
    pub fn new(wal_manager: Arc<WalManager>, config: HotBufferConfig, decoder: WalBatchDecoder) -> Self {
        Self {
            wal_manager,
            decoder,
            partitions: DashMap::new(),
            held_bytes: Default::default(),
            early_flush: std::sync::OnceLock::new(),
            config,
            flushed_offsets: DashMap::new(),
            flush_generations: DashMap::new(),
            log_starts: std::sync::OnceLock::new(),
            committed: std::sync::OnceLock::new(),
        }
    }

    /// Where the buffer learns which batches a `read_committed` consumer is
    /// given: it serves no other (no transaction marker, no record of an
    /// aborted transaction, nothing behind an open one). A second call is
    /// ignored.
    pub fn attach_committed(&self, committed: Arc<dyn CommittedBatches>) {
        let _ = self.committed.set(committed);
    }

    /// Where the buffer learns each partition's log start: it serves no
    /// record below it. A second call is ignored.
    pub fn attach_log_starts(&self, source: Arc<dyn crate::LogStartSource>) {
        let _ = self.log_starts.set(source);
    }

    /// Who writes a partition to Parquet early when the buffer needs room. A
    /// second call is ignored.
    pub fn attach_early_flush(&self, flush: Arc<dyn EarlyFlush>) {
        let _ = self.early_flush.set(flush);
    }

    /// The topic's flush generation. It moves before any of the topic's
    /// flushed offsets does, and a flushed offset moves only after its
    /// Parquet file is registered: so a file listing taken after reading
    /// generation `g` holds every file behind a flushed offset observed when
    /// the generation was `g` or less.
    pub fn flush_generation(&self, topic: &str) -> u64 {
        self.flush_generations.get(topic).map(|g| *g).unwrap_or(0)
    }

    /// Check if hot buffer is enabled
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Create the simplified Kafka message schema using DataFusion's arrow types.
    ///
    /// Public so [`LiveHotTableProvider`] can declare it without owning a buffer
    /// instance — the schema is fixed and independent of the data present.
    pub fn hot_buffer_schema() -> Schema {
        Schema::new(vec![
            Field::new("_topic", DataType::Utf8, false),
            Field::new("_partition", DataType::Int32, false),
            Field::new("_offset", DataType::Int64, false),
            Field::new(
                "_timestamp",
                DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
                false,
            ),
            Field::new("_timestamp_type", DataType::Int8, false),
            Field::new("_key", DataType::Binary, true),
            Field::new("_value", DataType::Binary, true),
        ])
    }

    /// Get hot data for all partitions of a topic
    ///
    /// Returns a combined MemTable containing data from all partitions.
    pub async fn get_topic_mem_table(&self, topic: &str) -> Result<Option<PartitionedMemTable>> {
        Ok(self.snapshot_topic(topic).await?.table)
    }

    /// The topic's hot rows and, per partition, the flushed offset they were
    /// read above (see [`TopicHotSnapshot`]).
    pub async fn snapshot_topic(&self, topic: &str) -> Result<TopicHotSnapshot> {
        let mut snapshot = TopicHotSnapshot { table: None, bounds: HashMap::new(), generation: 0 };
        if !self.config.enabled {
            return Ok(snapshot);
        }

        let partitions: Vec<i32> = self
            .wal_manager
            .get_partitions()
            .into_iter()
            .filter(|tp| tp.topic == topic)
            .map(|tp| tp.partition)
            .collect();

        let mut partition_batches: HashMap<i32, Vec<RecordBatch>> = HashMap::new();
        let refreshed = futures::future::join_all(partitions.into_iter().map(|partition| async move {
            (partition, self.refreshed(&TopicPartition::new(topic, partition)).await)
        }))
        .await;
        for (partition, result) in refreshed {
            match result {
                Ok((batches, bound)) => {
                    // Bounded even when nothing is hot: everything up to the
                    // bound is then in Parquet, and a listing from before the
                    // flush that moved it does not hold it yet. -1: nothing
                    // flushed, the hot rows start at the beginning and Parquet
                    // serves none of the partition; a file a flush registers
                    // after this snapshot holds records the hot rows have.
                    snapshot.bounds.insert(partition, bound.unwrap_or(-1));
                    if !batches.is_empty() {
                        partition_batches.insert(partition, batches);
                    }
                }
                Err(e) => {
                    // A partition whose WAL was fully truncated after indexing
                    // has no hot data — its rows live in the cold table, all
                    // of them (no bound). That must not fail the whole
                    // topic's scan.
                    debug!(
                        "No WAL data for {}-{}: {} (serving remaining partitions)",
                        topic, partition, e
                    );
                }
            }
        }
        // Read after every bound: it covers the flushes that moved them.
        snapshot.generation = self.flush_generation(topic);

        if !partition_batches.is_empty() {
            let schema = Arc::new(Self::hot_buffer_schema());
            snapshot.table = Some(PartitionedMemTable::new(schema, partition_batches));
        }
        Ok(snapshot)
    }

    /// The partition's rows, brought up to date if a refresh is due, and the
    /// offset they were read above.
    async fn refreshed(&self, tp: &TopicPartition) -> Result<(Vec<RecordBatch>, Option<i64>)> {
        let cell = self.partitions.entry(tp.clone()).or_default().clone();
        let mut p = cell.lock().await;
        let now = Self::current_time_ms();
        p.used_ms = now;
        let epoch = self.wal_manager.truncation_epoch(&tp.topic, tp.partition);
        let flushed = self.flushed_offsets.get(tp).map(|v| *v);
        let due = now.saturating_sub(p.refreshed_ms) >= self.config.refresh_interval_ms
            || p.epoch != epoch
            || flushed.is_some_and(|f| p.bound.is_none_or(|b| f > b));
        if due {
            let read = self.refresh(tp, &mut p).await;
            self.settle(&mut p);
            chronik_monitoring::MetricsRecorder::set_sql_hot_bytes(self.held_bytes.load(Ordering::Relaxed) as u64);
            read?;
            p.refreshed_ms = now;
        }
        Ok((p.chunks.iter().map(|c| c.batch.clone()).collect(), p.bound))
    }

    /// Count the partition's rows as they are now towards the bytes held.
    fn settle(&self, p: &mut HotPartition) {
        let bytes: usize = p.chunks.iter().map(|c| c.bytes).sum();
        if bytes >= p.bytes {
            self.held_bytes.fetch_add(bytes - p.bytes, Ordering::Relaxed);
        } else {
            self.held_bytes.fetch_sub(p.bytes - bytes, Ordering::Relaxed);
        }
        p.bytes = bytes;
    }

    async fn refresh(&self, tp: &TopicPartition, p: &mut HotPartition) -> Result<()> {
        let max = self.config.max_records_per_partition;
        let source = self.log_starts.get();
        let to_parquet = match source {
            Some(source) => source.keeps_parquet(&tp.topic).await,
            None => false,
        };
        loop {
            let epoch = self.wal_manager.truncation_epoch(&tp.topic, tp.partition);
            if p.epoch != epoch {
                // The log was cut: rows held may be of records since replaced,
                // and Parquet no longer holds all it did. Up to v2.23.9 the
                // flushed offset stayed above the cut, hiding the records that
                // replaced the removed ones until they were flushed.
                p.clear();
                // The cut holds this lock from before the epoch moves until
                // the Parquet above it is gone too.
                let lock = self.wal_manager.archive_lock(&tp.topic, tp.partition);
                let _cut_done = lock.lock().await;
                if let Some(end) = match source {
                    Some(source) => source.parquet_end(&tp.topic, tp.partition).await,
                    None => None,
                } {
                    *self.flush_generations.entry(tp.topic.clone()).or_insert(0) += 1;
                    if end >= 0 {
                        self.flushed_offsets.insert(tp.clone(), end);
                    } else {
                        self.flushed_offsets.remove(tp);
                    }
                }
                p.epoch = self.wal_manager.truncation_epoch(&tp.topic, tp.partition);
            }
            let flushed = self.flushed_offsets.get(tp).map(|v| *v);
            // Records below the log start are deleted (DeleteRecords,
            // retention): a WAL segment holding both sides stays until it is
            // wholly below, and reading it served them again (#206).
            let log_start = match source {
                Some(source) => source.log_start(&tp.topic, tp.partition).await,
                None => 0,
            };
            let bound = if log_start > 0 { Some(flushed.unwrap_or(-1).max(log_start - 1)) } else { flushed };
            if bound < p.bound {
                p.clear();
            }
            p.bound = bound;
            p.trim_to(bound.unwrap_or(-1));
            if max == 0 {
                p.clear();
                return Ok(());
            }
            self.read_on(tp, p, (!to_parquet).then_some(max)).await?;
            // Cut while reading: what was read may mix both logs.
            if self.wal_manager.truncation_epoch(&tp.topic, tp.partition) == p.epoch {
                return Ok(());
            }
        }
    }

    /// Read what the log holds after the partition's rows and add it: the
    /// newest `newest` messages when set, else every one, in order, while the
    /// buffer has room.
    ///
    /// In order, so that the rows end at some offset with none missing below
    /// it: of a partition further behind its Parquet than the limit, the
    /// newest rows used to be kept and the ones before them were nowhere
    /// (#247: up to 759,000 of a partition's records at 15,000 a second).
    async fn read_on(&self, tp: &TopicPartition, p: &mut HotPartition, newest: Option<usize>) -> Result<()> {
        // After the last record read, row or not: a transaction marker or an
        // aborted batch at the end of the log is not read again every time.
        let mut from = p.last().max(p.scanned).or(p.bound).map_or(0, |o| o + 1).max(p.bound.map_or(0, |b| b + 1));
        let durable_end = self.wal_manager.durable_end_offset(&tp.topic, tp.partition);
        if let (Some(max), Some(end)) = (newest, durable_end) {
            from = from.max(end.saturating_sub(max as i64));
        }
        let mut full = false;
        // Up to where the log ended when this began: under a heavy load the end
        // moves on while it is read, and a query must not chase it.
        while durable_end.is_none_or(|end| from < end) {
            // Counted chunk by chunk: partitions are read beside each other.
            self.settle(p);
            let (mine, held) = (p.bytes, self.held_bytes.load(Ordering::Relaxed));
            if newest.is_none() {
                self.ask_for_room(tp, mine, held);
                // One chunk is always served, or a partition would show none
                // of its new records while others fill the buffer.
                if held >= self.config.max_bytes && !p.chunks.is_empty() {
                    full = true;
                    break;
                }
            }
            let read = self
                .wal_manager
                .read_shared_bounded(&tp.topic, tp.partition, from, CHUNK_MESSAGES, CHUNK_BYTES)
                .await
                .map_err(|e| anyhow!("{}", e))?;
            let next = read.iter().map(|r| r.get_last_offset() + 1).max();
            let (decoder, task_tp, last) = (self.decoder.clone(), tp.clone(), p.last().unwrap_or(-1));
            let committed = self.committed.get().cloned();
            let decode = move || Self::chunk_of(&decoder, committed.as_deref(), &task_tp, &read, last.max(from - 1));
            // Decoding a full read takes milliseconds of CPU: off the threads
            // that serve requests, and partitions beside each other.
            let Decoded { chunk, through, undecided } = if next.is_some_and(|n| n - from > 512) {
                tokio::task::spawn_blocking(decode).await.map_err(|e| anyhow!("decode WAL records: {e}"))??
            } else {
                decode()?
            };
            if let Some(chunk) = chunk {
                p.push(chunk)?;
                if let Some(max) = newest {
                    p.trim_rows(max);
                }
            }
            p.scanned = p.scanned.max(through);
            // An open transaction: a `read_committed` consumer is held back
            // here, and so are the rows (the next refresh reads on).
            if undecided {
                break;
            }
            match through.map(|t| t + 1) {
                // Until a read returns nothing new: a short one does not prove
                // the end (a read can stop at a segment boundary).
                Some(next) if next > from => from = next,
                _ => break,
            }
        }
        if full {
            let waiting = durable_end.unwrap_or(0).saturating_sub(p.last().unwrap_or(-1) + 1).max(0);
            chronik_monitoring::MetricsRecorder::record_sql_hot_held_back(waiting as u64);
            debug!(topic = %tp.topic, partition = tp.partition, waiting, "SQL hot buffer full: the newest records wait for Parquet");
        }
        Ok(())
    }

    /// The records of `read` above `after`, as a chunk; `None` when it holds
    /// none. Each once: `WalManager::read_from` filters by batch, so a batch
    /// straddling the Parquet boundary comes back whole, and its earlier
    /// records would be counted twice by the hot ∪ cold view.
    ///
    /// Only what a `read_committed` consumer is given: a batch `committed`
    /// calls hidden (a transaction marker, an aborted record) gives no row,
    /// and the first undecided one (a transaction still open at or below it)
    /// ends the chunk, whatever follows it.
    fn chunk_of(
        decoder: &WalBatchDecoder,
        committed: Option<&dyn CommittedBatches>,
        tp: &TopicPartition,
        read: &[Arc<WalRecord>],
        after: i64,
    ) -> Result<Decoded> {
        use chronik_common::txn::Fate;
        let mut through = None;
        let mut undecided = false;
        let mut visible: Vec<(u8, &[u8], i32)> = Vec::with_capacity(read.len());
        for r in read {
            let WalRecord::V2 { flags, canonical_data, topic, partition, record_count, .. } = r.as_ref();
            if *topic != tp.topic || *partition != tp.partition {
                continue;
            }
            match committed.map_or(Fate::Visible, |c| c.fate(&tp.topic, tp.partition, *flags, canonical_data)) {
                Fate::Undecided => {
                    undecided = true;
                    break;
                }
                Fate::Hidden => {}
                Fate::Visible => visible.push((*flags, canonical_data.as_ref(), *record_count)),
            }
            through = through.max(Some(r.get_last_offset()));
        }
        let batches = || visible.iter().copied();
        // Sized for what is stored; a compressed batch grows them.
        let rows: usize = batches().map(|(_, _, n)| n.max(0) as usize).sum();
        let bytes: usize = batches().map(|(_, data, _)| data.len()).sum();
        let mut offsets: Vec<i64> = Vec::with_capacity(rows);
        let mut timestamps: Vec<i64> = Vec::with_capacity(rows);
        let mut timestamp_types: Vec<i8> = Vec::with_capacity(rows);
        let mut keys = BinaryBuilder::with_capacity(rows, 0);
        let mut values = BinaryBuilder::with_capacity(rows, bytes);
        let mut last = after;
        for (flags, data, _) in batches() {
            decoder(flags, data, &mut |row| {
                if row.offset <= last {
                    return;
                }
                last = row.offset;
                offsets.push(row.offset);
                timestamps.push(row.timestamp_ms);
                timestamp_types.push(row.timestamp_type);
                keys.append_option(row.key);
                values.append_option(row.value);
            })
            .map_err(|e| anyhow!("Failed to decode WAL batch: {}", e))?;
        }
        let Some(&first) = offsets.first() else { return Ok(Decoded { chunk: None, through, undecided }) };
        let rows = offsets.len();
        let mut topics = StringBuilder::with_capacity(rows, rows * tp.topic.len());
        for _ in 0..rows {
            topics.append_value(&tp.topic);
        }
        let columns: Vec<ArrayRef> = vec![
            Arc::new(topics.finish()),
            Arc::new(Int32Array::from(vec![tp.partition; rows])),
            Arc::new(Int64Array::from(offsets)),
            Arc::new(TimestampMillisecondArray::from(timestamps).with_timezone("UTC")),
            Arc::new(Int8Array::from(timestamp_types)),
            Arc::new(keys.finish()),
            Arc::new(values.finish()),
        ];
        let batch = RecordBatch::try_new(Self::schema(), columns)?;
        let bytes = batch.get_array_memory_size();
        Ok(Decoded { chunk: Some(HotChunk { batch, first, last, bytes }), through, undecided })
    }

    /// [`Self::hot_buffer_schema`], built once.
    fn schema() -> SchemaRef {
        static SCHEMA: std::sync::OnceLock<SchemaRef> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| Arc::new(Self::hot_buffer_schema())).clone()
    }

    /// Ask for the partition to be written to Parquet early once it holds
    /// enough for a file of its own, or the buffer is filling and it holds a
    /// fair part of it.
    fn ask_for_room(&self, tp: &TopicPartition, mine: usize, held: usize) {
        let limit = self.config.max_bytes;
        let own_file = EARLY_FLUSH_BYTES.min(limit / 4);
        let filling = held >= limit / 5 * 3 && mine >= own_file / 8;
        if mine >= own_file || filling {
            if let Some(flush) = self.early_flush.get() {
                flush.request(&tp.topic, tp.partition);
            }
        }
    }

    /// Drop the rows of partitions no query read lately. Called every few
    /// seconds.
    pub async fn drop_idle(&self) {
        let now = Self::current_time_ms();
        let cells: Vec<_> = self.partitions.iter().map(|e| (e.key().clone(), e.value().clone())).collect();
        for (tp, cell) in cells {
            // Locked: a query is reading it now.
            let Ok(mut p) = cell.try_lock() else { continue };
            if now.saturating_sub(p.used_ms) >= IDLE_MS && !p.chunks.is_empty() {
                debug!(topic = %tp.topic, partition = tp.partition, bytes = p.bytes, "Dropping idle SQL hot rows");
                p.clear();
                p.refreshed_ms = 0;
                self.held_bytes.fetch_sub(std::mem::take(&mut p.bytes), Ordering::Relaxed);
            }
        }
        chronik_monitoring::MetricsRecorder::set_sql_hot_bytes(self.held_bytes.load(Ordering::Relaxed) as u64);
    }

    /// Records up to `offset` are in Parquet: the hot rows start after it
    /// from the next snapshot on. Called once their file is registered. Only
    /// ever moves up; a truncation takes it back (see `refresh`).
    pub fn set_flushed_offset(&self, topic: &str, partition: i32, offset: i64) {
        // The generation moves first: whoever sees the new offset sees the
        // new generation too (see `flush_generation`).
        *self.flush_generations.entry(topic.to_string()).or_insert(0) += 1;
        self.flushed_offsets
            .entry(TopicPartition::new(topic, partition))
            .and_modify(|o| *o = (*o).max(offset))
            .or_insert(offset);
        debug!("Set flushed offset for {}-{}: {}", topic, partition, offset);
    }

    /// [`Self::set_flushed_offset`] after a write an [`EarlyFlush`] made.
    pub fn flushed_early(&self, topic: &str, partition: i32, offset: i64) {
        self.set_flushed_offset(topic, partition, offset);
        chronik_monitoring::MetricsRecorder::record_sql_early_parquet_file();
    }

    /// [`Self::set_flushed_offset`] from a Parquet listing read when the
    /// partition's truncation epoch was `epoch`: a cut since then may have
    /// removed what it lists.
    pub fn set_flushed_offset_at(&self, topic: &str, partition: i32, offset: i64, epoch: u64) {
        if self.truncation_epoch(topic, partition) == epoch {
            self.set_flushed_offset(topic, partition, offset);
        }
    }

    /// The partition's truncation epoch (`WalManager::truncation_epoch`).
    pub fn truncation_epoch(&self, topic: &str, partition: i32) -> u64 {
        self.wal_manager.truncation_epoch(topic, partition)
    }

    /// The highest offset known to be in Parquet, `None` when none is.
    pub fn flushed_offset(&self, topic: &str, partition: i32) -> Option<i64> {
        self.flushed_offsets.get(&TopicPartition::new(topic, partition)).map(|v| *v)
    }

    /// Get the flushed offset for a topic-partition
    pub fn get_flushed_offset(&self, topic: &str, partition: i32) -> i64 {
        self.flushed_offset(topic, partition).unwrap_or(0)
    }

    /// Get current time in milliseconds since Unix epoch
    fn current_time_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    /// One partition's copy was removed from this node: drop its cached rows
    /// and flushed offset, so a copy placed here again is read from its new
    /// log instead of from past where the old one was flushed.
    pub fn forget_partition(&self, topic: &str, partition: i32) {
        let tp = TopicPartition::new(topic, partition);
        *self.flush_generations.entry(topic.to_string()).or_insert(0) += 1;
        self.flushed_offsets.remove(&tp);
        if let Some((_, cell)) = self.partitions.remove(&tp) {
            // A refresh in progress settles the count itself.
            if let Ok(mut p) = cell.try_lock() {
                self.held_bytes.fetch_sub(std::mem::take(&mut p.bytes), Ordering::Relaxed);
                p.chunks.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    // ============================================================================
    // Local CanonicalRecord types for bincode deserialization
    // (bincode-compatible with chronik-storage's CanonicalRecord)
    // ============================================================================

    /// Compression types supported by Kafka
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    enum CompressionType {
        None = 0,
        Gzip = 1,
        Snappy = 2,
        Lz4 = 3,
        Zstd = 4,
    }

    /// Timestamp type
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    enum TimestampType {
        CreateTime = 0,
        LogAppendTime = 1,
    }

    /// Record header (key-value pair)
    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct RecordHeader {
        key: String,
        value: Option<Vec<u8>>,
    }

    /// Single record entry within a batch
    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct CanonicalRecordEntry {
        offset: i64,
        timestamp: i64,
        key: Option<Vec<u8>>,
        value: Option<Vec<u8>>,
        headers: Vec<RecordHeader>,
        attributes: i8,
    }

    /// Canonical internal record format (bincode-compatible with chronik-storage)
    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct CanonicalRecord {
        base_offset: i64,
        partition_leader_epoch: i32,
        producer_id: i64,
        producer_epoch: i16,
        base_sequence: i32,
        is_transactional: bool,
        is_control: bool,
        compression: CompressionType,
        timestamp_type: TimestampType,
        base_timestamp: i64,
        max_timestamp: i64,
        records: Vec<CanonicalRecordEntry>,
        compressed_records_wire_bytes: Option<Vec<u8>>,
        original_v1_wire_format: Option<Vec<u8>>,
        original_v2_wire_format: Option<Vec<u8>>,
    }

    /// The legacy WAL payload (bincode `CanonicalRecord`, as chronik-storage
    /// writes it) decoded the way chronik-storage's decoder does.
    fn test_decoder() -> WalBatchDecoder {
        Arc::new(|flags, data, row| {
            assert_eq!(flags, 0, "these tests write bincode payloads");
            let canonical: CanonicalRecord = bincode::deserialize(data)?;
            for e in &canonical.records {
                row(WalRow {
                    offset: e.offset,
                    timestamp_ms: e.timestamp,
                    timestamp_type: canonical.timestamp_type as i8,
                    key: e.key.as_deref(),
                    value: e.value.as_deref(),
                });
            }
            Ok(())
        })
    }

    /// Offsets of t-0 in `records` above `after`.
    fn decoded(records: Vec<WalRecord>, after: i64) -> Vec<i64> {
        let records: Vec<Arc<WalRecord>> = records.into_iter().map(Arc::new).collect();
        HotDataBuffer::chunk_of(&test_decoder(), None, &TopicPartition::new("t", 0), &records, after)
            .unwrap()
            .chunk
            .map_or(Vec::new(), |c| offsets_of(&c.batch).unwrap().values().to_vec())
    }

    /// Build a V2 WAL record holding one batch of consecutive offsets.
    fn wal_batch(topic: &str, partition: i32, offsets: std::ops::RangeInclusive<i64>) -> WalRecord {
        let values = offsets.clone().map(|offset| Some(format!("v{}", offset).into_bytes())).collect();
        wal_batch_of(topic, partition, *offsets.start(), values)
    }

    /// Build a V2 WAL record holding one batch of these values (`None`: a
    /// record without one), at consecutive offsets from `first`.
    fn wal_batch_of(topic: &str, partition: i32, first: i64, values: Vec<Option<Vec<u8>>>) -> WalRecord {
        let offsets = first..=first + values.len() as i64 - 1;
        let records: Vec<CanonicalRecordEntry> = offsets
            .clone()
            .zip(values)
            .map(|(offset, value)| CanonicalRecordEntry {
                offset,
                timestamp: 1_700_000_000_000 + offset,
                key: None,
                value,
                headers: Vec::new(),
                attributes: 0,
            })
            .collect();

        let canonical = CanonicalRecord {
            base_offset: *offsets.start(),
            partition_leader_epoch: 0,
            producer_id: -1,
            producer_epoch: -1,
            base_sequence: 0,
            is_transactional: false,
            is_control: false,
            compression: CompressionType::None,
            timestamp_type: TimestampType::CreateTime,
            base_timestamp: 1_700_000_000_000,
            max_timestamp: 1_700_000_000_000,
            records,
            compressed_records_wire_bytes: None,
            original_v1_wire_format: None,
            original_v2_wire_format: None,
        };

        WalRecord::V2 {
            magic: 0xCA7E,
            version: 2,
            flags: 0,
            length: 0,
            crc32: 0,
            topic: topic.to_string(),
            partition,
            canonical_data: bincode::serialize(&canonical).unwrap(),
            base_offset: *offsets.start(),
            last_offset: *offsets.end(),
            record_count: (offsets.end() - offsets.start() + 1) as i32,
        }
    }

    /// A record without a value (a tombstone) is NULL in the hot rows, one
    /// with an empty value is not, and the table says `_value` may be NULL:
    /// declared otherwise, `_value IS NULL` is planned away as false.
    #[tokio::test]
    async fn a_tombstone_is_null_in_the_hot_rows() {
        let values = vec![Some(br#"{"n":7}"#.to_vec()), None, Some(Vec::new())];
        let records = vec![Arc::new(wal_batch_of("t", 0, 0, values))];
        let chunk = HotDataBuffer::chunk_of(&test_decoder(), None, &TopicPartition::new("t", 0), &records, -1).unwrap().chunk.unwrap();
        let column = chunk.batch.column_by_name("_value").unwrap().as_any().downcast_ref::<BinaryArray>().unwrap();
        assert_eq!(
            (0..3).map(|i| column.is_valid(i).then(|| column.value(i))).collect::<Vec<_>>(),
            [Some(br#"{"n":7}"#.as_slice()), None, Some(b"".as_slice())]
        );

        let schema = Arc::new(HotDataBuffer::hot_buffer_schema());
        assert!(schema.field_with_name("_value").unwrap().is_nullable());
        let table = PartitionedMemTable::new(schema, HashMap::from([(0, vec![chunk.batch])]));
        let mut seen = HashMap::new();
        assert_eq!(table.values_after(&mut seen, 10), [br#"{"n":7}"#.as_slice(), b"".as_slice()]);
        let ctx = datafusion::prelude::SessionContext::new();
        ctx.register_table("t", Arc::new(table)).unwrap();
        let sql = "SELECT COUNT(*), COUNT(_value), \
                   COUNT(*) FILTER (WHERE _value IS NULL), \
                   MIN(_offset) FILTER (WHERE _value IS NULL), \
                   MIN(_offset) FILTER (WHERE _value IS NOT NULL AND octet_length(_value) = 0) FROM t";
        let batches = ctx.sql(sql).await.unwrap().collect().await.unwrap();
        let cell = |i: usize| batches[0].column(i).as_any().downcast_ref::<Int64Array>().unwrap().value(0);
        assert_eq!((cell(0), cell(1), cell(2), cell(3), cell(4)), (3, 2, 1, 1, 2));
    }

    /// Issue #19: `read_from` filters at batch granularity, so the batch that
    /// straddles the Parquet flush boundary comes back whole. Records already in
    /// Parquet must be dropped here or the hot ∪ cold view counts them twice.
    #[test]
    fn test_flushed_records_are_excluded_from_hot() {
        assert_eq!(decoded(vec![wal_batch("t", 0, 0..=9)], -1).len(), 10, "nothing flushed yet: every record is hot");
        assert_eq!(decoded(vec![wal_batch("t", 0, 0..=9)], 4), vec![5, 6, 7, 8, 9]);
        assert!(decoded(vec![wal_batch("t", 0, 0..=9)], 9).is_empty(), "a fully flushed batch contributes no hot rows");
    }

    /// Offset 0 is a real offset: "nothing flushed" must not be conflated with
    /// "flushed up to 0".
    #[test]
    fn test_flushed_offset_zero_excludes_only_offset_zero() {
        assert_eq!(decoded(vec![wal_batch("t", 0, 0..=2)], 0), vec![1, 2]);
    }

    /// A WAL holding `batches` produce batches of `per_batch` messages on t-0.
    async fn wal_with_batches(dir: &std::path::Path, batches: i64, per_batch: i64) -> Arc<WalManager> {
        let config = chronik_wal::WalConfig { data_dir: dir.to_path_buf(), ..Default::default() };
        let wal = WalManager::new(config).await.unwrap();
        for b in 0..batches {
            let (first, last) = (b * per_batch, b * per_batch + per_batch - 1);
            let WalRecord::V2 { canonical_data, .. } = wal_batch("t", 0, first..=last);
            wal.append_canonical("t".into(), 0, canonical_data, first, last, per_batch as i32).await.unwrap();
        }
        wal.flush_all().await.unwrap();
        Arc::new(wal)
    }

    fn buffer(wal: Arc<WalManager>, max: usize) -> HotDataBuffer {
        HotDataBuffer::new(wal, HotBufferConfig { enabled: true, max_records_per_partition: max, max_bytes: 64 << 20, refresh_interval_ms: 0 }, test_decoder())
    }

    async fn hot_offsets(buffer: &HotDataBuffer) -> Vec<i64> {
        let snapshot = buffer.snapshot_topic("t").await.unwrap();
        let Some(table) = snapshot.table else { return Vec::new() };
        table.partition_batches[&0].iter().flat_map(|b| offsets_of(b).unwrap().values().to_vec()).collect()
    }

    /// #68: the newest `max` messages, not the oldest. 1,000 batches of 100
    /// with a limit of 10,000 held offsets 0-9,999: the newest 90,000 records
    /// were in neither the hot buffer nor Parquet until the flush caught up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_limit_counts_messages_and_keeps_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let wal = wal_with_batches(dir.path(), 1_000, 100).await;
        let b = buffer(wal.clone(), 10_000);
        assert_eq!(hot_offsets(&b).await, (90_000..100_000).collect::<Vec<_>>());

        // A limit that falls inside a batch.
        assert_eq!(hot_offsets(&buffer(wal.clone(), 150)).await, (99_850..100_000).collect::<Vec<_>>());

        // Fewer unflushed than the limit: exactly the unflushed ones.
        b.flushed_offsets.insert(TopicPartition::new("t", 0), 99_949);
        assert_eq!(hot_offsets(&b).await, (99_950..100_000).collect::<Vec<_>>());

        // After a restart nothing has been fsynced by this process, so the log
        // end is unknown: the forward read must reach the same answer.
        drop(b);
        drop(wal);
        let config = chronik_wal::WalConfig { data_dir: dir.path().to_path_buf(), ..Default::default() };
        let reopened = Arc::new(WalManager::recover(&config).await.unwrap());
        assert_eq!(reopened.durable_end_offset("t", 0), None, "the case under test");
        assert_eq!(hot_offsets(&buffer(reopened, 10_000)).await, (90_000..100_000).collect::<Vec<_>>());
    }

    /// A topic written to Parquet, whose files end at the offset held.
    struct Columnar(std::sync::atomic::AtomicI64);

    #[async_trait::async_trait]
    impl crate::LogStartSource for Columnar {
        async fn log_start(&self, _: &str, _: i32) -> i64 {
            0
        }
        async fn keeps_parquet(&self, _: &str) -> bool {
            true
        }
        async fn parquet_end(&self, _: &str, _: i32) -> Option<i64> {
            Some(self.0.load(Ordering::SeqCst))
        }
    }

    #[derive(Default)]
    struct Asked(std::sync::atomic::AtomicUsize);
    impl EarlyFlush for Asked {
        fn request(&self, _: &str, _: i32) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn append(wal: &WalManager, offsets: std::ops::RangeInclusive<i64>) {
        let (first, last) = (*offsets.start(), *offsets.end());
        let WalRecord::V2 { canonical_data, .. } = wal_batch("t", 0, offsets);
        wal.append_canonical("t".into(), 0, canonical_data, first, last, (last - first + 1) as i32).await.unwrap();
        wal.flush_all().await.unwrap();
    }

    /// #247: every record waiting for Parquet is served, not the newest
    /// `max_records` of them, and a refresh adds to what is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_parquet_topic_serves_everything_not_in_parquet() {
        let dir = tempfile::tempdir().unwrap();
        let wal = wal_with_batches(dir.path(), 500, 100).await;
        let b = buffer(wal.clone(), 1_000);
        b.attach_log_starts(Arc::new(Columnar((-1).into())));
        assert_eq!(hot_offsets(&b).await, (0..50_000).collect::<Vec<_>>());
        append(&wal, 50_000..=50_099).await;
        assert_eq!(hot_offsets(&b).await, (0..50_100).collect::<Vec<_>>());
        // Flushed up to the middle of a batch, inside a chunk.
        b.set_flushed_offset("t", 0, 20_049);
        assert_eq!(hot_offsets(&b).await, (20_050..50_100).collect::<Vec<_>>());
        b.set_flushed_offset("t", 0, 10);
        assert_eq!(hot_offsets(&b).await, (20_050..50_100).collect::<Vec<_>>(), "never moves back by itself");
        b.set_flushed_offset("t", 0, 50_099);
        assert!(hot_offsets(&b).await.is_empty());
        assert_eq!(b.held_bytes.load(Ordering::SeqCst), 0, "memory given back");
        append(&wal, 50_100..=50_199).await;
        assert_eq!(hot_offsets(&b).await, (50_100..50_200).collect::<Vec<_>>());
    }

    /// Fates by a batch's first offset: `hidden` ones, and everything from
    /// `undecided_from` on behind an open transaction.
    struct Fates {
        hidden: Vec<i64>,
        undecided_from: std::sync::atomic::AtomicI64,
    }

    impl CommittedBatches for Fates {
        fn fate(&self, _: &str, _: i32, _: u8, payload: &[u8]) -> chronik_common::txn::Fate {
            use chronik_common::txn::Fate;
            let batch: CanonicalRecord = bincode::deserialize(payload).unwrap();
            if batch.base_offset >= self.undecided_from.load(Ordering::SeqCst) {
                Fate::Undecided
            } else if self.hidden.contains(&batch.base_offset) {
                Fate::Hidden
            } else {
                Fate::Visible
            }
        }
    }

    /// The hot rows are what a `read_committed` consumer is given: no marker,
    /// no aborted record, nothing behind an open transaction until it ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_committed_records_are_served() {
        let dir = tempfile::tempdir().unwrap();
        let wal = wal_with_batches(dir.path(), 1, 10).await; // 0..=9, plain
        append(&wal, 10..=19).await; // an aborted transaction
        append(&wal, 20..=20).await; // its marker
        append(&wal, 21..=30).await; // a transaction still open
        append(&wal, 31..=40).await; // plain, behind it
        let fates = Arc::new(Fates { hidden: vec![10, 20, 41, 52], undecided_from: 21.into() });
        let b = buffer(wal.clone(), 1_000);
        b.attach_log_starts(Arc::new(Columnar((-1).into())));
        b.attach_committed(fates.clone());
        assert_eq!(hot_offsets(&b).await, (0..10).collect::<Vec<_>>());

        // It commits (marker at 41): its records and the ones behind it show.
        append(&wal, 41..=41).await;
        fates.undecided_from.store(i64::MAX, Ordering::SeqCst);
        let committed: Vec<i64> = (0..10).chain(21..41).collect();
        assert_eq!(hot_offsets(&b).await, committed);
        // The marker ended the log: it is not read again, and what follows is.
        let cell = b.partitions.get(&TopicPartition::new("t", 0)).unwrap().clone();
        assert_eq!(cell.lock().await.scanned, Some(41));
        append(&wal, 42..=51).await;
        append(&wal, 52..=52).await;
        assert_eq!(hot_offsets(&b).await, committed.iter().copied().chain(42..52).collect::<Vec<_>>());

        // Parquet takes over past a hidden record: nothing is served twice.
        b.set_flushed_offset("t", 0, 41);
        assert_eq!(hot_offsets(&b).await, (42..52).collect::<Vec<_>>());
    }

    /// The newest records of a topic without Parquet stop at an open
    /// transaction too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_newest_records_stop_at_an_open_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let wal = wal_with_batches(dir.path(), 10, 10).await; // 0..=99
        let fates = Arc::new(Fates { hidden: vec![], undecided_from: 80.into() });
        let b = buffer(wal.clone(), 50);
        b.attach_committed(fates.clone());
        assert_eq!(hot_offsets(&b).await, (50..80).collect::<Vec<_>>());
        fates.undecided_from.store(i64::MAX, Ordering::SeqCst);
        assert_eq!(hot_offsets(&b).await, (50..100).collect::<Vec<_>>());
    }

    /// Past its memory, the buffer asks for Parquet and leaves out the newest
    /// records: what it serves has no hole.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_buffer_serves_the_oldest_in_order_and_asks_for_room() {
        let dir = tempfile::tempdir().unwrap();
        let wal = wal_with_batches(dir.path(), 1_000, 100).await;
        let mut b = buffer(wal, 1_000);
        b.config.max_bytes = 2 << 20;
        b.attach_log_starts(Arc::new(Columnar((-1).into())));
        let asked = Arc::new(Asked::default());
        b.attach_early_flush(asked.clone());
        let mut end = 0;
        while end < 100_000 {
            let served = hot_offsets(&b).await;
            let (first, last) = (served[0], *served.last().unwrap());
            assert_eq!(served, (first..=last).collect::<Vec<_>>());
            assert_eq!(first, end, "starts where Parquet ends");
            assert!(served.len() < 60_000, "bounded: {}", served.len());
            assert!(b.held_bytes.load(Ordering::SeqCst) < 4 << 20);
            end = last + 1;
            b.set_flushed_offset("t", 0, last);
        }
        assert!(asked.0.load(Ordering::SeqCst) > 0);
    }

    /// A follower that cut its log serves the records that replaced the cut
    /// ones, though they are below what had been flushed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_truncation_takes_back_the_flushed_offset_and_the_rows() {
        let dir = tempfile::tempdir().unwrap();
        let wal = wal_with_batches(dir.path(), 10, 100).await;
        let b = buffer(wal.clone(), 1_000);
        let parquet = Arc::new(Columnar(799.into()));
        b.attach_log_starts(parquet.clone());
        b.set_flushed_offset("t", 0, 799);
        assert_eq!(hot_offsets(&b).await, (800..1_000).collect::<Vec<_>>());
        wal.truncate_to("t", 0, 600).await.unwrap();
        parquet.0.store(499, Ordering::SeqCst); // the file 500-799 went with it
        assert_eq!(hot_offsets(&b).await, (500..600).collect::<Vec<_>>());
        append(&wal, 600..=649).await;
        assert_eq!(hot_offsets(&b).await, (500..650).collect::<Vec<_>>());
        // A listing from before the cut does not put it back.
        b.set_flushed_offset_at("t", 0, 799, b.truncation_epoch("t", 0) - 1);
        assert_eq!(hot_offsets(&b).await, (500..650).collect::<Vec<_>>());
    }

    /// A Parquet path source the test grows, as the indexer registers files.
    #[derive(Debug, Default)]
    struct FlushedFiles(std::sync::Mutex<Vec<crate::ParquetFile>>);

    #[async_trait::async_trait]
    impl crate::ParquetPathSource for FlushedFiles {
        async fn parquet_paths(&self) -> Vec<String> {
            self.0.lock().unwrap().iter().map(|f| f.path.clone()).collect()
        }
        async fn parquet_files(&self) -> Vec<crate::ParquetFile> {
            self.0.lock().unwrap().clone()
        }
        fn topic(&self) -> Option<&str> {
            Some("t")
        }
    }

    /// t-0 offsets `range` as a Parquet file of `_partition`, `_offset`.
    async fn flushed_file(dir: &std::path::Path, range: std::ops::RangeInclusive<i64>) -> crate::ParquetFile {
        use datafusion::arrow::array::{Int32Array, Int64Array};
        use datafusion::dataframe::DataFrameWriteOptions;
        let offsets: Vec<i64> = range.clone().collect();
        let batch = RecordBatch::try_new(
            cold_schema(),
            vec![Arc::new(Int32Array::from(vec![0; offsets.len()])), Arc::new(Int64Array::from(offsets))],
        )
        .unwrap();
        let path = dir.join(format!("p0-{}-{}.parquet", range.start(), range.end())).to_string_lossy().to_string();
        datafusion::prelude::SessionContext::new()
            .read_batch(batch)
            .unwrap()
            .write_parquet(&path, DataFrameWriteOptions::new().with_single_file_output(true), None)
            .await
            .unwrap();
        crate::ParquetFile { path, time_range_ms: None, offsets: Some((0, *range.start(), *range.end())), log_start: 0 }
    }

    fn cold_schema() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new("_partition", DataType::Int32, false),
            Field::new("_offset", DataType::Int64, false),
        ]))
    }

    async fn topic_count(engine: &crate::ColumnarQueryEngine) -> i64 {
        let batches = engine
            .execute_sql("SELECT COUNT(*) FROM (SELECT _offset FROM t_hot UNION ALL SELECT _offset FROM t_cold) u")
            .await
            .unwrap();
        batches[0].column(0).as_any().downcast_ref::<datafusion::arrow::array::Int64Array>().unwrap().value(0)
    }
    /// A file straddling its partition's bound is read up to the bound only:
    /// the rest are the hot rows (#201). And a `LIMIT` above the filter.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_straddling_the_bound_is_read_up_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let wal = wal_with_batches(dir.path(), 10, 100).await;
        let hot = Arc::new(buffer(wal, 100_000));
        let files = Arc::new(FlushedFiles::default());
        files.0.lock().unwrap().push(flushed_file(dir.path(), 0..=600).await);
        hot.set_flushed_offset("t", 0, 499);
        let engine = crate::ColumnarQueryEngine::new();
        engine.set_hot_buffer(hot.clone());
        engine.register_table_provider("t_hot", Arc::new(LiveHotTableProvider::new(hot.clone(), "t"))).unwrap();
        engine
            .register_table_provider(
                "t_cold",
                Arc::new(crate::LiveParquetTableProvider::new(files.clone(), cold_schema(), 60_000)),
            )
            .unwrap();
        assert_eq!(topic_count(&engine).await, 1_000);
        let batches = engine.execute_sql("SELECT MAX(_offset) FROM t_cold").await.unwrap();
        let max = batches[0].column(0).as_any().downcast_ref::<datafusion::arrow::array::Int64Array>().unwrap().value(0);
        assert_eq!(max, 499);
        let rows: usize = engine
            .execute_sql("SELECT _offset FROM t_cold LIMIT 7")
            .await
            .unwrap()
            .iter()
            .map(|b| b.num_rows())
            .sum();
        assert_eq!(rows, 7);
    }


    /// #201: a flush between the Parquet listing and the hot read put its
    /// records in neither. The flush registers the file, then moves the hot
    /// buffer past it; the live table kept its listing for a second, so the
    /// next query read the hot rows above the new flushed offset and a
    /// listing without the file (1,000 records counted as 500 here).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flush_between_queries_loses_no_records() {
        let dir = tempfile::tempdir().unwrap();
        let wal = wal_with_batches(dir.path(), 10, 100).await;
        let hot = Arc::new(buffer(wal, 100_000));
        let files = Arc::new(FlushedFiles::default());
        let engine = crate::ColumnarQueryEngine::new();
        engine.set_hot_buffer(hot.clone());
        engine.register_table_provider("t_hot", Arc::new(LiveHotTableProvider::new(hot.clone(), "t"))).unwrap();
        engine
            .register_table_provider(
                "t_cold",
                Arc::new(crate::LiveParquetTableProvider::new(files.clone(), cold_schema(), 60_000)),
            )
            .unwrap();

        assert_eq!(topic_count(&engine).await, 1_000, "all hot, nothing flushed");

        // The indexer's flush: the file is registered, then the flushed
        // offset moves past it.
        let file = flushed_file(dir.path(), 0..=499).await;
        files.0.lock().unwrap().push(file);
        hot.set_flushed_offset("t", 0, 499);
        assert_eq!(topic_count(&engine).await, 1_000, "500 in Parquet, 500 hot");

        // And a file registered after a query's snapshot is not counted
        // again from Parquet: its records are still the snapshot's hot rows.
        let view = Arc::new(crate::HotColdView::new(Some(hot.clone())));
        let snapshot = view.topic("t").await.unwrap();
        assert_eq!(snapshot.bounds.get(&0), Some(&499));
        files.0.lock().unwrap().push(flushed_file(dir.path(), 500..=999).await);
        hot.set_flushed_offset("t", 0, 999);
        let ctx = engine.scratch_context_with(Some(view));
        ctx.register_table("t_hot", Arc::new(LiveHotTableProvider::new(hot.clone(), "t"))).unwrap();
        ctx.register_table("t_cold", Arc::new(crate::LiveParquetTableProvider::new(files.clone(), cold_schema(), 60_000)))
            .unwrap();
        let batches = ctx
            .sql("SELECT COUNT(*) FROM (SELECT _offset FROM t_hot UNION ALL SELECT _offset FROM t_cold) u")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        let n = batches[0].column(0).as_any().downcast_ref::<datafusion::arrow::array::Int64Array>().unwrap().value(0);
        assert_eq!(n, 1_000, "the second file is the snapshot's hot rows, not counted twice");
        assert_eq!(topic_count(&engine).await, 1_000, "all in Parquet");
    }

    #[test]
    fn test_records_for_other_partitions_are_ignored() {
        assert!(decoded(vec![wal_batch("t", 1, 0..=4)], -1).is_empty());
    }

    #[test]
    fn test_topic_partition_equality() {
        let tp1 = TopicPartition::new("test", 0);
        let tp2 = TopicPartition::new("test", 0);
        let tp3 = TopicPartition::new("test", 1);
        let tp4 = TopicPartition::new("other", 0);

        assert_eq!(tp1, tp2);
        assert_ne!(tp1, tp3);
        assert_ne!(tp1, tp4);
    }

    #[test]
    fn test_config_default() {
        let config = HotBufferConfig::default();
        assert!(config.enabled);
        assert_eq!(config.max_records_per_partition, 100_000);
        assert_eq!(config.refresh_interval_ms, 1000);
    }

    #[test]
    fn test_hot_buffer_schema() {
        let schema = HotDataBuffer::hot_buffer_schema();
        assert_eq!(schema.fields().len(), 7);
        assert!(schema.field_with_name("_topic").is_ok());
        assert!(schema.field_with_name("_partition").is_ok());
        assert!(schema.field_with_name("_offset").is_ok());
        assert!(schema.field_with_name("_timestamp").is_ok());
        assert!(schema.field_with_name("_key").is_ok());
        assert!(schema.field_with_name("_value").is_ok());
    }

    /// Helper: create a RecordBatch with N rows for a given partition
    fn make_batch(schema: &SchemaRef, partition: i32, num_rows: usize) -> RecordBatch {
        use datafusion::arrow::array::{StringBuilder, BinaryBuilder, Int32Array, Int64Array, Int8Array, TimestampMillisecondBuilder};
        let mut topic_b = StringBuilder::new();
        let mut part_b = Int32Array::builder(num_rows);
        let mut off_b = Int64Array::builder(num_rows);
        let mut ts_b = TimestampMillisecondBuilder::new().with_timezone("UTC");
        let mut tstype_b = Int8Array::builder(num_rows);
        let mut key_b = BinaryBuilder::new();
        let mut val_b = BinaryBuilder::new();
        for i in 0..num_rows {
            topic_b.append_value("test");
            part_b.append_value(partition);
            off_b.append_value(i as i64);
            ts_b.append_value(1000 + i as i64);
            tstype_b.append_value(0);
            key_b.append_value(format!("k{}", i).as_bytes());
            val_b.append_value(format!("v{}", i).as_bytes());
        }
        RecordBatch::try_new(schema.clone(), vec![
            Arc::new(topic_b.finish()),
            Arc::new(part_b.finish()),
            Arc::new(off_b.finish()),
            Arc::new(ts_b.finish()),
            Arc::new(tstype_b.finish()),
            Arc::new(key_b.finish()),
            Arc::new(val_b.finish()),
        ]).unwrap()
    }

    #[test]
    fn test_extract_partition_filters_eq() {
        use datafusion::prelude::col;
        use datafusion::prelude::lit;
        let filters = vec![col("_partition").eq(lit(2i32))];
        let result = extract_partition_filters(&filters);
        assert_eq!(result, vec![2]);
    }

    #[test]
    fn test_extract_partition_filters_in_list() {
        use datafusion::logical_expr::Expr;
        use datafusion::prelude::{col, lit};
        let in_list = Expr::InList(datafusion::logical_expr::expr::InList::new(
            Box::new(col("_partition")),
            vec![lit(0i32), lit(3i32), lit(7i32)],
            false,
        ));
        let result = extract_partition_filters(&[in_list]);
        assert_eq!(result, vec![0, 3, 7]);
    }

    #[test]
    fn test_extract_partition_filters_no_match() {
        use datafusion::prelude::{col, lit};
        // Filter on a non-partition column
        let filters = vec![col("_offset").eq(lit(42i64))];
        let result = extract_partition_filters(&filters);
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn test_partitioned_mem_table_scan_all() {
        let schema = Arc::new(HotDataBuffer::hot_buffer_schema());
        let mut batches = HashMap::new();
        batches.insert(0, vec![make_batch(&schema, 0, 100)]);
        batches.insert(1, vec![make_batch(&schema, 1, 200)]);
        batches.insert(2, vec![make_batch(&schema, 2, 300)]);
        let table = PartitionedMemTable::new(schema, batches);

        let ctx = datafusion::prelude::SessionContext::new();
        let plan = table.scan(&ctx.state(), None, &[], None).await.unwrap();
        let results = datafusion::physical_plan::collect(plan, ctx.task_ctx()).await.unwrap();
        let total_rows: usize = results.iter().map(|b| b.num_rows()).sum();
        assert_eq!(total_rows, 600); // 100 + 200 + 300
    }

    #[tokio::test]
    async fn test_partitioned_mem_table_scan_single_partition() {
        use datafusion::prelude::{col, lit};
        let schema = Arc::new(HotDataBuffer::hot_buffer_schema());
        let mut batches = HashMap::new();
        batches.insert(0, vec![make_batch(&schema, 0, 100)]);
        batches.insert(1, vec![make_batch(&schema, 1, 200)]);
        batches.insert(2, vec![make_batch(&schema, 2, 300)]);
        let table = PartitionedMemTable::new(schema, batches);

        let filters = vec![col("_partition").eq(lit(1i32))];
        let ctx = datafusion::prelude::SessionContext::new();
        let plan = table.scan(&ctx.state(), None, &filters, None).await.unwrap();
        let results = datafusion::physical_plan::collect(plan, ctx.task_ctx()).await.unwrap();
        let total_rows: usize = results.iter().map(|b| b.num_rows()).sum();
        assert_eq!(total_rows, 200); // Only partition 1
    }

    #[tokio::test]
    async fn test_partitioned_mem_table_scan_missing_partition() {
        use datafusion::prelude::{col, lit};
        let schema = Arc::new(HotDataBuffer::hot_buffer_schema());
        let mut batches = HashMap::new();
        batches.insert(0, vec![make_batch(&schema, 0, 100)]);
        let table = PartitionedMemTable::new(schema, batches);

        let filters = vec![col("_partition").eq(lit(99i32))];
        let ctx = datafusion::prelude::SessionContext::new();
        let plan = table.scan(&ctx.state(), None, &filters, None).await.unwrap();
        let results = datafusion::physical_plan::collect(plan, ctx.task_ctx()).await.unwrap();
        let total_rows: usize = results.iter().map(|b| b.num_rows()).sum();
        assert_eq!(total_rows, 0); // Non-existent partition
    }

    #[test]
    fn test_supports_filters_pushdown() {
        use datafusion::prelude::{col, lit};
        let schema = Arc::new(HotDataBuffer::hot_buffer_schema());
        let table = PartitionedMemTable::new(schema, HashMap::new());

        let partition_filter = col("_partition").eq(lit(1i32));
        let other_filter = col("_offset").eq(lit(42i64));
        let filters: Vec<&Expr> = vec![&partition_filter, &other_filter];

        let result = table.supports_filters_pushdown(&filters).unwrap();
        // All filters return Inexact — scan() uses them for pruning but
        // DataFusion still applies them post-scan for correctness
        assert_eq!(result[0], TableProviderFilterPushDown::Inexact);
        assert_eq!(result[1], TableProviderFilterPushDown::Inexact);
    }
}

#[cfg(test)]
mod partition_ownership_tests {
    use super::*;

    /// One row per partition, so a scan's partition set is visible in the data.
    fn batch_for(partition: i32) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("_partition", DataType::Int32, false),
            Field::new("_offset", DataType::Int64, false),
        ]));
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int32Array::from(vec![partition])),
                Arc::new(Int64Array::from(vec![0i64])),
            ],
        )
        .unwrap()
    }

    fn table_with(partitions: &[i32]) -> PartitionedMemTable {
        let schema = Arc::new(Schema::new(vec![
            Field::new("_partition", DataType::Int32, false),
            Field::new("_offset", DataType::Int64, false),
        ]));
        let batches: HashMap<i32, Vec<RecordBatch>> =
            partitions.iter().map(|p| (*p, vec![batch_for(*p)])).collect();
        PartitionedMemTable::new(schema, batches)
    }

    /// #22 on the hot side: un-flushed records live on every replica too, so a
    /// replica that served all of them would have its rows counted once per
    /// replica by the fan-out.
    #[test]
    fn retaining_keeps_only_the_owned_partitions() {
        let owned: std::collections::HashSet<i32> = [0, 2].into_iter().collect();
        let table = table_with(&[0, 1, 2, 3]).retaining(&owned);
        assert_eq!(table.partitions(), vec![0, 2]);
    }

    /// Owning nothing serves nothing — the peers that lead those partitions
    /// answer for them.
    #[test]
    fn retaining_nothing_leaves_an_empty_scan() {
        let owned = std::collections::HashSet::new();
        let table = table_with(&[0, 1]).retaining(&owned);
        assert!(table.partitions().is_empty());
    }

    /// Ownership naming a partition this node does not hold is not an error:
    /// the node simply has nothing for it yet (indexing lag, or a leadership
    /// change that arrived before the data).
    #[test]
    fn owning_a_partition_with_no_local_data_is_not_an_error() {
        let owned: std::collections::HashSet<i32> = [0, 7].into_iter().collect();
        let table = table_with(&[0]).retaining(&owned);
        assert_eq!(table.partitions(), vec![0]);
    }
}
