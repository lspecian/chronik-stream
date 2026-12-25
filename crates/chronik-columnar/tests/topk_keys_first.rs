//! Issue #282: `ORDER BY ... LIMIT n` with wide columns finds its rows by
//! their keys first, then reads the wide columns of those rows only.
//!
//! Before, the scan decoded every row's wide columns to return `n`: the
//! running top-n it is given as a filter is still empty when each row group
//! starts. Each statement here runs on the engine and on a plain DataFusion
//! context over the same files; the answers must be the same, and the
//! engine's plan must be the two-step one where the rule applies.

use std::sync::Arc;

use chronik_columnar::datafusion::arrow::array::{
    Int32Array, Int64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use chronik_columnar::datafusion::arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use chronik_columnar::datafusion::arrow::util::display::{ArrayFormatter, FormatOptions};
use chronik_columnar::datafusion::physical_plan::{collect, displayable, ExecutionPlan};
use chronik_columnar::datafusion::prelude::{ParquetReadOptions, SessionContext};
use chronik_columnar::{ColumnarQueryEngine, ParquetFile, ParquetPathSource};

const ROWS: i64 = 6_000;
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

/// Partition `p`'s file: `ROWS` records, timestamps of the three partitions
/// interleaved, every tenth second shared by several records (ties), a
/// level of three values and a 200-byte payload.
async fn write(dir: &std::path::Path, p: i32) -> ParquetFile {
    use chronik_columnar::datafusion::dataframe::DataFrameWriteOptions;
    let schema = Arc::new(Schema::new(vec![
        Field::new("_partition", DataType::Int32, false),
        Field::new("_offset", DataType::Int64, false),
        Field::new("_timestamp", DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())), false),
        Field::new("level", DataType::Utf8, false),
        Field::new("payload", DataType::Utf8, true),
    ]));
    let ts: Vec<i64> = (0..ROWS).map(|o| DAY + if o % 10 == 0 { (o / 10) * 30 } else { o * 3 + p as i64 }).collect();
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(vec![p; ROWS as usize])),
            Arc::new(Int64Array::from((0..ROWS).collect::<Vec<_>>())),
            Arc::new(TimestampMillisecondArray::from(ts.clone()).with_timezone("UTC")),
            Arc::new(StringArray::from((0..ROWS).map(|o| ["INFO", "WARN", "ERROR"][(o % 3) as usize]).collect::<Vec<_>>())),
            Arc::new(StringArray::from(
                (0..ROWS).map(|o| (o % 97 != 0).then(|| format!("{p}-{o}-{:0190}", o))).collect::<Vec<_>>(),
            )),
        ],
    )
    .unwrap();
    let path = dir.join(format!("p{p}.parquet")).to_string_lossy().to_string();
    SessionContext::new()
        .read_batch(batch)
        .unwrap()
        .write_parquet(&path, DataFrameWriteOptions::new().with_single_file_output(true), None)
        .await
        .unwrap();
    let (lo, hi) = (*ts.iter().min().unwrap(), *ts.iter().max().unwrap());
    ParquetFile { path, time_range_ms: Some((lo, hi)), offsets: None, log_start: 0 }
}

struct Setup {
    engine: ColumnarQueryEngine,
    plain: SessionContext,
    _dir: tempfile::TempDir,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let mut files = Vec::new();
    for p in 0..3 {
        files.push(write(dir.path(), p).await);
    }
    let engine = ColumnarQueryEngine::new();
    engine.register_live_parquet_table("t", Arc::new(Files(files.clone())), &files[0].path, 0, &[]).await.unwrap();
    let plain = SessionContext::new();
    plain.register_parquet("t", dir.path().to_str().unwrap(), ParquetReadOptions::default()).await.unwrap();
    Setup { engine, plain, _dir: dir }
}

/// The rows as text, in order.
fn rows(batches: &[RecordBatch]) -> Vec<String> {
    let options = FormatOptions::default().with_null("NULL");
    let mut out = Vec::new();
    for batch in batches {
        let formatters: Vec<_> =
            batch.columns().iter().map(|c| ArrayFormatter::try_new(c.as_ref(), &options).unwrap()).collect();
        for row in 0..batch.num_rows() {
            out.push(formatters.iter().map(|f| f.value(row).to_string()).collect::<Vec<_>>().join("|"));
        }
    }
    out
}

fn columns(batches: &[RecordBatch]) -> Vec<String> {
    batches.first().map(|b| b.schema().fields().iter().map(|f| f.name().clone()).collect()).unwrap_or_default()
}

async fn on_engine(s: &Setup, sql: &str) -> (Vec<RecordBatch>, String) {
    let ctx = s.engine.query_context();
    let plan: Arc<dyn ExecutionPlan> = ctx.sql(sql).await.unwrap().create_physical_plan().await.unwrap();
    let text = displayable(plan.as_ref()).indent(true).to_string();
    (collect(plan, ctx.task_ctx()).await.unwrap_or_else(|e| panic!("{sql}: {e}")), text)
}

async fn on_plain(s: &Setup, sql: &str) -> Vec<RecordBatch> {
    s.plain.sql(sql).await.unwrap().collect().await.unwrap()
}

/// Same columns, same rows in the same order, and planned in two steps or not.
async fn same(s: &Setup, sql: &str, two_steps: bool) {
    let (got, plan) = on_engine(s, sql).await;
    let want = on_plain(s, sql).await;
    assert_eq!(columns(&got), columns(&want), "{sql}");
    assert_eq!(rows(&got), rows(&want), "{sql}");
    assert_eq!(plan.contains("RightSemi"), two_steps, "{sql}\n{plan}");
}

#[tokio::test]
async fn the_newest_rows_with_their_payload_are_found_by_their_keys_first() {
    let s = setup().await;
    for sql in [
        "SELECT _offset, _timestamp, payload FROM t ORDER BY _timestamp DESC, _partition, _offset LIMIT 100",
        "SELECT * FROM t ORDER BY _timestamp DESC, _partition, _offset LIMIT 7",
        "SELECT _partition, _offset, payload FROM t ORDER BY _timestamp, _partition, _offset LIMIT 50",
        // A filter the second step does not apply again.
        "SELECT _offset, payload FROM t WHERE level = 'ERROR' AND payload LIKE '%7%' ORDER BY _timestamp DESC, _partition, _offset LIMIT 20",
        // OFFSET, aliases, a sort key not selected, an expression as key.
        "SELECT payload AS p, _offset AS o FROM t ORDER BY _timestamp DESC, _partition, _offset LIMIT 10 OFFSET 25",
        "SELECT payload FROM t ORDER BY _timestamp DESC, _partition DESC, _offset LIMIT 30",
        "SELECT upper(level) AS l, payload FROM t ORDER BY _offset % 1000 DESC, _partition, _offset LIMIT 15",
        // NULL payloads come back as NULL.
        "SELECT _partition, _offset, payload FROM t WHERE _offset % 97 = 0 ORDER BY _offset DESC, _partition LIMIT 5",
        // As a subquery.
        "SELECT COUNT(*), MIN(o) FROM (SELECT _offset AS o, payload FROM t ORDER BY _timestamp DESC, _partition, _offset LIMIT 40)",
    ] {
        same(&s, sql, true).await;
    }
}

#[tokio::test]
async fn statements_it_does_not_help_are_left_as_they_are() {
    let s = setup().await;
    for sql in [
        // Nothing costly selected beside the keys.
        "SELECT _offset, _timestamp FROM t ORDER BY _timestamp DESC, _partition, _offset LIMIT 10",
        // The costly column is the key.
        "SELECT payload FROM t ORDER BY payload DESC LIMIT 10",
        // No limit, an aggregate, a limit too large.
        "SELECT payload FROM t WHERE _offset < 3 ORDER BY _partition, _offset",
        "SELECT level, COUNT(*) FROM t GROUP BY level ORDER BY level LIMIT 2",
        "SELECT payload FROM t ORDER BY _timestamp DESC, _partition, _offset LIMIT 20000",
    ] {
        same(&s, sql, false).await;
    }
    // Volatile: planned as written, so only the row count can be compared.
    let (got, plan) = on_engine(&s, "SELECT payload, random() AS r FROM t ORDER BY r LIMIT 5").await;
    assert_eq!(rows(&got).len(), 5);
    assert!(!plan.contains("RightSemi"), "{plan}");
}

/// Ties at the cut: any `n` of the tied rows are a right answer, and the rule
/// must return `n` rows that the sort places, each with its own payload.
#[tokio::test]
async fn ties_at_the_cut_return_rows_the_sort_places() {
    let s = setup().await;
    let sql = "SELECT _partition, _offset, _timestamp, payload FROM t ORDER BY _timestamp DESC LIMIT 4";
    let (got, plan) = on_engine(&s, sql).await;
    assert!(plan.contains("RightSemi"), "{plan}");
    let got = rows(&got);
    assert_eq!(got.len(), 4);
    let all = rows(&on_plain(&s, "SELECT _partition, _offset, _timestamp, payload FROM t ORDER BY _timestamp DESC").await);
    let fourth = all[3].split('|').nth(2).unwrap().to_string();
    for row in &got {
        assert!(all.contains(row), "{row} is not a row of the table");
        assert!(row.split('|').nth(2).unwrap() >= fourth.as_str(), "{row} is below the cut");
    }
    let mut unique = got.clone();
    unique.dedup();
    assert_eq!(unique.len(), 4, "{got:?}");
}

/// A record whose position is in the table twice (a duplicate) does not
/// make the answer longer than its limit.
#[tokio::test]
async fn the_limit_holds_whatever_the_rows() {
    let s = setup().await;
    let (got, _) = on_engine(&s, "SELECT payload FROM t ORDER BY _timestamp DESC LIMIT 3").await;
    assert_eq!(rows(&got).len(), 3);
}
