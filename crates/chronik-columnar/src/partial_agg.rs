//! Aggregates computed in two phases across a cluster (#213).
//!
//! A node answering for the partitions it leads cannot return the final value
//! of an approximate distinct count, an approximate percentile or a
//! `first_value`/`last_value`: none of those combines from per-node results.
//! Their accumulator *states* do: DataFusion itself splits every aggregate this
//! way across the partitions of one query (partial, then final), and these
//! states are what it hands from one phase to the next.
//!
//! So each node runs `__chronik_partial_<f>(args)` in place of `f(args)`: the
//! same arguments, `ORDER BY` and `WITHIN GROUP`, evaluated by `f`'s own
//! accumulator, returning its state instead of its value. The coordinator
//! merges the nodes' states with [`merge_states`] and computes the value once
//! with [`evaluate_state`], again with `f`'s own accumulator — the answer is
//! the one a single node holding every partition computes, up to the order the
//! sketches were merged in.
//!
//! A state travels as text: base64 of an Arrow IPC stream holding one row —
//! the state values, then the argument values (literal arguments; a column's
//! type only) and the ordering types — and, in the schema's metadata, the
//! function's name and how to rebuild its accumulator.

use std::collections::HashMap;

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use base64::Engine as _;
use datafusion::arrow::array::{new_null_array, ArrayRef, RecordBatch};
use datafusion::arrow::compute::SortOptions;
use datafusion::arrow::datatypes::{DataType, Field, FieldRef, Schema};
use datafusion::arrow::ipc::reader::StreamReader;
use datafusion::arrow::ipc::writer::StreamWriter;
use datafusion::common::{exec_err, Result, ScalarValue};
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::utils::AggregateOrderSensitivity;
use datafusion::logical_expr::{Accumulator, AggregateUDF, AggregateUDFImpl, Signature};
use datafusion::physical_expr::expressions::{Column, Literal};
use datafusion::physical_expr::{PhysicalExpr, PhysicalSortExpr};
use datafusion::prelude::SessionContext;

/// The prefix of every partial aggregate's name.
pub const PARTIAL_PREFIX: &str = "__chronik_partial_";

/// The aggregates computed in two phases across a cluster.
pub const TWO_PHASE_AGGREGATES: &[&str] = &[
    "approx_distinct",
    "approx_percentile_cont",
    "approx_percentile_cont_with_weight",
    "approx_median",
    "first_value",
    "last_value",
];

/// Register `__chronik_partial_<f>` for every aggregate in
/// [`TWO_PHASE_AGGREGATES`].
pub fn register_partial_aggregates(ctx: &SessionContext) {
    for name in TWO_PHASE_AGGREGATES {
        if let Some(inner) = default_aggregate(name) {
            ctx.register_udaf(AggregateUDF::new_from_impl(PartialAggregate::new(inner)));
        }
    }
}

/// The partial aggregate the nodes run for `name` (an aggregate's name or
/// alias, any case), when it is computed in two phases.
pub fn partial_name(name: &str) -> Option<String> {
    let inner = default_aggregate(name)?;
    TWO_PHASE_AGGREGATES
        .contains(&inner.name())
        .then(|| format!("{PARTIAL_PREFIX}{}", inner.name()))
}

/// DataFusion's own aggregate called `name` (or with that alias).
fn default_aggregate(name: &str) -> Option<Arc<AggregateUDF>> {
    datafusion::functions_aggregate::all_default_aggregate_functions()
        .into_iter()
        .find(|f| f.name().eq_ignore_ascii_case(name) || f.aliases().iter().any(|a| a.eq_ignore_ascii_case(name)))
}

/// `f`, returning its accumulator's state, encoded, instead of its value.
#[derive(Debug)]
pub struct PartialAggregate {
    name: String,
    inner: Arc<AggregateUDF>,
}

impl PartialAggregate {
    fn new(inner: Arc<AggregateUDF>) -> Self {
        Self { name: format!("{PARTIAL_PREFIX}{}", inner.name()), inner }
    }
}

impl PartialEq for PartialAggregate {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}
impl Eq for PartialAggregate {}
impl Hash for PartialAggregate {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl AggregateUDFImpl for PartialAggregate {
    fn name(&self) -> &str {
        &self.name
    }

    fn signature(&self) -> &Signature {
        self.inner.signature()
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        self.inner.coerce_types(arg_types)
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let return_field = self.inner.return_field(args.input_fields)?;
        self.inner.state_fields(StateFieldsArgs { return_field, ..args })
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let return_field = self.inner.return_field(args.expr_fields)?;
        let header = Header::of(self.inner.name(), &args)?;
        let inner = self.inner.accumulator(AccumulatorArgs { return_field, ..args })?;
        Ok(Box::new(PartialAccumulator { inner, header }))
    }

    fn order_sensitivity(&self) -> AggregateOrderSensitivity {
        self.inner.inner().order_sensitivity()
    }

    fn supports_null_handling_clause(&self) -> bool {
        self.inner.inner().supports_null_handling_clause()
    }

    fn supports_within_group_clause(&self) -> bool {
        self.inner.inner().supports_within_group_clause()
    }

    fn with_beneficial_ordering(
        self: Arc<Self>,
        beneficial_ordering: bool,
    ) -> Result<Option<Arc<dyn AggregateUDFImpl>>> {
        match self.inner.inner().clone().with_beneficial_ordering(beneficial_ordering)? {
            Some(inner) => Ok(Some(Arc::new(PartialAggregate {
                name: self.name.clone(),
                inner: Arc::new(AggregateUDF::new_from_shared_impl(inner)),
            }))),
            None => Ok(None),
        }
    }
}

/// What a state needs besides its values to be merged and evaluated: the
/// function, its arguments and its ordering.
#[derive(Debug, Clone)]
struct Header {
    function: String,
    /// One per argument: its value when literal, else a null of its type.
    args: Vec<ScalarValue>,
    literal: Vec<bool>,
    /// One per `ORDER BY` key: a null of its type, and its direction.
    ordering: Vec<(ScalarValue, SortOptions)>,
    ignore_nulls: bool,
}

impl Header {
    fn of(function: &str, args: &AccumulatorArgs) -> Result<Self> {
        if args.is_distinct {
            return exec_err!("{function}(DISTINCT ...) is not computed in two phases");
        }
        let mut values = Vec::with_capacity(args.exprs.len());
        let mut literal = Vec::with_capacity(args.exprs.len());
        for (expr, field) in args.exprs.iter().zip(args.expr_fields) {
            match expr.downcast_ref::<Literal>() {
                Some(lit) => {
                    values.push(lit.value().clone());
                    literal.push(true);
                }
                None => {
                    values.push(ScalarValue::try_from(field.data_type())?);
                    literal.push(false);
                }
            }
        }
        let mut ordering = Vec::with_capacity(args.order_bys.len());
        for sort in args.order_bys {
            ordering.push((ScalarValue::try_from(&sort.expr.data_type(args.schema)?)?, sort.options));
        }
        Ok(Self { function: function.to_string(), args: values, literal, ordering, ignore_nulls: args.ignore_nulls })
    }

    /// A fresh accumulator of the function, built as a query over arguments
    /// of these types would build it.
    fn accumulator(&self) -> Result<Box<dyn Accumulator>> {
        let Some(udaf) = default_aggregate(&self.function) else {
            return exec_err!("unknown aggregate {}", self.function);
        };
        let mut fields: Vec<Field> = Vec::new();
        let mut exprs: Vec<Arc<dyn PhysicalExpr>> = Vec::new();
        let mut expr_fields: Vec<FieldRef> = Vec::new();
        for (i, (value, literal)) in self.args.iter().zip(&self.literal).enumerate() {
            let field = Field::new(format!("a{i}"), value.data_type(), true);
            expr_fields.push(Arc::new(field.clone()));
            exprs.push(if *literal {
                Arc::new(Literal::new(value.clone()))
            } else {
                Arc::new(Column::new(&format!("a{i}"), fields.len()))
            });
            fields.push(field);
        }
        let mut order_bys = Vec::with_capacity(self.ordering.len());
        for (j, (value, options)) in self.ordering.iter().enumerate() {
            let name = format!("o{j}");
            order_bys.push(PhysicalSortExpr {
                expr: Arc::new(Column::new(&name, fields.len())),
                options: *options,
            });
            fields.push(Field::new(name, value.data_type(), true));
        }
        let schema = Schema::new(fields);
        let return_field = udaf.return_field(&expr_fields)?;
        udaf.accumulator(AccumulatorArgs {
            return_field,
            schema: &schema,
            ignore_nulls: self.ignore_nulls,
            order_bys: &order_bys,
            is_reversed: false,
            name: &self.function,
            is_distinct: false,
            exprs: &exprs,
            expr_fields: &expr_fields,
        })
    }

    fn metadata(&self, states: usize) -> HashMap<String, String> {
        let literal: String = self.literal.iter().map(|l| if *l { '1' } else { '0' }).collect();
        let ordering: String = self
            .ordering
            .iter()
            .map(|(_, o)| format!("{}{}", if o.descending { 'd' } else { 'a' }, if o.nulls_first { 'f' } else { 'l' }))
            .collect::<Vec<_>>()
            .join(",");
        HashMap::from([
            ("f".to_string(), self.function.clone()),
            ("states".to_string(), states.to_string()),
            ("literal".to_string(), literal),
            ("ordering".to_string(), ordering),
            ("ignore_nulls".to_string(), self.ignore_nulls.to_string()),
        ])
    }
}

/// `f`'s accumulator, evaluating to its state.
#[derive(Debug)]
struct PartialAccumulator {
    inner: Box<dyn Accumulator>,
    header: Header,
}

impl Accumulator for PartialAccumulator {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        self.inner.update_batch(values)
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        self.inner.merge_batch(states)
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        self.inner.state()
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        let state = self.inner.state()?;
        Ok(ScalarValue::Utf8(Some(encode(&self.header, &state)?)))
    }

    fn size(&self) -> usize {
        self.inner.size() + std::mem::size_of_val(&self.header)
    }
}

fn encode(header: &Header, state: &[ScalarValue]) -> Result<String> {
    let mut fields = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();
    for (i, value) in state.iter().enumerate() {
        fields.push(Field::new(format!("s{i}"), value.data_type(), true));
        columns.push(value.to_array()?);
    }
    for (i, value) in header.args.iter().enumerate() {
        fields.push(Field::new(format!("a{i}"), value.data_type(), true));
        columns.push(value.to_array()?);
    }
    for (j, (value, _)) in header.ordering.iter().enumerate() {
        fields.push(Field::new(format!("o{j}"), value.data_type(), true));
        columns.push(new_null_array(&value.data_type(), 1));
    }
    let schema = Arc::new(Schema::new_with_metadata(fields, header.metadata(state.len())));
    let batch = RecordBatch::try_new(schema.clone(), columns)?;
    let mut bytes = Vec::new();
    {
        let mut writer = StreamWriter::try_new(&mut bytes, &schema)?;
        writer.write(&batch)?;
        writer.finish()?;
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// A decoded state: how to rebuild its accumulator, and its values as the
/// arrays `merge_batch` takes.
struct Decoded {
    header: Header,
    states: Vec<ArrayRef>,
}

fn decode(text: &str) -> Result<Decoded> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|e| datafusion::error::DataFusionError::Execution(format!("not a partial aggregate state: {e}")))?;
    let mut reader = StreamReader::try_new(std::io::Cursor::new(bytes), None)?;
    let Some(batch) = reader.next().transpose()? else {
        return exec_err!("an empty partial aggregate state");
    };
    let meta = batch.schema().metadata().clone();
    let get = |k: &str| meta.get(k).cloned().unwrap_or_default();
    let n_states: usize = get("states").parse().unwrap_or(0);
    let literal: Vec<bool> = get("literal").chars().map(|c| c == '1').collect();
    let ordering_options: Vec<SortOptions> = get("ordering")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| SortOptions { descending: s.starts_with('d'), nulls_first: s.ends_with('f') })
        .collect();
    let columns = batch.columns();
    if columns.len() != n_states + literal.len() + ordering_options.len() {
        return exec_err!("a partial aggregate state of the wrong shape");
    }
    let mut args = Vec::with_capacity(literal.len());
    for column in &columns[n_states..n_states + literal.len()] {
        args.push(ScalarValue::try_from_array(column, 0)?);
    }
    let mut ordering = Vec::with_capacity(ordering_options.len());
    for (column, options) in columns[n_states + literal.len()..].iter().zip(ordering_options) {
        ordering.push((ScalarValue::try_from(column.data_type())?, options));
    }
    Ok(Decoded {
        header: Header { function: get("f"), args, literal, ordering, ignore_nulls: get("ignore_nulls") == "true" },
        states: columns[..n_states].to_vec(),
    })
}

/// Merge states of one aggregate from several nodes into one.
pub fn merge_states<'a>(states: impl IntoIterator<Item = &'a str>) -> Result<String> {
    let (header, mut accumulator) = merged(states)?;
    let state = accumulator.state()?;
    encode(&header, &state)
}

/// The aggregate's value from its merged states: what `f(args)` computes over
/// every node's rows.
pub fn evaluate_state<'a>(states: impl IntoIterator<Item = &'a str>) -> Result<ScalarValue> {
    let (_, mut accumulator) = merged(states)?;
    accumulator.evaluate()
}

fn merged<'a>(states: impl IntoIterator<Item = &'a str>) -> Result<(Header, Box<dyn Accumulator>)> {
    let mut iter = states.into_iter();
    let Some(first) = iter.next() else {
        return exec_err!("no partial aggregate state to merge");
    };
    let first = decode(first)?;
    let mut accumulator = first.header.accumulator()?;
    accumulator.merge_batch(&first.states)?;
    for text in iter {
        let next = decode(text)?;
        if next.header.function != first.header.function || next.states.len() != first.states.len() {
            return exec_err!("partial aggregate states of different aggregates");
        }
        accumulator.merge_batch(&next.states)?;
    }
    Ok((first.header, accumulator))
}

/// A string column of states, for tests.
#[cfg(test)]
fn strings(batches: &[RecordBatch]) -> Vec<String> {
    use datafusion::arrow::array::{Array, StringArray};
    let mut out = Vec::new();
    for batch in batches {
        let column = batch.column(0).as_any().downcast_ref::<StringArray>().unwrap();
        for i in 0..column.len() {
            out.push(column.value(i).to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::array::{Float64Array, Int64Array};

    /// Three "nodes", each a table of its own share of the rows.
    async fn nodes(rows: &[(i64, i64, f64)]) -> Vec<SessionContext> {
        let mut out = Vec::new();
        for n in 0..3 {
            let mine: Vec<&(i64, i64, f64)> = rows.iter().filter(|r| r.0 % 3 == n).collect();
            let schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int64, false),
                Field::new("ts", DataType::Int64, false),
                Field::new("v", DataType::Float64, false),
            ]));
            let batch = RecordBatch::try_new(
                schema,
                vec![
                    Arc::new(Int64Array::from(mine.iter().map(|r| r.0).collect::<Vec<_>>())),
                    Arc::new(Int64Array::from(mine.iter().map(|r| r.1).collect::<Vec<_>>())),
                    Arc::new(Float64Array::from(mine.iter().map(|r| r.2).collect::<Vec<_>>())),
                ],
            )
            .unwrap();
            let ctx = SessionContext::new();
            register_partial_aggregates(&ctx);
            ctx.register_batch("t", batch).unwrap();
            out.push(ctx);
        }
        out
    }

    /// The whole table on one "node".
    async fn whole(rows: &[(i64, i64, f64)]) -> SessionContext {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("ts", DataType::Int64, false),
            Field::new("v", DataType::Float64, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(rows.iter().map(|r| r.0).collect::<Vec<_>>())),
                Arc::new(Int64Array::from(rows.iter().map(|r| r.1).collect::<Vec<_>>())),
                Arc::new(Float64Array::from(rows.iter().map(|r| r.2).collect::<Vec<_>>())),
            ],
        )
        .unwrap();
        let ctx = SessionContext::new();
        ctx.register_batch("t", batch).unwrap();
        ctx
    }

    async fn scalar(ctx: &SessionContext, sql: &str) -> ScalarValue {
        let batches = ctx.sql(sql).await.unwrap().collect().await.unwrap();
        ScalarValue::try_from_array(batches[0].column(0), 0).unwrap()
    }

    /// `f(args)` over the whole table equals the merged states of each node's
    /// `__chronik_partial_f(args)`.
    async fn agrees(rows: &[(i64, i64, f64)], call: &str, partial: &str) -> (ScalarValue, ScalarValue) {
        let expected = scalar(&whole(rows).await, &format!("SELECT {call} FROM t")).await;
        let mut states = Vec::new();
        for ctx in nodes(rows).await {
            let batches = ctx.sql(&format!("SELECT {partial} FROM t")).await.unwrap().collect().await.unwrap();
            states.extend(strings(&batches));
        }
        // Merged two at a time, as the coordinator folds node answers.
        let pair = merge_states([states[0].as_str(), states[1].as_str()]).unwrap();
        let got = evaluate_state([pair.as_str(), states[2].as_str()]).unwrap();
        (expected, got)
    }

    fn rows() -> Vec<(i64, i64, f64)> {
        (0..3000).map(|i| (i, 10_000 - i, ((i * 7919) % 1000) as f64)).collect()
    }

    #[tokio::test]
    async fn approx_distinct_merges_to_the_single_node_answer() {
        let (expected, got) = agrees(&rows(), "approx_distinct(id % 997)", "__chronik_partial_approx_distinct(id % 997)").await;
        assert_eq!(expected, got);
    }

    #[tokio::test]
    async fn last_and_first_value_merge_by_their_ordering() {
        let r = rows();
        let (e, g) = agrees(&r, "last_value(v ORDER BY ts)", "__chronik_partial_last_value(v ORDER BY ts)").await;
        assert_eq!(e, g);
        let (e, g) = agrees(&r, "first_value(id ORDER BY ts DESC)", "__chronik_partial_first_value(id ORDER BY ts DESC)").await;
        assert_eq!(e, g);
        assert_eq!(g, ScalarValue::Int64(Some(0)));
    }

    #[tokio::test]
    async fn approx_percentiles_merge_close_to_the_single_node_answer() {
        let r = rows();
        for (call, partial) in [
            ("approx_median(v)", "__chronik_partial_approx_median(v)"),
            ("approx_percentile_cont(v, 0.9)", "__chronik_partial_approx_percentile_cont(v, 0.9)"),
            (
                "approx_percentile_cont(0.99) WITHIN GROUP (ORDER BY v)",
                "__chronik_partial_approx_percentile_cont(0.99) WITHIN GROUP (ORDER BY v)",
            ),
        ] {
            let (e, g) = agrees(&r, call, partial).await;
            let (ScalarValue::Float64(Some(e)), ScalarValue::Float64(Some(g))) = (&e, &g) else {
                panic!("{call}: {e:?} vs {g:?}");
            };
            // The digests merge in a different order than one node's would.
            assert!((e - g).abs() <= 10.0, "{call}: single node {e}, merged {g}");
        }
    }

    #[tokio::test]
    async fn a_state_is_not_mistaken_for_another_aggregate() {
        assert!(evaluate_state(["not base64 at all!"]).is_err());
        assert!(merge_states(std::iter::empty()).is_err());
    }
}
