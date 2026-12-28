//! In-memory Tantivy index shadowing the WAL tail for near-real-time search.
//!
//! See `docs/ROADMAP_HOT_PATH.md` (HP-1.1) for the full design.
//!
//! The hot path is RAM-only. "writer" and "commit" below refer to Tantivy's
//! in-memory API (RAMDirectory, buffer visibility flip) — there is no disk I/O.
//!
//! Query path merges hot hits with cold Tantivy hits; eviction is driven by
//! WalIndexer after it successfully persists offsets to the cold index.
//!
//! # Schema
//!
//! The archive's ([`SchemaFields`], [`archive_settings`]: records sorted
//! newest first, stored records in zstd), documents built by the archive's own
//! code, so hot and archived records answer alike and an archive can be merged
//! from the hot index's segments ([`chronik_storage::hot_handoff`]) instead of
//! indexed again from the WAL.

use std::ops::Bound;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use chronik_storage::canonical_record::CanonicalRecord;
use chronik_storage::tantivy_segment::{archive_document, archive_settings, SchemaFields};
use dashmap::DashMap;
use tantivy::{
    collector::Count,
    directory::RamDirectory,
    query::{QueryParser, RangeQuery},
    Index, IndexReader, IndexWriter, ReloadPolicy, Term,
};
use tokio::sync::RwLock;
use crate::corpus_stats::CorpusStats;
use crate::sort::SortSpec;
use tracing::{debug, trace, warn};

/// Minimum heap a Tantivy writer accepts.
const TANTIVY_MIN_HEAP: usize = 15_000_000;

/// Live hot writers across ALL partitions. Each is >=15MB of heap budget plus
/// indexing threads, so during a bulk topic-creation burst (thousands of
/// partitions written within one commit window) unbounded writers OOM the node
/// (measured: hot text alone added ~11GB at a 2000-topic burst; the idle-release
/// path cannot keep up because the commit timer walks dirty partitions
/// sequentially). `add_batch` consults this to commit+release eagerly once the
/// burst cap is exceeded — bursty partitions pay one cheap RAM-only commit per
/// batch while steady producers stay under the cap and keep their writers.
///
/// Burst cap on concurrent live hot writers (env: CHRONIK_HOT_TEXT_MAX_LIVE_WRITERS).
/// 64 writers ≈ 1GB worst-case budget.
fn hot_writer_burst_cap() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("CHRONIK_HOT_TEXT_MAX_LIVE_WRITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(64)
    })
}

/// A record to be inserted into the hot index: one record of a Kafka batch as
/// the WAL holds it, so the hot index indexes it exactly as an archive does
/// ([`chronik_storage::tantivy_segment::archive_document`]).
#[derive(Debug, Clone)]
pub struct HotDoc {
    batch: Arc<CanonicalRecord>,
    index: usize,
}

impl HotDoc {
    /// Every record of `batch`, in order. The batch's wire bytes are not
    /// kept: documents are built from its records.
    pub fn of_batch(mut batch: CanonicalRecord) -> Vec<HotDoc> {
        batch.compressed_records_wire_bytes = None;
        batch.original_v1_wire_format = None;
        batch.original_v2_wire_format = None;
        let batch = Arc::new(batch);
        (0..batch.records.len()).map(|index| HotDoc { batch: batch.clone(), index }).collect()
    }

    pub fn offset(&self) -> i64 {
        self.batch.records[self.index].offset
    }

    /// Record time, ms.
    pub fn timestamp(&self) -> i64 {
        self.batch.records[self.index].timestamp
    }
}

/// A hit produced by searching the hot index.
#[derive(Debug, Clone)]
pub struct HotHit {
    pub topic: String,
    pub partition: i32,
    pub offset: i64,
    pub timestamp: i64,
    pub score: f32,
    pub key: Option<String>,
    /// `None` for a record without a value (a tombstone), as an archive hit
    /// leaves it out; an empty value is `Some("")`.
    pub value: Option<String>,
    /// Values of the request's sort keys (crate::sort), when it has any.
    pub sort: Option<Vec<serde_json::Value>>,
}

/// Hot hits in [`crate::ranking::hit_order`]'s order (one topic, so: score,
/// newest, partition, highest offset), so the top `top_k` across partitions is
/// the same slice the final merge would pick.
fn hot_hit_order(a: &HotHit, b: &HotHit) -> std::cmp::Ordering {
    b.score
        .total_cmp(&a.score)
        .then(b.timestamp.div_euclid(1000).cmp(&a.timestamp.div_euclid(1000)))
        .then(a.partition.cmp(&b.partition))
        .then(b.offset.cmp(&a.offset))
}

/// [`hot_hit_order`], or by the request's sort values first when it has a sort.
fn hot_order(a: &HotHit, b: &HotHit, sort: Option<&SortSpec>) -> std::cmp::Ordering {
    match sort {
        Some(spec) => spec
            .compare(a.sort.as_deref().unwrap_or_default(), b.sort.as_deref().unwrap_or_default())
            .then_with(|| hot_hit_order(a, b)),
        None => hot_hit_order(a, b),
    }
}

/// What the records of `docs` (documents of one batch, as
/// [`HotDoc::of_batch`] makes them) take in memory.
fn docs_bytes(docs: &[HotDoc]) -> u64 {
    let Some(first) = docs.first() else { return 0 };
    let size = |r: &chronik_storage::canonical_record::CanonicalRecordEntry| {
        64 + r.key.as_ref().map_or(0, |k| k.len() as u64) + r.value.as_ref().map_or(0, |v| v.len() as u64)
    };
    if docs.len() == first.batch.records.len() && docs.iter().all(|d| Arc::ptr_eq(&d.batch, &first.batch)) {
        first.batch.records.iter().map(size).sum()
    } else {
        docs.iter().map(|d| size(&d.batch.records[d.index])).sum()
    }
}

/// Configuration for the hot text index.
#[derive(Debug, Clone)]
pub struct HotTextConfig {
    /// Writer heap budget in bytes (Tantivy requires >= 15MB).
    pub writer_heap_bytes: usize,
    /// Docs per partition kept once an archive covers the older ones. Offsets
    /// no archive covers yet are kept beyond this (up to the hard cap): the
    /// hot index is the only place they can be searched.
    pub max_docs_per_partition: usize,
    /// Memory bound per partition: past it the oldest docs are dropped even
    /// when no archive covers them (counted, and logged), so a stalled indexer
    /// cannot exhaust memory.
    pub hard_max_docs_per_partition: usize,
    /// Heap of a burst writer: a partition indexing faster than one small
    /// writer keeps up with gets one (`CHRONIK_HOT_TEXT_BURST_WRITER_HEAP_BYTES`).
    pub burst_writer_heap_bytes: usize,
    /// Indexing threads of a burst writer.
    pub burst_writer_threads: usize,
    /// Burst writers at once, across all partitions (`CHRONIK_HOT_TEXT_MAX_BURST_WRITERS`;
    /// 0 turns them off).
    pub max_burst_writers: usize,
    /// Records added between two commits (100 ms apart) that make a partition
    /// a burst.
    pub burst_threshold_docs: usize,
    /// Under heavy ingest, commit every this many timer ticks instead of every
    /// tick (`CHRONIK_HOT_TEXT_BUSY_COMMIT_TICKS`; 1 commits every tick). See
    /// `HotPartitionIndex::defer_commit`.
    pub busy_commit_ticks: u32,
    /// Records per tick, on average since the last commit, that make a
    /// partition busy (`CHRONIK_HOT_TEXT_BUSY_DOCS_PER_TICK`).
    pub busy_docs_per_tick: usize,
    /// The commit timer's interval (`CHRONIK_HOT_TEXT_COMMIT_INTERVAL_MS`). A
    /// partition whose adds keep its lock busy commits from the add path once
    /// `busy_commit_ticks` intervals have passed since it last did.
    pub commit_interval_ms: u64,
    /// Segments merge only while they hold fewer documents than this
    /// (`CHRONIK_HOT_TEXT_MERGE_MAX_DOCS`; 0 never merges). See `hot_merge_policy`.
    pub merge_max_docs: usize,
    /// Memory bound of the whole hot index, every partition together
    /// (`CHRONIK_HOT_TEXT_MAX_BYTES`, default an eighth of the memory the
    /// process may use; 0: none). At it an add indexes nothing, as at a
    /// partition's hard cap: the archive covers those records. The document
    /// caps alone let 3 partitions take 1.4 GB, more with more partitions
    /// or larger records (#274).
    pub max_bytes: u64,
}

impl HotTextConfig {
    /// The hard cap when none is configured: ten times the soft cap. A burst
    /// is kept until its archive is written (up to about a minute of ingest).
    pub fn default_hard_max(max_docs_per_partition: usize) -> usize {
        max_docs_per_partition.saturating_mul(10)
    }

    /// The memory bound when none is configured: an eighth of the memory
    /// the process may use.
    pub fn default_max_bytes() -> u64 {
        chronik_storage::build_memory::memory_limit().map_or(0, |m| m / 8)
    }
}

impl HotTextConfig {
    /// Burst writers at once by default: as many as fit in half the cores at
    /// `threads` indexing threads each, at least one. Four writers of eight
    /// threads on a 16-core broker took the CPU from request handling: under
    /// 1024 producers to three searchable partitions, one run in three fell
    /// from ~190,000 to ~97,000 msg/s.
    pub fn default_max_burst_writers(threads: usize) -> usize {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        (cores / 2 / threads.max(1)).max(1)
    }
}

impl Default for HotTextConfig {
    fn default() -> Self {
        let burst_writer_threads =
            std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(1).clamp(1, 8);
        Self {
            writer_heap_bytes: TANTIVY_MIN_HEAP,
            max_docs_per_partition: 100_000,
            hard_max_docs_per_partition: Self::default_hard_max(100_000),
            burst_writer_heap_bytes: 256 * 1024 * 1024,
            burst_writer_threads,
            max_burst_writers: Self::default_max_burst_writers(burst_writer_threads),
            burst_threshold_docs: 2_000,
            busy_commit_ticks: 5,
            busy_docs_per_tick: 500,
            commit_interval_ms: 100,
            merge_max_docs: 10_000,
            max_bytes: Self::default_max_bytes(),
        }
    }
}

/// The hot writers' merge policy: merge only segments under `max_docs`
/// documents (0: never merge).
///
/// Each commit closes a segment, so a partition gains up to ten a second.
/// Tantivy's default policy merges every level up to millions of documents,
/// and a partition only holds the last 100,000 or so before trimming them:
/// the hot index rewrote each record several times only to delete it, and
/// merges were 28% of the broker's CPU while loading 100M records into a
/// searchable topic. Merging only small segments keeps a quiet partition's
/// commits (one every 100 ms) from piling up as thousands of tiny segments
/// and never rewrites large ones, which trimming deletes whole. 100M records:
/// CPU 8,052 → 6,752 s, all searchable 321 → 280 s, peak RSS 29.0 → 17.0 GiB.
pub fn hot_merge_policy(max_docs: usize) -> Box<dyn tantivy::indexer::MergePolicy> {
    if max_docs == 0 {
        return Box::new(tantivy::indexer::NoMergePolicy);
    }
    let mut policy = tantivy::indexer::LogMergePolicy::default();
    policy.set_max_docs_before_merge(max_docs);
    Box::new(policy)
}

/// What a search of one hot partition needs: its index, its reader and the
/// schema fields — all handles that never change for the partition. Searches
/// use this instead of locking the partition.
///
/// They used to take the partition's read lock, behind every produce batch
/// queued for its write lock (tokio's lock is fair), so a search waited for
/// every batch ahead of it: under a 1024-producer load on a searchable topic,
/// hot searches took p50 ~100 ms and p95 ~400 ms, and up to the 10 s client
/// timeout once more batches were in flight. The reader is shared with the
/// partition and reloaded in place at each commit, so a search sees exactly
/// what the locked path saw: the last commit.
/// One partition of the hot index at one moment
/// ([`HotTextIndex::topic_snapshots`]).
pub struct HotSnapshot {
    pub partition: i32,
    /// The highest offset an archive was known to cover.
    pub archived_through: Option<i64>,
    pub index: Index,
    pub searcher: tantivy::Searcher,
}

#[derive(Clone)]
struct HotSearchView {
    topic: String,
    partition: i32,
    index: Index,
    reader: IndexReader,
    fields: SchemaFields,
}

impl HotSearchView {
    fn search(
        &self,
        query_str: &str,
        top_k: usize,
        stats: Option<&CorpusStats>,
        sort: Option<&SortSpec>,
    ) -> Result<Vec<HotHit>> {
        if query_str.trim().is_empty() {
            return Ok(Vec::new());
        }
        // Sanitize to a bag of words. Tantivy's QueryParser treats `(`, `)`,
        // `/`, `:`, `"`, `-`, etc. as query syntax, so an Elasticsearch-style
        // `match` on `_all` carrying natural-language punctuation — or a date
        // like "2023/05/30 (Tue) 23:40" — either errors or misparses to ZERO
        // hits. The cold Tantivy path tokenizes the match text as plain terms;
        // mirror that here so hot and cold agree (before this, hot search
        // silently returned nothing for any punctuated query, and results only
        // appeared once the cold indexer caught up ~30-45s later). Callers that
        // need structured queries use `search_topic_structured`, which is
        // unaffected.
        let sanitized: String = query_str
            .chars()
            .map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' })
            .collect();
        let sanitized = sanitized.trim();
        if sanitized.is_empty() {
            return Ok(Vec::new());
        }
        let searcher = self.reader.searcher();
        // The record's text fields, as an archive's: the value and the
        // headers (keys are stored only, as in archives).
        let parser = QueryParser::for_index(
            &self.index,
            vec![self.fields.value_text, self.fields.headers_json],
        );
        let query = parser
            .parse_query(sanitized)
            .map_err(|e| anyhow!("parse hot query `{}`: {}", sanitized, e))?;
        self.top_hits(&searcher, &query, top_k, stats, sort)
    }

    /// Issue #2: Execute a caller-built Tantivy query against this
    /// partition's index. Used for structured queries (bool, etc.) where
    /// the flat-string path via `search()` would lose AND semantics.
    fn search_with_query(
        &self,
        query: &dyn tantivy::query::Query,
        top_k: usize,
        stats: Option<&CorpusStats>,
        sort: Option<&SortSpec>,
    ) -> Result<Vec<HotHit>> {
        let searcher = self.reader.searcher();
        self.top_hits(&searcher, query, top_k, stats, sort)
    }

    /// The top `top_k` hits of `query`: by `sort` when given (each hit with
    /// its sort values), else in rank order.
    fn top_hits(
        &self,
        searcher: &tantivy::Searcher,
        query: &dyn tantivy::query::Query,
        top_k: usize,
        stats: Option<&CorpusStats>,
        sort: Option<&SortSpec>,
    ) -> Result<Vec<HotHit>> {
        let docs: Vec<(Option<Vec<serde_json::Value>>, f32, tantivy::DocAddress)> = match sort {
            Some(spec) => crate::sort::top_sorted(searcher, query, spec, top_k, stats)
                .map_err(|e| anyhow!("hot sorted search: {}", e))?
                .into_iter()
                .map(|(values, score, addr)| (Some(values), score, addr))
                .collect(),
            None => crate::ranking::top_docs_with(searcher, query, top_k, stats)
                .map_err(|e| anyhow!("hot search: {}", e))?
                .into_iter()
                .map(|(score, addr)| (None, score, addr))
                .collect(),
        };
        let mut hits = Vec::with_capacity(docs.len());
        for (values, score, doc_addr) in docs {
            let doc: tantivy::TantivyDocument = searcher
                .doc(doc_addr)
                .map_err(|e| anyhow!("hot doc fetch: {}", e))?;
            let mut hit = self.doc_to_hit(&doc, score)?;
            hit.sort = values;
            hits.push(hit);
        }
        Ok(hits)
    }

    fn doc_to_hit(&self, doc: &tantivy::TantivyDocument, score: f32) -> Result<HotHit> {
        use tantivy::schema::Value;
        let f = &self.fields;
        let bytes = |field| {
            doc.get_first(field)
                .and_then(|v| v.as_bytes())
                .map(|b| String::from_utf8_lossy(b).into_owned())
        };
        Ok(HotHit {
            topic: self.topic.clone(),
            partition: self.partition,
            offset: doc
                .get_first(f.offset)
                .and_then(|v| v.as_i64())
                .context("hot doc missing offset")?,
            // Seconds, as archives keep record time.
            timestamp: doc
                .get_first(f.timestamp)
                .and_then(|v| v.as_datetime())
                .map_or(0, |t| t.into_timestamp_millis()),
            score,
            key: bytes(f.key),
            value: bytes(f.value),
            sort: None,
        })
    }
}

/// Per-partition in-memory Tantivy index.
struct HotPartitionIndex {
    topic: String,
    /// Shared live-writer counter owned by the parent HotTextIndex; updated by
    /// ensure_writer/release_writer so add_batch can enforce the burst cap.
    live_writers: Arc<std::sync::atomic::AtomicUsize>,
    partition: i32,
    /// Burst writers live across all partitions (shared, capped).
    burst_writers: Arc<std::sync::atomic::AtomicUsize>,
    /// This partition holds (or will create) a burst writer.
    burst: bool,
    /// Records added since the last commit: the indexing rate.
    adds_since_commit: usize,
    /// Consecutive commits a burst writer saw little work.
    quiet_ticks: u32,
    index: Index,
    /// Lazily-held writer. A Tantivy writer costs a >=15MB heap budget plus
    /// indexing threads PER INSTANCE, and one instance per (topic, partition)
    /// held forever is what OOM-killed nodes at a few thousand topics
    /// (measured: hot text alone added ~11GB for 2000 topics). The writer is
    /// only needed while writes are pending: it is created on demand by
    /// `ensure_writer` and dropped by the commit timer once the partition goes
    /// idle. The in-RAM `index`/`reader` stay alive, so searchability is
    /// unaffected — only the mutation machinery is released.
    writer: Option<IndexWriter>,
    /// Uncommitted adds/deletes since the last visibility flip. Lets the
    /// commit timer skip idle partitions instead of churning every writer
    /// (and lets it know when it is safe to release the writer).
    dirty: bool,
    /// Consecutive commit-timer ticks with no pending work. The writer is
    /// released after a short grace period rather than immediately, so a
    /// steady producer slightly slower than the tick interval does not
    /// recreate its writer every other tick.
    idle_ticks: u8,
    /// Commit ticks skipped in a row while busy (see `defer_commit`).
    deferred_ticks: u32,
    /// When buffered docs last became visible (a commit with work).
    last_visible: std::time::Instant,
    /// The highest offset an add left out at the hard cap (`add_batch`): until
    /// an archive covers it, those records are searchable nowhere, so every
    /// commit asks the indexer to archive the partition now.
    skipped_through: Option<i64>,
    reader: IndexReader,
    /// HP-3 Item 2: most recent produce timestamp (ms since epoch) added to
    /// this partition. Sampled at commit time to report visibility lag.
    last_add_produce_ts_ms: Option<i64>,
    /// The archive's fields (the index's schema is the archive's).
    fields: SchemaFields,
    /// The index's directory, read raw (file footers included) by archive
    /// hand-offs ([`HotTextIndex::snapshot`]).
    raw: RamDirectory,
    /// The directory's size, as reported to `chronik_memory_bytes`.
    memory: chronik_monitoring::heap::Reported,
    doc_count: usize,
    min_offset: Option<i64>,
    max_offset: Option<i64>,
    /// Records added below an offset already held (tests of the add order).
    #[cfg(test)]
    out_of_order_adds: usize,
    config: HotTextConfig,
}

impl Drop for HotPartitionIndex {
    /// A partition dropped with a writer (its topic deleted, `forget_topic`)
    /// gives back its writer counts, or the caps on live and burst writers
    /// would count it forever.
    fn drop(&mut self) {
        if self.writer.take().is_some() {
            self.live_writers.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        if std::mem::take(&mut self.burst) {
            self.burst_writers.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl HotPartitionIndex {
    fn new(
        topic: String,
        partition: i32,
        config: HotTextConfig,
        live_writers: Arc<std::sync::atomic::AtomicUsize>,
        burst_writers: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Result<Self> {
        let (schema, fields) = SchemaFields::build_schema();
        let raw = RamDirectory::create();
        let index = Index::create(raw.clone(), schema, archive_settings())
            .map_err(|e| anyhow!("create hot index for {}-{}: {}", topic, partition, e))?;
        chronik_storage::register_analyzer(&index);

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()
            .map_err(|e| anyhow!("create hot reader for {}-{}: {}", topic, partition, e))?;

        Ok(Self {
            topic,
            partition,
            index,
            live_writers,
            burst_writers,
            burst: false,
            adds_since_commit: 0,
            quiet_ticks: 0,
            // Created on first write by ensure_writer(), not up front: most
            // partitions in a many-topic deployment are idle at any moment.
            writer: None,
            dirty: false,
            idle_ticks: 0,
            deferred_ticks: 0,
            last_visible: std::time::Instant::now(),
            skipped_through: None,
            reader,
            last_add_produce_ts_ms: None,
            fields,
            raw,
            memory: chronik_monitoring::heap::Reported::new(chronik_monitoring::heap::Part::HotText),
            doc_count: 0,
            min_offset: None,
            max_offset: None,
            #[cfg(test)]
            out_of_order_adds: 0,
            config,
        })
    }

    /// Get the writer, creating it if this partition has none. See the field
    /// docs on `writer` for why it is lazy.
    fn ensure_writer(&mut self) -> Result<&mut IndexWriter> {
        if self.writer.is_none() {
            let writer = if self.burst {
                let threads = self.config.burst_writer_threads.max(1);
                let heap = self.config.burst_writer_heap_bytes.max(TANTIVY_MIN_HEAP * threads);
                self.index.writer_with_num_threads(threads, heap)
            } else {
                self.index.writer(self.config.writer_heap_bytes.max(TANTIVY_MIN_HEAP))
            };
            let writer = writer
                .map_err(|e| anyhow!("create hot writer for {}-{}: {}", self.topic, self.partition, e))?;
            writer.set_merge_policy(hot_merge_policy(self.config.merge_max_docs));
            self.writer = Some(writer);
            self.live_writers.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(self.writer.as_mut().expect("writer just ensured"))
    }

    /// Drop the writer, freeing its heap arena and indexing threads. Committed
    /// docs remain searchable through `reader`; the next write recreates the
    /// writer via `ensure_writer`. Callers must only release a clean writer —
    /// dropping one with uncommitted adds would lose them.
    fn release_writer(&mut self) {
        debug_assert!(!self.dirty, "releasing a dirty hot writer would drop pending docs");
        if self.writer.take().is_some() {
            self.live_writers.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        if std::mem::take(&mut self.burst) {
            self.burst_writers.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.quiet_ticks = 0;
    }

    /// `value_text`: also index a JSON-object value as one text under `value`
    /// (the topic's `searchable.value.index`); other values always are.
    fn add_batch(&mut self, docs: &[HotDoc], value_text: bool) -> Result<()> {
        // Build documents first (immutable borrows of the schema fields), then
        // feed them to the lazily-created writer.
        let mut tantivy_docs = Vec::with_capacity(docs.len());
        for d in docs {
            tantivy_docs.push(
                archive_document(&self.fields, &d.batch, d.index, self.partition, value_text)
                    .map_err(|e| anyhow!("hot document: {}", e))?,
            );
        }

        let writer = self.ensure_writer()?;
        for doc in tantivy_docs {
            writer
                .add_document(doc)
                .map_err(|e| anyhow!("hot add_document: {}", e))?;
        }
        self.dirty = true;
        self.idle_ticks = 0;
        self.adds_since_commit += docs.len();

        for d in docs {
            self.doc_count += 1;
            let offset = d.offset();
            #[cfg(test)]
            if self.max_offset.is_some_and(|max| offset < max) {
                self.out_of_order_adds += 1;
            }
            self.min_offset = Some(self.min_offset.map_or(offset, |o| o.min(offset)));
            self.max_offset = Some(self.max_offset.map_or(offset, |o| o.max(offset)));
            // HP-3 Item 2: track the newest produce timestamp added since
            // the last commit; consumed there to compute visibility lag.
            self.last_add_produce_ts_ms = Some(
                self.last_add_produce_ts_ms.map_or(d.timestamp(), |t| t.max(d.timestamp())),
            );
        }
        Ok(())
    }

    /// Whether to skip this commit tick: the partition is ingesting fast
    /// (`busy_docs_per_tick` records per tick or more, on average since its
    /// last commit) and fewer than `busy_commit_ticks` ticks have
    /// passed.
    ///
    /// Every commit closes a segment, and the merges that follow cost about as
    /// much CPU as indexing the records: with a commit every 100 ms, a searchable
    /// topic under 1024 producers spent ~38% of the broker's CPU merging hot
    /// segments and wrote 71,600 msg/s; committing every 500 ms wrote 104,000
    /// (+40%), with hot searches as fast. A quiet partition still commits every
    /// tick, so a single record stays searchable within ~20 ms; a busy one
    /// within `busy_commit_ticks` ticks.
    fn defer_commit(&mut self) -> bool {
        let every = self.config.busy_commit_ticks.max(1);
        if !self.dirty || every <= 1 {
            self.deferred_ticks = 0;
            return false;
        }
        // A partition that qualifies for a burst writer, while one is free,
        // commits now: the writer is swapped only after a commit
        // (`adapt_writer`), and deferring left a 1M-record burst on the small
        // writer until its backlog drained: searchable after 9.3 s instead of
        // 4.5 s.
        if !self.burst
            && self.adds_since_commit >= self.config.burst_threshold_docs.max(1)
            && self.burst_writers.load(std::sync::atomic::Ordering::Relaxed) < self.config.max_burst_writers
        {
            self.deferred_ticks = 0;
            return false;
        }
        let ticks = self.deferred_ticks + 1;
        let busy = self.adds_since_commit >= self.config.busy_docs_per_tick.max(1).saturating_mul(ticks as usize);
        if busy && ticks < every {
            self.deferred_ticks = ticks;
            return true;
        }
        self.deferred_ticks = 0;
        false
    }

    /// Flip in-memory buffer visibility. Tantivy name is `commit` — no disk writes.
    /// Returns whether there was pending work: a clean partition is a no-op, so
    /// the commit timer does not churn thousands of idle writers every tick.
    fn make_visible(&mut self) -> Result<bool> {
        // Every tick, clean or not: merges and trims change the size between
        // commits.
        self.memory.set(self.raw.total_mem_usage());
        if !self.dirty {
            return Ok(false);
        }
        self.ensure_writer()?
            .commit()
            .map_err(|e| anyhow!("hot writer commit: {}", e))?;
        self.reader
            .reload()
            .map_err(|e| anyhow!("hot reader reload: {}", e))?;
        self.dirty = false;
        self.last_visible = std::time::Instant::now();
        Ok(true)
    }

    /// The handles a search needs, cloned: see [`HotSearchView`].
    fn view(&self) -> HotSearchView {
        HotSearchView {
            topic: self.topic.clone(),
            partition: self.partition,
            index: self.index.clone(),
            reader: self.reader.clone(),
            fields: self.fields.clone(),
        }
    }

    /// After a commit (nothing pending): give a bursting partition a large
    /// writer, and take it back once the burst is over.
    ///
    /// One small writer (the minimum heap: one indexing thread) indexes about
    /// 60K records/s, so a 1M-record burst took ~15 s to become searchable; a
    /// large one, ~2 s. Small by default because every active partition holds
    /// a writer and thousands of them once exhausted memory; large ones are
    /// capped across all partitions (`max_burst_writers`).
    fn adapt_writer(&mut self) {
        let adds = std::mem::take(&mut self.adds_since_commit);
        let threshold = self.config.burst_threshold_docs.max(1);
        if self.burst {
            // Back to small after ~5 s of commits well under the burst rate.
            self.quiet_ticks = if adds * 4 < threshold { self.quiet_ticks + 1 } else { 0 };
            if self.quiet_ticks >= 50 && !self.dirty {
                self.release_writer();
            }
            return;
        }
        if adds < threshold || self.dirty {
            return;
        }
        let max = self.config.max_burst_writers;
        let reserved = self
            .burst_writers
            .try_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |n| {
                (n < max).then_some(n + 1)
            })
            .is_ok();
        if !reserved {
            return;
        }
        // The writer is clean (just committed): replacing it loses nothing.
        self.release_writer();
        self.burst = true;
        if let Err(e) = self.ensure_writer() {
            debug!(topic = %self.topic, partition = self.partition, "hot: burst writer not created: {}", e);
            self.burst = false;
            self.burst_writers.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        } else {
            trace!(topic = %self.topic, partition = self.partition, adds, "hot: burst writer");
        }
    }

    /// Docs with offsets in `[lo, hi]`.
    fn offset_range(&self, lo: i64, hi: i64) -> RangeQuery {
        RangeQuery::new(
            Bound::Included(Term::from_field_i64(self.fields.offset, lo)),
            Bound::Included(Term::from_field_i64(self.fields.offset, hi)),
        )
    }

    /// Drop all docs with offset <= threshold: one range delete, then the
    /// counters from the offset fast field (no stored document is decoded).
    fn evict_up_to(&mut self, threshold: i64) -> Result<usize> {
        if self.min_offset.is_none_or(|min| min > threshold) {
            return Ok(0);
        }
        let evicted_before = self.doc_count;
        let query = self.offset_range(i64::MIN, threshold);
        self.ensure_writer()?
            .delete_query(Box::new(query))
            .map_err(|e| anyhow!("hot delete: {}", e))?;
        self.dirty = true;
        self.make_visible()?;
        self.recompute_counters()?;

        let evicted = evicted_before.saturating_sub(self.doc_count);
        trace!(
            topic = %self.topic,
            partition = self.partition,
            threshold,
            evicted,
            "hot: evicted docs"
        );
        Ok(evicted)
    }

    /// Drop every doc at or above `from` (the log was cut there). Returns
    /// how many went.
    fn drop_from(&mut self, from: i64) -> Result<usize> {
        if self.max_offset.is_none_or(|max| max < from) {
            return Ok(0);
        }
        let before = self.doc_count;
        let query = self.offset_range(from, i64::MAX);
        self.ensure_writer()?
            .delete_query(Box::new(query))
            .map_err(|e| anyhow!("hot delete: {}", e))?;
        self.dirty = true;
        self.make_visible()?;
        self.recompute_counters()?;
        Ok(before.saturating_sub(self.doc_count))
    }

    /// Live docs and their offset range, from the reader as it stands.
    fn recompute_counters(&mut self) -> Result<()> {
        let searcher = self.reader.searcher();
        let mut count = 0usize;
        let mut min: Option<i64> = None;
        let mut max: Option<i64> = None;
        for seg_reader in searcher.segment_readers() {
            let offsets = seg_reader
                .fast_fields()
                .i64("_offset")
                .map_err(|e| anyhow!("hot offset column: {}", e))?;
            for doc_id in seg_reader.doc_ids_alive() {
                count += 1;
                if let Some(off) = offsets.first(doc_id) {
                    min = Some(min.map_or(off, |m| m.min(off)));
                    max = Some(max.map_or(off, |m| m.max(off)));
                }
            }
        }
        self.doc_count = count;
        self.min_offset = min;
        self.max_offset = max;
        Ok(())
    }

    fn over_capacity(&self) -> bool {
        self.doc_count > self.config.max_docs_per_partition
    }

    /// HP-1.7: Total doc count across segments INCLUDING tombstoned deletes.
    /// Tantivy's deletes mark docs invisible but keep their bytes in segments
    /// until merge, so this is the honest proxy for RAM pressure.
    fn total_including_deleted(&self) -> usize {
        let searcher = self.reader.searcher();
        searcher
            .segment_readers()
            .iter()
            .map(|s| s.max_doc() as usize)
            .sum()
    }

    /// Keep the partition near `max_docs_per_partition` without making any
    /// record unsearchable. Called from the commit timer.
    ///
    /// Only offsets an archive covers (`archived_through`, the highest
    /// archived offset) are dropped, and of those only what lies outside the
    /// newest `max_docs_per_partition` offsets. Until the indexer archives a
    /// burst, the hot index is the only place it can be searched, so it grows
    /// past the soft cap. `hard_max_docs_per_partition` bounds that: past it
    /// the oldest docs go regardless, and how many of them no archive covered
    /// is returned so the caller can count and report them.
    ///
    /// Returns `(evicted, evicted_unarchived)`.
    fn trim_to_capacity(&mut self, archived_through: Option<i64>) -> Result<(usize, usize)> {
        if !self.over_capacity() {
            return Ok((0, 0));
        }
        let Some(max_off) = self.max_offset else {
            return Ok((0, 0));
        };
        let covered = archived_through.unwrap_or(-1);
        let window = max_off.saturating_sub(self.config.max_docs_per_partition as i64);
        let mut threshold = window.min(covered);
        let mut unarchived = 0usize;
        if self.doc_count > self.config.hard_max_docs_per_partition {
            let hard = max_off.saturating_sub(self.config.hard_max_docs_per_partition as i64);
            if hard > threshold {
                threshold = hard;
                if hard > covered {
                    let lost = self.offset_range(covered.saturating_add(1), hard);
                    unarchived = self
                        .reader
                        .searcher()
                        .search(&lost, &Count)
                        .map_err(|e| anyhow!("hot count: {}", e))?;
                }
            }
        }
        if threshold < 0 {
            return Ok((0, 0));
        }
        Ok((self.evict_up_to(threshold)?, unarchived))
    }

    /// Reclaim the memory of deleted docs once they outnumber the live ones
    /// (and the soft cap): merge every segment, which drops them. Deleting
    /// only marks docs; under steady trimming the marked bytes would otherwise
    /// grow without bound. Merging costs O(live docs) and runs after at least
    /// as many deletes, so it is amortised O(1) per evicted doc.
    ///
    /// Returns whether a merge ran. A merge the writer's own merge policy is
    /// already running on these segments is refused by Tantivy; that is not
    /// an error, the next commit retries.
    fn purge_deleted(&mut self) -> Result<bool> {
        let deleted = self.total_including_deleted().saturating_sub(self.doc_count);
        if deleted < self.doc_count.max(self.config.max_docs_per_partition.max(1)) {
            return Ok(false);
        }
        let segments = self
            .index
            .searchable_segment_ids()
            .map_err(|e| anyhow!("hot segments: {}", e))?;
        if segments.is_empty() {
            return Ok(false);
        }
        match self.ensure_writer()?.merge(&segments).wait() {
            Ok(_) => {}
            Err(e) => {
                debug!(topic = %self.topic, partition = self.partition, "hot: merge deferred: {}", e);
                return Ok(false);
            }
        }
        self.reader
            .reload()
            .map_err(|e| anyhow!("hot reader reload: {}", e))?;
        Ok(true)
    }
}

/// Per-(topic, partition) in-memory Tantivy indexes for NRT search.
pub struct HotTextIndex {
    partitions: DashMap<(String, i32), Arc<RwLock<HotPartitionIndex>>>,
    /// Each partition's search handles, kept beside `partitions` so searches
    /// do not take the partition lock (see `HotSearchView`). Inserted and
    /// removed with the partition.
    views: DashMap<(String, i32), HotSearchView>,
    /// Each topic's partitions in `partitions`. Finding a topic's partitions
    /// walked every entry, and a search across all topics did that once per
    /// topic: on 5,903 partitions of ~2,000 topics most of an all-topic
    /// search went there.
    by_topic: DashMap<String, std::collections::BTreeSet<i32>>,
    config: HotTextConfig,
    /// Live writers across all partitions of THIS index — the burst-cap input.
    live_writers: Arc<std::sync::atomic::AtomicUsize>,
    /// Burst (large) writers across all partitions of this index.
    burst_writers: Arc<std::sync::atomic::AtomicUsize>,
    /// Highest offset an archive covers, per partition, as announced by the
    /// indexer (or found in the catalogue at boot). Kept apart from the
    /// partition entries so it survives an idle partition being reaped. Only
    /// offsets at or below it may be trimmed.
    archived: DashMap<(String, i32), i64>,
    /// Topics with `searchable.value.index=true`: their JSON-object values are
    /// also indexed as one text under `value` (`set_value_text_indexed`).
    value_text_on: DashMap<String, ()>,
    /// When the last "evicted before archived" warning was logged (unix s).
    unarchived_warned_at: std::sync::atomic::AtomicU64,
    /// Docs each partition held at its last commit, readable without the
    /// partition lock (produce consults it for throttled topics).
    held: DashMap<(String, i32), usize>,
    /// Records handed to the hot index by produce and not yet added (the
    /// hand-off is asynchronous, and under a burst it queues).
    queued: DashMap<(String, i32), usize>,
    /// Bytes of those records, every partition together (see `try_queue`).
    queued_bytes: std::sync::atomic::AtomicU64,
    /// Records of throttled topics admitted by produce and not yet handed
    /// over (see `try_reserve`).
    reserved: DashMap<(String, i32), usize>,
    /// The order each partition's batches are added in (see [`HotTicket`]).
    orders: DashMap<(String, i32), Arc<std::sync::Mutex<AddOrder>>>,
    /// Offsets of each partition that are not for search (transaction
    /// markers, records of aborted transactions) and that no archive stands
    /// for yet, as merged ranges in offset order (see [`Self::note_hidden`]).
    hidden: DashMap<(String, i32), Vec<(i64, i64)>>,
}

/// The order one partition's batches are added in.
#[derive(Default)]
struct AddOrder {
    /// The next ticket to hand out.
    next_ticket: u64,
    /// The next ticket to add.
    next_add: u64,
    /// Tickets handed in and not added yet, with their records (`None`: given
    /// up).
    ready: std::collections::BTreeMap<u64, Option<Vec<HotDoc>>>,
    /// A task is adding what is ready.
    adding: bool,
}

/// A batch's place in the order its partition's batches are added to the hot
/// index.
///
/// Produce hands each batch over on a task of its own, after its WAL write,
/// and tasks run in any order: a batch could be added, and committed, before
/// the one before it. A search in between saw the later offsets and not the
/// earlier ones, so a count was short of the highest offset it showed until
/// the next commit (100 ms and more). Produce takes a ticket where the
/// batches' own order is fixed (under the partition's append lock) and hands
/// the batch in with it later; a batch is added once every earlier ticket was
/// handed in or dropped. A ticket dropped without its batch (a failed write,
/// a request the client abandoned) holds nothing up.
pub struct HotTicket {
    index: Arc<HotTextIndex>,
    order: Arc<std::sync::Mutex<AddOrder>>,
    topic: String,
    partition: i32,
    ticket: u64,
    handed_in: bool,
}

impl HotTicket {
    /// Hand the batch in. Returns once it is added, or once a task already
    /// adding this partition's batches has it to add in its turn.
    pub async fn add(mut self, docs: Vec<HotDoc>) {
        self.handed_in = true;
        self.order.lock().unwrap().ready.insert(self.ticket, Some(docs));
        self.index.add_in_order(&self.order, &self.topic, self.partition).await;
    }
}

impl Drop for HotTicket {
    fn drop(&mut self) {
        if self.handed_in {
            return;
        }
        let waiting = {
            let mut order = self.order.lock().unwrap();
            order.ready.insert(self.ticket, None);
            !order.adding && order.ready.len() > 1
        };
        // Batches handed in behind this ticket were waiting for it: add them
        // now (without a runtime, the next batch handed in does).
        if waiting {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let (index, order) = (self.index.clone(), self.order.clone());
                let (topic, partition) = (std::mem::take(&mut self.topic), self.partition);
                runtime.spawn(async move { index.add_in_order(&order, &topic, partition).await });
            }
        }
    }
}

impl HotTextIndex {
    /// The partition's next place in the order its batches are added in. Take
    /// it where that order is fixed; see [`HotTicket`].
    pub fn ticket(self: &Arc<Self>, topic: &str, partition: i32) -> HotTicket {
        let order = self.orders.entry((topic.to_string(), partition)).or_default().clone();
        let ticket = {
            let mut o = order.lock().unwrap();
            o.next_ticket += 1;
            o.next_ticket - 1
        };
        HotTicket { index: self.clone(), order, topic: topic.to_string(), partition, ticket, handed_in: false }
    }

    /// Add the batches whose turn it is, in ticket order, unless a task is at
    /// it already (it takes what was handed in meanwhile before it stops).
    async fn add_in_order(&self, order: &Arc<std::sync::Mutex<AddOrder>>, topic: &str, partition: i32) {
        /// Lets the next task add, also when this one is dropped mid-add.
        struct Adding<'a>(&'a std::sync::Mutex<AddOrder>);
        impl Drop for Adding<'_> {
            fn drop(&mut self) {
                self.0.lock().unwrap().adding = false;
            }
        }
        loop {
            let batches: Vec<Vec<HotDoc>> = {
                let mut o = order.lock().unwrap();
                if o.adding {
                    return;
                }
                let mut due = Vec::new();
                while o.ready.first_key_value().is_some_and(|(ticket, _)| *ticket == o.next_add) {
                    if let Some((_, Some(docs))) = o.ready.pop_first() {
                        due.push(docs);
                    }
                    o.next_add += 1;
                }
                if due.is_empty() {
                    return;
                }
                o.adding = true;
                due
            };
            let _adding = Adding(order);
            for docs in batches {
                if let Err(e) = self.add_batch(topic, partition, &docs).await {
                    trace!(topic, partition, "hot_text_index add_batch failed: {}", e);
                }
                self.note_done(topic, partition, &docs);
            }
        }
    }

    pub fn new(config: HotTextConfig) -> Self {
        Self {
            partitions: DashMap::new(),
            views: DashMap::new(),
            by_topic: DashMap::new(),
            config,
            live_writers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            burst_writers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            archived: DashMap::new(),
            value_text_on: DashMap::new(),
            unarchived_warned_at: std::sync::atomic::AtomicU64::new(0),
            held: DashMap::new(),
            queued: DashMap::new(),
            queued_bytes: std::sync::atomic::AtomicU64::new(0),
            reserved: DashMap::new(),
            orders: DashMap::new(),
            hidden: DashMap::new(),
        }
    }

    /// The (topic, partition) keys of `topic`'s partitions.
    fn topic_keys(&self, topic: &str) -> Vec<(String, i32)> {
        self.by_topic
            .get(topic)
            .map(|parts| parts.iter().map(|p| (topic.to_string(), *p)).collect())
            .unwrap_or_default()
    }

    fn get_or_create(&self, topic: &str, partition: i32) -> Result<Arc<RwLock<HotPartitionIndex>>> {
        if let Some(entry) = self.partitions.get(&(topic.to_string(), partition)) {
            return Ok(entry.clone());
        }
        let part = HotPartitionIndex::new(
            topic.to_string(),
            partition,
            self.config.clone(),
            Arc::clone(&self.live_writers),
            Arc::clone(&self.burst_writers),
        )?;
        // One entry per partition even when two callers create it at once:
        // a second insert replaced the first, and records added to it were
        // lost.
        let arc = match self.partitions.entry((topic.to_string(), partition)) {
            dashmap::mapref::entry::Entry::Occupied(e) => e.get().clone(),
            dashmap::mapref::entry::Entry::Vacant(v) => {
                // Under the partition's entry: no search can find a view whose
                // partition is not the one stored.
                self.views.insert((topic.to_string(), partition), part.view());
                v.insert(Arc::new(RwLock::new(part))).clone()
            }
        };
        self.by_topic.entry(topic.to_string()).or_default().insert(partition);
        Ok(arc)
    }

    /// Record that an archive covers the partition up to `max_offset`
    /// (inclusive). Never lowers what is known.
    pub fn note_archived(&self, topic: &str, partition: i32, max_offset: i64) {
        let key = (topic.to_string(), partition);
        self.hidden.remove_if_mut(&key, |_, ranges| {
            ranges.retain(|(_, hi)| *hi > max_offset);
            ranges.is_empty()
        });
        self.archived
            .entry(key)
            .and_modify(|v| *v = (*v).max(max_offset))
            .or_insert(max_offset);
    }

    /// The partition's offsets `first..=last` are not for search: a
    /// transaction marker, or records of an aborted transaction, which a
    /// `read_committed` consumer is never given. The index holds no document
    /// for them; the ranges say that nothing is missing there
    /// ([`Self::hidden_ranges`], for the coverage check). Forgotten once an
    /// archive stands for them.
    pub fn note_hidden(&self, topic: &str, partition: i32, first: i64, last: i64) {
        /// Ranges kept per partition: more than a partition has between two
        /// archives, short of a log of nothing but aborted transactions.
        const MOST: usize = 4096;
        let mut ranges = self.hidden.entry((topic.to_string(), partition)).or_default();
        match ranges.last().copied() {
            // The usual cases: right after the last range, or further on.
            Some((lo, hi)) if first == hi + 1 => {
                ranges.pop();
                ranges.push((lo, last));
            }
            Some((_, hi)) if first > hi + 1 => ranges.push((first, last)),
            None => ranges.push((first, last)),
            // Out of order (boot warm-up while produce goes on): merge anew.
            Some(_) => {
                ranges.push((first, last));
                ranges.sort_unstable();
                let mut merged: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
                for &(lo, hi) in ranges.iter() {
                    match merged.last_mut() {
                        Some((_, end)) if lo <= *end + 1 => *end = (*end).max(hi),
                        _ => merged.push((lo, hi)),
                    }
                }
                *ranges = merged;
            }
        }
        if ranges.len() > MOST {
            let extra = ranges.len() - MOST;
            ranges.drain(..extra);
        }
    }

    /// See [`Self::note_hidden`].
    pub fn hidden_ranges(&self, topic: &str, partition: i32) -> Vec<(i64, i64)> {
        self.hidden.get(&(topic.to_string(), partition)).map(|r| r.clone()).unwrap_or_default()
    }

    /// Records of the partition up to `last` were not handed to the index
    /// (more of them waited for a transaction to end than it may hold): like
    /// records an add leaves out at the hard cap, they are searchable once
    /// archived, and the partition asks for that until then.
    pub async fn note_skipped(&self, topic: &str, partition: i32, records: u64, last: i64) -> Result<()> {
        chronik_monitoring::MetricsRecorder::record_hot_text_skipped_full(records);
        let part = self.get_or_create(topic, partition)?;
        let mut guard = part.write().await;
        guard.skipped_through = guard.skipped_through.max(Some(last));
        chronik_storage::wal_indexer::request_indexing(topic, partition);
        Ok(())
    }

    /// Highest offset an archive is known to cover for the partition.
    pub fn archived_through(&self, topic: &str, partition: i32) -> Option<i64> {
        self.archived.get(&(topic.to_string(), partition)).map(|v| *v)
    }

    /// Most docs a partition holds before records no archive covers are
    /// dropped. Warm-up reads at most this many.
    pub fn hard_max_docs(&self) -> usize {
        self.config.hard_max_docs_per_partition
    }

    /// Records of the partition the hot index holds or will hold: docs at its
    /// last commit plus those handed over and not yet added. Past the soft cap
    /// they are records no archive covers yet.
    pub fn pending_docs(&self, topic: &str, partition: i32) -> usize {
        let key = (topic.to_string(), partition);
        self.held.get(&key).map(|v| *v).unwrap_or(0)
            + self.queued.get(&key).map(|v| *v).unwrap_or(0)
            + self.reserved.get(&key).map(|v| *v).unwrap_or(0)
    }

    /// Admit `n` more records of the partition if, with them, it stays within
    /// `limit` pending records (or nothing is pending, so a batch larger than
    /// the limit is not refused forever). Check and reservation are one step,
    /// so concurrent produce requests (a pipelining client sends many at
    /// once) cannot all pass a check that only one of them fits. Release with
    /// [`Self::release`] once the records were handed over (or not written).
    pub fn try_reserve(&self, topic: &str, partition: i32, n: usize, limit: usize) -> bool {
        let key = (topic.to_string(), partition);
        let others = self.held.get(&key).map(|v| *v).unwrap_or(0) + self.queued.get(&key).map(|v| *v).unwrap_or(0);
        let mut reserved = self.reserved.entry(key).or_insert(0);
        let pending = others + *reserved;
        if pending + n <= limit || pending == 0 {
            *reserved += n;
            true
        } else {
            false
        }
    }

    /// See [`Self::try_reserve`].
    pub fn release(&self, topic: &str, partition: i32, n: usize) {
        if let Some(mut v) = self.reserved.get_mut(&(topic.to_string(), partition)) {
            *v = v.saturating_sub(n);
        }
    }

    /// One partition's copy was removed from this node: drop everything held
    /// for it, its archived watermark included.
    pub fn forget_partition(&self, topic: &str, partition: i32) {
        let key = (topic.to_string(), partition);
        if self.partitions.remove(&key).is_some() {
            self.views.remove(&key);
        }
        if let Some(mut set) = self.by_topic.get_mut(topic) {
            set.remove(&partition);
        }
        self.by_topic.remove_if(topic, |_, set| set.is_empty());
        self.archived.remove(&key);
        self.held.remove(&key);
        self.queued.remove(&key);
        self.reserved.remove(&key);
        self.orders.remove(&key);
        self.hidden.remove(&key);
    }

    /// The topic was deleted: drop everything held for it, its archived
    /// watermarks included, so a topic recreated under the name starts clean.
    pub fn forget_topic(&self, topic: &str) {
        // Views go under their partition's entry, as they are inserted: a
        // partition re-created meanwhile keeps its new view.
        self.partitions.retain(|(t, p), _| {
            if t == topic {
                self.views.remove(&(t.clone(), *p));
                false
            } else {
                true
            }
        });
        self.by_topic.remove(topic);
        self.archived.retain(|(t, _), _| t != topic);
        self.held.retain(|(t, _), _| t != topic);
        self.queued.retain(|(t, _), _| t != topic);
        self.reserved.retain(|(t, _), _| t != topic);
        self.orders.retain(|(t, _), _| t != topic);
        self.hidden.retain(|(t, _), _| t != topic);
    }

    /// The partition's log was cut at `new_end` (a follower discarding a
    /// divergent tail): drop the docs at or above it, and lower the archived
    /// watermark below it, since the archive was cut too.
    pub async fn truncate(&self, topic: &str, partition: i32, new_end: i64) -> Result<usize> {
        let key = (topic.to_string(), partition);
        if let Some(mut archived) = self.archived.get_mut(&key) {
            *archived = (*archived).min(new_end - 1);
        }
        if let Some(mut hidden) = self.hidden.get_mut(&key) {
            hidden.retain_mut(|(lo, hi)| {
                *hi = (*hi).min(new_end - 1);
                *lo <= *hi
            });
        }
        let Some(part) = self.partitions.get(&key).map(|e| e.clone()) else {
            return Ok(0);
        };
        let mut guard = part.write().await;
        let dropped = guard.drop_from(new_end)?;
        self.held.insert(key, guard.doc_count);
        Ok(dropped)
    }

    /// `n` records of the partition are on their way to `add_batch`. Pair
    /// with [`Self::note_added`] once they are added (or skipped).
    pub fn note_queued(&self, topic: &str, partition: i32, n: usize) {
        *self.queued.entry((topic.to_string(), partition)).or_insert(0) += n;
    }

    /// Queue `docs` (one batch) for adding, unless the hot index is at its
    /// memory bound (`max_bytes`), the records already queued take a quarter
    /// of it, or the process is short of memory
    /// (`chronik_storage::memory_pressure`): then `false`, and the batch is left to the archive, as
    /// records an add leaves out at a partition's hard cap are. Produce hands
    /// batches over faster than a burst can be indexed, and every one waited
    /// in memory: 4 GB of them when a broker under an 8 GB limit was killed
    /// (#274). One batch is always taken when nothing is queued. Pair with
    /// [`Self::note_done`].
    pub fn try_queue(&self, topic: &str, partition: i32, docs: &[HotDoc]) -> bool {
        use std::sync::atomic::Ordering;
        let bytes = docs_bytes(docs);
        let max = self.config.max_bytes;
        if max > 0 && chronik_storage::memory_pressure::high() {
            return false;
        }
        if max > 0 {
            if chronik_monitoring::heap::part_bytes(chronik_monitoring::heap::Part::HotText) >= max {
                return false;
            }
            let budget = max / 4;
            let mut queued = self.queued_bytes.load(Ordering::Acquire);
            loop {
                if queued > 0 && queued.saturating_add(bytes) > budget {
                    return false;
                }
                match self.queued_bytes.compare_exchange_weak(queued, queued + bytes, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => break,
                    Err(now) => queued = now,
                }
            }
        } else {
            self.queued_bytes.fetch_add(bytes, Ordering::AcqRel);
        }
        self.note_queued(topic, partition, docs.len());
        true
    }

    /// Queued `docs` were added, or given up: see [`Self::try_queue`].
    pub fn note_done(&self, topic: &str, partition: i32, docs: &[HotDoc]) {
        use std::sync::atomic::Ordering;
        let bytes = docs_bytes(docs);
        let _ = self.queued_bytes.fetch_update(Ordering::AcqRel, Ordering::Acquire, |q| Some(q.saturating_sub(bytes)));
        self.note_added(topic, partition, docs.len());
    }

    /// Bytes of records queued for adding, every partition together.
    pub fn queued_bytes(&self) -> u64 {
        self.queued_bytes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// See [`Self::note_queued`].
    pub fn note_added(&self, topic: &str, partition: i32, n: usize) {
        if let Some(mut v) = self.queued.get_mut(&(topic.to_string(), partition)) {
            *v = v.saturating_sub(n);
        }
    }

    /// The topic's `searchable.value.index`: whether its JSON-object values
    /// are also indexed as one text under `value` (off unless set on, as the
    /// topic config). Applies to records added from now on.
    pub fn set_value_text_indexed(&self, topic: &str, on: bool) {
        if on {
            self.value_text_on.insert(topic.to_string(), ());
        } else {
            self.value_text_on.remove(topic);
        }
    }

    /// Insert a batch of docs into (topic, partition). Does not make them
    /// visible to readers — call `commit` (or rely on the background timer).
    pub async fn add_batch(&self, topic: &str, partition: i32, docs: &[HotDoc]) -> Result<()> {
        if docs.is_empty() {
            return Ok(());
        }
        // A record at or below the archived watermark is usually just late:
        // produce hands records over asynchronously, and the indexer can
        // archive them from the WAL before they arrive here. A watermark
        // from an earlier life of the partition is cleared where that life
        // ends instead (`forget_topic`, `truncate`). (Clearing it on any such
        // record, as this used to, did so on every late batch under load:
        // archived records could then no longer be trimmed, filled the hot
        // index to its hard cap and were evicted as if unarchived.)
        let part = self.get_or_create(topic, partition)?;
        let mut guard = part.write().await;
        // At the hard cap the partition holds only records no archive covers
        // yet (archived ones are trimmed first). Indexing more would only have
        // the next commit evict the oldest of them again, unsearchable until
        // archived either way: under a 10M-record burst 9M records were indexed
        // and then thrown away, and that CPU was the archiver's. Index what
        // fits, oldest first so the hot range stays contiguous; the archive
        // covers the rest.
        let full = self.config.max_bytes > 0
            && chronik_monitoring::heap::part_bytes(chronik_monitoring::heap::Part::HotText) >= self.config.max_bytes;
        let room = if full { 0 } else { self.config.hard_max_docs_per_partition.saturating_sub(guard.doc_count) };
        let docs = if docs.len() > room {
            chronik_monitoring::MetricsRecorder::record_hot_text_skipped_full((docs.len() - room) as u64);
            let last = docs.iter().map(HotDoc::offset).max();
            guard.skipped_through = guard.skipped_through.max(last);
            chronik_storage::wal_indexer::request_indexing(topic, partition);
            if room == 0 {
                return Ok(());
            }
            &docs[..room]
        } else {
            docs
        };
        let value_text = self.value_text_on.contains_key(topic);
        guard.add_batch(docs, value_text)?;
        // Counted from here, not from the next commit (see pending_docs).
        self.held.insert((topic.to_string(), partition), guard.doc_count);
        chronik_monitoring::MetricsRecorder::record_hot_text_add(docs.len() as u64);
        // The commit timer skips a partition whose lock is busy (`commit_if_free`),
        // and under a burst its adds keep it busy: commit here once a commit is
        // as overdue as a busy partition's ever gets (`busy_commit_ticks`
        // intervals), so records become visible while the backlog drains.
        let due = std::time::Duration::from_millis(
            self.config.commit_interval_ms.saturating_mul(self.config.busy_commit_ticks.max(1) as u64),
        );
        if guard.dirty && guard.last_visible.elapsed() >= due {
            self.commit_locked(topic, partition, &mut guard, true)?;
        }
        // Burst cap: during bulk topic creation thousands of partitions acquire
        // writers within one commit window and the sequential commit timer cannot
        // release them fast enough — unbounded writers OOM the node. Once too
        // many are live, make this batch visible NOW and release the writer
        // rather than waiting for the idle timer. RAM-only commit, ~ms; steady
        // high-throughput partitions stay under the cap and keep their writers.
        if self.live_writers.load(std::sync::atomic::Ordering::Relaxed) > hot_writer_burst_cap() {
            guard.make_visible()?;
            guard.release_writer();
        }
        if guard.over_capacity() {
            // Over-capacity is recovered by the commit-timer trim once an
            // archive covers the oldest docs. Just trace here: noisy at bulk
            // throughput.
            trace!(
                topic, partition,
                doc_count = guard.doc_count,
                limit = self.config.max_docs_per_partition,
                "hot text: over capacity (trimmed on commit once archived)"
            );
        }
        Ok(())
    }

    /// The committed segments of `(topic, partition)` for an archive hand-off
    /// ([`chronik_storage::hot_handoff`]), its pending adds made visible
    /// first; `None` without a hot index there. The partition goes on
    /// indexing, merging and trimming once this returns.
    pub async fn snapshot(
        &self,
        topic: &str,
        partition: i32,
    ) -> Result<Option<chronik_storage::hot_handoff::IndexSnapshot>> {
        let Some(part) = self.partitions.get(&(topic.to_string(), partition)).map(|e| e.clone()) else {
            return Ok(None);
        };
        let mut guard = part.write().await;
        if guard.dirty {
            guard.make_visible()?;
        }
        let snapshot = chronik_storage::hot_handoff::IndexSnapshot::take(&guard.index, &guard.raw)
            .map_err(|e| anyhow!("hot snapshot of {}-{}: {}", topic, partition, e))?;
        Ok(Some(snapshot))
    }

    /// How many consecutive no-work commit ticks a partition may sit on its
    /// writer before it is released. A small grace period so a producer
    /// slightly slower than the tick interval does not thrash writer
    /// create/drop on alternating ticks.
    const WRITER_IDLE_RELEASE_TICKS: u8 = 2;

    /// Flip buffer visibility for a single partition. Background-timer path.
    /// Also trims the partition to `max_docs_per_partition` if over capacity,
    /// releases the writer once the partition goes idle, and reaps the entry
    /// entirely once it is both idle and empty (cold search covers evicted
    /// offsets). The release/reap steps are what keep hot-text memory bounded
    /// by the ACTIVE partition set instead of every partition ever written —
    /// one Tantivy writer per partition held forever OOM-killed nodes at a few
    /// thousand topics.
    pub async fn commit(&self, topic: &str, partition: i32) -> Result<()> {
        let Some(entry) = self.partitions.get(&(topic.to_string(), partition)) else {
            return Ok(());
        };
        let part = entry.clone();
        drop(entry);
        let remove_entry = {
            let mut guard = part.write().await;
            self.commit_locked(topic, partition, &mut guard, false)?
        };
        self.finish_commit(topic, partition, remove_entry);
        Ok(())
    }

    /// The commit timer's path. A partition whose lock is held is being added
    /// to, and its add path commits it when due (`add_batch`): waiting for the
    /// lock here queued the timer behind every pending produce batch, so during
    /// a burst nothing became visible until the backlog drained (7.7M records
    /// indexed, 59,619 searchable), and every partition after it in the round
    /// waited too.
    pub async fn commit_if_free(&self, topic: &str, partition: i32) -> Result<()> {
        let Some(entry) = self.partitions.get(&(topic.to_string(), partition)) else {
            return Ok(());
        };
        let part = entry.clone();
        drop(entry);
        let remove_entry = {
            let Ok(mut guard) = part.try_write() else {
                return Ok(());
            };
            self.commit_locked(topic, partition, &mut guard, false)?
        };
        self.finish_commit(topic, partition, remove_entry);
        Ok(())
    }

    /// The commit itself, under the partition's lock. `from_add`: called by
    /// an add that found the partition's commit overdue, which commits now
    /// rather than deferring again. Returns whether the partition is idle and
    /// empty and can be dropped once the lock is released.
    fn commit_locked(
        &self,
        topic: &str,
        partition: i32,
        guard: &mut HotPartitionIndex,
        from_add: bool,
    ) -> Result<bool> {
        let archived_through = self.archived_through(topic, partition);
        // Records left out at the hard cap wait for their archive: keep asking
        // for it, even on a deferred tick, until it covers them.
        if let Some(skipped) = guard.skipped_through {
            if archived_through.is_some_and(|a| a >= skipped) {
                guard.skipped_through = None;
            } else {
                chronik_storage::wal_indexer::request_indexing(topic, partition);
            }
        }
        if from_add {
            guard.deferred_ticks = 0;
        } else if guard.defer_commit() {
            return Ok(false);
        }
        let had_work = guard.make_visible()?;

        let remove = if had_work {
            chronik_monitoring::MetricsRecorder::record_hot_text_commit();
            // HP-3 Item 2: emit a visibility lag sample for the newest doc
            // that just became visible. Consume the marker so we only sample
            // on commits that actually made new docs visible.
            if let Some(ts_ms) = guard.last_add_produce_ts_ms.take() {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(ts_ms);
                let lag = (now_ms - ts_ms).max(0) as u64;
                chronik_monitoring::MetricsRecorder::record_hot_text_visibility_lag(lag);
            }
            // Bound RAM: drop archived offsets outside the sliding window
            // (and, past the hard cap, the oldest regardless).
            let (trimmed, unarchived) = guard.trim_to_capacity(archived_through)?;
            if trimmed > 0 {
                trace!(topic, partition, trimmed, "hot text: trimmed on commit");
                chronik_monitoring::MetricsRecorder::record_hot_text_trim(trimmed as u64);
            }
            if unarchived > 0 {
                chronik_monitoring::MetricsRecorder::record_hot_text_evicted_unarchived(unarchived as u64);
                self.warn_unarchived(topic, partition, unarchived, archived_through);
            }
            // Past the soft cap the hot index holds only records no archive
            // covers yet. Halfway to the hard cap, ask the indexer to start
            // on them now instead of at its next scheduled run.
            if guard.doc_count > self.config.hard_max_docs_per_partition / 2 {
                chronik_storage::wal_indexer::request_indexing(topic, partition);
            }
            self.held.insert((topic.to_string(), partition), guard.doc_count);
            // Deletes only mark docs; merge them away once they outnumber
            // the live ones, or the heap grows under steady trimming. (This
            // used to drop the whole partition, newest records included.)
            if guard.purge_deleted()? {
                trace!(topic, partition, "hot text: merged away deleted docs");
                chronik_monitoring::MetricsRecorder::record_hot_text_purge();
            }
            guard.adapt_writer();
            false
        } else {
            // Idle tick: no adds or deletes since the last flip.
            // A partition at its hard cap takes no adds (`add_batch` leaves them to
            // the archive), so it is never dirty: trimmed only on commits with
            // work, it kept its archived docs, never had room again, and every
            // later record was left to the archive. Trim it here once archives
            // cover its oldest docs.
            if guard.over_capacity() {
                let (trimmed, unarchived) = guard.trim_to_capacity(archived_through)?;
                if trimmed > 0 {
                    chronik_monitoring::MetricsRecorder::record_hot_text_trim(trimmed as u64);
                }
                if unarchived > 0 {
                    chronik_monitoring::MetricsRecorder::record_hot_text_evicted_unarchived(unarchived as u64);
                    self.warn_unarchived(topic, partition, unarchived, archived_through);
                }
                self.held.insert((topic.to_string(), partition), guard.doc_count);
            }
            guard.idle_ticks = guard.idle_ticks.saturating_add(1);
            if guard.idle_ticks >= Self::WRITER_IDLE_RELEASE_TICKS && guard.writer.is_some() {
                trace!(topic, partition, "hot text: releasing idle writer");
                guard.release_writer();
            }
            // Empty + idle + writer released → nothing left worth holding:
            // reap the whole entry (index + reader). The next produce
            // recreates it; cold search serves the evicted offsets.
            guard.doc_count == 0
                && guard.writer.is_none()
                && guard.skipped_through.is_none()
                && guard.idle_ticks >= Self::WRITER_IDLE_RELEASE_TICKS
        };
        Ok(remove)
    }

    /// Drop a partition its commit found idle and empty, once its lock is
    /// released.
    fn finish_commit(&self, topic: &str, partition: i32, remove_entry: bool) {
        if remove_entry {
            let key = (topic.to_string(), partition);
            self.partitions.remove_if(&key, |_, _| {
                self.views.remove(&key);
                true
            });
            self.held.remove(&(topic.to_string(), partition));
            // Checked under the topic's entry: a produce re-creating the
            // partition meanwhile either is seen here, or adds it back to
            // `by_topic` once this guard is released.
            if let Some(mut parts) = self.by_topic.get_mut(topic) {
                if !self.partitions.contains_key(&(topic.to_string(), partition)) {
                    parts.remove(&partition);
                }
            }
            self.by_topic.remove_if(topic, |_, parts| parts.is_empty());
        }
    }

    /// Records were dropped before any archive held them: they answer no
    /// search until the indexer catches up. Logged at most once a minute.
    fn warn_unarchived(&self, topic: &str, partition: i32, count: usize, archived_through: Option<i64>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let last = self.unarchived_warned_at.load(std::sync::atomic::Ordering::Relaxed);
        if now.saturating_sub(last) >= 60
            && self
                .unarchived_warned_at
                .compare_exchange(last, now, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed)
                .is_ok()
        {
            warn!(
                topic, partition, count, ?archived_through,
                hard_cap = self.config.hard_max_docs_per_partition,
                "hot text: hard cap reached, dropped records no archive holds yet; they are unsearchable \
                 until indexed (raise CHRONIK_HOT_TEXT_HARD_MAX_DOCS or check indexer lag)"
            );
        }
    }

    /// One round of the commit timer: every partition whose lock is free.
    pub async fn commit_round(&self) -> Result<()> {
        let keys: Vec<_> = self.partitions.iter().map(|e| e.key().clone()).collect();
        for (topic, partition) in keys {
            self.commit_if_free(&topic, partition).await?;
        }
        Ok(())
    }

    /// Flip buffer visibility across every known partition. Coarse test helper.
    pub async fn commit_all(&self) -> Result<()> {
        let keys: Vec<_> = self.partitions.iter().map(|e| e.key().clone()).collect();
        for (topic, partition) in keys {
            self.commit(&topic, partition).await?;
        }
        Ok(())
    }

    /// A searcher on each partition of `topic`, for the statistics of a
    /// search over the topic (crate::corpus_stats).
    pub async fn searchers(&self, topic: &str) -> Vec<tantivy::Searcher> {
        self.topic_keys(topic)
            .iter()
            .filter_map(|k| self.views.get(k).map(|v| v.reader.searcher()))
            .collect()
    }

    /// Search a single (topic, partition).
    pub async fn search_partition(
        &self,
        topic: &str,
        partition: i32,
        query: &str,
        top_k: usize,
    ) -> Result<Vec<HotHit>> {
        self.search_partition_with(topic, partition, query, top_k, None, None).await
    }

    async fn search_partition_with(
        &self,
        topic: &str,
        partition: i32,
        query: &str,
        top_k: usize,
        stats: Option<&CorpusStats>,
        sort: Option<&SortSpec>,
    ) -> Result<Vec<HotHit>> {
        let Some(view) = self.views.get(&(topic.to_string(), partition)).map(|v| v.clone()) else {
            return Ok(Vec::new());
        };
        let start = std::time::Instant::now();
        let result = view.search(query, top_k, stats, sort);
        chronik_monitoring::MetricsRecorder::record_hot_text_search(start.elapsed());
        result
    }

    /// Search all partitions of a topic, merged by score, dedup by offset,
    /// top_k returned.
    pub async fn search_topic(&self, topic: &str, query: &str, top_k: usize) -> Result<Vec<HotHit>> {
        self.search_topic_with(topic, query, top_k, None, None).await
    }

    /// [`Self::search_topic`] scored with `stats` instead of each partition's own.
    pub async fn search_topic_with(
        &self,
        topic: &str,
        query: &str,
        top_k: usize,
        stats: Option<&CorpusStats>,
        sort: Option<&SortSpec>,
    ) -> Result<Vec<HotHit>> {
        let keys = self.topic_keys(topic);

        let mut all = Vec::new();
        for (t, p) in keys {
            let mut hits = self.search_partition_with(&t, p, query, top_k, stats, sort).await?;
            all.append(&mut hits);
        }
        // dedup by (partition, offset); keep highest score on tie
        all.sort_by(|a, b| {
            a.partition
                .cmp(&b.partition)
                .then(a.offset.cmp(&b.offset))
                .then(b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal))
        });
        all.dedup_by(|a, b| a.partition == b.partition && a.offset == b.offset);
        all.sort_by(|a, b| hot_order(a, b, sort));
        all.truncate(top_k);
        Ok(all)
    }

    /// Issue #2: Structured search across all partitions of a topic. The
    /// caller provides a closure that builds a Tantivy query given the
    /// per-partition schema + index (each HotPartitionIndex owns its own
    /// Tantivy Index, so queries can't be shared across partitions).
    ///
    /// Unlike `search_topic` (which routes through QueryParser and a flat
    /// query string), this path preserves the structure of bool queries —
    /// `bool.must` actually ANDs its clauses, `bool.should` actually ORs,
    /// etc.
    /// Each partition of `topic` as it is now: its archived watermark (the
    /// highest offset an archive is known to cover), its index and a
    /// searcher. For counts and aggregations, which must skip what the
    /// archive already holds.
    ///
    /// A caller that also counts archives takes this **before** it lists
    /// them, and skips from each partition what the listed archives hold
    /// (not only what the watermark says): an archive is in the catalogue a
    /// moment before the watermark moves, and a record leaves the hot index
    /// only after that. Listed after the snapshot, the archives hold every
    /// record the snapshot no longer does; skipped by the list, no record is
    /// counted in both (#257).
    pub fn topic_snapshots(&self, topic: &str) -> Vec<HotSnapshot> {
        let mut out = Vec::new();
        for (t, p) in self.topic_keys(topic) {
            let Some(view) = self.views.get(&(t.clone(), p)).map(|v| v.clone()) else { continue };
            out.push(HotSnapshot {
                partition: p,
                archived_through: self.archived_through(&t, p),
                searcher: view.reader.searcher(),
                index: view.index,
            });
        }
        out
    }

    pub async fn search_topic_structured<F>(
        &self,
        topic: &str,
        build_query: F,
        top_k: usize,
    ) -> Result<Vec<HotHit>>
    where
        F: Fn(
            &tantivy::schema::Schema,
            &tantivy::Index,
        ) -> Result<Box<dyn tantivy::query::Query>>,
    {
        self.search_topic_structured_with(topic, build_query, top_k, None, None).await
    }

    /// [`Self::search_topic_structured`] scored with `stats` instead of each
    /// partition's own.
    pub async fn search_topic_structured_with<F>(
        &self,
        topic: &str,
        build_query: F,
        top_k: usize,
        stats: Option<&CorpusStats>,
        sort: Option<&SortSpec>,
    ) -> Result<Vec<HotHit>>
    where
        F: Fn(&tantivy::schema::Schema, &tantivy::Index) -> Result<Box<dyn tantivy::query::Query>>,
    {
        let keys = self.topic_keys(topic);

        let mut all = Vec::new();
        for (t, p) in keys {
            let Some(view) = self.views.get(&(t.clone(), p)).map(|v| v.clone()) else {
                continue;
            };
            // Build the Tantivy query per partition using that partition's
            // Index/Schema instance (Tantivy queries bind to a specific Index).
            let query = match build_query(&view.index.schema(), &view.index) {
                Ok(q) => q,
                Err(e) => {
                    trace!(topic = %t, partition = p, "hot structured build: {}", e);
                    continue;
                }
            };
            let start = std::time::Instant::now();
            match view.search_with_query(query.as_ref(), top_k, stats, sort) {
                Ok(mut hits) => all.append(&mut hits),
                Err(e) => trace!(topic = %t, partition = p, "hot structured search: {}", e),
            }
            chronik_monitoring::MetricsRecorder::record_hot_text_search(start.elapsed());
        }

        // Dedup + top-k, same as search_topic.
        all.sort_by(|a, b| {
            a.partition
                .cmp(&b.partition)
                .then(a.offset.cmp(&b.offset))
                .then(b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal))
        });
        all.dedup_by(|a, b| a.partition == b.partition && a.offset == b.offset);
        all.sort_by(|a, b| hot_order(a, b, sort));
        all.truncate(top_k);
        Ok(all)
    }

    /// Drop all docs up to (and including) `threshold` offset for
    /// (topic, partition). Called by WalIndexer after a successful cold flush.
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
        let evicted = guard.evict_up_to(threshold)?;
        if evicted > 0 {
            chronik_monitoring::MetricsRecorder::record_hot_text_evict(evicted as u64);
        }
        Ok(evicted)
    }

    /// Doc count for a single partition. Mostly for tests / metrics.
    pub async fn doc_count(&self, topic: &str, partition: i32) -> usize {
        let Some(entry) = self.partitions.get(&(topic.to_string(), partition)) else {
            return 0;
        };
        let part = entry.clone();
        drop(entry);
        let guard = part.read().await;
        guard.doc_count
    }

    /// The lowest and highest offsets the partition's hot index holds.
    pub async fn offset_range(&self, topic: &str, partition: i32) -> Option<(i64, i64)> {
        let part = self.partitions.get(&(topic.to_string(), partition))?.clone();
        let guard = part.read().await;
        guard.min_offset.zip(guard.max_offset)
    }

    pub fn partition_keys(&self) -> Vec<(String, i32)> {
        self.partitions.iter().map(|e| e.key().clone()).collect()
    }

    /// HP-1.4: Detached eviction helper used by the `ColdFlushListener` impl.
    /// Spawns a tokio task; safe to call from non-async contexts.
    fn spawn_eviction(self: &Arc<Self>, topic: String, partition: i32, max_offset: i64) {
        self.note_archived(&topic, partition, max_offset);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            match this.evict_up_to(&topic, partition, max_offset).await {
                Ok(n) if n > 0 => trace!(topic, partition, evicted = n, "hot text evicted"),
                Ok(_) => {}
                Err(e) => tracing::debug!(
                    topic, partition, "hot text eviction failed: {}", e
                ),
            }
        });
    }

    /// Spawn a background task that flips buffer visibility across all known
    /// partitions on a fixed interval. Returns the JoinHandle so the caller
    /// can abort on shutdown.
    ///
    /// No disk I/O — this only makes buffered in-memory docs visible to
    /// in-memory readers (Tantivy `commit` semantics on RAMDirectory).
    pub fn start_commit_timer(
        self: Arc<Self>,
        interval: std::time::Duration,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip the immediate first tick
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(e) = self.commit_round().await {
                    warn!("hot text index commit round failed: {}", e);
                }
            }
        })
    }
}

/// HP-1.4: Adapter that owns an `Arc<HotTextIndex>` and implements
/// `ColdFlushListener`. The indirection exists because `notify_cold_flushed`
/// takes `&self` but eviction needs an `Arc<Self>` to spawn a detached task.
/// Register the adapter — not `HotTextIndex` directly — via
/// `WalIndexer::set_cold_flush_listener`.
pub struct HotTextColdFlushAdapter {
    inner: Arc<HotTextIndex>,
}

impl HotTextColdFlushAdapter {
    pub fn new(inner: Arc<HotTextIndex>) -> Arc<Self> {
        Arc::new(Self { inner })
    }
}

impl chronik_storage::wal_indexer::ColdFlushListener for HotTextColdFlushAdapter {
    fn notify_cold_flushed(&self, topic: String, partition: i32, max_offset: i64) {
        self.inner.spawn_eviction(topic, partition, max_offset);
    }
}

/// The hot index as the source sealed segments' archives are merged from
/// (`chronik_storage::hot_handoff`). Register with
/// `WalIndexer::set_hot_archive_source`.
pub struct HotTextArchiveSource {
    inner: Arc<HotTextIndex>,
}

impl HotTextArchiveSource {
    pub fn new(inner: Arc<HotTextIndex>) -> Arc<Self> {
        Arc::new(Self { inner })
    }
}

#[async_trait::async_trait]
impl chronik_storage::hot_handoff::HotArchiveSource for HotTextArchiveSource {
    async fn snapshot(&self, topic: &str, partition: i32) -> Option<chronik_storage::hot_handoff::IndexSnapshot> {
        match self.inner.snapshot(topic, partition).await {
            Ok(snapshot) => snapshot,
            Err(e) => {
                warn!(topic, partition, "hot index snapshot failed, archiving from the WAL: {}", e);
                None
            }
        }
    }

    fn built(&self, from_hot: bool) {
        chronik_monitoring::MetricsRecorder::record_archive_build(from_hot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_doc(offset: i64, value: &str) -> HotDoc {
        doc_of(offset, Some(value.as_bytes().to_vec()))
    }

    /// A record with this value, or without one (a tombstone).
    fn doc_of(offset: i64, value: Option<Vec<u8>>) -> HotDoc {
        use chronik_storage::canonical_record::{CanonicalRecordEntry, CompressionType, TimestampType};
        let timestamp = 1_700_000_000_000 + offset;
        let batch = CanonicalRecord {
            base_offset: offset,
            partition_leader_epoch: 0,
            producer_id: -1,
            producer_epoch: -1,
            base_sequence: -1,
            is_transactional: false,
            is_control: false,
            compression: CompressionType::None,
            timestamp_type: TimestampType::CreateTime,
            base_timestamp: timestamp,
            max_timestamp: timestamp,
            records: vec![CanonicalRecordEntry {
                offset,
                timestamp,
                key: None,
                value,
                headers: vec![],
                attributes: 0,
            }],
            compressed_records_wire_bytes: None,
            original_v1_wire_format: None,
            original_v2_wire_format: None,
        };
        HotDoc::of_batch(batch).remove(0)
    }

    /// A hit of a record without a value has none, as its archive hit will;
    /// an empty value is an empty string.
    #[tokio::test]
    async fn a_tombstone_hit_has_no_value() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        let docs = vec![make_doc(0, "plain line"), doc_of(1, None), doc_of(2, Some(Vec::new()))];
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        let mut hits = idx
            .search_topic_structured("t", |_, _| Ok(Box::new(tantivy::query::AllQuery)), 10)
            .await
            .unwrap();
        hits.sort_by_key(|h| h.offset);
        let values: Vec<Option<&str>> = hits.iter().map(|h| h.value.as_deref()).collect();
        assert_eq!(values, vec![Some("plain line"), None, Some("")]);
    }

    #[tokio::test]
    async fn insert_and_search_single_partition() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        let docs = vec![
            make_doc(0, "leather sofa in the living room"),
            make_doc(1, "running shoes for marathons"),
            make_doc(2, "blue velvet chair"),
        ];
        idx.add_batch("products", 0, &docs).await.unwrap();
        idx.commit("products", 0).await.unwrap();

        let hits = idx
            .search_partition("products", 0, "running", 10)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].offset, 1);

        let hits = idx.search_topic("products", "chair", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].offset, 2);
    }

    /// `searchable.value.index=false`: a JSON-object value is indexed by its
    /// fields only, so a whole-text search no longer finds it while its field
    /// does, and its hit still carries the whole value; a value that is not a
    /// JSON object is still found by text. Another topic sets it on. A topic
    /// never set is off, as the topic config is by default.
    #[tokio::test]
    async fn a_topic_can_index_json_values_by_field_only() {
        use tantivy::query::QueryParser;
        let idx = HotTextIndex::new(HotTextConfig::default());
        idx.set_value_text_indexed("full", true);
        let docs = vec![
            make_doc(0, r#"{"Body":"payment refused","n":1}"#),
            make_doc(1, "plain refused line"),
        ];
        idx.set_value_text_indexed("lean", false);
        for topic in ["lean", "full", "unset"] {
            idx.add_batch(topic, 0, &docs).await.unwrap();
            idx.commit(topic, 0).await.unwrap();
        }

        let text = |topic: &'static str| {
            let idx = &idx;
            async move { idx.search_topic(topic, "refused", 10).await.unwrap() }
        };
        let lean = text("lean").await;
        assert_eq!(lean.iter().map(|h| h.offset).collect::<Vec<_>>(), vec![1]);
        assert_eq!(text("full").await.len(), 2);
        assert_eq!(text("unset").await.iter().map(|h| h.offset).collect::<Vec<_>>(), vec![1]);

        let by_field = idx
            .search_topic_structured(
                "lean",
                |schema, index| {
                    let json = schema.get_field(chronik_storage::json_index::JSON_FIELD).unwrap();
                    Ok(QueryParser::for_index(index, vec![json]).parse_query("_json.Body:refused").unwrap())
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(by_field.len(), 1);
        assert_eq!(by_field[0].value.as_deref(), Some(r#"{"Body":"payment refused","n":1}"#));
    }

    /// Regression: a natural-language query carrying punctuation (parentheses,
    /// slashes, colons, a date) must still match. Tantivy's QueryParser treats
    /// those characters as query syntax, so feeding the raw `_all` match text
    /// returned ZERO hits (or errored) — hot search silently failed for any
    /// punctuated query until the cold indexer caught up ~30-45s later.
    /// `search` now sanitizes to a bag of words first.
    #[tokio::test]
    async fn punctuated_query_still_matches() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        idx.add_batch(
            "t",
            0,
            &[make_doc(0, "I graduated with a degree in business administration")],
        )
        .await
        .unwrap();
        idx.commit("t", 0).await.unwrap();

        // An anchored question the way the read-time path builds it — parens,
        // slashes, colons, a date, a trailing '?'. Pre-fix this returned 0 hits.
        let q = "(Today is 2023/05/30 (Tue) 23:40.) What degree did I graduate with?";
        let hits = idx.search_topic("t", q, 10).await.unwrap();
        assert_eq!(hits.len(), 1, "punctuated query must match after sanitization");
        assert_eq!(hits[0].offset, 0);

        // A query that is ONLY punctuation matches nothing — and does not error.
        let none = idx.search_topic("t", "()/:-.", 10).await.unwrap();
        assert!(none.is_empty());
    }

    /// Regression (per-topic memory OOM): an idle partition must release its
    /// Tantivy writer (>=15MB heap budget + indexing threads each) while its
    /// docs stay searchable. One writer per partition held forever OOM-killed
    /// nodes at a few thousand topics.
    #[tokio::test]
    async fn idle_partition_releases_writer_but_stays_searchable() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        idx.add_batch("t", 0, &[make_doc(0, "hello world")]).await.unwrap();
        idx.commit("t", 0).await.unwrap(); // had work: commit + keep writer

        // Idle ticks: no new docs. Writer released after the grace period.
        for _ in 0..HotTextIndex::WRITER_IDLE_RELEASE_TICKS {
            idx.commit("t", 0).await.unwrap();
        }
        {
            let entry = idx.partitions.get(&("t".to_string(), 0)).expect("entry kept: docs remain");
            let part = entry.clone();
            drop(entry);
            assert!(part.read().await.writer.is_none(), "idle writer must be released");
        }

        // Still searchable without a writer.
        let hits = idx.search_partition("t", 0, "hello", 10).await.unwrap();
        assert_eq!(hits.len(), 1);

        // A new write recreates the writer and works end-to-end.
        idx.add_batch("t", 0, &[make_doc(1, "hello again")]).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        let hits = idx.search_partition("t", 0, "hello", 10).await.unwrap();
        assert_eq!(hits.len(), 2);
    }

    /// Regression (per-topic memory OOM, burst): a bulk topic-creation burst
    /// must not accumulate unbounded live writers — past the burst cap,
    /// add_batch commits + releases eagerly. Docs must remain searchable.
    #[tokio::test]
    async fn bulk_burst_caps_live_writers() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        const N: i32 = 90; // > default cap of 64
        for p in 0..N {
            idx.add_batch("burst", p, &[make_doc(0, &format!("burst doc {}", p))])
                .await
                .unwrap();
        }
        let live = idx.live_writers.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            live <= hot_writer_burst_cap() + 1,
            "live hot writers must be capped during bursts, got {}",
            live
        );
        // Eagerly released partitions are already visible; the rest need a commit.
        for p in 0..N {
            idx.commit("burst", p).await.unwrap();
        }
        let hits = idx.search_topic("burst", "burst", N as usize * 2).await.unwrap();
        assert_eq!(hits.len(), N as usize, "all burst docs must stay searchable");
    }

    /// Regression (per-topic memory OOM): once a partition is empty (all docs
    /// evicted after cold flush) and idle, its entire entry — in-RAM index,
    /// reader, map slot — must be reaped, not held forever.
    #[tokio::test]
    async fn empty_idle_partition_is_reaped() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        idx.add_batch("t", 0, &[make_doc(0, "ephemeral doc")]).await.unwrap();
        idx.commit("t", 0).await.unwrap();

        // Cold flush covered offset 0: evict everything.
        idx.evict_up_to("t", 0, 0).await.unwrap();
        assert_eq!(idx.doc_count("t", 0).await, 0);

        // Idle ticks after the eviction commit → entry reaped.
        for _ in 0..=HotTextIndex::WRITER_IDLE_RELEASE_TICKS {
            idx.commit("t", 0).await.unwrap();
        }
        assert!(
            idx.partitions.get(&("t".to_string(), 0)).is_none(),
            "empty idle partition must be reaped from the map"
        );

        // And a later produce transparently recreates it.
        idx.add_batch("t", 0, &[make_doc(5, "reborn")]).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        let hits = idx.search_partition("t", 0, "reborn", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[tokio::test]
    async fn insert_1k_docs_and_query() {
        let idx = HotTextIndex::new(HotTextConfig { busy_commit_ticks: 1, ..HotTextConfig::default() });
        let docs: Vec<HotDoc> = (0..1000)
            .map(|i| {
                let v = if i % 7 == 0 {
                    format!("doc {} the quick brown fox jumps", i)
                } else {
                    format!("doc {} random filler text for benchmarking", i)
                };
                make_doc(i, &v)
            })
            .collect();
        idx.add_batch("bench", 0, &docs).await.unwrap();
        idx.commit("bench", 0).await.unwrap();

        assert_eq!(idx.doc_count("bench", 0).await, 1000);

        let hits = idx.search_partition("bench", 0, "fox", 20).await.unwrap();
        // Every 7th doc (0, 7, 14, ..., 994) — 143 matches; top_k caps at 20.
        assert_eq!(hits.len(), 20);
        for h in &hits {
            assert!(h.offset % 7 == 0, "fox only in multiples-of-7 docs");
        }
    }

    /// The throttle's admission: a batch is admitted only if it fits with
    /// everything pending, in one step, so concurrent requests cannot all
    /// pass; a lone oversized batch is still admitted; releasing frees room.
    #[tokio::test]
    async fn try_reserve_admits_only_what_fits() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        assert!(idx.try_reserve("t", 0, 600, 1_000));
        assert!(!idx.try_reserve("t", 0, 600, 1_000), "two together exceed the limit");
        assert!(idx.try_reserve("t", 0, 400, 1_000));
        assert_eq!(idx.pending_docs("t", 0), 1_000);
        idx.release("t", 0, 600);
        assert!(idx.try_reserve("t", 0, 600, 1_000), "room again once released");
        assert!(idx.try_reserve("t", 1, 5_000, 1_000), "nothing pending: an oversized batch is admitted");
    }

    /// What a throttled topic's produce compares with its limit: records on
    /// their way to the hot index count before they arrive, and once added
    /// they count as held, never neither in between.
    #[tokio::test]
    async fn offsets_not_for_search_are_remembered_until_archived() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        idx.note_hidden("t", 0, 10, 20);
        idx.note_hidden("t", 0, 21, 21);
        idx.note_hidden("t", 0, 40, 49);
        assert_eq!(idx.hidden_ranges("t", 0), vec![(10, 21), (40, 49)], "neighbours are one range");
        // Out of order (a boot warm-up while produce goes on).
        idx.note_hidden("t", 0, 30, 39);
        assert_eq!(idx.hidden_ranges("t", 0), vec![(10, 21), (30, 49)]);
        assert!(idx.hidden_ranges("t", 1).is_empty());

        idx.note_archived("t", 0, 25);
        assert_eq!(idx.hidden_ranges("t", 0), vec![(30, 49)], "an archive stands for the first");
        idx.truncate("t", 0, 35).await.unwrap();
        assert_eq!(idx.hidden_ranges("t", 0), vec![(30, 34)], "the log was cut at 35");
        idx.note_archived("t", 0, 60);
        assert!(idx.hidden_ranges("t", 0).is_empty());
        idx.note_hidden("t", 0, 70, 70);
        idx.forget_partition("t", 0);
        assert!(idx.hidden_ranges("t", 0).is_empty());
    }

    #[tokio::test]
    async fn pending_docs_counts_queued_and_held_records() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        assert_eq!(idx.pending_docs("t", 0), 0);
        let docs: Vec<HotDoc> = (0..100).map(|i| make_doc(i, "payload")).collect();

        idx.note_queued("t", 0, docs.len());
        assert_eq!(idx.pending_docs("t", 0), 100, "queued records count before they are added");
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.note_added("t", 0, docs.len());
        assert_eq!(idx.pending_docs("t", 0), 100, "added, not yet committed: still counted");
        idx.commit("t", 0).await.unwrap();
        assert_eq!(idx.pending_docs("t", 0), 100);
        assert_eq!(idx.pending_docs("t", 1), 0, "per partition");
    }

    #[tokio::test]
    async fn evict_drops_old_docs() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        let docs: Vec<HotDoc> = (0..100).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();

        assert_eq!(idx.doc_count("t", 0).await, 100);

        let evicted = idx.evict_up_to("t", 0, 49).await.unwrap();
        assert_eq!(evicted, 50, "offsets 0..=49 should evict");

        let remaining = idx.doc_count("t", 0).await;
        assert_eq!(remaining, 50);

        // Newer docs still searchable
        let hits = idx.search_partition("t", 0, "payload", 200).await.unwrap();
        assert_eq!(hits.len(), 50);
        for h in &hits {
            assert!(h.offset >= 50, "offset {} should have been evicted", h.offset);
        }
    }

    #[tokio::test]
    async fn search_topic_merges_partitions_and_dedups() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        idx.add_batch("t", 0, &[make_doc(0, "red sofa")]).await.unwrap();
        idx.add_batch("t", 1, &[make_doc(0, "red chair")]).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        idx.commit("t", 1).await.unwrap();

        let hits = idx.search_topic("t", "red", 10).await.unwrap();
        // Same offset on different partitions — both should appear.
        assert_eq!(hits.len(), 2);
        let parts: std::collections::HashSet<i32> = hits.iter().map(|h| h.partition).collect();
        assert_eq!(parts, [0, 1].into_iter().collect());
    }

    #[tokio::test]
    async fn stemming_flows_through_from_shared_analyzer() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        idx.add_batch(
            "t",
            0,
            &[
                make_doc(0, "running shoes"),
                make_doc(1, "leather sofa"),
            ],
        )
        .await
        .unwrap();
        idx.commit("t", 0).await.unwrap();

        // Stemmer: "run" should match "running"
        let hits = idx.search_partition("t", 0, "run", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].offset, 0);
    }

    #[tokio::test]
    async fn empty_query_returns_no_hits() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        idx.add_batch("t", 0, &[make_doc(0, "payload")]).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        let hits = idx.search_partition("t", 0, "   ", 10).await.unwrap();
        assert!(hits.is_empty());
    }

    /// A partition indexing many records between commits gets a burst writer,
    /// at most `max_burst_writers` across partitions, released once idle;
    /// nothing is lost when the writer is swapped.
    #[tokio::test]
    async fn bursting_partitions_get_a_large_writer_within_the_cap() {
        let idx = HotTextIndex::new(HotTextConfig {
            burst_writer_heap_bytes: 64_000_000,
            burst_writer_threads: 2,
            max_burst_writers: 1,
            burst_threshold_docs: 50,
            // Commit every tick: this tests the writer swap, not commit timing
            // (a busy partition otherwise defers the commit the swap follows).
            busy_commit_ticks: 1,
            ..HotTextConfig::default()
        });
        let burst = |p: i32| {
            let idx = &idx;
            async move {
                let docs: Vec<HotDoc> = (0..100).map(|i| make_doc(i, "payload")).collect();
                idx.add_batch("t", p, &docs).await.unwrap();
                idx.commit("t", p).await.unwrap();
            }
        };
        let live = |idx: &HotTextIndex| idx.burst_writers.load(std::sync::atomic::Ordering::Relaxed);
        burst(0).await;
        assert_eq!(live(&idx), 1, "partition 0 bursts");
        burst(1).await;
        assert_eq!(live(&idx), 1, "the cap holds: partition 1 stays small");
        // Records added after the swap are indexed by the burst writer.
        let more: Vec<HotDoc> = (100..150).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 0, &more).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        assert_eq!(idx.search_partition("t", 0, "payload", 1000).await.unwrap().len(), 150);
        assert_eq!(idx.search_partition("t", 1, "payload", 1000).await.unwrap().len(), 100);
        // Idle: the writer goes, and the burst slot with it.
        for _ in 0..3 {
            idx.commit("t", 0).await.unwrap();
        }
        assert_eq!(live(&idx), 0);
        burst(1).await;
        assert_eq!(live(&idx), 1, "the freed slot is reused");
    }

    fn capped(max: usize, hard: usize) -> HotTextIndex {
        HotTextIndex::new(HotTextConfig {
            writer_heap_bytes: 15_000_000,
            max_docs_per_partition: max,
            hard_max_docs_per_partition: hard,
            // Every commit visible: these tests are about trimming, not timing.
            busy_commit_ticks: 1,
            // No commit from the add path: each test commits when it means to.
            commit_interval_ms: 3_600_000,
            ..HotTextConfig::default()
        })
    }

    async fn offsets(idx: &HotTextIndex) -> Vec<i64> {
        let mut o: Vec<i64> = idx
            .search_partition("t", 0, "payload", 100_000)
            .await
            .unwrap()
            .iter()
            .map(|h| h.offset)
            .collect();
        o.sort_unstable();
        o
    }

    /// Over the soft cap, nothing no archive covers is trimmed: before any
    /// archive the hot index is the only place those records can be found.
    #[tokio::test]
    async fn commit_keeps_unarchived_docs_over_the_soft_cap() {
        let idx = capped(100, 10_000);
        let docs: Vec<HotDoc> = (0..500).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        assert_eq!(offsets(&idx).await, (0..500).collect::<Vec<_>>());
    }

    /// Once an archive covers the oldest docs, the trim drops those outside
    /// the newest `max_docs_per_partition` offsets, and nothing above the
    /// archived watermark.
    #[tokio::test]
    async fn commit_trims_only_archived_offsets() {
        let idx = capped(100, 10_000);
        let docs: Vec<HotDoc> = (0..500).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        idx.note_archived("t", 0, 299);
        idx.add_batch("t", 0, &[make_doc(500, "payload")]).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        assert_eq!(offsets(&idx).await, (300..=500).collect::<Vec<_>>());

        // Archived past the window: the window bounds what stays.
        idx.note_archived("t", 0, 450);
        idx.add_batch("t", 0, &[make_doc(501, "payload")]).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        assert_eq!(offsets(&idx).await, (402..=501).collect::<Vec<_>>());
    }

    /// The hard cap bounds memory even when nothing is archived, and reports
    /// how many records it dropped that no archive held.
    #[tokio::test]
    async fn hard_cap_bounds_memory_and_counts_unarchived() {
        let idx = capped(50, 200);
        let docs: Vec<HotDoc> = (0..500).map(|i| make_doc(i, "payload")).collect();
        // Straight into the partition: the add path stops at the hard cap
        // (`adds_stop_at_the_hard_cap_and_ask_for_their_archive`), and this is
        // about the trim, which bounds memory however the docs got there.
        let part = idx.get_or_create("t", 0).unwrap();
        let mut guard = part.write().await;
        guard.add_batch(&docs, true).unwrap();
        guard.make_visible().unwrap();
        let (evicted, unarchived) = guard.trim_to_capacity(None).unwrap();
        assert_eq!((evicted, unarchived), (300, 300));
        assert_eq!(guard.doc_count, 200);
        assert_eq!(guard.min_offset, Some(300));

        // Partly archived: only the part above the watermark counts as lost.
        let more: Vec<HotDoc> = (500..800).map(|i| make_doc(i, "payload")).collect();
        guard.add_batch(&more, true).unwrap();
        guard.make_visible().unwrap();
        let (evicted, unarchived) = guard.trim_to_capacity(Some(399)).unwrap();
        assert_eq!((evicted, unarchived), (300, 200));
        assert_eq!(guard.min_offset, Some(600));
    }

    /// At the hard cap an add indexes what fits, oldest first, and leaves the
    /// rest to the archive (indexing it would only have the next commit evict
    /// it again), asking for the archive until it covers them.
    #[tokio::test]
    async fn adds_stop_at_the_hard_cap_and_ask_for_their_archive() {
        let idx = capped(50, 200);
        let docs: Vec<HotDoc> = (0..500).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        assert_eq!(offsets(&idx).await, (0..200).collect::<Vec<_>>(), "the oldest 200, contiguous");
        {
            let part = idx.get_or_create("t", 0).unwrap();
            assert_eq!(part.read().await.skipped_through, Some(499));
        }
        // Full: a further add indexes nothing.
        idx.add_batch("t", 0, &[make_doc(500, "payload")]).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        assert_eq!(offsets(&idx).await.len(), 200);
        // Once the archive covers everything left out, the request stops and
        // archived docs are trimmed to make room again.
        idx.note_archived("t", 0, 500);
        idx.commit("t", 0).await.unwrap(); // an idle commit: trims, clears the request
        idx.add_batch("t", 0, &[make_doc(501, "payload")]).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        let part = idx.get_or_create("t", 0).unwrap();
        assert_eq!(part.read().await.skipped_through, None);
        drop(part);
        assert!(offsets(&idx).await.contains(&501), "room again once archived docs are trimmed");
    }

    /// Steady trimming leaves deleted docs behind; they are merged away
    /// instead of the partition being dropped (which lost the newest records
    /// too), and every live record stays searchable.
    #[tokio::test]
    async fn steady_trimming_purges_deleted_docs_and_keeps_newest() {
        let idx = capped(50, 10_000);
        for round in 0..20i64 {
            let base = round * 100;
            let docs: Vec<HotDoc> = (base..base + 100).map(|o| make_doc(o, "payload")).collect();
            idx.add_batch("t", 0, &docs).await.unwrap();
            idx.note_archived("t", 0, base + 49);
            idx.commit("t", 0).await.unwrap();
            assert_eq!(
                offsets(&idx).await,
                (base + 50..base + 100).collect::<Vec<_>>(),
                "round {round}"
            );
        }
        let part = idx.get_or_create("t", 0).unwrap();
        let guard = part.read().await;
        let total = guard.total_including_deleted();
        assert!(total <= 300, "deleted docs never reclaimed: {total} held for {} live", guard.doc_count);
    }

    /// Records arriving after the archive already covers them (produce hands
    /// them over asynchronously) keep the watermark, so they are trimmed like
    /// any archived record. Forgetting it on such a record, as add_batch used
    /// to, left archived records untrimmable under load until the hard cap
    /// evicted them as "unarchived".
    #[tokio::test]
    async fn late_records_keep_the_archived_watermark() {
        let idx = capped(10, 10_000);
        idx.note_archived("t", 0, 1_000);
        let docs: Vec<HotDoc> = (0..100).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        assert_eq!(idx.archived_through("t", 0), Some(1_000));
        idx.commit("t", 0).await.unwrap();
        assert_eq!(offsets(&idx).await.len(), 10, "archived records trimmed to the soft cap");
    }

    /// A deleted topic's watermark goes with it: the records of a topic
    /// recreated under the name are never trimmed as archived.
    #[tokio::test]
    async fn a_deleted_topic_forgets_its_archived_watermark() {
        let idx = capped(10, 10_000);
        idx.note_archived("t", 0, 1_000);
        idx.forget_topic("t");
        assert_eq!(idx.archived_through("t", 0), None);
        let docs: Vec<HotDoc> = (0..100).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        assert_eq!(offsets(&idx).await.len(), 100, "no archive covers the new topic's records");
    }

    /// A cut log: the docs at and above the cut go, the watermark drops below
    /// it, and records written after the cut (the same offsets, new records)
    /// are kept until archived.
    #[tokio::test]
    async fn truncation_drops_the_cut_and_lowers_the_watermark() {
        let idx = capped(10, 10_000);
        let docs: Vec<HotDoc> = (0..100).map(|i| make_doc(i, "payload old")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        idx.note_archived("t", 0, 80);

        assert_eq!(idx.truncate("t", 0, 50).await.unwrap(), 50);
        assert_eq!(idx.archived_through("t", 0), Some(49));
        assert!(offsets(&idx).await.iter().all(|&o| o < 50));

        let docs: Vec<HotDoc> = (50..100).map(|i| make_doc(i, "payload new")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        let held = offsets(&idx).await;
        assert!((50..100).all(|o| held.contains(&o)), "records after the cut are kept: {held:?}");
    }

    #[tokio::test]
    async fn cold_flush_adapter_triggers_eviction() {
        use chronik_storage::wal_indexer::ColdFlushListener;

        let idx = Arc::new(HotTextIndex::new(HotTextConfig::default()));
        idx.add_batch("t", 0, &[make_doc(0, "old"), make_doc(1, "old")])
            .await
            .unwrap();
        idx.add_batch("t", 0, &[make_doc(2, "new"), make_doc(3, "new")])
            .await
            .unwrap();
        idx.commit("t", 0).await.unwrap();
        assert_eq!(idx.doc_count("t", 0).await, 4);

        let adapter = HotTextColdFlushAdapter::new(Arc::clone(&idx));
        // Pretend WalIndexer just committed offsets 0..=1 to cold Tantivy.
        adapter.notify_cold_flushed("t".to_string(), 0, 1);

        // Eviction is spawned — wait for it to land.
        for _ in 0..50 {
            if idx.doc_count("t", 0).await == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(idx.doc_count("t", 0).await, 2);
        let hits = idx.search_partition("t", 0, "new", 10).await.unwrap();
        assert_eq!(hits.len(), 2);
        let hits_old = idx.search_partition("t", 0, "old", 10).await.unwrap();
        assert!(hits_old.is_empty());
    }

    /// A search does not wait for the partition's lock: produce batches queue
    /// for it, and a search behind them took up to the client timeout.
    #[tokio::test]
    async fn searches_do_not_wait_for_the_partition_lock() {
        let idx = HotTextIndex::new(HotTextConfig { busy_commit_ticks: 1, ..HotTextConfig::default() });
        let docs: Vec<HotDoc> = (0..10).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();

        let part = idx.partitions.get(&("t".to_string(), 0)).unwrap().clone();
        let _held = part.write().await; // a produce batch holding the lock
        let hits = tokio::time::timeout(std::time::Duration::from_millis(500), idx.search_partition("t", 0, "payload", 100))
            .await
            .expect("search waited for the partition lock")
            .unwrap();
        assert_eq!(hits.len(), 10);
        // Never waits for the partition lock.
        let counted: Vec<u64> = idx.topic_snapshots("t").iter().map(|s| s.searcher.num_docs()).collect();
        assert_eq!(counted, vec![10]);
    }

    /// An add commits a partition whose commit is overdue: under a burst the
    /// timer skips the partition (its lock is busy), and records became visible
    /// only once the backlog drained.
    #[tokio::test]
    async fn an_overdue_partition_commits_from_its_add_path() {
        let idx = HotTextIndex::new(HotTextConfig {
            commit_interval_ms: 20,
            busy_commit_ticks: 1,
            ..HotTextConfig::default()
        });
        idx.add_batch("t", 0, &[make_doc(0, "payload")]).await.unwrap();
        assert_eq!(idx.search_partition("t", 0, "payload", 10).await.unwrap().len(), 0, "not due yet");
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        idx.add_batch("t", 0, &[make_doc(1, "payload")]).await.unwrap();
        assert_eq!(
            idx.search_partition("t", 0, "payload", 10).await.unwrap().len(),
            2,
            "the overdue add committed both records"
        );
    }

    /// The commit timer does not wait for a partition whose lock is held, so
    /// one busy partition does not hold up the round.
    #[tokio::test]
    async fn the_commit_round_skips_a_busy_partition() {
        let idx = HotTextIndex::new(HotTextConfig { busy_commit_ticks: 1, ..HotTextConfig::default() });
        idx.add_batch("t", 0, &[make_doc(0, "payload")]).await.unwrap();
        idx.add_batch("t", 1, &[make_doc(0, "payload")]).await.unwrap();
        let part0 = idx.partitions.get(&("t".to_string(), 0)).unwrap().clone();
        let held = part0.write().await; // partition 0 busy with an add
        tokio::time::timeout(std::time::Duration::from_millis(500), idx.commit_round())
            .await
            .expect("the round waited for a busy partition")
            .unwrap();
        assert_eq!(idx.search_partition("t", 1, "payload", 10).await.unwrap().len(), 1, "partition 1 committed");
        assert_eq!(idx.search_partition("t", 0, "payload", 10).await.unwrap().len(), 0, "partition 0 skipped");
        drop(held);
        idx.commit_round().await.unwrap();
        assert_eq!(idx.search_partition("t", 0, "payload", 10).await.unwrap().len(), 1, "committed once free");
    }

    /// A partition ingesting at the burst rate commits every
    /// `busy_commit_ticks` ticks; a quiet one every tick.
    #[tokio::test]
    async fn busy_partitions_commit_less_often_quiet_ones_every_tick() {
        let idx = HotTextIndex::new(HotTextConfig {
            burst_threshold_docs: 100,
            busy_commit_ticks: 3,
            busy_docs_per_tick: 100,
            max_burst_writers: 0,
            ..HotTextConfig::default()
        });
        let visible = |p: i32| {
            let idx = &idx;
            async move { idx.search_partition("t", p, "payload", 10_000).await.unwrap().len() }
        };

        // Busy: 500 records in one tick (5x the threshold).
        let docs: Vec<HotDoc> = (0..500).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 0, &docs).await.unwrap();
        idx.commit("t", 0).await.unwrap();
        assert_eq!(visible(0).await, 0, "deferred on the first tick");
        idx.commit("t", 0).await.unwrap();
        assert_eq!(visible(0).await, 0, "and the second");
        idx.commit("t", 0).await.unwrap();
        assert_eq!(visible(0).await, 500, "committed on the third");

        // Quiet: 10 records — visible after one tick.
        let docs: Vec<HotDoc> = (0..10).map(|i| make_doc(i, "payload")).collect();
        idx.add_batch("t", 1, &docs).await.unwrap();
        idx.commit("t", 1).await.unwrap();
        assert_eq!(visible(1).await, 10);

        // busy_commit_ticks = 1: never deferred.
        let every_tick = HotTextIndex::new(HotTextConfig {
            burst_threshold_docs: 100,
            busy_commit_ticks: 1,
            busy_docs_per_tick: 100,
            max_burst_writers: 0,
            ..HotTextConfig::default()
        });
        let docs: Vec<HotDoc> = (0..500).map(|i| make_doc(i, "payload")).collect();
        every_tick.add_batch("t", 0, &docs).await.unwrap();
        every_tick.commit("t", 0).await.unwrap();
        assert_eq!(every_tick.search_partition("t", 0, "payload", 10_000).await.unwrap().len(), 500);
    }

    #[tokio::test]
    async fn commit_timer_makes_buffered_docs_visible() {
        let idx = Arc::new(HotTextIndex::new(HotTextConfig::default()));
        let handle = Arc::clone(&idx)
            .start_commit_timer(std::time::Duration::from_millis(50));

        idx.add_batch("t", 0, &[make_doc(0, "hot path is live")])
            .await
            .unwrap();

        // Before the timer fires, the doc is buffered but not visible.
        let hits_pre = idx.search_partition("t", 0, "hot", 10).await.unwrap();
        assert!(hits_pre.is_empty(), "docs shouldn't be visible pre-commit");

        // Wait for at least two ticks of the timer.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let hits_post = idx.search_partition("t", 0, "hot", 10).await.unwrap();
        assert_eq!(hits_post.len(), 1);

        handle.abort();
    }

    #[tokio::test]
    async fn missing_partition_returns_empty() {
        let idx = HotTextIndex::new(HotTextConfig::default());
        let hits = idx.search_partition("nope", 0, "anything", 10).await.unwrap();
        assert!(hits.is_empty());
        assert_eq!(idx.doc_count("nope", 0).await, 0);
        assert_eq!(idx.evict_up_to("nope", 0, 10).await.unwrap(), 0);
    }

    /// Issue #2 regression: `bool.must` ANDs its clauses. Previously the hot
    /// path flattened must clauses into a space-joined OR query, so two
    /// disjoint must clauses — one matching the only doc, one matching zero —
    /// returned 1 hit instead of 0.
    #[tokio::test]
    async fn structured_bool_must_ands_its_clauses() {
        use tantivy::query::{BooleanQuery, Occur, Query, QueryParser};

        let idx = HotTextIndex::new(HotTextConfig::default());
        // One record whose value holds "foo" and "content".
        idx.add_batch("t", 0, &[make_doc(0, "has foo content")])
        .await
        .unwrap();
        idx.commit("t", 0).await.unwrap();

        // Sanity: value=foo alone matches the doc.
        let sanity = idx
            .search_topic_structured(
                "t",
                |_schema, index| {
                    let parser = QueryParser::for_index(
                        index,
                        vec![index.schema().get_field("value").unwrap()],
                    );
                    Ok(parser.parse_query("foo").unwrap())
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(sanity.len(), 1, "value=foo alone should hit");

        // Structured bool.must: (value=foo AND value=beta). Second clause has
        // no match, so the whole thing must return 0.
        let and_miss: Vec<_> = idx
            .search_topic_structured(
                "t",
                |_schema, index| {
                    let schema = index.schema();
                    let value_f = schema.get_field("value").unwrap();
                    let value_parser = QueryParser::for_index(index, vec![value_f]);
                    let second_parser = QueryParser::for_index(index, vec![value_f]);
                    let clauses: Vec<(Occur, Box<dyn Query>)> = vec![
                        (Occur::Must, value_parser.parse_query("foo").unwrap()),
                        (Occur::Must, second_parser.parse_query("beta").unwrap()),
                    ];
                    Ok(Box::new(BooleanQuery::new(clauses)) as Box<dyn Query>)
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(
            and_miss.len(),
            0,
            "bool.must[value=foo, value=beta] must AND to 0 — the fix for GitHub #2"
        );

        // Positive: (value=foo AND value=content) → 1 hit.
        let and_hit: Vec<_> = idx
            .search_topic_structured(
                "t",
                |_schema, index| {
                    let schema = index.schema();
                    let value_f = schema.get_field("value").unwrap();
                    let vp = QueryParser::for_index(index, vec![value_f]);
                    let second = QueryParser::for_index(index, vec![value_f]);
                    let clauses: Vec<(Occur, Box<dyn Query>)> = vec![
                        (Occur::Must, vp.parse_query("foo").unwrap()),
                        (Occur::Must, second.parse_query("content").unwrap()),
                    ];
                    Ok(Box::new(BooleanQuery::new(clauses)) as Box<dyn Query>)
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(and_hit.len(), 1, "bool.must AND matching both should hit");
    }

    /// The hot writers merge small segments (a quiet partition's commits) and
    /// never rewrite large ones. Tantivy's default policy merges the large
    /// ones too: that case fails against it.
    #[test]
    fn hot_merges_only_small_segments() {
        use tantivy::index::SegmentId;
        use tantivy::indexer::MergePolicy;
        let index = Index::create_in_ram(tantivy::schema::Schema::builder().build());
        let segments = |n: usize, docs: u32| -> Vec<tantivy::index::SegmentMeta> {
            (0..n).map(|_| index.new_segment_meta(SegmentId::generate_random(), docs)).collect()
        };
        let policy = hot_merge_policy(1_000);

        let small = segments(8, 50);
        let candidates = policy.compute_merge_candidates(&small);
        assert_eq!(candidates.len(), 1, "eight small segments merge");
        assert_eq!(candidates[0].0.len(), 8);

        let large = segments(8, 5_000);
        assert!(policy.compute_merge_candidates(&large).is_empty(), "large segments are left alone");
        assert!(
            !tantivy::indexer::LogMergePolicy::default().compute_merge_candidates(&large).is_empty(),
            "the default policy would rewrite them"
        );

        assert!(hot_merge_policy(0).compute_merge_candidates(&small).is_empty(), "0 never merges");
    }

    /// Batches handed in out of order are added in the order of their
    /// tickets: the later one waits for the earlier.
    #[tokio::test]
    async fn batches_are_added_in_ticket_order() {
        let idx = Arc::new(HotTextIndex::new(HotTextConfig::default()));
        let (first, second, third) = (idx.ticket("t", 0), idx.ticket("t", 0), idx.ticket("t", 0));

        third.add(vec![make_doc(2, "third")]).await;
        second.add(vec![make_doc(1, "second")]).await;
        assert_eq!(idx.doc_count("t", 0).await, 0, "nothing is added ahead of the first batch");

        first.add(vec![make_doc(0, "first")]).await;
        assert_eq!(idx.doc_count("t", 0).await, 3, "the first batch brings the waiting ones with it");

        // Another partition has its own order.
        let other = idx.ticket("t", 1);
        let _held = idx.ticket("t", 0);
        other.add(vec![make_doc(0, "other")]).await;
        assert_eq!(idx.doc_count("t", 1).await, 1);
    }

    /// A ticket dropped without its batch (a failed write) holds nothing up.
    #[tokio::test]
    async fn a_dropped_ticket_lets_later_batches_through() {
        let idx = Arc::new(HotTextIndex::new(HotTextConfig::default()));

        // Dropped before the later batch is handed in.
        let (lost, later) = (idx.ticket("t", 0), idx.ticket("t", 0));
        drop(lost);
        later.add(vec![make_doc(1, "later")]).await;
        assert_eq!(idx.doc_count("t", 0).await, 1);

        // Dropped after: the waiting batch is added by a task of its own.
        let (lost, later) = (idx.ticket("t", 0), idx.ticket("t", 0));
        later.add(vec![make_doc(3, "later still")]).await;
        assert_eq!(idx.doc_count("t", 0).await, 1, "waits for the ticket before it");
        drop(lost);
        for _ in 0..200 {
            if idx.doc_count("t", 0).await == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(idx.doc_count("t", 0).await, 2, "the dropped ticket let it through");
    }

    /// Many batches handed in at once from many tasks end up in offset
    /// order, each once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_hand_ins_keep_the_order() {
        let idx = Arc::new(HotTextIndex::new(HotTextConfig::default()));
        let tickets: Vec<HotTicket> = (0..200).map(|_| idx.ticket("t", 0)).collect();
        let mut tasks = Vec::new();
        // Handed in from the last to the first.
        for (offset, ticket) in tickets.into_iter().enumerate().rev() {
            tasks.push(tokio::spawn(async move {
                ticket.add(vec![make_doc(offset as i64, "payload")]).await;
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(idx.doc_count("t", 0).await, 200);
        // Added in offset order: the partition never saw an offset below one
        // it already held.
        let entry = idx.partitions.get(&("t".to_string(), 0)).unwrap().clone();
        assert_eq!(entry.read().await.out_of_order_adds, 0);
    }
}
