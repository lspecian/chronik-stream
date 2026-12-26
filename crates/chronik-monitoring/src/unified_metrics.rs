//! Unified lock-free atomic metrics for all Chronik components
//!
//! This module provides a single, comprehensive metrics system using atomic counters
//! that are deadlock-free and high-performance. It replaces the previous Prometheus-based
//! system which suffered from gather() deadlocks.
//!
//! All metrics are exposed in Prometheus text format for compatibility with Prometheus scrapers.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;

/// Global unified metrics instance
pub fn global_metrics() -> &'static UnifiedMetrics {
    static METRICS: OnceLock<UnifiedMetrics> = OnceLock::new();
    METRICS.get_or_init(UnifiedMetrics::new)
}

/// Unified metrics collector for all Chronik components
#[derive(Debug)]
pub struct UnifiedMetrics {
    // ========== Controller Metrics ==========
    pub controller_elections: AtomicU64,
    pub controller_election_failures: AtomicU64,
    pub controller_is_leader: AtomicU64, // 1 if leader, 0 if follower

    // ========== Metadata Operations ==========
    pub metadata_topic_creates: AtomicU64,
    pub metadata_topic_gets: AtomicU64,
    pub metadata_topic_lists: AtomicU64,
    pub metadata_topic_deletes: AtomicU64,
    pub metadata_consumer_group_creates: AtomicU64,
    pub metadata_consumer_group_gets: AtomicU64,
    pub metadata_offset_commits: AtomicU64,
    pub metadata_offset_gets: AtomicU64,

    // ========== Phase 3: Metadata Performance & Lease Metrics ==========
    pub metadata_write_latency_sum_ms: AtomicU64,      // Sum for histogram
    pub metadata_write_count: AtomicU64,                // Count for average
    pub metadata_read_latency_sum_ms: AtomicU64,       // Sum for histogram
    pub metadata_read_count: AtomicU64,                 // Count for average
    pub metadata_topic_creation_throughput: AtomicU64,  // Topics/sec (updated periodically)
    pub metadata_lease_expirations: AtomicU64,          // Lease expiration events
    pub metadata_replication_lag_ms: AtomicU64,         // Current lag (gauge)

    // ========== WalMetadataMetrics Migration ==========
    // Segment operations (from WalMetadataMetrics)
    pub metadata_segment_persists: AtomicU64,
    pub metadata_segment_gets: AtomicU64,
    pub metadata_segment_lists: AtomicU64,
    // Cache metrics (from WalMetadataMetrics)
    pub metadata_cache_hits: AtomicU64,
    pub metadata_cache_misses: AtomicU64,
    pub metadata_cache_size: AtomicUsize,
    pub metadata_cache_evictions: AtomicU64,
    // Error metrics (from WalMetadataMetrics - note: total_errors already exists globally)
    pub metadata_not_found_errors: AtomicU64,
    // State metrics (from WalMetadataMetrics - note: total_topics/consumer_groups already exist)
    pub metadata_total_segments: AtomicUsize,
    pub metadata_memory_usage_bytes: AtomicUsize,

    // ========== Ingest/Produce Metrics ==========
    pub messages_received_total: AtomicU64,
    pub messages_stored_total: AtomicU64,
    pub produce_requests_total: AtomicU64,
    pub produce_errors_total: AtomicU64,
    pub bytes_produced_total: AtomicU64,

    // ========== Fetch/Consume Metrics ==========
    pub fetch_requests_total: AtomicU64,
    pub fetch_errors_total: AtomicU64,
    pub bytes_fetched_total: AtomicU64,

    // ========== WAL Metrics ==========
    pub wal_writes_total: AtomicU64,
    pub wal_write_errors: AtomicU64,
    pub wal_bytes_written: AtomicU64,
    pub wal_fsync_total: AtomicU64,
    pub wal_segment_rotations: AtomicU64,
    pub wal_recovery_events: AtomicU64,
    pub wal_recovery_time_ms: AtomicU64,
    pub wal_batch_size_sum: AtomicU64,      // Sum of all batch sizes for histogram
    pub wal_batch_count: AtomicU64,         // Number of batches for average calculation

    // ========== ProduceHandler Flush Metrics (v2.1.0) ==========
    pub produce_flush_total: AtomicU64,           // Total number of flushes
    pub produce_batches_flushed_sum: AtomicU64,   // Sum of batches per flush
    pub produce_profile_active: AtomicU64,        // Current profile: 0=Low, 1=Balanced, 2=High, 3=Extreme

    // ========== Raft Metrics ==========
    pub raft_leader_count: AtomicU64,
    pub raft_follower_count: AtomicU64,
    pub raft_election_count: AtomicU64,
    pub raft_election_failures: AtomicU64,
    pub raft_append_entries_sent: AtomicU64,
    pub raft_append_entries_received: AtomicU64,
    pub raft_heartbeat_timeouts: AtomicU64,
    pub raft_commit_index: AtomicU64,
    pub raft_last_applied: AtomicU64,

    // ========== Search/Query Metrics ==========
    pub search_queries_total: AtomicU64,
    pub search_query_errors: AtomicU64,
    pub aggregation_windows_active: AtomicU64,

    // ========== Storage/Janitor Metrics ==========
    pub segments_cleaned_total: AtomicU64,
    pub compaction_runs_total: AtomicU64,
    pub compaction_failures: AtomicU64,
    pub storage_usage_bytes: AtomicU64, // Bytes this node stores for its topics (WAL, segments, Parquet, index; last storage stats pass)
    pub topic_stored_bytes: std::sync::Mutex<Vec<(String, &'static str, u64)>>, // Per (topic, layer)

    // ========== Error Metrics ==========
    pub total_errors: AtomicU64,
    pub serialization_errors: AtomicU64,
    pub storage_errors: AtomicU64,
    pub network_errors: AtomicU64,

    // ========== Performance Metrics ==========
    pub total_operations: AtomicU64,
    pub avg_operation_time_ns: AtomicU64,
    pub max_operation_time_ns: AtomicU64,

    // ========== State Metrics ==========
    pub total_topics: AtomicUsize,
    pub total_partitions: AtomicUsize,
    pub total_consumer_groups: AtomicUsize,
    pub active_connections: AtomicUsize,

    // ========== Embedding Metrics (v2.2.22 Phase 4) ==========
    pub embedding_latency_sum_ms: AtomicU64,   // Sum for histogram
    pub embedding_latency_count: AtomicU64,    // Count for average
    pub embedding_queue_depth: AtomicUsize,    // Current queue depth (gauge)
    pub embedding_requests_total: AtomicU64,   // Total embedding requests
    pub embedding_errors_total: AtomicU64,     // Total embedding errors
    pub embedding_tokens_total: AtomicU64,     // Total tokens processed (approx)
    pub embedding_messages_total: AtomicU64,   // Total messages embedded
    pub embedding_vectors_total: AtomicU64,    // Total vectors generated
    // VO-1: Pipeline throughput metrics
    pub embedding_batch_size: AtomicUsize,         // Configured batch size (gauge)
    pub embedding_concurrency: AtomicUsize,        // Configured concurrency (gauge)
    pub embedding_inflight_partitions: AtomicUsize, // Partitions currently embedding (gauge)
    // VO-2: Incremental HNSW metrics
    pub vector_pending_count: AtomicUsize,            // Vectors in pending tier (gauge)
    pub vector_built_count: AtomicUsize,              // Vectors in built HNSW tier (gauge)
    // VO-3: Vector memory metric
    pub vector_memory_bytes: AtomicUsize,             // Total vector memory (f32 + quantized)

    // ========== Embedding Cache Metrics (v2.4.1 SV-1) ==========
    pub embedding_cache_hits: AtomicU64,
    pub embedding_cache_misses: AtomicU64,
    pub embedding_cache_evictions: AtomicU64,
    pub embedding_cache_size: AtomicUsize,
    pub embedding_cache_memory_bytes: AtomicUsize,

    // ========== Query Orchestrator Metrics (v2.4.0 Phase 9) ==========
    pub query_requests_total: AtomicU64,       // Total /_query requests
    pub query_errors_total: AtomicU64,         // Total /_query errors
    pub query_latency_sum_ms: AtomicU64,       // Sum for latency histogram
    pub query_latency_count: AtomicU64,        // Count for latency average
    pub query_candidates_sum: AtomicU64,       // Sum of candidates per query
    pub query_candidates_count: AtomicU64,     // Count for candidates average
    pub query_planning_errors: AtomicU64,      // Planning errors
    pub query_execution_errors: AtomicU64,     // Execution errors

    // ========== HP-3.1: Hot Path Metrics ==========
    // Hot text index (in-memory Tantivy NRT search)
    pub hot_text_docs_added: AtomicU64,        // Total docs added
    pub hot_text_docs_evicted: AtomicU64,      // Total docs evicted via cold-flush
    pub hot_text_commits: AtomicU64,           // Commit timer ticks that made buffer visible
    pub hot_text_trims: AtomicU64,             // Capacity trims
    pub hot_text_purges: AtomicU64,            // Merges that reclaimed deleted docs
    pub hot_text_docs_evicted_unarchived: AtomicU64, // Evicted at the hard cap before an archive covered them
    pub hot_text_docs_skipped_full: AtomicU64, // Not indexed: the partition held its hard cap of records no archive covers yet
    pub search_unsearchable_offsets: AtomicU64,  // Acknowledged offsets neither hot nor archived (last coverage check)
    pub search_unsearchable_partitions: AtomicU64, // Partitions with any (last coverage check)
    pub log_segments_damaged: AtomicU64,       // Raw segments found empty or short after boot
    pub archives_damaged: AtomicU64,           // Archives failing their checksums, awaiting or unable to get a rebuild
    pub archives_repaired: AtomicU64,          // Damaged archives rebuilt from the raw tier
    pub archive_builds_hot: AtomicU64,         // Sealed segments archived by merging hot index segments
    pub archive_builds_wal: AtomicU64,         // ... indexed from the WAL although the hot index held the partition
    pub archive_merge_passes: AtomicU64,       // Archive merge passes completed
    pub archive_merge_last_pass_runs: AtomicU64, // Runs the last merge pass merged, lost, failed or deferred (0 = settled)
    pub columnar_merges: AtomicU64,            // Parquet merges committed (each replaced 2+ files of a partition by one)
    pub columnar_merge_files: AtomicU64,       // Parquet files merged away
    pub columnar_merge_bytes: AtomicU64,       // Bytes written by Parquet merges
    pub sql_result_cache_hits: AtomicU64,      // SQL aggregate partials served from the result cache
    pub sql_result_cache_misses: AtomicU64,    // SQL aggregate partials computed (then cached when admitted)
    pub sql_result_cache_bytes: AtomicU64,     // Memory held by the SQL result cache
    pub sql_hot_bytes: AtomicU64,              // Memory held by SQL hot rows
    pub sql_hot_held_back: AtomicU64,          // Refreshes that left the newest records out (hot buffer full)
    pub sql_hot_waiting: AtomicU64,            // Records the last such refresh left out
    pub sql_early_parquet_files: AtomicU64,    // Parquet files written early for the hot buffer
    pub sql_derived_file_rows: AtomicU64,      // Rows of Parquet files whose projected columns queries computed from the messages
    pub columnar_backfilled_files: AtomicU64,  // Parquet files rewritten with projected columns they lacked
    pub sql_remote_heads: AtomicU64,           // HEADs /_sql sent for Parquet objects the registry does not size
    pub sql_remote_reads: AtomicU64,           // Ranged GETs /_sql sent for Parquet objects
    pub sql_remote_read_bytes: AtomicU64,      // Bytes of those GETs
    pub sql_remote_cache_hits: AtomicU64,      // Ranges /_sql read from its read cache instead
    pub sql_remote_cache_bytes: AtomicU64,     // Memory held by that cache
    pub sql_result_cache_entries: AtomicU64,   // Entries in the SQL result cache
    pub search_result_cache_hits: AtomicU64,    // Per-archive (or archive-set) search counts/aggregations served from the result cache
    pub search_result_cache_misses: AtomicU64,  // ... computed because the cache did not hold them
    pub search_result_cache_bytes: AtomicU64,   // Memory held by the search result cache
    pub search_result_cache_entries: AtomicU64, // Entries in the search result cache
    pub search_remote_reads: AtomicU64,         // Ranged reads (GETs) of archives on a remote store
    pub search_remote_read_bytes: AtomicU64,    // Bytes of those reads
    pub search_remote_read_bytes_by_kind: std::sync::Mutex<Vec<(&'static str, u64)>>, // Those bytes by archive file kind
    pub search_range_cache_bytes: AtomicU64,    // Memory held by the block cache of ranged reads
    pub search_term_block_cache_bytes: AtomicU64, // Memory held by decoded term dictionary blocks
    pub local_window_bytes: AtomicU64, // Bytes of archived files kept on local disk by the local window
    pub search_throttle_ms: AtomicU64,          // Produce time spent waiting for search headroom (searchable.throttle.enabled)
    pub search_throttle_timeouts: AtomicU64,    // Throttled produce batches written after the longest wait
    pub produce_memory_wait_ms: AtomicU64,      // Produce time spent waiting for room in the produce-memory budget
    pub produce_memory_rejections: AtomicU64,   // Produce batches refused after the longest wait for memory
    pub offset_reserve_wait_ms: AtomicU64,      // Produce time spent waiting for an offset reserve to be stored
    pub offset_reserve_uploads: AtomicU64,      // Offset reserves stored in the object store
    pub offset_reserve_unprotected: AtomicU64,  // 1 while offsets are handed out beyond the stored reserve
    pub hot_text_searches: AtomicU64,          // Search calls
    pub hot_text_search_latency_us_sum: AtomicU64,
    pub hot_text_search_count: AtomicU64,
    // Hot vector index (brute-force + micro-batcher)
    pub hot_vector_enqueued: AtomicU64,        // Items accepted into the batcher
    pub hot_vector_dropped_overflow: AtomicU64,
    pub hot_vector_batches_flushed: AtomicU64,
    pub hot_vector_embedder_errors: AtomicU64,
    pub hot_vector_vectors_added: AtomicU64,   // Successfully indexed into hot HNSW
    pub hot_vector_evicted: AtomicU64,         // Evicted via cold-flush
    pub hot_vector_dropped_full: AtomicU64,    // Dropped at the hard cap before the vector index held them
    pub hot_vector_searches: AtomicU64,
    pub hot_vector_search_latency_us_sum: AtomicU64,
    pub hot_vector_search_count: AtomicU64,
    // Single-embed cache reuse (Follow-up A)
    pub hot_vector_cache_hits: AtomicU64,      // Cold pipeline reused hot-cached vector
    pub hot_vector_cache_misses: AtomicU64,    // Cold pipeline had to embed (miss)
    // Freshness: produce_timestamp → visible-in-hot-index (milliseconds, HP-3 Item 2)
    pub hot_text_visibility_lag_ms_sum: AtomicU64,
    pub hot_text_visibility_lag_count: AtomicU64,
    pub hot_vector_visibility_lag_ms_sum: AtomicU64,
    pub hot_vector_visibility_lag_count: AtomicU64,
}

impl Default for UnifiedMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl UnifiedMetrics {
    /// Create a new unified metrics collector
    pub fn new() -> Self {
        Self {
            // Controller
            controller_elections: AtomicU64::new(0),
            controller_election_failures: AtomicU64::new(0),
            controller_is_leader: AtomicU64::new(0),

            // Metadata
            metadata_topic_creates: AtomicU64::new(0),
            metadata_topic_gets: AtomicU64::new(0),
            metadata_topic_lists: AtomicU64::new(0),
            metadata_topic_deletes: AtomicU64::new(0),
            metadata_consumer_group_creates: AtomicU64::new(0),
            metadata_consumer_group_gets: AtomicU64::new(0),
            metadata_offset_commits: AtomicU64::new(0),
            metadata_offset_gets: AtomicU64::new(0),

            // Phase 3: Metadata Performance & Lease Metrics
            metadata_write_latency_sum_ms: AtomicU64::new(0),
            metadata_write_count: AtomicU64::new(0),
            metadata_read_latency_sum_ms: AtomicU64::new(0),
            metadata_read_count: AtomicU64::new(0),
            metadata_topic_creation_throughput: AtomicU64::new(0),
            metadata_lease_expirations: AtomicU64::new(0),
            metadata_replication_lag_ms: AtomicU64::new(0),

            // WalMetadataMetrics Migration
            metadata_segment_persists: AtomicU64::new(0),
            metadata_segment_gets: AtomicU64::new(0),
            metadata_segment_lists: AtomicU64::new(0),
            metadata_cache_hits: AtomicU64::new(0),
            metadata_cache_misses: AtomicU64::new(0),
            metadata_cache_size: AtomicUsize::new(0),
            metadata_cache_evictions: AtomicU64::new(0),
            metadata_not_found_errors: AtomicU64::new(0),
            metadata_total_segments: AtomicUsize::new(0),
            metadata_memory_usage_bytes: AtomicUsize::new(0),

            // Ingest/Produce
            messages_received_total: AtomicU64::new(0),
            messages_stored_total: AtomicU64::new(0),
            produce_requests_total: AtomicU64::new(0),
            produce_errors_total: AtomicU64::new(0),
            bytes_produced_total: AtomicU64::new(0),

            // Fetch/Consume
            fetch_requests_total: AtomicU64::new(0),
            fetch_errors_total: AtomicU64::new(0),
            bytes_fetched_total: AtomicU64::new(0),

            // WAL
            wal_writes_total: AtomicU64::new(0),
            wal_write_errors: AtomicU64::new(0),
            wal_bytes_written: AtomicU64::new(0),
            wal_fsync_total: AtomicU64::new(0),
            wal_segment_rotations: AtomicU64::new(0),
            wal_recovery_events: AtomicU64::new(0),
            wal_recovery_time_ms: AtomicU64::new(0),
            wal_batch_size_sum: AtomicU64::new(0),
            wal_batch_count: AtomicU64::new(0),

            // ProduceHandler Flush
            produce_flush_total: AtomicU64::new(0),
            produce_batches_flushed_sum: AtomicU64::new(0),
            produce_profile_active: AtomicU64::new(2), // Default: HighThroughput (v2.1.0)

            // Raft
            raft_leader_count: AtomicU64::new(0),
            raft_follower_count: AtomicU64::new(0),
            raft_election_count: AtomicU64::new(0),
            raft_election_failures: AtomicU64::new(0),
            raft_append_entries_sent: AtomicU64::new(0),
            raft_append_entries_received: AtomicU64::new(0),
            raft_heartbeat_timeouts: AtomicU64::new(0),
            raft_commit_index: AtomicU64::new(0),
            raft_last_applied: AtomicU64::new(0),

            // Search/Query
            search_queries_total: AtomicU64::new(0),
            search_query_errors: AtomicU64::new(0),
            aggregation_windows_active: AtomicU64::new(0),

            // Storage/Janitor
            segments_cleaned_total: AtomicU64::new(0),
            compaction_runs_total: AtomicU64::new(0),
            compaction_failures: AtomicU64::new(0),
            storage_usage_bytes: AtomicU64::new(0),
            topic_stored_bytes: std::sync::Mutex::new(Vec::new()),

            // Errors
            total_errors: AtomicU64::new(0),
            serialization_errors: AtomicU64::new(0),
            storage_errors: AtomicU64::new(0),
            network_errors: AtomicU64::new(0),

            // Performance
            total_operations: AtomicU64::new(0),
            avg_operation_time_ns: AtomicU64::new(0),
            max_operation_time_ns: AtomicU64::new(0),

            // State
            total_topics: AtomicUsize::new(0),
            total_partitions: AtomicUsize::new(0),
            total_consumer_groups: AtomicUsize::new(0),
            active_connections: AtomicUsize::new(0),

            // Embedding (v2.2.22)
            embedding_latency_sum_ms: AtomicU64::new(0),
            embedding_latency_count: AtomicU64::new(0),
            embedding_queue_depth: AtomicUsize::new(0),
            embedding_requests_total: AtomicU64::new(0),
            embedding_errors_total: AtomicU64::new(0),
            embedding_tokens_total: AtomicU64::new(0),
            embedding_messages_total: AtomicU64::new(0),
            embedding_vectors_total: AtomicU64::new(0),
            // VO-1: Pipeline throughput
            embedding_batch_size: AtomicUsize::new(256),
            embedding_concurrency: AtomicUsize::new(4),
            embedding_inflight_partitions: AtomicUsize::new(0),
            vector_pending_count: AtomicUsize::new(0),
            vector_built_count: AtomicUsize::new(0),
            vector_memory_bytes: AtomicUsize::new(0),

            // Embedding Cache (v2.4.1 SV-1)
            embedding_cache_hits: AtomicU64::new(0),
            embedding_cache_misses: AtomicU64::new(0),
            embedding_cache_evictions: AtomicU64::new(0),
            embedding_cache_size: AtomicUsize::new(0),
            embedding_cache_memory_bytes: AtomicUsize::new(0),

            // Query Orchestrator (v2.4.0)
            query_requests_total: AtomicU64::new(0),
            query_errors_total: AtomicU64::new(0),
            query_latency_sum_ms: AtomicU64::new(0),
            query_latency_count: AtomicU64::new(0),
            query_candidates_sum: AtomicU64::new(0),
            query_candidates_count: AtomicU64::new(0),
            query_planning_errors: AtomicU64::new(0),
            query_execution_errors: AtomicU64::new(0),
            // HP-3.1 hot path metrics
            hot_text_docs_added: AtomicU64::new(0),
            hot_text_docs_evicted: AtomicU64::new(0),
            hot_text_commits: AtomicU64::new(0),
            hot_text_trims: AtomicU64::new(0),
            hot_text_purges: AtomicU64::new(0),
            hot_text_docs_evicted_unarchived: AtomicU64::new(0),
            hot_text_docs_skipped_full: AtomicU64::new(0),
            search_unsearchable_offsets: AtomicU64::new(0),
            search_unsearchable_partitions: AtomicU64::new(0),
            log_segments_damaged: AtomicU64::new(0),
            archives_damaged: AtomicU64::new(0),
            archives_repaired: AtomicU64::new(0),
            archive_builds_hot: AtomicU64::new(0),
            archive_builds_wal: AtomicU64::new(0),
            archive_merge_passes: AtomicU64::new(0),
            archive_merge_last_pass_runs: AtomicU64::new(0),
            columnar_merges: AtomicU64::new(0),
            columnar_merge_files: AtomicU64::new(0),
            columnar_merge_bytes: AtomicU64::new(0),
            sql_result_cache_hits: AtomicU64::new(0),
            sql_result_cache_misses: AtomicU64::new(0),
            sql_result_cache_bytes: AtomicU64::new(0),
            sql_hot_bytes: AtomicU64::new(0),
            sql_hot_held_back: AtomicU64::new(0),
            sql_hot_waiting: AtomicU64::new(0),
            sql_early_parquet_files: AtomicU64::new(0),
            sql_derived_file_rows: AtomicU64::new(0),
            columnar_backfilled_files: AtomicU64::new(0),
            sql_remote_heads: AtomicU64::new(0),
            sql_remote_reads: AtomicU64::new(0),
            sql_remote_read_bytes: AtomicU64::new(0),
            sql_remote_cache_hits: AtomicU64::new(0),
            sql_remote_cache_bytes: AtomicU64::new(0),
            sql_result_cache_entries: AtomicU64::new(0),
            search_result_cache_hits: AtomicU64::new(0),
            search_result_cache_misses: AtomicU64::new(0),
            search_result_cache_bytes: AtomicU64::new(0),
            search_result_cache_entries: AtomicU64::new(0),
            search_remote_reads: AtomicU64::new(0),
            search_remote_read_bytes: AtomicU64::new(0),
            search_remote_read_bytes_by_kind: std::sync::Mutex::new(Vec::new()),
            search_range_cache_bytes: AtomicU64::new(0),
            search_term_block_cache_bytes: AtomicU64::new(0),
            local_window_bytes: AtomicU64::new(0),
            search_throttle_ms: AtomicU64::new(0),
            search_throttle_timeouts: AtomicU64::new(0),
            produce_memory_wait_ms: AtomicU64::new(0),
            produce_memory_rejections: AtomicU64::new(0),
            offset_reserve_wait_ms: AtomicU64::new(0),
            offset_reserve_uploads: AtomicU64::new(0),
            offset_reserve_unprotected: AtomicU64::new(0),
            hot_text_searches: AtomicU64::new(0),
            hot_text_search_latency_us_sum: AtomicU64::new(0),
            hot_text_search_count: AtomicU64::new(0),
            hot_vector_enqueued: AtomicU64::new(0),
            hot_vector_dropped_overflow: AtomicU64::new(0),
            hot_vector_batches_flushed: AtomicU64::new(0),
            hot_vector_embedder_errors: AtomicU64::new(0),
            hot_vector_vectors_added: AtomicU64::new(0),
            hot_vector_evicted: AtomicU64::new(0),
            hot_vector_dropped_full: AtomicU64::new(0),
            hot_vector_searches: AtomicU64::new(0),
            hot_vector_search_latency_us_sum: AtomicU64::new(0),
            hot_vector_search_count: AtomicU64::new(0),
            hot_vector_cache_hits: AtomicU64::new(0),
            hot_vector_cache_misses: AtomicU64::new(0),
            hot_text_visibility_lag_ms_sum: AtomicU64::new(0),
            hot_text_visibility_lag_count: AtomicU64::new(0),
            hot_vector_visibility_lag_ms_sum: AtomicU64::new(0),
            hot_vector_visibility_lag_count: AtomicU64::new(0),
        }
    }

    /// Format all metrics in Prometheus text format
    ///
    /// This is the main export function that generates Prometheus-compatible output
    /// from all atomic counters. This is lock-free and deadlock-proof.
    pub fn format_prometheus(&self) -> String {
        let mut output = String::with_capacity(16384); // Pre-allocate reasonable size

        // ========== Controller Metrics ==========
        output.push_str("# HELP chronik_controller_elections_total Total number of controller elections\n");
        output.push_str("# TYPE chronik_controller_elections_total counter\n");
        output.push_str(&format!("chronik_controller_elections_total{{result=\"success\"}} {}\n",
            self.controller_elections.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_controller_elections_total{{result=\"failure\"}} {}\n",
            self.controller_election_failures.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_controller_state Current controller state (1=leader, 0=follower)\n");
        output.push_str("# TYPE chronik_controller_state gauge\n");
        output.push_str(&format!("chronik_controller_state {}\n",
            self.controller_is_leader.load(Ordering::Relaxed)));

        // ========== Metadata Operations ==========
        output.push_str("# HELP chronik_metadata_operations_total Total metadata operations\n");
        output.push_str("# TYPE chronik_metadata_operations_total counter\n");
        output.push_str(&format!("chronik_metadata_operations_total{{operation=\"topic_create\"}} {}\n",
            self.metadata_topic_creates.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_operations_total{{operation=\"topic_get\"}} {}\n",
            self.metadata_topic_gets.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_operations_total{{operation=\"topic_list\"}} {}\n",
            self.metadata_topic_lists.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_operations_total{{operation=\"topic_delete\"}} {}\n",
            self.metadata_topic_deletes.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_operations_total{{operation=\"consumer_group_create\"}} {}\n",
            self.metadata_consumer_group_creates.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_operations_total{{operation=\"consumer_group_get\"}} {}\n",
            self.metadata_consumer_group_gets.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_operations_total{{operation=\"offset_commit\"}} {}\n",
            self.metadata_offset_commits.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_operations_total{{operation=\"offset_get\"}} {}\n",
            self.metadata_offset_gets.load(Ordering::Relaxed)));

        // ========== Phase 3: Metadata Performance & Lease Metrics ==========
        let write_count = self.metadata_write_count.load(Ordering::Relaxed);
        let write_sum = self.metadata_write_latency_sum_ms.load(Ordering::Relaxed);
        let write_avg = write_sum.checked_div(write_count).unwrap_or(0);

        output.push_str("# HELP chronik_metadata_write_latency_ms Metadata write latency in milliseconds\n");
        output.push_str("# TYPE chronik_metadata_write_latency_ms gauge\n");
        output.push_str(&format!("chronik_metadata_write_latency_ms{{type=\"average\"}} {}\n", write_avg));

        let read_count = self.metadata_read_count.load(Ordering::Relaxed);
        let read_sum = self.metadata_read_latency_sum_ms.load(Ordering::Relaxed);
        let read_avg = read_sum.checked_div(read_count).unwrap_or(0);

        output.push_str("# HELP chronik_metadata_read_latency_ms Metadata read latency in milliseconds\n");
        output.push_str("# TYPE chronik_metadata_read_latency_ms gauge\n");
        output.push_str(&format!("chronik_metadata_read_latency_ms{{type=\"average\"}} {}\n", read_avg));

        output.push_str("# HELP chronik_metadata_topic_creation_throughput Topics created per second\n");
        output.push_str("# TYPE chronik_metadata_topic_creation_throughput gauge\n");
        output.push_str(&format!("chronik_metadata_topic_creation_throughput {}\n",
            self.metadata_topic_creation_throughput.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_metadata_lease_expirations_total Lease expiration events\n");
        output.push_str("# TYPE chronik_metadata_lease_expirations_total counter\n");
        output.push_str(&format!("chronik_metadata_lease_expirations_total {}\n",
            self.metadata_lease_expirations.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_metadata_replication_lag_ms Metadata replication lag in milliseconds\n");
        output.push_str("# TYPE chronik_metadata_replication_lag_ms gauge\n");
        output.push_str(&format!("chronik_metadata_replication_lag_ms {}\n",
            self.metadata_replication_lag_ms.load(Ordering::Relaxed)));

        // ========== WalMetadataMetrics Migration: Segment Operations ==========
        output.push_str("# HELP chronik_metadata_segment_operations_total Metadata segment operations\n");
        output.push_str("# TYPE chronik_metadata_segment_operations_total counter\n");
        output.push_str(&format!("chronik_metadata_segment_operations_total{{operation=\"persist\"}} {}\n",
            self.metadata_segment_persists.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_segment_operations_total{{operation=\"get\"}} {}\n",
            self.metadata_segment_gets.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_segment_operations_total{{operation=\"list\"}} {}\n",
            self.metadata_segment_lists.load(Ordering::Relaxed)));

        // ========== WalMetadataMetrics Migration: Cache Operations ==========
        output.push_str("# HELP chronik_metadata_cache_operations_total Metadata cache operations\n");
        output.push_str("# TYPE chronik_metadata_cache_operations_total counter\n");
        output.push_str(&format!("chronik_metadata_cache_operations_total{{operation=\"hit\"}} {}\n",
            self.metadata_cache_hits.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_cache_operations_total{{operation=\"miss\"}} {}\n",
            self.metadata_cache_misses.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_metadata_cache_operations_total{{operation=\"eviction\"}} {}\n",
            self.metadata_cache_evictions.load(Ordering::Relaxed)));

        let cache_hits = self.metadata_cache_hits.load(Ordering::Relaxed);
        let cache_misses = self.metadata_cache_misses.load(Ordering::Relaxed);
        let cache_total = cache_hits + cache_misses;
        let cache_hit_rate = if cache_total > 0 {
            cache_hits as f64 / cache_total as f64
        } else {
            0.0
        };

        output.push_str("# HELP chronik_metadata_cache_hit_rate Metadata cache hit rate (0.0 to 1.0)\n");
        output.push_str("# TYPE chronik_metadata_cache_hit_rate gauge\n");
        output.push_str(&format!("chronik_metadata_cache_hit_rate {:.4}\n", cache_hit_rate));

        output.push_str("# HELP chronik_metadata_cache_size Metadata cache size\n");
        output.push_str("# TYPE chronik_metadata_cache_size gauge\n");
        output.push_str(&format!("chronik_metadata_cache_size {}\n",
            self.metadata_cache_size.load(Ordering::Relaxed)));

        // ========== WalMetadataMetrics Migration: Error Metrics ==========
        output.push_str("# HELP chronik_metadata_not_found_errors_total Metadata not-found errors\n");
        output.push_str("# TYPE chronik_metadata_not_found_errors_total counter\n");
        output.push_str(&format!("chronik_metadata_not_found_errors_total {}\n",
            self.metadata_not_found_errors.load(Ordering::Relaxed)));

        // ========== WalMetadataMetrics Migration: State Metrics ==========
        output.push_str("# HELP chronik_metadata_total_segments Total metadata segments\n");
        output.push_str("# TYPE chronik_metadata_total_segments gauge\n");
        output.push_str(&format!("chronik_metadata_total_segments {}\n",
            self.metadata_total_segments.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_metadata_memory_usage_bytes Metadata memory usage in bytes\n");
        output.push_str("# TYPE chronik_metadata_memory_usage_bytes gauge\n");
        output.push_str(&format!("chronik_metadata_memory_usage_bytes {}\n",
            self.metadata_memory_usage_bytes.load(Ordering::Relaxed)));

        // ========== Ingest/Produce Metrics ==========
        output.push_str("# HELP chronik_messages_received_total Total messages received\n");
        output.push_str("# TYPE chronik_messages_received_total counter\n");
        output.push_str(&format!("chronik_messages_received_total {}\n",
            self.messages_received_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_messages_stored_total Total messages stored\n");
        output.push_str("# TYPE chronik_messages_stored_total counter\n");
        output.push_str(&format!("chronik_messages_stored_total {}\n",
            self.messages_stored_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_produce_requests_total Total produce requests\n");
        output.push_str("# TYPE chronik_produce_requests_total counter\n");
        output.push_str(&format!("chronik_produce_requests_total{{result=\"success\"}} {}\n",
            self.produce_requests_total.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_produce_requests_total{{result=\"error\"}} {}\n",
            self.produce_errors_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_bytes_produced_total Total bytes produced\n");
        output.push_str("# TYPE chronik_bytes_produced_total counter\n");
        output.push_str(&format!("chronik_bytes_produced_total {}\n",
            self.bytes_produced_total.load(Ordering::Relaxed)));

        // ========== Fetch/Consume Metrics ==========
        output.push_str("# HELP chronik_fetch_requests_total Total fetch requests\n");
        output.push_str("# TYPE chronik_fetch_requests_total counter\n");
        output.push_str(&format!("chronik_fetch_requests_total{{result=\"success\"}} {}\n",
            self.fetch_requests_total.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_fetch_requests_total{{result=\"error\"}} {}\n",
            self.fetch_errors_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_bytes_fetched_total Total bytes fetched\n");
        output.push_str("# TYPE chronik_bytes_fetched_total counter\n");
        output.push_str(&format!("chronik_bytes_fetched_total {}\n",
            self.bytes_fetched_total.load(Ordering::Relaxed)));

        // ========== WAL Metrics ==========
        output.push_str("# HELP chronik_wal_writes_total Total WAL write operations\n");
        output.push_str("# TYPE chronik_wal_writes_total counter\n");
        output.push_str(&format!("chronik_wal_writes_total{{result=\"success\"}} {}\n",
            self.wal_writes_total.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_wal_writes_total{{result=\"error\"}} {}\n",
            self.wal_write_errors.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_wal_bytes_written_total Total bytes written to WAL\n");
        output.push_str("# TYPE chronik_wal_bytes_written_total counter\n");
        output.push_str(&format!("chronik_wal_bytes_written_total {}\n",
            self.wal_bytes_written.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_wal_fsync_total Total WAL fsync operations\n");
        output.push_str("# TYPE chronik_wal_fsync_total counter\n");
        output.push_str(&format!("chronik_wal_fsync_total {}\n",
            self.wal_fsync_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_wal_segment_rotations_total Total WAL segment rotations\n");
        output.push_str("# TYPE chronik_wal_segment_rotations_total counter\n");
        output.push_str(&format!("chronik_wal_segment_rotations_total {}\n",
            self.wal_segment_rotations.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_wal_recovery_events_total Total events recovered during WAL recovery\n");
        output.push_str("# TYPE chronik_wal_recovery_events_total counter\n");
        output.push_str(&format!("chronik_wal_recovery_events_total {}\n",
            self.wal_recovery_events.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_wal_recovery_time_ms WAL recovery time in milliseconds\n");
        output.push_str("# TYPE chronik_wal_recovery_time_ms gauge\n");
        output.push_str(&format!("chronik_wal_recovery_time_ms {}\n",
            self.wal_recovery_time_ms.load(Ordering::Relaxed)));

        // ========== WAL Batch Size Histogram ==========
        let wal_batch_count = self.wal_batch_count.load(Ordering::Relaxed);
        let avg_batch_size = self.wal_batch_size_sum.load(Ordering::Relaxed).checked_div(wal_batch_count).unwrap_or(0);
        output.push_str("# HELP chronik_wal_batch_size_avg Average WAL batch size (messages per fsync)\n");
        output.push_str("# TYPE chronik_wal_batch_size_avg gauge\n");
        output.push_str(&format!("chronik_wal_batch_size_avg {}\n", avg_batch_size));

        output.push_str("# HELP chronik_wal_batch_count_total Total number of WAL batches processed\n");
        output.push_str("# TYPE chronik_wal_batch_count_total counter\n");
        output.push_str(&format!("chronik_wal_batch_count_total {}\n", wal_batch_count));

        // ========== ProduceHandler Flush Metrics ==========
        output.push_str("# HELP chronik_produce_flush_total Total number of produce flushes\n");
        output.push_str("# TYPE chronik_produce_flush_total counter\n");
        output.push_str(&format!("chronik_produce_flush_total {}\n",
            self.produce_flush_total.load(Ordering::Relaxed)));

        let produce_flush_count = self.produce_flush_total.load(Ordering::Relaxed);
        let avg_batches_per_flush = self.produce_batches_flushed_sum.load(Ordering::Relaxed).checked_div(produce_flush_count).unwrap_or(0);
        output.push_str("# HELP chronik_produce_batches_per_flush_avg Average batches per flush\n");
        output.push_str("# TYPE chronik_produce_batches_per_flush_avg gauge\n");
        output.push_str(&format!("chronik_produce_batches_per_flush_avg {}\n", avg_batches_per_flush));

        let profile = self.produce_profile_active.load(Ordering::Relaxed);
        output.push_str("# HELP chronik_produce_profile_active Current active ProduceFlushProfile (0=Low, 1=Balanced, 2=High, 3=Extreme)\n");
        output.push_str("# TYPE chronik_produce_profile_active gauge\n");
        output.push_str(&format!("chronik_produce_profile_active {}\n", profile));

        // ========== Raft Metrics ==========
        output.push_str("# HELP chronik_raft_leader_count Number of partitions where this node is leader\n");
        output.push_str("# TYPE chronik_raft_leader_count gauge\n");
        output.push_str(&format!("chronik_raft_leader_count {}\n",
            self.raft_leader_count.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_raft_follower_count Number of partitions where this node is follower\n");
        output.push_str("# TYPE chronik_raft_follower_count gauge\n");
        output.push_str(&format!("chronik_raft_follower_count {}\n",
            self.raft_follower_count.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_raft_election_count_total Total Raft elections\n");
        output.push_str("# TYPE chronik_raft_election_count_total counter\n");
        output.push_str(&format!("chronik_raft_election_count_total{{result=\"success\"}} {}\n",
            self.raft_election_count.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_raft_election_count_total{{result=\"failure\"}} {}\n",
            self.raft_election_failures.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_raft_append_entries_total Total Raft AppendEntries messages\n");
        output.push_str("# TYPE chronik_raft_append_entries_total counter\n");
        output.push_str(&format!("chronik_raft_append_entries_total{{direction=\"sent\"}} {}\n",
            self.raft_append_entries_sent.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_raft_append_entries_total{{direction=\"received\"}} {}\n",
            self.raft_append_entries_received.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_raft_heartbeat_timeouts_total Total Raft heartbeat timeouts\n");
        output.push_str("# TYPE chronik_raft_heartbeat_timeouts_total counter\n");
        output.push_str(&format!("chronik_raft_heartbeat_timeouts_total {}\n",
            self.raft_heartbeat_timeouts.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_raft_commit_index Current Raft commit index\n");
        output.push_str("# TYPE chronik_raft_commit_index gauge\n");
        output.push_str(&format!("chronik_raft_commit_index {}\n",
            self.raft_commit_index.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_raft_last_applied Current Raft last applied index\n");
        output.push_str("# TYPE chronik_raft_last_applied gauge\n");
        output.push_str(&format!("chronik_raft_last_applied {}\n",
            self.raft_last_applied.load(Ordering::Relaxed)));

        // ========== Search/Query Metrics ==========
        output.push_str("# HELP chronik_search_queries_total Total search queries\n");
        output.push_str("# TYPE chronik_search_queries_total counter\n");
        output.push_str(&format!("chronik_search_queries_total{{result=\"success\"}} {}\n",
            self.search_queries_total.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_search_queries_total{{result=\"error\"}} {}\n",
            self.search_query_errors.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_aggregation_windows_active Active aggregation windows\n");
        output.push_str("# TYPE chronik_aggregation_windows_active gauge\n");
        output.push_str(&format!("chronik_aggregation_windows_active {}\n",
            self.aggregation_windows_active.load(Ordering::Relaxed)));

        // ========== Storage/Janitor Metrics ==========
        output.push_str("# HELP chronik_segments_cleaned_total Total segments cleaned\n");
        output.push_str("# TYPE chronik_segments_cleaned_total counter\n");
        output.push_str(&format!("chronik_segments_cleaned_total {}\n",
            self.segments_cleaned_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_compaction_runs_total Total compaction runs\n");
        output.push_str("# TYPE chronik_compaction_runs_total counter\n");
        output.push_str(&format!("chronik_compaction_runs_total{{result=\"success\"}} {}\n",
            self.compaction_runs_total.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_compaction_runs_total{{result=\"failure\"}} {}\n",
            self.compaction_failures.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_storage_usage_bytes Bytes this node stores for its topics: WAL, raw segments, Parquet and search archives\n");
        output.push_str("# TYPE chronik_storage_usage_bytes gauge\n");
        output.push_str(&format!("chronik_storage_usage_bytes {}\n",
            self.storage_usage_bytes.load(Ordering::Relaxed)));
        let by_topic = self.topic_stored_bytes.lock().map(|v| v.clone()).unwrap_or_default();
        if !by_topic.is_empty() {
            output.push_str("# HELP chronik_topic_stored_bytes Bytes this node stores for a topic, by layer (wal, segments, parquet, index)\n");
            output.push_str("# TYPE chronik_topic_stored_bytes gauge\n");
            for (topic, layer, n) in by_topic {
                let topic = topic.replace('\\', "\\\\").replace('"', "\\\"");
                output.push_str(&format!("chronik_topic_stored_bytes{{topic=\"{}\",layer=\"{}\"}} {}\n", topic, layer, n));
            }
        }

        // ========== Error Metrics ==========
        output.push_str("# HELP chronik_errors_total Total errors by type\n");
        output.push_str("# TYPE chronik_errors_total counter\n");
        output.push_str(&format!("chronik_errors_total{{type=\"total\"}} {}\n",
            self.total_errors.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_errors_total{{type=\"serialization\"}} {}\n",
            self.serialization_errors.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_errors_total{{type=\"storage\"}} {}\n",
            self.storage_errors.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_errors_total{{type=\"network\"}} {}\n",
            self.network_errors.load(Ordering::Relaxed)));

        // ========== Performance Metrics ==========
        output.push_str("# HELP chronik_operations_total Total operations performed\n");
        output.push_str("# TYPE chronik_operations_total counter\n");
        output.push_str(&format!("chronik_operations_total {}\n",
            self.total_operations.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_operation_duration_ns Operation duration in nanoseconds\n");
        output.push_str("# TYPE chronik_operation_duration_ns gauge\n");
        output.push_str(&format!("chronik_operation_duration_ns{{type=\"average\"}} {}\n",
            self.avg_operation_time_ns.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_operation_duration_ns{{type=\"max\"}} {}\n",
            self.max_operation_time_ns.load(Ordering::Relaxed)));

        // ========== State Metrics ==========
        output.push_str("# HELP chronik_state_count Current count of entities\n");
        output.push_str("# TYPE chronik_state_count gauge\n");
        output.push_str(&format!("chronik_state_count{{type=\"topics\"}} {}\n",
            self.total_topics.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_state_count{{type=\"partitions\"}} {}\n",
            self.total_partitions.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_state_count{{type=\"consumer_groups\"}} {}\n",
            self.total_consumer_groups.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_state_count{{type=\"active_connections\"}} {}\n",
            self.active_connections.load(Ordering::Relaxed)));

        // ========== Embedding Metrics (v2.2.22) ==========
        let emb_count = self.embedding_latency_count.load(Ordering::Relaxed);
        let emb_sum = self.embedding_latency_sum_ms.load(Ordering::Relaxed);
        let emb_avg = emb_sum.checked_div(emb_count).unwrap_or(0);

        output.push_str("# HELP chronik_embedding_latency_ms Embedding API latency in milliseconds\n");
        output.push_str("# TYPE chronik_embedding_latency_ms gauge\n");
        output.push_str(&format!("chronik_embedding_latency_ms{{type=\"average\"}} {}\n", emb_avg));

        output.push_str("# HELP chronik_embedding_queue_depth Current embedding queue depth\n");
        output.push_str("# TYPE chronik_embedding_queue_depth gauge\n");
        output.push_str(&format!("chronik_embedding_queue_depth {}\n",
            self.embedding_queue_depth.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_embedding_requests_total Total embedding API requests\n");
        output.push_str("# TYPE chronik_embedding_requests_total counter\n");
        output.push_str(&format!("chronik_embedding_requests_total{{result=\"success\"}} {}\n",
            self.embedding_requests_total.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_embedding_requests_total{{result=\"error\"}} {}\n",
            self.embedding_errors_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_embedding_tokens_total Total tokens processed for embeddings\n");
        output.push_str("# TYPE chronik_embedding_tokens_total counter\n");
        output.push_str(&format!("chronik_embedding_tokens_total {}\n",
            self.embedding_tokens_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_embedding_messages_total Total messages embedded\n");
        output.push_str("# TYPE chronik_embedding_messages_total counter\n");
        output.push_str(&format!("chronik_embedding_messages_total {}\n",
            self.embedding_messages_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_embedding_vectors_total Total vectors generated\n");
        output.push_str("# TYPE chronik_embedding_vectors_total counter\n");
        output.push_str(&format!("chronik_embedding_vectors_total {}\n",
            self.embedding_vectors_total.load(Ordering::Relaxed)));

        // VO-1: Pipeline throughput gauges
        output.push_str("# HELP chronik_embedding_batch_size Configured embedding batch size\n");
        output.push_str("# TYPE chronik_embedding_batch_size gauge\n");
        output.push_str(&format!("chronik_embedding_batch_size {}\n",
            self.embedding_batch_size.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_embedding_concurrency Configured embedding concurrency\n");
        output.push_str("# TYPE chronik_embedding_concurrency gauge\n");
        output.push_str(&format!("chronik_embedding_concurrency {}\n",
            self.embedding_concurrency.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_embedding_inflight_partitions Partitions currently running vector embedding\n");
        output.push_str("# TYPE chronik_embedding_inflight_partitions gauge\n");
        output.push_str(&format!("chronik_embedding_inflight_partitions {}\n",
            self.embedding_inflight_partitions.load(Ordering::Relaxed)));

        // VO-2: Incremental HNSW metrics
        output.push_str("# HELP chronik_vector_pending_count Vectors in pending tier (not yet in HNSW)\n");
        output.push_str("# TYPE chronik_vector_pending_count gauge\n");
        output.push_str(&format!("chronik_vector_pending_count {}\n",
            self.vector_pending_count.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_vector_built_count Vectors in built HNSW tier\n");
        output.push_str("# TYPE chronik_vector_built_count gauge\n");
        output.push_str(&format!("chronik_vector_built_count {}\n",
            self.vector_built_count.load(Ordering::Relaxed)));

        // VO-3: Vector memory metric
        output.push_str("# HELP chronik_vector_memory_bytes Total vector memory usage in bytes\n");
        output.push_str("# TYPE chronik_vector_memory_bytes gauge\n");
        output.push_str(&format!("chronik_vector_memory_bytes {}\n",
            self.vector_memory_bytes.load(Ordering::Relaxed)));

        // ========== Embedding Cache Metrics (v2.4.1 SV-1) ==========
        let cache_hits = self.embedding_cache_hits.load(Ordering::Relaxed);
        let cache_misses = self.embedding_cache_misses.load(Ordering::Relaxed);
        let cache_total = cache_hits + cache_misses;
        let cache_hit_rate = if cache_total > 0 {
            cache_hits as f64 / cache_total as f64
        } else {
            0.0
        };

        output.push_str("# HELP chronik_embedding_cache_operations_total Embedding cache operations\n");
        output.push_str("# TYPE chronik_embedding_cache_operations_total counter\n");
        output.push_str(&format!("chronik_embedding_cache_operations_total{{operation=\"hit\"}} {}\n", cache_hits));
        output.push_str(&format!("chronik_embedding_cache_operations_total{{operation=\"miss\"}} {}\n", cache_misses));
        output.push_str(&format!("chronik_embedding_cache_operations_total{{operation=\"eviction\"}} {}\n",
            self.embedding_cache_evictions.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_embedding_cache_hit_rate Embedding cache hit rate (0.0 to 1.0)\n");
        output.push_str("# TYPE chronik_embedding_cache_hit_rate gauge\n");
        output.push_str(&format!("chronik_embedding_cache_hit_rate {:.4}\n", cache_hit_rate));

        output.push_str("# HELP chronik_embedding_cache_size Current number of cached embeddings\n");
        output.push_str("# TYPE chronik_embedding_cache_size gauge\n");
        output.push_str(&format!("chronik_embedding_cache_size {}\n",
            self.embedding_cache_size.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_embedding_cache_memory_bytes Estimated embedding cache memory usage\n");
        output.push_str("# TYPE chronik_embedding_cache_memory_bytes gauge\n");
        output.push_str(&format!("chronik_embedding_cache_memory_bytes {}\n",
            self.embedding_cache_memory_bytes.load(Ordering::Relaxed)));

        // ========== Query Orchestrator Metrics (v2.4.0 Phase 9) ==========
        output.push_str("# HELP chronik_query_requests_total Total unified query requests\n");
        output.push_str("# TYPE chronik_query_requests_total counter\n");
        output.push_str(&format!("chronik_query_requests_total {}\n",
            self.query_requests_total.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_query_errors_total Total unified query errors\n");
        output.push_str("# TYPE chronik_query_errors_total counter\n");
        output.push_str(&format!("chronik_query_errors_total{{type=\"planning\"}} {}\n",
            self.query_planning_errors.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_query_errors_total{{type=\"execution\"}} {}\n",
            self.query_execution_errors.load(Ordering::Relaxed)));

        let q_count = self.query_latency_count.load(Ordering::Relaxed);
        let q_sum = self.query_latency_sum_ms.load(Ordering::Relaxed);
        let q_avg = q_sum.checked_div(q_count).unwrap_or(0);

        output.push_str("# HELP chronik_query_latency_ms Query latency in milliseconds\n");
        output.push_str("# TYPE chronik_query_latency_ms gauge\n");
        output.push_str(&format!("chronik_query_latency_ms{{stat=\"avg\"}} {}\n", q_avg));
        output.push_str(&format!("chronik_query_latency_ms{{stat=\"count\"}} {}\n", q_count));
        output.push_str(&format!("chronik_query_latency_ms{{stat=\"sum\"}} {}\n", q_sum));

        let c_count = self.query_candidates_count.load(Ordering::Relaxed);
        let c_sum = self.query_candidates_sum.load(Ordering::Relaxed);
        let c_avg = c_sum.checked_div(c_count).unwrap_or(0);

        output.push_str("# HELP chronik_query_candidates_total Candidates collected per query\n");
        output.push_str("# TYPE chronik_query_candidates_total gauge\n");
        output.push_str(&format!("chronik_query_candidates_total{{stat=\"avg\"}} {}\n", c_avg));
        output.push_str(&format!("chronik_query_candidates_total{{stat=\"count\"}} {}\n", c_count));
        output.push_str(&format!("chronik_query_candidates_total{{stat=\"sum\"}} {}\n", c_sum));

        // ========== HP-3.1: Hot Path Metrics ==========
        output.push_str("# HELP chronik_hot_text_docs_total Hot text index docs added / evicted\n");
        output.push_str("# TYPE chronik_hot_text_docs_total counter\n");
        output.push_str(&format!("chronik_hot_text_docs_total{{op=\"added\"}} {}\n",
            self.hot_text_docs_added.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_hot_text_docs_total{{op=\"evicted\"}} {}\n",
            self.hot_text_docs_evicted.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_hot_text_docs_total{{op=\"evicted_unarchived\"}} {}\n",
            self.hot_text_docs_evicted_unarchived.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_hot_text_docs_total{{op=\"skipped_full\"}} {}\n",
            self.hot_text_docs_skipped_full.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_search_unsearchable_offsets Acknowledged offsets of led searchable partitions that neither the hot index nor an archive covers (coverage check; should be 0)\n");
        output.push_str("# TYPE chronik_search_unsearchable_offsets gauge\n");
        output.push_str(&format!("chronik_search_unsearchable_offsets {}\n", self.search_unsearchable_offsets.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_search_unsearchable_partitions Partitions with unsearchable offsets (coverage check)\n");
        output.push_str("# TYPE chronik_search_unsearchable_partitions gauge\n");
        output.push_str(&format!("chronik_search_unsearchable_partitions {}\n", self.search_unsearchable_partitions.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_log_segments_damaged Files of the log found empty or short after boot: this node cannot serve their records\n");
        output.push_str("# TYPE chronik_log_segments_damaged gauge\n");
        output.push_str(&format!("chronik_log_segments_damaged {}\n", self.log_segments_damaged.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_archives_damaged Archives failing their checksums, awaiting or unable to get a rebuild\n");
        output.push_str("# TYPE chronik_archives_damaged gauge\n");
        output.push_str(&format!("chronik_archives_damaged {}\n", self.archives_damaged.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_archives_repaired_total Damaged archives rebuilt from the raw tier\n");
        output.push_str("# TYPE chronik_archives_repaired_total counter\n");
        output.push_str(&format!("chronik_archives_repaired_total {}\n", self.archives_repaired.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_archive_builds_total Archives of sealed segments of partitions the hot index holds, by what they were built from (hot: its segments merged; wal: indexed from the WAL)\n");
        output.push_str("# TYPE chronik_archive_builds_total counter\n");
        output.push_str(&format!("chronik_archive_builds_total{{source=\"hot\"}} {}\n", self.archive_builds_hot.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_archive_builds_total{{source=\"wal\"}} {}\n", self.archive_builds_wal.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_archive_merge_passes_total Archive merge passes completed\n");
        output.push_str("# TYPE chronik_archive_merge_passes_total counter\n");
        output.push_str(&format!("chronik_archive_merge_passes_total {}\n", self.archive_merge_passes.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_archive_merge_last_pass_runs Runs the last merge pass merged, lost to a race, failed or deferred; 0 = it found nothing to merge\n");
        output.push_str("# TYPE chronik_archive_merge_last_pass_runs gauge\n");
        output.push_str(&format!("chronik_archive_merge_last_pass_runs {}\n", self.archive_merge_last_pass_runs.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_columnar_merges_total Parquet merges committed (each replaced two or more files of a partition by one)\n");
        output.push_str("# TYPE chronik_columnar_merges_total counter\n");
        output.push_str(&format!("chronik_columnar_merges_total {}\n", self.columnar_merges.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_columnar_merge_files_total Parquet files merged away\n");
        output.push_str("# TYPE chronik_columnar_merge_files_total counter\n");
        output.push_str(&format!("chronik_columnar_merge_files_total {}\n", self.columnar_merge_files.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_columnar_merge_bytes_total Bytes written by Parquet merges\n");
        output.push_str("# TYPE chronik_columnar_merge_bytes_total counter\n");
        output.push_str(&format!("chronik_columnar_merge_bytes_total {}\n", self.columnar_merge_bytes.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_sql_result_cache_hits_total SQL aggregate partials (per Parquet segment or segment set) served from the result cache\n");
        output.push_str("# TYPE chronik_sql_result_cache_hits_total counter\n");
        output.push_str(&format!("chronik_sql_result_cache_hits_total {}\n", self.sql_result_cache_hits.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_sql_result_cache_misses_total SQL aggregate partials computed because the result cache did not hold them\n");
        output.push_str("# TYPE chronik_sql_result_cache_misses_total counter\n");
        output.push_str(&format!("chronik_sql_result_cache_misses_total {}\n", self.sql_result_cache_misses.load(Ordering::Relaxed)));
        for (name, kind, help, value) in [
            ("chronik_sql_hot_bytes", "gauge", "Memory held by records /_sql serves before they are in Parquet", &self.sql_hot_bytes),
            ("chronik_sql_hot_held_back_total", "counter", "Refreshes that left a partition's newest records out of /_sql because the hot buffer was full", &self.sql_hot_held_back),
            ("chronik_sql_hot_waiting_records", "gauge", "Records the last such refresh left out", &self.sql_hot_waiting),
            ("chronik_sql_early_parquet_files_total", "counter", "Parquet files written ahead of the indexer to make room in the hot buffer", &self.sql_early_parquet_files),
            ("chronik_sql_derived_file_rows_total", "counter", "Rows of Parquet files for which /_sql computed a projected column from the message (the file was written before the column was declared)", &self.sql_derived_file_rows),
            ("chronik_columnar_backfilled_files_total", "counter", "Parquet files rewritten with the projected columns they lacked", &self.columnar_backfilled_files),
            ("chronik_sql_remote_heads_total", "counter", "HEAD requests /_sql sent to the object store for Parquet objects whose size the metadata store does not hold", &self.sql_remote_heads),
            ("chronik_sql_remote_reads_total", "counter", "Ranged GETs /_sql sent to the object store for Parquet objects", &self.sql_remote_reads),
            ("chronik_sql_remote_read_bytes_total", "counter", "Bytes of the ranged GETs /_sql sent to the object store", &self.sql_remote_read_bytes),
            ("chronik_sql_remote_cache_hits_total", "counter", "Ranges of Parquet objects /_sql read from its read cache instead of the object store", &self.sql_remote_cache_hits),
            ("chronik_sql_remote_cache_bytes", "gauge", "Memory held by the ranges of Parquet objects /_sql keeps (CHRONIK_SQL_REMOTE_CACHE_BYTES)", &self.sql_remote_cache_bytes),
        ] {
            output.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {}\n", value.load(Ordering::Relaxed)));
        }
        output.push_str("# HELP chronik_sql_result_cache_bytes Memory held by the SQL result cache\n");
        output.push_str("# TYPE chronik_sql_result_cache_bytes gauge\n");
        output.push_str(&format!("chronik_sql_result_cache_bytes {}\n", self.sql_result_cache_bytes.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_sql_result_cache_entries Entries in the SQL result cache\n");
        output.push_str("# TYPE chronik_sql_result_cache_entries gauge\n");
        output.push_str(&format!("chronik_sql_result_cache_entries {}\n", self.sql_result_cache_entries.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_search_result_cache_hits_total Search counts and aggregations of an archive (or a set of archives) served from the result cache\n");
        output.push_str("# TYPE chronik_search_result_cache_hits_total counter\n");
        output.push_str(&format!("chronik_search_result_cache_hits_total {}\n", self.search_result_cache_hits.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_search_result_cache_misses_total Search counts and aggregations of an archive (or a set of archives) the result cache did not hold\n");
        output.push_str("# TYPE chronik_search_result_cache_misses_total counter\n");
        output.push_str(&format!("chronik_search_result_cache_misses_total {}\n", self.search_result_cache_misses.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_search_result_cache_bytes Memory held by the search result cache\n");
        output.push_str("# TYPE chronik_search_result_cache_bytes gauge\n");
        output.push_str(&format!("chronik_search_result_cache_bytes {}\n", self.search_result_cache_bytes.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_search_result_cache_entries Entries in the search result cache\n");
        output.push_str("# TYPE chronik_search_result_cache_entries gauge\n");
        output.push_str(&format!("chronik_search_result_cache_entries {}\n", self.search_result_cache_entries.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_search_remote_reads_total Ranged reads (GETs) of archives on a remote store, hotcache tails included\n");
        output.push_str("# TYPE chronik_search_remote_reads_total counter\n");
        output.push_str(&format!("chronik_search_remote_reads_total {}\n", self.search_remote_reads.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_search_remote_read_bytes_total Bytes of ranged reads of archives on a remote store\n");
        output.push_str("# TYPE chronik_search_remote_read_bytes_total counter\n");
        output.push_str(&format!("chronik_search_remote_read_bytes_total {}\n", self.search_remote_read_bytes.load(Ordering::Relaxed)));
        let by_kind = self.search_remote_read_bytes_by_kind.lock().map(|v| v.clone()).unwrap_or_default();
        if !by_kind.is_empty() {
            output.push_str("# HELP chronik_search_remote_read_file_bytes_total Bytes of ranged archive reads by the kind of file they fell in (Tantivy extension; other = tar headers)\n");
            output.push_str("# TYPE chronik_search_remote_read_file_bytes_total counter\n");
            for (kind, n) in by_kind {
                output.push_str(&format!("chronik_search_remote_read_file_bytes_total{{kind=\"{}\"}} {}\n", kind, n));
            }
        }
        output.push_str("# HELP chronik_search_range_cache_bytes Memory held by the block cache of ranged archive reads\n");
        output.push_str("# TYPE chronik_search_range_cache_bytes gauge\n");
        output.push_str(&format!("chronik_search_range_cache_bytes {}\n", self.search_range_cache_bytes.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_search_term_block_cache_bytes Memory held by decoded term dictionary blocks\n");
        output.push_str("# TYPE chronik_search_term_block_cache_bytes gauge\n");
        output.push_str(&format!("chronik_search_term_block_cache_bytes {}\n", self.search_term_block_cache_bytes.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_local_window_bytes Bytes of archived files this node keeps on local disk as well as in the object store (local.retention.*)\n");
        output.push_str("# TYPE chronik_local_window_bytes gauge\n");
        output.push_str(&format!("chronik_local_window_bytes {}\n", self.local_window_bytes.load(Ordering::Relaxed)));
        self.render_memory(&mut output);
        output.push_str("# HELP chronik_produce_search_throttle_ms_total Produce time spent waiting for search headroom (searchable.throttle.enabled)\n");
        output.push_str("# TYPE chronik_produce_search_throttle_ms_total counter\n");
        output.push_str(&format!("chronik_produce_search_throttle_ms_total {}\n", self.search_throttle_ms.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_produce_search_throttle_timeouts_total Throttled produce batches written after the longest wait, still over the limit\n");
        output.push_str("# TYPE chronik_produce_search_throttle_timeouts_total counter\n");
        output.push_str(&format!("chronik_produce_search_throttle_timeouts_total {}\n", self.search_throttle_timeouts.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_produce_memory_wait_ms_total Produce time spent waiting for room in the produce-memory budget (buffer_memory)\n");
        output.push_str("# TYPE chronik_produce_memory_wait_ms_total counter\n");
        output.push_str(&format!("chronik_produce_memory_wait_ms_total {}\n", self.produce_memory_wait_ms.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_produce_memory_rejections_total Produce batches refused after the longest wait for room in the produce-memory budget\n");
        output.push_str("# TYPE chronik_produce_memory_rejections_total counter\n");
        output.push_str(&format!("chronik_produce_memory_rejections_total {}\n", self.produce_memory_rejections.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_offset_reserve_wait_ms_total Produce time spent waiting for an offset reserve to be stored in the object store\n");
        output.push_str("# TYPE chronik_offset_reserve_wait_ms_total counter\n");
        output.push_str(&format!("chronik_offset_reserve_wait_ms_total {}\n", self.offset_reserve_wait_ms.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_offset_reserve_uploads_total Offset reserves stored in the object store\n");
        output.push_str("# TYPE chronik_offset_reserve_uploads_total counter\n");
        output.push_str(&format!("chronik_offset_reserve_uploads_total {}\n", self.offset_reserve_uploads.load(Ordering::Relaxed)));
        output.push_str("# HELP chronik_offset_reserve_unprotected 1 while offsets are handed out beyond the reserve stored in the object store (it could not be written)\n");
        output.push_str("# TYPE chronik_offset_reserve_unprotected gauge\n");
        output.push_str(&format!("chronik_offset_reserve_unprotected {}\n", self.offset_reserve_unprotected.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_hot_text_events_total Hot text index lifecycle events\n");
        output.push_str("# TYPE chronik_hot_text_events_total counter\n");
        output.push_str(&format!("chronik_hot_text_events_total{{event=\"commit\"}} {}\n",
            self.hot_text_commits.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_hot_text_events_total{{event=\"trim\"}} {}\n",
            self.hot_text_trims.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_hot_text_events_total{{event=\"purge\"}} {}\n",
            self.hot_text_purges.load(Ordering::Relaxed)));

        let ht_count = self.hot_text_search_count.load(Ordering::Relaxed);
        let ht_sum = self.hot_text_search_latency_us_sum.load(Ordering::Relaxed);
        let ht_avg = ht_sum.checked_div(ht_count).unwrap_or(0);
        output.push_str("# HELP chronik_hot_text_search_latency_us Hot text search latency in microseconds\n");
        output.push_str("# TYPE chronik_hot_text_search_latency_us gauge\n");
        output.push_str(&format!("chronik_hot_text_search_latency_us{{stat=\"avg\"}} {}\n", ht_avg));
        output.push_str(&format!("chronik_hot_text_search_latency_us{{stat=\"count\"}} {}\n", ht_count));
        output.push_str(&format!("chronik_hot_text_search_latency_us{{stat=\"sum\"}} {}\n", ht_sum));
        output.push_str("# HELP chronik_hot_text_searches_total Hot text searches executed\n");
        output.push_str("# TYPE chronik_hot_text_searches_total counter\n");
        output.push_str(&format!("chronik_hot_text_searches_total {}\n",
            self.hot_text_searches.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_hot_vector_queue_total Hot vector batcher queue events\n");
        output.push_str("# TYPE chronik_hot_vector_queue_total counter\n");
        output.push_str(&format!("chronik_hot_vector_queue_total{{op=\"enqueued\"}} {}\n",
            self.hot_vector_enqueued.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_hot_vector_queue_total{{op=\"dropped\"}} {}\n",
            self.hot_vector_dropped_overflow.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_hot_vector_batches_total Hot vector batcher flush results\n");
        output.push_str("# TYPE chronik_hot_vector_batches_total counter\n");
        output.push_str(&format!("chronik_hot_vector_batches_total{{result=\"success\"}} {}\n",
            self.hot_vector_batches_flushed.load(Ordering::Relaxed)
                .saturating_sub(self.hot_vector_embedder_errors.load(Ordering::Relaxed))));
        output.push_str(&format!("chronik_hot_vector_batches_total{{result=\"error\"}} {}\n",
            self.hot_vector_embedder_errors.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_hot_vector_vectors_total Hot vector index mutation counts\n");
        output.push_str("# TYPE chronik_hot_vector_vectors_total counter\n");
        output.push_str(&format!("chronik_hot_vector_vectors_total{{op=\"added\"}} {}\n",
            self.hot_vector_vectors_added.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_hot_vector_vectors_total{{op=\"evicted\"}} {}\n",
            self.hot_vector_evicted.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_hot_vector_vectors_total{{op=\"dropped_full\"}} {}\n",
            self.hot_vector_dropped_full.load(Ordering::Relaxed)));

        let hv_count = self.hot_vector_search_count.load(Ordering::Relaxed);
        let hv_sum = self.hot_vector_search_latency_us_sum.load(Ordering::Relaxed);
        let hv_avg = hv_sum.checked_div(hv_count).unwrap_or(0);
        output.push_str("# HELP chronik_hot_vector_search_latency_us Hot vector search latency in microseconds\n");
        output.push_str("# TYPE chronik_hot_vector_search_latency_us gauge\n");
        output.push_str(&format!("chronik_hot_vector_search_latency_us{{stat=\"avg\"}} {}\n", hv_avg));
        output.push_str(&format!("chronik_hot_vector_search_latency_us{{stat=\"count\"}} {}\n", hv_count));
        output.push_str(&format!("chronik_hot_vector_search_latency_us{{stat=\"sum\"}} {}\n", hv_sum));
        output.push_str("# HELP chronik_hot_vector_searches_total Hot vector searches executed\n");
        output.push_str("# TYPE chronik_hot_vector_searches_total counter\n");
        output.push_str(&format!("chronik_hot_vector_searches_total {}\n",
            self.hot_vector_searches.load(Ordering::Relaxed)));

        output.push_str("# HELP chronik_hot_vector_cache_total Cold pipeline single-embed reuse (HP-2 follow-up A)\n");
        output.push_str("# TYPE chronik_hot_vector_cache_total counter\n");
        output.push_str(&format!("chronik_hot_vector_cache_total{{result=\"hit\"}} {}\n",
            self.hot_vector_cache_hits.load(Ordering::Relaxed)));
        output.push_str(&format!("chronik_hot_vector_cache_total{{result=\"miss\"}} {}\n",
            self.hot_vector_cache_misses.load(Ordering::Relaxed)));

        // HP-3 Item 2: freshness histograms (produce → visible-in-hot-index).
        let ht_fresh_count = self.hot_text_visibility_lag_count.load(Ordering::Relaxed);
        let ht_fresh_sum = self.hot_text_visibility_lag_ms_sum.load(Ordering::Relaxed);
        let ht_fresh_avg = ht_fresh_sum.checked_div(ht_fresh_count).unwrap_or(0);
        output.push_str("# HELP chronik_hot_text_visibility_lag_ms Freshness: produce timestamp → visible in hot text index (ms)\n");
        output.push_str("# TYPE chronik_hot_text_visibility_lag_ms gauge\n");
        output.push_str(&format!("chronik_hot_text_visibility_lag_ms{{stat=\"avg\"}} {}\n", ht_fresh_avg));
        output.push_str(&format!("chronik_hot_text_visibility_lag_ms{{stat=\"count\"}} {}\n", ht_fresh_count));
        output.push_str(&format!("chronik_hot_text_visibility_lag_ms{{stat=\"sum\"}} {}\n", ht_fresh_sum));

        let hv_fresh_count = self.hot_vector_visibility_lag_count.load(Ordering::Relaxed);
        let hv_fresh_sum = self.hot_vector_visibility_lag_ms_sum.load(Ordering::Relaxed);
        let hv_fresh_avg = hv_fresh_sum.checked_div(hv_fresh_count).unwrap_or(0);
        output.push_str("# HELP chronik_hot_vector_visibility_lag_ms Freshness: produce timestamp → visible in hot vector index (ms)\n");
        output.push_str("# TYPE chronik_hot_vector_visibility_lag_ms gauge\n");
        output.push_str(&format!("chronik_hot_vector_visibility_lag_ms{{stat=\"avg\"}} {}\n", hv_fresh_avg));
        output.push_str(&format!("chronik_hot_vector_visibility_lag_ms{{stat=\"count\"}} {}\n", hv_fresh_count));
        output.push_str(&format!("chronik_hot_vector_visibility_lag_ms{{stat=\"sum\"}} {}\n", hv_fresh_sum));

        output
    }
}

/// Helper struct for easy metric recording from other modules
pub struct MetricsRecorder;

impl MetricsRecorder {
    /// Record a controller election
    pub fn record_election(success: bool) {
        let metrics = global_metrics();
        if success {
            metrics.controller_elections.fetch_add(1, Ordering::Relaxed);
        } else {
            metrics.controller_election_failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Set controller state
    pub fn set_controller_state(is_leader: bool) {
        global_metrics().controller_is_leader.store(if is_leader { 1 } else { 0 }, Ordering::Relaxed);
    }

    /// Record a produce request
    pub fn record_produce(success: bool, bytes: u64, message_count: u64) {
        let metrics = global_metrics();
        if success {
            metrics.produce_requests_total.fetch_add(1, Ordering::Relaxed);
            metrics.messages_received_total.fetch_add(message_count, Ordering::Relaxed);
            metrics.messages_stored_total.fetch_add(message_count, Ordering::Relaxed);
            metrics.bytes_produced_total.fetch_add(bytes, Ordering::Relaxed);
        } else {
            metrics.produce_errors_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record a fetch request
    pub fn record_fetch(success: bool, bytes: u64) {
        let metrics = global_metrics();
        if success {
            metrics.fetch_requests_total.fetch_add(1, Ordering::Relaxed);
            metrics.bytes_fetched_total.fetch_add(bytes, Ordering::Relaxed);
        } else {
            metrics.fetch_errors_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record a WAL write
    pub fn record_wal_write(success: bool, bytes: u64) {
        let metrics = global_metrics();
        if success {
            metrics.wal_writes_total.fetch_add(1, Ordering::Relaxed);
            metrics.wal_bytes_written.fetch_add(bytes, Ordering::Relaxed);
        } else {
            metrics.wal_write_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record a WAL fsync
    pub fn record_wal_fsync() {
        global_metrics().wal_fsync_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a WAL segment rotation
    pub fn record_wal_rotation() {
        global_metrics().wal_segment_rotations.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a Raft election
    pub fn record_raft_election(success: bool) {
        let metrics = global_metrics();
        if success {
            metrics.raft_election_count.fetch_add(1, Ordering::Relaxed);
        } else {
            metrics.raft_election_failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Update Raft leader/follower counts
    pub fn set_raft_counts(leaders: u64, followers: u64) {
        let metrics = global_metrics();
        metrics.raft_leader_count.store(leaders, Ordering::Relaxed);
        metrics.raft_follower_count.store(followers, Ordering::Relaxed);
    }

    /// Record a search query
    pub fn record_search_query(success: bool) {
        let metrics = global_metrics();
        if success {
            metrics.search_queries_total.fetch_add(1, Ordering::Relaxed);
        } else {
            metrics.search_query_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Update state counts
    pub fn update_state_counts(topics: usize, partitions: usize, groups: usize, connections: usize) {
        let metrics = global_metrics();
        metrics.total_topics.store(topics, Ordering::Relaxed);
        metrics.total_partitions.store(partitions, Ordering::Relaxed);
        metrics.total_consumer_groups.store(groups, Ordering::Relaxed);
        metrics.active_connections.store(connections, Ordering::Relaxed);
    }

    /// Record a ProduceHandler flush
    /// Call this each time ProduceHandler flushes batches to the WAL
    pub fn record_produce_flush(batches_count: u64) {
        let metrics = global_metrics();
        metrics.produce_flush_total.fetch_add(1, Ordering::Relaxed);
        metrics.produce_batches_flushed_sum.fetch_add(batches_count, Ordering::Relaxed);
    }

    /// Set the active ProduceFlushProfile
    /// Call this once during startup or profile change
    /// profile_id: 0=LowLatency, 1=Balanced, 2=HighThroughput, 3=Extreme
    pub fn set_produce_profile(profile_id: u64) {
        global_metrics().produce_profile_active.store(profile_id, Ordering::Relaxed);
    }

    /// Record a WAL batch commit
    /// Call this each time GroupCommitWal commits a batch
    pub fn record_wal_batch(batch_size: u64) {
        let metrics = global_metrics();
        metrics.wal_batch_size_sum.fetch_add(batch_size, Ordering::Relaxed);
        metrics.wal_batch_count.fetch_add(1, Ordering::Relaxed);
    }

    // ========== Phase 3: Metadata Performance & Lease Metrics ==========

    /// Record metadata write latency (Phase 2 WAL writes)
    pub fn record_metadata_write_latency(duration: std::time::Duration) {
        let ms = duration.as_millis() as u64;
        let metrics = global_metrics();
        metrics.metadata_write_latency_sum_ms.fetch_add(ms, Ordering::Relaxed);
        metrics.metadata_write_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Record metadata read latency (Phase 1 forwarding or Phase 3 local read)
    pub fn record_metadata_read_latency(duration: std::time::Duration) {
        let ms = duration.as_millis() as u64;
        let metrics = global_metrics();
        metrics.metadata_read_latency_sum_ms.fetch_add(ms, Ordering::Relaxed);
        metrics.metadata_read_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Record lease expiration event
    pub fn record_lease_expiration() {
        let metrics = global_metrics();
        metrics.metadata_lease_expirations.fetch_add(1, Ordering::Relaxed);
    }

    /// Update topic creation throughput (called periodically, e.g., every second)
    pub fn update_topic_creation_throughput(topics_per_sec: u64) {
        let metrics = global_metrics();
        metrics.metadata_topic_creation_throughput.store(topics_per_sec, Ordering::Relaxed);
    }

    /// Update metadata replication lag (called by followers)
    pub fn update_metadata_replication_lag(lag_ms: u64) {
        let metrics = global_metrics();
        metrics.metadata_replication_lag_ms.store(lag_ms, Ordering::Relaxed);
    }

    // ========== WalMetadataMetrics Migration ==========

    /// Record segment operation
    pub fn record_segment_operation(operation: &str) {
        let metrics = global_metrics();
        match operation {
            "persist" => metrics.metadata_segment_persists.fetch_add(1, Ordering::Relaxed),
            "get" => metrics.metadata_segment_gets.fetch_add(1, Ordering::Relaxed),
            "list" => metrics.metadata_segment_lists.fetch_add(1, Ordering::Relaxed),
            _ => return,
        };
    }

    /// Record cache operation
    pub fn record_cache_operation(operation: &str) {
        let metrics = global_metrics();
        match operation {
            "hit" => metrics.metadata_cache_hits.fetch_add(1, Ordering::Relaxed),
            "miss" => metrics.metadata_cache_misses.fetch_add(1, Ordering::Relaxed),
            "eviction" => metrics.metadata_cache_evictions.fetch_add(1, Ordering::Relaxed),
            _ => return,
        };
    }

    /// Update cache size
    pub fn update_cache_size(size: usize) {
        let metrics = global_metrics();
        metrics.metadata_cache_size.store(size, Ordering::Relaxed);
    }

    /// Record not-found error
    pub fn record_not_found_error() {
        let metrics = global_metrics();
        metrics.metadata_not_found_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Update metadata state counts
    pub fn update_metadata_state(segments: usize, memory_bytes: usize) {
        let metrics = global_metrics();
        metrics.metadata_total_segments.store(segments, Ordering::Relaxed);
        metrics.metadata_memory_usage_bytes.store(memory_bytes, Ordering::Relaxed);
    }

    // ========== Embedding Metrics (v2.2.22) ==========

    /// Record embedding API request latency
    /// Call this after each embedding API call completes
    pub fn record_embedding_latency(duration: std::time::Duration) {
        let ms = duration.as_millis() as u64;
        let metrics = global_metrics();
        metrics.embedding_latency_sum_ms.fetch_add(ms, Ordering::Relaxed);
        metrics.embedding_latency_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Update embedding queue depth (current number of pending requests)
    /// Call this when enqueueing or completing embedding requests
    pub fn update_embedding_queue_depth(depth: usize) {
        global_metrics().embedding_queue_depth.store(depth, Ordering::Relaxed);
    }

    /// Increment embedding queue depth by 1
    pub fn increment_embedding_queue() {
        global_metrics().embedding_queue_depth.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement embedding queue depth by 1
    pub fn decrement_embedding_queue() {
        let metrics = global_metrics();
        // Use saturating subtraction to avoid underflow
        let current = metrics.embedding_queue_depth.load(Ordering::Relaxed);
        if current > 0 {
            metrics.embedding_queue_depth.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Record embedding request result
    /// Call this after each embedding request completes
    /// - success: whether the request succeeded
    /// - messages: number of messages that were embedded
    /// - vectors: number of vectors generated
    /// - tokens: approximate number of tokens processed
    pub fn record_embedding_request(success: bool, messages: u64, vectors: u64, tokens: u64) {
        let metrics = global_metrics();
        if success {
            metrics.embedding_requests_total.fetch_add(1, Ordering::Relaxed);
            metrics.embedding_messages_total.fetch_add(messages, Ordering::Relaxed);
            metrics.embedding_vectors_total.fetch_add(vectors, Ordering::Relaxed);
            metrics.embedding_tokens_total.fetch_add(tokens, Ordering::Relaxed);
        } else {
            metrics.embedding_errors_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record embedding error without request context
    pub fn record_embedding_error() {
        global_metrics().embedding_errors_total.fetch_add(1, Ordering::Relaxed);
    }

    /// VO-1: Update embedding pipeline configuration gauges
    pub fn update_embedding_pipeline_config(batch_size: usize, concurrency: usize) {
        let metrics = global_metrics();
        metrics.embedding_batch_size.store(batch_size, Ordering::Relaxed);
        metrics.embedding_concurrency.store(concurrency, Ordering::Relaxed);
    }

    /// VO-1: Track in-flight partition embedding count
    pub fn increment_embedding_partitions() {
        global_metrics().embedding_inflight_partitions.fetch_add(1, Ordering::Relaxed);
    }

    /// VO-1: Track in-flight partition embedding count
    pub fn decrement_embedding_partitions() {
        let metrics = global_metrics();
        let current = metrics.embedding_inflight_partitions.load(Ordering::Relaxed);
        if current > 0 {
            metrics.embedding_inflight_partitions.fetch_sub(1, Ordering::Relaxed);
        }
    }

    // ========== VO-2: Incremental HNSW Metrics ==========

    /// Update vector index tier counts (called after add_vectors or build)
    pub fn update_vector_index_counts(pending: usize, built: usize) {
        let metrics = global_metrics();
        metrics.vector_pending_count.store(pending, Ordering::Relaxed);
        metrics.vector_built_count.store(built, Ordering::Relaxed);
    }

    // ========== VO-3: Vector Memory Metrics ==========

    /// Update total vector memory usage across all partitions.
    pub fn update_vector_memory_bytes(bytes: usize) {
        let metrics = global_metrics();
        metrics.vector_memory_bytes.store(bytes, Ordering::Relaxed);
    }

    // ========== Embedding Cache Metrics (v2.4.1 SV-1) ==========

    /// Record an embedding cache hit or miss.
    /// Call with "hit", "miss", or "eviction".
    pub fn record_embedding_cache_operation(operation: &str) {
        let metrics = global_metrics();
        match operation {
            "hit" => { metrics.embedding_cache_hits.fetch_add(1, Ordering::Relaxed); }
            "miss" => { metrics.embedding_cache_misses.fetch_add(1, Ordering::Relaxed); }
            "eviction" => { metrics.embedding_cache_evictions.fetch_add(1, Ordering::Relaxed); }
            _ => {}
        }
    }

    /// Update current embedding cache size and memory usage.
    pub fn update_embedding_cache_size(size: usize, memory_bytes: usize) {
        let metrics = global_metrics();
        metrics.embedding_cache_size.store(size, Ordering::Relaxed);
        metrics.embedding_cache_memory_bytes.store(memory_bytes, Ordering::Relaxed);
    }

    // ========== Query Orchestrator Metrics (v2.4.0 Phase 9) ==========

    /// Record a /_query request
    pub fn record_query_request() {
        global_metrics().query_requests_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a /_query error
    pub fn record_query_error(error_type: &str) {
        let metrics = global_metrics();
        metrics.query_errors_total.fetch_add(1, Ordering::Relaxed);
        match error_type {
            "planning" => metrics.query_planning_errors.fetch_add(1, Ordering::Relaxed),
            "execution" => metrics.query_execution_errors.fetch_add(1, Ordering::Relaxed),
            _ => metrics.query_errors_total.fetch_add(0, Ordering::Relaxed), // no-op, already counted
        };
    }

    /// Record query latency
    pub fn record_query_latency(duration: std::time::Duration) {
        let ms = duration.as_millis() as u64;
        let metrics = global_metrics();
        metrics.query_latency_sum_ms.fetch_add(ms, Ordering::Relaxed);
        metrics.query_latency_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Record total candidates collected in a query
    pub fn record_query_candidates(count: u64) {
        let metrics = global_metrics();
        metrics.query_candidates_sum.fetch_add(count, Ordering::Relaxed);
        metrics.query_candidates_count.fetch_add(1, Ordering::Relaxed);
    }

    // ========== HP-3.1: Hot Path Metrics ==========

    pub fn record_hot_text_add(docs: u64) {
        global_metrics().hot_text_docs_added.fetch_add(docs, Ordering::Relaxed);
    }
    pub fn record_hot_text_evict(docs: u64) {
        global_metrics().hot_text_docs_evicted.fetch_add(docs, Ordering::Relaxed);
    }
    pub fn record_hot_text_commit() {
        global_metrics().hot_text_commits.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_hot_text_trim(docs: u64) {
        let m = global_metrics();
        m.hot_text_trims.fetch_add(1, Ordering::Relaxed);
        m.hot_text_docs_evicted.fetch_add(docs, Ordering::Relaxed);
    }
    pub fn record_hot_text_purge() {
        global_metrics().hot_text_purges.fetch_add(1, Ordering::Relaxed);
    }
    /// Records the hot text index dropped before an archive covered them: they
    /// answer no search until the archive catches up. Non-zero means the hard
    /// cap is too low for the ingest rate or the indexer is far behind.
    pub fn record_hot_text_evicted_unarchived(docs: u64) {
        global_metrics().hot_text_docs_evicted_unarchived.fetch_add(docs, Ordering::Relaxed);
    }
    pub fn record_hot_text_skipped_full(docs: u64) {
        global_metrics().hot_text_docs_skipped_full.fetch_add(docs, Ordering::Relaxed);
    }
    /// The last coverage check: unsearchable offsets and the partitions holding them.
    pub fn set_search_unsearchable(offsets: u64, partitions: u64) {
        let m = global_metrics();
        m.search_unsearchable_offsets.store(offsets, Ordering::Relaxed);
        m.search_unsearchable_partitions.store(partitions, Ordering::Relaxed);
    }
    /// The last storage stats pass: the node's total stored bytes and each
    /// topic's by layer.
    pub fn set_storage_usage(total: u64, by_topic: Vec<(String, &'static str, u64)>) {
        let m = global_metrics();
        m.storage_usage_bytes.store(total, Ordering::Relaxed);
        if let Ok(mut v) = m.topic_stored_bytes.lock() {
            *v = by_topic;
        }
    }
    pub fn set_log_segments_damaged(n: u64) {
        global_metrics().log_segments_damaged.store(n, Ordering::Relaxed);
    }
    pub fn set_archives_damaged(n: u64) {
        global_metrics().archives_damaged.store(n, Ordering::Relaxed);
    }
    /// A merge pass ended having merged, lost, failed or deferred `runs` runs.
    pub fn record_archive_merge_pass(runs: u64) {
        let m = global_metrics();
        m.archive_merge_last_pass_runs.store(runs, Ordering::Relaxed);
        m.archive_merge_passes.fetch_add(1, Ordering::Relaxed);
    }
    /// `merges` Parquet merges replaced `files` files by files of `bytes` bytes.
    pub fn record_columnar_merge(merges: u64, files: u64, bytes: u64) {
        let m = global_metrics();
        m.columnar_merges.fetch_add(merges, Ordering::Relaxed);
        m.columnar_merge_files.fetch_add(files, Ordering::Relaxed);
        m.columnar_merge_bytes.fetch_add(bytes, Ordering::Relaxed);
    }
    pub fn record_archive_repaired() {
        global_metrics().archives_repaired.fetch_add(1, Ordering::Relaxed);
    }
    /// A sealed segment of a partition the hot index holds was archived from
    /// its segments (`from_hot`) or from the WAL.
    pub fn record_archive_build(from_hot: bool) {
        let m = global_metrics();
        if from_hot { &m.archive_builds_hot } else { &m.archive_builds_wal }.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_sql_result_cache(hits: u64, misses: u64) {
        let m = global_metrics();
        m.sql_result_cache_hits.fetch_add(hits, Ordering::Relaxed);
        m.sql_result_cache_misses.fetch_add(misses, Ordering::Relaxed);
    }
    pub fn set_sql_hot_bytes(bytes: u64) {
        global_metrics().sql_hot_bytes.store(bytes, Ordering::Relaxed);
    }
    pub fn record_sql_hot_held_back(waiting: u64) {
        let m = global_metrics();
        m.sql_hot_held_back.fetch_add(1, Ordering::Relaxed);
        m.sql_hot_waiting.store(waiting, Ordering::Relaxed);
    }
    pub fn record_sql_early_parquet_file() {
        global_metrics().sql_early_parquet_files.fetch_add(1, Ordering::Relaxed);
    }
    /// A query computed projected columns from the messages of `rows` rows of
    /// a Parquet file that lacks them.
    pub fn record_sql_derived_file_rows(rows: u64) {
        global_metrics().sql_derived_file_rows.fetch_add(rows, Ordering::Relaxed);
    }
    /// `/_sql` asked the object store for a Parquet object's size.
    pub fn record_sql_remote_head() {
        global_metrics().sql_remote_heads.fetch_add(1, Ordering::Relaxed);
    }
    /// `/_sql` read `bytes` of a Parquet object from the object store.
    pub fn record_sql_remote_read(bytes: u64) {
        global_metrics().sql_remote_reads.fetch_add(1, Ordering::Relaxed);
        global_metrics().sql_remote_read_bytes.fetch_add(bytes, Ordering::Relaxed);
    }
    /// `/_sql` read `ranges` ranges of Parquet objects from its read cache.
    pub fn record_sql_remote_cache_hits(ranges: u64) {
        global_metrics().sql_remote_cache_hits.fetch_add(ranges, Ordering::Relaxed);
    }
    pub fn set_sql_remote_cache_bytes(bytes: u64) {
        global_metrics().sql_remote_cache_bytes.store(bytes, Ordering::Relaxed);
    }
    /// `files` Parquet files were rewritten with projected columns they lacked.
    pub fn record_columnar_backfill(files: u64) {
        global_metrics().columnar_backfilled_files.fetch_add(files, Ordering::Relaxed);
    }
    pub fn set_sql_result_cache_size(entries: u64, bytes: u64) {
        let m = global_metrics();
        m.sql_result_cache_entries.store(entries, Ordering::Relaxed);
        m.sql_result_cache_bytes.store(bytes, Ordering::Relaxed);
    }
    pub fn record_search_result_cache(hit: bool) {
        let m = global_metrics();
        match hit {
            true => m.search_result_cache_hits.fetch_add(1, Ordering::Relaxed),
            false => m.search_result_cache_misses.fetch_add(1, Ordering::Relaxed),
        };
    }
    pub fn set_search_remote_reads(reads: u64, bytes: u64, cache_bytes: u64) {
        let m = global_metrics();
        m.search_remote_reads.store(reads, Ordering::Relaxed);
        m.search_remote_read_bytes.store(bytes, Ordering::Relaxed);
        m.search_range_cache_bytes.store(cache_bytes, Ordering::Relaxed);
    }
    pub fn set_search_remote_read_bytes_by_kind(by_kind: Vec<(&'static str, u64)>) {
        if let Ok(mut v) = global_metrics().search_remote_read_bytes_by_kind.lock() {
            *v = by_kind;
        }
    }
    pub fn set_local_window_bytes(bytes: u64) {
        global_metrics().local_window_bytes.store(bytes, Ordering::Relaxed);
    }
    pub fn set_search_term_block_cache_bytes(bytes: u64) {
        global_metrics().search_term_block_cache_bytes.store(bytes, Ordering::Relaxed);
    }
    pub fn set_search_result_cache_size(entries: u64, bytes: u64) {
        let m = global_metrics();
        m.search_result_cache_entries.store(entries, Ordering::Relaxed);
        m.search_result_cache_bytes.store(bytes, Ordering::Relaxed);
    }
    pub fn record_search_throttle(waited_ms: u64, timed_out: bool) {
        let m = global_metrics();
        m.search_throttle_ms.fetch_add(waited_ms, Ordering::Relaxed);
        if timed_out {
            m.search_throttle_timeouts.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn record_produce_memory_wait(waited_ms: u64, refused: bool) {
        let m = global_metrics();
        m.produce_memory_wait_ms.fetch_add(waited_ms, Ordering::Relaxed);
        if refused {
            m.produce_memory_rejections.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn record_offset_reserve_wait(waited_ms: u64) {
        global_metrics().offset_reserve_wait_ms.fetch_add(waited_ms, Ordering::Relaxed);
    }
    pub fn record_offset_reserve_upload() {
        global_metrics().offset_reserve_uploads.fetch_add(1, Ordering::Relaxed);
    }
    pub fn set_offset_reserve_unprotected(unprotected: bool) {
        global_metrics().offset_reserve_unprotected.store(unprotected as u64, Ordering::Relaxed);
    }
    pub fn record_hot_text_search(duration: std::time::Duration) {
        let us = duration.as_micros() as u64;
        let m = global_metrics();
        m.hot_text_searches.fetch_add(1, Ordering::Relaxed);
        m.hot_text_search_latency_us_sum.fetch_add(us, Ordering::Relaxed);
        m.hot_text_search_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_hot_vector_enqueue(dropped: bool) {
        let m = global_metrics();
        if dropped {
            m.hot_vector_dropped_overflow.fetch_add(1, Ordering::Relaxed);
        } else {
            m.hot_vector_enqueued.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn record_hot_vector_flush(success: bool, vectors_added: u64) {
        let m = global_metrics();
        m.hot_vector_batches_flushed.fetch_add(1, Ordering::Relaxed);
        if success {
            m.hot_vector_vectors_added.fetch_add(vectors_added, Ordering::Relaxed);
        } else {
            m.hot_vector_embedder_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn record_hot_vector_evict(vectors: u64) {
        global_metrics().hot_vector_evicted.fetch_add(vectors, Ordering::Relaxed);
    }
    /// Vectors dropped at the hot index's hard cap that the vector index
    /// did not hold yet: unsearchable until the indexer embeds them.
    pub fn record_hot_vector_dropped_full(vectors: u64) {
        global_metrics().hot_vector_dropped_full.fetch_add(vectors, Ordering::Relaxed);
    }
    pub fn record_hot_vector_search(duration: std::time::Duration) {
        let us = duration.as_micros() as u64;
        let m = global_metrics();
        m.hot_vector_searches.fetch_add(1, Ordering::Relaxed);
        m.hot_vector_search_latency_us_sum.fetch_add(us, Ordering::Relaxed);
        m.hot_vector_search_count.fetch_add(1, Ordering::Relaxed);
    }
    /// HP-2 follow-up A: cold pipeline reused a hot-cached vector.
    pub fn record_hot_vector_cache_hit() {
        global_metrics().hot_vector_cache_hits.fetch_add(1, Ordering::Relaxed);
    }
    /// HP-2 follow-up A: cold pipeline had to embed (cache miss).
    pub fn record_hot_vector_cache_miss() {
        global_metrics().hot_vector_cache_misses.fetch_add(1, Ordering::Relaxed);
    }

    /// HP-3 Item 2: record a hot-text freshness sample.
    /// `lag_ms` = (wall clock at visibility) − (record produce timestamp).
    pub fn record_hot_text_visibility_lag(lag_ms: u64) {
        let m = global_metrics();
        m.hot_text_visibility_lag_ms_sum.fetch_add(lag_ms, Ordering::Relaxed);
        m.hot_text_visibility_lag_count.fetch_add(1, Ordering::Relaxed);
    }

    /// HP-3 Item 2: record a hot-vector freshness sample.
    pub fn record_hot_vector_visibility_lag(lag_ms: u64) {
        let m = global_metrics();
        m.hot_vector_visibility_lag_ms_sum.fetch_add(lag_ms, Ordering::Relaxed);
        m.hot_vector_visibility_lag_count.fetch_add(1, Ordering::Relaxed);
    }
}

impl UnifiedMetrics {
    /// `chronik_memory_bytes{part}`: what the heap holds and who holds it.
    /// `heap` is every byte allocated and not freed; `allocator` what the
    /// allocator holds from the system, and `freed_not_returned` the
    /// difference (pages kept for reuse). Each other part is a holder's own
    /// count; `other` is the heap no holder accounts for (requests and queries
    /// running, decoded segments, connection buffers, everything else).
    fn render_memory(&self, output: &mut String) {
        use crate::heap;
        let heap_bytes = heap::live_bytes();
        if heap_bytes == 0 {
            // Not counted in this process (no counting allocator installed).
            return;
        }
        output.push_str("# HELP chronik_memory_bytes Heap memory of this process, by holder\n");
        output.push_str("# TYPE chronik_memory_bytes gauge\n");
        let mut line = |part: &str, bytes: u64| {
            output.push_str(&format!("chronik_memory_bytes{{part=\"{}\"}} {}\n", part, bytes));
        };
        line("heap", heap_bytes);
        if let Some(held) = heap::allocator_held_bytes() {
            line("allocator", held);
            line("freed_not_returned", held.saturating_sub(heap_bytes));
        }
        let mut known = 0u64;
        for part in heap::Part::ALL {
            let b = heap::part_bytes(part);
            known += b;
            line(part.name(), b);
        }
        for (name, b) in [
            ("sql_hot_buffer", self.sql_hot_bytes.load(Ordering::Relaxed)),
            ("sql_result_cache", self.sql_result_cache_bytes.load(Ordering::Relaxed)),
            ("sql_remote_cache", self.sql_remote_cache_bytes.load(Ordering::Relaxed)),
            ("search_result_cache", self.search_result_cache_bytes.load(Ordering::Relaxed)),
            ("search_range_cache", self.search_range_cache_bytes.load(Ordering::Relaxed)),
            ("search_term_block_cache", self.search_term_block_cache_bytes.load(Ordering::Relaxed)),
        ] {
            known += b;
            line(name, b);
        }
        line("other", heap_bytes.saturating_sub(known));
    }
}
