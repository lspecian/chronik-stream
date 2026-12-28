//! Metadata store abstraction for Chronik Stream.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;
use uuid::Uuid;

/// Metadata store errors
#[derive(Error, Debug)]
pub enum MetadataError {
    #[error("Item not found: {0}")]
    NotFound(String),
    
    #[error("Item already exists: {0}")]
    AlreadyExists(String),
    
    #[error("Storage error: {0}")]
    StorageError(String),
    
    #[error("Serialization error: {0}")]
    SerializationError(String),
}

pub type Result<T> = std::result::Result<T, MetadataError>;

/// Topic configuration
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopicConfig {
    pub partition_count: u32,
    pub replication_factor: u32,
    pub retention_ms: Option<i64>,
    pub segment_bytes: i64,
    pub config: HashMap<String, String>,
}

impl Default for TopicConfig {
    fn default() -> Self {
        Self {
            partition_count: 3,  // Changed from 1 to 3 for proper consumer group distribution
            replication_factor: 1,
            retention_ms: Some(7 * 24 * 60 * 60 * 1000), // 7 days
            segment_bytes: 1024 * 1024 * 1024, // 1GB
            config: HashMap::new(),
        }
    }
}

/// Kafka's topic configs that can be set here. Most change nothing (the log
/// has no index files to size, no message format to convert): a Kafka client
/// or tool that sets them must not fail for it. `retention.ms`,
/// `retention.bytes`, `segment.bytes`, `cleanup.policy` and
/// `min.insync.replicas` are acted on.
const KAFKA_TOPIC_CONFIGS: &[&str] = &[
    "cleanup.policy",
    "compression.type",
    "compression.gzip.level",
    "compression.lz4.level",
    "compression.zstd.level",
    "delete.retention.ms",
    "file.delete.delay.ms",
    "flush.messages",
    "flush.ms",
    "follower.replication.throttled.replicas",
    "index.interval.bytes",
    "leader.replication.throttled.replicas",
    "max.compaction.lag.ms",
    "max.message.bytes",
    "message.downconversion.enable",
    "message.format.version",
    "message.timestamp.after.max.ms",
    "message.timestamp.before.max.ms",
    "message.timestamp.difference.max.ms",
    "message.timestamp.type",
    "min.cleanable.dirty.ratio",
    "min.compaction.lag.ms",
    "min.insync.replicas",
    "preallocate",
    "retention.bytes",
    "retention.ms",
    "segment.bytes",
    "segment.index.bytes",
    "segment.jitter.ms",
    "segment.ms",
    "unclean.leader.election.enable",
];

/// Kafka's tiered-storage topic configs. Every topic's sealed segments go to
/// the object store and the local log is trimmed once they are there; nothing
/// per topic turns that off, so these are refused instead of stored and
/// ignored. `local.retention.ms` and `local.retention.bytes` are taken (how
/// long archived files stay on local disk as well, #261).
const TIERING_TOPIC_CONFIGS: &[&str] = &[
    "remote.storage.enable",
    "remote.log.copy.disable",
    "remote.log.delete.on.disable",
];

/// The topic configs of this broker's own features (search, columnar storage,
/// vector search), as the code reads them. `vector.reranker.*` is matched by
/// its prefix.
const CHRONIK_TOPIC_CONFIGS: &[&str] = &[
    // Kafka's names, read by this broker's local window (#261).
    "local.retention.ms",
    "local.retention.bytes",
    "searchable",
    "searchable.hot.enabled",
    "searchable.throttle.enabled",
    "searchable.value.index",
    "columnar.enabled",
    "columnar.format",
    "columnar.compression",
    "columnar.compression.level",
    "columnar.partitioning",
    "columnar.row_group_size",
    "columnar.page_size",
    "columnar.statistics",
    "columnar.dictionary",
    "columnar.dictionary.columns",
    "columnar.bloom_filter",
    "columnar.bloom_filter.columns",
    "columnar.json_schema",
    "columnar.projection",
    "columnar.projection.attributes",
    "columnar.columns",
    "vector.enabled",
    "vector.hot.enabled",
    "vector.field",
    "vector.embedding.provider",
    "vector.embedding.model",
    "vector.embedding.dimensions",
    "vector.embedding.endpoint",
    "vector.embedding_concurrency",
    "vector.provider",
    "vector.model",
    "vector.dimensions",
    "vector.endpoint",
    "vector.search_dimensions",
    "vector.batch_size",
    "vector.max_retries",
    "vector.quantization",
    "vector.adaptive_retrieval",
    "vector.active_model",
    "vector.index.type",
    "vector.index.metric",
    "vector.index.m",
    "vector.index.ef_construction",
    "vector.index.ef_search",
    "vector.hnsw.metric",
    "vector.hnsw.m",
    "vector.hnsw.ef_construction",
    "vector.hnsw.ef_search",
];

/// Whether a topic config of this name can be set (CreateTopics, AlterConfigs,
/// IncrementalAlterConfigs), or the message to refuse it with
/// (`INVALID_CONFIG`). A name nothing reads was stored and listed by
/// DescribeConfigs as if it were in effect (#262): Kafka refuses an unknown
/// name, and so does this.
pub fn check_topic_config_name(name: &str) -> std::result::Result<(), String> {
    if KAFKA_TOPIC_CONFIGS.contains(&name)
        || CHRONIK_TOPIC_CONFIGS.contains(&name)
        || name.strip_prefix("vector.reranker.").is_some_and(|rest| !rest.is_empty())
    {
        return Ok(());
    }
    if TIERING_TOPIC_CONFIGS.contains(&name) {
        return Err(format!(
            "Unsupported topic config {name}: tiering is not configurable per topic \
             (every topic's sealed segments go to the object store)"
        ));
    }
    Err(format!("Unknown topic config name: {name}"))
}

/// Whether `value` is one the topic config `name` can take, for the configs
/// that have a rule here (the `columnar.*` writer settings), or the message
/// to refuse it with (`INVALID_CONFIG`). CreateTopics, AlterConfigs and
/// IncrementalAlterConfigs all ask this, and `ColumnarConfig::for_topic`
/// reads what it lets through: a value stored but not understood changed
/// nothing and was listed by DescribeConfigs as if it had (#271).
pub fn check_topic_config_value(name: &str, value: &str) -> std::result::Result<(), String> {
    let value = value.trim();
    let one_of = |allowed: &[&str]| allowed.contains(&value);
    let expected = match name {
        "columnar.enabled" | "columnar.bloom_filter" | "columnar.dictionary" => {
            (!one_of(&["true", "false"])).then_some("true or false")
        }
        // The only format written. `arrow` was accepted and written as Parquet.
        "columnar.format" => (!one_of(&["parquet"])).then_some("parquet"),
        // The only index built. `flat` was accepted and built as HNSW.
        "vector.index.type" => (!one_of(&["hnsw"])).then_some("hnsw"),
        "columnar.compression" => {
            (!one_of(&["zstd", "snappy", "lz4", "gzip", "none"])).then_some("zstd, snappy, lz4, gzip or none")
        }
        "columnar.compression.level" => {
            (!value.parse::<u8>().is_ok_and(|level| (1..=22).contains(&level))).then_some("a zstd level, 1 to 22")
        }
        "columnar.row_group_size" => (!value.parse::<usize>().is_ok_and(|rows| rows > 0)).then_some("a positive number of rows"),
        "columnar.page_size" => (!value.parse::<usize>().is_ok_and(|bytes| bytes >= 1024)).then_some("a number of bytes, at least 1024"),
        "columnar.partitioning" => (!one_of(&["none", "hourly", "daily"])).then_some("none, hourly or daily"),
        "columnar.statistics" => (!one_of(&["none", "chunk", "full"])).then_some("none, chunk or full"),
        "columnar.bloom_filter.columns" | "columnar.dictionary.columns" => {
            column_list(value).is_empty().then_some("column names separated by ; or ,")
        }
        "local.retention.ms" | "local.retention.bytes" => {
            (!value.parse::<i64>().is_ok_and(|n| n >= -2)).then_some("a number, -2 or more")
        }
        _ => None,
    };
    match expected {
        Some(expected) => Err(format!("Invalid value {value} for configuration {name}: must be {expected}")),
        None => Ok(()),
    }
}

/// The names in a topic config that lists columns, separated by `;` or `,`
/// (`kafka-configs.sh` cannot pass a `,` inside a value).
pub fn column_list(value: &str) -> Vec<String> {
    value.split([';', ',']).map(str::trim).filter(|name| !name.is_empty()).map(str::to_string).collect()
}

impl TopicConfig {
    /// Sets one topic config, as AlterConfigs and IncrementalAlterConfigs
    /// receive it. `retention.ms` and `segment.bytes` live in their own
    /// fields and are checked here; any other name goes in `config`. A name
    /// that is no topic config is refused ([`check_topic_config_name`]), and
    /// so is a value its config cannot take ([`check_topic_config_value`]).
    pub fn set(&mut self, name: &str, value: &str) -> std::result::Result<(), String> {
        check_topic_config_name(name)?;
        check_topic_config_value(name, value)?;
        match name {
            "retention.ms" => match value.trim().parse::<i64>() {
                Ok(-1) => self.retention_ms = None,
                Ok(ms) if ms >= 0 => self.retention_ms = Some(ms),
                _ => return Err(format!("Invalid value {value} for configuration retention.ms: must be -1 or a non-negative number of milliseconds")),
            },
            "segment.bytes" => match value.trim().parse::<i64>() {
                Ok(bytes) if bytes > 0 => self.segment_bytes = bytes,
                _ => return Err(format!("Invalid value {value} for configuration segment.bytes: must be a positive number of bytes")),
            },
            _ => {
                self.config.insert(name.to_string(), value.to_string());
            }
        }
        Ok(())
    }

    /// Returns one topic config to its default, as a config left out of an
    /// AlterConfigs or deleted by an IncrementalAlterConfigs does in Kafka:
    /// `retention.ms` to 7 days, not to no limit (#205).
    pub fn reset(&mut self, name: &str) {
        let default = TopicConfig::default();
        match name {
            "retention.ms" => self.retention_ms = default.retention_ms,
            "segment.bytes" => self.segment_bytes = default.segment_bytes,
            _ => {
                self.config.remove(name);
            }
        }
    }

    /// The config an AlterConfigs leaves a topic with: every config at its
    /// default except the topic's shape, which AlterConfigs cannot change.
    pub fn defaults_for(&self) -> TopicConfig {
        TopicConfig {
            partition_count: self.partition_count,
            replication_factor: self.replication_factor,
            ..TopicConfig::default()
        }
    }

    /// Check if topic should be indexed for full-text search.
    ///
    /// Precedence (highest to lowest):
    /// 1. Explicit topic config: `config["searchable"] = "true"/"false"`
    /// 2. Environment default: `CHRONIK_DEFAULT_SEARCHABLE=true/false`
    /// 3. Hardcoded default: `false` (maximum performance)
    ///
    /// # Examples
    ///
    /// ```
    /// use chronik_common::metadata::TopicConfig;
    /// use std::collections::HashMap;
    ///
    /// // Default: not searchable
    /// let config = TopicConfig::default();
    /// assert!(!config.is_searchable());
    ///
    /// // Explicit searchable
    /// let mut config = TopicConfig::default();
    /// config.config.insert("searchable".to_string(), "true".to_string());
    /// assert!(config.is_searchable());
    /// ```
    pub fn is_searchable(&self) -> bool {
        // 1. Explicit config wins (case-insensitive)
        if let Some(val) = self.config.get("searchable") {
            return val.eq_ignore_ascii_case("true");
        }
        // 2. Fall back to environment default
        std::env::var("CHRONIK_DEFAULT_SEARCHABLE")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)  // 3. Hardcoded default: false (max performance)
    }

    /// HP-3 Item 1: Check whether the in-memory hot text path is enabled
    /// for this topic. Defaults to `true` — the hot path is opt-out at the
    /// topic level, matching the global `CHRONIK_HOT_TEXT_ENABLED` default.
    /// Setting `searchable.hot.enabled=false` on a topic disables the NRT
    /// shadow into `HotTextIndex` (useful for high-volume log topics where
    /// the realtime indexer's cadence is already acceptable).
    ///
    /// Only consulted when `is_searchable()` is already true.
    pub fn is_searchable_hot_enabled(&self) -> bool {
        if let Some(val) = self.config.get("searchable.hot.enabled") {
            return val.eq_ignore_ascii_case("true");
        }
        true
    }

    /// `searchable.throttle.enabled=true`: produce to a partition waits while
    /// its hot index is close to its hard cap, so a burst that outruns
    /// archiving slows down instead of leaving records unsearchable until
    /// archived. Off by default (bursts then go at full speed and the
    /// excess is searchable once archived).
    ///
    /// Only consulted when `is_searchable()` is already true.
    pub fn is_searchable_throttle_enabled(&self) -> bool {
        self.config
            .get("searchable.throttle.enabled")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    }

    /// `searchable.value.index=false`: a record whose value is a JSON object
    /// is indexed by its fields only, not a second time as one text under
    /// `value` (archives and the hot index). Its fields stay searchable by
    /// name (`Body`, `user.name`); a query on `value` no longer finds it, and
    /// still finds records whose value is not a JSON object. Off unless set
    /// `true` (on up to v2.23.11): the whole-text index is a fifth of an
    /// archive and 22% of the CPU of loading a searchable topic, and `_all`
    /// finds a word in any JSON field without it (#274, #297).
    ///
    /// Only consulted when `is_searchable()` is already true.
    pub fn is_value_text_indexed(&self) -> bool {
        self.config
            .get("searchable.value.index")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    }

    /// Create a searchable topic config
    pub fn with_searchable(mut self, searchable: bool) -> Self {
        self.config.insert("searchable".to_string(), searchable.to_string());
        self
    }

    /// Check if topic should store data in columnar (Parquet) format.
    ///
    /// Precedence (highest to lowest):
    /// 1. Explicit topic config: `config["columnar.enabled"] = "true"/"false"`
    /// 2. Environment default: `CHRONIK_DEFAULT_COLUMNAR=true/false`
    /// 3. Hardcoded default: `false` (maximum performance)
    ///
    /// # Examples
    ///
    /// ```
    /// use chronik_common::metadata::TopicConfig;
    /// use std::collections::HashMap;
    ///
    /// // Default: not columnar
    /// let config = TopicConfig::default();
    /// assert!(!config.is_columnar_enabled());
    ///
    /// // Explicit columnar
    /// let mut config = TopicConfig::default();
    /// config.config.insert("columnar.enabled".to_string(), "true".to_string());
    /// assert!(config.is_columnar_enabled());
    /// ```
    pub fn is_columnar_enabled(&self) -> bool {
        // 1. Explicit config wins (case-insensitive)
        if let Some(val) = self.config.get("columnar.enabled") {
            return val.eq_ignore_ascii_case("true");
        }
        // 2. Fall back to environment default
        std::env::var("CHRONIK_DEFAULT_COLUMNAR")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)  // 3. Hardcoded default: false (max performance)
    }


    /// Create a columnar-enabled topic config
    pub fn with_columnar(mut self, enabled: bool) -> Self {
        self.config.insert("columnar.enabled".to_string(), enabled.to_string());
        self
    }

    /// Check if topic has vector search enabled.
    ///
    /// Precedence (highest to lowest):
    /// 1. Explicit topic config: `config["vector.enabled"] = "true"/"false"`
    /// 2. Environment default: `CHRONIK_DEFAULT_VECTOR_ENABLED=true/false`
    /// 3. Hardcoded default: `false`
    pub fn is_vector_enabled(&self) -> bool {
        // 1. Explicit config wins (case-insensitive)
        if let Some(val) = self.config.get("vector.enabled") {
            return val.eq_ignore_ascii_case("true");
        }
        // 2. Fall back to environment default
        std::env::var("CHRONIK_DEFAULT_VECTOR_ENABLED")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false) // 3. Hardcoded default: false
    }

    /// HP-2 follow-up B: Check whether the hot vector path is enabled for
    /// this topic. Defaults to `true` — the hot path is opt-out at the
    /// topic level, matching the global `CHRONIK_HOT_VECTOR_ENABLED`
    /// default. Setting `vector.hot.enabled=false` on a topic disables
    /// the NRT enqueue (useful for cost-sensitive OpenAI topics where you
    /// only want cold-path embedding at WalIndexer tick cadence).
    ///
    /// Only consulted when `is_vector_enabled()` is already true.
    pub fn is_vector_hot_enabled(&self) -> bool {
        if let Some(val) = self.config.get("vector.hot.enabled") {
            return val.eq_ignore_ascii_case("true");
        }
        true
    }

    /// Get the vector embedding provider (openai, external, local).
    pub fn vector_embedding_provider(&self) -> Option<&str> {
        self.config.get("vector.embedding.provider").map(|s| s.as_str())
    }

    /// Get the vector embedding model.
    pub fn vector_embedding_model(&self) -> Option<&str> {
        self.config.get("vector.embedding.model").map(|s| s.as_str())
    }

    /// Get the vector embedding dimensions.
    pub fn vector_embedding_dimensions(&self) -> Option<usize> {
        self.config.get("vector.embedding.dimensions")
            .and_then(|s| s.parse().ok())
    }

    /// Get the inferred JSON schema config string (if set).
    ///
    /// Format: "field1:type1,field2:type2?" where ? indicates nullable.
    /// Types: string, int64, float64, boolean, object, array.
    pub fn json_schema(&self) -> Option<&str> {
        self.config.get("columnar.json_schema").map(|s| s.as_str())
    }

    /// Set the inferred JSON schema config string.
    pub fn with_json_schema(mut self, schema_str: &str) -> Self {
        self.config.insert("columnar.json_schema".to_string(), schema_str.to_string());
        self
    }

    /// Create a vector-enabled topic config
    pub fn with_vector(mut self, provider: &str, model: &str, dimensions: usize) -> Self {
        self.config.insert("vector.enabled".to_string(), "true".to_string());
        self.config.insert("vector.embedding.provider".to_string(), provider.to_string());
        self.config.insert("vector.embedding.model".to_string(), model.to_string());
        self.config.insert("vector.embedding.dimensions".to_string(), dimensions.to_string());
        self
    }
}

/// Topic metadata
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopicMetadata {
    pub id: Uuid,
    pub name: String,
    pub config: TopicConfig,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,

    /// Whether this topic's config came from auto-creation rather than an
    /// explicit `CreateTopics`.
    ///
    /// Kept so a later auto-create cannot overwrite a config someone asked for
    /// deliberately. `#[serde(default)]` is false — topics recorded before this
    /// field existed read as explicit, which is the side that is protected.
    #[serde(default)]
    pub auto_created: bool,
}

/// Segment metadata (Tantivy indexes)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentMetadata {
    pub segment_id: String,
    pub topic: String,
    pub partition: u32,
    pub start_offset: i64,
    pub end_offset: i64,
    pub size: i64,
    pub record_count: i64,
    pub path: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Parquet segment metadata (columnar storage for SQL queries)
///
/// Used by the WalIndexer to track Parquet files for DataFusion SQL queries.
/// Each Parquet segment represents a range of Kafka messages converted to
/// columnar format for efficient analytics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ParquetSegmentMetadata {
    /// Unique segment ID (format: topic-partition-min_offset-max_offset-timestamp)
    pub segment_id: String,
    /// Topic name
    pub topic: String,
    /// Partition number
    pub partition: i32,
    /// Minimum offset in this segment (inclusive)
    pub min_offset: i64,
    /// Maximum offset in this segment (inclusive)
    pub max_offset: i64,
    /// Number of records (rows) in this segment
    pub record_count: usize,
    /// Number of row groups in this Parquet file
    pub row_group_count: usize,
    /// Minimum timestamp in this segment (milliseconds)
    pub min_timestamp: i64,
    /// Maximum timestamp in this segment (milliseconds)
    pub max_timestamp: i64,
    /// Object store path (e.g., "parquet/topic/partition=0/2024/01/01/segment.parquet")
    pub object_store_path: String,
    /// Size in bytes (Parquet file size)
    pub size_bytes: u64,
    /// Creation timestamp (when segment was created)
    pub created_at: i64,
    /// Compression codec used (zstd, snappy, gzip, etc.)
    pub compression: String,
    /// Time partition key if time-partitioned (e.g., "2024-01-01-12" for hourly)
    pub time_partition_key: Option<String>,
    /// Parquet file schema fingerprint (for schema evolution tracking)
    pub schema_fingerprint: Option<String>,
}

/// Broker metadata
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerMetadata {
    pub broker_id: i32,
    pub host: String,
    pub port: i32,
    pub rack: Option<String>,
    pub status: BrokerStatus,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum BrokerStatus {
    Online,
    Offline,
    Maintenance,
}

/// A partition move in progress, as ListPartitionReassignments reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartitionReassignmentStatus {
    pub topic: String,
    pub partition: u32,
    /// The replicas while the move lasts: target first, then those leaving.
    pub replicas: Vec<u64>,
    pub adding: Vec<u64>,
    pub removing: Vec<u64>,
}

/// A partition's placement in the cluster catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartitionAssignment {
    pub topic: String,
    pub partition: u32,
    pub broker_id: i32,  // Deprecated: use leader_id instead
    pub is_leader: bool,  // Deprecated: leader determined by leader_id field
    pub replicas: Vec<u64>,  // All replica node IDs (leader is first)
    pub leader_id: u64,  // Leader node ID

    /// Leader epoch (RP-3): increments every time this partition changes leader.
    ///
    /// Callers do NOT set this — `assign_partition` computes it, so the rule
    /// "increments if and only if the leader changed" lives in exactly one
    /// place and cannot be got wrong at one of the dozen call sites.
    ///
    /// `#[serde(default)]` keeps existing metadata WALs readable: events written
    /// before this field existed decode with epoch 0. Metadata events are JSON,
    /// so this is additive.
    #[serde(default)]
    pub leader_epoch: i32,

    /// The in-sync replica set: which replicas actually hold this partition's
    /// committed records.
    ///
    /// Published here so it OUTLIVES the leader that measured it. It is computed
    /// from follower fetch positions, which only the partition leader sees — so
    /// keeping it solely in that node's memory means it vanishes at exactly the
    /// moment it is needed, when that node dies and someone must choose a
    /// successor.
    ///
    /// Without it, failover elected on liveness alone and put a replica holding
    /// *none* of the partition in charge of it, destroying 100 records that had
    /// been acknowledged at `acks=all`. Being reachable is not the same as
    /// holding the data.
    ///
    /// Empty means "not reported yet", not "nobody is in sync" — an older
    /// metadata WAL decodes this way, and a partition whose leader has not yet
    /// published must not be read as having an empty in-sync set.
    #[serde(default)]
    pub isr: Vec<u64>,
}

/// Group member information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupMember {
    pub member_id: String,
    pub client_id: String,
    pub client_host: String,
    pub metadata: Vec<u8>,
    pub assignment: Vec<u8>,
}

/// Consumer group metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsumerGroupMetadata {
    pub group_id: String,
    pub state: String,
    pub protocol: String,
    pub protocol_type: String,
    pub generation_id: i32,
    pub leader_id: Option<String>,
    pub leader: String,  // Leader member ID
    pub members: Vec<GroupMember>,  // Group members
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Consumer offset
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsumerOffset {
    pub group_id: String,
    pub topic: String,
    pub partition: u32,
    pub offset: i64,
    pub metadata: Option<String>,
    pub commit_timestamp: chrono::DateTime<chrono::Utc>,
}

/// Metadata store trait
#[async_trait]
pub trait MetadataStore: Send + Sync {
    // Topic operations
    async fn create_topic(&self, name: &str, config: TopicConfig) -> Result<TopicMetadata>;

    /// Create a topic that nobody asked for, because a produce or fetch named it.
    ///
    /// Separate from `create_topic` so the store can record that this config was
    /// GUESSED. `TopicConfig::default()` carries 3 partitions, and without that
    /// distinction an auto-create racing an explicit `--partitions 1` silently
    /// widened the topic to 3 — the apply path compared partition counts and
    /// kept the larger, which is the wrong tiebreak in this direction.
    ///
    /// Defaults to `create_topic`, so a store with no notion of provenance
    /// behaves exactly as before.
    async fn auto_create_topic(&self, name: &str, config: TopicConfig) -> Result<TopicMetadata> {
        self.create_topic(name, config).await
    }
    async fn get_topic(&self, name: &str) -> Result<Option<TopicMetadata>>;
    async fn list_topics(&self) -> Result<Vec<TopicMetadata>>;
    async fn update_topic(&self, name: &str, config: TopicConfig) -> Result<TopicMetadata>;
    /// Set one config key of a topic if it still holds `expected` (`None`: is
    /// not set), leaving every other key as it is. Returns the topic after:
    /// the caller tells from the key's value whether its own was taken.
    async fn set_topic_config_if(
        &self,
        name: &str,
        key: &str,
        expected: Option<&str>,
        value: &str,
    ) -> Result<TopicMetadata> {
        let topic = self.get_topic(name).await?.ok_or_else(|| MetadataError::NotFound(name.to_string()))?;
        if topic.config.config.get(key).map(String::as_str) != expected {
            return Ok(topic);
        }
        let mut config = topic.config;
        config.config.insert(key.to_string(), value.to_string());
        self.update_topic(name, config).await
    }
    async fn delete_topic(&self, name: &str) -> Result<()>;
    
    // Raw segment records: one per archived raw segment this node holds. The
    // indexer adds one when it has written the file; whatever removes files
    // (`chronik_storage::archive`) removes their records with them.
    async fn persist_segment_metadata(&self, metadata: SegmentMetadata) -> Result<()>;
    async fn get_segment_metadata(&self, topic: &str, segment_id: &str) -> Result<Option<SegmentMetadata>>;
    async fn list_segments(&self, topic: &str, partition: Option<u32>) -> Result<Vec<SegmentMetadata>>;
    /// Forget the raw segments `segment_ids` of `topic`-`partition`, in one
    /// step. An id that is not recorded (or is another partition's) is skipped.
    async fn delete_segments(&self, topic: &str, partition: u32, segment_ids: Vec<String>) -> Result<()>;

    // Parquet segment operations (columnar storage for SQL queries)
    async fn persist_parquet_segment(&self, metadata: ParquetSegmentMetadata) -> Result<()>;
    async fn get_parquet_segment(&self, topic: &str, partition: i32, segment_id: &str) -> Result<Option<ParquetSegmentMetadata>>;
    async fn list_parquet_segments(&self, topic: &str, partition: Option<i32>) -> Result<Vec<ParquetSegmentMetadata>>;
    async fn get_parquet_paths(&self, topic: &str) -> Result<Vec<String>>;
    async fn delete_parquet_segment(&self, topic: &str, partition: i32, segment_id: &str) -> Result<()>;
    /// Replace the segments `removed` (ids, all of `topic`-`partition`) by `added`, in
    /// one step: a reader sees either the sources or `added`. Nothing changes,
    /// and `false` is returned, when any of `removed` is no longer registered.
    async fn replace_parquet_segments(
        &self,
        topic: &str,
        partition: i32,
        removed: Vec<String>,
        added: ParquetSegmentMetadata,
    ) -> Result<bool>;

    // Broker operations
    async fn register_broker(&self, metadata: BrokerMetadata) -> Result<()>;
    async fn get_broker(&self, broker_id: i32) -> Result<Option<BrokerMetadata>>;
    async fn list_brokers(&self) -> Result<Vec<BrokerMetadata>>;
    async fn update_broker_status(&self, broker_id: i32, status: BrokerStatus) -> Result<()>;
    
    // Partition assignment operations
    async fn assign_partition(&self, assignment: PartitionAssignment) -> Result<()>;
    async fn get_partition_assignments(&self, topic: &str) -> Result<Vec<PartitionAssignment>>;

    // Partition leader query operations (for Kafka Metadata API)
    async fn get_partition_leader(&self, topic: &str, partition: u32) -> Result<Option<i32>>;
    async fn get_partition_replicas(&self, topic: &str, partition: u32) -> Result<Option<Vec<i32>>>;

    /// Current leader epoch for a partition (RP-3).
    ///
    /// On the produce hot path, so implementations must make this an O(1)
    /// lookup rather than scanning a topic's assignments.
    async fn get_partition_leader_epoch(&self, topic: &str, partition: u32) -> Result<Option<i32>>;
    
    // Consumer group operations
    async fn create_consumer_group(&self, metadata: ConsumerGroupMetadata) -> Result<()>;
    async fn get_consumer_group(&self, group_id: &str) -> Result<Option<ConsumerGroupMetadata>>;
    async fn update_consumer_group(&self, metadata: ConsumerGroupMetadata) -> Result<()>;
    async fn commit_offset(&self, offset: ConsumerOffset) -> Result<()>;
    /// Several offsets (one OffsetCommit), one result per offset, in order.
    async fn commit_offsets(&self, offsets: Vec<ConsumerOffset>) -> Result<Vec<Result<()>>> {
        let mut results = Vec::with_capacity(offsets.len());
        for offset in offsets {
            results.push(self.commit_offset(offset).await);
        }
        Ok(results)
    }
    async fn get_consumer_offset(&self, group_id: &str, topic: &str, partition: u32) -> Result<Option<ConsumerOffset>>;
    /// Every committed offset of a group (OffsetFetch with no topic list, as
    /// `kafka-consumer-groups --describe` and lag monitors send it).
    async fn list_consumer_offsets(&self, group_id: &str) -> Result<Vec<ConsumerOffset>>;
    /// Groups that hold committed offsets.
    async fn list_offset_groups(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// Allocate a cluster-unique producer id for an idempotent producer
    /// (InitProducerId without a transactional id). Ids are never handed out
    /// twice, across restarts and nodes. The default, a process-local
    /// counter, is for stores without a catalog.
    async fn allocate_producer_id(&self) -> Result<i64> {
        use std::sync::atomic::{AtomicI64, Ordering};
        static COUNTER: AtomicI64 = AtomicI64::new(1);
        Ok(COUNTER.fetch_add(1, Ordering::SeqCst))
    }

    /// Run a transactional request through the transaction coordinator (the
    /// catalog). The outer error is a failure to reach a decision (no catalog
    /// leader, shutdown); the inner one the coordinator's refusal.
    async fn execute_txn(
        &self,
        _op: super::transaction::TxnOp,
    ) -> Result<std::result::Result<super::transaction::TxnOutcome, super::transaction::TxnError>> {
        Err(MetadataError::StorageError("transactions are not supported by this metadata store".into()))
    }

    /// The coordinator state of a transactional id.
    async fn get_transaction(&self, _transactional_id: &str) -> Result<Option<super::transaction::TransactionMetadata>> {
        Ok(None)
    }

    /// Every transactional id's coordinator state.
    async fn list_transactions(&self) -> Result<Vec<super::transaction::TransactionMetadata>> {
        Ok(Vec::new())
    }

    /// Whether an open transaction holds an offset for this group partition
    /// that is not committed yet (OffsetFetch `require_stable`).
    async fn has_pending_txn_offset(&self, _group_id: &str, _topic: &str, _partition: u32) -> Result<bool> {
        Ok(false)
    }

    // Partition offset operations
    async fn update_partition_offset(&self, topic: &str, partition: u32, high_watermark: i64, log_start_offset: i64) -> Result<()>;
    async fn get_partition_offset(&self, topic: &str, partition: u32) -> Result<Option<(i64, i64)>>; // Returns (high_watermark, log_start_offset)

    /// Advance the log start offset (low watermark) for a partition, e.g. via the
    /// Kafka DeleteRecords API. This is monotonic — the stored value never regresses —
    /// and is persisted durably (separate from `update_partition_offset`, whose
    /// high-watermark callers pass log_start_offset=0). Returns the effective
    /// (post-clamp) log start offset. Default impl is an in-memory no-op that echoes
    /// the requested value, sufficient for test/mocks.
    async fn update_log_start_offset(&self, _topic: &str, _partition: u32, log_start_offset: i64) -> Result<i64> {
        Ok(log_start_offset)
    }


    /// Every consumer group that has been persisted, including groups whose last
    /// member has left.
    ///
    /// A group with no live members is `Empty`, not gone: Kafka keeps it — and its
    /// committed offsets — until DeleteGroups or offset expiry removes it. Without
    /// this, `ListGroups` can only report groups that happen to be resident in
    /// memory, so a group vanishes from admin tooling the moment its last consumer
    /// disconnects, and reappears when one connects again.
    ///
    /// Default impl returns nothing, for stores that don't persist groups.
    async fn list_consumer_groups(&self) -> Result<Vec<ConsumerGroupMetadata>> {
        Ok(Vec::new())
    }

    /// Delete a consumer group and all of its committed offsets (Kafka DeleteGroups API).
    /// Default impl is a no-op for stores that don't persist consumer groups.
    async fn delete_consumer_group(&self, _group_id: &str) -> Result<()> {
        Ok(())
    }

    /// Delete committed offsets for a consumer group (Kafka OffsetDelete API).
    /// When `topic_partitions` is empty, delete all offsets for the group; otherwise
    /// delete only the listed (topic, partition) pairs. Default impl is a no-op.
    async fn delete_consumer_offsets(&self, _group_id: &str, _topic_partitions: &[(String, u32)]) -> Result<()> {
        Ok(())
    }

    // ---- ACLs (Security Phase 3) ----
    //
    // Default implementations make ACLs a no-op for stores that do not persist
    // them (the in-memory test store, for instance) rather than forcing every
    // implementor to change. `WalMetadataStore` overrides all three, which is
    // the store every real deployment uses.

    /// Persist and replicate an ACL binding.
    async fn create_acl(&self, _binding: AclBindingRecord) -> Result<()> {
        Ok(())
    }

    /// Remove a persisted ACL binding.
    async fn delete_acl(&self, _binding: AclBindingRecord) -> Result<()> {
        Ok(())
    }

    /// Every persisted ACL binding, for rebuilding the in-memory index at startup.
    async fn list_acls(&self) -> Result<Vec<AclBindingRecord>> {
        Ok(Vec::new())
    }

    /// Notifies whenever this node's set of ACL bindings changes, whatever the
    /// source: a local CreateAcls/DeleteAcls, a change replicated from another
    /// broker, or log replay. The value is a counter; only its movement matters.
    ///
    /// The authorizer keeps its own index for the hot path and loads it from
    /// `list_acls` at startup. Without this signal a rule that arrived by
    /// replication sat in the store and was never enforced, so a rule created
    /// or revoked on one broker did not apply on the others until they
    /// restarted. `None` for stores that do not persist ACLs.
    fn acl_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        None
    }

    // ---- SCRAM credentials (Security Phase 1) ----

    /// Create or replace a user's credential for one mechanism.
    async fn upsert_scram_credential(&self, _credential: ScramCredentialRecord) -> Result<()> {
        Err(MetadataError::NotFound(
            "SCRAM credential storage is not supported by this metadata store".to_string(),
        ))
    }

    /// Remove a user's credential for one mechanism.
    async fn delete_scram_credential(&self, _username: &str, _mechanism: i8) -> Result<()> {
        Err(MetadataError::NotFound(
            "SCRAM credential storage is not supported by this metadata store".to_string(),
        ))
    }

    /// Every persisted credential, for describing users and for loading the
    /// authenticator at startup.
    async fn list_scram_credentials(&self) -> Result<Vec<ScramCredentialRecord>> {
        Ok(Vec::new())
    }

    // ---- partition reassignment (#221) ----

    /// Start, change or cancel partition moves (AlterPartitionReassignments),
    /// one outcome per item, in order.
    async fn reassign_partitions(
        &self,
        _items: Vec<super::catalog::ReassignItem>,
    ) -> Result<Vec<std::result::Result<(), super::catalog::CatalogError>>> {
        Err(MetadataError::NotFound(
            "partition reassignment is not supported by this metadata store".to_string(),
        ))
    }

    /// Partition moves in progress (ListPartitionReassignments).
    async fn list_partition_reassignments(&self) -> Result<Vec<PartitionReassignmentStatus>> {
        Ok(Vec::new())
    }

    // System initialization
    async fn init_system_state(&self) -> Result<()>;
    
    // Batch/transactional operations
    async fn create_topic_with_assignments(&self,
        topic_name: &str,
        config: TopicConfig,
        assignments: Vec<PartitionAssignment>,
        offsets: Vec<(u32, i64, i64)> // (partition, high_watermark, log_start_offset)
    ) -> Result<TopicMetadata>;

    /// As `create_topic_with_assignments`, for a topic nobody asked for.
    ///
    /// The auto-create path in the protocol handler goes through the
    /// with-assignments variant, so provenance has to be expressible here too —
    /// marking it only on `create_topic` left every auto-created topic recorded
    /// as explicit, which is the state the precedence rule depends on.
    async fn auto_create_topic_with_assignments(&self,
        topic_name: &str,
        config: TopicConfig,
        assignments: Vec<PartitionAssignment>,
        offsets: Vec<(u32, i64, i64)>
    ) -> Result<TopicMetadata> {
        self.create_topic_with_assignments(topic_name, config, assignments, offsets).await
    }

    /// ISR reports from partition leaders, applied only while the reporter is
    /// still the leader at the epoch it reports (a deposed leader's late
    /// report must not overwrite its successor's set). One outcome per update.
    ///
    /// The catalog store applies the whole batch as one command; this default
    /// checks and writes one assignment at a time.
    async fn update_isr(
        &self,
        updates: Vec<super::catalog::IsrUpdate>,
    ) -> Result<Vec<std::result::Result<(), super::catalog::CatalogError>>> {
        use super::catalog::CatalogError;
        let mut out = Vec::with_capacity(updates.len());
        for u in updates {
            let current = self
                .get_partition_assignments(&u.topic)
                .await?
                .into_iter()
                .find(|a| a.partition == u.partition);
            let verdict = match current {
                None => Err(CatalogError::UnknownPartition),
                Some(a) if a.leader_id != u.leader_id => Err(CatalogError::NotLeader { current: a.leader_id }),
                Some(a) if a.leader_epoch != u.leader_epoch => Err(CatalogError::StaleEpoch { current: a.leader_epoch }),
                Some(a) => {
                    let isr: Vec<u64> = a.replicas.iter().copied().filter(|r| u.isr.contains(r)).collect();
                    if !isr.contains(&a.leader_id) {
                        Err(CatalogError::InvalidReplicaAssignment("the leader must be in its ISR".into()))
                    } else {
                        self.assign_partition(PartitionAssignment { isr, ..a }).await?;
                        Ok(())
                    }
                }
            };
            out.push(verdict);
        }
        Ok(out)
    }

    /// Placement and leadership changes, each refused when it carries an
    /// `expected_epoch` the partition has moved past. One outcome per change.
    async fn set_assignments(
        &self,
        changes: Vec<super::catalog::AssignmentChange>,
    ) -> Result<Vec<std::result::Result<(), super::catalog::CatalogError>>> {
        use super::catalog::CatalogError;
        let mut out = Vec::with_capacity(changes.len());
        for c in changes {
            let current = self
                .get_partition_assignments(&c.topic)
                .await?
                .into_iter()
                .find(|a| a.partition == c.partition);
            if let (Some(expected), Some(cur)) = (c.expected_epoch, &current) {
                if cur.leader_epoch != expected {
                    out.push(Err(CatalogError::StaleEpoch { current: cur.leader_epoch }));
                    continue;
                }
            }
            let replicas = c.replicas.clone().or_else(|| current.as_ref().map(|a| a.replicas.clone())).unwrap_or_default();
            if replicas.is_empty() {
                out.push(Err(CatalogError::InvalidReplicaAssignment("no replica list".into())));
                continue;
            }
            let leader = c.leader.or_else(|| current.as_ref().map(|a| a.leader_id)).unwrap_or(replicas[0]);
            self.assign_partition(PartitionAssignment {
                topic: c.topic,
                partition: c.partition,
                broker_id: leader as i32,
                is_leader: true,
                replicas,
                leader_id: leader,
                leader_epoch: 0,
                isr: c.isr.unwrap_or_default(),
            })
            .await?;
            out.push(Ok(()));
        }
        Ok(out)
    }
}
/// A persisted ACL binding.
///
/// Fields are Kafka **wire values** (the `i8` codes for resource type, pattern
/// type, operation and permission) rather than the enums from
/// `chronik-protocol`, because `chronik-common` does not depend on that crate
/// and must not: the dependency runs the other way. The wire encoding is the
/// stable interchange format here anyway — it is what `CreateAcls` carries and
/// what `kafka-acls.sh` writes — so storing it verbatim avoids a translation
/// table that could drift from the protocol.
///
/// Persisting these at all is the point: before this existed, an ACL created
/// through `CreateAcls` lived only in one broker's memory. It answered success,
/// then vanished on restart and was never visible to any other node — a control
/// that reported success while doing nothing, which is the failure mode this
/// whole security effort exists to remove.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AclBindingRecord {
    pub resource_type: i8,
    pub resource_name: String,
    pub pattern_type: i8,
    pub principal: String,
    pub host: String,
    pub operation: i8,
    pub permission_type: i8,
}

/// A persisted SCRAM credential.
///
/// Holds only derived key material — never a password, and never anything a
/// password could be recovered from cheaply. `stored_key` is
/// `H(HMAC(SaltedPassword, "Client Key"))`; an attacker who reads it cannot
/// produce a valid client proof without `ClientKey`, which requires the
/// password.
///
/// `mechanism` is the Kafka wire code (1 = SCRAM-SHA-256, 2 = SCRAM-SHA-512),
/// for the same reason [`AclBindingRecord`] uses wire values: `chronik-common`
/// does not depend on `chronik-protocol`.
///
/// This exists so credentials are cluster state rather than per-broker
/// configuration. With users coming only from `CHRONIK_SASL_USERS`, every broker
/// had to be redeployed to add one, and `kafka-configs.sh` could not manage
/// them at all.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScramCredentialRecord {
    pub username: String,
    /// 1 = SCRAM-SHA-256, 2 = SCRAM-SHA-512 (Kafka's ScramMechanism codes).
    pub mechanism: i8,
    pub iterations: u32,
    pub salt: Vec<u8>,
    pub stored_key: Vec<u8>,
    pub server_key: Vec<u8>,
}

// Hand-written so the keys never reach a log. These records travel through
// metadata events, and several code paths log events with `{:?}`; a derived
// impl printed the stored and server keys. With them an attacker can pose as
// the server, and with one observed exchange recover the client key.
impl std::fmt::Debug for ScramCredentialRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScramCredentialRecord")
            .field("username", &self.username)
            .field("mechanism", &self.mechanism)
            .field("iterations", &self.iterations)
            .field("salt", &"<redacted>")
            .field("stored_key", &"<redacted>")
            .field("server_key", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod scram_record_tests {
    use super::*;

    #[test]
    fn debug_output_never_contains_key_material() {
        let record = ScramCredentialRecord {
            username: "alice".to_string(),
            mechanism: 2,
            iterations: 4096,
            salt: vec![0xAB; 16],
            stored_key: vec![0xCD; 64],
            server_key: vec![0xEF; 64],
        };
        let printed = format!("{:?}", record);
        assert!(printed.contains("alice"));
        // Vec<u8> prints as decimal: 171, 205, 239.
        for byte in ["171", "205", "239"] {
            assert!(!printed.contains(byte), "key material leaked: {}", printed);
        }
    }
}

#[cfg(test)]
mod topic_config_tests {
    use super::TopicConfig;

    const SEVEN_DAYS: i64 = 7 * 24 * 60 * 60 * 1000;

    /// The value text of JSON records is off unless a topic sets it on (#274).
    #[test]
    fn the_value_text_is_off_unless_set() {
        let mut c = TopicConfig::default();
        assert!(!c.is_value_text_indexed());
        c.config.insert("searchable.value.index".into(), "true".into());
        assert!(c.is_value_text_indexed());
        c.config.insert("searchable.value.index".into(), "FALSE".into());
        assert!(!c.is_value_text_indexed());
    }

    #[test]
    fn a_config_left_out_or_deleted_returns_to_its_default() {
        let mut c = TopicConfig { partition_count: 6, replication_factor: 3, ..TopicConfig::default() };
        c.set("retention.ms", "259200000").unwrap();
        c.set("cleanup.policy", "delete").unwrap();
        assert_eq!(c.retention_ms, Some(259_200_000));

        // AlterConfigs without retention.ms: 7 days, not unlimited (#205).
        let mut altered = c.defaults_for();
        altered.set("cleanup.policy", "delete").unwrap();
        assert_eq!(altered.retention_ms, Some(SEVEN_DAYS));
        assert_eq!((altered.partition_count, altered.replication_factor), (6, 3));

        // IncrementalAlterConfigs DELETE retention.ms: also the default.
        c.reset("retention.ms");
        assert_eq!(c.retention_ms, Some(SEVEN_DAYS));
        c.reset("cleanup.policy");
        assert!(!c.config.contains_key("cleanup.policy"));
    }

    #[test]
    fn retention_and_segment_size_are_checked() {
        let mut c = TopicConfig::default();
        c.set("retention.ms", "-1").unwrap();
        assert_eq!(c.retention_ms, None, "-1 is no limit, as in Kafka");
        c.set("retention.ms", "0").unwrap();
        assert_eq!(c.retention_ms, Some(0));
        for bad in ["-2", "abc", ""] {
            assert!(c.set("retention.ms", bad).is_err(), "retention.ms={bad}");
        }
        assert_eq!(c.retention_ms, Some(0), "a refused value changes nothing");
        assert!(c.set("segment.bytes", "0").is_err());
        assert!(c.set("segment.bytes", "x").is_err());
        c.set("segment.bytes", "1048576").unwrap();
        assert_eq!(c.segment_bytes, 1_048_576);
    }

    #[test]
    fn a_local_window_is_a_number_of_minus_two_or_more() {
        let mut c = TopicConfig::default();
        for (name, value) in [("local.retention.ms", "3600000"), ("local.retention.ms", "-2"), ("local.retention.bytes", "-1"), ("local.retention.bytes", "0")] {
            c.set(name, value).unwrap();
            assert_eq!(c.config.get(name).map(String::as_str), Some(value));
        }
        for (name, value) in [("local.retention.ms", "-3"), ("local.retention.bytes", "1GB"), ("local.retention.ms", "")] {
            let refused = c.set(name, value).unwrap_err();
            assert!(refused.contains(name) && refused.contains("-2 or more"), "{refused}");
        }
    }

    #[test]
    fn names_that_are_no_topic_config_are_refused() {
        let mut c = TopicConfig::default();
        for name in ["made.up.key", "columnar.enabeld", "vector.reranker.", "vector", "retention", ""] {
            let refused = c.set(name, "1").unwrap_err();
            assert_eq!(refused, format!("Unknown topic config name: {name}"));
            assert!(!c.config.contains_key(name), "{name} is not stored");
        }
        for name in ["remote.storage.enable", "remote.log.copy.disable"] {
            let refused = c.set(name, "1").unwrap_err();
            assert!(refused.contains(name) && refused.contains("tiering"), "{refused}");
            assert!(!c.config.contains_key(name));
        }
        // Kafka's own, this broker's, and the reranker's by prefix.
        for name in [
            "cleanup.policy",
            "message.timestamp.type",
            "min.insync.replicas",
            "searchable",
            "searchable.value.index",
            "columnar.projection",
            "columnar.columns",
            "vector.embedding.model",
            "vector.reranker.model",
        ] {
            c.set(name, "x").unwrap();
            assert_eq!(c.config.get(name).map(String::as_str), Some("x"), "{name}");
        }
        // A name stored before names were checked can still be removed.
        c.config.insert("made.up.key".into(), "1".into());
        c.reset("made.up.key");
        assert!(!c.config.contains_key("made.up.key"));
    }

    /// A value its config cannot take is refused and nothing is stored
    /// (#271: AlterConfigs stored any value of a `columnar.*` setting).
    #[test]
    fn values_a_config_cannot_take_are_refused() {
        let mut c = TopicConfig::default();
        for (name, value) in [
            ("columnar.enabled", "yes"),
            ("columnar.format", "arrow"),
            ("columnar.compression", "bzip2"),
            ("columnar.compression.level", "0"),
            ("columnar.compression.level", "23"),
            ("columnar.row_group_size", "0"),
            ("columnar.page_size", "512"),
            ("columnar.statistics", "all"),
            ("columnar.partitioning", "weekly"),
            ("columnar.bloom_filter.columns", " ; "),
            ("vector.index.type", "flat"),
        ] {
            let refused = c.set(name, value).unwrap_err();
            assert!(refused.contains(name), "{refused}");
            assert!(!c.config.contains_key(name), "{name}={value} was stored");
        }
        for (name, value) in [
            ("columnar.enabled", "true"),
            ("columnar.format", "parquet"),
            ("vector.index.type", "hnsw"),
            ("columnar.compression.level", "19"),
            ("columnar.bloom_filter.columns", "trace_id;span_id"),
            ("columnar.dictionary.columns", "service, level"),
        ] {
            c.set(name, value).unwrap();
            assert_eq!(c.config.get(name).map(String::as_str), Some(value));
        }
        assert_eq!(super::column_list("trace_id; span_id,,key "), vec!["trace_id", "span_id", "key"]);
    }
}
