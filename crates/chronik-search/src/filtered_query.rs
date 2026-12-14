//! A bool query's `filter` clauses: they restrict the hits and add nothing to
//! their scores, as in Elasticsearch.
//!
//! Up to v2.20.1 a filter clause was added as one more `must`, so its own
//! BM25 score was added to every hit's: `match: connection` filtered by
//! `term: service` ranked by how rare the service was too. Here the scoring
//! clauses are searched with Tantivy's pruning (Block-WAND skips what cannot
//! beat the page) and each filter is checked only for the documents that get
//! past it, by seeking the filter's postings to them. With archives kept
//! newest first (`ranking`), once the page is full the scoring clause skips
//! whole blocks and the filters are hardly read. A `BooleanQuery` of
//! `must` + `ConstScore(filter, 0)` gives the same answers but steps through
//! every match of the intersection.
//!
//! Per segment, a filter that matches every document (a range covering the
//! segment's whole column: Tantivy answers it with an [`AllScorer`]) is left
//! out, and one that matches nothing makes the segment match nothing. Up to
//! v2.22.2 every filter was intersected regardless: `error` within a time
//! window that held all the data visited each of 8.9M `error` documents
//! (190 ms instead of reading the term's document count, 1 ms).
//!
//! Without scoring clauses ([`FilteredQuery::filters_only`]) every hit
//! scores 0, so in a segment kept newest first the first documents matching
//! are the best: collection stops as soon as the page needs no more from the
//! segment, instead of reading every match (a `term` filter alone, top 100:
//! 270 ms across 47 archives up to v2.22.2).

use tantivy::query::{AllScorer, ConstScorer, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};

/// The score of every hit of a query made only of filters.
const FILTERS_ONLY_SCORE: Score = 0.0;

#[derive(Debug)]
pub struct FilteredQuery {
    /// `None`: no scoring clauses, every hit scores [`FILTERS_ONLY_SCORE`].
    scoring: Option<Box<dyn Query>>,
    filters: Vec<Box<dyn Query>>,
}

impl Clone for FilteredQuery {
    fn clone(&self) -> Self {
        Self {
            scoring: self.scoring.as_ref().map(|s| s.box_clone()),
            filters: self.filters.iter().map(|f| f.box_clone()).collect(),
        }
    }
}

impl FilteredQuery {
    pub fn new(scoring: Box<dyn Query>, filters: Vec<Box<dyn Query>>) -> Self {
        Self { scoring: Some(scoring), filters }
    }

    /// The documents every filter matches, each scoring 0 (a bool query with
    /// only `filter` clauses).
    pub fn filters_only(filters: Vec<Box<dyn Query>>) -> Self {
        Self { scoring: None, filters }
    }
}

impl Query for FilteredQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let scoring = self.scoring.as_ref().map(|s| s.weight(enable_scoring)).transpose()?;
        let unscored = match enable_scoring.searcher() {
            Some(searcher) => EnableScoring::disabled_from_searcher(searcher),
            None => enable_scoring,
        };
        let filters = self.filters.iter().map(|f| f.weight(unscored)).collect::<tantivy::Result<Vec<_>>>()?;
        Ok(Box::new(FilteredWeight { scoring, filters }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a tantivy::Term, bool)) {
        if let Some(scoring) = &self.scoring {
            scoring.query_terms(visitor);
        }
        for f in &self.filters {
            f.query_terms(visitor);
        }
    }
}

struct FilteredWeight {
    scoring: Option<Box<dyn Weight>>,
    filters: Vec<Box<dyn Weight>>,
}

/// A filter's matches, scoring nothing.
struct Unscored(Box<dyn Scorer>);

impl DocSet for Unscored {
    fn advance(&mut self) -> DocId {
        self.0.advance()
    }
    fn seek(&mut self, target: DocId) -> DocId {
        self.0.seek(target)
    }
    fn doc(&self) -> DocId {
        self.0.doc()
    }
    fn size_hint(&self) -> u32 {
        self.0.size_hint()
    }
}

impl Scorer for Unscored {
    fn score(&mut self) -> Score {
        0.0
    }
}

/// Whether every filter matches `doc`; documents are asked in increasing order.
fn all_match(filters: &mut [Box<dyn Scorer>], doc: DocId) -> bool {
    filters.iter_mut().all(|f| {
        let at = f.doc();
        at == doc || (at < doc && at != TERMINATED && f.seek(doc) == doc)
    })
}

impl FilteredWeight {
    /// The filters that restrict this segment: `None` when one matches
    /// nothing in it; those matching every document are left out.
    fn restricting(&self, reader: &SegmentReader) -> tantivy::Result<Option<Vec<Box<dyn Scorer>>>> {
        let mut out = Vec::with_capacity(self.filters.len());
        for f in &self.filters {
            let scorer = f.scorer(reader, 1.0)?;
            if scorer.is::<EmptyScorer>() {
                return Ok(None);
            }
            if !scorer.is::<AllScorer>() {
                out.push(scorer);
            }
        }
        Ok(Some(out))
    }

    /// The segment's matches, given its restricting filters.
    fn combine(&self, reader: &SegmentReader, boost: Score, filters: Vec<Box<dyn Scorer>>) -> tantivy::Result<Box<dyn Scorer>> {
        let num_docs = reader.num_docs();
        Ok(match &self.scoring {
            Some(scoring) => {
                let scorer = scoring.scorer(reader, boost)?;
                if filters.is_empty() {
                    scorer
                } else {
                    let mut scorers = vec![scorer];
                    scorers.extend(filters.into_iter().map(|f| Box::new(Unscored(f)) as Box<dyn Scorer>));
                    tantivy::query::intersect_scorers(scorers, num_docs)
                }
            }
            None => match filters.len() {
                0 => Box::new(ConstScorer::new(AllScorer::new(reader.max_doc()), FILTERS_ONLY_SCORE)),
                _ => Box::new(ConstScorer::new(tantivy::query::intersect_scorers(filters, num_docs), FILTERS_ONLY_SCORE)),
            },
        })
    }
}

impl Weight for FilteredWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        match self.restricting(reader)? {
            None => Ok(Box::new(EmptyScorer)),
            Some(filters) => self.combine(reader, boost, filters),
        }
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        let Some(filters) = self.restricting(reader)? else {
            return Ok(0);
        };
        if filters.is_empty() {
            // Nothing restricts: the scoring clauses' own count (a term's
            // document frequency), or every live document.
            return match &self.scoring {
                Some(scoring) => scoring.count(reader),
                None => Ok(reader.num_docs()),
            };
        }
        let mut scorer = self.combine(reader, 1.0, filters)?;
        Ok(match reader.alive_bitset() {
            Some(alive) => scorer.count(alive),
            None => scorer.count_including_deleted(),
        })
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut filters = self.filters.iter().map(|f| f.scorer(reader, 1.0)).collect::<tantivy::Result<Vec<_>>>()?;
        if !all_match(&mut filters, doc) {
            return Err(tantivy::TantivyError::InvalidArgument(format!("document #{doc} does not match a filter")));
        }
        match &self.scoring {
            Some(scoring) => scoring.explain(reader, doc),
            None => Ok(Explanation::new("filters only", FILTERS_ONLY_SCORE)),
        }
    }

    fn for_each_pruning(
        &self,
        threshold: Score,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        let Some(mut filters) = self.restricting(reader)? else {
            return Ok(());
        };
        match &self.scoring {
            Some(scoring) if filters.is_empty() => scoring.for_each_pruning(threshold, reader, callback),
            Some(scoring) => {
                let mut current = threshold;
                scoring.for_each_pruning(threshold, reader, &mut |doc, score| {
                    if all_match(&mut filters, doc) {
                        current = callback(doc, score);
                    }
                    current
                })
            }
            None => {
                // Every hit scores the same: only documents scoring above the
                // threshold are wanted, so once it reaches that score nothing
                // still to come can be (the collector raises it there when
                // the page is full and no later document is newer).
                let mut scorer = self.combine(reader, 1.0, filters)?;
                let mut threshold = threshold;
                let mut doc = scorer.doc();
                while doc != TERMINATED && threshold < FILTERS_ONLY_SCORE {
                    threshold = callback(doc, FILTERS_ONLY_SCORE);
                    doc = scorer.advance();
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::collector::TopDocs;
    use tantivy::query::{BooleanQuery, ConstScoreQuery, Occur, TermQuery};
    use tantivy::schema::{IndexRecordOption, Schema, STRING, TEXT};

    /// Same documents and scores as `must` + `ConstScore(filter, 0)` (the
    /// definition), over several segments with deletions, ranked with
    /// pruning (`ranking::top_docs`) and through the plain scorer.
    #[test]
    fn filters_restrict_without_scoring() {
        let mut sb = Schema::builder();
        let body = sb.add_text_field("body", TEXT);
        let tag = sb.add_text_field("tag", STRING);
        let index = tantivy::Index::create_in_ram(sb.build());
        let mut w: tantivy::IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for i in 0..6_000u32 {
            let text = format!("{} {}", "connection ".repeat((i % 3 + 1) as usize), "pad ".repeat((i % 5) as usize));
            let t = ["svc-1", "svc-2", "svc-3"][(i % 7 % 3) as usize];
            w.add_document(tantivy::doc!(body => text, tag => t)).unwrap();
            if i % 1_500 == 1_499 {
                w.commit().unwrap();
            }
        }
        w.delete_term(tantivy::Term::from_field_text(tag, "svc-2"));
        w.add_document(tantivy::doc!(body => "connection", tag => "svc-2")).unwrap();
        w.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let term = |f, s: &str| -> Box<dyn Query> {
            Box::new(TermQuery::new(tantivy::Term::from_field_text(f, s), IndexRecordOption::WithFreqs))
        };
        for (filter_tag, extra_filter) in [("svc-3", None), ("svc-2", None), ("svc-1", Some("pad"))] {
            let mut filters = vec![term(tag, filter_tag)];
            let mut reference_clauses: Vec<(Occur, Box<dyn Query>)> = vec![
                (Occur::Must, term(body, "connection")),
                (Occur::Must, Box::new(ConstScoreQuery::new(term(tag, filter_tag), 0.0))),
            ];
            if let Some(word) = extra_filter {
                filters.push(term(body, word));
                reference_clauses.push((Occur::Must, Box::new(ConstScoreQuery::new(term(body, word), 0.0))));
            }
            let filtered = FilteredQuery::new(term(body, "connection"), filters);
            let reference = BooleanQuery::new(reference_clauses);
            for limit in [1, 10, 500, 10_000] {
                let want = searcher.search(&reference, &TopDocs::with_limit(limit).order_by_score()).unwrap();
                let plain = searcher.search(&filtered, &TopDocs::with_limit(limit).order_by_score()).unwrap();
                assert_eq!(plain, want, "{filter_tag} {extra_filter:?} limit={limit}");
            }
            let count = searcher.search(&filtered, &tantivy::collector::Count).unwrap();
            assert_eq!(count, searcher.search(&reference, &tantivy::collector::Count).unwrap());
        }
    }

    /// Counts the documents its scorer steps to or seeks (what a search reads
    /// of the wrapped query); counts and explanations go to the inner query.
    #[derive(Debug)]
    struct Counting {
        inner: Box<dyn Query>,
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Clone for Counting {
        fn clone(&self) -> Self {
            Self { inner: self.inner.box_clone(), reads: self.reads.clone() }
        }
    }

    impl Counting {
        fn new(inner: Box<dyn Query>) -> (Box<dyn Query>, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            (Box::new(Self { inner, reads: reads.clone() }), reads)
        }
    }

    impl Query for Counting {
        fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
            Ok(Box::new(CountingWeight { inner: self.inner.weight(enable_scoring)?, reads: self.reads.clone() }))
        }
    }

    struct CountingWeight {
        inner: Box<dyn Weight>,
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Weight for CountingWeight {
        fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
            Ok(Box::new(CountingScorer { inner: self.inner.scorer(reader, boost)?, reads: self.reads.clone() }))
        }
        fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
            self.inner.count(reader)
        }
        fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
            self.inner.explain(reader, doc)
        }
    }

    struct CountingScorer {
        inner: Box<dyn Scorer>,
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl DocSet for CountingScorer {
        fn advance(&mut self) -> DocId {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.advance()
        }
        fn seek(&mut self, target: DocId) -> DocId {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.seek(target)
        }
        fn doc(&self) -> DocId {
            self.inner.doc()
        }
        fn size_hint(&self) -> u32 {
            self.inner.size_hint()
        }
    }

    impl Scorer for CountingScorer {
        fn score(&mut self) -> Score {
            self.inner.score()
        }
    }

    /// A range covering the whole column (every document of the segment)
    /// restricts nothing: a count reads the term's document frequency and
    /// steps through no posting (up to v2.22.2 it visited every match); one
    /// outside the column matches nothing after one read; partial
    /// ranges and ranked hits are unchanged.
    #[test]
    fn filters_matching_the_whole_segment_are_left_out() {
        use std::ops::Bound;
        use std::sync::atomic::Ordering::Relaxed;
        use tantivy::query::RangeQuery;
        use tantivy::schema::{FAST, INDEXED};
        let mut sb = Schema::builder();
        let body = sb.add_text_field("body", TEXT);
        let n = sb.add_i64_field("n", INDEXED | FAST);
        let index = tantivy::Index::create_in_ram(sb.build());
        let mut w: tantivy::IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for i in 0..5_000i64 {
            let text = if i % 2 == 0 { "connection refused" } else { "ok" };
            w.add_document(tantivy::doc!(body => text, n => i)).unwrap();
        }
        w.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let connection = || -> Box<dyn Query> {
            Box::new(TermQuery::new(tantivy::Term::from_field_text(body, "connection"), IndexRecordOption::WithFreqs))
        };
        let range = |lo: i64, hi: i64| -> Box<dyn Query> {
            Box::new(RangeQuery::new(
                Bound::Included(tantivy::Term::from_field_i64(n, lo)),
                Bound::Included(tantivy::Term::from_field_i64(n, hi)),
            ))
        };
        for (lo, hi, want, max_reads) in [(0, 4_999, 2_500, Some(0)), (-10, 10_000, 2_500, Some(0)), (1_000, 1_999, 500, None), (10_000, 20_000, 0, Some(1))] {
            let (scoring, reads) = Counting::new(connection());
            let q = FilteredQuery::new(scoring, vec![range(lo, hi)]);
            assert_eq!(searcher.search(&q, &tantivy::collector::Count).unwrap(), want, "[{lo}, {hi}]");
            let read = reads.load(Relaxed);
            assert!(max_reads.is_none_or(|m| read <= m), "[{lo}, {hi}]: {read} postings read for a count");
        }
        let covered = FilteredQuery::new(connection(), vec![range(0, 4_999)]);
        let top = |q: &dyn Query| searcher.search(q, &TopDocs::with_limit(50).order_by_score()).unwrap();
        assert_eq!(top(&covered), top(connection().as_ref()));
    }

    /// Filters alone (every hit scores 0) in a segment kept newest first: the
    /// hits are those of `must: ConstScore(filter, 0)`, but collection stops
    /// once the page needs nothing more instead of reading every match.
    #[test]
    fn filters_only_stop_once_the_page_is_full() {
        use std::sync::atomic::Ordering::Relaxed;
        use tantivy::schema::{FAST, INDEXED, STORED};
        let mut sb = Schema::builder();
        let ts = sb.add_date_field("_ts", INDEXED | STORED | FAST);
        let off = sb.add_i64_field("_offset", INDEXED | STORED | FAST);
        let tag = sb.add_text_field("tag", STRING);
        let settings = tantivy::IndexSettings {
            sort_by_field: Some(tantivy::IndexSortByField { field: "_offset".to_string(), order: tantivy::Order::Desc }),
            ..Default::default()
        };
        let index = tantivy::Index::builder().schema(sb.build()).settings(settings).create_in_ram().unwrap();
        let mut w: tantivy::IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        const N: i64 = 30_000;
        for o in 0..N {
            let mut d = tantivy::TantivyDocument::new();
            d.add_date(ts, tantivy::DateTime::from_timestamp_millis(1_000_000_000 + o * 20));
            d.add_i64(off, o);
            d.add_text(tag, if o % 3 == 0 { "cart" } else { "other" });
            w.add_document(d).unwrap();
        }
        w.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let cart = || -> Box<dyn Query> {
            Box::new(TermQuery::new(tantivy::Term::from_field_text(tag, "cart"), IndexRecordOption::Basic))
        };
        let addrs = |v: Vec<(Score, tantivy::DocAddress)>| v.into_iter().map(|(_, a)| a).collect::<Vec<_>>();
        for limit in [1, 10, 100] {
            let (filter, reads) = Counting::new(cart());
            let got = addrs(crate::ranking::top_docs(&searcher, &FilteredQuery::filters_only(vec![filter]), limit).unwrap());
            let (old_filter, old_reads) = Counting::new(cart());
            let old = BooleanQuery::new(vec![(Occur::Must, Box::new(ConstScoreQuery::new(old_filter, 0.0)) as Box<dyn Query>)]);
            assert_eq!(got, addrs(crate::ranking::top_docs(&searcher, &old, limit).unwrap()), "limit={limit}");
            let (read, old_read) = (reads.load(Relaxed), old_reads.load(Relaxed));
            assert!(old_read >= (N / 3) as usize, "limit={limit}: the reference read {old_read}");
            assert!(read <= 1_024, "limit={limit}: read {read} of {} matches", N / 3);
        }
        let all = FilteredQuery::filters_only(vec![cart()]);
        assert_eq!(searcher.search(&all, &tantivy::collector::Count).unwrap(), (N / 3) as usize);
    }
}
