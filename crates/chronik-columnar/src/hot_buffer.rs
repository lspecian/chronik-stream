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
//! CHRONIK_HOT_BUFFER_MAX_RECORDS=100000     # default: 100,000 per partition
//! CHRONIK_HOT_BUFFER_REFRESH_MS=1000        # default: 1000ms
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use dashmap::DashMap;
use tracing::{debug, trace, warn};

// Use DataFusion's re-exported arrow types to avoid version conflicts
// DataFusion 44 uses arrow 53.x, while direct arrow deps are 54.x
use datafusion::arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, Int32Array, Int64Array, Int8Array, RecordBatch,
    StringBuilder, TimestampMillisecondBuilder,
};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use datafusion::catalog::Session;
use datafusion::datasource::{MemTable, TableProvider, TableType};
use datafusion::logical_expr::{Operator, TableProviderFilterPushDown};
use datafusion::error::Result as DFResult;
use datafusion::datasource::memory::MemorySourceConfig;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::prelude::*;

use chronik_wal::{WalManager, WalRecord};

// ============================================================================
// WAL batch decoding
// ============================================================================

/// One record of a WAL batch, as the hot buffer needs it.
#[derive(Debug, Clone)]
pub struct WalBatchRecord {
    pub offset: i64,
    pub timestamp_ms: i64,
    /// 0 = CreateTime, 1 = LogAppendTime.
    pub timestamp_type: i8,
    pub key: Option<Vec<u8>>,
    pub value: Vec<u8>,
}

/// Decodes a V2 WAL payload (`flags`, `canonical_data`) into its records.
///
/// The payload is a Kafka batch or a bincode `CanonicalRecord`
/// (`chronik_wal::WAL_FLAG_KAFKA_BATCH`); decoding either needs
/// chronik-storage, which depends on this crate, so the server passes
/// chronik-storage's decoder in.
pub type WalBatchDecoder =
    Arc<dyn Fn(u8, &[u8]) -> Result<Vec<WalBatchRecord>> + Send + Sync>;

/// Configuration for the hot buffer
#[derive(Debug, Clone)]
pub struct HotBufferConfig {
    /// Whether hot buffer is enabled
    pub enabled: bool,
    /// Maximum individual Kafka messages to include in hot buffer per partition.
    /// Each WAL batch may contain 100-2000 messages. This limit applies to
    /// the total message count, not the number of WAL batches.
    pub max_records_per_partition: usize,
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

/// Cached RecordBatch for a topic-partition
#[derive(Debug, Clone)]
pub struct CachedBatch {
    /// The Arrow RecordBatch containing hot data
    pub batch: RecordBatch,
    /// The minimum offset in this batch
    pub min_offset: i64,
    /// The maximum offset in this batch
    pub max_offset: i64,
    /// Number of records in the batch
    pub record_count: usize,
    /// Last refresh timestamp (Unix millis)
    pub last_refresh_ms: u64,
    /// The flushed offset the batch was read above: it holds the
    /// partition's records after this offset (all of them, up to the
    /// buffer's cap), and Parquet holds the ones up to it. `None`: read from
    /// the start, nothing had been flushed.
    pub bound: Option<i64>,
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

/// Simple record representation for conversion to Arrow
struct HotRecord {
    topic: String,
    partition: i32,
    offset: i64,
    timestamp_ms: i64,
    timestamp_type: i8,
    key: Option<Vec<u8>>,
    value: Vec<u8>,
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
    partition_batches: HashMap<i32, RecordBatch>,
}

impl PartitionedMemTable {
    /// Create a new partitioned mem table from per-partition batches.
    pub fn new(schema: SchemaRef, partition_batches: HashMap<i32, RecordBatch>) -> Self {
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
            let batch = &self.partition_batches[&p];
            let column = |name: &str| batch.column_by_name(name).map(|c| c.as_any());
            let (Some(offsets), Some(values)) = (
                column("_offset").and_then(|c| c.downcast_ref::<Int64Array>()),
                column("_value").and_then(|c| c.downcast_ref::<BinaryArray>()),
            ) else {
                continue;
            };
            let Some(last) = offsets.len().checked_sub(1).map(|i| offsets.value(i)) else { continue };
            // Behind what was seen: another topic of this name, from the start.
            let from = seen.get(&p).copied().filter(|&s| s <= last).unwrap_or(-1);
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
        out
    }
}

#[async_trait::async_trait]
impl TableProvider for PartitionedMemTable {
    fn schema(&self) -> SchemaRef { self.schema.clone() }

    fn table_type(&self) -> TableType { TableType::Temporary }

    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&Vec<usize>>,
        filters: &[Expr],
        _limit: Option<usize>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        // Extract _partition = N from filters
        let target_partitions = extract_partition_filters(filters);

        let batches: Vec<RecordBatch> = if target_partitions.is_empty() {
            // No partition filter — scan all
            self.partition_batches.values().cloned().collect()
        } else {
            target_partitions.iter()
                .filter_map(|p| self.partition_batches.get(p))
                .cloned()
                .collect()
        };

        debug!(
            "PartitionedMemTable scan: {} target partitions, {} of {} batches selected",
            if target_partitions.is_empty() { "all".to_string() } else { format!("{:?}", target_partitions) },
            batches.len(),
            self.partition_batches.len()
        );

        MemorySourceConfig::try_new_exec(&[batches], self.schema.clone(), projection.cloned())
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
    fn empty_scan(&self, projection: Option<&Vec<usize>>) -> DFResult<Arc<dyn ExecutionPlan>> {
        MemorySourceConfig::try_new_exec(&[vec![]], self.schema.clone(), projection.cloned())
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
        projection: Option<&Vec<usize>>,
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
    /// Cached batches per topic-partition
    cache: DashMap<TopicPartition, CachedBatch>,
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
}

impl HotDataBuffer {
    /// Create a new hot data buffer
    pub fn new(wal_manager: Arc<WalManager>, config: HotBufferConfig, decoder: WalBatchDecoder) -> Self {
        Self {
            wal_manager,
            decoder,
            cache: DashMap::new(),
            config,
            flushed_offsets: DashMap::new(),
            flush_generations: DashMap::new(),
            log_starts: std::sync::OnceLock::new(),
        }
    }

    /// Where the buffer learns each partition's log start: it serves no
    /// record below it. A second call is ignored.
    pub fn attach_log_starts(&self, source: Arc<dyn crate::LogStartSource>) {
        let _ = self.log_starts.set(source);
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
            Field::new("_value", DataType::Binary, false),
        ])
    }

    /// Get the hot data as a MemTable for DataFusion
    ///
    /// Returns None if the topic-partition has no hot data or hot buffer is disabled.
    /// Uses cached RecordBatch when available and fresh (within refresh_interval_ms).
    pub async fn get_mem_table(&self, topic: &str, partition: i32) -> Result<Option<MemTable>> {
        if !self.config.enabled {
            return Ok(None);
        }

        let tp = TopicPartition::new(topic, partition);
        let now_ms = Self::current_time_ms();

        // Check cache first — return cached batch if fresh
        if let Some(cached) = self.cache.get(&tp) {
            if now_ms.saturating_sub(cached.last_refresh_ms) < self.config.refresh_interval_ms {
                let schema = Arc::new(Self::hot_buffer_schema());
                let mem_table = MemTable::try_new(schema, vec![vec![cached.batch.clone()]])?;
                trace!(
                    "Cache hit for {}-{}: {} records, age={}ms",
                    topic, partition, cached.record_count,
                    now_ms.saturating_sub(cached.last_refresh_ms)
                );
                return Ok(Some(mem_table));
            }
        }

        // Cache miss or stale — read from WAL
        let flushed_offset = self.flushed_offsets.get(&tp).map(|v| *v);
        let hot_records = self
            .read_hot_records(topic, partition, flushed_offset)
            .await
            .map_err(|e| anyhow!("Failed to read WAL records: {}", e))?;

        if hot_records.is_empty() {
            debug!(
                "No hot data for {}-{} (flushed_offset={:?})",
                topic, partition, flushed_offset
            );
            self.cache.remove(&tp);
            return Ok(None);
        }

        let batch = self.records_to_batch(&hot_records)?;

        // Store in cache
        let cached = CachedBatch {
            batch: batch.clone(),
            min_offset: hot_records.first().map(|r| r.offset).unwrap_or(0),
            max_offset: hot_records.last().map(|r| r.offset).unwrap_or(0),
            record_count: hot_records.len(),
            last_refresh_ms: now_ms,
            bound: flushed_offset,
        };
        debug!(
            "Cache refresh for {}-{}: {} records, offsets {}..{}",
            topic, partition, cached.record_count, cached.min_offset, cached.max_offset,
        );
        self.cache.insert(tp, cached);

        let schema = Arc::new(Self::hot_buffer_schema());
        let mem_table = MemTable::try_new(schema, vec![vec![batch]])?;

        Ok(Some(mem_table))
    }

    /// Get hot data for all partitions of a topic
    ///
    /// Returns a combined MemTable containing data from all partitions.
    /// Uses cached RecordBatch per partition when available and fresh.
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

        let now_ms = Self::current_time_ms();
        let mut partition_batches: HashMap<i32, RecordBatch> = HashMap::new();
        let mut cache_hits = 0u32;
        let mut cache_misses = 0u32;

        for partition in partitions {
            let tp = TopicPartition::new(topic, partition);

            // Check cache first
            if let Some(cached) = self.cache.get(&tp) {
                if now_ms.saturating_sub(cached.last_refresh_ms) < self.config.refresh_interval_ms {
                    partition_batches.insert(partition, cached.batch.clone());
                    // -1: nothing flushed, the hot rows start at the
                    // beginning and Parquet serves none of the partition.
                    snapshot.bounds.insert(partition, cached.bound.unwrap_or(-1));
                    cache_hits += 1;
                    continue;
                }
            }

            // Cache miss or stale — read from WAL
            cache_misses += 1;
            let flushed_offset = self.flushed_offsets.get(&tp).map(|v| *v);
            let hot_records = match self.read_hot_records(topic, partition, flushed_offset).await {
                Ok(records) => records,
                Err(e) => {
                    // A partition whose WAL was fully truncated after indexing
                    // has no hot data — its rows live in the cold table, all
                    // of them (no bound). That must not fail the whole
                    // topic's scan.
                    debug!(
                        "No WAL data for {}-{}: {} (serving remaining partitions)",
                        topic, partition, e
                    );
                    continue;
                }
            };
            // Bounded even when nothing is hot: everything up to the bound is
            // then in Parquet, and a listing from before the flush that moved
            // it does not hold it yet. -1: nothing flushed; a file a flush
            // registers after this snapshot holds records the hot rows have.
            snapshot.bounds.insert(partition, flushed_offset.unwrap_or(-1));

            if hot_records.is_empty() {
                continue;
            }

            let batch = self.records_to_batch(&hot_records)?;

            // Update cache
            let cached = CachedBatch {
                batch: batch.clone(),
                min_offset: hot_records.first().map(|r| r.offset).unwrap_or(0),
                max_offset: hot_records.last().map(|r| r.offset).unwrap_or(0),
                record_count: hot_records.len(),
                last_refresh_ms: now_ms,
                bound: flushed_offset,
            };
            self.cache.insert(tp, cached);

            partition_batches.insert(partition, batch);
        }
        // Read after every bound: it covers the flushes that moved them.
        snapshot.generation = self.flush_generation(topic);

        debug!(
            "Topic {} hot buffer: {} cache hits, {} misses, {} total partitions",
            topic, cache_hits, cache_misses, partition_batches.len()
        );

        if !partition_batches.is_empty() {
            let schema = Arc::new(Self::hot_buffer_schema());
            snapshot.table = Some(PartitionedMemTable::new(schema, partition_batches));
        }
        Ok(snapshot)
    }

    /// Set the flushed offset for a topic-partition
    ///
    /// Called by WalIndexer when Parquet files are created.
    /// Records up to this offset are in Parquet and don't need to be in hot buffer.
    /// Invalidates the cached RecordBatch so the next query re-reads with the new offset range.
    pub fn set_flushed_offset(&self, topic: &str, partition: i32, offset: i64) {
        let tp = TopicPartition::new(topic, partition);
        // The generation moves first: whoever sees the new offset sees the
        // new generation too (see `flush_generation`).
        *self.flush_generations.entry(topic.to_string()).or_insert(0) += 1;
        self.flushed_offsets.insert(tp.clone(), offset);
        // Invalidate cache — flushed offset changed, cached batch covers wrong range
        self.cache.remove(&tp);
        debug!("Set flushed offset for {}-{}: {} (cache invalidated)", topic, partition, offset);
    }

    /// Get the flushed offset for a topic-partition
    pub fn get_flushed_offset(&self, topic: &str, partition: i32) -> i64 {
        let tp = TopicPartition::new(topic, partition);
        self.flushed_offsets.get(&tp).map(|v| *v).unwrap_or(0)
    }

    /// Get current time in milliseconds since Unix epoch
    fn current_time_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    /// Convert HotRecords to Arrow RecordBatch using DataFusion's arrow types
    fn records_to_batch(&self, records: &[HotRecord]) -> Result<RecordBatch> {
        if records.is_empty() {
            return Err(anyhow!("Cannot convert empty record batch"));
        }

        // Build topic column
        let mut topic_builder = StringBuilder::new();
        for record in records {
            topic_builder.append_value(&record.topic);
        }
        let topics: ArrayRef = Arc::new(topic_builder.finish());

        // Build partition column
        let partitions: ArrayRef = Arc::new(Int32Array::from(
            records.iter().map(|r| r.partition).collect::<Vec<_>>(),
        ));

        // Build offset column
        let offsets: ArrayRef = Arc::new(Int64Array::from(
            records.iter().map(|r| r.offset).collect::<Vec<_>>(),
        ));

        // Build timestamp column with timezone
        let mut ts_builder = TimestampMillisecondBuilder::new().with_timezone("UTC");
        for record in records {
            ts_builder.append_value(record.timestamp_ms);
        }
        let timestamps: ArrayRef = Arc::new(ts_builder.finish());

        // Build timestamp_type column
        let timestamp_types: ArrayRef = Arc::new(Int8Array::from(
            records.iter().map(|r| r.timestamp_type).collect::<Vec<_>>(),
        ));

        // Build key column (nullable binary)
        let mut key_builder = BinaryBuilder::new();
        for record in records {
            match &record.key {
                Some(k) => key_builder.append_value(k),
                None => key_builder.append_null(),
            }
        }
        let keys: ArrayRef = Arc::new(key_builder.finish());

        // Build value column
        let mut value_builder = BinaryBuilder::new();
        for record in records {
            value_builder.append_value(&record.value);
        }
        let values: ArrayRef = Arc::new(value_builder.finish());

        let schema = Arc::new(Self::hot_buffer_schema());
        let columns = vec![topics, partitions, offsets, timestamps, timestamp_types, keys, values];

        RecordBatch::try_new(schema, columns)
            .map_err(|e| anyhow!("Failed to create RecordBatch: {}", e))
    }

    /// The partition's records not yet in Parquet — the newest
    /// `max_records_per_partition` of them, counted as messages.
    ///
    /// The limit used to be handed to one `WalManager::read_from` from the flush
    /// point, which kept the OLDEST unflushed records: on a partition more than
    /// the limit behind its Parquet flush, the newest records — what the hot
    /// buffer is for — were in neither table until the flush caught up (#68).
    ///
    /// Reads start where the newest `max` messages can begin (one past the
    /// last fsynced offset, minus `max`) when that end is known, so a
    /// partition far behind its Parquet flush is not read from its flush
    /// point; then forward in chunks, keeping a window of the newest `max`, so
    /// memory stays at `max` rows plus one chunk either way.
    async fn read_hot_records(
        &self,
        topic: &str,
        partition: i32,
        flushed_offset: Option<i64>,
    ) -> Result<Vec<HotRecord>> {
        /// Messages read per step (`read_from` counts messages; a batch is
        /// never split, so a step may return a little more).
        const CHUNK: usize = 8_192;
        let max = self.config.max_records_per_partition;
        if max == 0 {
            return Ok(Vec::new());
        }
        let mut from = flushed_offset.map(|o| o + 1).unwrap_or(0);
        if let Some(end) = self.wal_manager.durable_end_offset(topic, partition) {
            from = from.max(end.saturating_sub(max as i64));
        }
        // Records below the log start are deleted (DeleteRecords, retention):
        // a WAL segment holding both sides stays until it is wholly below, and
        // reading it served them again (#206).
        let log_start = match self.log_starts.get() {
            Some(source) => source.log_start(topic, partition).await,
            None => 0,
        };
        from = from.max(log_start);
        let flushed_offset = match (flushed_offset, log_start) {
            (flushed, 0) => flushed,
            (flushed, start) => Some(flushed.unwrap_or(-1).max(start - 1)),
        };
        let mut newest: std::collections::VecDeque<HotRecord> = std::collections::VecDeque::new();
        loop {
            let chunk = self
                .wal_manager
                .read_from(topic, partition, from, CHUNK)
                .await
                .map_err(|e| anyhow!("{}", e))?;
            let next = chunk
                .iter()
                .map(|r| r.get_last_offset() + 1)
                .max();
            for record in Self::wal_records_to_hot_records(&self.decoder, topic, partition, &chunk, flushed_offset)? {
                // A batch straddling `from` comes back whole; its earlier
                // records were in the previous chunk.
                if newest.back().is_some_and(|last| record.offset <= last.offset) {
                    continue;
                }
                newest.push_back(record);
                if newest.len() > max {
                    newest.pop_front();
                }
            }
            match next {
                // Until a read returns nothing new: a short chunk does not
                // prove the end (a read can stop at a segment boundary).
                Some(next) if next > from => from = next,
                _ => break,
            }
        }
        Ok(newest.into())
    }

    /// Expand WAL batches into individual hot records.
    ///
    /// `flushed_offset` is the highest offset already written to Parquet, if
    /// any. Records at or below it are dropped: `WalManager::read_from` filters
    /// at *batch* granularity, so the batch straddling the flush boundary comes
    /// back whole and its already-cold records would otherwise be counted twice
    /// by the hot ∪ cold view.
    fn wal_records_to_hot_records(
        decoder: &WalBatchDecoder,
        topic: &str,
        partition: i32,
        wal_records: &[WalRecord],
        flushed_offset: Option<i64>,
    ) -> Result<Vec<HotRecord>> {
        let mut hot_records = Vec::new();

        for wal_record in wal_records {
            match wal_record {
                WalRecord::V2 {
                    flags,
                    canonical_data,
                    topic: wal_topic,
                    partition: wal_partition,
                    ..
                } => {
                    // Verify topic/partition match
                    if wal_topic != topic || *wal_partition != partition {
                        trace!(
                            "Skipping WAL record for {}-{} (looking for {}-{})",
                            wal_topic,
                            wal_partition,
                            topic,
                            partition
                        );
                        continue;
                    }

                    let entries = decoder(*flags, canonical_data)
                        .map_err(|e| anyhow!("Failed to decode WAL batch: {}", e))?;

                    for entry in entries {
                        if flushed_offset.is_some_and(|flushed| entry.offset <= flushed) {
                            continue;
                        }
                        let hot_record = HotRecord {
                            topic: topic.to_string(),
                            partition,
                            offset: entry.offset,
                            timestamp_ms: entry.timestamp_ms,
                            timestamp_type: entry.timestamp_type,
                            key: entry.key,
                            value: entry.value,
                        };
                        hot_records.push(hot_record);
                    }
                }
            }
        }

        Ok(hot_records)
    }

    /// One partition's copy was removed from this node: drop its cached rows
    /// and flushed offset, so a copy placed here again is read from its new
    /// log instead of from past where the old one was flushed.
    pub fn forget_partition(&self, topic: &str, partition: i32) {
        let tp = TopicPartition::new(topic, partition);
        *self.flush_generations.entry(topic.to_string()).or_insert(0) += 1;
        self.flushed_offsets.remove(&tp);
        self.cache.remove(&tp);
    }

    /// Clear the cache for a topic-partition
    pub fn clear_cache(&self, topic: &str, partition: i32) {
        let tp = TopicPartition::new(topic, partition);
        self.cache.remove(&tp);
    }

    /// Clear all caches
    pub fn clear_all_caches(&self) {
        self.cache.clear();
    }

    /// Get statistics about the hot buffer
    pub fn stats(&self) -> HotBufferStats {
        let mut total_records = 0;
        let mut total_partitions = 0;

        for entry in self.cache.iter() {
            total_partitions += 1;
            total_records += entry.value().record_count;
        }

        HotBufferStats {
            enabled: self.config.enabled,
            total_partitions,
            total_records,
            max_records_per_partition: self.config.max_records_per_partition,
            refresh_interval_ms: self.config.refresh_interval_ms,
        }
    }
}

/// Statistics about the hot buffer
#[derive(Debug, Clone)]
pub struct HotBufferStats {
    /// Whether hot buffer is enabled
    pub enabled: bool,
    /// Number of partitions with cached data
    pub total_partitions: usize,
    /// Total records across all partitions
    pub total_records: usize,
    /// Maximum records per partition configuration
    pub max_records_per_partition: usize,
    /// Refresh interval in milliseconds
    pub refresh_interval_ms: u64,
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
        Arc::new(|flags, data| {
            assert_eq!(flags, 0, "these tests write bincode payloads");
            let canonical: CanonicalRecord = bincode::deserialize(data)?;
            let timestamp_type = match canonical.timestamp_type {
                TimestampType::CreateTime => 0,
                TimestampType::LogAppendTime => 1,
            };
            Ok(canonical
                .records
                .into_iter()
                .map(|e| WalBatchRecord {
                    offset: e.offset,
                    timestamp_ms: e.timestamp,
                    timestamp_type,
                    key: e.key,
                    value: e.value.unwrap_or_default(),
                })
                .collect())
        })
    }

    /// Build a V2 WAL record holding one batch of consecutive offsets.
    fn wal_batch(topic: &str, partition: i32, offsets: std::ops::RangeInclusive<i64>) -> WalRecord {
        let records: Vec<CanonicalRecordEntry> = offsets
            .clone()
            .map(|offset| CanonicalRecordEntry {
                offset,
                timestamp: 1_700_000_000_000 + offset,
                key: None,
                value: Some(format!("v{}", offset).into_bytes()),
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

    /// Issue #19: `read_from` filters at batch granularity, so the batch that
    /// straddles the Parquet flush boundary comes back whole. Records already in
    /// Parquet must be dropped here or the hot ∪ cold view counts them twice.
    #[test]
    fn test_flushed_records_are_excluded_from_hot() {
        let records = vec![wal_batch("t", 0, 0..=9)];

        let all = HotDataBuffer::wal_records_to_hot_records(&test_decoder(), "t", 0, &records, None).unwrap();
        assert_eq!(all.len(), 10, "nothing flushed yet: every record is hot");

        let after_flush =
            HotDataBuffer::wal_records_to_hot_records(&test_decoder(), "t", 0, &records, Some(4)).unwrap();
        assert_eq!(
            after_flush.iter().map(|r| r.offset).collect::<Vec<_>>(),
            vec![5, 6, 7, 8, 9],
            "offsets <= flushed_offset are cold and must not appear in hot"
        );

        let fully_flushed =
            HotDataBuffer::wal_records_to_hot_records(&test_decoder(), "t", 0, &records, Some(9)).unwrap();
        assert!(
            fully_flushed.is_empty(),
            "a fully flushed batch contributes no hot rows"
        );
    }

    /// Offset 0 is a real offset: "nothing flushed" must not be conflated with
    /// "flushed up to 0".
    #[test]
    fn test_flushed_offset_zero_excludes_only_offset_zero() {
        let records = vec![wal_batch("t", 0, 0..=2)];

        let hot = HotDataBuffer::wal_records_to_hot_records(&test_decoder(), "t", 0, &records, Some(0)).unwrap();
        assert_eq!(hot.iter().map(|r| r.offset).collect::<Vec<_>>(), vec![1, 2]);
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
        HotDataBuffer::new(wal, HotBufferConfig { enabled: true, max_records_per_partition: max, refresh_interval_ms: 1000 }, test_decoder())
    }

    async fn hot_offsets(buffer: &HotDataBuffer) -> Vec<i64> {
        let flushed = buffer.flushed_offsets.get(&TopicPartition::new("t", 0)).map(|v| *v);
        buffer.read_hot_records("t", 0, flushed).await.unwrap().iter().map(|r| r.offset).collect()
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
        let records = vec![wal_batch("t", 1, 0..=4)];
        let hot = HotDataBuffer::wal_records_to_hot_records(&test_decoder(), "t", 0, &records, None).unwrap();
        assert!(hot.is_empty());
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
        batches.insert(0, make_batch(&schema, 0, 100));
        batches.insert(1, make_batch(&schema, 1, 200));
        batches.insert(2, make_batch(&schema, 2, 300));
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
        batches.insert(0, make_batch(&schema, 0, 100));
        batches.insert(1, make_batch(&schema, 1, 200));
        batches.insert(2, make_batch(&schema, 2, 300));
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
        batches.insert(0, make_batch(&schema, 0, 100));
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
        let batches: HashMap<i32, RecordBatch> =
            partitions.iter().map(|p| (*p, batch_for(*p))).collect();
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
