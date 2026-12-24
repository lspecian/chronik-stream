//! Projected columns computed from the message value at query time, several
//! from one parse.
//!
//! A projected column a segment lacks (written before the column was declared)
//! and every projected column of records not yet in Parquet is computed from
//! `_value`. Each such expression parsed the messages for itself, so a query
//! over ten of them parsed every message ten times. The expressions of one
//! plan node over one value column share a [`DerivedColumns`] instead: the
//! first asked for a batch parses it and computes the columns of all, and the
//! others take theirs from there. Only the computed columns are kept, never
//! the parsed messages, which are several times the size of the batch.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use datafusion::arrow::array::{new_null_array, Array, ArrayRef, RecordBatch};
use datafusion::arrow::datatypes::{Field, FieldRef, Schema};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode};
use datafusion::error::{DataFusionError, Result as DFResult};
use datafusion::logical_expr::ColumnarValue;
use datafusion::physical_expr::expressions::Literal;
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::filter::{FilterExec, FilterExecBuilder};
use datafusion::physical_plan::projection::{ProjectionExec, ProjectionExpr};
use datafusion::physical_plan::ExecutionPlan;

use crate::projection::ColumnSpec;
use crate::udfs::{json_project_udf_name, project_binary_columns, JsonProjectUdf};

/// Batches whose columns are kept at once. A plan node is evaluated by one
/// task per partition, each a batch at a time; past this the oldest is
/// dropped, and computed again if it is still asked for.
const MAX_BATCHES: usize = 64;

/// The columns one batch of values gave.
struct Computed {
    /// The values array. While this exists its address is not reused, so equal
    /// addresses mean the same array; it does not keep the values alive.
    values: Weak<dyn Array>,
    columns: Vec<ArrayRef>,
}


/// The projected columns a group of expressions computes from the same values.
#[derive(Default)]
pub(crate) struct DerivedColumns {
    specs: Mutex<Vec<ColumnSpec>>,
    computed: Mutex<VecDeque<Computed>>,
    /// The values are a Parquet file's, not records still waiting for one:
    /// the file lacks a column the topic projects now, and its rows are
    /// counted (`chronik_sql_derived_file_rows_total`). The Parquet merge job
    /// rewrites such files with the column (#259), so the count stops rising
    /// once it has.
    of_file: bool,
}

impl fmt::Debug for DerivedColumns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DerivedColumns").field("specs", &self.specs).finish_non_exhaustive()
    }
}

impl DerivedColumns {
    /// A group for the messages of a Parquet file that lacks the columns.
    pub(crate) fn of_file() -> Self {
        Self { of_file: true, ..Self::default() }
    }

    /// The expression of `spec` over `value`, computed with the others of this
    /// group.
    pub(crate) fn column(self: &Arc<Self>, value: Arc<dyn PhysicalExpr>, spec: ColumnSpec) -> Arc<dyn PhysicalExpr> {
        let mut specs = self.specs.lock().unwrap_or_else(PoisonError::into_inner);
        if !specs.contains(&spec) {
            specs.push(spec.clone());
        }
        drop(specs);
        Arc::new(DerivedColumnExpr { value, spec, group: self.clone() })
    }

    /// `spec` for `values`; `None` when they are not binary.
    fn get(&self, values: &ArrayRef, spec: &ColumnSpec) -> Option<ArrayRef> {
        let specs = self.specs.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let index = specs.iter().position(|s| s == spec)?;
        let at = Arc::as_ptr(values).cast::<()>();
        {
            let computed = self.computed.lock().unwrap_or_else(PoisonError::into_inner);
            // A spec added since has no column there: the batch is computed anew.
            let found = computed.iter().rev().find(|c| c.values.as_ptr().cast::<()>() == at);
            if let Some(column) = found.and_then(|c| c.columns.get(index)) {
                return Some(column.clone());
            }
        }
        let columns = project_binary_columns(values.as_ref(), &specs)?;
        if self.of_file {
            chronik_monitoring::MetricsRecorder::record_sql_derived_file_rows(values.len() as u64);
        }
        let column = columns[index].clone();
        if columns.len() > 1 {
            let mut computed = self.computed.lock().unwrap_or_else(PoisonError::into_inner);
            computed.retain(|c| c.values.strong_count() > 0 && c.values.as_ptr().cast::<()>() != at);
            if computed.len() >= MAX_BATCHES {
                computed.pop_front();
            }
            computed.push_back(Computed { values: Arc::downgrade(values), columns });
        }
        Some(column)
    }
}

/// A projected column computed from the message value column.
#[derive(Debug)]
struct DerivedColumnExpr {
    value: Arc<dyn PhysicalExpr>,
    spec: ColumnSpec,
    group: Arc<DerivedColumns>,
}

// The group is how the column is computed, not what it is.
impl PartialEq for DerivedColumnExpr {
    fn eq(&self, other: &Self) -> bool {
        self.value.eq(&other.value) && self.spec == other.spec
    }
}

impl Eq for DerivedColumnExpr {}

impl std::hash::Hash for DerivedColumnExpr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.value.hash(state);
        self.spec.hash(state);
    }
}

impl fmt::Display for DerivedColumnExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({}, {})", json_project_udf_name(self.spec.ty), self.value, self.spec.paths_literal())
    }
}

impl PhysicalExpr for DerivedColumnExpr {
    fn return_field(&self, _input_schema: &Schema) -> DFResult<FieldRef> {
        Ok(Arc::new(Field::new(&self.spec.name, self.spec.ty.sql_arrow_type(), true)))
    }

    fn evaluate(&self, batch: &RecordBatch) -> DFResult<ColumnarValue> {
        let values = self.value.evaluate(batch)?.into_array(batch.num_rows())?;
        Ok(ColumnarValue::Array(
            self.group
                .get(&values, &self.spec)
                .unwrap_or_else(|| new_null_array(&self.spec.ty.sql_arrow_type(), batch.num_rows())),
        ))
    }

    fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
        vec![&self.value]
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn PhysicalExpr>>,
    ) -> DFResult<Arc<dyn PhysicalExpr>> {
        match (children.pop(), children.is_empty()) {
            (Some(value), true) => {
                Ok(Arc::new(DerivedColumnExpr { value, spec: self.spec.clone(), group: self.group.clone() }))
            }
            _ => Err(DataFusionError::Internal(format!("{self}: expected exactly one child"))),
        }
    }

    fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Has the `json_project_*` calls of a plan node (the columns of records not
/// yet in Parquet, in a topic's view) compute their columns together.
#[derive(Debug, Default)]
pub(crate) struct ShareMessageParsing;

/// A `json_project_*` call: what it projects, and out of what.
fn projection_call(expr: &Arc<dyn PhysicalExpr>) -> Option<(&Arc<dyn PhysicalExpr>, ColumnSpec)> {
    let call = expr.downcast_ref::<ScalarFunctionExpr>()?;
    let udf = call.fun().inner().downcast_ref::<JsonProjectUdf>()?;
    let [value, paths] = call.args() else { return None };
    // Text is read by the function itself; a group reads binary only.
    Some((value, udf.spec(paths.downcast_ref::<Literal>()?.value()).ok()?))
}

/// `exprs` with their calls over one value in one group; `None` when no two
/// share a value.
fn share(exprs: &[Arc<dyn PhysicalExpr>], input: &Schema) -> DFResult<Option<Vec<Arc<dyn PhysicalExpr>>>> {
    use datafusion::arrow::datatypes::DataType::{Binary, BinaryView, LargeBinary};
    let mut found: Vec<(Arc<dyn PhysicalExpr>, Vec<ColumnSpec>)> = Vec::new();
    for expr in exprs {
        expr.apply(|e| {
            if let Some((value, spec)) = projection_call(e) {
                if matches!(value.data_type(input)?, Binary | LargeBinary | BinaryView) {
                    match found.iter_mut().find(|(v, _)| v == value) {
                        Some((_, specs)) if !specs.contains(&spec) => specs.push(spec),
                        Some(_) => {}
                        None => found.push((value.clone(), vec![spec])),
                    }
                }
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })?;
    }
    let groups: Vec<_> = found
        .into_iter()
        .filter(|(_, specs)| specs.len() > 1)
        .map(|(value, _)| (value, Arc::new(DerivedColumns::default())))
        .collect();
    if groups.is_empty() {
        return Ok(None);
    }
    exprs
        .iter()
        .map(|expr| {
            expr.clone()
                .transform(|e| {
                    let shared = projection_call(&e).and_then(|(value, spec)| {
                        let (_, group) = groups.iter().find(|(v, _)| v == value)?;
                        Some(group.column(value.clone(), spec))
                    });
                    Ok(shared.map_or_else(|| Transformed::no(e), Transformed::yes))
                })
                .data()
        })
        .collect::<DFResult<Vec<_>>>()
        .map(Some)
}

impl PhysicalOptimizerRule for ShareMessageParsing {
    fn optimize(&self, plan: Arc<dyn ExecutionPlan>, _config: &ConfigOptions) -> DFResult<Arc<dyn ExecutionPlan>> {
        plan.transform_up(|node| {
            if let Some(projection) = node.downcast_ref::<ProjectionExec>() {
                let exprs: Vec<_> = projection.expr().iter().map(|p| p.expr.clone()).collect();
                if let Some(shared) = share(&exprs, &projection.input().schema())? {
                    let exprs = shared
                        .into_iter()
                        .zip(projection.expr())
                        .map(|(expr, was)| ProjectionExpr { expr, alias: was.alias.clone() });
                    let new = ProjectionExec::try_new(exprs, projection.input().clone())?;
                    return Ok(Transformed::yes(Arc::new(new) as Arc<dyn ExecutionPlan>));
                }
            } else if let Some(filter) = node.downcast_ref::<FilterExec>() {
                if let Some(mut shared) = share(&[filter.predicate().clone()], &filter.input().schema())? {
                    let new = FilterExecBuilder::from(filter).with_predicate(shared.remove(0)).build()?;
                    return Ok(Transformed::yes(Arc::new(new) as Arc<dyn ExecutionPlan>));
                }
            }
            Ok(Transformed::no(node))
        })
        .data()
    }

    fn name(&self) -> &str {
        "share_message_parsing"
    }

    fn schema_check(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::ColumnType;
    use datafusion::arrow::array::{BinaryArray, Int64Array};
    use datafusion::arrow::util::pretty::pretty_format_batches;
    use datafusion::prelude::SessionContext;

    fn values(rows: &[&str]) -> ArrayRef {
        Arc::new(BinaryArray::from_iter_values(rows.iter().map(|r| r.as_bytes())))
    }

    #[test]
    fn a_batch_is_computed_once_for_the_group_and_never_mistaken_for_another() {
        let group = DerivedColumns::default();
        let a = ColumnSpec::new("a", ColumnType::Int64, &["/a"]);
        let b = ColumnSpec::new("b", ColumnType::Int64, &["/b"]);
        *group.specs.lock().unwrap() = vec![a.clone(), b.clone()];
        let ints = |c: ArrayRef| c.as_any().downcast_ref::<Int64Array>().unwrap().iter().collect::<Vec<_>>();

        let first = values(&[r#"{"a":1,"b":2}"#, "not json"]);
        assert_eq!(ints(group.get(&first, &a).unwrap()), [Some(1), None]);
        let kept = group.computed.lock().unwrap()[0].columns[1].clone();
        assert!(Arc::ptr_eq(&group.get(&first, &b).unwrap(), &kept), "b came with a");

        // A batch gone and its memory used again is another batch.
        drop(first);
        for i in 0..200 {
            let next = values(&[&format!(r#"{{"a":{i},"b":{}}}"#, i * 2)]);
            assert_eq!(ints(group.get(&next, &b).unwrap()), [Some(i * 2)]);
            assert_eq!(ints(group.get(&next, &a).unwrap()), [Some(i)]);
            assert_eq!(group.computed.lock().unwrap().len(), 1, "batches gone are forgotten");
        }
        // Batches still held do not pile up without bound.
        let held: Vec<_> = (0..MAX_BATCHES + 10).map(|_| values(&[r#"{"a":1}"#])).collect();
        held.iter().for_each(|v| drop(group.get(v, &a)));
        assert_eq!(group.computed.lock().unwrap().len(), MAX_BATCHES);
        assert_eq!(ints(group.get(&held[0], &a).unwrap()), [Some(1)]);
    }

    #[tokio::test]
    async fn calls_over_one_value_share_their_parse_and_answer_the_same() {
        let sql = "SELECT json_project_string(v, '/s') AS s, json_project_int(v, '/n') + 1 AS n, \
                          json_project_float(w, '/f') AS f, json_project_string(t, '/s') AS ts, \
                          json_project_int(t, '/n') AS tn \
                   FROM m WHERE json_project_int(v, '/n') > 1 AND json_project_bool(v, '/ok') ORDER BY n";
        let table = "CREATE TABLE m AS SELECT CAST(j AS BYTEA) AS v, CAST(j AS BYTEA) AS w, j AS t FROM (VALUES \
                     ('{\"s\":\"x\",\"n\":1,\"ok\":true}'), ('{\"s\":\"y\",\"n\":2,\"ok\":true,\"f\":0.5}'), \
                     ('{\"n\":3,\"ok\":true}'), ('{\"n\":4,\"ok\":false}'), ('broken')) AS x(j)";
        let engine = crate::ColumnarQueryEngine::new();
        let plain = SessionContext::new();
        crate::udfs::register_udfs(&plain).unwrap();
        let mut out = Vec::new();
        let mut plans = Vec::new();
        for ctx in [engine.context().clone(), engine.scratch_context(), plain] {
            ctx.sql(table).await.unwrap().collect().await.unwrap();
            let df = ctx.sql(sql).await.unwrap();
            let plan = df.clone().create_physical_plan().await.unwrap();
            plans.push(format!("{plan:?}").matches("DerivedColumnExpr").count());
            out.push(pretty_format_batches(&df.collect().await.unwrap()).unwrap().to_string());
        }
        assert!(out[0].contains("| y | 3 | 0.5 | y  | 2  |"), "{}", out[0]);
        assert_eq!(out[0], out[2]);
        assert_eq!(out[1], out[2]);
        // v twice in the filter and twice in the select; w alone and the text t as they were.
        assert_eq!(plans, [4, 4, 0]);
    }
}
