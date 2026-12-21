//! `GET /_stats/topics` and `GET /_stats/topics/{topic}`: what this node
//! stores per topic and partition, by layer (#207). See `storage_stats`.

use axum::{extract::Path, http::StatusCode, response::IntoResponse, Json};
use serde_json::json;

use crate::storage_stats;

fn unavailable() -> axum::response::Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": "storage stats are off on this node (CHRONIK_STORAGE_STATS_INTERVAL_SECS=0)" })),
    )
        .into_response()
}

pub async fn all_topics() -> axum::response::Response {
    match storage_stats::snapshot().await {
        Some(s) => Json(s.as_ref().clone()).into_response(),
        None => unavailable(),
    }
}

pub async fn one_topic(Path(topic): Path<String>) -> axum::response::Response {
    let Some(s) = storage_stats::snapshot().await else { return unavailable() };
    match s.topics.iter().find(|t| t.topic == topic) {
        Some(t) => Json(json!({
            "node_id": s.node_id,
            "computed_at_ms": s.computed_at_ms,
            "topic": t,
        }))
        .into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": format!("topic {topic} not found") }))).into_response(),
    }
}
