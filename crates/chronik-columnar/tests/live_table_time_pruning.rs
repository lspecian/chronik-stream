//! Issue #191: a query bounded on `_timestamp` scans only the Parquet files
//! whose records can match.
//!
//! Before, the live table listed every file of the topic and DataFusion opened
//! each footer to prune by row-group statistics, so a one-hour query over a
//! topic with tens of thousands of small files ran out of file descriptors.
//! Files outside the window hold bytes that are not Parquet: a scan that
//! still opens them fails the query.

use std::sync::Arc;

use chronik_columnar::datafusion::arrow::array::{Int64Array, RecordBatch, TimestampMillisecondArray};
use chronik_columnar::datafusion::arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use chronik_columnar::{ColumnarQueryEngine, ParquetFile, ParquetPathSource};

const HOUR: i64 = 3_600_000;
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

fn schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("_timestamp", DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())), false),
        Field::new("v", DataType::Int64, false),
    ]))
}

/// One file of `n` records spread over hour `h` of `DAY`.
async fn write_hour(dir: &std::path::Path, h: i64, n: i64) -> ParquetFile {
    use chronik_columnar::datafusion::dataframe::DataFrameWriteOptions;
    use chronik_columnar::datafusion::prelude::SessionContext;
    let start = DAY + h * HOUR;
    let ts: Vec<i64> = (0..n).map(|i| start + i * (HOUR / n)).collect();
    let batch = RecordBatch::try_new(
        schema(),
        vec![
            Arc::new(TimestampMillisecondArray::from(ts.clone()).with_timezone("UTC")),
            Arc::new(Int64Array::from((0..n).collect::<Vec<_>>())),
        ],
    )
    .unwrap();
    let path = dir.join(format!("h{h}.parquet")).to_string_lossy().to_string();
    SessionContext::new()
        .read_batch(batch)
        .unwrap()
        .write_parquet(&path, DataFrameWriteOptions::new().with_single_file_output(true), None)
        .await
        .unwrap();
    ParquetFile { path, time_range_ms: Some((ts[0], *ts.last().unwrap())), offsets: None, log_start: 0 }
}

/// Hour `h`'s file as the store records it, holding bytes that are not
/// Parquet: a scan that opens it fails. (A path that does not exist would not
/// do: the listing quietly skips it.)
fn missing_hour(dir: &std::path::Path, h: i64) -> ParquetFile {
    let start = DAY + h * HOUR;
    let path = dir.join(format!("corrupt-h{h}.parquet"));
    std::fs::write(&path, b"not a parquet file, must never be opened").unwrap();
    ParquetFile {
        path: path.to_string_lossy().to_string(),
        time_range_ms: Some((start, start + HOUR - 1)),
        offsets: None,
        log_start: 0,
    }
}

async fn count(engine: &ColumnarQueryEngine, sql: &str) -> Result<i64, String> {
    let batches = engine.execute_sql(sql).await.map_err(|e| e.to_string())?;
    Ok(batches[0].column(0).as_any().downcast_ref::<Int64Array>().unwrap().value(0))
}

async fn engine_with(files: Vec<ParquetFile>, sample: &str) -> ColumnarQueryEngine {
    let engine = ColumnarQueryEngine::new();
    engine
        .register_live_parquet_table("t", Arc::new(Files(files)), sample, 0, &[])
        .await
        .unwrap();
    engine
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).unwrap().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

#[tokio::test]
async fn a_bounded_query_opens_only_the_files_its_window_covers() {
    let dir = tempfile::tempdir().unwrap();
    let h5 = write_hour(dir.path(), 5, 600).await;
    let h6 = write_hour(dir.path(), 6, 300).await;
    let mut files: Vec<ParquetFile> = (0..5).map(|h| missing_hour(dir.path(), h)).collect();
    files.push(h5.clone());
    files.push(h6.clone());
    files.extend((7..24).map(|h| missing_hour(dir.path(), h)));
    let engine = engine_with(files, &h5.path).await;

    let (a, b) = (iso(DAY + 5 * HOUR), iso(DAY + 6 * HOUR));
    // Hour 5 alone, as TIMESTAMP literals, >= and <.
    let q = format!("SELECT COUNT(*) FROM t WHERE _timestamp >= TIMESTAMP '{a}' AND _timestamp < TIMESTAMP '{b}'");
    assert_eq!(count(&engine, &q).await, Ok(600), "{q}");
    // BETWEEN over hours 5 and 6.
    let c = iso(DAY + 7 * HOUR - 1);
    let q = format!("SELECT COUNT(*) FROM t WHERE _timestamp BETWEEN TIMESTAMP '{a}' AND TIMESTAMP '{c}'");
    assert_eq!(count(&engine, &q).await, Ok(900), "{q}");
    // Microsecond literals, the form chronik-signal compiles, reversed operands.
    let us = (DAY + 6 * HOUR) * 1000;
    let q = format!(
        "SELECT COUNT(*) FROM t WHERE to_timestamp_micros({us}) <= _timestamp AND _timestamp <= to_timestamp_micros({})",
        us + HOUR * 1000 - 1
    );
    assert_eq!(count(&engine, &q).await, Ok(300), "{q}");
    // A strict bound one millisecond into hour 6 still finds the rest of it.
    let q = format!("SELECT COUNT(*) FROM t WHERE _timestamp > TIMESTAMP '{}' AND _timestamp < TIMESTAMP '{}'", iso(DAY + 6 * HOUR), c);
    assert_eq!(count(&engine, &q).await, Ok(299), "{q}");
}

#[tokio::test]
async fn unbounded_queries_and_files_without_a_range_are_scanned_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let h5 = write_hour(dir.path(), 5, 600).await;
    let mut unknown = write_hour(dir.path(), 9, 50).await;
    unknown.time_range_ms = None;
    let engine = engine_with(vec![h5.clone(), unknown], &h5.path).await;

    assert_eq!(count(&engine, "SELECT COUNT(*) FROM t").await, Ok(650));
    // Hour 5's window: the file with no recorded range is still read (its
    // records fall outside, so the filter drops them).
    let q = format!(
        "SELECT COUNT(*) FROM t WHERE _timestamp >= TIMESTAMP '{}' AND _timestamp < TIMESTAMP '{}'",
        iso(DAY + 5 * HOUR),
        iso(DAY + 6 * HOUR)
    );
    assert_eq!(count(&engine, &q).await, Ok(600));
    // A window over hour 9 only: hour 5 is left out, the unknown file found.
    let q = format!("SELECT COUNT(*) FROM t WHERE _timestamp >= TIMESTAMP '{}'", iso(DAY + 9 * HOUR));
    assert_eq!(count(&engine, &q).await, Ok(50));
    // A filter on another column bounds nothing.
    assert_eq!(count(&engine, "SELECT COUNT(*) FROM t WHERE v < 10").await, Ok(20));
}
