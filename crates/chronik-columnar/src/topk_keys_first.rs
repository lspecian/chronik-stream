//! `ORDER BY ... LIMIT n` over a topic finds its `n` rows by their keys first
//! (#282).
//!
//! A topic's scan is split over as many partitions as the node has cores, and
//! every row group starts decoding at once. The running top-n that DataFusion
//! hands the scan as a filter is still empty when a row group's filter is
//! evaluated, so every row passes, and a "latest 100 logs" statement decoded
//! the `_value` of every record to return 100 (1.7M records: 240 ms and 3 GB
//! under four clients).
//!
//! This rule plans such a statement in two steps: the top `n` of the sort
//! keys and each row's `(_partition, _offset)`, which reads only the columns
//! the sort needs; then the rows with those positions, joined back. The join
//! hands the `n` positions to the second scan before it starts, and with
//! filter pushdown (#267) only those rows' other columns are decoded (33 ms).
//!
//! It applies to a sort with a limit whose input is a chain of projections,
//! filters and aliases over the scans of one topic (its table, or the union
//! of its hot and Parquet tables), when the output holds a column the sort
//! does not read and that is costly to decode (`_value`, text, nested). The
//! second step does not apply the filters again: `(_partition, _offset)`
//! names one record, and the first step already chose it by them.
//! Nothing volatile (`random()`) may be in the chain or the sort.

use std::collections::HashSet;
use std::sync::Arc;

use datafusion::arrow::datatypes::DataType;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, Result};
use datafusion::logical_expr::{col, Expr, FetchType, JoinType, LogicalPlan, LogicalPlanBuilder, Projection, SkipType, Sort};
use datafusion::optimizer::AnalyzerRule;

/// Largest `n` planned in two steps: past it the first step's result is a
/// table of its own, and the scans are no longer what costs.
const MAX_FETCH: usize = 10_000;

/// Names the rule gives the positions it adds. A sort whose input already
/// has them is one this rule planned.
const PARTITION: &str = "__chronik_topk_partition";
const OFFSET: &str = "__chronik_topk_offset";
const KEYS: &str = "__chronik_topk_keys";

#[derive(Debug, Default)]
pub struct TopKKeysFirst;

impl AnalyzerRule for TopKKeysFirst {
    fn name(&self) -> &str {
        "chronik_topk_keys_first"
    }

    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        // The SQL planner puts `LIMIT n OFFSET m` above the sort, as a limit
        // node, with the projection that drops sort keys not selected in
        // between when there are such; the optimizer moves the limit into the
        // sort later. All three shapes.
        plan.transform_up(|node| match &node {
            LogicalPlan::Limit(limit) => {
                let (Ok(SkipType::Literal(skip)), Ok(FetchType::Literal(Some(fetch)))) =
                    (limit.get_skip_type(), limit.get_fetch_type())
                else {
                    return Ok(Transformed::no(node));
                };
                let wanted = skip.saturating_add(fetch);
                let below = limit.input.as_ref();
                let (sort, between) = match below {
                    LogicalPlan::Sort(sort) => (sort, None),
                    LogicalPlan::Projection(p) => match p.input.as_ref() {
                        LogicalPlan::Sort(sort) if p.expr.iter().all(|e| matches!(e, Expr::Column(_))) => (sort, Some(below)),
                        _ => return Ok(Transformed::no(node)),
                    },
                    _ => return Ok(Transformed::no(node)),
                };
                let fetch = sort.fetch.map_or(wanted, |f| f.min(wanted));
                let Some(planned) = keys_first(sort, fetch)? else { return Ok(Transformed::no(node)) };
                let input = match between {
                    Some(projection) => projection.with_new_exprs(projection.expressions(), vec![planned])?,
                    None => planned,
                };
                Ok(Transformed::yes(node.with_new_exprs(node.expressions(), vec![input])?))
            }
            LogicalPlan::Sort(sort) => match sort.fetch {
                Some(fetch) => match keys_first(sort, fetch)? {
                    Some(plan) => Ok(Transformed::yes(plan)),
                    None => Ok(Transformed::no(node)),
                },
                None => Ok(Transformed::no(node)),
            },
            _ => Ok(Transformed::no(node)),
        })
        .map(|t| t.data)
    }
}

/// `sort`'s first `fetch` rows planned in two steps, or `None` when it is not
/// a sort this rule handles.
fn keys_first(sort: &Sort, fetch: usize) -> Result<Option<LogicalPlan>> {
    if !(1..=MAX_FETCH).contains(&fetch) {
        return Ok(None);
    }
    let LogicalPlan::Projection(projection) = sort.input.as_ref() else { return Ok(None) };
    if projection.schema.fields().iter().any(|f| f.name() == PARTITION || f.name() == OFFSET) {
        return Ok(None);
    }
    if sort.expr.iter().any(|s| s.expr.is_volatile()) || projection.expr.iter().any(Expr::is_volatile) {
        return Ok(None);
    }
    if !over_one_topic(projection.input.as_ref()) {
        return Ok(None);
    }
    // Worth it only when the output holds a costly column the sort leaves alone.
    let read_by_sort: HashSet<Column> =
        sort.expr.iter().flat_map(|s| s.expr.column_refs()).cloned().collect();
    let costly_left = projection
        .schema
        .iter()
        .any(|(qualifier, field)| costly(field.data_type()) && !read_by_sort.contains(&Column::new(qualifier.cloned(), field.name())));
    if !costly_left {
        return Ok(None);
    }
    // The positions, from the projection's input.
    let input = projection.input.as_ref();
    let position = |name: &str| -> Option<Expr> {
        let (qualifier, field) = input.schema().qualified_field_with_unqualified_name(name).ok()?;
        Some(Expr::Column(Column::new(qualifier.cloned(), field.name())))
    };
    let (Some(partition), Some(offset)) = (position("_partition"), position("_offset")) else { return Ok(None) };

    // The projection, carrying the positions too.
    let mut with_positions = projection.expr.clone();
    with_positions.push(partition.alias(PARTITION));
    with_positions.push(offset.alias(OFFSET));
    let extended = |input: Arc<LogicalPlan>| -> Result<LogicalPlan> {
        Ok(LogicalPlan::Projection(Projection::try_new(with_positions.clone(), input)?))
    };

    // Step one: the positions of the top `fetch` rows, by the sort's keys.
    let keys = LogicalPlanBuilder::from(extended(Arc::clone(&projection.input))?)
        .sort_with_limit(sort.expr.clone(), Some(fetch))?
        .project(vec![col(PARTITION), col(OFFSET)])?
        .alias(KEYS)?
        .build()?;

    // Step two: those rows, the chain's filters left out. The positions are
    // the join's build side (left), so it hands them to the rows' scan as a
    // filter; a semi join returns each row once and only the rows' columns.
    let rows = extended(Arc::new(without_filters(projection.input.as_ref().clone())?))?;
    let joined = LogicalPlanBuilder::from(keys)
        .join(
            rows,
            JoinType::RightSemi,
            (vec![Column::new(Some(KEYS), PARTITION), Column::new(Some(KEYS), OFFSET)], vec![
                Column::from_name(PARTITION),
                Column::from_name(OFFSET),
            ]),
            None,
        )?
        .sort_with_limit(sort.expr.clone(), Some(fetch))?
        .build()?;

    // The sort's own output: the projection's columns, the positions dropped.
    let output: Vec<Expr> =
        projection.schema.iter().map(|(qualifier, field)| Expr::Column(Column::new(qualifier.cloned(), field.name()))).collect();
    let plan = LogicalPlanBuilder::from(joined).project(output)?.build()?;
    if plan.schema().as_ref() != sort.input.schema().as_ref() {
        // Not what the plan above expects: leave the sort as it was.
        return Ok(None);
    }
    Ok(Some(plan))
}

/// Whether `plan` is projections, filters and aliases over the scans of one
/// topic, each of which holds `_partition` and `_offset`.
fn over_one_topic(plan: &LogicalPlan) -> bool {
    let mut tables = HashSet::new();
    fn walk(plan: &LogicalPlan, tables: &mut HashSet<String>) -> bool {
        match plan {
            LogicalPlan::TableScan(scan) => {
                let schema = scan.source.schema();
                if schema.index_of("_partition").is_err() || schema.index_of("_offset").is_err() {
                    return false;
                }
                let name = scan.table_name.table();
                let topic = name.strip_suffix("_hot").or_else(|| name.strip_suffix("_cold")).unwrap_or(name);
                tables.insert(topic.to_string());
                scan.fetch.is_none() && scan.skip.is_none()
            }
            LogicalPlan::Projection(p) => !p.expr.iter().any(Expr::is_volatile) && walk(&p.input, tables),
            LogicalPlan::Filter(f) => !f.predicate.is_volatile() && walk(&f.input, tables),
            LogicalPlan::SubqueryAlias(a) => walk(&a.input, tables),
            LogicalPlan::Union(u) => u.inputs.iter().all(|i| walk(i, tables)),
            _ => false,
        }
    }
    walk(plan, &mut tables) && tables.len() == 1
}

/// `plan` with its filters taken out (their nodes keep the schema).
fn without_filters(plan: LogicalPlan) -> Result<LogicalPlan> {
    plan.transform_up(|node| match node {
        LogicalPlan::Filter(filter) => Ok(Transformed::yes(Arc::unwrap_or_clone(filter.input))),
        other => Ok(Transformed::no(other)),
    })
    .map(|t| t.data)
}

/// Columns whose values are long enough that decoding them for every row
/// costs more than finding the rows first.
fn costly(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::List(_)
            | DataType::LargeList(_)
            | DataType::ListView(_)
            | DataType::Struct(_)
            | DataType::Map(_, _)
    )
}

