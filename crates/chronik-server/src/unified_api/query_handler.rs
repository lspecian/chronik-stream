//! Handler for the `/_query` unified query endpoint.
//!
//! Wires the `chronik-query` orchestrator into the unified API by implementing
//! `BackendAdapter` against the real server backends (SearchApi, ColumnarQueryEngine,
//! VectorSearchService, WalManager).

use super::UnifiedApiState;
use axum::{
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chronik_columnar::datafusion::arrow::array::{Int32Array, Int64Array};
use chronik_query::{
    capabilities::TopicCapabilities,
    candidate::Candidate,
    orchestrator::{BackendAdapter, BackendError, QueryOrchestrator},
    plan::QueryPlanner,
    types::*,
};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use datafusion::arrow::array::Array;
use tracing::{debug, warn};

/// Backend adapter that delegates to real server backends.
///
/// Implements `BackendAdapter` by calling into the actual SearchApi,
/// ColumnarQueryEngine, VectorSearchService, and WalManager.
struct ServerBackendAdapter {
    state: UnifiedApiState,
}

impl ServerBackendAdapter {
    /// Fill in `text_preview` for hits that arrived as coordinates only.
    ///
    /// One query covers every hit. Best-effort by design: a missing preview is
    /// the status quo for these hits, so a failure here leaves them as they
    /// were rather than failing a search that did find the right records.
    async fn attach_text_previews(&self, topic: &str, candidates: &mut [Candidate]) {
        if candidates.is_empty() {
            return;
        }
        let Some(engine) = self.state.query_engine.as_ref() else {
            return;
        };

        let sanitized = super::sql_handler::SqlHandler::sanitize_table_name(topic);
        let table = if engine.table_exists(&sanitized).await {
            sanitized
        } else if engine.table_exists(&format!("{}_cold", sanitized)).await {
            format!("{}_cold", sanitized)
        } else if engine.table_exists(&format!("{}_hot", sanitized)).await {
            format!("{}_hot", sanitized)
        } else {
            debug!(topic = %topic, "No SQL table for topic; vector hits keep coordinates only");
            return;
        };

        // An exact pair per hit rather than `_partition IN (..) AND _offset IN
        // (..)`, which would be a cross product and could drag in unrelated
        // rows from other partitions.
        let predicate = candidates
            .iter()
            .map(|c| format!("(_partition = {} AND _offset = {})", c.partition, c.offset))
            .collect::<Vec<_>>()
            .join(" OR ");
        // decode_utf8 yields NULL rather than erroring on a non-UTF-8 payload,
        // so a binary topic degrades to no preview instead of a failed query.
        let sql = format!(
            "SELECT _partition, _offset, decode_utf8(_value) AS _text \
             FROM \"{table}\" WHERE {predicate}"
        );

        let batches = match super::sql_handler::execute_with_cold(&self.state, engine, &sql).await {
            Ok(b) => b,
            Err(e) => {
                debug!(topic = %topic, error = %e, "Could not read text for vector hits");
                return;
            }
        };

        let mut by_coord: std::collections::HashMap<(i32, i64), String> =
            std::collections::HashMap::new();
        for batch in &batches {
            let schema = batch.schema();
            let (Ok(p_idx), Ok(o_idx), Ok(t_idx)) = (
                schema.index_of("_partition"),
                schema.index_of("_offset"),
                schema.index_of("_text"),
            ) else {
                continue;
            };
            let (Some(parts), Some(offs), Some(texts)) = (
                batch.column(p_idx).as_any().downcast_ref::<Int32Array>(),
                batch.column(o_idx).as_any().downcast_ref::<Int64Array>(),
                batch
                    .column(t_idx)
                    .as_any()
                    .downcast_ref::<datafusion::arrow::array::StringArray>(),
            ) else {
                continue;
            };
            for row in 0..batch.num_rows() {
                if texts.is_null(row) {
                    continue;
                }
                by_coord.insert(
                    (parts.value(row), offs.value(row)),
                    texts.value(row).to_string(),
                );
            }
        }

        for c in candidates.iter_mut() {
            if let Some(text) = by_coord.get(&(c.partition, c.offset)) {
                let cleaned = strip_system_fields(text);
                *c = c
                    .clone()
                    .with_text_preview(truncate_preview(&cleaned, PREVIEW_MAX_BYTES));
            }
        }
    }
}

#[async_trait::async_trait]
impl BackendAdapter for ServerBackendAdapter {
    async fn execute_text(
        &self,
        topic: &str,
        query: &str,
        k: usize,
    ) -> Result<Vec<Candidate>, BackendError> {
        #[cfg(feature = "search")]
        {
            // `/_query` fans out and merges each node's answer, so each node
            // searches the partitions it leads (a single node: all of them),
            // through the same search `/{topic}/_search` runs — hot index and
            // archives (see `text_hits`).
            let partitions = match &self.state.query_router {
                Some(router) if !router.all_peers().is_empty() => {
                    router.refresh_partition_map(self.state.metadata_store.as_ref(), topic).await;
                    router.led_partitions(topic).await.map(|led| {
                        let mut led: Vec<i32> = led.into_iter().collect();
                        led.sort_unstable();
                        led
                    })
                }
                _ => None,
            };
            let hits = super::search_handler::text_hits(
                &self.state,
                topic,
                query,
                k,
                super::search_handler::TextScope::Local(partitions),
            )
            .await
            .map_err(BackendError::NotAvailable)?;

            let candidates: Vec<Candidate> = hits
                .into_iter()
                .enumerate()
                .map(|(rank, h)| {
                    let mut c = Candidate::new(
                        topic.to_string(),
                        h.partition,
                        h.offset,
                        QueryMode::Text,
                        h.score as f64,
                        rank,
                    );
                    if h.timestamp > 0 {
                        c = c.with_timestamp(h.timestamp);
                    }
                    if !h.value.is_empty() {
                        let cleaned = strip_system_fields(&h.value);
                        c = c.with_text_preview(truncate_preview(&cleaned, PREVIEW_MAX_BYTES));
                    }
                    c
                })
                .collect();
            debug!(topic = %topic, results = candidates.len(), "Text search completed");
            Ok(candidates)
        }

        #[cfg(not(feature = "search"))]
        {
            debug!(topic = %topic, query = %query, k = k, "Text search not available (search feature disabled)");
            Ok(vec![])
        }
    }

    async fn execute_vector(
        &self,
        topic: &str,
        query: &str,
        k: usize,
    ) -> Result<Vec<Candidate>, BackendError> {
        let manager = self.state.vector_index_manager.as_ref()
            .ok_or_else(|| BackendError::NotAvailable("Vector search not enabled".into()))?;

        let provider = self.state.embedding_provider.as_ref()
            .ok_or_else(|| BackendError::NotAvailable("Embedding provider not configured".into()))?;

        // Embed query text (with cache check)
        let cache_key = chronik_columnar::QueryEmbeddingCache::key(query);
        let query_vector = if let Some(ref cache) = self.state.embedding_cache {
            if let Some(cached) = cache.get(&cache_key).await {
                chronik_monitoring::MetricsRecorder::record_embedding_cache_operation("hit");
                cached
            } else {
                chronik_monitoring::MetricsRecorder::record_embedding_cache_operation("miss");
                let result = provider.embed(query).await
                    .map_err(|e| BackendError::ExecutionFailed(format!("Embedding failed: {}", e)))?;
                let vector = result.vector;
                cache.insert(cache_key, vector.clone()).await;
                chronik_monitoring::MetricsRecorder::update_embedding_cache_size(
                    cache.size().await,
                    cache.memory_bytes().await,
                );
                vector
            }
        } else {
            let result = provider.embed(query).await
                .map_err(|e| BackendError::ExecutionFailed(format!("Embedding failed: {}", e)))?;
            result.vector
        };

        // Search across all partitions of the topic (cold HNSW).
        let raw_results = manager.search_topic(topic, &query_vector, k).await
            .map_err(|e| BackendError::ExecutionFailed(format!("Vector search failed: {}", e)))?;

        // HP-Query: hot vector hits first (brute-force over recent offsets).
        // Dedup by (partition, offset) with hot winning — same semantics as
        // /_vector/:topic/search.
        let mut merged: Vec<(i32, i64, f32)> = Vec::with_capacity(k * 2);
        let mut seen: std::collections::HashSet<(i32, i64)> = std::collections::HashSet::new();
        if let Some(ref hot_idx) = self.state.hot_vector_index {
            match hot_idx.search_topic(topic, &query_vector, k).await {
                Ok(hits) => {
                    for h in hits {
                        if seen.insert((h.partition, h.offset)) {
                            merged.push((h.partition, h.offset, h.distance));
                        }
                    }
                }
                Err(e) => debug!(topic = %topic, "Hot vector search failed: {}", e),
            }
        }
        for (partition, offset, score) in raw_results {
            if seen.insert((partition, offset)) {
                merged.push((partition, offset, score));
            }
        }
        // Distance/score is "lower = more similar" — sort ascending and truncate.
        merged.sort_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal));
        merged.truncate(k);

        let mut candidates: Vec<Candidate> = merged
            .into_iter()
            .enumerate()
            .map(|(rank, (partition, offset, score))| {
                Candidate::new(
                    topic.to_string(),
                    partition,
                    offset,
                    QueryMode::Vector,
                    score as f64,
                    rank,
                )
            })
            .collect();

        // #56: an HNSW index stores vectors and coordinates, no text. Without
        // this a vector hit reaches the caller as a bare (topic, partition,
        // offset) and is unusable for RAG without a second round-trip — and,
        // because RRF flattens both backends into one list with no marker of
        // origin, indistinguishable from a text hit whose content failed to
        // parse. Text hits carry the field, so these must too.
        self.attach_text_previews(topic, &mut candidates).await;

        Ok(candidates)
    }

    async fn execute_sql(
        &self,
        topic: &str,
        sql: &str,
        limit: usize,
    ) -> Result<Vec<Candidate>, BackendError> {
        let engine = self.state.query_engine.as_ref()
            .ok_or_else(|| BackendError::NotAvailable("SQL query engine not enabled".into()))?;

        // SQL table names use sanitized topic names (- and . replaced with _)
        let sanitized = super::sql_handler::SqlHandler::sanitize_table_name(topic);

        // Check if table exists (try base name, then cold, then hot)
        let table_available = engine.table_exists(&sanitized).await
            || engine.table_exists(&format!("{}_cold", sanitized)).await
            || engine.table_exists(&format!("{}_hot", sanitized)).await;

        if !table_available {
            return Err(BackendError::NotAvailable(format!(
                "Table '{}' (sanitized: '{}') not registered", topic, sanitized
            )));
        }

        // Execute SQL query
        let batches = super::sql_handler::execute_with_cold(&self.state, engine, sql).await
            .map_err(|e| BackendError::ExecutionFailed(format!("SQL query failed: {}", e)))?;

        // Convert RecordBatch rows to candidates
        let mut candidates = Vec::new();
        let mut rank = 0;

        for batch in &batches {
            let schema = batch.schema();

            // Try to find offset and partition columns
            // A hit is a record: its coordinates come from the envelope columns
            // the tables expose (`_partition`, `_offset`, `_timestamp`), or the
            // plain names a query may alias them to. They used to be looked up
            // only as `offset` / `partition`, which no table has, so every SQL
            // hit came back as partition 0 at offset = its rank.
            let col = |names: &[&str]| names.iter().find_map(|n| schema.index_of(n).ok());
            let offset_col_idx = col(&["_offset", "offset", "kafka_offset"]);
            let partition_col_idx = col(&["_partition", "partition", "kafka_partition"]);
            let timestamp_col_idx = col(&["_timestamp", "kafka_timestamp"]);
            if batch.num_rows() > 0 && (offset_col_idx.is_none() || partition_col_idx.is_none()) {
                return Err(BackendError::ExecutionFailed(
                    "a /_query SQL source must select _partition and _offset, so each row names its record"
                        .into(),
                ));
            }

            for row_idx in 0..batch.num_rows() {
                if rank >= limit {
                    break;
                }

                let offset = offset_col_idx
                    .and_then(|idx| {
                        let col = batch.column(idx);
                        col.as_any()
                            .downcast_ref::<Int64Array>()
                            .map(|arr| arr.value(row_idx))
                    })
                    .unwrap_or(rank as i64);

                let partition = partition_col_idx
                    .and_then(|idx| {
                        let col = batch.column(idx);
                        col.as_any()
                            .downcast_ref::<Int32Array>()
                            .map(|arr| arr.value(row_idx))
                    })
                    .unwrap_or(0);

                let mut candidate = Candidate::new(
                    topic.to_string(),
                    partition,
                    offset,
                    QueryMode::Sql,
                    1.0, // SQL results are ordered by the query itself
                    rank,
                );

                if let Some(ts_idx) = timestamp_col_idx {
                    let col = batch.column(ts_idx);
                    if let Some(arr) = col.as_any().downcast_ref::<Int64Array>() {
                        candidate = candidate.with_timestamp(arr.value(row_idx));
                    } else if let Some(arr) = col
                        .as_any()
                        .downcast_ref::<datafusion::arrow::array::TimestampMillisecondArray>()
                    {
                        candidate = candidate.with_timestamp(arr.value(row_idx));
                    }
                }

                candidates.push(candidate);
                rank += 1;
            }
        }

        Ok(candidates)
    }

    async fn execute_fetch(
        &self,
        topic: &str,
        partition: i32,
        offset: i64,
        max_bytes: usize,
    ) -> Result<Vec<Candidate>, BackendError> {
        let wal = self.state.wal_manager.as_ref()
            .ok_or_else(|| BackendError::NotAvailable("WAL manager not available".into()))?;

        // Calculate max records from max_bytes (estimate ~512 bytes per record)
        let max_records = (max_bytes / 512).max(1);

        let records = wal.read_from(topic, partition, offset, max_records).await
            .map_err(|e| BackendError::ExecutionFailed(format!("WAL fetch failed: {}", e)))?;

        // What a `read_committed` consumer is given, as search and SQL
        // answer: no transaction marker, no record of an aborted transaction,
        // nothing from the first open transaction on.
        let view = self.state.wal_indexer.as_ref().map(|indexer| indexer.committed_view(topic, partition));
        let shown = |record: &chronik_wal::WalRecord| {
            let chronik_wal::WalRecord::V2 { flags, canonical_data, .. } = record;
            match (&view, chronik_storage::txn_state::BatchHeader::of_wal_payload(*flags, canonical_data)) {
                (Some(view), Some(batch)) => {
                    view.fate_at(batch.producer_id, batch.is_transactional, batch.is_control, batch.base_offset)
                        == chronik_common::txn::Fate::Visible
                }
                _ => true,
            }
        };

        let candidates: Vec<Candidate> = records
            .into_iter()
            .filter(shown)
            .enumerate()
            .map(|(rank, record)| {
                let record_offset = record.get_base_offset();

                

                Candidate::new(
                    topic.to_string(),
                    partition,
                    record_offset,
                    QueryMode::Fetch,
                    1.0,
                    rank,
                )
            })
            .collect();

        Ok(candidates)
    }
}


/// Detect per-topic capabilities from the actual server state.
async fn detect_topic_capabilities(
    state: &UnifiedApiState,
    topic: &str,
) -> TopicCapabilities {
    // What the topic is configured for — the same rules the produce path and
    // the indexer follow. These looked for index directories instead: text
    // only for the layouts from before v2.20 (so every topic reported
    // `text_search: false` and text queries were refused), vector for any
    // topic as soon as a vector manager existed.
    let config = state.metadata_store.get_topic(topic).await.ok().flatten().map(|t| t.config);
    let text_search = {
        #[cfg(feature = "search")]
        {
            state.search_api.is_some() && config.as_ref().is_some_and(|c| c.is_searchable())
        }
        #[cfg(not(feature = "search"))]
        { false }
    };

    let vector_search =
        state.vector_index_manager.is_some() && config.as_ref().is_some_and(|c| c.is_vector_enabled());

    let sql_query = if let Some(engine) = &state.query_engine {
        // SQL tables use sanitized names (e.g., "e2e-logs" → "e2e_logs")
        let sanitized = super::sql_handler::SqlHandler::sanitize_table_name(topic);
        // Check synchronously — table_exists is cheap (DataFusion catalog lookup)
        // We use a blocking check here since we need the result for planning
        tokio::task::block_in_place(|| {
            let handle = tokio::runtime::Handle::current();
            handle.block_on(engine.table_exists(&sanitized))
                || handle.block_on(engine.table_exists(&format!("{}_cold", sanitized)))
                || handle.block_on(engine.table_exists(&format!("{}_hot", sanitized)))
        })
    } else {
        false
    };

    TopicCapabilities {
        topic: topic.to_string(),
        text_search,
        vector_search,
        sql_query,
        fetch: state.wal_manager.is_some(),
    }
}

/// Handle `POST /_query` — unified query endpoint.
pub async fn handle_query(
    State(state): State<UnifiedApiState>,
    headers: axum::http::HeaderMap,
    Json(raw): Json<serde_json::Value>,
) -> axum::response::Response {
    // Record metrics
    chronik_monitoring::MetricsRecorder::record_query_request();

    let request: QueryRequest = match serde_json::from_value(raw.clone()) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "error": e.to_string(), "type": "invalid_request" })),
            )
                .into_response();
        }
    };

    // Every backend answers from this node only: the vector and hot text
    // indexes are per node, and the SQL tables serve the partitions this node
    // leads. In a cluster the request goes to every peer as well (once: a
    // forwarded request carries the depth header and is answered locally) and
    // the answers are merged. A peer that does not answer is named in
    // `incomplete_nodes` instead of being silently missing from the hits.
    let router = match (&state.query_router, super::query_router::is_forwarded_request(&headers)) {
        (Some(router), false) if !router.all_peers().is_empty() => router.clone(),
        _ => {
            return match run_local_query(&state, &request).await {
                Ok(response) => query_response_json(response),
                Err(error) => error,
            };
        }
    };
    let peers = router.all_peers();
    let (local, fan_out) = tokio::join!(
        run_local_query(&state, &request),
        router.fan_out_post::<_, QueryResponse>("/_query", &raw, &peers)
    );
    let mut missing: Vec<String> = fan_out
        .failures
        .iter()
        .map(|f| format!("node {}: {}", f.node_id, f.reason))
        .collect();
    let local = match local {
        Ok(response) => response,
        // The request itself is at fault (a planning or filter error): every
        // node refuses it the same way.
        Err(error) if fan_out.responses.is_empty() => return error,
        Err(_) => {
            missing.push("this node: its local query failed".to_string());
            empty_query_response()
        }
    };
    if !missing.is_empty() {
        warn!(missing = %missing.join("; "), "Serving a partial /_query: some nodes did not answer");
    }
    let mut merged = chronik_query::merge::merge_responses(local, fan_out.responses, request.k);
    merged.incomplete_nodes.extend(missing);
    query_response_json(merged)
}

fn empty_query_response() -> QueryResponse {
    QueryResponse {
        query_id: uuid::Uuid::new_v4().to_string(),
        results: Vec::new(),
        grouped_results: None,
        stats: QueryStats { candidates: 0, ranked: 0, latency_ms: 0, backends: Vec::new() },
        incomplete_nodes: Vec::new(),
    }
}

fn query_response_json(response: QueryResponse) -> axum::response::Response {
    match serde_json::to_value(&response) {
        Ok(json) => (StatusCode::OK, Json(json)).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Failed to serialize query response");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
                "error": "Response serialization failed",
                "type": "internal_error"
            }))).into_response()
        }
    }
}

/// Run `request` against this node's backends.
#[allow(clippy::result_large_err)] // axum error response, built once per failed request
async fn run_local_query(
    state: &UnifiedApiState,
    request: &QueryRequest,
) -> Result<QueryResponse, axum::response::Response> {
    let state = state.clone();

    // Ensure SQL tables are registered (same as /_sql handler does)
    // This registers Parquet files + hot buffer as DataFusion tables
    if let Some(engine) = &state.query_engine {
        let tables: Vec<String> =
            request.sources.iter().map(|s| super::sql_handler::SqlHandler::sanitize_table_name(&s.topic)).collect();
        super::sql_handler::SqlHandler::ensure_topics_registered(&state, engine, Some(&tables)).await;
    }

    // Per-topic capability detection
    let mut capabilities = HashMap::new();
    for source in &request.sources {
        let cap = detect_topic_capabilities(&state, &source.topic).await;
        capabilities.insert(source.topic.clone(), cap);
    }

    // Plan the query
    let plan = match QueryPlanner::plan(request, &capabilities) {
        Ok(plan) => plan,
        Err(e) => {
            chronik_monitoring::MetricsRecorder::record_query_error("planning");
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": e.to_string(),
                    "type": "planning_error"
                })),
            )
                .into_response());
        }
    };

    debug!(
        nodes = plan.nodes.len(),
        k = plan.k,
        "Query plan created"
    );

    // Create orchestrator with shared state
    let adapter = Arc::new(ServerBackendAdapter { state: state.clone() });
    let orchestrator = QueryOrchestrator::new(adapter, state.profile_store.clone())
        .with_feature_logger(state.feature_logger.clone());

    // Execute
    match orchestrator.execute(request, plan).await {
        Ok(response) => {
            chronik_monitoring::MetricsRecorder::record_query_latency(
                std::time::Duration::from_millis(response.stats.latency_ms)
            );
            chronik_monitoring::MetricsRecorder::record_query_candidates(
                response.stats.candidates as u64
            );
            debug!(
                query_id = %response.query_id,
                candidates = response.stats.candidates,
                results = response.stats.ranked,
                latency_ms = response.stats.latency_ms,
                "Query executed"
            );
            Ok(response)
        }
        // A filter the server cannot honour is the caller's to fix, so it is a
        // 400 naming the filter — not a 500, and not the silent 200 it used to
        // be.
        Err(chronik_query::orchestrator::OrchestratorError::UnsupportedFilter(msg)) => {
            chronik_monitoring::MetricsRecorder::record_query_error("unsupported_filter");
            Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": msg,
                    "type": "unsupported_filter"
                })),
            )
                .into_response())
        }
        Err(e) => {
            chronik_monitoring::MetricsRecorder::record_query_error("execution");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": e.to_string(),
                    "type": "execution_error"
                })),
            )
                .into_response())
        }
    }
}

/// Handle `GET /_query/capabilities` — returns per-topic capabilities.
pub async fn handle_capabilities(
    State(state): State<UnifiedApiState>,
) -> impl IntoResponse {
    // Ensure SQL tables are registered so capabilities detection works
    if let Some(engine) = &state.query_engine {
        super::sql_handler::SqlHandler::ensure_topics_registered(&state, engine, Some(&[])).await;
    }

    // List topics from metadata store
    let topics = match state.metadata_store.list_topics().await {
        Ok(topics) => topics,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("Failed to list topics: {}", e)
                })),
            )
                .into_response();
        }
    };

    let mut capabilities = Vec::new();
    for topic_meta in &topics {
        let cap = detect_topic_capabilities(&state, &topic_meta.name).await;
        capabilities.push(cap);
    }

    match serde_json::to_value(&capabilities) {
        Ok(json) => (StatusCode::OK, Json(json)).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Failed to serialize capabilities");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
                "error": "Response serialization failed",
                "type": "internal_error"
            }))).into_response()
        }
    }
}

/// How much of a record's text a hit carries back as a preview, in bytes.
const PREVIEW_MAX_BYTES: usize = 300;

/// Cut a preview to at most `max` bytes without splitting a character.
///
/// `&text[..max]` panics when `max` lands inside a multi-byte character, and
/// `len()` counts bytes — so any accented, CJK or emoji text whose 300th byte
/// falls mid-character took down the request. A preview is a courtesy field;
/// it must not be able to fail the query it decorates.
fn truncate_preview(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Strip internal system fields (prefixed with _) from a JSON string for cleaner previews.
fn strip_system_fields(text: &str) -> String {
    if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(text) {
        if let Some(obj) = json.as_object_mut() {
            obj.retain(|k, _| !k.starts_with('_'));
            return serde_json::to_string(obj).unwrap_or_else(|_| text.to_string());
        }
    }
    text.to_string()
}

/// Handle `GET /_query/profiles` — returns available ranking profiles.
pub async fn handle_profiles(
    State(state): State<UnifiedApiState>,
) -> impl IntoResponse {
    let names = state.profile_store.list().await;

    #[derive(Serialize)]
    struct ProfileInfo {
        name: String,
        weights: HashMap<String, f64>,
    }

    let mut profiles = Vec::new();
    for name in names {
        let profile = state.profile_store.get(&name).await;
        profiles.push(ProfileInfo {
            name: profile.name,
            weights: profile.weights,
        });
    }

    match serde_json::to_value(&profiles) {
        Ok(json) => (StatusCode::OK, Json(json)).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Failed to serialize profiles");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({
                "error": "Response serialization failed",
                "type": "internal_error"
            }))).into_response()
        }
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    /// The reason this helper exists. `&text[..300]` panics when byte 300 is
    /// inside a character, and `len()` counts bytes — so a preview containing
    /// any accented, CJK or emoji text near the cut took the request down.
    #[test]
    fn a_multibyte_character_on_the_boundary_does_not_panic() {
        // 'é' is two bytes, spanning 299..301, so 300 is not a char boundary.
        let text = format!("{}é", "a".repeat(299));
        assert_eq!(text.len(), 301);
        assert!(!text.is_char_boundary(300));

        let out = truncate_preview(&text, 300);
        assert_eq!(out, format!("{}...", "a".repeat(299)));
    }

    /// Characters wider than two bytes have to back up further.
    #[test]
    fn a_four_byte_character_backs_up_to_the_last_boundary() {
        // "😀" is four bytes at 298..302.
        let text = format!("{}😀tail", "a".repeat(298));
        let out = truncate_preview(&text, 300);
        assert_eq!(out, format!("{}...", "a".repeat(298)));
    }

    #[test]
    fn text_within_the_limit_is_returned_whole_and_unmarked() {
        assert_eq!(truncate_preview("short", 300), "short");
        let exact = "a".repeat(300);
        assert_eq!(truncate_preview(&exact, 300), exact);
    }

    #[test]
    fn ascii_is_cut_at_the_limit_and_marked() {
        let text = "a".repeat(400);
        let out = truncate_preview(&text, 300);
        assert_eq!(out, format!("{}...", "a".repeat(300)));
    }

    /// A single character longer than the budget leaves nothing to keep; the
    /// loop must terminate at 0 rather than run past it.
    #[test]
    fn a_limit_inside_the_first_character_yields_just_the_marker() {
        assert_eq!(truncate_preview("😀😀", 2), "...");
    }
}
