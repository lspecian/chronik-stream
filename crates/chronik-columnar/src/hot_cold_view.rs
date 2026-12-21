//! One query's view of a topic: its hot buffer and its Parquet files, read
//! against one boundary (#201).
//!
//! A topic's rows come from two places: Parquet for what has been flushed,
//! the hot buffer (the WAL) for what has not. The flush registers a Parquet
//! file, then moves the hot buffer's flushed offset past it. A query that
//! listed the files before a flush and read the hot buffer after it saw the
//! flushed records in neither: the Parquet listing is cached for up to a
//! second, and DataFusion plans a union's inputs concurrently, so it did so
//! often (a `COUNT(*)` over a closed offset range went from 1,825 to 933).
//!
//! A query now takes one [`TopicHotSnapshot`] per topic, the first time a
//! scan of the topic asks for it, hot or cold: the hot rows and, per
//! partition, the flushed offset they were read above. The hot scan serves
//! those rows; the Parquet scan serves only rows at or below each bound, from
//! a listing taken at or after the snapshot's flush generation. Each record
//! is then read once: above its partition's bound from the hot side, at or
//! below it from Parquet.
//!
//! The view is a DataFusion session extension, set per query by
//! [`crate::ColumnarQueryEngine`]; a scan without one reads as before.

use std::collections::HashMap;
use std::sync::Arc;

use datafusion::catalog::Session;
use tokio::sync::{Mutex, OnceCell};
use tracing::warn;

use crate::hot_buffer::{HotDataBuffer, TopicHotSnapshot};

/// The per-query snapshots, one per topic, taken on first use.
pub struct HotColdView {
    buffer: Option<Arc<HotDataBuffer>>,
    topics: Mutex<HashMap<String, Arc<OnceCell<Arc<TopicHotSnapshot>>>>>,
}

impl std::fmt::Debug for HotColdView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotColdView").field("has_buffer", &self.buffer.is_some()).finish()
    }
}

impl HotColdView {
    /// A view over `buffer` (`None`: no hot buffer, Parquet is read whole).
    pub fn new(buffer: Option<Arc<HotDataBuffer>>) -> Self {
        Self { buffer, topics: Mutex::new(HashMap::new()) }
    }

    /// The view of the query `state` plans, if it has one.
    pub fn of(state: &dyn Session) -> Option<Arc<Self>> {
        state.config().get_extension::<Self>()
    }

    /// The topic's snapshot for this query, taken now if this is the first
    /// scan of the topic that asks. `None` when there is no enabled hot
    /// buffer: Parquet then serves the topic whole.
    pub async fn topic(&self, topic: &str) -> Option<Arc<TopicHotSnapshot>> {
        let buffer = self.buffer.as_ref().filter(|b| b.is_enabled())?;
        let cell = self.topics.lock().await.entry(topic.to_string()).or_default().clone();
        let snapshot = cell
            .get_or_init(|| async {
                match buffer.snapshot_topic(topic).await {
                    Ok(snapshot) => Arc::new(snapshot),
                    Err(e) => {
                        // As before: hot rows missing, Parquet served whole
                        // (no bounds), and said loudly.
                        warn!("Hot buffer unavailable for '{}': {} — serving cold data only", topic, e);
                        Arc::new(TopicHotSnapshot { table: None, bounds: HashMap::new(), generation: 0 })
                    }
                }
            })
            .await;
        Some(snapshot.clone())
    }

    /// The topic's current flush generation, read before a Parquet listing
    /// so the listing can be told apart from one taken before a flush.
    pub fn flush_generation(&self, topic: &str) -> Option<u64> {
        self.buffer.as_ref().map(|b| b.flush_generation(topic))
    }
}

impl HotColdView {
    /// The topics this query took a snapshot of in which the hot rows start
    /// after a flush (some partition bounded at an offset): their earlier
    /// records are Parquet's. A query that read such a topic without a cold
    /// table, registered only after its first flush, missed them.
    pub async fn flushed_topics(&self) -> Vec<String> {
        let cells: Vec<(String, Arc<OnceCell<Arc<TopicHotSnapshot>>>)> =
            self.topics.lock().await.iter().map(|(t, c)| (t.clone(), c.clone())).collect();
        cells
            .into_iter()
            .filter(|(_, cell)| cell.get().is_some_and(|s| s.bounds.values().any(|&b| b >= 0)))
            .map(|(topic, _)| topic)
            .collect()
    }
}
