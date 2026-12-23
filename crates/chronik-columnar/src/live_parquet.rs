//! Always-current Parquet table provider.
//!
//! The cold half of a topic's SQL table is a set of Parquet segments that the
//! WalIndexer keeps appending to. Registering that set once — as a fixed file
//! list — freezes the table at its registration moment: every segment written
//! afterwards is invisible to SQL, so `COUNT(*)` silently under-reports and
//! never converges (issue #19).
//!
//! [`LiveParquetTableProvider`] is registered **once** per topic and re-resolves
//! the file set at scan time, throttled by a refresh interval. The DataFusion
//! catalog entry (and any VIEW built on it) therefore stays valid while the data
//! underneath it grows.

use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use datafusion::arrow::array::{new_null_array, RecordBatch};
use datafusion::arrow::datatypes::{DataType, Field, FieldRef, Schema, SchemaRef};
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode};
use datafusion::catalog::Session;
use datafusion::datasource::file_format::parquet::ParquetFormat;
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::datasource::{TableProvider, TableType};
use datafusion::error::{DataFusionError, Result as DFResult};
use datafusion::datasource::memory::MemorySourceConfig;
use datafusion::logical_expr::{ColumnarValue, Expr, TableProviderFilterPushDown};
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr_adapter::{
    DefaultPhysicalExprAdapterFactory, PhysicalExprAdapter, PhysicalExprAdapterFactory,
};
use datafusion::physical_plan::ExecutionPlan;
use tokio::sync::RwLock;
use tracing::{debug, warn};

use crate::projection::ColumnSpec;

/// Default interval between file-set re-resolutions, in milliseconds.
pub const DEFAULT_PARQUET_REFRESH_MS: u64 = 1_000;

/// Resolves the current Parquet file paths backing one topic.
///
/// Implemented by the server (metadata store + filesystem fallback); kept as a
/// trait here so `chronik-columnar` stays independent of the metadata layer.
#[async_trait::async_trait]
pub trait ParquetPathSource: Send + Sync + fmt::Debug {
    /// Current Parquet paths, in a stable order. Returning an empty list means
    /// "no cold data right now" and is not an error.
    async fn parquet_paths(&self) -> Vec<String>;

    /// The same files, each with the `_timestamp` range (milliseconds,
    /// inclusive) its records hold when that is known. A query bounded on
    /// `_timestamp` scans only the files whose range overlaps it (#191); a
    /// file without a known range is always scanned.
    async fn parquet_files(&self) -> Vec<ParquetFile> {
        self.parquet_paths()
            .await
            .into_iter()
            .map(|path| ParquetFile { path, ..Default::default() })
            .collect()
    }

    /// The topic these files belong to, when the source is one topic's: a
    /// query then reads them against its snapshot of the topic's hot buffer
    /// (see [`crate::hot_cold_view`]). `None` reads every file whole.
    fn topic(&self) -> Option<&str> {
        None
    }

    /// Whether what [`Self::parquet_files`] returns now may be kept and served
    /// to later queries for the provider's refresh interval. A source whose
    /// files depend on the query asking (a node answering a query alone reads
    /// every partition it holds, not only those it leads) says no for such a
    /// query: its listing is then resolved for it and not kept.
    fn listing_shareable(&self) -> bool {
        true
    }
}

/// Where a partition's log start comes from (DeleteRecords, retention): the
/// metadata store, in the server. Records below it are deleted and no SQL
/// read serves them.
#[async_trait::async_trait]
pub trait LogStartSource: Send + Sync {
    /// The partition's log start (0: nothing deleted).
    async fn log_start(&self, topic: &str, partition: i32) -> i64;

    /// Whether the topic's records are written to Parquet, so that what the
    /// hot buffer holds of it is only what waits for that.
    async fn keeps_parquet(&self, _topic: &str) -> bool {
        false
    }

    /// The highest offset this node's Parquet holds of the partition (-1:
    /// none), `None` when unknown. Asked after a truncation removed some.
    async fn parquet_end(&self, _topic: &str, _partition: i32) -> Option<i64> {
        None
    }
}

/// One Parquet file of a topic and, when known, the `_timestamp` range of its
/// records (min, max; milliseconds, inclusive) and the partition and offset
/// range (min, max; inclusive) they come from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParquetFile {
    pub path: String,
    pub time_range_ms: Option<(i64, i64)>,
    pub offsets: Option<(i32, i64, i64)>,
    /// Its partition's log start (0: nothing deleted). A merged file may hold
    /// records below it, which are deleted: a file wholly below is not read,
    /// one straddling it is read from it up (#206).
    pub log_start: i64,
}

impl ParquetFile {
    /// Whether this file can hold a record in `[lo, hi]` (either end open).
    fn may_overlap(&self, lo: Option<i64>, hi: Option<i64>) -> bool {
        match self.time_range_ms {
            None => true,
            Some((min, max)) => lo.is_none_or(|lo| max >= lo) && hi.is_none_or(|hi| min <= hi),
        }
    }
}

/// What a query reads of one file, given its partition's log start and the
/// hot snapshot's bounds (offset served by Parquet up to, per partition; -1:
/// nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundedRead {
    /// Every record is at or below its partition's bound (or unbounded), and
    /// at or above its log start.
    Whole,
    /// Every record is above the bound (the hot side serves them) or below
    /// the log start (deleted).
    Skip,
    /// Some may be either side of the bound or the log start (a file
    /// straddling one, or one whose partition and offsets are unknown): its
    /// rows are filtered.
    Filtered,
}

pub fn bounded_read(file: &ParquetFile, bounds: &std::collections::HashMap<i32, i64>) -> BoundedRead {
    // Below the log start first: those records are deleted.
    if file.log_start > 0 {
        match file.offsets {
            Some((_, _, max)) if max < file.log_start => return BoundedRead::Skip,
            Some((_, min, _)) if min >= file.log_start => {}
            _ => return BoundedRead::Filtered,
        }
    }
    if bounds.is_empty() {
        return BoundedRead::Whole;
    }
    match file.offsets {
        Some((partition, min, max)) => match bounds.get(&partition) {
            None => BoundedRead::Whole,
            Some(&bound) if max <= bound => BoundedRead::Whole,
            Some(&bound) if min > bound => BoundedRead::Skip,
            Some(_) => BoundedRead::Filtered,
        },
        // Found without metadata: filtered by the partitions something was
        // flushed of. A -1 bound (nothing flushed) does not apply: such a
        // file may be the only copy of what it holds.
        None if bounds.values().any(|&b| b >= 0) => BoundedRead::Filtered,
        None => BoundedRead::Whole,
    }
}

/// The `_timestamp` range, in whole milliseconds and inclusive at both ends,
/// that `filters` (ANDed, as DataFusion pushes them to a scan) allow: `(lo,
/// hi)`, `None` where unbounded. Comparisons of `_timestamp` (or a cast of it)
/// with a timestamp literal, `BETWEEN` and conjunctions of them count; anything
/// else bounds nothing. Records are timed in whole milliseconds, so the bounds
/// are exact; the filters themselves still run on what is scanned.

pub fn timestamp_bounds_ms(filters: &[Expr]) -> (Option<i64>, Option<i64>) {
    use datafusion::arrow::datatypes::{DataType, TimeUnit};
    use datafusion::logical_expr::{Between, BinaryExpr, Operator};

    // A cast to seconds cuts the milliseconds off: `<= 06:00:00` then also
    // matches 06:00:00.500, so it bounds nothing here.
    fn keeps_ms(to: &DataType) -> bool {
        matches!(to, DataType::Timestamp(unit, _) if *unit != TimeUnit::Second)
    }
    fn is_ts_column
(e: &Expr) -> bool {
        match e {
            Expr::Column(c) => c.name == "_timestamp",
            Expr::Cast(c) => keeps_ms(c.field.data_type()) && is_ts_column(&c.expr),
            Expr::TryCast(c) => keeps_ms(c.field.data_type()) && is_ts_column(&c.expr),
            _ => false,
        }
    }
    /// A timestamp literal in milliseconds: (floor, ceil).
    fn literal_ms(e: &Expr) -> Option<(i64, i64)> {
        use datafusion::scalar::ScalarValue::*;
        let Expr::Literal(v, _) = e else { return None };
        let (n, per_ms) = match v {
            TimestampSecond(Some(s), _) => return Some((s.saturating_mul(1000), s.saturating_mul(1000))),
            TimestampMillisecond(Some(ms), _) => return Some((*ms, *ms)),
            TimestampMicrosecond(Some(us), _) => (*us, 1_000),
            TimestampNanosecond(Some(ns), _) => (*ns, 1_000_000),
            _ => return None,
        };
        Some((n.div_euclid(per_ms), n.div_euclid(per_ms) + i64::from(n.rem_euclid(per_ms) != 0)))
    }
    fn at_least(lo: &mut Option<i64>, ms: i64) {
        *lo = Some(lo.map_or(ms, |l| l.max(ms)));
    }
    fn at_most(hi: &mut Option<i64>, ms: i64) {
        *hi = Some(hi.map_or(ms, |h| h.min(ms)));
    }
    fn narrow(lo: &mut Option<i64>, hi
: &mut Option<i64>, e: &Expr) {
        match e {
            Expr::BinaryExpr(BinaryExpr { left, op: Operator::And, right }) => {
                narrow(lo, hi, left);
                narrow(lo, hi, right);
            }
            Expr::BinaryExpr(BinaryExpr { left, op, right }) => {
                // Normalise to `_timestamp <op> literal`.
                let (op, lit) = if is_ts_column(left) {
                    (*op, right.as_ref())
                } else if is_ts_column(right) {
                    match op.swap() {
                        Some(op) => (op, left.as_ref()),
                        None => return,
                    }
                } else {
                    return;
                };
                let Some((floor, ceil)) = literal_ms(lit) else { return };
                match op {
                    Operator::Gt => at_least(lo, floor.saturating_add(1)),
                    Operator::GtEq => at_least(lo, ceil),
                    Operator::Lt => at_most(hi, ceil.saturating_sub(1)),
                    Operator::LtEq => at_most(hi, floor),
                    Operator::Eq => {
                        at_least(lo, ceil);
                        at_most(hi, floor);
                    }
                    _ => {}
                }
            }
            Expr::Between(Between { expr, negated: false, low, high }) if is_ts_column(expr) => {
                if let Some((_, ceil)) = literal_ms(low) {
                    at_least(lo, ceil);
                }
                if let Some((floor, _)) = literal_ms(high) {
                    at_most(hi, floor);
                }
            }
            _ => {}
        }
    }
    let (mut lo, mut hi) = (None, None);
    for f in filters {
        narrow(&mut lo, &mut hi, f);
    }
    (lo, hi)
}

/// A fixed list of paths — useful for tests and for callers that manage
/// refresh themselves.
#[derive(Debug)]
pub struct StaticParquetPaths(pub Vec<String>);

#[async_trait::async_trait]
impl ParquetPathSource for StaticParquetPaths {
    async fn parquet_paths(&self) -> Vec<String> {
        self.0.clone()
    }
}

/// Cached listing state, rebuilt only when the resolved path set changes.
struct Listing {
    files: Vec<ParquetFile>,
    table: Option<Arc<ListingTable>>,
    last_refresh_ms: u64,
    /// The topic's flush generation read just before `files` was listed:
    /// the listing holds every file registered by a flush up to it.
    generation: u64,
}

/// See module docs.
pub struct LiveParquetTableProvider {
    source: Arc<dyn ParquetPathSource>,
    /// Schema inferred once at registration. Parquet segments of a topic share
    /// a schema; inferring per refresh would let a late-arriving file silently
    /// change the table's shape underneath already-planned views.
    schema: SchemaRef,
    refresh_interval_ms: u64,
    listing: RwLock<Listing>,
    /// Derives projected columns for segments written before them.
    adapter: Option<Arc<ProjectingExprAdapterFactory>>,
}

impl fmt::Debug for LiveParquetTableProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveParquetTableProvider")
            .field("source", &self.source)
            .field("refresh_interval_ms", &self.refresh_interval_ms)
            .finish()
    }
}

impl LiveParquetTableProvider {
    /// Create a provider with an already-inferred schema.
    pub fn new(
        source: Arc<dyn ParquetPathSource>,
        schema: SchemaRef,
        refresh_interval_ms: u64,
    ) -> Self {
        Self {
            source,
            schema,
            refresh_interval_ms,
            listing: RwLock::new(Listing {
                files: Vec::new(),
                table: None,
                last_refresh_ms: 0,
                generation: 0,
            }),
            adapter: None,
        }
    }

    /// Derive these projected columns for segments that lack them (issue #73).
    pub fn with_projected_columns(mut self, projected: Vec<ColumnSpec>) -> Self {
        if !projected.is_empty() {
            self.adapter = Some(Arc::new(ProjectingExprAdapterFactory::new(projected)));
        }
        self
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn listing_options() -> ListingOptions {
        ListingOptions::new(Arc::new(ParquetFormat::default())).with_file_extension(".parquet")
    }

    /// Build a `ListingTable` over an explicit file list using the fixed schema.
    fn build_table(&self, paths: &[String]) -> DFResult<Option<Arc<ListingTable>>> {
        if paths.is_empty() {
            return Ok(None);
        }

        let mut urls = Vec::with_capacity(paths.len());
        for path in paths {
            match ListingTableUrl::parse(path) {
                Ok(url) => urls.push(url),
                Err(e) => {
                    // One unusable path must not take down the whole table.
                    warn!("Skipping unparseable Parquet path '{}': {}", path, e);
                }
            }
        }
        if urls.is_empty() {
            return Ok(None);
        }

        let mut config = ListingTableConfig::new_with_multi_paths(urls)
            .with_listing_options(Self::listing_options())
            .with_schema(self.schema.clone());
        if let Some(adapter) = &self.adapter {
            config = config.with_expr_adapter_factory(adapter.clone() as Arc<dyn PhysicalExprAdapterFactory>);
        }

        Ok(Some(Arc::new(ListingTable::try_new(config)?)))
    }

    /// Return the current listing table and the files it covers, re-resolving
    /// the file set once the refresh interval has elapsed, or at once when
    /// the listing predates flush generation `min_generation`: a query whose
    /// hot snapshot is at that generation needs every file those flushes
    /// registered, or their records are in neither side (#201).
    /// `generation` reads the topic's current generation.
    async fn current_table(
        &self,
        min_generation: u64,
        generation: impl Fn() -> u64,
    ) -> DFResult<(Option<Arc<ListingTable>>, Vec<ParquetFile>)> {
        if !self.source.listing_shareable() {
            let files = self.source.parquet_files().await;
            let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
            return Ok((self.build_table(&paths)?, files));
        }
        let now = Self::now_ms();
        let fresh = |listing: &Listing, now: u64| {
            listing.last_refresh_ms != 0
                && now.saturating_sub(listing.last_refresh_ms) < self.refresh_interval_ms
                && listing.generation >= min_generation
        };

        {
            let listing = self.listing.read().await;
            if fresh(&listing, now) {
                return Ok((listing.table.clone(), listing.files.clone()));
            }
        }

        // Read before listing: the listing then holds every file a flush up
        // to this generation registered.
        let listed_generation = generation();
        let files = self.source.parquet_files().await;

        let mut listing = self.listing.write().await;
        if listing.last_refresh_ms != 0 && listing.files == files {
            listing.last_refresh_ms = now;
            listing.generation = listing.generation.max(listed_generation);
            return Ok((listing.table.clone(), files));
        }
        // Another task listed later while we were resolving: keep its.
        if listing.generation > listed_generation && fresh(&listing, Self::now_ms()) {
            return Ok((listing.table.clone(), listing.files.clone()));
        }

        let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        let table = self.build_table(&paths)?;
        debug!(
            "Refreshed live Parquet listing: {} files (was {})",
            files.len(),
            listing.files.len()
        );
        listing.files = files.clone();
        listing.table = table.clone();
        listing.last_refresh_ms = now;
        listing.generation = listed_generation;

        Ok((table, files))
    }

    /// Number of files currently backing the table (after the last refresh).
    pub async fn file_count(&self) -> usize {
        self.listing.read().await.files.len()
    }

    /// The table a scan with `filters` reads, and whether its rows must be
    /// filtered to the snapshot's bounds.
    ///
    /// Files are left out when the filters bound `_timestamp` and they hold
    /// no record in that range (#191; without this every file's footer was
    /// opened to read its row-group statistics, so a one-hour query over a
    /// topic with tens of thousands of files ran out of file descriptors),
    /// and when every record they hold is above its partition's `bounds`: the
    /// hot side serves those (#201).
    async fn table_for(
        &self,
        filters: &[Expr],
        bounds: &std::collections::HashMap<i32, i64>,
        min_generation: u64,
        generation: impl Fn() -> u64,
    ) -> DFResult<(Option<Arc<ListingTable>>, bool, std::collections::HashMap<i32, i64>)> {
        let (table, files) = self.current_table(min_generation, generation).await?;
        let (lo, hi) = timestamp_bounds_ms(filters);
        let mut filtered = false;
        // The log start of each partition a kept file straddles.
        let mut floors: std::collections::HashMap<i32, i64> = std::collections::HashMap::new();
        let kept: Vec<String> = files
            .iter()
            .filter(|f| f.may_overlap(lo, hi))
            .filter(|f| match bounded_read(f, bounds) {
                BoundedRead::Whole => true,
                BoundedRead::Skip => false,
                BoundedRead::Filtered => {
                    filtered = true;
                    if let (Some((partition, _, _)), true) = (f.offsets, f.log_start > 0) {
                        floors.insert(partition, f.log_start);
                    }
                    true
                }
            })
            .map(|f| f.path.clone())
            .collect();
        if kept.len() == files.len() {
            return Ok((table, filtered, floors));
        }
        debug!(lo, hi, kept = kept.len(), of = files.len(), "Parquet files narrowed by _timestamp, log starts and hot bounds");
        Ok((self.build_table(&kept)?, filtered, floors))
    }

    /// `input` (columns `projection` of the table, plus `_partition` and
    /// `_offset` after them where they are not among them) restricted to
    /// rows at or below their partition's bound, and projected back.
    fn bounded(
        &self,
        state: &dyn Session,
        input: Arc<dyn ExecutionPlan>,
        wanted: usize,
        bounds: &std::collections::HashMap<i32, i64>,
        floors: &std::collections::HashMap<i32, i64>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        use datafusion::common::DFSchema;
        use datafusion::logical_expr::{col, lit};
        use datafusion::physical_plan::filter::FilterExec;
        use datafusion::physical_plan::projection::{ProjectionExec, ProjectionExpr};

        // Rows of a bounded partition above its bound are the hot side's.
        // Only partitions something was flushed of: a file filtered here
        // straddles a bound or has no metadata, and a -1 bound must not hide
        // a file that may be the only copy of its records.
        let keep = bounds
            .iter()
            .filter(|(_, &bound)| bound >= 0)
            .map(|(&partition, &bound)| {
                col("_partition").not_eq(lit(partition)).or(col("_offset").lt_eq(lit(bound)))
            })
            // Rows below their partition's log start are deleted (#206).
            .chain(floors.iter().map(|(&partition, &floor)| {
                col("_partition").not_eq(lit(partition)).or(col("_offset").gt_eq(lit(floor)))
            }))
            .reduce(|a, b| a.and(b))
            .unwrap_or_else(|| lit(true));
        let input_schema = input.schema();
        let df_schema = DFSchema::try_from(input_schema.as_ref().clone())?;
        let predicate = state.create_physical_expr(keep, &df_schema)?;
        let filter: Arc<dyn ExecutionPlan> = Arc::new(FilterExec::try_new(predicate, input)?);
        let columns: Vec<ProjectionExpr> = input_schema
            .fields()
            .iter()
            .take(wanted)
            .enumerate()
            .map(|(i, field)| ProjectionExpr {
                expr: Arc::new(Column::new(field.name(), i)) as Arc<dyn PhysicalExpr>,
                alias: field.name().clone(),
            })
            .collect();
        Ok(Arc::new(ProjectionExec::try_new(columns, filter)?))
    }
}

#[async_trait::async_trait]
impl TableProvider for LiveParquetTableProvider {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        // The query's snapshot of the topic's hot buffer: Parquet serves each
        // partition up to where the hot rows start (#201).
        let view = crate::hot_cold_view::HotColdView::of(state);
        let topic = self.source.topic();
        let snapshot = match (&view, topic) {
            (Some(view), Some(topic)) => view.topic(topic).await,
            _ => None,
        };
        let no_bounds = std::collections::HashMap::new();
        let bounds = snapshot.as_ref().map_or(&no_bounds, |s| &s.bounds);
        let min_generation = snapshot.as_ref().map_or(0, |s| s.generation);
        let generation = || match (&view, topic) {
            (Some(view), Some(topic)) => view.flush_generation(topic).unwrap_or(0),
            _ => 0,
        };

        let (table, filtered, floors) = self.table_for(filters, bounds, min_generation, generation).await?;
        let Some(table) = table else {
            return MemorySourceConfig::try_new_exec(&[vec![]], self.schema.clone(), projection.map(<[usize]>::to_vec))
                .map(|e| e as Arc<dyn ExecutionPlan>);
        };
        if !filtered {
            return table.scan(state, projection, filters, limit).await;
        }
        // Read `_partition` and `_offset` too, filter, project them away; no
        // limit below the filter.
        let mut columns: Vec<usize> = projection.map(<[usize]>::to_vec).unwrap_or_else(|| (0..self.schema.fields().len()).collect());
        let wanted = columns.len();
        for name in ["_partition", "_offset"] {
            let index = self.schema.index_of(name)?;
            if !columns.contains(&index) {
                columns.push(index);
            }
        }
        let input = table.scan(state, Some(&columns), filters, None).await?;
        let plan = self.bounded(state, input, wanted, bounds, &floors)?;
        Ok(match limit {
            Some(limit) => Arc::new(datafusion::physical_plan::limit::GlobalLimitExec::new(plan, 0, Some(limit))),
            None => plan,
        })
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DFResult<Vec<TableProviderFilterPushDown>> {
        // Mirror ListingTable: predicates are re-applied after the scan, so
        // Inexact is always safe (and correct for the empty case).
        Ok(filters
            .iter()
            .map(|_| TableProviderFilterPushDown::Inexact)
            .collect())
    }
}

/// Reads projected columns (issue #73) from segments written before the column
/// existed.
///
/// A projected column is written into every segment from the moment it is
/// configured; segments written earlier lack it. Reading those as NULL would
/// make every filter or aggregate on the column quietly short over the topic's
/// history — present and wrong. Instead, for a segment that lacks a projected
/// column, every reference to it (in the projection and in pushed-down
/// predicates alike) is rewritten to compute the column from that segment's
/// `_value`, exactly as the writer would have (`project_binary_array`). A
/// segment that has the column is read as usual, so only old segments pay for
/// decoding `_value`, and only when the query uses the column. A segment that
/// has it with another type is one that lacks it: a field stored as text or
/// not at all where it was an object, and now numeric (#237), cannot be cast
/// from what the segment kept of it. Everything else
/// (casts, columns that are simply absent) is left to DataFusion's default
/// adapter.
#[derive(Debug)]
pub struct ProjectingExprAdapterFactory {
    projected: Arc<Vec<ColumnSpec>>,
}

impl ProjectingExprAdapterFactory {
    pub fn new(projected: Vec<ColumnSpec>) -> Self {
        Self { projected: Arc::new(projected) }
    }
}

impl PhysicalExprAdapterFactory for ProjectingExprAdapterFactory {
    fn create(
        &self,
        logical_file_schema: SchemaRef,
        physical_file_schema: SchemaRef,
    ) -> DFResult<Arc<dyn PhysicalExprAdapter>> {
        Ok(Arc::new(ProjectingExprAdapter {
            projected: self.projected.clone(),
            value_idx: physical_file_schema.index_of("_value").ok(),
            physical_file_schema: physical_file_schema.clone(),
            default: DefaultPhysicalExprAdapterFactory.create(logical_file_schema, physical_file_schema)?,
        }))
    }
}

/// Whether a file's column of type `file` holds what one of type `want`
/// would: the same type, another encoding of text, or integers for floats.
fn reads_as(file: &DataType, want: &DataType) -> bool {
    let text = |t: &DataType| matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View);
    file == want || (text(file) && text(want)) || (*file == DataType::Int64 && *want == DataType::Float64)
}

#[derive(Debug)]
struct ProjectingExprAdapter {

    projected: Arc<Vec<ColumnSpec>>,
    physical_file_schema: SchemaRef,
    /// Position of `_value` in this file; without it nothing can be derived.
    value_idx: Option<usize>,
    default: Arc<dyn PhysicalExprAdapter>,
}

impl PhysicalExprAdapter for ProjectingExprAdapter {
    fn rewrite(&self, expr: Arc<dyn PhysicalExpr>) -> DFResult<Arc<dyn PhysicalExpr>> {
        let expr = match self.value_idx {
            None => expr,
            Some(value_idx) => expr
                .transform(|e| {
                    let derived = e.downcast_ref::<Column>().and_then(|col| {
                        let spec = self.projected.iter().find(|s| s.name == col.name())?;
                        if let Ok(in_file) = self.physical_file_schema.field_with_name(col.name()) {
                            if reads_as(in_file.data_type(), &spec.ty.sql_arrow_type()) {
                                return None;
                            }
                        }
                        Some(Arc::new(DerivedColumnExpr {
                            value: Arc::new(Column::new("_value", value_idx)),
                            spec: spec.clone(),
                        }) as Arc<dyn PhysicalExpr>)
                    });
                    Ok(match derived {
                        Some(d) => Transformed::yes(d),
                        None => Transformed::no(e),
                    })
                })
                .data()?,
        };
        self.default.rewrite(expr)
    }
}

/// A projected column computed from the message value column.
#[derive(Debug, Eq)]
struct DerivedColumnExpr {
    value: Arc<dyn PhysicalExpr>,
    spec: ColumnSpec,
}

impl PartialEq for DerivedColumnExpr {
    fn eq(&self, other: &Self) -> bool {
        self.value.eq(&other.value) && self.spec == other.spec
    }
}

impl std::hash::Hash for DerivedColumnExpr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.value.hash(state);
        self.spec.hash(state);
    }
}

impl fmt::Display for DerivedColumnExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", crate::udfs::json_project_udf_name(self.spec.ty), self.value)
    }
}

impl PhysicalExpr for DerivedColumnExpr {
    fn return_field(&self, _input_schema: &Schema) -> DFResult<FieldRef> {
        Ok(Arc::new(Field::new(&self.spec.name, self.spec.ty.sql_arrow_type(), true)))
    }

    fn evaluate(&self, batch: &RecordBatch) -> DFResult<ColumnarValue> {
        let values = self.value.evaluate(batch)?.into_array(batch.num_rows())?;
        let array = match crate::udfs::project_binary_array(values.as_ref(), &self.spec) {
            Some(array) => array,
            None => new_null_array(&self.spec.ty.sql_arrow_type(), batch.num_rows()),
        };
        Ok(ColumnarValue::Array(array))
    }

    fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
        vec![&self.value]
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn PhysicalExpr>>,
    ) -> DFResult<Arc<dyn PhysicalExpr>> {
        match (children.pop(), children.is_empty()) {
            (Some(value), true) => Ok(Arc::new(DerivedColumnExpr { value, spec: self.spec.clone() })),
            _ => Err(DataFusionError::Internal(format!("{self}: expected exactly one child"))),
        }
    }

    fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn file(offsets: Option<(i32, i64, i64)>) -> ParquetFile {
        ParquetFile { path: "f".into(), time_range_ms: None, offsets, log_start: 0 }
    }

    /// #201: what a query reads of each file against its hot snapshot.
    #[test]
    fn files_are_read_against_the_snapshot_bounds() {
        let bounds = HashMap::from([(0, 499), (1, -1)]);
        assert_eq!(bounded_read(&file(Some((0, 0, 499))), &bounds), BoundedRead::Whole);
        assert_eq!(bounded_read(&file(Some((0, 500, 999))), &bounds), BoundedRead::Skip, "the hot rows");
        assert_eq!(bounded_read(&file(Some((0, 400, 600))), &bounds), BoundedRead::Filtered);
        assert_eq!(bounded_read(&file(Some((1, 0, 9))), &bounds), BoundedRead::Skip, "nothing flushed: all hot");
        assert_eq!(bounded_read(&file(Some((2, 0, 9))), &bounds), BoundedRead::Whole, "partition not bounded");
        assert_eq!(bounded_read(&file(None), &bounds), BoundedRead::Filtered, "no metadata");
        // Without metadata and nothing flushed anywhere, the file may be the
        // only copy of its records: read whole.
        assert_eq!(bounded_read(&file(None), &HashMap::from([(1, -1)])), BoundedRead::Whole);
        assert_eq!(bounded_read(&file(Some((0, 500, 999))), &HashMap::new()), BoundedRead::Whole, "no snapshot");
    }

    #[test]
    fn time_filters_bound_whole_milliseconds_exactly() {
        use datafusion::arrow::datatypes::TimeUnit;
        use datafusion::logical_expr::{cast, col, lit};
        use datafusion::scalar::ScalarValue::*;
        let ts = || col("_timestamp");
        let us = |v: i64| lit(TimestampMicrosecond(Some(v), None));
        assert_eq!(timestamp_bounds_ms(&[ts().gt_eq(us(5_000)), ts().lt(us(9_000))]), (Some(5), Some(8)));
        assert_eq!(timestamp_bounds_ms(&[ts().gt(us(5_000)), ts().lt_eq(us(9_000))]), (Some(6), Some(9)));
        // Between two milliseconds, either strictness is the same.
        assert_eq!(timestamp_bounds_ms(&[ts().gt(us(5_001)), ts().lt(us(9_001))]), (Some(6), Some(9)));
        assert_eq!(timestamp_bounds_ms(&[ts().gt_eq(us(5_001)), ts().lt_eq(us(9_001))]), (Some(6), Some(9)));
        assert_eq!(timestamp_bounds_ms(&[ts().between(us(5_000), us(9_000))]), (Some(5), Some(9)));
        assert_eq!(timestamp_bounds_ms(&[ts().eq(us(5_000))]), (Some(5), Some(5)));
        let as_unit = |unit| cast(ts(), DataType::Timestamp(unit, None));
        assert_eq!(timestamp_bounds_ms(&[as_unit(TimeUnit::Microsecond).lt_eq(us(9_000))]), (None, Some(9)));
        // 9 s cut to seconds is also 9.5 s: a file starting there must be read.
        let nine = lit(TimestampSecond(Some(9), None));
        assert_eq!(timestamp_bounds_ms(&[as_unit(TimeUnit::Second).lt_eq(nine)]), (None, None));
    }

    /// #206: records below their partition's log start are deleted.

    #[test]
    fn files_below_the_log_start_are_not_read() {
        let at = |offsets, log_start| ParquetFile { log_start, ..file(offsets) };
        let none = HashMap::new();
        assert_eq!(bounded_read(&at(Some((0, 0, 499)), 500), &none), BoundedRead::Skip, "wholly below");
        assert_eq!(bounded_read(&at(Some((0, 0, 999)), 500), &none), BoundedRead::Filtered, "straddles it");
        assert_eq!(bounded_read(&at(Some((0, 500, 999)), 500), &none), BoundedRead::Whole, "starts at it");
        assert_eq!(bounded_read(&at(Some((0, 0, 999)), 0), &none), BoundedRead::Whole, "nothing deleted");
        // Above the log start, the snapshot's bounds still decide.
        let bounds = HashMap::from([(0, 799)]);
        assert_eq!(bounded_read(&at(Some((0, 500, 999)), 500), &bounds), BoundedRead::Filtered);
        assert_eq!(bounded_read(&at(Some((0, 800, 999)), 500), &bounds), BoundedRead::Skip);
    }
}
