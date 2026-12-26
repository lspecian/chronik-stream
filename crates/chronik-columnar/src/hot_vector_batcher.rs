//! Micro-batcher for the hot vector path.
//!
//! Collects `(topic, partition, offset, text)` tuples from the produce path
//! and flushes them to an embedding provider in batches, on either a
//! batch-size or time-window trigger. The embedded vectors are then added
//! to the `HotVectorIndex` for near-real-time ANN search.
//!
//! See `docs/ROADMAP_HOT_PATH.md` (HP-2.2).
//!
//! # Overflow semantics
//!
//! On a sustained overflow (embedder can't keep up with produce), the
//! bounded tokio mpsc channel's `try_send` drops the **new** entry rather
//! than the oldest. The roadmap originally called for drop-oldest, but
//! drop-newest gives the same steady-state behavior (queue stays full with
//! the items already in it) and is ~10× simpler in async Rust. Under burst,
//! this means the first items in the burst survive and later ones are
//! dropped. The cold path still catches every record from WAL, so the only
//! user-visible effect is a transient freshness regression on the dropped
//! offsets until WalIndexer commits them to cold HNSW.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chronik_embeddings::provider::EmbeddingProvider;
use tokio::sync::mpsc;
use tokio::time::interval;
use tracing::{debug, trace, warn};

use crate::hot_vector_index::HotVectorIndex;

/// Per-provider defaults for the batcher (HP-2.8).
#[derive(Debug, Clone)]
pub struct MicroBatcherConfig {
    /// Flush when this many items have been collected.
    pub batch_size: usize,
    /// Flush when this long has elapsed since the last flush (even if the
    /// batch is smaller than `batch_size`).
    pub window: Duration,
    /// Queue capacity. When full, new `enqueue` calls drop the new entry.
    pub queue_size: usize,
}

impl MicroBatcherConfig {
    /// Defaults for a local HTTP embedder. Small batch + short window keeps
    /// latency low because the embedder's network cost is negligible.
    pub fn local_defaults() -> Self {
        Self {
            batch_size: 32,
            window: Duration::from_millis(20),
            queue_size: 10_000,
        }
    }

    /// Defaults for OpenAI. Larger batch + longer window to amortize the
    /// network round-trip and stay within per-tier RPM limits.
    pub fn openai_defaults() -> Self {
        Self {
            batch_size: 256,
            window: Duration::from_millis(200),
            queue_size: 20_000,
        }
    }

    /// Read env-var overrides on top of the provider defaults.
    pub fn with_env_overrides(mut self, provider_kind: ProviderKind) -> Self {
        let suffix = match provider_kind {
            ProviderKind::Local => "LOCAL",
            ProviderKind::OpenAi => "OPENAI",
        };
        if let Some(v) = std::env::var(format!("CHRONIK_HOT_VECTOR_BATCH_SIZE_{}", suffix))
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            self.batch_size = v;
        }
        if let Some(v) = std::env::var(format!("CHRONIK_HOT_VECTOR_BATCH_WINDOW_MS_{}", suffix))
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.window = Duration::from_millis(v);
        }
        if let Some(v) = std::env::var("CHRONIK_HOT_VECTOR_QUEUE_SIZE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            self.queue_size = v;
        }
        self
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ProviderKind {
    Local,
    OpenAi,
}

/// Item handed from the produce-path hook to the batcher.
pub struct PendingEmbed {
    pub topic: String,
    pub partition: i32,
    pub offset: i64,
    /// What the topic embeds of the record (`vector.field`), as the indexer
    /// takes it (`chronik_embeddings::text_to_embed`).
    pub text: String,
    /// The topic's provider and model (`chronik_embeddings::shared_provider`),
    /// the ones the indexer and queries use for it.
    pub embedder: Arc<dyn EmbeddingProvider>,
    /// HP-3 Item 2: record's produce timestamp (ms since epoch). Sampled at
    /// flush time to report freshness (produce → visible-in-hot-vector).
    pub produce_timestamp_ms: i64,
}

/// Shared counters for observability.
#[derive(Debug, Default)]
pub struct MicroBatcherMetrics {
    pub enqueued: AtomicU64,
    pub dropped_overflow: AtomicU64,
    pub batches_flushed: AtomicU64,
    pub embedder_errors: AtomicU64,
    pub vectors_added: AtomicU64,
}

/// Handle for enqueueing items into the batcher. Clonable — the produce
/// path holds one, the worker holds the receiver.
#[derive(Clone)]
pub struct MicroBatcherHandle {
    tx: mpsc::Sender<Queued>,
    metrics: Arc<MicroBatcherMetrics>,
    index: Arc<HotVectorIndex>,
}

/// A record waiting to be embedded, with the index's cut mark when it was
/// handed over: its vector is dropped if the partition was cut back to its
/// offset meanwhile (a follower truncation), or its topic deleted.
struct Queued {
    item: PendingEmbed,
    mark: u64,
}

impl MicroBatcherHandle {
    /// Non-blocking enqueue. Returns immediately:
    /// - `true` if the item was queued
    /// - `false` if the queue was full (item dropped; caller may log)
    pub fn enqueue(&self, item: PendingEmbed) -> bool {
        let mark = self.index.cut_mark(&item.topic);
        match self.tx.try_send(Queued { item, mark }) {
            Ok(()) => {
                self.metrics.enqueued.fetch_add(1, Ordering::Relaxed);
                chronik_monitoring::MetricsRecorder::record_hot_vector_enqueue(false);
                true
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                // HP-3.2: sampled WARN on sustained overflow so operators
                // see drops in logs, not just in the dropped_overflow metric.
                // Log the first drop and every 1000th thereafter.
                let dropped = self.metrics
                    .dropped_overflow
                    .fetch_add(1, Ordering::Relaxed)
                    + 1;
                chronik_monitoring::MetricsRecorder::record_hot_vector_enqueue(true);
                if dropped == 1 || dropped.is_multiple_of(1000) {
                    warn!(
                        hot_path = "vector",
                        event = "queue_overflow",
                        dropped_total = dropped,
                        "hot vector batcher queue full — embedder can't keep up (cold path will still embed from WAL)"
                    );
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    pub fn metrics(&self) -> &Arc<MicroBatcherMetrics> {
        &self.metrics
    }
}

/// Start the batcher: spawns a background task that consumes from the
/// channel and flushes to each item's embedder. Returns the producer handle
/// for the produce path and the JoinHandle of the worker.
pub fn start(
    config: MicroBatcherConfig,
    index: Arc<HotVectorIndex>,
) -> (MicroBatcherHandle, tokio::task::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<Queued>(config.queue_size);
    let metrics = Arc::new(MicroBatcherMetrics::default());
    let handle = MicroBatcherHandle {
        tx,
        metrics: Arc::clone(&metrics),
        index: Arc::clone(&index),
    };
    let worker = tokio::spawn(run_worker(rx, config, index, metrics));
    (handle, worker)
}

async fn run_worker(
    mut rx: mpsc::Receiver<Queued>,
    config: MicroBatcherConfig,
    index: Arc<HotVectorIndex>,
    metrics: Arc<MicroBatcherMetrics>,
) {
    let mut buf: Vec<Queued> = Vec::with_capacity(config.batch_size);
    let mut ticker = interval(config.window);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    debug!(
        batch_size = config.batch_size,
        window_ms = config.window.as_millis() as u64,
        queue = config.queue_size,
        "hot vector batcher started"
    );

    loop {
        tokio::select! {
            maybe_item = rx.recv() => {
                match maybe_item {
                    Some(item) => {
                        buf.push(item);
                        if buf.len() >= config.batch_size {
                            flush(&mut buf, index.as_ref(), &metrics).await;
                        }
                    }
                    None => {
                        // Sender dropped — flush remaining and exit.
                        if !buf.is_empty() {
                            flush(&mut buf, index.as_ref(), &metrics).await;
                        }
                        debug!("hot vector batcher worker exiting (channel closed)");
                        return;
                    }
                }
            }
            _ = ticker.tick() => {
                if !buf.is_empty() {
                    flush(&mut buf, index.as_ref(), &metrics).await;
                }
            }
        }
    }
}

/// Embed what was collected, one request per embedder (topics may name
/// different providers or models), in the order the items came.
async fn flush(buf: &mut Vec<Queued>, index: &HotVectorIndex, metrics: &Arc<MicroBatcherMetrics>) {
    let mut batch = std::mem::take(buf);
    while !batch.is_empty() {
        let embedder = Arc::clone(&batch[0].item.embedder);
        let (same, rest): (Vec<Queued>, Vec<Queued>) =
            batch.into_iter().partition(|q| Arc::ptr_eq(&q.item.embedder, &embedder));
        batch = rest;
        flush_one(same, embedder.as_ref(), index, metrics).await;
    }
}

async fn flush_one(
    batch: Vec<Queued>,
    embedder: &dyn EmbeddingProvider,
    index: &HotVectorIndex,
    metrics: &Arc<MicroBatcherMetrics>,
) {
    // The produce path already cut each text to the embedder's input budget
    // (`chronik_embeddings::fit_input`), as the indexer does.
    let texts: Vec<&str> = batch.iter().map(|q| q.item.text.as_str()).collect();

    let start = Instant::now();
    let result = embedder.embed_batch(&texts).await;
    let elapsed = start.elapsed();

    metrics.batches_flushed.fetch_add(1, Ordering::Relaxed);

    let embeddings = match result {
        Ok(b) => b,
        Err(e) => {
            metrics.embedder_errors.fetch_add(1, Ordering::Relaxed);
            chronik_monitoring::MetricsRecorder::record_hot_vector_flush(false, 0);
            // HP-3 Session-7 minor-gap fix: record the failed request + its
            // (estimated-zero) tokens so the global embedding counters see
            // the hot path's activity. Without this, operators only see
            // cold-pipeline embedding stats and the hot path is invisible.
            chronik_monitoring::MetricsRecorder::record_embedding_request(
                false,
                batch.len() as u64,
                0,
                0,
            );
            warn!(
                hot_path = "vector",
                event = "embedder_error",
                provider = embedder.name(),
                batch = batch.len(),
                elapsed_ms = elapsed.as_millis() as u64,
                "hot vector embed_batch failed: {}",
                e
            );
            // Drop the batch. Cold path will re-embed from WAL; only freshness
            // for these offsets is affected (temporary).
            return;
        }
    };

    // HP-3 Session-7 minor-gap fix: tokens used by the hot path go into
    // the global `chronik_embedding_tokens_total` counter, same shape as
    // the cold pipeline. `total_tokens` is `None` for providers that don't
    // report usage (e.g. local models); pass 0 in that case.
    let tokens_used = embeddings.total_tokens.unwrap_or(0);
    chronik_monitoring::MetricsRecorder::record_embedding_request(
        true,
        batch.len() as u64,
        embeddings.embeddings.len() as u64,
        tokens_used as u64,
    );

    if embeddings.embeddings.len() != batch.len() {
        warn!(
            expected = batch.len(),
            got = embeddings.embeddings.len(),
            "hot vector: embedder returned wrong-size batch; dropping"
        );
        return;
    }

    let mut added_count = 0u64;
    // HP-3 Item 2: compute "now" once per flush for consistent lag samples.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    for (Queued { item: pending, mark }, embedding) in batch.into_iter().zip(embeddings.embeddings) {
        let produce_ts = pending.produce_timestamp_ms;
        let added = index
            .add_vector_since(&pending.topic, pending.partition, pending.offset, embedding.vector, mark)
            .await;
        if let Err(e) = &added {
            trace!(
                topic = %pending.topic,
                partition = pending.partition,
                offset = pending.offset,
                "hot vector add_vector failed: {}", e
            );
        } else if let Ok(true) = added {
            metrics.vectors_added.fetch_add(1, Ordering::Relaxed);
            added_count += 1;
            // HP-3 Item 2: record visibility lag for this newly-added vector.
            if produce_ts > 0 {
                let lag = (now_ms - produce_ts).max(0) as u64;
                chronik_monitoring::MetricsRecorder::record_hot_vector_visibility_lag(lag);
            }
        }
    }
    chronik_monitoring::MetricsRecorder::record_hot_vector_flush(true, added_count);

    trace!(
        elapsed_ms = elapsed.as_millis() as u64,
        "hot vector flush complete"
    );
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::hot_vector_index::HotVectorConfig;
    use async_trait::async_trait;
    use chronik_embeddings::provider::{
        EmbeddingBatch, EmbeddingProvider, EmbeddingResult,
    };
    use std::sync::atomic::AtomicUsize;

    /// Deterministic fake provider — maps each character of the input into
    /// one dimension of a fixed-length vector. Good enough to verify the
    /// batcher plumbing without an external service.
    struct FakeEmbedder {
        dims: usize,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl EmbeddingProvider for FakeEmbedder {
        async fn embed(&self, text: &str) -> anyhow::Result<EmbeddingResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut v = vec![0.0_f32; self.dims];
            for (i, ch) in text.chars().take(self.dims).enumerate() {
                v[i] = ch as u32 as f32 / 1000.0;
            }
            Ok(EmbeddingResult {
                vector: v,
                text: text.to_string(),
                token_count: Some(text.len()),
            })
        }

        async fn embed_batch(&self, texts: &[&str]) -> anyhow::Result<EmbeddingBatch> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut results = Vec::with_capacity(texts.len());
            for t in texts {
                let mut v = vec![0.0_f32; self.dims];
                for (i, ch) in t.chars().take(self.dims).enumerate() {
                    v[i] = ch as u32 as f32 / 1000.0;
                }
                results.push(EmbeddingResult {
                    vector: v,
                    text: t.to_string(),
                    token_count: Some(t.len()),
                });
            }
            Ok(EmbeddingBatch::new(results, Duration::from_millis(1)))
        }

        fn dimensions(&self) -> usize {
            self.dims
        }
        fn name(&self) -> &str {
            "fake"
        }
        fn model(&self) -> &str {
            "fake-model"
        }
    }

    fn index() -> Arc<HotVectorIndex> {
        Arc::new(HotVectorIndex::new(HotVectorConfig::default()))
    }

    #[tokio::test]
    async fn batcher_flushes_on_batch_size() {
        let idx = index();
        let embedder = Arc::new(FakeEmbedder {
            dims: 4,
            calls: AtomicUsize::new(0),
        });
        let config = MicroBatcherConfig {
            batch_size: 3,
            window: Duration::from_secs(10), // large enough it won't fire
            queue_size: 100,
        };
        let emb: Arc<dyn EmbeddingProvider> = embedder.clone();
        let (h, _worker) = start(config, Arc::clone(&idx));

        for i in 0..3 {
            assert!(h.enqueue(PendingEmbed {
                topic: "t".into(),
                partition: 0,
                offset: i,
                text: format!("msg-{}", i), produce_timestamp_ms: 0, embedder: emb.clone(),
            }));
        }

        for _ in 0..50 {
            if idx.vector_count("t", 0).await == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(idx.vector_count("t", 0).await, 3);
        assert!(embedder.calls.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn batcher_flushes_on_window() {
        let idx = index();
        let embedder = Arc::new(FakeEmbedder {
            dims: 4,
            calls: AtomicUsize::new(0),
        });
        let config = MicroBatcherConfig {
            batch_size: 1000,
            window: Duration::from_millis(50),
            queue_size: 100,
        };
        let emb: Arc<dyn EmbeddingProvider> = embedder.clone();
        let (h, _worker) = start(config, Arc::clone(&idx));

        for i in 0..2 {
            assert!(h.enqueue(PendingEmbed {
                topic: "t".into(),
                partition: 0,
                offset: i,
                text: format!("msg-{}", i), produce_timestamp_ms: 0, embedder: emb.clone(),
            }));
        }

        // Wait for the window tick.
        for _ in 0..50 {
            if idx.vector_count("t", 0).await == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(idx.vector_count("t", 0).await, 2);
    }

    /// A record queued for embedding when its partition is cut back (a
    /// follower truncation) is not added when its vector arrives.
    #[tokio::test]
    async fn a_record_queued_before_a_cut_is_not_added_after_it() {
        let idx = index();
        let embedder = Arc::new(FakeEmbedder { dims: 4, calls: AtomicUsize::new(0) });
        let config = MicroBatcherConfig { batch_size: 1000, window: Duration::from_millis(200), queue_size: 100 };
        let emb: Arc<dyn EmbeddingProvider> = embedder;
        let (h, _worker) = start(config, Arc::clone(&idx));
        let pending = |offset: i64, text: &str| PendingEmbed {
            topic: "t".into(),
            partition: 0,
            offset,
            text: text.into(),
            produce_timestamp_ms: 0, embedder: emb.clone(),
        };

        assert!(h.enqueue(pending(0, "kept")));
        assert!(h.enqueue(pending(1, "discarded")));
        assert_eq!(idx.truncate("t", 0, 1).await, 0, "nothing embedded yet");
        assert!(h.enqueue(pending(1, "the leader's")));

        for _ in 0..100 {
            if idx.vector_count("t", 0).await == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(idx.vector_count("t", 0).await, 2);
        let held = idx.get_cached_vector("t", 0, 1).await.expect("offset 1");
        assert_eq!(held[0], 't' as u32 as f32 / 1000.0, "the vector of the record written after the cut");
    }

    /// Topics naming different providers or models: each item is embedded by
    /// its own embedder, in one request per embedder.
    #[tokio::test]
    async fn items_are_embedded_by_their_own_embedder() {
        let idx = index();
        let a = Arc::new(FakeEmbedder { dims: 4, calls: AtomicUsize::new(0) });
        let b = Arc::new(FakeEmbedder { dims: 4, calls: AtomicUsize::new(0) });
        let config = MicroBatcherConfig { batch_size: 4, window: Duration::from_secs(10), queue_size: 100 };
        let (h, _worker) = start(config, Arc::clone(&idx));
        for i in 0..4 {
            let embedder: Arc<dyn EmbeddingProvider> = if i % 2 == 0 { a.clone() } else { b.clone() };
            assert!(h.enqueue(PendingEmbed {
                topic: "t".into(),
                partition: 0,
                offset: i,
                text: format!("msg-{}", i),
                produce_timestamp_ms: 0,
                embedder,
            }));
        }
        for _ in 0..50 {
            if idx.vector_count("t", 0).await == 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(idx.vector_count("t", 0).await, 4);
        assert_eq!(a.calls.load(Ordering::SeqCst), 1, "one request for a's two items");
        assert_eq!(b.calls.load(Ordering::SeqCst), 1, "one request for b's two items");
    }


    /// HP-3.3: Verify that when the embedder returns an error, the batch
    /// is dropped (cold path will re-embed from WAL), no vectors are added,
    /// and the error counter increments.
    #[tokio::test]
    async fn embedder_error_is_non_fatal() {
        use chronik_embeddings::provider::EmbeddingBatch;

        struct FailingEmbedder;
        #[async_trait]
        impl EmbeddingProvider for FailingEmbedder {
            async fn embed(&self, _text: &str) -> anyhow::Result<EmbeddingResult> {
                anyhow::bail!("embedder down")
            }
            async fn embed_batch(&self, _texts: &[&str]) -> anyhow::Result<EmbeddingBatch> {
                anyhow::bail!("embedder down")
            }
            fn dimensions(&self) -> usize {
                4
            }
            fn name(&self) -> &str {
                "failing"
            }
            fn model(&self) -> &str {
                "fake-model"
            }
        }

        let idx = index();
        let embedder = Arc::new(FailingEmbedder);
        let config = MicroBatcherConfig {
            batch_size: 2,
            window: Duration::from_secs(10),
            queue_size: 100,
        };
        let emb: Arc<dyn EmbeddingProvider> = embedder;
        let (h, _worker) = start(config, Arc::clone(&idx));
        h.enqueue(PendingEmbed {
            topic: "t".into(),
            partition: 0,
            offset: 0,
            text: "a".into(), produce_timestamp_ms: 0, embedder: emb.clone(),
        });
        h.enqueue(PendingEmbed {
            topic: "t".into(),
            partition: 0,
            offset: 1,
            text: "b".into(), produce_timestamp_ms: 0, embedder: emb.clone(),
        });
        // Give the worker a chance to flush.
        tokio::time::sleep(Duration::from_millis(200)).await;
        // No vectors should have been added.
        assert_eq!(idx.vector_count("t", 0).await, 0);
        // Error counter incremented.
        assert!(h.metrics().embedder_errors.load(Ordering::Relaxed) >= 1);
        // Batcher is still alive — subsequent sends are accepted.
        assert!(h.enqueue(PendingEmbed {
            topic: "t".into(),
            partition: 0,
            offset: 2,
            text: "c".into(), produce_timestamp_ms: 0, embedder: emb.clone(),
        }));
    }

    #[tokio::test]
    async fn overflow_increments_drop_counter() {
        let idx = index();
        let embedder = Arc::new(FakeEmbedder {
            dims: 4,
            calls: AtomicUsize::new(0),
        });
        let config = MicroBatcherConfig {
            batch_size: 1000,
            window: Duration::from_secs(60), // worker won't drain
            queue_size: 2,
        };
        let emb: Arc<dyn EmbeddingProvider> = embedder.clone();
        let (h, _worker) = start(config, Arc::clone(&idx));

        // The two enqueues fill the channel.
        assert!(h.enqueue(PendingEmbed {
            topic: "t".into(), partition: 0, offset: 0, text: "a".into(), produce_timestamp_ms: 0, embedder: emb.clone(),
        }));
        assert!(h.enqueue(PendingEmbed {
            topic: "t".into(), partition: 0, offset: 1, text: "b".into(), produce_timestamp_ms: 0, embedder: emb.clone(),
        }));
        // Subsequent enqueues are dropped.
        let dropped1 = !h.enqueue(PendingEmbed {
            topic: "t".into(), partition: 0, offset: 2, text: "c".into(), produce_timestamp_ms: 0, embedder: emb.clone(),
        });
        let dropped2 = !h.enqueue(PendingEmbed {
            topic: "t".into(), partition: 0, offset: 3, text: "d".into(), produce_timestamp_ms: 0, embedder: emb.clone(),
        });
        assert!(dropped1 || dropped2, "at least one should overflow");
        assert!(h.metrics().dropped_overflow.load(Ordering::Relaxed) >= 1);
    }
}
