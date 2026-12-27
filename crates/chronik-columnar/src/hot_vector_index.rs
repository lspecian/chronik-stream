//! In-memory vector index shadowing the WAL tail for near-real-time ANN search.
//!
//! See `docs/ROADMAP_HOT_PATH.md` (HP-2.1) for the full design.
//!
//! The hot vector path is purely in-memory. Storage is a linear `Vec<(offset,
//! vector)>` per `(topic, partition)`. For the expected Phase 2 working set
//! (≤ 50K vectors per partition) a brute-force top-k scan is faster to
//! maintain than an incrementally-built HNSW graph, and the latency fits
//! comfortably inside the overall freshness budget.
//!
//! Single-embed guarantee: the partition also stores a `HashMap<offset →
//! index into vectors>` so the WalIndexer can look up a cached embedding
//! before making a fresh embedding call when committing to cold HNSW.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dashmap::DashMap;
use tokio::sync::RwLock;
use tracing::{trace, warn};

use crate::vector_cuts::CutLog;

/// Distance metric for the hot vector index. Mirrors
/// `vector_index::DistanceMetric` but is re-declared locally so the hot path
/// crate has no cross-module dependency.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HotDistanceMetric {
    Euclidean,
    Cosine,
    DotProduct,
}

impl From<crate::vector_index::DistanceMetric> for HotDistanceMetric {
    fn from(metric: crate::vector_index::DistanceMetric) -> Self {
        match metric {
            crate::vector_index::DistanceMetric::Euclidean => Self::Euclidean,
            crate::vector_index::DistanceMetric::Cosine => Self::Cosine,
            crate::vector_index::DistanceMetric::DotProduct => Self::DotProduct,
        }
    }
}

impl HotDistanceMetric {
    #[inline]
    fn score(self, a: &[f32], b: &[f32]) -> f32 {
        match self {
            HotDistanceMetric::Euclidean => {
                // Return as distance (smaller = more similar); invert to score later.
                let sum: f32 = a
                    .iter()
                    .zip(b.iter())
                    .map(|(x, y)| (x - y).powi(2))
                    .sum();
                sum.sqrt()
            }
            HotDistanceMetric::Cosine => {
                let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
                let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
                let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
                if na == 0.0 || nb == 0.0 {
                    1.0
                } else {
                    1.0 - (dot / (na * nb))
                }
            }
            HotDistanceMetric::DotProduct => {
                // Negate so lower == better (consistent with distance semantics).
                -a.iter().zip(b.iter()).map(|(x, y)| x * y).sum::<f32>()
            }
        }
    }
}

/// A hit produced by searching the hot vector index.
#[derive(Debug, Clone)]
pub struct HotVectorHit {
    pub topic: String,
    pub partition: i32,
    pub offset: i64,
    /// Lower = more similar. Convert to a score at the edge if needed.
    pub distance: f32,
}

/// Configuration for the hot vector index.
#[derive(Debug, Clone)]
pub struct HotVectorConfig {
    /// Vectors a partition holds that the indexer's vector index does not
    /// (`CHRONIK_HOT_VECTOR_MAX_VECTORS`): at it the partition asks the
    /// indexer to archive it now (the pressure hook).
    pub max_vectors_per_partition: usize,
    /// The memory bound per partition (`CHRONIK_HOT_VECTOR_HARD_MAX_VECTORS`,
    /// default 10x the above): past it the oldest are dropped, unsearchable
    /// until the indexer embeds them. Nothing else drops a vector the
    /// indexer's index does not hold.
    pub hard_max_vectors_per_partition: usize,
}

impl Default for HotVectorConfig {
    fn default() -> Self {
        Self {
            max_vectors_per_partition: 50_000,
            hard_max_vectors_per_partition: 500_000,
        }
    }
}

/// Per-partition in-memory vector store.
struct HotVectorPartition {
    topic: String,
    partition: i32,
    config: HotVectorConfig,
    /// The length of every vector of the partition: that of the first one
    /// added (a topic's model decides it, so topics differ).
    dimensions: Option<usize>,
    /// (offset, vector) pairs kept in insertion order.
    vectors: Vec<(i64, Vec<f32>)>,
    /// offset → index into `vectors` for O(1) lookup + dedup.
    offset_to_index: HashMap<i64, usize>,
    min_offset: Option<i64>,
    max_offset: Option<i64>,
    /// Offsets up to here are in the indexer's vector index (see
    /// [`HotVectorIndex::evict_up_to`]): a vector for one of them arriving
    /// late is not kept a second time.
    covered_up_to: Option<i64>,
    /// Whether the last trim dropped vectors past the hard cap (warned once
    /// per spell).
    dropping: bool,
    /// This partition's size, as reported to `chronik_memory_bytes`.
    memory: chronik_monitoring::heap::Reported,
}

impl HotVectorPartition {
    /// Report the bytes the vectors hold: each vector's floats, its slot in
    /// `vectors` and its entry in `offset_to_index`.
    fn report(&mut self) {
        let per = self.dimensions.unwrap_or(0) * std::mem::size_of::<f32>()
            + std::mem::size_of::<(i64, Vec<f32>)>()
            + 2 * std::mem::size_of::<i64>();
        self.memory.set(self.vectors.len() * per);
    }

    fn new(topic: String, partition: i32, config: HotVectorConfig) -> Self {
        Self {
            topic,
            partition,
            dimensions: None,
            vectors: Vec::new(),
            offset_to_index: HashMap::new(),
            min_offset: None,
            max_offset: None,
            covered_up_to: None,
            dropping: false,
            memory: chronik_monitoring::heap::Reported::new(chronik_monitoring::heap::Part::HotVector),
            config,
        }
    }

    /// Whether the vector was added (not a duplicate, nor of an offset the
    /// indexer's index holds).
    fn add(&mut self, offset: i64, vector: Vec<f32>) -> Result<bool> {
        let dims = *self.dimensions.get_or_insert(vector.len());
        if vector.len() != dims {
            return Err(anyhow!(
                "hot vector dim mismatch for {}-{}: expected {}, got {}",
                self.topic,
                self.partition,
                dims,
                vector.len()
            ));
        }
        // Dedup — if we already have this offset, drop the duplicate; and
        // one the indexer's index holds already.
        if self.offset_to_index.contains_key(&offset) || self.covered_up_to.is_some_and(|c| offset <= c) {
            return Ok(false);
        }
        let idx = self.vectors.len();
        self.vectors.push((offset, vector));
        self.offset_to_index.insert(offset, idx);
        self.min_offset = Some(self.min_offset.map_or(offset, |o| o.min(offset)));
        self.max_offset = Some(self.max_offset.map_or(offset, |o| o.max(offset)));
        self.report();
        Ok(true)
    }

    fn get_cached(&self, offset: i64) -> Option<&[f32]> {
        self.offset_to_index
            .get(&offset)
            .and_then(|i| self.vectors.get(*i).map(|(_, v)| v.as_slice()))
    }

    /// Brute-force top-k search. At 50K vectors × 1536 dims this is ~10ms on
    /// a modern CPU — fine for the hot path's latency budget.
    fn search(&self, query: &[f32], k: usize, metric: HotDistanceMetric) -> Result<Vec<HotVectorHit>> {
        if let Some(dims) = self.dimensions.filter(|d| *d != query.len()) {
            return Err(anyhow!(
                "query dim mismatch for {}-{}: expected {}, got {}",
                self.topic,
                self.partition,
                dims,
                query.len()
            ));
        }
        if k == 0 || self.vectors.is_empty() {
            return Ok(Vec::new());
        }

        // Keep a top-k heap by distance (min-distance == best).
        let mut hits: Vec<HotVectorHit> = self
            .vectors
            .iter()
            .map(|(offset, v)| HotVectorHit {
                topic: self.topic.clone(),
                partition: self.partition,
                offset: *offset,
                distance: metric.score(query, v),
            })
            .collect();
        hits.sort_by(|a, b| {
            a.distance
                .partial_cmp(&b.distance)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(k);
        Ok(hits)
    }

    /// The indexer's vector index holds every offset up to `threshold`:
    /// drop their vectors, and keep none arriving for them later. Rebuilds
    /// the linear vec in place — O(n) but bounded by the hard cap.
    fn evict_up_to(&mut self, threshold: i64) -> usize {
        self.covered_up_to = Some(self.covered_up_to.map_or(threshold, |c| c.max(threshold)));
        self.keep(|offset| offset > threshold)
    }

    /// Drop all vectors with offset ≥ `end` (the log was cut back there).
    /// The offsets from `end` on are other records' now, not covered.
    fn drop_from(&mut self, end: i64) -> usize {
        self.covered_up_to = self.covered_up_to.map(|c| c.min(end - 1));
        self.keep(|offset| offset < end)
    }

    fn keep(&mut self, keep: impl Fn(i64) -> bool) -> usize {
        let before = self.vectors.len();
        if before == 0 {
            return 0;
        }
        let mut new_vecs: Vec<(i64, Vec<f32>)> = Vec::with_capacity(before);
        let mut new_map: HashMap<i64, usize> = HashMap::with_capacity(before);
        let mut new_min: Option<i64> = None;
        let mut new_max: Option<i64> = None;
        for (offset, vec) in self.vectors.drain(..) {
            if !keep(offset) {
                continue;
            }
            new_map.insert(offset, new_vecs.len());
            new_min = Some(new_min.map_or(offset, |o| o.min(offset)));
            new_max = Some(new_max.map_or(offset, |o| o.max(offset)));
            new_vecs.push((offset, vec));
        }
        self.vectors = new_vecs;
        self.offset_to_index = new_map;
        self.min_offset = new_min;
        self.max_offset = new_max;
        if self.vectors.is_empty() {
            self.dimensions = None;
        }
        self.report();
        before - self.vectors.len()
    }

    /// Past the hard cap, keep only the most recent
    /// `hard_max_vectors_per_partition` vectors. Every vector held is one the
    /// indexer's index lacks (it evicts what that index holds), so what this
    /// drops is unsearchable until the indexer embeds it.
    fn trim_to_capacity(&mut self) -> usize {
        let cap = self.config.hard_max_vectors_per_partition;
        if self.vectors.len() <= cap {
            self.dropping = false;
            return 0;
        }
        let mut offsets: Vec<i64> = self.vectors.iter().map(|(o, _)| *o).collect();
        let over = offsets.len() - cap;
        let (_, threshold, _) = offsets.select_nth_unstable(over - 1);
        let threshold = *threshold;
        let dropped = self.keep(|offset| offset > threshold);
        chronik_monitoring::MetricsRecorder::record_hot_vector_dropped_full(dropped as u64);
        if !self.dropping {
            warn!(
                topic = %self.topic,
                partition = self.partition,
                dropped,
                cap,
                "hot vector index full: vectors the vector index does not hold yet dropped, 
                 unsearchable until the indexer embeds them (CHRONIK_HOT_VECTOR_HARD_MAX_VECTORS)"
            );
        }
        self.dropping = true;
        dropped
    }

    /// Whether the partition holds enough vectors the indexer's index lacks
    /// that it should be archived now.
    fn under_pressure(&self) -> bool {
        self.vectors.len() >= self.config.max_vectors_per_partition
    }
}

/// Per-(topic, partition) in-memory vector store for near-real-time ANN.
pub struct HotVectorIndex {
    partitions: DashMap<(String, i32), Arc<RwLock<HotVectorPartition>>>,
    config: HotVectorConfig,
    /// What truncations and topic deletions removed, for embeds in flight
    /// across them (see `vector_cuts`). A cut is recorded before it removes;
    /// an add reads it under its partition's lock.
    cuts: std::sync::Mutex<CutLog>,
    /// Called with a partition holding `max_vectors_per_partition` vectors or
    /// more: the server asks the indexer to archive it now, so they reach the
    /// vector index before the hard cap drops any.
    pressure: std::sync::OnceLock<PressureHook>,
}

/// See [`HotVectorIndex::set_pressure_hook`].
pub type PressureHook = Box<dyn Fn(&str, i32) + Send + Sync>;

impl HotVectorIndex {
    pub fn new(config: HotVectorConfig) -> Self {
        Self {
            partitions: DashMap::new(),
            config,
            cuts: std::sync::Mutex::new(CutLog::default()),
            pressure: std::sync::OnceLock::new(),
        }
    }

    /// What to call when a partition holds `max_vectors_per_partition`
    /// vectors the indexer's index lacks (set once).
    pub fn set_pressure_hook(&self, hook: PressureHook) {
        let _ = self.pressure.set(hook);
    }

    pub fn config(&self) -> &HotVectorConfig {
        &self.config
    }

    fn get_or_create(
        &self,
        topic: &str,
        partition: i32,
    ) -> Arc<RwLock<HotVectorPartition>> {
        if let Some(e) = self.partitions.get(&(topic.to_string(), partition)) {
            return e.clone();
        }
        let p = HotVectorPartition::new(topic.to_string(), partition, self.config.clone());
        let arc = Arc::new(RwLock::new(p));
        self.partitions
            .insert((topic.to_string(), partition), arc.clone());
        arc
    }

    pub async fn add_vector(
        &self,
        topic: &str,
        partition: i32,
        offset: i64,
        vector: Vec<f32>,
    ) -> Result<()> {
        let part = self.get_or_create(topic, partition);
        let mut guard = part.write().await;
        guard.add(offset, vector)?;
        Ok(())
    }

    /// The mark to take when a record is handed over for embedding, for
    /// [`Self::add_vector_since`].
    pub fn cut_mark(&self, topic: &str) -> u64 {
        self.cuts.lock().unwrap_or_else(|e| e.into_inner()).mark(topic)
    }

    /// Add the vector of a record handed over when the topic's mark was
    /// `mark`. Returns false, adding nothing, when the partition was cut back
    /// to its offset or below since then, or the topic deleted: the record it
    /// was made from is gone.
    pub async fn add_vector_since(
        &self,
        topic: &str,
        partition: i32,
        offset: i64,
        vector: Vec<f32>,
        mark: u64,
    ) -> Result<bool> {
        let cut_away = || {
            let cut = self.cuts.lock().unwrap_or_else(|e| e.into_inner()).cut_since(topic, partition, mark);
            cut.is_some_and(|from| offset >= from)
        };
        // Before the partition is looked up, so a deleted topic gets no
        // empty partition back; and again under its lock, which a cut takes
        // to remove: either it sees this vector or this sees it.
        if cut_away() {
            return Ok(false);
        }
        let part = self.get_or_create(topic, partition);
        let mut guard = part.write().await;
        if cut_away() {
            return Ok(false);
        }
        let added = guard.add(offset, vector)?;
        let pressed = guard.under_pressure();
        drop(guard);
        if pressed {
            if let Some(hook) = self.pressure.get() {
                hook(topic, partition);
            }
        }
        Ok(added)
    }

    /// The partition's log was cut back to `end` (a follower discarding a
    /// divergent tail): drop the vectors at or above it, so they are neither
    /// found nor taken over into the cold index for the records written
    /// there next. Returns how many were dropped.
    pub async fn truncate(&self, topic: &str, partition: i32, end: i64) -> usize {
        self.cuts.lock().unwrap_or_else(|e| e.into_inner()).record(topic, Some(partition), end);
        let Some(part) = self.partitions.get(&(topic.to_string(), partition)).map(|e| e.clone()) else {
            return 0;
        };
        let dropped = part.write().await.drop_from(end);
        if dropped > 0 {
            chronik_monitoring::MetricsRecorder::record_hot_vector_evict(dropped as u64);
        }
        dropped
    }

    /// The topic was deleted: drop its partitions. A topic created again
    /// under the name starts empty.
    pub fn forget_topic(&self, topic: &str) {
        self.cuts.lock().unwrap_or_else(|e| e.into_inner()).record(topic, None, 0);
        self.partitions.retain(|key, _| key.0 != topic);
    }

    pub async fn add_batch(
        &self,
        topic: &str,
        partition: i32,
        entries: Vec<(i64, Vec<f32>)>,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let part = self.get_or_create(topic, partition);
        let mut guard = part.write().await;
        for (offset, vec) in entries {
            guard.add(offset, vec)?;
        }
        Ok(())
    }

    /// HP-2.6: Single-embed guarantee — look up a cached vector so WalIndexer
    /// can reuse it instead of re-calling the embedding provider. Returns
    /// `None` if the offset was never embedded via the hot path (dropped on
    /// overflow, embedder error, etc.); WalIndexer then embeds from scratch.
    pub async fn get_cached_vector(
        &self,
        topic: &str,
        partition: i32,
        offset: i64,
    ) -> Option<Vec<f32>> {
        let entry = self.partitions.get(&(topic.to_string(), partition))?;
        let part = entry.clone();
        drop(entry);
        let guard = part.read().await;
        guard.get_cached(offset).map(|v| v.to_vec())
    }

    pub async fn search_partition(
        &self,
        topic: &str,
        partition: i32,
        query: &[f32],
        k: usize,
        metric: HotDistanceMetric,
    ) -> Result<Vec<HotVectorHit>> {
        let Some(entry) = self.partitions.get(&(topic.to_string(), partition)) else {
            return Ok(Vec::new());
        };
        let part = entry.clone();
        drop(entry);
        let guard = part.read().await;
        let start = std::time::Instant::now();
        let result = guard.search(query, k, metric);
        chronik_monitoring::MetricsRecorder::record_hot_vector_search(start.elapsed());
        result
    }

    /// Search every partition of a topic and return the merged top-k, by
    /// `metric`: the one the topic's indexed vectors are searched by, so hot
    /// and indexed distances compare (see `VectorIndexManager::topic_metric`).
    pub async fn search_topic(
        &self,
        topic: &str,
        query: &[f32],
        k: usize,
        metric: HotDistanceMetric,
    ) -> Result<Vec<HotVectorHit>> {
        let keys: Vec<(String, i32)> = self
            .partitions
            .iter()
            .filter(|e| e.key().0 == topic)
            .map(|e| e.key().clone())
            .collect();
        let mut all = Vec::new();
        for (t, p) in keys {
            match self.search_partition(&t, p, query, k, metric).await {
                Ok(mut hits) => all.append(&mut hits),
                Err(e) => trace!(%t, p, "hot vector search_partition error: {}", e),
            }
        }
        all.sort_by(|a, b| {
            a.distance
                .partial_cmp(&b.distance)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        all.truncate(k);
        Ok(all)
    }

    /// Drop offsets ≤ threshold for (topic, partition). Called by WalIndexer
    /// after cold HNSW commit via the `ColdFlushListener` wiring (HP-2.6).
    pub async fn evict_up_to(
        &self,
        topic: &str,
        partition: i32,
        threshold: i64,
    ) -> Result<usize> {
        let Some(entry) = self.partitions.get(&(topic.to_string(), partition)) else {
            return Ok(0);
        };
        let part = entry.clone();
        drop(entry);
        let mut guard = part.write().await;
        let evicted = guard.evict_up_to(threshold);
        if evicted > 0 {
            chronik_monitoring::MetricsRecorder::record_hot_vector_evict(evicted as u64);
        }
        Ok(evicted)
    }

    /// Background-timer hook: trim every partition to the hard cap
    /// (`hard_max_vectors_per_partition`).
    /// Unlike the hot text path, the vector store has no hidden tombstones, so
    /// trimming alone is sufficient — no hard reset needed.
    pub async fn trim_all(&self) -> Result<()> {
        let keys: Vec<(String, i32)> = self
            .partitions
            .iter()
            .map(|e| e.key().clone())
            .collect();
        for (topic, partition) in keys {
            if let Some(entry) = self.partitions.get(&(topic.clone(), partition)) {
                let part = entry.clone();
                drop(entry);
                let mut guard = part.write().await;
                let trimmed = guard.trim_to_capacity();
                if trimmed > 0 {
                    trace!(%topic, partition, trimmed, "hot vector: trimmed on commit");
                }
            }
        }
        Ok(())
    }

    /// Spawn a detached trim timer. Returned JoinHandle can be aborted on
    /// shutdown but is usually left to the runtime.
    pub fn start_trim_timer(
        self: Arc<Self>,
        interval: std::time::Duration,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // skip the immediate tick
            loop {
                ticker.tick().await;
                if let Err(e) = self.trim_all().await {
                    warn!("hot vector trim_all failed: {}", e);
                }
            }
        })
    }

    pub async fn vector_count(&self, topic: &str, partition: i32) -> usize {
        let Some(entry) = self.partitions.get(&(topic.to_string(), partition)) else {
            return 0;
        };
        let part = entry.clone();
        drop(entry);
        let guard = part.read().await;
        guard.vectors.len()
    }

    pub fn partition_keys(&self) -> Vec<(String, i32)> {
        self.partitions.iter().map(|e| e.key().clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> HotVectorConfig {
        HotVectorConfig {
            max_vectors_per_partition: 100,
            hard_max_vectors_per_partition: 1000,
        }
    }

    fn v(values: &[f32]) -> Vec<f32> {
        values.to_vec()
    }

    #[tokio::test]
    async fn insert_and_search_single_partition() {
        let idx = HotVectorIndex::new(cfg());
        idx.add_vector("t", 0, 0, v(&[1.0, 0.0, 0.0])).await.unwrap();
        idx.add_vector("t", 0, 1, v(&[0.0, 1.0, 0.0])).await.unwrap();
        idx.add_vector("t", 0, 2, v(&[0.9, 0.1, 0.0])).await.unwrap();

        // Query close to offset 0.
        let hits = idx
            .search_partition("t", 0, &v(&[1.0, 0.0, 0.0]), 2, HotDistanceMetric::Cosine)
            .await
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].offset, 0);
        assert_eq!(hits[1].offset, 2);
    }

    #[tokio::test]
    async fn dedup_by_offset() {
        let idx = HotVectorIndex::new(cfg());
        idx.add_vector("t", 0, 0, v(&[1.0, 0.0])).await.unwrap();
        idx.add_vector("t", 0, 0, v(&[0.0, 1.0])).await.unwrap();
        assert_eq!(idx.vector_count("t", 0).await, 1);
    }

    #[tokio::test]
    async fn single_embed_cache_lookup() {
        let idx = HotVectorIndex::new(cfg());
        idx.add_vector("t", 0, 42, v(&[0.3, 0.4])).await.unwrap();
        let hit = idx.get_cached_vector("t", 0, 42).await;
        assert_eq!(hit, Some(vec![0.3, 0.4]));
        assert!(idx.get_cached_vector("t", 0, 43).await.is_none());
    }

    #[tokio::test]
    async fn evict_drops_old_offsets() {
        let idx = HotVectorIndex::new(cfg());
        for i in 0..10 {
            idx.add_vector("t", 0, i, v(&[i as f32, 0.0]))
                .await
                .unwrap();
        }
        assert_eq!(idx.vector_count("t", 0).await, 10);
        let evicted = idx.evict_up_to("t", 0, 4).await.unwrap();
        assert_eq!(evicted, 5);
        assert_eq!(idx.vector_count("t", 0).await, 5);
        assert!(idx.get_cached_vector("t", 0, 3).await.is_none());
        assert!(idx.get_cached_vector("t", 0, 5).await.is_some());
    }

    #[tokio::test]
    async fn trim_all_caps_vector_count() {
        let idx = HotVectorIndex::new(HotVectorConfig {
            max_vectors_per_partition: 5,
            hard_max_vectors_per_partition: 5,
        });
        for i in 0..50 {
            idx.add_vector("t", 0, i, v(&[i as f32, 0.0]))
                .await
                .unwrap();
        }
        assert_eq!(idx.vector_count("t", 0).await, 50);
        idx.trim_all().await.unwrap();
        assert_eq!(idx.vector_count("t", 0).await, 5);
        assert!(idx.get_cached_vector("t", 0, 44).await.is_none());
        assert!(idx.get_cached_vector("t", 0, 45).await.is_some(), "the newest five stay");
    }

    /// Records without text leave gaps in the offsets: the hard cap keeps a
    /// number of vectors, not a range of offsets.
    #[tokio::test]
    async fn the_hard_cap_keeps_the_newest_vectors_across_gaps() {
        let idx = HotVectorIndex::new(HotVectorConfig { hard_max_vectors_per_partition: 3, ..cfg() });
        for o in [0, 10, 20, 30, 40] {
            idx.add_vector("t", 0, o, v(&[1.0, 0.0])).await.unwrap();
        }
        idx.trim_all().await.unwrap();
        assert_eq!(idx.vector_count("t", 0).await, 3);
        assert!(idx.get_cached_vector("t", 0, 20).await.is_some());
        assert!(idx.get_cached_vector("t", 0, 10).await.is_none());
    }

    /// Below the hard cap nothing is trimmed, however many the soft cap is
    /// exceeded by: those vectors are not in the vector index yet. The
    /// partition asks to be archived instead.
    #[tokio::test]
    async fn past_the_soft_cap_vectors_stay_and_the_partition_asks_to_be_archived() {
        let idx = HotVectorIndex::new(HotVectorConfig { max_vectors_per_partition: 3, ..cfg() });
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        idx.set_pressure_hook(Box::new(move |topic, partition| {
            assert_eq!((topic, partition), ("t", 0));
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        for o in 0..10 {
            idx.add_vector_since("t", 0, o, v(&[1.0, 0.0]), 0).await.unwrap();
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::Relaxed), 8, "from the third vector on");
        idx.trim_all().await.unwrap();
        assert_eq!(idx.vector_count("t", 0).await, 10);
    }

    /// Once the vector index holds offsets, a vector arriving late for one of
    /// them is not kept again; after a cut below them it is again.
    #[tokio::test]
    async fn offsets_the_vector_index_holds_are_not_added_again() {
        let idx = HotVectorIndex::new(cfg());
        idx.add_vector("t", 0, 0, v(&[1.0, 0.0])).await.unwrap();
        idx.evict_up_to("t", 0, 5).await.unwrap();
        assert!(!idx.add_vector_since("t", 0, 3, v(&[1.0, 0.0]), idx.cut_mark("t")).await.unwrap());
        assert!(idx.add_vector_since("t", 0, 6, v(&[1.0, 0.0]), idx.cut_mark("t")).await.unwrap());
        idx.truncate("t", 0, 2).await;
        assert!(idx.add_vector_since("t", 0, 3, v(&[1.0, 0.0]), idx.cut_mark("t")).await.unwrap(), "offset 3 is another record now");
    }

    #[tokio::test]
    async fn search_topic_merges_partitions() {
        let idx = HotVectorIndex::new(cfg());
        idx.add_vector("t", 0, 0, v(&[1.0, 0.0])).await.unwrap();
        idx.add_vector("t", 1, 0, v(&[0.99, 0.0])).await.unwrap();
        idx.add_vector("t", 2, 0, v(&[0.0, 1.0])).await.unwrap();

        let hits = idx.search_topic("t", &v(&[1.0, 0.0]), 2, HotDistanceMetric::Cosine).await.unwrap();
        assert_eq!(hits.len(), 2);
        // The two closest should be partition 0 offset 0 and partition 1 offset 0.
        let parts: std::collections::HashSet<i32> = hits.iter().map(|h| h.partition).collect();
        assert!(parts.contains(&0));
        assert!(parts.contains(&1));
    }

    #[tokio::test]
    async fn dim_mismatch_is_rejected() {
        let idx = HotVectorIndex::new(cfg());
        idx.add_vector("t", 0, 1, v(&[1.0, 0.0, 0.0])).await.unwrap();
        let err = idx.add_vector("t", 0, 0, v(&[1.0, 0.0])).await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn missing_partition_returns_empty() {
        let idx = HotVectorIndex::new(cfg());
        let hits = idx
            .search_partition("nope", 0, &v(&[1.0, 0.0]), 5, HotDistanceMetric::Cosine)
            .await
            .unwrap();
        assert!(hits.is_empty());
        assert_eq!(idx.evict_up_to("nope", 0, 10).await.unwrap(), 0);
        assert!(idx.get_cached_vector("nope", 0, 0).await.is_none());
    }

    /// A follower truncation: the vectors from the cut on go, and one still
    /// being embedded for a discarded record is refused when it arrives.
    #[tokio::test]
    async fn a_cut_drops_the_vectors_from_its_offset_on_and_refuses_late_ones() {
        let idx = HotVectorIndex::new(cfg());
        for o in 0..10 {
            // Offset 3 of partition 0 is still being embedded.
            if o != 3 {
                idx.add_vector("t", 0, o, v(&[1.0, o as f32])).await.unwrap();
            }
            idx.add_vector("t", 1, o, v(&[1.0, o as f32])).await.unwrap();
        }
        let before = idx.cut_mark("t");

        assert_eq!(idx.truncate("t", 0, 6).await, 4);
        assert_eq!(idx.truncate("t", 0, 6).await, 0, "idempotent");
        assert_eq!(idx.truncate("nope", 0, 6).await, 0);
        assert_eq!(idx.vector_count("t", 0).await, 5);
        assert_eq!(idx.vector_count("t", 1).await, 10, "other partitions untouched");
        assert!(idx.get_cached_vector("t", 0, 5).await.is_some());
        assert!(idx.get_cached_vector("t", 0, 6).await.is_none());
        let hits = idx.search_partition("t", 0, &v(&[1.0, 9.0]), 10, HotDistanceMetric::Cosine).await.unwrap();
        assert!(hits.iter().all(|h| h.offset < 6), "{:?}", hits.iter().map(|h| h.offset).collect::<Vec<_>>());

        // Handed over before the cut, embedded after it.
        assert!(!idx.add_vector_since("t", 0, 7, v(&[0.0, 1.0]), before).await.unwrap());
        assert!(idx.add_vector_since("t", 0, 3, v(&[0.0, 1.0]), before).await.unwrap(), "below the cut");
        assert!(idx.add_vector_since("t", 1, 12, v(&[0.0, 1.0]), before).await.unwrap(), "another partition");
        assert!(idx.get_cached_vector("t", 0, 7).await.is_none());
        // Handed over after it: the leader's record at that offset.
        assert!(idx.add_vector_since("t", 0, 7, v(&[0.0, 1.0]), idx.cut_mark("t")).await.unwrap());
        assert_eq!(idx.get_cached_vector("t", 0, 7).await, Some(v(&[0.0, 1.0])));
    }

    /// A deleted topic's vectors were found by searches of a topic created
    /// again under the name, and taken over by the indexer for its records.
    #[tokio::test]
    async fn a_deleted_topic_is_forgotten_and_nothing_embedded_for_it_comes_back() {
        let idx = HotVectorIndex::new(cfg());
        for p in 0..3 {
            idx.add_vector("t", p, 0, v(&[1.0, 0.0])).await.unwrap();
        }
        idx.add_vector("t2", 0, 0, v(&[1.0, 0.0])).await.unwrap();
        let before = idx.cut_mark("t");

        idx.forget_topic("t");
        assert!(idx.search_topic("t", &v(&[1.0, 0.0]), 10, HotDistanceMetric::Cosine).await.unwrap().is_empty());
        assert!(idx.get_cached_vector("t", 1, 0).await.is_none());
        assert_eq!(idx.vector_count("t2", 0).await, 1, "other topics untouched");

        assert!(!idx.add_vector_since("t", 2, 1, v(&[1.0, 0.0]), before).await.unwrap());
        assert!(idx.search_topic("t", &v(&[1.0, 0.0]), 10, HotDistanceMetric::Cosine).await.unwrap().is_empty());
        // The topic created again starts empty and takes its own records.
        assert!(idx.add_vector_since("t", 0, 0, v(&[0.0, 1.0]), idx.cut_mark("t")).await.unwrap());
        assert_eq!(idx.get_cached_vector("t", 0, 0).await, Some(v(&[0.0, 1.0])));
    }
}
