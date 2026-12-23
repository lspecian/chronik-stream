//! Elasticsearch `sort`: ordering hits by record fields and JSON paths.
//!
//! Up to v2.20.1 a request's `sort` was parsed and then ignored: every search
//! answered in relevance order, so `"sort": [{"offset": "asc"}]` returned the
//! newest records instead of the first ones. Now each source (an archive, a
//! hot partition, a REST index) collects its top `from + size` by the sort
//! keys from the fields' columns, every hit carries its `sort` values (as in
//! Elasticsearch), and the node and cluster merges order hits by them.
//!
//! - A key is `_score`, `_doc` (record order: offset, ascending), a record
//!   field (`offset`, `timestamp`, `partition`) or a path in the record's JSON
//!   value (`status`, `user.name`; `x.keyword` means `x`). Order defaults to
//!   ascending, descending for `_score`; a hit without a value sorts last in
//!   either direction.
//! - Timestamps compare, and are reported, in milliseconds.
//! - A JSON path holding numbers sorts numerically; one holding only strings
//!   lexicographically; numbers before strings where a path holds both.
//! - Equal keys fall back to the usual order (`ranking::hit_order`).

use std::cmp::Ordering;

use serde_json::Value;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::{Column, DynamicColumn, StrColumn};
use tantivy::query::Query;
use tantivy::{DocAddress, DocId, Score, Searcher, SegmentReader};

use crate::api::{SortClause, SortOrder, SortOrderSpec};
use crate::corpus_stats::CorpusStats;

#[derive(Clone, Debug, PartialEq)]
pub enum SortField {
    Score,
    Field(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub field: SortField,
    pub desc: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortSpec {
    pub keys: Vec<SortKey>,
    /// The values of the first key every hit must have (both ends included),
    /// from the query's `range`s on that field: blocks without any are not
    /// searched for matches.
    pub window: Option<(f64, f64)>,
}

impl SortSpec {
    /// The request's sort, with the window its query sets on the first key.
    pub fn of_request(request: &crate::api::SearchRequest) -> Option<Self> {
        let mut spec = Self::of(request.sort.as_deref())?;
        if let (SortField::Field(field), Some(query)) = (&spec.keys[0].field, &request.query) {
            spec.window = required_range(query, field);
        }
        Some(spec)
    }

    /// The request's sort; `None` when it has none, or sorts by relevance
    /// alone (the order every search already answers in).
    pub fn of(sort: Option<&[SortClause]>) -> Option<Self> {
        let mut keys = Vec::new();
        for clause in sort.unwrap_or_default() {
            match clause {
                SortClause::Field(name) => keys.push(key(name, None)),
                SortClause::Object(map) => {
                    let mut entries: Vec<_> = map.iter().collect();
                    entries.sort_by(|a, b| a.0.cmp(b.0));
                    for (name, spec) in entries {
                        let order = match spec {
                            SortOrderSpec::Order(o) => Some(o.clone()),
                            SortOrderSpec::Options { order } => order.clone(),
                        };
                        keys.push(key(name, order));
                    }
                }
            }
        }
        let relevance = keys.is_empty() || (keys.len() == 1 && keys[0] == SortKey { field: SortField::Score, desc: true });
        (!relevance).then_some(SortSpec { keys, window: None })
    }

    /// Whether any key needs relevance scores.
    pub fn scores(&self) -> bool {
        self.keys.iter().any(|k| k.field == SortField::Score)
    }

    /// Whether the first key sorts descending.
    pub fn first_desc(&self) -> bool {
        self.keys[0].desc
    }

    /// Whether the first key is the record timestamp (which an archive's
    /// catalogue entry bounds).
    pub fn first_is_record_time(&self) -> bool {
        matches!(&self.keys[0].field, SortField::Field(name) if TIMESTAMP_COLUMNS.contains(&name.as_str()))
    }

    /// The order of two hits' `sort` values.
    pub fn compare(&self, a: &[Value], b: &[Value]) -> Ordering {
        for (i, k) in self.keys.iter().enumerate() {
            let o = compare_values(a.get(i).unwrap_or(&Value::Null), b.get(i).unwrap_or(&Value::Null), k.desc);
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    }
}

/// The numeric range every match of `query` has its `field` in: the `range`s
/// on it at the top level or under a bool's `must` and `filter`, together.
fn required_range(query: &crate::api::QueryDsl, field: &str) -> Option<(f64, f64)> {
    use crate::api::QueryDsl;
    use std::ops::Bound;
    fn visit(query: &QueryDsl, field: &str, window: &mut (f64, f64)) {
        match query {
            QueryDsl::Range(range) => {
                let Some((lower, upper)) = range.field_range.get(field).and_then(crate::range_filter::numeric_bounds) else { return };
                if let Bound::Included(v) | Bound::Excluded(v) = lower {
                    window.0 = window.0.max(v);
                }
                if let Bound::Included(v) | Bound::Excluded(v) = upper {
                    window.1 = window.1.min(v);
                }
            }
            QueryDsl::Bool(b) => b.must.iter().chain(&b.filter).for_each(|q| visit(q, field, window)),
            _ => {}
        }
    }
    let mut window = (f64::NEG_INFINITY, f64::INFINITY);
    visit(query, field, &mut window);
    (window != (f64::NEG_INFINITY, f64::INFINITY)).then_some(window)
}

fn key(name: &str, order: Option<SortOrder>) -> SortKey {
    let desc = |default: bool| order.map_or(default, |o| matches!(o, SortOrder::Desc));
    match name {
        "_score" => SortKey { field: SortField::Score, desc: desc(true) },
        "_doc" => SortKey { field: SortField::Field("offset".into()), desc: desc(false) },
        _ => SortKey { field: SortField::Field(name.strip_suffix(".keyword").unwrap_or(name).to_string()), desc: desc(false) },
    }
}

/// Missing (`null`) last in both directions; numbers before strings.
fn compare_values(a: &Value, b: &Value, desc: bool) -> Ordering {
    let rank = |v: &Value| match v {
        Value::Null => 2,
        Value::String(_) => 1,
        _ => 0,
    };
    match (rank(a), rank(b)) {
        (2, 2) => return Ordering::Equal,
        (2, _) => return Ordering::Greater,
        (_, 2) => return Ordering::Less,
        _ => {}
    }
    let base = match (a, b) {
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::String(_), _) => Ordering::Greater,
        (_, Value::String(_)) => Ordering::Less,
        _ => number(a).total_cmp(&number(b)),
    };
    if desc {
        base.reverse()
    } else {
        base
    }
}

fn number(v: &Value) -> f64 {
    match v {
        Value::Bool(b) => f64::from(u8::from(*b)),
        _ => v.as_f64().unwrap_or(f64::NAN),
    }
}

/// A sort key's column in one segment.
enum Accessor {
    Score,
    I64(Column<i64>),
    U64(Column<u64>),
    F64(Column<f64>),
    Date(Column<tantivy::DateTime>),
    Bool(Column<bool>),
    Str(StrColumn),
    Missing,
}

/// A value inside one segment: strings as their ordinal (ordinals of one
/// column are in lexicographic order), turned into text for the hits kept.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SegValue {
    Num(f64),
    Ord(u64),
    Missing,
}

fn compare_seg(a: SegValue, b: SegValue, desc: bool) -> Ordering {
    let base = match (a, b) {
        (SegValue::Missing, SegValue::Missing) => return Ordering::Equal,
        (SegValue::Missing, _) => return Ordering::Greater,
        (_, SegValue::Missing) => return Ordering::Less,
        (SegValue::Num(x), SegValue::Num(y)) => x.total_cmp(&y),
        (SegValue::Ord(x), SegValue::Ord(y)) => x.cmp(&y),
        (SegValue::Num(_), SegValue::Ord(_)) => Ordering::Less,
        (SegValue::Ord(_), SegValue::Num(_)) => Ordering::Greater,
    };
    if desc {
        base.reverse()
    } else {
        base
    }
}

/// The column `name` means in `schema`: a field of that name with a column
/// (a REST index's own fields), else what aggregations resolve it to (record
/// fields of archives and hot partitions, JSON paths).
fn column_name(schema: &tantivy::schema::Schema, name: &str) -> String {
    if let Ok(f) = schema.get_field(name) {
        if schema.get_field_entry(f).is_fast() {
            return name.to_string();
        }
    }
    crate::topic_aggs::resolve_agg_field(schema, name)
}

const TIMESTAMP_COLUMNS: [&str; 2] = ["_ts", "timestamp"];

fn accessor(segment: &SegmentReader, schema: &tantivy::schema::Schema, key: &SortKey) -> Accessor {
    let SortField::Field(name) = &key.field else {
        return Accessor::Score;
    };
    let column = column_name(schema, name);
    let handles = segment.fast_fields().dynamic_column_handles(&column).unwrap_or_default();
    // Numbers first, then strings, then booleans.
    let preference = |t: tantivy::columnar::ColumnType| {
        use tantivy::columnar::ColumnType::*;
        match t {
            I64 | U64 | F64 | DateTime => 0,
            Str => 1,
            Bool => 2,
            _ => 3,
        }
    };
    let Some(handle) = handles.iter().filter(|h| preference(h.column_type()) < 3).min_by_key(|h| preference(h.column_type())) else {
        return Accessor::Missing;
    };
    match handle.open() {
        Ok(DynamicColumn::I64(c)) => Accessor::I64(c),
        Ok(DynamicColumn::U64(c)) => Accessor::U64(c),
        Ok(DynamicColumn::F64(c)) => Accessor::F64(c),
        Ok(DynamicColumn::DateTime(c)) => Accessor::Date(c),
        Ok(DynamicColumn::Bool(c)) => Accessor::Bool(c),
        Ok(DynamicColumn::Str(c)) => Accessor::Str(c),
        _ => Accessor::Missing,
    }
}

struct SortCollector {
    spec: std::sync::Arc<SortSpec>,
    limit: usize,
    /// The first key of the worst hit of a page other sources already hold
    /// (another archive, the hot index): a document whose first key sorts
    /// strictly after it cannot place.
    floor: Option<f64>,
    /// The index's files, where archived segments keep their column bounds.
    directory: tantivy::directory::ManagedDirectory,
}

struct SortSegment {
    spec: std::sync::Arc<SortSpec>,
    limit: usize,
    ord: tantivy::SegmentOrdinal,
    /// Per key: its column.
    accessors: Vec<Accessor>,
    held: Vec<(Vec<SegValue>, Score, DocId)>,
    /// Bounds of the first key, when it is numeric ([`KeyBounds`]).
    bounds: Option<std::sync::Arc<KeyBounds>>,
    /// The first key of the worst hit of a full page, as of the last trim
    /// (it only improves, so a stale one is a safe bound).
    worst: Option<SegValue>,
    /// See [`SortCollector::floor`].
    floor: Option<f64>,
}

impl SortSegment {
    fn value(&self, i: usize, doc: DocId, score: Score) -> SegValue {
        let num = |x: f64| SegValue::Num(x);
        match &self.accessors[i] {
            Accessor::Score => num(f64::from(score)),
            Accessor::I64(c) => c.first(doc).map_or(SegValue::Missing, |v| num(v as f64)),
            Accessor::U64(c) => c.first(doc).map_or(SegValue::Missing, |v| num(v as f64)),
            Accessor::F64(c) => c.first(doc).map_or(SegValue::Missing, num),
            Accessor::Date(c) => c.first(doc).map_or(SegValue::Missing, |v| num(v.into_timestamp_millis() as f64)),
            Accessor::Bool(c) => c.first(doc).map_or(SegValue::Missing, |v| num(f64::from(u8::from(v)))),
            Accessor::Str(c) => c.ords().first(doc).map_or(SegValue::Missing, SegValue::Ord),
            Accessor::Missing => SegValue::Missing,
        }
    }

    fn compare(&self, a: &(Vec<SegValue>, Score, DocId), b: &(Vec<SegValue>, Score, DocId)) -> Ordering {
        for (i, k) in self.spec.keys.iter().enumerate() {
            let o = compare_seg(a.0[i], b.0[i], k.desc);
            if o != Ordering::Equal {
                return o;
            }
        }
        a.2.cmp(&b.2)
    }

    fn trim(&mut self) {
        let mut held = std::mem::take(&mut self.held);
        held.sort_by(|a, b| self.compare(a, b));
        held.truncate(self.limit);
        if held.len() == self.limit {
            self.worst = held.last().map(|h| h.0[0]);
        }
        self.held = held;
    }

    /// The query's window on the first key, where every document has exactly
    /// one value of it: only then do the bounds, which hold first values of
    /// one type, cover all a `range` can match.
    fn window(&self) -> Option<(f64, f64)> {
        use tantivy::columnar::Cardinality::Full;
        let full = match &self.accessors[0] {
            Accessor::I64(c) => c.get_cardinality() == Full,
            Accessor::U64(c) => c.get_cardinality() == Full,
            Accessor::F64(c) => c.get_cardinality() == Full,
            Accessor::Date(c) => c.get_cardinality() == Full,
            _ => false,
        };
        self.spec.window.filter(|_| full)
    }

    /// The first-key value a document must reach (tie or beat) to place: the
    /// better of the worst hit of this segment's full page and the floor
    /// other sources set. `None` while nothing rules a value out.
    fn threshold(&mut self) -> Option<f64> {
        let own = if self.held.len() >= self.limit {
            if self.worst.is_none() {
                self.trim();
            }
            match self.worst {
                Some(SegValue::Num(w)) => Some(w),
                _ => None,
            }
        } else {
            None
        };
        let desc = self.spec.keys[0].desc;
        match (own, self.floor) {
            (Some(a), Some(b)) => Some(if desc { a.max(b) } else { a.min(b) }),
            (a, b) => a.or(b),
        }
    }
}

impl Collector for SortCollector {
    type Fruit = Vec<(Vec<Value>, Score, DocAddress)>;
    type Child = SortSegment;

    fn for_segment(&self, ord: tantivy::SegmentOrdinal, segment: &SegmentReader) -> tantivy::Result<Self::Child> {
        // Every segment of an index shares its schema; columns are per segment.
        let schema = segment.schema();
        let accessors: Vec<Accessor> = self.spec.keys.iter().map(|k| accessor(segment, schema, k)).collect();
        let bounds = match (&self.spec.keys[0].field, accessors.first()) {
            (SortField::Field(name), Some(acc)) => {
                KeyBounds::of(segment, Some(&self.directory), &column_name(schema, name), acc)
            }
            _ => None,
        };
        Ok(SortSegment {
            spec: self.spec.clone(),
            limit: self.limit,
            ord,
            accessors,
            held: Vec::new(),
            bounds,
            worst: None,
            floor: self.floor,
        })
    }

    fn requires_scoring(&self) -> bool {
        self.spec.scores()
    }

    /// Blocks the query's own range on the key rules out are left out, and
    /// while blocks hold no match they are taken in runs of twice as many,
    /// each read in document order: opening the query on every block going
    /// backwards, to search from there to the segment's end for a match that
    /// is not there, took 3 s for the last minute of 21M records, oldest first
    /// (#252).
    ///
    /// Reads the matches block by block (1,024 documents), the block whose
    /// first-key bound is best first ([`KeyBounds`]), and stops at the first
    /// block none of whose documents can reach the threshold: every block
    /// after it in that order is worse still. In an archive kept newest first
    /// a descending timestamp sort reads its first blocks, in document order;
    /// an ascending one starts from the last blocks instead of reading the
    /// whole segment to reach them. Without bounds (a string or score key),
    /// every match in document order.
    fn collect_segment(
        &self,
        weight: &dyn tantivy::query::Weight,
        ord: tantivy::SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Fruit> {
        use tantivy::DocSet as _;
        let mut child = self.for_segment(ord, segment)?;
        let alive = segment.alive_bitset();
        let scores = self.requires_scoring();
        let keep = |child: &mut SortSegment, doc: DocId, scorer: &mut Box<dyn tantivy::query::Scorer>| {
            if !alive.is_some_and(|a| a.is_deleted(doc)) {
                child.collect(doc, if scores { scorer.score() } else { 0.0 });
            }
        };
        let Some(bounds) = child.bounds.clone() else {
            let mut scorer = weight.scorer(segment, 1.0)?;
            let mut doc = scorer.doc();
            while doc != tantivy::TERMINATED {
                keep(&mut child, doc, &mut scorer);
                doc = scorer.advance();
            }
            return Ok(child.harvest());
        };
        let desc = self.spec.keys[0].desc;
        // The scorer, and the document it was last positioned at or before:
        // every match from there up to its current document has been read.
        let mut cursor: Option<(Box<dyn tantivy::query::Scorer>, DocId)> = None;
        let window = child.window();
        let mut order = bounds
            .order(desc)
            .iter()
            .copied()
            .filter(|&block| window.is_none_or(|w| bounds.block_overlaps(block, w)))
            .peekable();
        let mut run_length = 1;
        let mut run: Vec<u32> = Vec::new();
        loop {
            let threshold = child.threshold();
            let reaches = |block: &u32| threshold.is_none_or(|t| bounds.block_can_reach(*block, t, desc));
            run.clear();
            while run.len() < run_length {
                let Some(block) = order.next_if(reaches) else { break };
                run.push(block);
            }
            if run.is_empty() {
                break;
            }
            run.sort_unstable();
            let mut matched = false;
            for &block in &run {
                // Within the run too: its earlier blocks may have filled the page.
                if child.threshold().is_some_and(|t| !bounds.block_can_reach(block, t, desc)) {
                    continue;
                }
                let start = block << BOUND_BLOCK_SHIFT;
                let end = start.saturating_add(1 << BOUND_BLOCK_SHIFT);
                if cursor.as_ref().is_none_or(|(_, from)| *from > start) {
                    #[cfg(test)]
                    tests::SCORERS.with(|n| n.set(n.get() + 1));
                    cursor = Some((weight.scorer(segment, 1.0)?, start));
                }
                let (scorer, from) = cursor.as_mut().expect("set above");
                *from = start;
                let mut doc = scorer.doc();
                if doc < start {
                    doc = scorer.seek(start);
                }
                while doc < end {
                    matched = true;
                    keep(&mut child, doc, scorer);
                    doc = scorer.advance();
                }
            }
            if !matched {
                run_length *= 2;
            }
        }
        Ok(child.harvest())
    }

    fn merge_fruits(&self, fruits: Vec<Self::Fruit>) -> tantivy::Result<Self::Fruit> {
        let mut all: Self::Fruit = fruits.into_iter().flatten().collect();
        all.sort_by(|a, b| self.spec.compare(&a.0, &b.0).then(a.2.cmp(&b.2)));
        all.truncate(self.limit);
        Ok(all)
    }
}

impl SegmentCollector for SortSegment {
    type Fruit = Vec<(Vec<Value>, Score, DocAddress)>;

    fn collect(&mut self, doc: DocId, score: Score) {
        #[cfg(test)]
        tests::COLLECTED.with(|n| n.set(n.get() + 1));
        let first = self.value(0, doc, score);
        if let Some(floor) = self.floor {
            if compare_seg(first, SegValue::Num(floor), self.spec.keys[0].desc) == Ordering::Greater {
                return;
            }
        }
        let values = std::iter::once(first).chain((1..self.spec.keys.len()).map(|i| self.value(i, doc, score))).collect();
        self.held.push((values, score, doc));
        if self.held.len() >= self.limit.saturating_mul(2).max(64) {
            self.trim();
        }
    }

    fn harvest(mut self) -> Self::Fruit {
        self.trim();
        let mut text = String::new();
        let held = std::mem::take(&mut self.held);
        held.into_iter()
            .map(|(values, score, doc)| {
                let values = values
                    .into_iter()
                    .enumerate()
                    .map(|(i, v)| match (v, &self.accessors[i]) {
                        (SegValue::Num(x), _) => json_number(x),
                        (SegValue::Ord(o), Accessor::Str(c)) => {
                            text.clear();
                            match c.ord_to_str(o, &mut text) {
                                Ok(true) => Value::String(text.clone()),
                                _ => Value::Null,
                            }
                        }
                        _ => Value::Null,
                    })
                    .collect();
                (values, score, DocAddress::new(self.ord, doc))
            })
            .collect()
    }
}

/// Documents per block of [`KeyBounds`].
const BOUND_BLOCK_SHIFT: u32 = chronik_storage::column_bounds::BLOCK_SHIFT;

/// For a numeric first sort key in one segment: per block of 1,024
/// documents, the lowest and highest value in it. Blocks are read best bound
/// first, and once a page is held (or other sources set a floor) the first
/// block whose bound cannot reach the worst hit ends the segment. In an
/// archive kept newest first, a sort on a timestamp stops within the first
/// blocks instead of reading every match (Q70 of SearchBench read all 8.8M
/// records matching `error` to keep 100), in either direction.
///
/// Made from the per-block extremes the archive carries
/// (`chronik_storage::column_bounds`), or, for an archive written before them
/// and the hot index, from one pass over the column.
struct KeyBounds {
    /// Per block, its lowest and highest value (`(+inf, -inf)` for a block
    /// with none: it holds only documents missing the key, which sort last).
    blocks: Box<[(f64, f64)]>,
    /// The blocks best first for a descending and an ascending sort, made
    /// when first needed.
    desc_order: std::sync::OnceLock<Box<[u32]>>,
    asc_order: std::sync::OnceLock<Box<[u32]>>,
}

impl KeyBounds {
    /// From per-block `(lowest, highest)` values.
    fn from_blocks(blocks: Vec<(f64, f64)>) -> Self {
        Self {
            blocks: blocks.into(),
            desc_order: Default::default(),
            asc_order: Default::default(),
        }
    }

    /// The best value any document of `block` can have.
    #[inline]
    fn best(&self, block: u32, desc: bool) -> f64 {
        let (lo, hi) = self.blocks[block as usize];
        if desc {
            hi
        } else {
            lo
        }
    }

    /// Whether a document of `block` can sort before, or tie with,
    /// `threshold` on the first key. Ties may still win on later keys, so
    /// only a strictly worse bound rules a block out.
    #[inline]
    fn block_can_reach(&self, block: u32, threshold: f64, desc: bool) -> bool {
        let best = self.best(block, desc);
        if desc {
            best.total_cmp(&threshold) != Ordering::Less
        } else {
            best.total_cmp(&threshold) != Ordering::Greater
        }
    }

    /// Whether `block` can hold a value between `lo` and `hi`.
    fn block_overlaps(&self, block: u32, (lo, hi): (f64, f64)) -> bool {
        let (lowest, highest) = self.blocks[block as usize];
        lowest <= hi && highest >= lo
    }

    /// The blocks, best bound first; equal bounds in document order.
    fn order(&self, desc: bool) -> &[u32] {
        let cell = if desc { &self.desc_order } else { &self.asc_order };
        cell.get_or_init(|| {
            let mut order: Vec<u32> = (0..self.blocks.len() as u32).collect();
            order.sort_by(|&a, &b| {
                let o = self.best(a, desc).total_cmp(&self.best(b, desc));
                if desc { o.reverse() } else { o }.then(a.cmp(&b))
            });
            order.into()
        })
    }

    /// The bounds of a segment's key column; `None` when the key is not
    /// numeric or holds NaN. An archived segment's are made once (an archive
    /// never changes once written, so its segment id identifies them) and
    /// dropped with the archive ([`forget_segments`]).
    fn of(
        segment: &SegmentReader,
        directory: Option<&tantivy::directory::ManagedDirectory>,
        column: &str,
        acc: &Accessor,
    ) -> Option<std::sync::Arc<Self>> {
        use std::sync::Arc;
        use tantivy::columnar::DynamicColumn;
        let dynamic = match acc {
            Accessor::I64(c) => DynamicColumn::I64(c.clone()),
            Accessor::U64(c) => DynamicColumn::U64(c.clone()),
            Accessor::F64(c) => DynamicColumn::F64(c.clone()),
            Accessor::Date(c) => DynamicColumn::DateTime(c.clone()),
            Accessor::Bool(c) => DynamicColumn::Bool(c.clone()),
            Accessor::Score | Accessor::Str(_) | Accessor::Missing => return None,
        };
        let make = || -> Option<Arc<Self>> {
            let blocks = (segment.max_doc() as usize).div_ceil(1 << BOUND_BLOCK_SHIFT);
            let stored = directory
                .and_then(|d| chronik_storage::segment_files::open(d, segment.segment_id(), chronik_storage::column_bounds::EXTENSION))
                .and_then(|slice| {
                    let file = chronik_storage::column_bounds::ColumnBounds::open(slice)?;
                    if file.max_doc != segment.max_doc() {
                        return None;
                    }
                    file.get(column, dynamic.column_type()).filter(|b| b.len() == blocks)
                });
            #[cfg(test)]
            if stored.is_some() {
                tests::STORED_BOUNDS.with(|n| n.set(n.get() + 1));
            }
            let extremes = stored.or_else(|| chronik_storage::column_bounds::block_extremes(&dynamic, segment.max_doc()))?;
            Some(Arc::new(Self::from_blocks(extremes)))
        };
        if !directory.is_some_and(|d| chronik_storage::segment_files::is_archived(d, segment.segment_id())) {
            // A hot partition's segments are replaced every commit.
            return make();
        }
        let key = (segment.segment_id(), column.to_string());
        {
            let mut guard = bounds_cache().lock().unwrap();
            let (map, tick) = &mut *guard;
            *tick += 1;
            if let Some((bounds, used)) = map.get_mut(&key) {
                *used = *tick;
                return bounds.clone();
            }
        }
        let bounds = make();
        let mut guard = bounds_cache().lock().unwrap();
        let (map, tick) = &mut *guard;
        if map.len() >= BOUND_SEGMENTS {
            // Archives closed while a search still held them never reach
            // `forget_segments`: the least recently used half goes.
            let mut uses: Vec<u64> = map.values().map(|(_, used)| *used).collect();
            let (_, median, _) = uses.select_nth_unstable(map.len() / 2);
            let median = *median;
            map.retain(|_, (_, used)| *used > median);
        }
        map.insert(key, (bounds.clone(), *tick));
        bounds
    }
}

/// Segment and column pairs whose bounds are kept at most (~60 KB each for a
/// 3.8M-document archive).
const BOUND_SEGMENTS: usize = 2048;

type BoundsCache =
    std::sync::Mutex<(std::collections::HashMap<(tantivy::index::SegmentId, String), (Option<std::sync::Arc<KeyBounds>>, u64)>, u64)>;

fn bounds_cache() -> &'static BoundsCache {
    static CACHE: std::sync::OnceLock<BoundsCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Drops the cached sort bounds of these segments (their archive was closed).
pub(crate) fn forget_segments(ids: &[tantivy::index::SegmentId]) {
    bounds_cache().lock().unwrap().0.retain(|(id, _), _| !ids.contains(id));
}

fn json_number(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9.0e15 {
        Value::from(x as i64)
    } else {
        serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
    }
}

/// Whether a sorted search of `searcher` reads its matches block by block in
/// every segment (its first key is a numeric column, which has bounds): it
/// then seeks to the few blocks that can place and reads only their
/// postings. A string or score key reads every match.
pub fn reads_by_block(spec: &SortSpec, searcher: &Searcher) -> bool {
    if !matches!(spec.keys[0].field, SortField::Field(_)) {
        return false;
    }
    let schema = searcher.schema();
    searcher.segment_readers().iter().all(|segment| {
        matches!(
            accessor(segment, schema, &spec.keys[0]),
            Accessor::I64(_) | Accessor::U64(_) | Accessor::F64(_) | Accessor::Date(_) | Accessor::Bool(_)
        )
    })
}

/// The top `limit` documents of `query` in `spec` order, with each one's sort
/// values (and its score, when a key needs scores), the best first.
pub fn top_sorted(
    searcher: &Searcher,
    query: &dyn Query,
    spec: &SortSpec,
    limit: usize,
    stats: Option<&CorpusStats>,
) -> tantivy::Result<Vec<(Vec<Value>, Score, DocAddress)>> {
    top_sorted_within(searcher, query, spec, limit, stats, None)
}

/// [`top_sorted`] for a source whose hits merge with a page other sources
/// already hold: `floor` is the first sort key of that page's worst
/// (`limit`-th) hit, and only documents that tie or beat it are collected.
pub fn top_sorted_within(
    searcher: &Searcher,
    query: &dyn Query,
    spec: &SortSpec,
    limit: usize,
    stats: Option<&CorpusStats>,
    floor: Option<f64>,
) -> tantivy::Result<Vec<(Vec<Value>, Score, DocAddress)>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let collector = SortCollector {
        spec: std::sync::Arc::new(spec.clone()),
        limit,
        floor: floor.filter(|f| f.is_finite()),
        directory: searcher.index().directory().clone(),
    };
    crate::ranking::search_scored(searcher, query, &collector, stats)
}

/// The first sort key of the `limit`-th best of `hits` (distinct records),
/// when it is a number: what another source's document must tie or beat to
/// place ([`top_sorted_within`]). `None` with fewer hits, or a string key.
pub fn floor_of(hits: &[crate::api::Hit], spec: &SortSpec, limit: usize) -> Option<f64> {
    if limit == 0 || hits.len() < limit {
        return None;
    }
    let mut values: Vec<&[Value]> = Vec::with_capacity(hits.len());
    let mut seen = std::collections::HashSet::with_capacity(hits.len());
    for h in hits {
        let record = (&h._index, h._source.get("partition").and_then(Value::as_i64), h._source.get("offset").and_then(Value::as_i64));
        // A record two sources both returned counts once (hits without a
        // partition and offset, from a REST index, each count).
        if record.1.is_some() && record.2.is_some() && !seen.insert(record) {
            continue;
        }
        values.push(h.sort.as_deref()?);
    }
    if values.len() < limit {
        return None;
    }
    values.select_nth_unstable_by(limit - 1, |a, b| spec.compare(a, b));
    match values[limit - 1].first()? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(v: Value) -> Option<SortSpec> {
        let clauses: Vec<SortClause> = serde_json::from_value(v).unwrap();
        SortSpec::of(Some(&clauses))
    }

    #[test]
    fn clauses_parse_with_elasticsearch_defaults() {
        assert_eq!(spec(json!([])), None);
        assert_eq!(spec(json!(["_score"])), None, "relevance alone is the default order");
        assert_eq!(spec(json!([{"_score": "desc"}])), None);
        let s = spec(json!(["offset", {"timestamp": "desc"}, {"level.keyword": {"order": "asc"}}, "_doc", {"_score": {"order": "asc"}}])).unwrap();
        let keys: Vec<(SortField, bool)> = s.keys.into_iter().map(|k| (k.field, k.desc)).collect();
        assert_eq!(
            keys,
            vec![
                (SortField::Field("offset".into()), false),
                (SortField::Field("timestamp".into()), true),
                (SortField::Field("level".into()), false),
                (SortField::Field("offset".into()), false),
                (SortField::Score, false),
            ]
        );
    }

    #[test]
    fn missing_values_sort_last_in_both_directions() {
        for desc in [false, true] {
            let s = SortSpec { keys: vec![SortKey { field: SortField::Field("x".into()), desc }], window: None };
            let mut v = vec![vec![json!(null)], vec![json!(3)], vec![json!("b")], vec![json!(1)], vec![json!("a")]];
            v.sort_by(|a, b| s.compare(a, b));
            let want = if desc {
                vec![json!("b"), json!("a"), json!(3), json!(1), json!(null)]
            } else {
                vec![json!(1), json!(3), json!("a"), json!("b"), json!(null)]
            };
            assert_eq!(v.into_iter().map(|x| x[0].clone()).collect::<Vec<_>>(), want, "desc={desc}");
        }
    }

    /// The collector returns exactly the documents and values of sorting
    /// every matching document by hand, over several segments, for record
    /// fields, JSON numbers, JSON strings and a path some documents lack.
    #[test]
    fn sorted_collection_matches_sorting_every_document() {
        use tantivy::schema::{Schema, FAST, INDEXED, STORED};
        let mut sb = Schema::builder();
        let ts = sb.add_date_field(
            "_ts",
            tantivy::schema::DateOptions::from(INDEXED | STORED | FAST).set_precision(tantivy::schema::DateTimePrecision::Milliseconds),
        );
        let off = sb.add_i64_field("_offset", INDEXED | STORED | FAST);
        let json = sb.add_json_field(chronik_storage::json_index::JSON_FIELD, chronik_storage::json_index::json_field_options());
        let index = tantivy::Index::create_in_ram(sb.build());
        let mut w: tantivy::IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        // Each commit must stay its own segment: a background merge finishing first
        // would leave one and the multi-segment case untested (CI caught it so).
        w.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
        let mut rows: Vec<(i64, i64, Option<i64>, String)> = Vec::new(); // offset, timestamp (ms), status, level
        for o in 0..1_200i64 {
            let stamp = 1_000_000 + (o * 7919) % 97;
            let status = (o % 5 != 0).then_some((o * 31) % 600);
            let level = ["error", "info", "warn", "debug"][(o % 4) as usize].to_string();
            let mut d = tantivy::TantivyDocument::new();
            d.add_date(ts, tantivy::DateTime::from_timestamp_millis(stamp));
            d.add_i64(off, o);
            let mut obj = std::collections::BTreeMap::new();
            if let Some(s) = status {
                obj.insert("status".to_string(), tantivy::schema::OwnedValue::I64(s));
            }
            obj.insert("level".to_string(), tantivy::schema::OwnedValue::Str(level.clone()));
            d.add_object(json, obj);
            w.add_document(d).unwrap();
            rows.push((o, stamp, status, level));
            if o % 300 == 299 {
                w.commit().unwrap();
            }
        }
        w.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        assert!(searcher.segment_readers().len() > 1);
        let offset_of = |a: DocAddress| {
            let col = searcher.segment_reader(a.segment_ord).fast_fields().i64("_offset").unwrap();
            col.first(a.doc_id).unwrap()
        };
        for (sort, limit) in [
            (json!([{"status": "desc"}, "offset"]), 50),
            (json!([{"status": "asc"}, {"offset": "desc"}]), 1_000),
            (json!([{"level.keyword": "asc"}, {"timestamp": "desc"}, "offset"]), 37),
            (json!([{"timestamp": "asc"}, {"offset": "desc"}]), 200),
            (json!(["_doc"]), 10),
        ] {
            let s = spec(sort.clone()).unwrap();
            let got = top_sorted(&searcher, &tantivy::query::AllQuery, &s, limit, None).unwrap();
            let value = |r: &(i64, i64, Option<i64>, String), field: &SortField| -> Value {
                match field {
                    SortField::Field(f) if f == "offset" => json!(r.0),
                    SortField::Field(f) if f == "timestamp" => json!(r.1),
                    SortField::Field(f) if f == "status" => r.2.map_or(Value::Null, |x| json!(x)),
                    SortField::Field(f) if f == "level" => json!(r.3),
                    _ => unreachable!(),
                }
            };
            let mut want: Vec<Vec<Value>> = rows.iter().map(|r| s.keys.iter().map(|k| value(r, &k.field)).collect()).collect();
            want.sort_by(|a, b| s.compare(a, b));
            want.truncate(limit);
            let got_values: Vec<Vec<Value>> = got.iter().map(|g| g.0.clone()).collect();
            assert_eq!(got_values, want, "{sort}");
            // And the values belong to the documents returned.
            for (vals, _, addr) in &got {
                let row = &rows[offset_of(*addr) as usize];
                let expected: Vec<Value> = s.keys.iter().map(|k| value(row, &k.field)).collect();
                assert_eq!(vals, &expected, "{sort}");
            }
        }
    }

    thread_local! {
        /// Documents this thread's sort collectors read.
        pub(super) static COLLECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// In a segment kept newest first (as archives are), a sort on a
    /// timestamp stops once no later block can place, with the same answer as
    /// sorting every match; other orders read what they must.
    #[test]
    fn sorted_collection_stops_where_nothing_later_can_place() {
        use tantivy::schema::{Schema, FAST, INDEXED, STORED};
        let mut sb = Schema::builder();
        let ts = sb.add_date_field(
            "_ts",
            tantivy::schema::DateOptions::from(INDEXED | STORED | FAST).set_precision(tantivy::schema::DateTimePrecision::Milliseconds),
        );
        let off = sb.add_i64_field("_offset", INDEXED | STORED | FAST);
        let json = sb.add_json_field(chronik_storage::json_index::JSON_FIELD, chronik_storage::json_index::json_field_options());
        let index = tantivy::Index::create_in_ram(sb.build());
        let mut w: tantivy::IndexWriter = index.writer_with_num_threads(1, 50_000_000).unwrap();
        // offset, Timestamp (ms), level. Highest offset first; timestamps fall
        // with the offset, ten records per millisecond, a few stamped late.
        let n = 40_000i64;
        let mut rows: Vec<(i64, i64, &str)> = Vec::new();
        for o in (0..n).rev() {
            let late = o % 9_973 == 17;
            let stamp = 1_758_585_600_000 + o / 10 + if late { 200 } else { 0 };
            let level = ["error", "info", "warn"][(o % 3) as usize];
            let mut d = tantivy::TantivyDocument::new();
            d.add_date(ts, tantivy::DateTime::from_timestamp_millis(stamp));
            d.add_i64(off, o);
            let mut obj = std::collections::BTreeMap::new();
            obj.insert("Timestamp".to_string(), tantivy::schema::OwnedValue::I64(stamp));
            obj.insert("level".to_string(), tantivy::schema::OwnedValue::Str(level.to_string()));
            d.add_object(json, obj);
            w.add_document(d).unwrap();
            rows.push((o, stamp, level));
        }
        w.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        assert_eq!(searcher.segment_readers().len(), 1);
        let mut term = tantivy::Term::from_field_json_path(json, "level", true);
        term.append_type_and_str("error");
        let errors = tantivy::query::TermQuery::new(term, tantivy::schema::IndexRecordOption::Basic);
        let matching: Vec<&(i64, i64, &str)> = rows.iter().filter(|r| r.2 == "error").collect();

        for (sort, limit, max_read) in [
            (json!([{"Timestamp": "desc"}]), 100, Some(3 * 1024)),
            (json!([{"Timestamp": "desc"}, "offset"]), 100, Some(3 * 1024)),
            (json!([{"Timestamp": "desc"}, {"offset": "desc"}]), 1_000, Some(4 * 1024)),
            (json!([{"Timestamp": "asc"}]), 100, Some(2 * 1024)),
            (json!([{"offset": "desc"}]), 50, Some(3 * 1024)),
        ] {
            let s = spec(sort.clone()).unwrap();
            COLLECTED.with(|c| c.set(0));
            let got = top_sorted(&searcher, &errors, &s, limit, None).unwrap();
            let read = COLLECTED.with(|c| c.get());
            let value = |r: &(i64, i64, &str), field: &SortField| -> Value {
                match field {
                    SortField::Field(f) if f == "offset" => json!(r.0),
                    SortField::Field(f) if f == "Timestamp" => json!(r.1),
                    _ => unreachable!(),
                }
            };
            let mut want: Vec<Vec<Value>> = matching.iter().map(|r| s.keys.iter().map(|k| value(r, &k.field)).collect()).collect();
            want.sort_by(|a, b| s.compare(a, b));
            want.truncate(limit);
            let got_values: Vec<Vec<Value>> = got.iter().map(|g| g.0.clone()).collect();
            assert_eq!(got_values, want, "{sort}");
            match max_read {
                Some(max) => assert!(read <= max, "{sort}: read {read} of {} matches", matching.len()),
                None => assert_eq!(read, matching.len(), "{sort}"),
            }

            // A floor from other sources (the page's worst first key): the same
            // page where it is the true one, with no more read; nothing when no
            // document can reach it.
            let Some(Value::Number(n)) = want.last().and_then(|w| w.first()) else { continue };
            let true_floor = n.as_f64().unwrap();
            COLLECTED.with(|c| c.set(0));
            let floored = top_sorted_within(&searcher, &errors, &s, limit, None, Some(true_floor)).unwrap();
            assert_eq!(floored.iter().map(|g| g.0.clone()).collect::<Vec<_>>(), want, "{sort} floored");
            assert!(COLLECTED.with(|c| c.get()) <= read, "{sort}: a floor read more");
            let beyond = if s.keys[0].desc { true_floor + 1e12 } else { true_floor - 1e12 };
            COLLECTED.with(|c| c.set(0));
            assert!(top_sorted_within(&searcher, &errors, &s, limit, None, Some(beyond)).unwrap().is_empty(), "{sort}");
            assert_eq!(COLLECTED.with(|c| c.get()), 0, "{sort}: read past a floor nothing reaches");
        }
    }

    /// The floor a page sets for other sources: its `limit`-th distinct
    /// record's first key, a number; none for a short page or a string key.
    #[test]
    fn floor_of_a_page_is_its_limit_th_distinct_record() {
        let hit = |index: &str, partition: i64, offset: i64, v: Value| crate::api::Hit {
            _index: index.into(),
            _id: format!("{partition}-{offset}"),
            _score: None,
            _source: json!({"partition": partition, "offset": offset}),
            highlight: None,
            sort: Some(vec![v]),
        };
        let desc = spec(json!([{"Timestamp": "desc"}])).unwrap();
        let asc = spec(json!([{"Timestamp": "asc"}])).unwrap();
        let page = vec![hit("t", 0, 1, json!(30)), hit("t", 0, 2, json!(10)), hit("t", 1, 1, json!(20)), hit("t", 0, 1, json!(30))];
        // The repeated record counts once: three distinct.
        assert_eq!(floor_of(&page, &desc, 3), Some(10.0));
        assert_eq!(floor_of(&page, &desc, 2), Some(20.0));
        assert_eq!(floor_of(&page, &asc, 2), Some(20.0));
        assert_eq!(floor_of(&page, &desc, 4), None);
        let names = vec![hit("t", 0, 1, json!("b")), hit("t", 0, 2, json!("a"))];
        assert_eq!(floor_of(&names, &asc, 2), None);
    }

    thread_local! {
        /// Segments this thread bounded from the bounds their archive carries.
        pub(super) static STORED_BOUNDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Archives carry their column bounds: a sorted search over them reads
    /// those (no pass over the column) and stops as early, with the same
    /// answer as sorting every match.
    #[test]
    fn archives_bound_sorts_from_the_bounds_they_carry() {
        let per = 20_000i64;
        // Newest first within each archive (the writer keeps the highest
        // offset first); Timestamp falls with the offset, ten per millisecond.
        let stamp = |o: i64| 1_758_585_600_000 + o / 10;
        let (_dir, readers) = crate::test_archives::archives(2, per, |o| {
            let level = ["error", "info", "warn"][(o % 3) as usize];
            serde_json::json!({"Timestamp": stamp(o), "level": level})
        });
        for (s, reader) in readers.iter().enumerate() {
            let searcher = reader.searcher();
            let json = searcher.schema().get_field(chronik_storage::json_index::JSON_FIELD).unwrap();
            let mut term = tantivy::Term::from_field_json_path(json, "level", true);
            term.append_type_and_str("error");
            let errors = tantivy::query::TermQuery::new(term, tantivy::schema::IndexRecordOption::Basic);
            let base = s as i64 * per;
            let matching: Vec<i64> = (base..base + per).filter(|o| o % 3 == 0).collect();
            for (sort, desc) in [(json!([{"Timestamp": "desc"}]), true), (json!([{"timestamp": "desc"}, "offset"]), true)] {
                let s = spec(sort.clone()).unwrap();
                STORED_BOUNDS.with(|n| n.set(0));
                COLLECTED.with(|n| n.set(0));
                let got = top_sorted(&searcher, &errors, &s, 100, None).unwrap();
                assert_eq!(STORED_BOUNDS.with(|n| n.get()), searcher.segment_readers().len(), "{sort}");
                let read = COLLECTED.with(|n| n.get());
                assert!(read <= 3 * 1024, "{sort}: read {read}");
                // The newest 100 errors, by the sort's own first key.
                let first: Vec<i64> = got.iter().map(|g| g.0[0].as_i64().unwrap()).collect();
                let mut want: Vec<i64> = matching
                    .iter()
                    .map(|&o| if sort[0].get("Timestamp").is_some() { stamp(o) } else { 1_700_000_000_000 + o })
                    .collect();
                want.sort_unstable_by(|a, b| if desc { b.cmp(a) } else { a.cmp(b) });
                want.truncate(100);
                assert_eq!(first, want, "{sort}");
            }
        }
    }

    thread_local! {
        /// Times this thread's sort collectors opened the query on a segment.
        pub(super) static SCORERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// #252: oldest first over the newest records of an archive kept newest
    /// first. The blocks best for the sort are the ones before the window,
    /// which hold no match: opening the query anew on each of them, and
    /// looking for a match to the segment's end, took seconds.
    #[test]
    fn an_ascending_sort_of_recent_records_does_not_search_every_older_block() {
        let n = 60_000i64;
        let (_dir, readers) = crate::test_archives::archives_stamped(1, n, |o| 1_700_000_000_000 + o, |o| json!({"ms": o, "rank": o}));
        let searcher = readers[0].searcher();
        assert_eq!(searcher.segment_readers().len(), 1);
        let from = n - 500;
        for (range, sort, max_opened) in [
            // A range on the sort key itself: only its blocks are visited.
            (json!({"timestamp": {"gte": 1_700_000_000_000i64 + from}}), json!([{"timestamp": "asc"}]), 2),
            (json!({"ms": {"gte": from}}), json!([{"ms": "asc"}]), 2),
            // On another field: empty blocks are read in growing runs.
            (json!({"rank": {"gte": from}}), json!([{"timestamp": "asc"}]), 8),
        ] {
            let request: crate::api::SearchRequest =
                serde_json::from_value(json!({"query": {"bool": {"filter": [{"range": range}]}}, "size": 10, "sort": sort})).unwrap();
            let schema = searcher.schema().clone();
            let query = crate::handlers::build_tantivy_query(request.query.as_ref().unwrap(), &schema, Some(searcher.index())).unwrap();
            let spec = SortSpec::of_request(&request).unwrap();
            SCORERS.with(|c| c.set(0));
            let got = top_sorted(&searcher, &*query, &spec, 10, None).unwrap();
            let opened = SCORERS.with(|c| c.get());
            let first: Vec<i64> = got.iter().map(|g| g.0[0].as_i64().unwrap() % 1_700_000_000_000).collect();
            assert_eq!(first, (from..from + 10).collect::<Vec<_>>(), "{range} {sort}");
            assert!(opened <= max_opened, "{range} {sort}: opened the query {opened} times");
        }
    }

    /// A number key is read block by block (the warm-up leaves its match lists
    /// alone); a string key reads every match.
    #[test]
    fn number_keys_read_by_block() {
        let (_dir, readers) = crate::test_archives::archives(1, 2_000, |o| {
            let level = ["a", "b"][(o % 2) as usize];
            json!({"ms": o, "level": level})
        });
        let searcher = readers[0].searcher();
        assert!(reads_by_block(&spec(json!([{"ms": "desc"}])).unwrap(), &searcher));
        assert!(reads_by_block(&spec(json!(["timestamp"])).unwrap(), &searcher));
        assert!(!reads_by_block(&spec(json!(["level.keyword"])).unwrap(), &searcher));
        assert!(!reads_by_block(&spec(json!([{"_score": "asc"}])).unwrap(), &searcher));
    }
}
