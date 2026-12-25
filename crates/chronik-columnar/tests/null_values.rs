//! A record without a value (a tombstone) is NULL in a topic's SQL table, a
//! record with an empty value is not, over files written when `_value` could
//! not be NULL and files written since, whichever the table's schema was read
//! from.

use std::sync::Arc;

use chronik_columnar::converter::{KafkaRecord, RecordBatchConverter};
use chronik_columnar::datafusion::arrow::array::{Int64Array, RecordBatch};
use chronik_columnar::datafusion::arrow::datatypes::{Field, Schema};
use chronik_columnar::projection::{ColumnSpec, ColumnType};
use chronik_columnar::{ColumnarConfig, ColumnarQueryEngine, ParquetSegmentWriter, StaticParquetPaths};

fn record(offset: i64, value: Option<&str>) -> KafkaRecord {
    KafkaRecord {
        topic: "t".into(),
        partition: 0,
        offset,
        timestamp_ms: 1_783_393_767_978 + offset,
        timestamp_type: 0,
        key: Some(format!("k{offset}").into_bytes()),
        value: value.map(|v| v.as_bytes().to_vec()),
        headers: vec![],
        embedding: None,
    }
}

/// A file of `records`, with the projected `columns`; `value_nullable: false`
/// declares `_value` as files were written before it could be NULL.
fn write(dir: &std::path::Path, name: &str, records: &[KafkaRecord], columns: &[ColumnSpec], value_nullable: bool) -> String {
    let mut batch = RecordBatchConverter::new().convert_with_columns(records, columns).unwrap();
    if !value_nullable {
        let fields: Vec<Arc<Field>> = batch
            .schema()
            .fields()
            .iter()
            .map(|f| if f.name() == "_value" { Arc::new(f.as_ref().clone().with_nullable(false)) } else { f.clone() })
            .collect();
        batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), batch.columns().to_vec()).unwrap();
    }
    let writer = ParquetSegmentWriter::new((*batch.schema()).clone(), ColumnarConfig::default());
    let (bytes, _) = writer.write_to_bytes(&[batch]).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path.to_string_lossy().to_string()
}

async fn numbers(engine: &ColumnarQueryEngine, sql: &str) -> Vec<i64> {
    let batches = engine.execute_sql(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    batches
        .iter()
        .flat_map(|b| b.column(0).as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec())
        .collect()
}

#[tokio::test]
async fn a_tombstone_is_null_over_old_and_new_files() {
    let dir = tempfile::tempdir().unwrap();
    let n = [ColumnSpec::new("n", ColumnType::Int64, &["/n"])];
    // Before: `_value` declared never NULL, an empty value, and no `n` column
    // (computed from the messages when read).
    let old = write(dir.path(), "old.parquet", &[record(0, Some(r#"{"n":10}"#)), record(1, Some(""))], &[], false);
    let new = write(
        dir.path(),
        "new.parquet",
        &[record(2, Some(r#"{"n":12}"#)), record(3, None), record(4, Some("")), record(5, Some(r#"{"n":15}"#))],
        &n,
        true,
    );

    // Whichever file the table's schema is read from.
    for sample in [&old, &new] {
        let engine = ColumnarQueryEngine::new();
        engine
            .register_live_parquet_table("t", Arc::new(StaticParquetPaths(vec![old.clone(), new.clone()])), sample, 0, &n)
            .await
            .unwrap();
        let schema = engine.get_table_schema("t").await.unwrap();
        assert!(schema.field_with_name("_value").unwrap().is_nullable(), "sample {sample}");

        let offsets = |condition: &str| format!("SELECT _offset FROM t WHERE {condition} ORDER BY _offset");
        assert_eq!(numbers(&engine, &offsets("_value IS NULL")).await, [3], "sample {sample}");
        assert_eq!(numbers(&engine, &offsets("_value IS NOT NULL")).await, [0, 1, 2, 4, 5], "sample {sample}");
        assert_eq!(numbers(&engine, &offsets("_value IS NOT NULL AND octet_length(_value) = 0")).await, [1, 4], "sample {sample}");
        assert_eq!(numbers(&engine, &offsets("n IS NULL")).await, [1, 3, 4], "sample {sample}");
        assert_eq!(numbers(&engine, "SELECT COUNT(*) FROM t").await, [6]);
        assert_eq!(numbers(&engine, "SELECT COUNT(_value) FROM t").await, [5], "sample {sample}");
        assert_eq!(numbers(&engine, "SELECT COUNT(n) FROM t").await, [3]);
        assert_eq!(numbers(&engine, "SELECT SUM(n) FROM t").await, [37]);
        assert_eq!(numbers(&engine, "SELECT COUNT(*) FROM t WHERE _value IS NULL").await, [1], "sample {sample}");
        assert_eq!(numbers(&engine, "SELECT COUNT(_key) FROM t").await, [6]);
    }
}
