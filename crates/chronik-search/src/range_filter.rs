//! Ranges on JSON number paths decided from an archive's column bounds.
//!
//! Tantivy answers a range on a fast field by opening its column, and opening
//! a column reads all of it (there is no partial column). On archives read by
//! range from a remote store, a time window over 1B records fetched the whole
//! `Timestamp` column of every archive (1.6 GB) though the window held every
//! record. Archives carry the extremes of each numeric column per block of
//! 1,024 documents (`<segment>.bounds`, `chronik_storage::column_bounds`), so
//! a range on a JSON number path is decided per segment before its column is
//! opened:
//! - every value of the segment inside the range, in the only column at that
//!   path, which every document has a value in (one byte read: the column's
//!   cardinality): the range matches every document;
//! - every value outside it, no document with several values there (the bounds
//!   hold first values), and no column of another type at that path (a date
//!   range also matches dates held as text): it matches none;
//! - otherwise, or without bounds (the hot index), the range runs as before.

use std::ops::Bound;

use tantivy::columnar::ColumnType;
use tantivy::directory::ManagedDirectory;
use tantivy::query::{AllScorer, ConstScorer, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, Score, SegmentReader, Term};

/// Per block of 1,024 documents, the lowest and highest value of column
/// `name` of type `column_type` from the segment's stored column bounds, or
/// `None` when it holds none for it (or none at all). Dates are whole seconds
/// in milliseconds, numbers as they are.
pub(crate) fn stored_bounds(
    directory: &ManagedDirectory,
    segment: &SegmentReader,
    name: &str,
    column_type: ColumnType,
) -> Option<Vec<(f64, f64)>> {
    let slice = chronik_storage::segment_files::open(directory, segment.segment_id(), chronik_storage::column_bounds::EXTENSION)?;
    let file = chronik_storage::column_bounds::ColumnBounds::open(slice)?;
    if file.max_doc != segment.max_doc() {
        return None;
    }
    let blocks = file.get(name, column_type)?;
    (blocks.len() == (segment.max_doc() as usize).div_ceil(1 << chronik_storage::column_bounds::BLOCK_SHIFT)).then_some(blocks)
}

/// `query`, a range on `range`'s field, decided from column bounds where it
/// can be ([`BoundedRange`]): ranges on a JSON path whose bounds are numbers
/// or dates. Other ranges are returned as they are.
pub fn bounded(query: Box<dyn Query>, range: &crate::api::RangeQueryDsl, schema: &tantivy::schema::Schema) -> Box<dyn Query> {
    let Some((field, clause)) = range.field_range.iter().next() else { return query };
    let Some(column) = crate::handlers::json_path_column(schema, field) else { return query };
    let Some((lower, upper)) = numeric_bounds(clause) else { return query };
    Box::new(BoundedRange { inner: query, column, lower, upper })
}

/// Integers past this are not exact as `f64`: no decision is taken there.
const EXACT: f64 = (1u64 << 53) as f64;

/// The clause's bounds as numbers: numbers as given, dates as epoch
/// milliseconds (as the range itself matches numbers). `None` when a bound is
/// neither, or not exact as `f64`.
pub(crate) fn numeric_bounds(clause: &crate::api::RangeClause) -> Option<(Bound<f64>, Bound<f64>)> {
    let value = |v: &serde_json::Value| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(crate::handlers::parse_es_date_millis).map(|ms| ms as f64))
            .filter(|f| f.abs() < EXACT)
    };
    let lower = match (&clause.gte, &clause.gt) {
        (Some(v), _) => Bound::Included(value(v)?),
        (None, Some(v)) => Bound::Excluded(value(v)?),
        (None, None) => Bound::Unbounded,
    };
    let upper = match (&clause.lte, &clause.lt) {
        (Some(v), _) => Bound::Included(value(v)?),
        (None, Some(v)) => Bound::Excluded(value(v)?),
        (None, None) => Bound::Unbounded,
    };
    Some((lower, upper))
}

/// A range on the JSON number path `column`, between `lower` and `upper`.
#[derive(Debug)]
pub struct BoundedRange {
    inner: Box<dyn Query>,
    column: String,
    lower: Bound<f64>,
    upper: Bound<f64>,
}

impl Clone for BoundedRange {
    fn clone(&self) -> Self {
        Self { inner: self.inner.box_clone(), column: self.column.clone(), lower: self.lower, upper: self.upper }
    }
}

impl BoundedRange {
    fn bounded_weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<BoundedWeight> {
        Ok(BoundedWeight {
            inner: self.inner.weight(enable_scoring)?,
            window: Window { column: self.column.clone(), lower: self.lower, upper: self.upper },
            directory: enable_scoring.searcher().map(|s| s.index().directory().clone()),
        })
    }
}

/// Whether the bounds of every segment of `searcher` decide `range` (it
/// matches every document there, or none): the query then never reads its
/// column, so a warm-up need not fetch it. A time window over a whole archive
/// is decided so, and its `Timestamp` column was still fetched whole for every
/// count (100 MB per archive of 62M records).
pub(crate) fn decided_everywhere(range: &crate::api::RangeQueryDsl, searcher: &tantivy::Searcher) -> bool {
    let schema = searcher.schema();
    let mut fields = range.field_range.iter();
    let (Some((field, clause)), None) = (fields.next(), fields.next()) else { return false };
    let Some(column) = crate::handlers::json_path_column(schema, field) else { return false };
    let Some((lower, upper)) = numeric_bounds(clause) else { return false };
    let window = Window { column, lower, upper };
    let directory = searcher.index().directory();
    searcher.segment_readers().iter().all(|segment| window.decide(directory, segment) != Decision::Run)
}

impl Query for BoundedRange {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.bounded_weight(enable_scoring)?))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

/// What a segment's bounds say of the range.
#[derive(Debug, PartialEq)]
enum Decision {
    All,
    None,
    Run,
}

struct BoundedWeight {
    inner: Box<dyn Weight>,
    window: Window,
    directory: Option<ManagedDirectory>,
}

impl BoundedWeight {
    fn decide(&self, reader: &SegmentReader) -> Decision {
        match &self.directory {
            Some(directory) => self.window.decide(directory, reader),
            None => Decision::Run,
        }
    }
}

/// The range: JSON number path `column`, between `lower` and `upper`.
struct Window {
    column: String,
    lower: Bound<f64>,
    upper: Bound<f64>,
}

impl Window {
    fn above_lower(&self, v: f64) -> bool {
        match self.lower {
            Bound::Included(b) => v >= b,
            Bound::Excluded(b) => v > b,
            Bound::Unbounded => true,
        }
    }

    fn below_upper(&self, v: f64) -> bool {
        match self.upper {
            Bound::Included(b) => v <= b,
            Bound::Excluded(b) => v < b,
            Bound::Unbounded => true,
        }
    }

    fn decide(&self, directory: &ManagedDirectory, reader: &SegmentReader) -> Decision {
        // The column dictionary only (held by an archive's hotcache).
        let Ok(handles) = reader.fast_fields().dynamic_column_handles(&self.column) else { return Decision::Run };
        if handles.is_empty() {
            return Decision::Run;
        }
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        let mut other = false;
        for handle in &handles {
            let column_type = handle.column_type();
            // A date's bound is its whole second: its value lies up to 999 ms above.
            let slack = match column_type {
                ColumnType::I64 | ColumnType::U64 | ColumnType::F64 => 0.0,
                ColumnType::DateTime => 999.0,
                _ => {
                    other = true;
                    continue;
                }
            };
            let Some(blocks) = stored_bounds(directory, reader, &self.column, column_type) else { return Decision::Run };
            for (l, h) in blocks {
                if l <= h {
                    lo = lo.min(l);
                    hi = hi.max(h + slack);
                }
            }
        }
        if other {
            return Decision::Run;
        }
        if lo > hi || !self.below_upper(lo) || !self.above_lower(hi) {
            // The bounds hold each document's first value: another value of
            // an array may be inside the range.
            let arrays = handles.iter().any(|h| cardinality(h) != Some(FULL) && cardinality(h) != Some(OPTIONAL));
            return if arrays { Decision::Run } else { Decision::None };
        }
        if lo.abs() >= EXACT || hi.abs() >= EXACT {
            return Decision::Run;
        }
        if handles.len() == 1 && self.above_lower(lo) && self.below_upper(hi) && cardinality(&handles[0]) == Some(FULL) {
            return Decision::All;
        }
        Decision::Run
    }
}

/// Tantivy's `Cardinality::Full` (every document has one value) and
/// `Cardinality::Optional` (at most one) as columns store them.
const FULL: u8 = 0;
const OPTIONAL: u8 = 1;

/// The column's cardinality: its first byte, read alone instead of the column.
fn cardinality(handle: &tantivy::columnar::DynamicColumnHandle) -> Option<u8> {
    handle.file_slice().read_bytes_slice(0..1).ok().map(|b| b.as_slice()[0])
}

impl Weight for BoundedWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(match self.decide(reader) {
            Decision::All if boost == 1.0 => Box::new(AllScorer::new(reader.max_doc())),
            Decision::All => Box::new(ConstScorer::new(AllScorer::new(reader.max_doc()), boost)),
            Decision::None => Box::new(EmptyScorer),
            Decision::Run => self.inner.scorer(reader, boost)?,
        })
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        match self.decide(reader) {
            Decision::All => Ok(reader.num_docs()),
            Decision::None => Ok(0),
            Decision::Run => self.inner.count(reader),
        }
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(reader, doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(field: &str, gte: serde_json::Value, lte: serde_json::Value) -> crate::api::RangeQueryDsl {
        serde_json::from_value(serde_json::json!({ field: {"gte": gte, "lte": lte} })).unwrap()
    }

    /// Archives decide ranges on a JSON number path from their bounds: a
    /// range covering the segment matches every document and one outside it
    /// none, neither opening the column; a partial range runs and agrees with
    /// the plain range. The column's first byte is its cardinality.
    #[test]
    fn json_number_ranges_are_decided_from_the_bounds() {
        let per = 5_000i64;
        let stamp = |o: i64| 1_758_585_600_000 + o * 7;
        let (_dir, readers) = crate::test_archives::archives(1, per, |o| {
            let mut v = serde_json::json!({"Timestamp": stamp(o), "Body": "x"});
            if o % 2 == 0 {
                v["sometimes"] = serde_json::json!(o);
            }
            v["codes"] = serde_json::json!([200, if o % 100 == 0 { 503 } else { 204 }]);
            v
        });
        let searcher = readers[0].searcher();
        let schema = searcher.schema().clone();
        let count = |dsl: &crate::api::RangeQueryDsl| {
            let built = crate::handlers::build_tantivy_query(&crate::api::QueryDsl::Range(dsl.clone()), &schema, None).unwrap();
            let bounded = built
                .downcast_ref::<BoundedRange>()
                .expect("wrapped")
                .bounded_weight(EnableScoring::disabled_from_searcher(&searcher))
                .unwrap();
            let decisions: Vec<Decision> = searcher.segment_readers().iter().map(|r| bounded.decide(r)).collect();
            (searcher.search(&*built, &tantivy::collector::Count).unwrap(), decisions)
        };
        let (n, d) = count(&range("Timestamp", stamp(0).into(), stamp(per).into()));
        assert_eq!(n, per as usize);
        assert!(d.iter().all(|x| *x == Decision::All), "{:?}", d);
        let (n, d) = count(&range("Timestamp", "2025-09-24".into(), "2025-09-25".into()));
        assert_eq!(n, 0);
        assert!(d.iter().all(|x| *x == Decision::None), "{:?}", d);
        let (n, d) = count(&range("Timestamp", stamp(1_000).into(), stamp(1_999).into()));
        assert_eq!(n, 1_000);
        assert!(d.iter().any(|x| *x == Decision::Run), "{:?}", d);
        // A covering range on a column not every document has runs.
        let (n, d) = count(&range("sometimes", 0.into(), per.into()));
        assert_eq!(n, (per / 2) as usize);
        assert!(d.iter().all(|x| *x == Decision::Run), "{:?}", d);
        // The bounds hold each document's first value: an array's other
        // values may match where no first one does.
        let (n, _) = count(&range("codes", 500.into(), 599.into()));
        assert_eq!(n, (per / 100) as usize);
        // Cardinality, as Tantivy reads it.
        for r in searcher.segment_readers() {
            for (path, full) in [("_json.Timestamp", true), ("_json.sometimes", false)] {
                let h = &r.fast_fields().dynamic_column_handles(path).unwrap()[0];
                assert_eq!(cardinality(h), Some(if full { FULL } else { OPTIONAL }), "{path}");
                let opened = match h.open().unwrap() {
                    tantivy::columnar::DynamicColumn::I64(c) => c.get_cardinality(),
                    tantivy::columnar::DynamicColumn::U64(c) => c.get_cardinality(),
                    other => panic!("{other:?}"),
                };
                assert_eq!(opened.is_full(), full, "{path}");
            }
        }
    }
}
