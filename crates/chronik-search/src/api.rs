//! REST API for search operations.

use chronik_common::{Result, Error};
use axum::{
    routing::{delete, get, post, put},
    Router,
};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::Arc,
};
use tantivy::{
    schema::{Schema, TEXT, STORED, STRING, NumericOptions},
    Index, IndexReader, IndexWriter,
};
use tower_http::cors::CorsLayer;

use crate::handlers::{
    health_check, metrics_handler, search_all, search_index, index_document,
    get_document, delete_document, create_index, delete_index, get_mapping, cat_indices,
};

/// Search API server.
pub struct SearchApi {
    /// Map of index name to Tantivy index
    pub indices: Arc<DashMap<String, IndexState>>,
    /// Query cache
    pub cache: Arc<crate::cache::QueryCache>,
    /// WAL Indexer for querying WAL-created indices (optional for backwards compatibility)
    wal_indexer: Option<Arc<chronik_storage::WalIndexer>>,
    /// Base path for WAL-created Tantivy indices
    index_base_path: Option<String>,
    /// HP-1.3: In-memory hot text index for NRT search, shadowing the WAL tail.
    pub hot_text_index: Option<Arc<crate::hot_text_index::HotTextIndex>>,
    /// Unpacked archived segments, for the cold search path.
    cold_cache: Option<Arc<crate::cold_cache::ColdSegmentCache>>,
    /// The topics that exist, for keeping archives of deleted topics out of
    /// answers (`live_segments`). `None`: every archive is served.
    topics: Option<Arc<dyn chronik_common::metadata::traits::MetadataStore>>,
}

/// Partitions' log starts, each looked up once.
#[derive(Default)]
struct LogStarts(std::collections::HashMap<(String, i32), i64>);

impl LogStarts {
    async fn get(&mut self, api: &SearchApi, topic: &str, partition: i32) -> i64 {
        if let Some(&start) = self.0.get(&(topic.to_string(), partition)) {
            return start;
        }
        let start = api.log_start(topic, partition).await;
        self.0.insert((topic.to_string(), partition), start);
        start
    }
}

/// State for a single index
pub struct IndexState {
    pub index: Index,
    pub writer: Arc<tokio::sync::RwLock<IndexWriter>>,
    pub reader: IndexReader,
    pub schema: Schema,
    pub mapping: IndexMapping,
}

/// Index mapping (Elasticsearch compatible)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexMapping {
    pub properties: HashMap<String, FieldMapping>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldMapping {
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analyzer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<bool>,
}

/// Search request (Elasticsearch compatible)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRequest {
    /// Optional index/topic name to restrict search to a specific topic
    #[serde(default)]
    pub index: Option<String>,
    #[serde(default)]
    pub query: Option<QueryDsl>,
    #[serde(default = "default_size")]
    pub size: usize,
    #[serde(default)]
    pub from: usize,
    #[serde(default)]
    pub sort: Option<Vec<SortClause>>,
    #[serde(default)]
    pub _source: Option<SourceFilter>,
    pub aggs: Option<serde_json::Value>,
    pub aggregations: Option<serde_json::Value>,
    #[serde(default)]
    pub highlight: Option<HighlightConfig>,
    /// How long to spend searching before answering with what was found so
    /// far (`timed_out: true`), as in Elasticsearch: "500ms", "10s", "1m".
    /// Unset: `CHRONIK_SEARCH_TIMEOUT_MS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    /// `true`: count every match exactly (also implied by `size: 0` and by
    /// aggregations). Otherwise the total is what the page collection saw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_total_hits: Option<serde_json::Value>,
    /// Chronik, set by the cluster fan-out: the partitions this node counts
    /// and aggregates (the ones it leads), so each record is counted once.
    /// Unset: all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _chronik_partitions: Option<Vec<i32>>,
    /// Chronik, set by the cluster fan-out: answer the count and aggregations
    /// as a mergeable partial (`_chronik_partial`) for the coordinator.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub _chronik_partial: bool,
}

fn default_size() -> usize {
    10
}

/// Highlight configuration
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HighlightConfig {
    #[serde(default)]
    pub fields: HashMap<String, HighlightField>,
    #[serde(default = "default_pre_tags")]
    pub pre_tags: Vec<String>,
    #[serde(default = "default_post_tags")]
    pub post_tags: Vec<String>,
    #[serde(default = "default_fragment_size")]
    pub fragment_size: usize,
    #[serde(default = "default_number_of_fragments")]
    pub number_of_fragments: usize,
    #[serde(default)]
    pub require_field_match: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HighlightField {
    #[serde(default)]
    pub fragment_size: Option<usize>,
    #[serde(default)]
    pub number_of_fragments: Option<usize>,
    #[serde(default)]
    pub no_match_size: Option<usize>,
}

fn default_pre_tags() -> Vec<String> {
    vec!["<em>".to_string()]
}

fn default_post_tags() -> Vec<String> {
    vec!["</em>".to_string()]
}

fn default_fragment_size() -> usize {
    150
}

fn default_number_of_fragments() -> usize {
    3
}

/// Query DSL (Elasticsearch compatible)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryDsl {
    Match(MatchQuery),
    /// `{"field": "words"}` or `{"field": {"query": "words", "slop": n}}`:
    /// the analyzed words at consecutive positions (up to `slop` apart).
    MatchPhrase(MatchQuery),
    /// `{"field": "pre"}` or `{"field": {"value": "pre"}}`: an indexed term
    /// starting with `pre` (not analyzed; see `term_patterns`).
    Prefix(MatchQuery),
    /// `{"field": "c?n*"}`: an indexed term matching the pattern, `*` any
    /// run of characters and `?` one.
    Wildcard(MatchQuery),
    /// `{"field": "conn.*"}`: an indexed term the whole of which matches the
    /// regular expression.
    Regexp(MatchQuery),
    /// `{"field": "word"}` or `{"field": {"value": "word", "fuzziness": 1}}`:
    /// an indexed term within `fuzziness` edits (0, 1, 2 or `AUTO`) of the
    /// word as the field analyzes it (see `handlers::fuzzy_query`).
    Fuzzy(MatchQuery),
    Term(TermQueryDsl),
    Range(RangeQueryDsl),
    Bool(BoolQuery),
    MatchAll(MatchAllQuery),
    GeoDistance(GeoDistanceQuery),
    GeoBoundingBox(GeoBoundingBoxQuery),
    GeoPolygon(GeoPolygonQuery),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchQuery {
    #[serde(flatten)]
    pub field_value: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermQueryDsl {
    #[serde(flatten)]
    pub field_value: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RangeQueryDsl {
    #[serde(flatten)]
    pub field_range: HashMap<String, RangeClause>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RangeClause {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gte: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gt: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lte: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lt: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoolQuery {
    #[serde(default)]
    pub must: Vec<QueryDsl>,
    #[serde(default)]
    pub should: Vec<QueryDsl>,
    #[serde(default)]
    pub must_not: Vec<QueryDsl>,
    #[serde(default)]
    pub filter: Vec<QueryDsl>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchAllQuery {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeoDistanceQuery {
    pub field: String,
    pub distance: String,
    #[serde(flatten)]
    pub center: serde_json::Value,
    #[serde(default)]
    pub distance_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeoBoundingBoxQuery {
    pub field: String,
    pub top_left: serde_json::Value,
    pub bottom_right: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeoPolygonQuery {
    pub field: String,
    pub points: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SortClause {
    Field(String),
    Object(HashMap<String, SortOrderSpec>),
}

/// A sort key's order: `"desc"`, or `{"order": "desc"}` as Elasticsearch also
/// accepts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SortOrderSpec {
    Order(SortOrder),
    Options {
        #[serde(default)]
        order: Option<SortOrder>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SourceFilter {
    Bool(bool),
    Fields(Vec<String>),
}

/// Search response (Elasticsearch compatible)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub took: u64,
    pub timed_out: bool,
    pub _shards: ShardInfo,
    pub hits: HitsInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregations: Option<Box<serde_json::value::RawValue>>,
    /// How many archived segments could hold a hit, how many were searched,
    /// and how many were skipped by their term filter (Chronik-specific;
    /// Elasticsearch clients ignore it). Summed across nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _segments: Option<SegmentStats>,
    /// A node's count and aggregations before finalising, when the request
    /// asked for a partial (cluster fan-out). Never in a client's answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _chronik_partial: Option<crate::topic_aggs::Partial>,
}

/// See [`SearchResponse::_segments`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SegmentStats {
    pub total: u64,
    pub searched: u64,
    pub skipped: u64,
}

impl SegmentStats {
    /// The sum of two nodes' stats; `None` when neither has any.
    pub fn add(a: Option<SegmentStats>, b: Option<SegmentStats>) -> Option<SegmentStats> {
        match (a, b) {
            (None, None) => None,
            (a, b) => {
                let (a, b) = (a.unwrap_or_default(), b.unwrap_or_default());
                Some(SegmentStats {
                    total: a.total + b.total,
                    searched: a.searched + b.searched,
                    skipped: a.skipped + b.skipped,
                })
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardInfo {
    pub total: u32,
    pub successful: u32,
    pub skipped: u32,
    pub failed: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HitsInfo {
    pub total: TotalHits,
    pub max_score: Option<f32>,
    pub hits: Vec<Hit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TotalHits {
    pub value: u64,
    pub relation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub _index: String,
    pub _id: String,
    pub _score: Option<f32>,
    pub _source: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highlight: Option<HashMap<String, Vec<String>>>,
    /// The hit's values of the request's sort keys (crate::sort), as in
    /// Elasticsearch; absent when the request has no `sort`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<Vec<serde_json::Value>>,
}

/// Index document request
#[derive(Debug, Deserialize)]
pub struct IndexDocumentRequest {
    #[serde(flatten)]
    pub document: serde_json::Value,
}

/// Index document response
#[derive(Debug, Serialize)]
pub struct IndexDocumentResponse {
    pub _index: String,
    pub _id: String,
    pub _version: u64,
    pub result: String,
    pub _shards: ShardInfo,
    pub _seq_no: u64,
    pub _primary_term: u64,
}

/// Get document response
#[derive(Debug, Serialize)]
pub struct GetDocumentResponse {
    pub _index: String,
    pub _id: String,
    pub _version: u64,
    pub _seq_no: u64,
    pub _primary_term: u64,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub _source: Option<serde_json::Value>,
}

/// Delete document response
#[derive(Debug, Serialize)]
pub struct DeleteDocumentResponse {
    pub _index: String,
    pub _id: String,
    pub _version: u64,
    pub result: String,
    pub _shards: ShardInfo,
    pub _seq_no: u64,
    pub _primary_term: u64,
}

/// Cat indices response
#[derive(Debug, Serialize)]
pub struct CatIndexInfo {
    pub health: String,
    pub status: String,
    pub index: String,
    pub uuid: String,
    pub pri: u32,
    pub rep: u32,
    #[serde(rename = "docs.count")]
    pub docs_count: u64,
    #[serde(rename = "docs.deleted")]
    pub docs_deleted: u64,
    #[serde(rename = "store.size")]
    pub store_size: String,
    #[serde(rename = "pri.store.size")]
    pub pri_store_size: String,
}

/// Error response (Elasticsearch compatible)
#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: ErrorInfo,
    pub status: u16,
}

#[derive(Debug, Serialize)]
pub struct ErrorInfo {
    #[serde(rename = "type")]
    pub error_type: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caused_by: Option<Box<ErrorInfo>>,
}

impl SearchApi {
    /// Create a new search API (without WAL indexer integration).
    pub fn new() -> Result<Self> {
        let cache_config = crate::cache::CacheConfig::default();
        Ok(Self {
            indices: Arc::new(DashMap::new()),
            cache: Arc::new(crate::cache::QueryCache::new(cache_config)),
            wal_indexer: None,
            index_base_path: None,
            hot_text_index: None,
            cold_cache: None,
            topics: None,
        })
    }

    /// Create a new search API with WAL indexer integration.
    /// The index_base_path parameter specifies where to find WAL-created Tantivy indices.
    pub fn new_with_wal_indexer(wal_indexer: Arc<chronik_storage::WalIndexer>, index_base_path: String) -> Result<Self> {
        let cache_config = crate::cache::CacheConfig::default();
        let cold_cache = crate::cold_cache::ColdSegmentCache::shared(
            crate::cold_cache::ColdSegmentCache::dir_for(&index_base_path),
        );
        Ok(Self {
            indices: Arc::new(DashMap::new()),
            cache: Arc::new(crate::cache::QueryCache::new(cache_config)),
            wal_indexer: Some(wal_indexer),
            index_base_path: Some(index_base_path),
            hot_text_index: None,
            cold_cache: Some(cold_cache),
            topics: None,
        })
    }

    /// Serve only archives of topics this store knows. Deleting a topic removes
    /// its archives (since v2.16.10), but topics deleted before that left theirs,
    /// and an all-topic search answered with records of topics that no longer
    /// exist.
    pub fn with_topics(mut self, topics: Arc<dyn chronik_common::metadata::traits::MetadataStore>) -> Self {
        self.topics = Some(topics);
        self
    }

    /// `segments` without those of topics that do not exist (when the topic
    /// store is known) and those wholly below their partition's log start
    /// (deleted records retention has not removed yet). Each topic and
    /// partition is looked up once.
    pub async fn live_segments(
        &self,
        segments: Vec<chronik_storage::segment_index::SegmentMetadata>,
    ) -> Vec<chronik_storage::segment_index::SegmentMetadata> {
        let mut known: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        let mut starts = LogStarts::default();
        let mut out = Vec::with_capacity(segments.len());
        for segment in segments {
            let exists = match (&self.topics, known.get(&segment.topic)) {
                (None, _) => true,
                (_, Some(&exists)) => exists,
                (Some(topics), None) => {
                    // An unreadable store keeps the archive: answering short
                    // is worse than serving a leftover.
                    let exists = !matches!(topics.get_topic(&segment.topic).await, Ok(None));
                    known.insert(segment.topic.clone(), exists);
                    exists
                }
            };
            if exists && segment.max_offset >= starts.get(self, &segment.topic, segment.partition).await {
                out.push(segment);
            }
        }
        out
    }

    /// A partition's log start (0: nothing deleted): records below it are
    /// deleted (DeleteRecords, retention).
    pub async fn log_start(&self, topic: &str, partition: i32) -> i64 {
        if let Some(topics) = &self.topics {
            return match topics.get_partition_offset(topic, partition as u32).await {
                Ok(Some((_, log_start))) => log_start.max(0),
                _ => 0,
            };
        }
        match &self.wal_indexer {
            Some(indexer) => indexer.segment_index().log_start(topic, partition).await,
            None => 0,
        }
    }

    /// The archives of `segments` that straddle their partition's log start
    /// (a merged archive may: #206), by path, with the log start: a search
    /// reads them from it up.
    pub async fn straddled_log_starts(
        &self,
        segments: &[chronik_storage::segment_index::SegmentMetadata],
    ) -> std::collections::HashMap<String, i64> {
        let mut starts = LogStarts::default();
        let mut out = std::collections::HashMap::new();
        for s in segments {
            let log_start = starts.get(self, &s.topic, s.partition).await;
            if s.min_offset < log_start && log_start <= s.max_offset {
                out.insert(s.object_store_path.clone(), log_start);
            }
        }
        out
    }

    /// HP-1.3: Attach a hot text index so queries merge NRT results with cold hits.
    /// Builder-pattern — call once after construction, before serving.
    pub fn with_hot_text_index(
        mut self,
        hot_text_index: Arc<crate::hot_text_index::HotTextIndex>,
    ) -> Self {
        self.hot_text_index = Some(hot_text_index);
        self
    }

    /// Get the WAL indexer's index base path for querying WAL-created indices
    pub fn get_index_base_path(&self) -> Option<&str> {
        self.index_base_path.as_deref()
    }

    /// The WAL indexer, when running integrated with the server. Used by the
    /// cold search path to enumerate a topic's Tantivy segments and download
    /// them from the object store (the archives the WalIndexer writes are not
    /// reachable via the on-disk `index_base_path`).
    pub fn wal_indexer(&self) -> Option<&Arc<chronik_storage::WalIndexer>> {
        self.wal_indexer.as_ref()
    }

    /// The cache of unpacked archived segments (present with a WAL indexer).
    pub fn cold_cache(&self) -> Option<&Arc<crate::cold_cache::ColdSegmentCache>> {
        self.cold_cache.as_ref()
    }

    /// Create router for the API (standalone mode)
    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            // Health check - only for standalone mode
            .route("/health", get(health_check))
            .route("/metrics", get(metrics_handler))

            // Search endpoints
            .route("/_search", get(search_all).post(search_all))
            .route("/{index}/_search", get(search_index).post(search_index))

            // Document endpoints
            .route("/{index}/_doc/{id}", post(index_document).put(index_document))
            .route("/{index}/_doc/{id}", get(get_document))
            .route("/{index}/_doc/{id}", delete(delete_document))

            // Index management
            .route("/{index}", put(create_index))
            .route("/{index}", delete(delete_index))
            .route("/{index}/_mapping", get(get_mapping))
            .route("/_cat/indices", get(cat_indices))

            .layer(CorsLayer::permissive())
            .with_state(self)
    }

    /// Create router for embedding in another API (no /health to avoid conflicts)
    ///
    /// Use this method when the Search API is being merged into a unified API
    /// that already has its own /health endpoint.
    pub fn router_for_embedding(self: Arc<Self>) -> Router {
        Router::new()
            // Note: No /health here - the parent API provides it
            .route("/metrics", get(metrics_handler))

            // Search endpoints
            .route("/_search", get(search_all).post(search_all))
            .route("/{index}/_search", get(search_index).post(search_index))

            // Document endpoints
            .route("/{index}/_doc/{id}", post(index_document).put(index_document))
            .route("/{index}/_doc/{id}", get(get_document))
            .route("/{index}/_doc/{id}", delete(delete_document))

            // Index management
            .route("/{index}", put(create_index))
            .route("/{index}", delete(delete_index))
            .route("/{index}/_mapping", get(get_mapping))
            .route("/_cat/indices", get(cat_indices))

            .layer(CorsLayer::permissive())
            .with_state(self)
    }

    /// Create an index with mapping
    pub async fn create_index_with_mapping(
        &self,
        index_name: String,
        mapping: IndexMapping,
    ) -> Result<()> {
        if self.indices.contains_key(&index_name) {
            return Err(Error::InvalidInput(format!("Index {} already exists", index_name)));
        }

        // Build schema from mapping
        let mut schema_builder = Schema::builder();
        let mut fields = HashMap::new();

        for (field_name, field_mapping) in &mapping.properties {
            match field_mapping.field_type.as_str() {
                "text" => {
                    let mut options = TEXT;
                    if field_mapping.store.unwrap_or(false) {
                        options = options | STORED;
                    }
                    let field = schema_builder.add_text_field(field_name, options);
                    fields.insert(field_name.clone(), field);
                },
                "keyword" => {
                    let mut options = STRING;
                    if field_mapping.store.unwrap_or(false) {
                        options = options | STORED;
                    }
                    let field = schema_builder.add_text_field(field_name, options);
                    fields.insert(field_name.clone(), field);
                },
                "long" | "integer" => {
                    let mut options = NumericOptions::default();
                    if field_mapping.index.unwrap_or(true) {
                        options = options.set_indexed();
                    }
                    if field_mapping.store.unwrap_or(false) {
                        options = options.set_stored();
                    }
                    let field = schema_builder.add_i64_field(field_name, options);
                    fields.insert(field_name.clone(), field);
                },
                "geo_point" => {
                    // For geo_point, create two f64 fields: field_lat and field_lon
                    let mut lat_options = NumericOptions::default()
                        .set_indexed()
                        .set_fast();
                    let mut lon_options = NumericOptions::default()
                        .set_indexed()
                        .set_fast();
                    
                    if field_mapping.store.unwrap_or(false) {
                        lat_options = lat_options.set_stored();
                        lon_options = lon_options.set_stored();
                    }
                    
                    let lat_field = schema_builder.add_f64_field(&format!("{}_lat", field_name), lat_options);
                    let lon_field = schema_builder.add_f64_field(&format!("{}_lon", field_name), lon_options);
                    
                    // Store both fields in the fields map
                    fields.insert(format!("{}_lat", field_name), lat_field);
                    fields.insert(format!("{}_lon", field_name), lon_field);
                },
                _ => {
                    return Err(Error::InvalidInput(format!(
                        "Unsupported field type: {}",
                        field_mapping.field_type
                    )));
                }
            }
        }

        let schema = schema_builder.build();
        
        // Create index
        let index = Index::create_in_ram(schema.clone());
        chronik_storage::register_analyzer(&index);
        let writer = index.writer(50_000_000)
            .map_err(|e| Error::Internal(format!("Failed to create index writer: {}", e)))?;
        
        let reader = index.reader_builder()
            .reload_policy(tantivy::ReloadPolicy::OnCommitWithDelay)
            .try_into()
            .map_err(|e| Error::Internal(format!("Failed to create index reader: {}", e)))?;

        let state = IndexState {
            index,
            writer: Arc::new(tokio::sync::RwLock::new(writer)),
            reader,
            schema,
            mapping,
        };

        self.indices.insert(index_name, state);
        Ok(())
    }
}