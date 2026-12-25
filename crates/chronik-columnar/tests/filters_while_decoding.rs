//! Issue #267: a filter is applied while a Parquet file is decoded, so the
//! columns it does not read are decoded only for the rows it keeps.
//!
//! Before, every selected column of every row was decoded and the filter ran
//! on the result: finding one ID among a million cost as much as the `SELECT`
//! list was wide (5 ms as a count, 350 ms as `SELECT *`), and
//! `ORDER BY _timestamp DESC LIMIT 100` read every record's `_value`, 3 GB of
//! memory for 1.7 million log records.
//!
//! The scan reports the rows its filter dropped and kept while decoding
//! (`pushdown_rows_pruned`, `pushdown_rows_matched`); with the filter applied
//! afterwards both stay 0.

use std::sync::Arc;

use chronik_columnar::datafusion::arrow::array::{Int64Array, RecordBatch, StringArray, TimestampMillisecondArray};
use chronik_columnar::datafusion::arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use chronik_columnar::datafusion::physical_plan::{collect, ExecutionPlan};
use chronik_columnar::{ColumnarQueryEngine, ParquetFile, ParquetPathSource, QueryEngineConfig};

const ROWS: i64 = 20_000;
/// 2026-12-20T00:00:00Z
const DAY: i64 = 1_797_724_800_000;

#[derive(Debug)]
struct Files(Vec<ParquetFile>);

#[async_trait::async_trait]
impl ParquetPathSource for Files {
    async fn parquet_paths(&self) -> Vec<String> {
        self.0.iter().map(|f| f.path.clone()).collect()
    }
    async fn parquet_files(&self) -> Vec<ParquetFile> {
        self.0.clone()
    }
}

/// An ID no file's or page's minimum and maximum can place: a different one
/// for every row of both files.
fn id(file: i64, row: i64) -> i64 {
    ((file * ROWS + row) * 2_654_435_761) % 1_000_003
}

/// File `file` of two: `ROWS` records a millisecond apart, the two files'
/// timestamps interleaved (so neither file's time range rules the other out),
/// each with a 300-byte payload.
async fn write(dir: &std::path::Path, file: i64) -> ParquetFile {
    use chronik_columnar::datafusion::dataframe::DataFrameWriteOptions;
    use chronik_columnar::datafusion::prelude::SessionContext;
    let schema = Arc::new(Schema::new(vec![
        Field::new("_timestamp", DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())), false),
        Field::new("id", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let ts: Vec<i64> = (0..ROWS).map(|row| DAY + 2 * row + file).collect();
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(TimestampMillisecondArray::from(ts.clone()).with_timezone("UTC")),
            Arc::new(Int64Array::from((0..ROWS).map(|row| id(file, row)).collect::<Vec<_>>())),
            Arc::new(StringArray::from((0..ROWS).map(|row| format!("{:0300}", id(file, row))).collect::<Vec<_>>())),
        ],
    )
    .unwrap();
    let path = dir.join(format!("f{file}.parquet")).to_string_lossy().to_string();
    SessionContext::new()
        .read_batch(batch)
        .unwrap()
        .write_parquet(&path, DataFrameWriteOptions::new().with_single_file_output(true), None)
        .await
        .unwrap();
    ParquetFile { path, time_range_ms: Some((ts[0], *ts.last().unwrap())), offsets: None, log_start: 0 }
}

/// One scanning thread, so the second file is read after the first.
async fn engine(dir: &std::path::Path) -> ColumnarQueryEngine {
    let files = vec![write(dir, 0).await, write(dir, 1).await];
    let sample = files[0].path.clone();
    let engine = ColumnarQueryEngine::with_config(QueryEngineConfig { target_partitions: 1, ..Default::default() });
    engine.register_live_parquet_table("t", Arc::new(Files(files)), &sample, 0, &[]).await.unwrap();
    engine
}

fn metric(plan: &Arc<dyn ExecutionPlan>, name: &str) -> usize {
    let own = plan.metrics().and_then(|m| m.sum_by_name(name)).map_or(0, |v| v.as_usize());
    own + plan.children().into_iter().map(|child| metric(child, name)).sum::<usize>()
}

/// Rows returned, rows the scan's filter dropped while decoding, rows it kept.
async fn run(engine: &ColumnarQueryEngine, sql: &str) -> (Vec<RecordBatch>, usize, usize) {
    let ctx = engine.query_context();
    let plan = ctx.sql(sql).await.unwrap().create_physical_plan().await.unwrap();
    let batches = collect(plan.clone(), ctx.task_ctx()).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    (batches, metric(&plan, "pushdown_rows_pruned"), metric(&plan, "pushdown_rows_matched"))
}

fn ids(batches: &[RecordBatch], column: usize) -> Vec<i64> {
    batches
        .iter()
        .flat_map(|b| b.column(column).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec())
        .collect()
}

#[tokio::test]
async fn a_lookup_by_id_decodes_the_other_columns_of_its_match_only() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path()).await;
    let wanted = id(1, 12_345);

    let (batches, pruned, matched) = run(&engine, &format!("SELECT * FROM t WHERE id = {wanted}")).await;

    assert_eq!(ids(&batches, 1), vec![wanted]);
    assert_eq!(matched, 1, "the filter keeps one row while decoding");
    assert_eq!(pruned, 2 * ROWS as usize - 1, "and drops every other before its payload is decoded");
}

#[tokio::test]
async fn the_newest_rows_are_found_without_decoding_every_payload() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path()).await;

    let (batches, pruned, _) = run(&engine, "SELECT _timestamp, id, payload FROM t ORDER BY _timestamp DESC LIMIT 5").await;

    // The newest five alternate between the files: rows 19,999 and 19,998 of
    // file 1 and of file 0, then row 19,997 of file 1.
    assert_eq!(ids(&batches, 1), vec![id(1, 19_999), id(0, 19_999), id(1, 19_998), id(0, 19_998), id(1, 19_997)]);
    // Once the first file is read the five newest so far are the bar: of the
    // second file only the rows above it are decoded whole.
    assert!(pruned >= ROWS as usize / 2, "rows dropped while decoding: {pruned}");
}

#[tokio::test]
async fn a_filter_that_keeps_every_row_returns_them_all() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path()).await;

    let (batches, pruned, matched) = run(&engine, "SELECT id, payload FROM t WHERE length(payload) = 300").await;

    assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 2 * ROWS as usize);
    assert_eq!((pruned, matched), (0, 2 * ROWS as usize));
}
