//! Warm-up of archives read by range from a remote store.
//!
//! Tantivy reads synchronously: a query over a remote archive reads a range,
//! waits for it, and only then learns the next one it needs (a term's
//! dictionary block, then its postings, then its positions), so a cold query
//! was a chain of round trips per segment and term. On SeaweedFS next to the
//! node, 77 cold SearchBench queries over 100M records made 173K GETs at
//! 100 MB/s: waiting, not transferring.
//!
//! Before a query runs on an archive read by range, its terms' postings (and
//! positions, where the query needs them) are fetched into the block cache
//! all at once, across every segment, without blocking a thread per read
//! (`FileHandle::read_bytes_async`, `remote_archive`). The query then finds
//! them cached. A term a query would have stopped reading early (ranked
//! pruning) is fetched whole: more bytes in one round trip instead of a few
//! in several.

use futures::future::{BoxFuture, FutureExt};
use futures::stream::{self, StreamExt};
use std::sync::Arc;
use tantivy::HasLen;
use tantivy::query::{AutomatonWeight, EnableScoring, Explanation, FuzzyTermQuery, Query, Scorer, Weight};
use tantivy::schema::Field;
use tantivy::{DocId, Score, SegmentReader};
use tantivy_fst::Automaton;
use tantivy::{Searcher, Term};

use chronik_storage::remote_archive::{block_on_reads, Pins, RangeCache};
use chronik_storage::tantivy_segment::TantivySegmentReader;

use crate::api::QueryDsl;

/// Reads in flight per archive warm-up.
const CONCURRENCY: usize = 32;

/// What a request does with an archive, which decides what its query will
/// read there.
#[derive(Clone, Copy)]
pub enum Purpose<'a> {
    /// A page of hits. Filters (ranges, `x.keyword` terms) are checked only
    /// for the documents the scoring clauses let through and the page stops
    /// once full; a sort reads a block or two of its column. Columns are left
    /// to the query's own reads: fetched whole, a service filter's column
    /// was gigabytes across a 1B-record topic for a page of 100.
    Hits,
    /// A count, and the aggregations when set. Every match is visited: a
    /// range filter's column is read for all of them, and so are the
    /// aggregations' columns. A count of a single term is its document
    /// frequency, read from the dictionary, so its postings are not fetched
    /// unless a column is read too.
    Count(Option<&'a tantivy::aggregation::agg_req::Aggregations>),
}

/// What a warm-up fetched, pinned in the block cache until dropped: hold it
/// until the query it warmed is done. Unpinned, the warm-ups of archives
/// searched at once evicted each other's blocks before their queries read
/// them, and each query then fetched them again one GET at a time.
#[must_use = "the warmed blocks may be evicted once this is dropped"]
pub struct Warmed(#[allow(dead_code)] Option<Arc<Pins>>);

/// The request's query for one archive, warmed: [`warm`] with the columns it
/// will read for `purpose` (`handlers::query_columns`, the aggregations').
pub fn warm_request(
    reader: &TantivySegmentReader,
    searcher: &Searcher,
    query: &dyn Query,
    dsl: Option<&QueryDsl>,
    purpose: Purpose<'_>,
) -> Warmed {
    if !reader.is_remote() {
        return Warmed(None);
    }
    let schema = reader.index().schema();
    let mut columns = Vec::new();
    // A count with a filter visits its terms' postings even when the archive's
    // bounds decide the filter (its column is then never read): only a bare
    // term is counted from the dictionary.
    let mut filtered = false;
    if let Purpose::Count(aggs) = purpose {
        if let Some(d) = dsl {
            filtered = !crate::handlers::query_columns(d, &schema, &|_| false).is_empty();
            columns = crate::handlers::query_columns(d, &schema, &|r| crate::range_filter::decided_everywhere(r, searcher));
        }
        if let Some(aggs) = aggs {
            columns.extend(tantivy::aggregation::agg_req::get_fast_field_names(aggs));
            columns.sort();
            columns.dedup();
        }
    }
    let postings = !matches!(purpose, Purpose::Count(None)) || filtered;
    warm(reader, searcher, query, &columns, postings)
}

/// Fetch what `query` will read from `reader`, if it is read by range: its
/// terms' postings (and positions where it needs them) and the whole of each
/// of `columns` (fast fields by Tantivy name). With `single_term_postings`
/// false, a query of one term without positions and no column has none
/// fetched (a count answers it from the dictionary; with a column, a filter
/// or keyword check visits every match). Called on a blocking thread, before the
/// query runs there; errors are left for the query's own reads to report.
///
/// The sizes are looked up first (the terms' dictionary entries, the columns'
/// lengths) and room to pin that much is reserved in the block cache, waiting
/// while other warmed queries hold it ([`RangeCache::reserve`]).
pub fn warm(
    reader: &TantivySegmentReader,
    searcher: &Searcher,
    query: &dyn Query,
    columns: &[String],
    single_term_postings: bool,
) -> Warmed {
    if !reader.is_remote() {
        return Warmed(None);
    }
    let mut terms: Vec<(Term, bool)> = Vec::new();
    query.query_terms(&mut |term, positions| match terms.iter_mut().find(|(t, _)| t == term) {
        Some((_, p)) => *p |= positions,
        None => terms.push((term.clone(), positions)),
    });
    if !single_term_postings && columns.is_empty() && matches!(terms.as_slice(), [(_, false)]) {
        terms.clear();
    }
    if terms.is_empty() && columns.is_empty() {
        return Warmed(None);
    }
    // Opening a field's inverted index reads its dictionary's index, held by
    // the archive's hotcache, or synchronously (a read waiting on its own
    // executor), so it is done here, not inside the one below.
    let mut postings = Vec::new();
    for segment in searcher.segment_readers() {
        for (term, positions) in &terms {
            if let Ok(inverted) = segment.inverted_index(term.field()) {
                postings.push((inverted, term, *positions));
            }
        }
    }
    futures::executor::block_on(async {
        let mut handles = Vec::new();
        for segment in searcher.segment_readers() {
            for name in columns {
                if let Ok(found) = segment.fast_fields().list_dynamic_column_handles(name).await {
                    handles.extend(found);
                }
            }
        }
        let infos: Vec<_> = stream::iter(postings.iter().map(|(inverted, term, _)| inverted.terms().get_async(term.serialized_value_bytes())))
            .buffered(CONCURRENCY)
            .collect()
            .await;
        let (mut bytes, mut ranges) = (0u64, 0usize);
        for ((_, _, positions), info) in postings.iter().zip(&infos) {
            if let Ok(Some(info)) = info {
                bytes += info.postings_range.len() as u64;
                ranges += 1;
                if *positions {
                    bytes += info.positions_range.len() as u64;
                    ranges += 1;
                }
            }
        }
        for handle in &handles {
            bytes += handle.file_slice().len() as u64;
            ranges += 1;
        }
        let pins = RangeCache::shared().reserve(bytes, ranges).await;
        let mut reads: Vec<BoxFuture<'_, ()>> = Vec::new();
        for ((inverted, term, positions), info) in postings.iter().zip(&infos) {
            if matches!(info, Ok(None)) {
                continue;
            }
            reads.push(
                async move {
                    let _ = inverted.warm_postings(term, *positions).await;
                }
                .boxed(),
            );
        }
        for handle in &handles {
            reads.push(
                async move {
                    let _ = handle.file_slice().read_bytes_async().await;
                }
                .boxed(),
            );
        }
        Pins::scope(pins.clone(), stream::iter(reads).buffer_unordered(CONCURRENCY).for_each(|_| async {})).await;
        Warmed(pins)
    })
}

/// The weight of a query walking the term dictionary with an automaton
/// (fuzzy, wildcard, regexp): on an archive read by range, it fetches what the
/// walk reads first, without blocking, and then walks. Tantivy's walk reads
/// synchronously, each dictionary block and posting list waiting for its own
/// GET: a fuzzy query at distance 2 over 16 archives of 62M records made
/// 5,890 GETs in a row each and did not finish in 10 s, at under half a core.
pub struct WarmedAutomatonWeight<A> {
    field: Field,
    inner: AutomatonWeight<A>,
}

impl<A> WarmedAutomatonWeight<A> {
    /// `inner`, over `field`.
    pub fn new(field: Field, inner: AutomatonWeight<A>) -> Self {
        Self { field, inner }
    }
}

impl<A> Weight for WarmedAutomatonWeight<A>
where
    A: Automaton + Send + Sync + 'static,
    A::State: Clone,
{
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        if chronik_storage::tantivy_segment::is_remote_segment(reader.segment_id()) {
            // Opened here: it may read synchronously (see `warm`).
            let inverted = reader.inverted_index(self.field)?;
            // Errors are left for the walk's own reads to report.
            let _ = self.inner.warm(&inverted, &|f| block_on_reads(f));
        }
        self.inner.scorer(reader, boost)
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(reader, doc)
    }
}

/// [`FuzzyTermQuery`] with its walk warmed ([`WarmedAutomatonWeight`]).
#[derive(Clone, Debug)]
pub struct WarmedFuzzyQuery {
    field: Field,
    query: FuzzyTermQuery,
}

impl WarmedFuzzyQuery {
    /// `query`, whose term is on `field`.
    pub fn new(field: Field, query: FuzzyTermQuery) -> Self {
        Self { field, query }
    }
}

impl Query for WarmedFuzzyQuery {
    fn weight(&self, _scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(WarmedAutomatonWeight::new(self.field, self.query.specialized_weight()?)))
    }
}

/// Fetch the stored documents of a page of hits at once, from an archive read
/// by range: read one after another, each document's block waited for its own
/// GET. Errors are left for the reads that build the hits to report.
pub fn warm_docs(searcher: &Searcher, addrs: impl Iterator<Item = tantivy::DocAddress>) {
    let reads = addrs.map(|addr| searcher.doc_async::<tantivy::TantivyDocument>(addr));
    futures::executor::block_on(stream::iter(reads).buffer_unordered(CONCURRENCY).for_each(|_| async {}));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use chronik_storage::object_store::{ObjectStore, ObjectStoreConfig, ObjectStoreFactory, StorageBackend};
    use chronik_storage::remote_archive::{self, RangeCache};
    use serde_json::json;

    /// After a warm-up, a count over an archive read by range reads nothing
    /// more: a phrase's postings and positions, a term filter's column, a
    /// range filter's column and an aggregation's column were fetched ahead.
    /// Without it each read waited for its own fetch. A count of one term is
    /// its document frequency: nothing is fetched for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_warmed_archive_answers_from_the_block_cache() {
        let (dir, tars) = crate::test_archives::archive_files(1, 40_000, |o| {
            let level = ["INFO", "WARN", "ERROR"][o as usize % 3];
            let body = format!("request {o} failed on host-{} after {} ms", o % 13, o * 7 % 1000);
            json!({ "Body": body, "level": level, "ms": o * 7 % 1000 })
        });
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.path().join("store").to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            connection: Default::default(),
            performance: Default::default(),
            retry: Default::default(),
            auth: Default::default(),
            default_metadata: None,
            encryption: None,
        };
        let store: Arc<dyn ObjectStore> = Arc::from(ObjectStoreFactory::create(config).await.unwrap());
        store.put("a.tar", bytes::Bytes::from(std::fs::read(&tars[0]).unwrap())).await.unwrap();

        let terms_by_level = json!({ "by_level": { "terms": { "field": "level" } } });
        let cases = [
            (json!({"match_phrase":{"Body":"failed on host"}}), None, true),
            (json!({"bool":{"must":[{"match":{"Body":"request"}}],"filter":[{"term":{"level.keyword":"ERROR"}}]}}), None, true),
            (json!({"bool":{"must":[{"match":{"Body":"request"}}],"filter":[{"range":{"ms":{"gte":500}}}]}}), None, true),
            (json!({"match":{"Body":"request"}}), Some(terms_by_level), true),
            (json!({"match":{"Body":"request"}}), None, false),
        ];
        for (dsl, aggs, fetches) in cases {
            let cache = Arc::new(RangeCache::new(1 << 30));
            let files = remote_archive::open(store.clone(), "a.tar", cache.clone()).await.unwrap().expect("a hotcache");
            let label = format!("{dsl} aggs {aggs:?}");
            let dsl: crate::api::QueryDsl = serde_json::from_value(dsl).unwrap();
            let aggs = aggs.map(|a| crate::topic_aggs::TopicAggs::prepare(&a).unwrap());
            let (opened, warmed, counted, count) = tokio::task::spawn_blocking(move || {
                let reader = TantivySegmentReader::open_remote(&files).unwrap();
                assert!(reader.is_remote());
                let index = reader.index();
                let schema = index.schema();
                let query = crate::handlers::build_tantivy_query(&dsl, &schema, Some(index)).unwrap();
                let aggs = aggs.map(|a| a.for_schema(&schema).unwrap());
                let searcher = reader.searcher();
                let opened = cache.stats().0;
                let _warmed = warm_request(&reader, &searcher, &*query, Some(&dsl), Purpose::Count(aggs.as_ref()));
                let warmed = cache.stats().0;
                let part = crate::topic_aggs::collect(&searcher, &*query, aggs).unwrap();
                (opened, warmed, cache.stats().0, part.count)
            })
            .await
            .unwrap();
            assert!(count > 0, "{label}: {count} matches");
            if fetches {
                assert!(warmed > opened, "{label}: the warm-up fetched blocks ({opened} -> {warmed})");
                assert_eq!(counted, warmed, "{label}: the query fetched blocks the warm-up did not");
            } else {
                assert_eq!(warmed, opened, "{label}: a count of one term fetched postings");
            }
        }
    }

    /// Fuzzy queries and wildcards over an archive read by range fetch what
    /// they read before walking: the walk then waits for no GET of its own.
    /// Tantivy's walk waited for each dictionary block and posting list in
    /// turn (the unwarmed fuzzy query here, the measure's control).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automaton_walks_wait_for_no_read_once_warmed() {
        let (dir, tars) = crate::test_archives::archive_files(1, 100_000, |o| {
            let a = (o as u64).wrapping_mul(2_654_435_761) % 100_000_000;
            json!({ "Body": format!("w{a:08} v{:08} common", (a * 7) % 100_000_000) })
        });
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.path().join("store").to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            connection: Default::default(),
            performance: Default::default(),
            retry: Default::default(),
            auth: Default::default(),
            default_metadata: None,
            encryption: None,
        };
        let store: Arc<dyn ObjectStore> = Arc::from(ObjectStoreFactory::create(config).await.unwrap());
        store.put("a.tar", bytes::Bytes::from(std::fs::read(&tars[0]).unwrap())).await.unwrap();
        let local = TantivySegmentReader::open_tar_file(&tars[0]).unwrap();

        let cases = [
            (json!({"fuzzy":{"Body":{"value":"w00123456","fuzziness":2}}}), 0),
            // No fixed start: its pattern lists, read by trigram, without waiting.
            (json!({"wildcard":{"Body":"*1234*"}}), 0),
            (json!({"wildcard":{"Body":"w0012*"}}), 0),
            (json!({"regexp":{"Body":"v00[0-4].*"}}), 0),
        ];
        // Answers from the local archive first (a node reads an archive one
        // way only: same segment ids).
        let counts: Vec<usize> = cases
            .iter()
            .map(|(c, _)| {
                let dsl: crate::api::QueryDsl = serde_json::from_value(c.clone()).unwrap();
                let q = crate::handlers::build_tantivy_query(&dsl, &local.index().schema(), Some(local.index())).unwrap();
                local.searcher().search(&*q, &tantivy::collector::Count).unwrap()
            })
            .collect();
        drop(local);
        let run = |q: Option<serde_json::Value>, cache_bytes: u64| {
            let store = store.clone();
            async move {
                let files = remote_archive::open(store, "a.tar", Arc::new(RangeCache::new(cache_bytes))).await.unwrap().expect("a hotcache");
                tokio::task::spawn_blocking(move || {
                    let reader = TantivySegmentReader::open_remote(&files).unwrap();
                    let index = reader.index();
                    let searcher = reader.searcher();
                    let query: Box<dyn Query> = match q {
                        Some(c) => {
                            let dsl: crate::api::QueryDsl = serde_json::from_value(c).unwrap();
                            crate::handlers::build_tantivy_query(&dsl, &index.schema(), Some(index)).unwrap()
                        }
                        None => {
                            let json = index.schema().get_field(chronik_storage::json_index::JSON_FIELD).unwrap();
                            let mut term = Term::from_field_json_path(json, "Body", true);
                            term.append_type_and_str("w00123456");
                            Box::new(FuzzyTermQuery::new(term, 2, true))
                        }
                    };
                    // Opening the field (its dictionary's index) is not the walk.
                    for segment in searcher.segment_readers() {
                        let json = index.schema().get_field(chronik_storage::json_index::JSON_FIELD).unwrap();
                        segment.inverted_index(json).unwrap();
                    }
                    let before = remote_archive::reads_waited_on_this_thread();
                    let count = searcher.search(&*query, &tantivy::collector::Count).unwrap();
                    (count, remote_archive::reads_waited_on_this_thread() - before, searcher.segment_readers().len() as u64)
                })
                .await
                .unwrap()
            }
        };
        let (control_count, control, _) = run(None, 1 << 30).await;
        assert_eq!(control_count, counts[0]);
        assert!(control >= 4, "the unwarmed walk waited for {control} reads: too few to tell");
        for ((case, expected), want) in cases.iter().zip(&counts) {
            let (count, waited, segments) = run(Some(case.clone()), 1 << 30).await;
            assert!(*want > 0, "{case}: nothing to find");
            assert_eq!(count, *want, "{case}: remote answers as local");
            assert_eq!(waited, expected * segments, "{case}: the walk waited for {waited} reads over {segments} segments (unwarmed fuzzy: {control})");
        }
        // A cache too small to keep what the warm-up fetched: the walk reads
        // again what was evicted, synchronously (from inside the warm-up's
        // executor, it panicked), and answers the same.
        for ((case, _), want) in cases.iter().zip(&counts) {
            let (count, _, _) = run(Some(case.clone()), 2 * 64 * 1024).await;
            assert_eq!(count, *want, "{case}: with a small cache");
        }
    }

    /// A fuzzy query's warm-up fetches the dictionary blocks its walk can
    /// reach, not the whole path's dictionary: it merged every hole under
    /// 4 MB, and the blocks a distance-2 walk reaches lie a few hundred KB
    /// apart, so it fetched all of them (146 MB per 62M-record archive at
    /// `Body`, more than the block cache held for 16 archives at once).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fuzzy_warm_up_fetches_a_fraction_of_the_dictionary() {
        let (dir, tars) = crate::test_archives::archive_files(1, 300_000, |o| {
            // Long shared prefixes, as log words have: a walk for a rare word
            // reaches the blocks where one common word ends and the next
            // begins, hundreds of KB apart.
            const WORDS: [&str; 4] = ["alphaprocessor", "betarequester", "gammascheduler", "deltadispatcher"];
            let token = |h: u64| {
                let suffix: String = (0..9).map(|i| (b'a' + ((h >> (8 + 5 * i)) % 26) as u8) as char).collect();
                format!("{}{suffix}", WORDS[(h % 4) as usize])
            };
            let a = (o as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let b = a.rotate_left(29).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            let rare = if o % 1000 == 0 { "omegaauditoraaaaaaaaa" } else { "" };
            json!({ "Body": format!("{} {} {} {rare}", token(a), token(b), token(a ^ b)) })
        });
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.path().join("store").to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            connection: Default::default(),
            performance: Default::default(),
            retry: Default::default(),
            auth: Default::default(),
            default_metadata: None,
            encryption: None,
        };
        let store: Arc<dyn ObjectStore> = Arc::from(ObjectStoreFactory::create(config).await.unwrap());
        store.put("a.tar", bytes::Bytes::from(std::fs::read(&tars[0]).unwrap())).await.unwrap();
        let query = json!({"fuzzy":{"Body":{"value":"omegaauditoraaaaaaabb","fuzziness":2}}});
        let local = TantivySegmentReader::open_tar_file(&tars[0]).unwrap();
        let dsl: crate::api::QueryDsl = serde_json::from_value(query.clone()).unwrap();
        let q = crate::handlers::build_tantivy_query(&dsl, &local.index().schema(), Some(local.index())).unwrap();
        let want = local.searcher().search(&*q, &tantivy::collector::Count).unwrap();
        let json = local.index().schema().get_field(chronik_storage::json_index::JSON_FIELD).unwrap();
        let mut start = Term::from_field_json_path(json, "Body", true);
        start.append_type_and_str("");
        let start = start.serialized_value_bytes().to_vec();
        let mut end = start.clone();
        *end.last_mut().unwrap() += 1;
        let section: usize = local
            .searcher()
            .segment_readers()
            .iter()
            .map(|s| {
                let terms = s.inverted_index(json).unwrap();
                let slice = terms.terms().file_slice_for_range((std::ops::Bound::Included(&start[..]), std::ops::Bound::Excluded(&end[..])), None);
                tantivy::HasLen::len(&slice)
            })
            .sum();
        drop(local);
        assert!(section > 9 << 19, "the Body dictionary is {section} bytes: within the old 4 MB holes");

        let cache = Arc::new(RangeCache::new(1 << 30));
        let files = remote_archive::open(store, "a.tar", cache.clone()).await.unwrap().expect("a hotcache");
        let (count, fetched) = tokio::task::spawn_blocking(move || {
            let reader = TantivySegmentReader::open_remote(&files).unwrap();
            let index = reader.index();
            let searcher = reader.searcher();
            for segment in searcher.segment_readers() {
                segment.inverted_index(json).unwrap();
            }
            let before = cache.stats().1;
            let dsl: crate::api::QueryDsl = serde_json::from_value(query).unwrap();
            let q = crate::handlers::build_tantivy_query(&dsl, &index.schema(), Some(index)).unwrap();
            let count = searcher.search(&*q, &tantivy::collector::Count).unwrap();
            (count, cache.stats().1 - before)
        })
        .await
        .unwrap();
        assert!(want > 0, "nothing to find");
        assert_eq!(count, want, "remote answers as local");
        assert!(fetched * 3 < section as u64, "the fuzzy query fetched {fetched} bytes of a {section}-byte dictionary");
    }

    /// A page of hits spread over an archive read by range has its documents
    /// fetched at once: reading them afterwards, one by one as the hits are
    /// built, fetches nothing more (before, each waited for its own GET).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_of_hits_has_its_documents_fetched_at_once() {
        let (dir, tars) = crate::test_archives::archive_files(1, 40_000, |o| {
            json!({ "Body": format!("request {o} took {} ms on host-{}", o * 7 % 1000, o % 13) })
        });
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.path().join("store").to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            connection: Default::default(),
            performance: Default::default(),
            retry: Default::default(),
            auth: Default::default(),
            default_metadata: None,
            encryption: None,
        };
        let store: Arc<dyn ObjectStore> = Arc::from(ObjectStoreFactory::create(config).await.unwrap());
        store.put("a.tar", bytes::Bytes::from(std::fs::read(&tars[0]).unwrap())).await.unwrap();
        let cache = Arc::new(RangeCache::new(1 << 30));
        let files = remote_archive::open(store.clone(), "a.tar", cache.clone()).await.unwrap().expect("a hotcache");
        let (opened, warmed, read) = tokio::task::spawn_blocking(move || {
            let reader = TantivySegmentReader::open_remote(&files).unwrap();
            let searcher = reader.searcher();
            let addrs: Vec<_> = searcher
                .segment_readers()
                .iter()
                .enumerate()
                .flat_map(|(s, r)| (0..r.max_doc()).step_by(800).map(move |d| tantivy::DocAddress::new(s as u32, d)))
                .collect();
            assert!(addrs.len() >= 40);
            let opened = cache.stats().0;
            warm_docs(&searcher, addrs.iter().copied());
            let warmed = cache.stats().0;
            for addr in &addrs {
                searcher.doc::<tantivy::TantivyDocument>(*addr).unwrap();
            }
            (opened, warmed, cache.stats().0)
        })
        .await
        .unwrap();
        assert!(warmed > opened, "the documents were fetched ({opened} -> {warmed})");
        assert_eq!(read, warmed, "reading the hits fetched blocks the warm-up did not");
    }

    /// A page of hits fetches no column ahead: its filters (a keyword term, a
    /// range) are checked only for the documents its scoring clauses let
    /// through and it stops once full, so it fetches what the words alone
    /// would. A count visits every match and has the filters' columns fetched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn columns_are_warmed_for_counts_only() {
        let (dir, tars) = crate::test_archives::archive_files_stamped(1, 20_000, |o| 1_700_000_000_000 + o, true, |o| {
            let level = ["INFO", "WARN", "ERROR"][o as usize % 3];
            json!({ "Body": format!("request {o} done"), "level": level, "ms": o * 7 % 1000 })
        });
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.path().join("store").to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            connection: Default::default(),
            performance: Default::default(),
            retry: Default::default(),
            auth: Default::default(),
            default_metadata: None,
            encryption: None,
        };
        let store: Arc<dyn ObjectStore> = Arc::from(ObjectStoreFactory::create(config).await.unwrap());
        store.put("a.tar", bytes::Bytes::from(std::fs::read(&tars[0]).unwrap())).await.unwrap();
        let words = json!({"match":{"Body":"request"}});
        let filtered = json!({"bool":{"must":[{"match":{"Body":"request"}}],"filter":[{"term":{"level.keyword":"ERROR"}},{"range":{"ms":{"gte":500}}}]}});
        let mut fetched = Vec::new();
        for (dsl, count) in [(words.clone(), false), (filtered.clone(), false), (words, true), (filtered, true)] {
            let cache = Arc::new(RangeCache::new(1 << 30));
            let files = remote_archive::open(store.clone(), "a.tar", cache.clone()).await.unwrap().expect("a hotcache");
            let dsl: crate::api::QueryDsl = serde_json::from_value(dsl).unwrap();
            fetched.push(
                tokio::task::spawn_blocking(move || {
                    let reader = TantivySegmentReader::open_remote(&files).unwrap();
                    let query = crate::handlers::build_tantivy_query(&dsl, &reader.index().schema(), Some(reader.index())).unwrap();
                    let searcher = reader.searcher();
                    let opened = cache.stats().0;
                    let purpose = if count { Purpose::Count(None) } else { Purpose::Hits };
                    let _warmed = warm_request(&reader, &searcher, &*query, Some(&dsl), purpose);
                    cache.stats().0 - opened
                })
                .await
                .unwrap(),
            );
        }
        assert_eq!(fetched[1], fetched[0], "a page of hits fetched its filters' columns");
        assert!(fetched[3] > fetched[2], "a count did not fetch its filters' columns ({fetched:?})");
    }

    /// A count whose range the archive's bounds decide (every document inside
    /// it, or none) fetches its words' postings and not the range's column,
    /// which the query never reads; and the query then reads nothing more. A
    /// time window over a whole archive fetched its `Timestamp` column whole
    /// for every count: 1.6 GB over 16 archives of 1B records.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_range_the_bounds_decide_has_no_column_fetched() {
        let (dir, tars) = crate::test_archives::archive_files(1, 200_000, |o| {
            json!({ "Body": format!("request {o} done"), "ms": o * 7919 % 1_000_000 })
        });
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.path().join("store").to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            connection: Default::default(),
            performance: Default::default(),
            retry: Default::default(),
            auth: Default::default(),
            default_metadata: None,
            encryption: None,
        };
        let store: Arc<dyn ObjectStore> = Arc::from(ObjectStoreFactory::create(config).await.unwrap());
        store.put("a.tar", bytes::Bytes::from(std::fs::read(&tars[0]).unwrap())).await.unwrap();
        let filtered = |range: serde_json::Value| json!({"bool":{"must":[{"match":{"Body":"request"}}],"filter":[{"range":{"ms":range}}]}});
        let half = (0..200_000u64).filter(|o| o * 7919 % 1_000_000 >= 500_000).count() as u64;
        let cases = [
            ("words, a page", json!({"match":{"Body":"request"}}), false, 200_000),
            ("every value", filtered(json!({"gte":0,"lte":999_999})), true, 200_000),
            ("no value", filtered(json!({"gte":2_000_000})), true, 0),
            ("some values", filtered(json!({"gte":500_000})), true, half),
        ];
        let mut fetched = Vec::new();
        for (label, dsl, count, expected) in cases {
            let cache = Arc::new(RangeCache::new(1 << 30));
            let files = remote_archive::open(store.clone(), "a.tar", cache.clone()).await.unwrap().expect("a hotcache");
            let dsl: crate::api::QueryDsl = serde_json::from_value(dsl).unwrap();
            let (warmed, after, matches) = tokio::task::spawn_blocking(move || {
                let reader = TantivySegmentReader::open_remote(&files).unwrap();
                let query = crate::handlers::build_tantivy_query(&dsl, &reader.index().schema(), Some(reader.index())).unwrap();
                let searcher = reader.searcher();
                let opened = cache.stats().0;
                let purpose = if count { Purpose::Count(None) } else { Purpose::Hits };
                let _warmed = warm_request(&reader, &searcher, &*query, Some(&dsl), purpose);
                let warmed = cache.stats().0;
                let matches = crate::topic_aggs::collect(&searcher, &*query, None).unwrap().count;
                (warmed - opened, cache.stats().0 - warmed, matches)
            })
            .await
            .unwrap();
            assert_eq!(matches, expected, "{label}");
            if count {
                assert_eq!(after, 0, "{label}: the count fetched blocks the warm-up did not");
            }
            fetched.push(warmed);
        }
        // Deciding reads the bounds and the column's first byte (a few
        // blocks); fetching the column reads all of its blocks.
        let column = fetched[3] - fetched[0];
        assert!(column > 8, "some values: the range's column was not fetched ({fetched:?})");
        for (i, label) in [(1, "every value"), (2, "no value")] {
            assert!(fetched[i] - fetched[0] < column / 2, "{label}: the range's column was fetched ({fetched:?})");
        }
    }
}
