//! Per-segment results of SQL aggregates, kept between queries.
//!
//! A topic's Parquet segments never change once written: a catch-up writes new
//! ones, retention deletes old ones. So an aggregate's partial result over one
//! segment (its sums, counts, minima and maxima per group) can be computed once
//! and reused by every later query with the same aggregate. Dashboards repeat
//! the same aggregates every few seconds; with this only the hot buffer
//! (records no segment holds yet) and new segments are scanned for them.
//!
//! How a query is answered here:
//!
//! 1. It must be an aggregate the cluster merge already combines exactly
//!    ([`sql_merge_strategy`] says scalar or grouped, with no distinct count,
//!    quantile or finishing query), over one topic's view or cold table, with
//!    nothing volatile in it. Anything else runs as before.
//! 2. The query each part runs is the one a cluster node would run (`AVG`
//!    asked for as a sum and a count, `LIMIT`/`HAVING`/`ORDER BY` lifted out),
//!    so the parts combine with the same functions the coordinator uses, and
//!    the query's own `HAVING`, `ORDER BY`, `LIMIT` and divisions are applied
//!    once to the combined result.
//! 3. Each segment's part is looked up by the segment's identity (path, size,
//!    modification time) and the query; missing parts are computed, one scratch
//!    context per segment holding just that segment under the topic's own
//!    table names. The hot buffer's part is always computed. A request
//!    computes at most [`INLINE_FILL_MAX`] missing parts itself; with more
//!    missing (the query's second use, the first after a restart) it is
//!    answered by the engine as before and the parts are computed behind it
//!    (`fill_behind`), once per query at a time (#256).
//! 4. Time windows (`CHRONIK_SQL_RESULT_CACHE_TIME_WINDOWS`): conditions of the
//!    form `_timestamp <op> constant` (and `BETWEEN`) are taken out of the
//!    cache key. A segment whose whole time range satisfies them reuses the
//!    part computed without them; a segment wholly outside contributes
//!    nothing; only a segment straddling an edge is scanned with them. `now()`
//!    in those conditions is fixed once per query, so every part sees the same
//!    instant. A dashboard's sliding "last hour" then hits the cache on every
//!    refresh.
//! 5. The combined part of the whole set of reused segments is cached too:
//!    combining a hundred cached parts of a grouped aggregate on every query
//!    costs more than it saves, so a repeated query with an unchanged segment
//!    set combines two parts (the set's and the hot buffer's).
//!
//! A query is cached only once it has been asked `CHRONIK_SQL_RESULT_CACHE_MIN_USES`
//! times (default 2), so a one-off query does not fill the cache. A part with
//! more than `CHRONIK_SQL_RESULT_CACHE_MAX_ROWS` rows (default 10,000) is not
//! cached and that query runs as before from then on. Bounded by
//! `CHRONIK_SQL_RESULT_CACHE_BYTES` (default 64MB; 0 turns the cache off),
//! least recently used dropped first. Segments in a remote object store have
//! no cheap identity here and are scanned every time.
//!
//! [`sql_merge_strategy`]: super::query_router::sql_merge_strategy

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, OnceLock};

use chronik_columnar::datafusion::sql::parser::{DFParser, Statement as DFStatement};
use chronik_columnar::datafusion::sql::sqlparser::ast::{
    visit_expressions, visit_expressions_mut, visit_relations, BinaryOperator, Expr, SelectItem,
    SetExpr, Statement, TableFactor,
};
use chronik_columnar::ColumnarQueryEngine;
use chronik_monitoring::MetricsRecorder;
use futures::stream::{self, StreamExt};
use serde_json::Value;
use tracing::{debug, info};

use super::query_router::{MergePlan, SqlMerge};
use super::sql_handler::{SqlResponse, TopicSqlShape};
use super::UnifiedApiState;

/// Segments' parts a request computes itself, at most. Each is a query of its
/// own (a context, a plan, a scan), together several times the one scan the
/// engine runs for the same answer: with 300 segments the request that filled
/// the cache took 7 to 10 times a normal one.
const INLINE_FILL_MAX: usize = 8;

/// Default budget (`CHRONIK_SQL_RESULT_CACHE_BYTES`).
const DEFAULT_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
/// Bookkeeping charged per entry on top of its rows.
const ENTRY_OVERHEAD: u64 = 256;
/// Queries remembered for admission, and segments for their time ranges,
/// before the bookkeeping is reset.
const BOOKKEEPING_CAP: usize = 100_000;

struct Config {
    budget: u64,
    min_uses: u32,
    max_rows: usize,
    time_windows: bool,
    concurrency: usize,
}

fn config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let env_u64 = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok());
        let cfg = Config {
            budget: chronik_common::env::bytes("CHRONIK_SQL_RESULT_CACHE_BYTES").unwrap_or(DEFAULT_BUDGET_BYTES),
            min_uses: env_u64("CHRONIK_SQL_RESULT_CACHE_MIN_USES").map(|v| v.max(1) as u32).unwrap_or(2),
            max_rows: env_u64("CHRONIK_SQL_RESULT_CACHE_MAX_ROWS").map(|v| v as usize).unwrap_or(10_000),
            time_windows: std::env::var("CHRONIK_SQL_RESULT_CACHE_TIME_WINDOWS")
                .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off"))
                .unwrap_or(true),
            concurrency: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4),
        };
        info!(
            budget_bytes = cfg.budget,
            min_uses = cfg.min_uses,
            max_rows = cfg.max_rows,
            time_windows = cfg.time_windows,
            "SQL result cache configured"
        );
        cfg
    })
}

/// One part's result: what a node would have answered for its share.
struct Partial {
    columns: Vec<String>,
    rows: Vec<HashMap<String, Value>>,
}

impl Partial {
    fn bytes(&self) -> u64 {
        let cells: u64 = self
            .rows
            .iter()
            .map(|r| r.iter().map(|(k, v)| (k.len() + v.to_string().len() + 16) as u64).sum::<u64>())
            .sum();
        cells + self.columns.iter().map(|c| c.len() as u64).sum::<u64>()
    }

    fn to_response(&self) -> SqlResponse {
        SqlResponse {
            columns: self.columns.clone(),
            rows: self.rows.clone(),
            row_count: self.rows.len(),
            execution_time_ms: 0,
            partial: false,
            incomplete_nodes: Vec::new(),
            truncated: false,
        }
    }

    fn from_response(r: SqlResponse) -> Self {
        Self { columns: r.columns, rows: r.rows }
    }
}

struct Entry {
    partial: Arc<Partial>,
    bytes: u64,
    tick: u64,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    order: BTreeMap<u64, String>,
    bytes: u64,
    clock: u64,
    /// How often each query (as keyed) has been asked, for admission.
    uses: HashMap<String, u32>,
    /// Queries whose parts proved too large to cache.
    refused: HashSet<String>,
    /// Footer time ranges of local segments, by identity.
    ranges: HashMap<String, Option<(i64, i64)>>,
    /// Queries whose parts are being computed behind a request.
    filling: HashSet<String>,
}

struct Cache {
    budget: u64,
    state: Mutex<State>,
}

impl Cache {
    fn shared() -> &'static Cache {
        static CACHE: OnceLock<Cache> = OnceLock::new();
        CACHE.get_or_init(|| Cache { budget: config().budget, state: Mutex::new(State::default()) })
    }

    fn get(&self, key: &str) -> Option<Arc<Partial>> {
        let mut s = self.state.lock().unwrap();
        s.clock += 1;
        let now = s.clock;
        let entry = s.entries.get_mut(key)?;
        let (old, partial) = (entry.tick, entry.partial.clone());
        entry.tick = now;
        s.order.remove(&old);
        s.order.insert(now, key.to_string());
        Some(partial)
    }

    fn put(&self, key: String, partial: Arc<Partial>) {
        let bytes = ENTRY_OVERHEAD + key.len() as u64 + partial.bytes();
        if self.budget == 0 || bytes > self.budget / 4 {
            return; // one result may not take over the cache
        }
        let mut s = self.state.lock().unwrap();
        s.clock += 1;
        let now = s.clock;
        if let Some(old) = s.entries.remove(&key) {
            s.order.remove(&old.tick);
            s.bytes -= old.bytes;
        }
        while s.bytes + bytes > self.budget {
            let Some((_, oldest)) = s.order.pop_first() else { break };
            if let Some(gone) = s.entries.remove(&oldest) {
                s.bytes -= gone.bytes;
            }
        }
        s.order.insert(now, key.clone());
        s.entries.insert(key, Entry { partial, bytes, tick: now });
        s.bytes += bytes;
        MetricsRecorder::set_sql_result_cache_size(s.entries.len() as u64, s.bytes);
    }

    /// How many of `keys` the cache does not hold (no entry counts as used).
    fn lacking<'a>(&self, keys: impl Iterator<Item = &'a str>) -> usize {
        let s = self.state.lock().unwrap();
        keys.filter(|k| !s.entries.contains_key(*k)).count()
    }

    /// Marks `query` as being filled; false when it already is.
    fn start_fill(&self, query: &str) -> bool {
        self.state.lock().unwrap().filling.insert(query.to_string())
    }

    fn end_fill(&self, query: &str) {
        self.state.lock().unwrap().filling.remove(query);
    }

    /// Counts a use of `query`; true once it has been asked often enough.
    fn admit(&self, query: &str, min_uses: u32) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.refused.contains(query) {
            return false;
        }
        if s.uses.len() >= BOOKKEEPING_CAP && !s.uses.contains_key(query) {
            s.uses.clear();
        }
        let n = s.uses.entry(query.to_string()).or_insert(0);
        *n = n.saturating_add(1);
        *n >= min_uses
    }

    fn refuse(&self, query: &str) {
        let mut s = self.state.lock().unwrap();
        if s.refused.len() >= BOOKKEEPING_CAP {
            s.refused.clear();
        }
        s.refused.insert(query.to_string());
    }

    fn range(&self, id: &str, path: &str) -> Option<(i64, i64)> {
        if let Some(r) = self.state.lock().unwrap().ranges.get(id) {
            return *r;
        }
        let r = chronik_columnar::reader::timestamp_range(std::path::Path::new(path));
        let mut s = self.state.lock().unwrap();
        if s.ranges.len() >= BOOKKEEPING_CAP {
            s.ranges.clear();
        }
        s.ranges.insert(id.to_string(), r);
        r
    }
}

/// A local segment's identity: a file replaced under the same name (a
/// truncated partition re-archived) has another size or modification time.
fn segment_identity(path: &str) -> Option<String> {
    if path.contains("://") {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("{path}|{}|{mtime}", meta.len()))
}

/// Which of the topic's tables a query reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reads {
    /// `{topic}`: the hot buffer and the segments.
    View,
    /// `{topic}_cold`: the segments only.
    Cold,
}

/// A `_timestamp <op> constant` condition, normalised to the column on the left.
#[derive(Debug, Clone)]
struct TimeBound {
    op: BinaryOperator,
    constant: String,
}

impl TimeBound {
    fn predicate(&self) -> String {
        format!("_timestamp {} ({})", self.op, self.constant)
    }
}

/// What the analysis of a query found.
struct Plan {
    /// The table name the query uses, as written.
    base_table: String,
    reads: Reads,
    /// The query every part runs, with `now()` in the time conditions fixed.
    full_sql: String,
    /// The same query without its time conditions, when it had any.
    stripped_sql: Option<String>,
    bounds: Vec<TimeBound>,
}

fn is_timestamp_column(e: &Expr) -> bool {
    match e {
        Expr::Identifier(i) => i.value.eq_ignore_ascii_case("_timestamp"),
        Expr::CompoundIdentifier(parts) => {
            parts.last().is_some_and(|i| i.value.eq_ignore_ascii_case("_timestamp"))
        }
        Expr::Nested(inner) => is_timestamp_column(inner),
        _ => false,
    }
}

/// No column reference anywhere in it.
fn is_constant(e: &Expr) -> bool {
    let found = visit_expressions(e, |x| {
        if matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    found.is_continue()
}

fn function_name(e: &Expr) -> Option<String> {
    match e {
        Expr::Function(f) => f
            .name
            .0
            .last()
            .and_then(|p| p.as_ident())
            .map(|i| i.value.to_ascii_lowercase()),
        _ => None,
    }
}

const NOW_FUNCTIONS: &[&str] = &["now", "current_timestamp"];
const VOLATILE_FUNCTIONS: &[&str] = &[
    "now",
    "current_timestamp",
    "current_date",
    "current_time",
    "localtime",
    "localtimestamp",
    "random",
    "uuid",
];

fn has_volatile(stmt: &Statement) -> bool {
    visit_expressions(stmt, |e| match function_name(e) {
        Some(name) if VOLATILE_FUNCTIONS.contains(&name.as_str()) => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

fn split_and(e: Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::BinaryOp { left, op: BinaryOperator::And, right } => {
            split_and(*left, out);
            split_and(*right, out);
        }
        Expr::Nested(inner) if matches!(*inner, Expr::BinaryOp { op: BinaryOperator::And, .. }) => {
            split_and(*inner, out)
        }
        other => out.push(other),
    }
}

fn join_and(mut parts: Vec<Expr>) -> Option<Expr> {
    let first = if parts.is_empty() { return None } else { parts.remove(0) };
    Some(parts.into_iter().fold(first, |acc, e| Expr::BinaryOp {
        left: Box::new(acc),
        op: BinaryOperator::And,
        right: Box::new(e),
    }))
}

fn flip(op: &BinaryOperator) -> Option<BinaryOperator> {
    Some(match op {
        BinaryOperator::Gt => BinaryOperator::Lt,
        BinaryOperator::GtEq => BinaryOperator::LtEq,
        BinaryOperator::Lt => BinaryOperator::Gt,
        BinaryOperator::LtEq => BinaryOperator::GtEq,
        _ => return None,
    })
}

/// The time bounds a conjunct expresses, if it is one.
fn time_bounds_of(e: &Expr) -> Option<Vec<TimeBound>> {
    match e {
        Expr::BinaryOp { left, op, right } if flip(op).is_some() => {
            if is_timestamp_column(left) && is_constant(right) {
                Some(vec![TimeBound { op: op.clone(), constant: right.to_string() }])
            } else if is_timestamp_column(right) && is_constant(left) {
                Some(vec![TimeBound { op: flip(op)?, constant: left.to_string() }])
            } else {
                None
            }
        }
        Expr::Between { expr, negated: false, low, high }
            if is_timestamp_column(expr) && is_constant(low) && is_constant(high) =>
        {
            Some(vec![
                TimeBound { op: BinaryOperator::GtEq, constant: low.to_string() },
                TimeBound { op: BinaryOperator::LtEq, constant: high.to_string() },
            ])
        }
        Expr::Nested(inner) => time_bounds_of(inner),
        _ => None,
    }
}

/// `now()` as the literal it evaluates to at `nanos`, of `now_type`: the type
/// the engine's own `now()` has (its timezone comes from the session config).
fn now_literal(nanos: i64, now_type: &str) -> Option<Expr> {
    let sql = format!("SELECT arrow_cast({nanos}, '{}')", now_type.replace('\'', "''"));
    let statements = DFParser::parse_sql(&sql).ok()?;
    let DFStatement::Statement(ast) = statements.front()? else { return None };
    let Statement::Query(q) = ast.as_ref() else { return None };
    let SetExpr::Select(s) = q.body.as_ref() else { return None };
    match s.projection.first()? {
        SelectItem::UnnamedExpr(e) => Some(e.clone()),
        _ => None,
    }
}

/// Decide whether `sql` (the query each part runs) can be answered from parts,
/// and how. `None` means run it as before. `now_type` (the type of the
/// engine's `now()`) is given when time windows are on.
fn analyse(sql: &str, now_type: Option<&str>) -> Option<Plan> {
    let time_windows = now_type.is_some();
    let statements = DFParser::parse_sql(sql).ok()?;
    if statements.len() != 1 {
        return None;
    }
    let DFStatement::Statement(ast) = statements.front()? else { return None };
    let mut stmt: Statement = ast.as_ref().clone();

    // Exactly one table, read directly: no joins, derived tables, CTEs or
    // subqueries (each of those is a second relation).
    let mut relations = 0usize;
    let _ = visit_relations(&stmt, |_| {
        relations += 1;
        ControlFlow::<()>::Continue(())
    });
    if relations != 1 {
        return None;
    }
    let (base_table, reads) = {
        let Statement::Query(q) = &stmt else { return None };
        if q.with.is_some() {
            return None;
        }
        let SetExpr::Select(select) = q.body.as_ref() else { return None };
        if select.from.len() != 1 || !select.from[0].joins.is_empty() {
            return None;
        }
        let TableFactor::Table { name, .. } = &select.from[0].relation else { return None };
        if name.0.len() != 1 {
            return None;
        }
        let table = name.0.last()?.as_ident()?.value.clone();
        let lower = table.to_ascii_lowercase();
        if lower.ends_with("_hot") {
            return None; // the hot buffer alone: cheap, and nothing to reuse
        }
        match lower.strip_suffix("_cold") {
            Some(_) => (table[..table.len() - "_cold".len()].to_string(), Reads::Cold),
            None => (table, Reads::View),
        }
    };

    // Time conditions: fix `now()` inside them, then take them out of the key.
    let mut bounds: Vec<TimeBound> = Vec::new();
    let mut stripped_sql = None;
    if time_windows {
        let Statement::Query(q) = &mut stmt else { return None };
        let SetExpr::Select(select) = q.body.as_mut() else { return None };
        if let Some(selection) = select.selection.take() {
            let mut conjuncts = Vec::new();
            split_and(selection, &mut conjuncts);
            let now_nanos = chrono::Utc::now().timestamp_nanos_opt()?;
            let now = now_literal(now_nanos, now_type?)?;
            let mut rest = Vec::new();
            let mut time = Vec::new();
            for c in conjuncts {
                // `now()` is fixed only where it becomes a bound; anywhere else
                // it stays, and the query is volatile (not cached).
                let mut fixed = c.clone();
                let _ = visit_expressions_mut(&mut fixed, |e| {
                    if function_name(e).is_some_and(|n| NOW_FUNCTIONS.contains(&n.as_str())) {
                        *e = now.clone();
                    }
                    ControlFlow::<()>::Continue(())
                });
                match time_bounds_of(&fixed) {
                    Some(b) => {
                        bounds.extend(b);
                        time.push(fixed);
                    }
                    None => rest.push(c),
                }
            }
            if !time.is_empty() {
                select.selection = join_and(rest.clone());
                stripped_sql = Some(stmt.to_string());
            }
            let mut all = rest;
            all.extend(time);
            let Statement::Query(q) = &mut stmt else { return None };
            let SetExpr::Select(select) = q.body.as_mut() else { return None };
            select.selection = join_and(all);
        }
    }

    // Whatever is still volatile (`now()` outside a time condition, random()…)
    // makes every answer different.
    if has_volatile(&stmt) {
        return None;
    }
    let full_sql = if bounds.is_empty() { sql.to_string() } else { stmt.to_string() };
    Some(Plan { base_table, reads, full_sql, stripped_sql, bounds })
}

/// The type of the engine's `now()`, asked once.
async fn now_type(engine: &ColumnarQueryEngine) -> Option<&'static str> {
    static NOW_TYPE: tokio::sync::OnceCell<Option<String>> = tokio::sync::OnceCell::const_new();
    NOW_TYPE
        .get_or_init(|| async {
            let batches = engine
                .scratch_context()
                .sql("SELECT arrow_typeof(now())")
                .await
                .ok()?
                .collect()
                .await
                .ok()?;
            use chronik_columnar::datafusion::arrow::array::{Array, AsArray};
            let col = batches.first()?.column(0);
            if let Some(s) = col.as_string_opt::<i32>() {
                return (s.len() > 0).then(|| s.value(0).to_string());
            }
            col.as_string_view_opt().filter(|s| s.len() > 0).map(|s| s.value(0).to_string())
        })
        .await
        .as_deref()
}

/// Whether the merge can combine this query's parts, and how.
fn mergeable(strategy: &SqlMerge) -> bool {
    match strategy {
        SqlMerge::ScalarAggregate { post, .. } | SqlMerge::GroupedAggregate { post, .. } => {
            post.distinct_count.is_none() && post.quantile.is_none() && post.finish_sql.is_none()
        }
        _ => false,
    }
}

/// Combine parts. `finish` applies the query's own HAVING, ORDER BY, LIMIT and
/// divisions (the last combination); without it the result is itself a part.
fn combine(strategy: &SqlMerge, mut parts: Vec<SqlResponse>, finish: Option<usize>) -> SqlResponse {
    let first = parts.remove(0);
    match strategy {
        SqlMerge::ScalarAggregate { how, post } => {
            let mut merged = super::query_router::merge_scalar_aggregate(first, parts, how);
            if finish.is_some() {
                super::query_router::finish_derived(&mut merged, &post.derived);
                super::query_router::apply_finish(&mut merged.rows, post);
                merged.row_count = merged.rows.len();
            }
            merged
        }
        SqlMerge::GroupedAggregate { how, post } => match finish {
            Some(limit) => super::query_router::merge_grouped_aggregate(first, parts, how, post, limit),
            None => super::query_router::merge_grouped_aggregate(
                first,
                parts,
                how,
                &MergePlan::default(),
                usize::MAX,
            ),
        },
        _ => unreachable!("only mergeable strategies reach here"),
    }
}

/// Where a part reads from.
enum Source {
    Segment(String),
    Hot(Arc<dyn chronik_columnar::datafusion::datasource::TableProvider>),
}

/// Run `sql` over one part of the topic, under the topic's own table names.
async fn run_part(
    engine: &ColumnarQueryEngine,
    shape: &TopicSqlShape,
    plan: &Plan,
    sql: &str,
    source: Source,
    max_rows: usize,
    view: Option<Arc<chronik_columnar::HotColdView>>,
) -> Result<SqlResponse, String> {
    use chronik_columnar::datafusion::common::TableReference;
    let ctx = engine.scratch_context_with(view);
    let hot_name = format!("{}_hot", shape.base_table);
    let cold_name = format!("{}_cold", shape.base_table);
    let (has_hot, has_cold) = match source {
        Source::Segment(path) => {
            let schema = shape.cold_schema.clone().ok_or("no cold schema")?;
            ctx.register_table(
                TableReference::bare(cold_name.as_str()),
                ColumnarQueryEngine::single_segment_table(&path, schema, &shape.projected),
            )
            .map_err(|e| e.to_string())?;
            (false, true)
        }
        Source::Hot(provider) => {
            ctx.register_table(TableReference::bare(hot_name.as_str()), provider).map_err(|e| e.to_string())?;
            (true, false)
        }
    };
    if plan.reads == Reads::View {
        let view = super::sql_handler::unified_view_sql(
            &shape.view_cols,
            has_hot,
            has_cold,
            false,
            &hot_name,
            &cold_name,
        );
        ctx.sql(&format!("CREATE VIEW \"{}\" AS {}", shape.base_table, view))
            .await
            .map_err(|e| e.to_string())?;
    }
    let batches = ctx
        .sql(sql)
        .await
        .map_err(|e| e.to_string())?
        .limit(0, Some(max_rows.saturating_add(1)))
        .map_err(|e| e.to_string())?
        .collect()
        .await
        .map_err(|e| e.to_string())?;
    let mut columns: Vec<String> = Vec::new();
    let mut rows = Vec::new();
    for batch in batches {
        if columns.is_empty() {
            columns = batch.schema().fields().iter().map(|f| f.name().clone()).collect();
        }
        for row in 0..batch.num_rows() {
            let mut out = HashMap::with_capacity(columns.len());
            for (i, name) in columns.iter().enumerate() {
                out.insert(name.clone(), super::sql_handler::arrow_value_to_json(batch.column(i), row));
            }
            rows.push(out);
        }
    }
    Ok(SqlResponse {
        row_count: rows.len(),
        truncated: rows.len() > max_rows,
        columns,
        rows,
        execution_time_ms: 0,
        partial: false,
        incomplete_nodes: Vec::new(),
    })
}

/// How a segment relates to the query's time conditions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    Inside,
    Outside,
    Straddles,
}

/// Classify segments by their footer time ranges, evaluating the query's own
/// conditions (with the engine's coercions) at each segment's first and last
/// timestamp: the conditions are monotone in `_timestamp`, so holding at both
/// ends means holding throughout, and failing at both ends means failing
/// throughout.
async fn classify(
    engine: &ColumnarQueryEngine,
    bounds: &[TimeBound],
    ranges: &[Option<(i64, i64)>],
) -> Option<Vec<Fit>> {
    let mut values = Vec::new();
    for (i, r) in ranges.iter().enumerate() {
        if let Some((lo, hi)) = r {
            values.push(format!("({i}, {lo})"));
            values.push(format!("({i}, {hi})"));
        }
    }
    let mut fits = vec![Fit::Straddles; ranges.len()];
    if values.is_empty() {
        return Some(fits);
    }
    let conds: Vec<String> =
        bounds.iter().enumerate().map(|(i, b)| format!("({}) AS c{i}", b.predicate())).collect();
    let aggs: Vec<String> = (0..bounds.len())
        .map(|i| format!("bool_and(c{i}) AS a{i}, bool_or(c{i}) AS o{i}"))
        .collect();
    let sql = format!(
        "SELECT f, {} FROM (SELECT f, {} FROM (SELECT column1 AS f, \
         arrow_cast(column2, 'Timestamp(Millisecond, None)') AS _timestamp FROM (VALUES {}))) \
         GROUP BY f",
        aggs.join(", "),
        conds.join(", "),
        values.join(", ")
    );
    let batches = engine.scratch_context().sql(&sql).await.ok()?.collect().await.ok()?;
    use chronik_columnar::datafusion::arrow::array::{Array, AsArray};
    use chronik_columnar::datafusion::arrow::datatypes::Int64Type;
    for batch in batches {
        let f = batch.column(0).as_primitive_opt::<Int64Type>()?;
        for row in 0..batch.num_rows() {
            let idx = f.value(row) as usize;
            let mut inside = true;
            let mut outside = false;
            for i in 0..bounds.len() {
                let a = batch.column(1 + 2 * i).as_boolean_opt()?;
                let o = batch.column(2 + 2 * i).as_boolean_opt()?;
                let all = !a.is_null(row) && a.value(row);
                let any = !o.is_null(row) && o.value(row);
                inside &= all;
                outside |= !any;
            }
            if let Some(slot) = fits.get_mut(idx) {
                *slot = if inside {
                    Fit::Inside
                } else if outside {
                    Fit::Outside
                } else {
                    Fit::Straddles
                };
            }
        }
    }
    Some(fits)
}

fn shape_fingerprint(shape: &TopicSqlShape) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{:?}|{:?}", shape.view_cols, shape.projected).hash(&mut h);
    if let Some(schema) = &shape.cold_schema {
        format!("{:?}", schema.fields()).hash(&mut h);
    }
    h.finish()
}

/// Why a set of segments has no combined part.
enum FillEnd {
    /// A segment's part has more rows than are kept.
    TooLarge,
    Failed(String),
}

/// The combined part of `segments` (path, cache key) for the query keyed
/// `key_sql`: each segment's part from the cache or computed and kept, and
/// their combination kept under `set_key`. With it, the parts found and the
/// parts computed.
#[allow(clippy::too_many_arguments)]
async fn set_part(
    engine: &ColumnarQueryEngine,
    shape: &TopicSqlShape,
    plan: &Plan,
    strategy: &SqlMerge,
    key_sql: &str,
    segments: &[(String, String)],
    set_key: Option<&str>,
    concurrency: usize,
) -> Result<(Arc<Partial>, u64, u64), FillEnd> {
    let cfg = config();
    let cache = Cache::shared();
    let mut segment_parts: Vec<Option<Arc<Partial>>> = segments.iter().map(|(_, k)| cache.get(k)).collect();
    let hits = segment_parts.iter().filter(|p| p.is_some()).count() as u64;
    let missing: Vec<usize> = (0..segments.len()).filter(|&j| segment_parts[j].is_none()).collect();
    let misses = missing.len() as u64;
    let computed: Vec<(usize, Result<SqlResponse, String>)> = stream::iter(missing)
        .map(|j| {
            let path = segments[j].0.clone();
            async move { (j, run_part(engine, shape, plan, key_sql, Source::Segment(path), cfg.max_rows, None).await) }
        })
        .buffer_unordered(concurrency.max(1))
        .collect()
        .await;
    for (j, result) in computed {
        match result {
            Ok(r) if r.truncated => return Err(FillEnd::TooLarge),
            Ok(r) => {
                let p = Arc::new(Partial::from_response(r));
                cache.put(segments[j].1.clone(), p.clone());
                segment_parts[j] = Some(p);
            }
            Err(e) => return Err(FillEnd::Failed(e)),
        }
    }
    let responses: Vec<SqlResponse> =
        segment_parts.into_iter().map(|p| p.expect("every segment computed").to_response()).collect();
    let set = Arc::new(Partial::from_response(combine(strategy, responses, None)));
    if let Some(k) = set_key {
        cache.put(k.to_string(), set.clone());
    }
    Ok((set, hits, misses))
}

/// What [`fill_behind`] computes, owned: the request it serves goes on
/// without it.
struct Fill {
    engine: Arc<ColumnarQueryEngine>,
    shape: Arc<TopicSqlShape>,
    plan: Arc<Plan>,
    /// The query as asked (its merge strategy is derived from it again).
    sql: String,
    key_sql: String,
    /// The key the cache knows the query by.
    query_key: String,
    segments: Vec<(String, String)>,
    set_key: Option<String>,
}

/// Compute a query's missing parts on a task of their own, unless one is at
/// it already. On the runtime the request runs on (the query runtime: its
/// threads are niced and apart from those serving Kafka clients), with half
/// the request path's concurrency: nobody waits for it.
fn fill_behind(fill: Fill) {
    let cache = Cache::shared();
    if !cache.start_fill(&fill.query_key) {
        return;
    }
    /// Clears the mark however the task ends.
    struct Filling(String);
    impl Drop for Filling {
        fn drop(&mut self) {
            Cache::shared().end_fill(&self.0);
        }
    }
    let filling = Filling(fill.query_key.clone());
    tokio::spawn(async move {
        let _filling = filling;
        let started = std::time::Instant::now();
        let strategy = super::query_router::sql_merge_strategy(&fill.sql);
        let concurrency = (config().concurrency / 2).max(1);
        let end = set_part(
            &fill.engine,
            &fill.shape,
            &fill.plan,
            &strategy,
            &fill.key_sql,
            &fill.segments,
            fill.set_key.as_deref(),
            concurrency,
        )
        .await;
        match end {
            Ok((_, _, computed)) => {
                MetricsRecorder::record_sql_result_cache(0, computed);
                debug!(
                    query = %fill.sql,
                    segments = fill.segments.len(),
                    computed,
                    ms = started.elapsed().as_millis() as u64,
                    "SQL result cache filled behind a request"
                );
            }
            Err(FillEnd::TooLarge) => {
                debug!(query = %fill.sql, "SQL result cache: a segment's part is too large to keep");
                cache.refuse(&fill.query_key);
            }
            Err(FillEnd::Failed(e)) => {
                debug!(query = %fill.sql, error = %e, "SQL result cache: filling behind a request failed");
            }
        }
    });
}

/// Answer `sql` from cached and freshly computed parts, or `None` to have the
/// caller run it as before.
pub(super) async fn try_execute(
    state: &UnifiedApiState,
    engine: &ColumnarQueryEngine,
    sql: &str,
    limit: usize,
) -> Option<SqlResponse> {
    let cfg = config();
    if cfg.budget == 0 {
        return None;
    }
    let started = std::time::Instant::now();
    let strategy = super::query_router::sql_merge_strategy(sql);
    if !mergeable(&strategy) {
        return None;
    }
    let part_sql = match &strategy {
        SqlMerge::ScalarAggregate { post, .. } | SqlMerge::GroupedAggregate { post, .. } => {
            post.node_sql.clone().unwrap_or_else(|| sql.to_string())
        }
        _ => return None,
    };
    let now_type = if cfg.time_windows { now_type(engine).await } else { None };
    let plan = Arc::new(analyse(&part_sql, now_type)?);
    let shape = state.sql_tables.shape_for_table(&plan.base_table)?;
    if !shape.has_cold || shape.cold_dedup || shape.cold_schema.is_none() {
        return None;
    }
    // The key the cache knows this query by: without its time conditions when
    // segments can be judged against them.
    let fp = shape_fingerprint(&shape);
    let key_sql = plan.stripped_sql.clone().unwrap_or_else(|| plan.full_sql.clone());
    let cache = Cache::shared();
    if !cache.admit(&format!("{fp}|{key_sql}"), cfg.min_uses) {
        return None;
    }

    // The hot buffer's snapshot first, then the segments: those listed then
    // hold every record at or below the snapshot's bounds, and a segment
    // whose records are all above them is the hot part's (#201). Listed
    // first, a flush in between put its records in neither part.
    let reads_hot = plan.reads == Reads::View && shape.has_hot;
    let view = reads_hot.then(|| Arc::new(chronik_columnar::HotColdView::new(state.hot_buffer.clone())));
    let snapshot = match &view {
        Some(view) => view.topic(&shape.topic).await,
        None => None,
    };
    let mut paths = Vec::new();
    for file in super::sql_handler::owned_parquet_files(state, &shape.topic).await {
        let read = snapshot
            .as_ref()
            .map_or(chronik_columnar::BoundedRead::Whole, |s| chronik_columnar::bounded_read(&file, &s.bounds));
        match read {
            chronik_columnar::BoundedRead::Whole => paths.push(file.path),
            chronik_columnar::BoundedRead::Skip => {}
            // A segment straddling the bound would need its rows filtered:
            // let the engine answer.
            chronik_columnar::BoundedRead::Filtered => return None,
        }
    }
    let ids: Vec<Option<String>> = paths.iter().map(|p| segment_identity(p)).collect();

    // Which query each segment runs, and whether its result can be kept.
    let fits = if plan.stripped_sql.is_some() {
        let ranges: Vec<Option<(i64, i64)>> = paths
            .iter()
            .zip(&ids)
            .map(|(p, id)| id.as_ref().and_then(|id| cache.range(id, p)))
            .collect();
        classify(engine, &plan.bounds, &ranges).await?
    } else {
        vec![Fit::Inside; paths.len()]
    };
    // Reused segments: run the key query, cacheable. Straddling or remote
    // segments: run the full query, not kept.
    let mut reused: Vec<(usize, String)> = Vec::new();
    let mut fresh: Vec<usize> = Vec::new();
    for (i, fit) in fits.iter().enumerate() {
        match (fit, &ids[i]) {
            (Fit::Outside, _) => {}
            (Fit::Inside, Some(id)) => reused.push((i, format!("seg|{fp}|{id}|{key_sql}"))),
            _ => fresh.push(i),
        }
    }

    let mut hits = 0u64;
    let mut misses = 0u64;
    let mut parts: Vec<SqlResponse> = Vec::new();

    // The set of reused segments as one entry.
    let set_key = if reused.is_empty() {
        None
    } else {
        let mut members: Vec<&str> = reused.iter().map(|(i, _)| ids[*i].as_deref().unwrap_or("")).collect();
        members.sort_unstable();
        Some(format!("set|{fp}|{key_sql}|{}", members.join(";")))
    };
    let kept_set = set_key.as_deref().and_then(|k| cache.get(k));
    if let Some(p) = kept_set {
        hits += 1;
        parts.push(p.to_response());
    } else if !reused.is_empty() {
        let query_key = format!("{fp}|{key_sql}");
        let segments: Vec<(String, String)> =
            reused.iter().map(|(i, k)| (paths[*i].clone(), k.clone())).collect();
        // Many parts to compute: the engine answers this request, and the
        // parts are there for the next (#256).
        if cache.lacking(segments.iter().map(|(_, k)| k.as_str())) > INLINE_FILL_MAX {
            if let Some(engine) = state.query_engine.clone() {
                fill_behind(Fill {
                    engine,
                    shape: shape.clone(),
                    plan: plan.clone(),
                    sql: sql.to_string(),
                    key_sql,
                    query_key,
                    segments,
                    set_key,
                });
            }
            return None;
        }
        match set_part(engine, &shape, &plan, &strategy, &key_sql, &segments, set_key.as_deref(), cfg.concurrency).await {
            Ok((set, h, m)) => {
                hits += h;
                misses += m;
                parts.push(set.to_response());
            }
            Err(FillEnd::TooLarge) => {
                debug!(query = %sql, "SQL result cache: a segment's part is too large to keep");
                cache.refuse(&query_key);
                return None;
            }
            Err(FillEnd::Failed(e)) => {
                debug!(query = %sql, error = %e, "SQL result cache: a segment's part failed; running the query as before");
                return None;
            }
        }
    }

    // Straddling and remote segments, and the hot buffer: always computed.
    let mut sources: Vec<Source> = fresh.iter().map(|&i| Source::Segment(paths[i].clone())).collect();
    if plan.reads == Reads::View && shape.has_hot {
        sources.push(Source::Hot(super::sql_handler::hot_table_provider(state, &shape.topic)?));
    }
    let computed: Vec<Result<SqlResponse, String>> = stream::iter(sources)
        .map(|source| {
            let shape = &shape;
            let plan = &plan;
            let view = view.clone();
            async move { run_part(engine, shape, plan, &plan.full_sql, source, cfg.max_rows, view).await }
        })
        .buffer_unordered(cfg.concurrency)
        .collect()
        .await;
    for result in computed {
        match result {
            Ok(r) if r.truncated => return None,
            Ok(r) => parts.push(r),
            Err(e) => {
                debug!(query = %sql, error = %e, "SQL result cache: a part failed; running the query as before");
                return None;
            }
        }
    }
    if parts.is_empty() {
        return None; // nothing in range anywhere: let the engine shape the empty answer
    }
    MetricsRecorder::record_sql_result_cache(hits, misses);

    let mut response = combine(&strategy, parts, Some(limit));
    response.execution_time_ms = started.elapsed().as_millis() as u64;
    debug!(query = %sql, hits, misses, ms = response.execution_time_ms, "SQL answered from the result cache");
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_NOW: &str = "Timestamp(Nanosecond, Some(\"+00:00\"))";

    #[test]
    fn plain_aggregate_over_the_view_is_analysed() {
        let p = analyse("SELECT _partition, COUNT(*) FROM t GROUP BY _partition", Some(TEST_NOW)).unwrap();
        assert_eq!(p.base_table, "t");
        assert_eq!(p.reads, Reads::View);
        assert!(p.stripped_sql.is_none());
        assert!(p.bounds.is_empty());
    }

    #[test]
    fn cold_table_is_recognised_and_hot_refused() {
        let p = analyse("SELECT COUNT(*) FROM t_cold", Some(TEST_NOW)).unwrap();
        assert_eq!((p.base_table.as_str(), p.reads), ("t", Reads::Cold));
        assert!(analyse("SELECT COUNT(*) FROM t_hot", Some(TEST_NOW)).is_none());
    }

    #[test]
    fn joins_subqueries_and_ctes_are_refused() {
        assert!(analyse("SELECT COUNT(*) FROM a JOIN b ON a.x = b.x", Some(TEST_NOW)).is_none());
        assert!(analyse("SELECT COUNT(*) FROM t WHERE x IN (SELECT x FROM u)", Some(TEST_NOW)).is_none());
        assert!(analyse("WITH c AS (SELECT * FROM t) SELECT COUNT(*) FROM c", Some(TEST_NOW)).is_none());
        assert!(analyse("SELECT COUNT(*) FROM (SELECT * FROM t)", Some(TEST_NOW)).is_none());
    }

    #[test]
    fn volatile_functions_outside_time_conditions_are_refused() {
        assert!(analyse("SELECT COUNT(*), now() FROM t", Some(TEST_NOW)).is_none());
        assert!(analyse("SELECT COUNT(*) FROM t WHERE random() < 0.5", Some(TEST_NOW)).is_none());
    }

    #[test]
    fn time_conditions_leave_the_key_and_now_is_fixed() {
        let p = analyse(
            "SELECT level, COUNT(*) FROM t WHERE level <> 'debug' AND _timestamp >= now() - INTERVAL '1 hour' GROUP BY level",
            Some(TEST_NOW),
        )
        .unwrap();
        assert_eq!(p.bounds.len(), 1);
        let stripped = p.stripped_sql.unwrap();
        assert!(!stripped.contains("_timestamp"), "{stripped}");
        assert!(stripped.contains("level <> 'debug'"), "{stripped}");
        assert!(!p.full_sql.to_lowercase().contains("now()"), "{}", p.full_sql);
        assert!(p.full_sql.contains("arrow_cast"), "{}", p.full_sql);
    }

    #[test]
    fn between_and_reversed_comparisons_are_bounds() {
        let p = analyse(
            "SELECT COUNT(*) FROM t WHERE 1000 < _timestamp AND _timestamp BETWEEN 1 AND 2",
            Some(TEST_NOW),
        )
        .unwrap();
        let ops: Vec<String> = p.bounds.iter().map(|b| b.op.to_string()).collect();
        assert_eq!(ops, vec![">", ">=", "<="]);
        assert_eq!(p.stripped_sql.unwrap(), "SELECT COUNT(*) FROM t");
    }

    #[test]
    fn a_disjunction_with_time_is_not_a_bound() {
        let p = analyse("SELECT COUNT(*) FROM t WHERE _timestamp > 5 OR x = 1", Some(TEST_NOW)).unwrap();
        assert!(p.bounds.is_empty());
        assert!(p.stripped_sql.is_none());
    }

    #[test]
    fn time_windows_off_keeps_now_volatile() {
        assert!(analyse("SELECT COUNT(*) FROM t WHERE _timestamp > now()", None).is_none());
    }

    #[test]
    fn admission_counts_uses_and_refusal_sticks() {
        let c = Cache { budget: 1 << 20, state: Mutex::new(State::default()) };
        assert!(!c.admit("q", 2));
        assert!(c.admit("q", 2));
        c.refuse("q");
        assert!(!c.admit("q", 2));
    }

    #[test]
    fn eviction_keeps_the_budget() {
        let c = Cache { budget: 4096, state: Mutex::new(State::default()) };
        for i in 0..100 {
            let p = Arc::new(Partial { columns: vec!["n".into()], rows: vec![HashMap::from([("n".to_string(), Value::from(i))])] });
            c.put(format!("k{i}"), p);
        }
        let s = c.state.lock().unwrap();
        assert!(s.bytes <= 4096);
        assert!(s.entries.contains_key("k99"));
        assert!(!s.entries.contains_key("k0"));
    }

    #[tokio::test]
    async fn segments_are_classified_by_their_time_range() {
        let engine = ColumnarQueryEngine::new();
        let bounds = vec![
            TimeBound { op: BinaryOperator::GtEq, constant: "arrow_cast(1000, 'Timestamp(Millisecond, None)')".into() },
            TimeBound { op: BinaryOperator::Lt, constant: "arrow_cast(2000, 'Timestamp(Millisecond, None)')".into() },
        ];
        let ranges = vec![Some((1000, 1999)), Some((0, 999)), Some((1500, 2500)), None, Some((2000, 3000))];
        let fits = classify(&engine, &bounds, &ranges).await.unwrap();
        assert_eq!(fits, vec![Fit::Inside, Fit::Outside, Fit::Straddles, Fit::Straddles, Fit::Outside]);
    }

    #[tokio::test]
    async fn the_now_literal_has_the_type_of_now() {
        let engine = ColumnarQueryEngine::new();
        let ty = now_type(&engine).await.expect("now() has a type");
        let lit = now_literal(1_700_000_000_000_000_000, ty).unwrap();
        let sql = format!("SELECT arrow_typeof({lit}) = arrow_typeof(now()) AS same");
        let batches = engine.scratch_context().sql(&sql).await.unwrap().collect().await.unwrap();
        use chronik_columnar::datafusion::arrow::array::AsArray;
        assert!(batches[0].column(0).as_boolean().value(0));
    }
}
