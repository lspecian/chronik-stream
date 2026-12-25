//! Merging Parquet segment files into one.
//!
//! A partition's columnar data arrives as one small file per flush (a sealed
//! WAL segment, a catch-up batch). Merging rewrites a run of them, in offset
//! order, into one file with the topic's writer settings, so the number of
//! files a query opens stays proportional to the time it covers rather than
//! to the flushes that wrote it (#190). The policy (which files, when) and the
//! swap in the segment catalogue live in `chronik-storage`; this is the file
//! work only.
//!
//! A file is written in the layout the topic's writer uses now
//! ([`layout`]): a projected column it lacks (declared after it was written)
//! is computed from its messages here, once, instead of by every query that
//! reads the file (#259).

use anyhow::{anyhow, Context, Result};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, FieldRef, Schema, SchemaRef};
use bytes::Bytes;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::ColumnarConfig;
use crate::projection::ColumnSpec;
use crate::schema::with_nullable_value;
use crate::writer::ParquetSegmentWriter;

/// Where a source file's bytes are: on local disk, or already fetched (from
/// an object store).
#[derive(Debug, Clone)]
pub enum MergeSource {
    File(PathBuf),
    Bytes(Bytes),
}

/// What a merge wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergedParquet {
    /// Rows written.
    pub rows: usize,
    /// Rows the sources held, those below the log start included.
    pub read: usize,
    /// The lowest `_offset` written (`None`: no row, or no such column).
    pub min_offset: Option<i64>,
    pub row_groups: usize,
    pub bytes: u64,
}

/// The Arrow schema of a Parquet file (its footer only).
pub fn parquet_schema(source: &MergeSource) -> Result<SchemaRef> {
    Ok(match source {
        MergeSource::File(path) => {
            let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
            ParquetRecordBatchReaderBuilder::try_new(file)?.schema().clone()
        }
        MergeSource::Bytes(bytes) => ParquetRecordBatchReaderBuilder::try_new(bytes.clone())?.schema().clone(),
    })
}

/// The Arrow schema of a Parquet file of `file_size` bytes, from its last
/// bytes (what an object store gives by range). `Err(n)`: the footer is
/// longer than `tail`; the file's last `n` bytes hold it.
pub fn parquet_schema_of_tail(tail: &Bytes, file_size: u64) -> Result<std::result::Result<SchemaRef, usize>> {
    use parquet::errors::ParquetError;
    use parquet::file::metadata::ParquetMetaDataReader;
    let mut reader = ParquetMetaDataReader::new();
    match reader.try_parse_sized(tail, file_size) {
        Ok(()) => {}
        Err(ParquetError::NeedMoreData(needed)) => return Ok(Err(needed)),
        Err(e) => return Err(e.into()),
    }
    let metadata = reader.finish()?;
    let file = metadata.file_metadata();
    let schema = parquet::arrow::parquet_to_arrow_schema(file.schema_descr(), file.key_value_metadata())?;
    Ok(Ok(Arc::new(schema)))
}

/// Whether two files can be merged: the same columns, of the same types, in
/// the same order (schema metadata aside). Whether `_value` may be NULL is
/// not part of it: a file written before a record without a value was stored
/// as NULL says it may not, the ones after it that it may, and the file
/// merged from both says it may ([`layout`]).
pub fn same_columns(a: &SchemaRef, b: &SchemaRef) -> bool {
    with_nullable_value(a).fields() == with_nullable_value(b).fields()
}

/// Whether the messages of a file with these columns can be parsed: it has
/// them, as bytes.
fn has_messages(file: &Schema) -> bool {
    file.field_with_name("_value").is_ok_and(|f| {
        matches!(f.data_type(), DataType::Binary | DataType::LargeBinary | DataType::BinaryView)
    })
}

/// Whether a file with these columns holds what `spec` would have written:
/// the column, of a type a reader takes as it is. The test queries apply
/// (`live_parquet::reads_as`), so a file is rewritten for exactly the columns
/// they would compute.
fn holds(file: &Schema, spec: &ColumnSpec) -> bool {
    file.field_with_name(&spec.name)
        .is_ok_and(|f| crate::live_parquet::reads_as(f.data_type(), &spec.ty.sql_arrow_type()))
}

/// Whether a file with these columns lacks one of the topic's projected
/// `columns` that its messages could give: every query that uses the column
/// computes it from them. Writing the file again ([`merge_parquet`]) stores it.
pub fn lacks_columns(file: &Schema, columns: &[ColumnSpec]) -> bool {
    has_messages(file) && columns.iter().any(|spec| !holds(file, spec))
}

/// The columns a file with columns `file` has once written again for a topic
/// that projects `columns`: its own that are no projected column, in their
/// order, then the projected ones as the writer lays them out. A file written
/// with the topic's present config has this layout already. A file without
/// messages to compute a column from keeps its own. `_value` may be NULL, as
/// the writer declares it, whatever the file says.
pub fn layout(file: &SchemaRef, columns: &[ColumnSpec]) -> SchemaRef {
    if !has_messages(file) {
        return file.clone();
    }
    let file = &with_nullable_value(file);
    let mut fields: Vec<FieldRef> =
        file.fields().iter().filter(|f| !columns.iter().any(|c| c.name == *f.name())).cloned().collect();
    fields.extend(columns.iter().map(|c| Arc::new(c.arrow_field())));
    Arc::new(Schema::new_with_metadata(fields, file.metadata().clone()))
}

/// `batch`, of a file's columns, in the layout `out` ([`layout`]): the
/// projected columns the file lacks computed from its messages (parsed once
/// for all of them), the others taken as they are, cast where the file kept
/// another encoding of the type.
fn in_layout(batch: &RecordBatch, out: &SchemaRef, columns: &[ColumnSpec]) -> Result<RecordBatch> {
    let file = batch.schema();
    if file.fields() == out.fields() {
        return Ok(batch.clone().with_schema(out.clone())?);
    }
    let missing: Vec<ColumnSpec> = columns.iter().filter(|spec| !holds(&file, spec)).cloned().collect();
    let computed = if missing.is_empty() {
        Vec::new()
    } else {
        let values = batch.column(file.index_of("_value")?);
        crate::udfs::project_binary_columns(values.as_ref(), &missing)
            .ok_or_else(|| anyhow!("_value is not a column of bytes"))?
    };
    let arrays = out
        .fields()
        .iter()
        .map(|field| {
            let array: ArrayRef = match missing.iter().position(|spec| spec.name == *field.name()) {
                Some(i) => computed[i].clone(),
                None => batch.column(file.index_of(field.name())?).clone(),
            };
            if array.data_type() == field.data_type() {
                Ok(array)
            } else {
                Ok(arrow::compute::cast(&array, field.data_type())?)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(RecordBatch::try_new(out.clone(), arrays)?)
}

/// Write `sources`, in order, as one Parquet file at `out` with the writer
/// settings of `config`, in the [`layout`] of a topic that projects `columns`.
/// Every source must have the first one's columns. Rows
/// are streamed one batch at a time: memory is bounded by a row group, not by
/// the merged file. A source is opened only while it is read.
///
/// Rows whose `_offset` is below `log_start` are deleted records (#206) and
/// are left out; 0 keeps every row.
pub fn merge_parquet(
    sources: &[MergeSource],
    out: &Path,
    config: &ColumnarConfig,
    log_start: i64,
    columns: &[ColumnSpec],
) -> Result<MergedParquet> {
    let first = sources.first().ok_or_else(|| anyhow!("nothing to merge"))?;
    // What every source is read as: the first one's columns, `_value` able to
    // hold NULL whichever of them says so.
    let schema = with_nullable_value(&parquet_schema(first)?);
    let written = layout(&schema, columns);
    let offset_column = schema.index_of("_offset").ok();
    if log_start > 0 && offset_column.is_none() {
        return Err(anyhow!("no _offset column to leave out what lies below offset {log_start}"));
    }
    let props = ParquetSegmentWriter::new((*written).clone(), config.clone()).build_writer_properties()?;
    let file = File::create(out).with_context(|| format!("creating {}", out.display()))?;
    let mut writer = ArrowWriter::try_new(file, written.clone(), Some(props))?;
    let mut rows = 0usize;
    let mut read = 0usize;
    let mut min_offset: Option<i64> = None;
    for (i, source) in sources.iter().enumerate() {
        let reader = match source {
            MergeSource::File(path) => {
                let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
                checked(ParquetRecordBatchReaderBuilder::try_new(file)?, &schema, i)?
            }
            MergeSource::Bytes(bytes) => checked(ParquetRecordBatchReaderBuilder::try_new(bytes.clone())?, &schema, i)?,
        };
        for batch in reader {
            let mut batch = batch?.with_schema(schema.clone())?;
            read += batch.num_rows();
            let offsets = offset_column
                .map(|c| {
                    batch
                        .column(c)
                        .as_any()
                        .downcast_ref::<arrow_array::Int64Array>()
                        .cloned()
                        .ok_or_else(|| anyhow!("_offset is not a 64-bit integer column"))
                })
                .transpose()?;
            if let (Some(offsets), true) = (&offsets, log_start > 0) {
                if offsets.values().iter().any(|&o| o < log_start) {
                    let keep: arrow_array::BooleanArray = offsets.values().iter().map(|&o| Some(o >= log_start)).collect();
                    batch = arrow::compute::filter_record_batch(&batch, &keep)?;
                }
            }
            if batch.num_rows() == 0 {
                continue;
            }
            if let Some(c) = offset_column {
                if let Some(col) = batch.column(c).as_any().downcast_ref::<arrow_array::Int64Array>() {
                    let low = col.values().iter().copied().min();
                    min_offset = match (min_offset, low) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                }
            }
            rows += batch.num_rows();
            writer.write(&in_layout(&batch, &written, columns)?)?;
        }
    }
    let metadata = writer.close()?;
    let bytes = std::fs::metadata(out).with_context(|| format!("reading {}", out.display()))?.len();
    Ok(MergedParquet { rows, read, min_offset, row_groups: metadata.row_groups().len(), bytes })
}

/// The reader of a source, once its columns are checked against the first.
fn checked<T: parquet::file::reader::ChunkReader + 'static>(
    builder: ParquetRecordBatchReaderBuilder<T>,
    schema: &SchemaRef,
    i: usize,
) -> Result<parquet::arrow::arrow_reader::ParquetRecordBatchReader> {
    if !same_columns(builder.schema(), schema) {
        return Err(anyhow!("source {i} has other columns than the first"));
    }
    Ok(builder.build()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{Array, BinaryArray, Float64Array, Int64Array, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use crate::projection::{ColumnSpec, ColumnType};

    fn file(dir: &Path, name: &str, from: i64, n: i64, extra: bool) -> PathBuf {
        let mut fields = vec![Field::new("_offset", DataType::Int64, false)];
        let offsets = Int64Array::from_iter_values(from..from + n);
        let mut columns: Vec<arrow_array::ArrayRef> = vec![Arc::new(offsets)];
        if extra {
            fields.push(Field::new("v", DataType::Utf8, true));
            columns.push(Arc::new(StringArray::from_iter_values((from..from + n).map(|o| format!("r{o}")))));
        }
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
        let path = dir.join(name);
        ParquetSegmentWriter::new((*batch.schema()).clone(), ColumnarConfig::default())
            .write_to_file(&[batch], &path)
            .unwrap();
        path
    }

    fn offsets(path: &Path) -> Vec<i64> {
        let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(path).unwrap()).unwrap().build().unwrap();
        let mut out = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let col = batch.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
            out.extend(col.values().iter().copied());
        }
        out
    }

    #[test]
    fn merged_file_holds_every_row_in_source_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = file(dir.path(), "a.parquet", 0, 100, true);
        let b = file(dir.path(), "b.parquet", 100, 50, true);
        let c_bytes = Bytes::from(std::fs::read(file(dir.path(), "c.parquet", 150, 7, true)).unwrap());
        let out = dir.path().join("m.parquet");
        let merged = merge_parquet(
            &[MergeSource::File(a), MergeSource::File(b), MergeSource::Bytes(c_bytes)],
            &out,
            &ColumnarConfig::default(),
            0,
            &[],
        )
        .unwrap();
        assert_eq!(merged.rows, 157);
        assert_eq!(offsets(&out), (0..157).collect::<Vec<_>>());
        assert_eq!(merged.bytes, std::fs::metadata(&out).unwrap().len());
    }

    #[test]
    fn rows_below_the_log_start_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let a = file(dir.path(), "a.parquet", 0, 100, true);
        let b = file(dir.path(), "b.parquet", 100, 50, true);
        let out = dir.path().join("m.parquet");
        let merged = merge_parquet(&[MergeSource::File(a), MergeSource::File(b)], &out, &ColumnarConfig::default(), 120, &[]).unwrap();
        assert_eq!((merged.read, merged.rows, merged.min_offset), (150, 30, Some(120)));
        assert_eq!(offsets(&out), (120..150).collect::<Vec<_>>());
    }

    #[test]
    fn files_of_other_columns_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let a = file(dir.path(), "a.parquet", 0, 10, true);
        let b = file(dir.path(), "b.parquet", 10, 10, false);
        let (sa, sb) = (
            parquet_schema(&MergeSource::File(a.clone())).unwrap(),
            parquet_schema(&MergeSource::File(b.clone())).unwrap(),
        );
        assert!(!same_columns(&sa, &sb));
        let out = dir.path().join("m.parquet");
        assert!(merge_parquet(&[MergeSource::File(a), MergeSource::File(b)], &out, &ColumnarConfig::default(), 0, &[]).is_err());
    }

    /// A file of messages `{"n": <offset>, "a": {"x": "v<offset % 3>"}}`
    /// (every fifth not JSON), with the columns `stored` gives besides.
    fn messages(dir: &Path, name: &str, n: i64, stored: Vec<(Field, ArrayRef)>) -> PathBuf {
        let values: Vec<Vec<u8>> = (0..n)
            .map(|o| if o % 5 == 4 { b"not json".to_vec() } else { format!(r#"{{"n":{o},"a":{{"x":"v{}"}}}}"#, o % 3).into_bytes() })
            .collect();
        let mut fields = vec![Field::new("_offset", DataType::Int64, false), Field::new("_value", DataType::Binary, true)];
        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from_iter_values(0..n)),
            Arc::new(BinaryArray::from_iter_values(values.iter().map(Vec::as_slice))),
        ];
        for (field, column) in stored {
            fields.push(field);
            columns.push(column);
        }
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
        let path = dir.join(name);
        ParquetSegmentWriter::new((*batch.schema()).clone(), ColumnarConfig::default()).write_to_file(&[batch], &path).unwrap();
        path
    }

    fn read(path: &Path) -> RecordBatch {
        let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(path).unwrap()).unwrap();
        let schema = reader.schema().clone();
        let batches: Vec<RecordBatch> = reader.build().unwrap().map(Result::unwrap).collect();
        arrow::compute::concat_batches(&schema, &batches).unwrap()
    }

    fn specs() -> Vec<ColumnSpec> {
        vec![ColumnSpec::new("n", ColumnType::Float64, &["/n"]), ColumnSpec::new("x", ColumnType::String, &["/a/x"])]
    }

    #[test]
    fn a_column_declared_after_the_file_was_written_is_filled_from_its_messages() {
        let dir = tempfile::tempdir().unwrap();
        let old = messages(dir.path(), "old.parquet", 20, vec![]);
        let schema = parquet_schema(&MergeSource::File(old.clone())).unwrap();
        assert!(lacks_columns(&schema, &specs()));
        assert!(!lacks_columns(&schema, &[]));

        let out = dir.path().join("m.parquet");
        let merged = merge_parquet(&[MergeSource::File(old)], &out, &ColumnarConfig::default(), 0, &specs()).unwrap();
        assert_eq!((merged.read, merged.rows), (20, 20));
        let batch = read(&out);
        let names: Vec<&str> = batch.schema_ref().fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(names, ["_offset", "_value", "n", "x"]);
        let n = batch.column(2).as_any().downcast_ref::<Float64Array>().unwrap();
        let x = batch.column(3).as_any().downcast_ref::<StringArray>().unwrap();
        for o in 0..20usize {
            if o % 5 == 4 {
                assert!(n.is_null(o) && x.is_null(o), "row {o}: no JSON, no value");
            } else {
                assert_eq!((n.value(o), x.value(o)), (o as f64, format!("v{}", o % 3).as_str()));
            }
        }
        // The file is as the writer lays one out now: nothing more to fill.
        let written = parquet_schema(&MergeSource::File(out)).unwrap();
        assert!(!lacks_columns(&written, &specs()));
        assert!(same_columns(&written, &layout(&written, &specs())));
    }

    #[test]
    fn a_stored_column_is_kept_cast_or_computed_by_what_a_query_would_do() {
        let dir = tempfile::tempdir().unwrap();
        // `n` stored as integers: read as it is for a float column (cast, not
        // recomputed: 100 + offset is not what the messages say). `x` stored
        // as a number where the topic now says text: computed again.
        let stored = vec![
            (Field::new("n", DataType::Int64, true), Arc::new(Int64Array::from_iter_values(100..110)) as ArrayRef),
            (Field::new("x", DataType::Int64, true), Arc::new(Int64Array::from_iter_values(0..10)) as ArrayRef),
            (Field::new("gone", DataType::Utf8, true), Arc::new(StringArray::from_iter_values((0..10).map(|o| format!("g{o}")))) as ArrayRef),
        ];
        let old = messages(dir.path(), "old.parquet", 10, stored);
        let schema = parquet_schema(&MergeSource::File(old.clone())).unwrap();
        assert!(lacks_columns(&schema, &specs()));
        let out = dir.path().join("m.parquet");
        merge_parquet(&[MergeSource::File(old)], &out, &ColumnarConfig::default(), 0, &specs()).unwrap();
        let batch = read(&out);
        let names: Vec<&str> = batch.schema_ref().fields().iter().map(|f| f.name().as_str()).collect();
        // A column the topic no longer projects stays, before the projected ones.
        assert_eq!(names, ["_offset", "_value", "gone", "n", "x"]);
        let n = batch.column(3).as_any().downcast_ref::<Float64Array>().unwrap();
        let x = batch.column(4).as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!((n.value(0), n.value(3)), (100.0, 103.0));
        assert_eq!((x.value(0), x.value(2)), ("v0", "v2"));
        assert!(x.is_null(4));
    }

    #[test]
    fn a_file_in_the_present_layout_or_without_messages_is_not_one_to_fill() {
        let dir = tempfile::tempdir().unwrap();
        let no_messages = file(dir.path(), "a.parquet", 0, 10, true);
        let schema = parquet_schema(&MergeSource::File(no_messages)).unwrap();
        assert!(!lacks_columns(&schema, &specs()));
        assert!(same_columns(&schema, &layout(&schema, &specs())));
    }

    /// A file of `_offset` and `_value` from `from`, its `_value` declared
    /// able to hold NULL or not.
    fn values(dir: &Path, name: &str, from: i64, values: Vec<Option<&[u8]>>, nullable: bool) -> PathBuf {
        let fields = vec![Field::new("_offset", DataType::Int64, false), Field::new("_value", DataType::Binary, nullable)];
        let columns: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from_iter_values(from..from + values.len() as i64)),
            Arc::new(BinaryArray::from(values)),
        ];
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
        let path = dir.join(name);
        ParquetSegmentWriter::new((*batch.schema()).clone(), ColumnarConfig::default()).write_to_file(&[batch], &path).unwrap();
        path
    }

    /// Files written when `_value` could not be NULL merge with the ones
    /// written since, in either order, and a tombstone stays NULL, an empty
    /// value empty, and neither has a projected column.
    #[test]
    fn files_from_before_values_could_be_null_merge_with_the_ones_after() {
        let dir = tempfile::tempdir().unwrap();
        let before = values(dir.path(), "before.parquet", 0, vec![Some(br#"{"n":1}"#), Some(b"")], false);
        let after = values(dir.path(), "after.parquet", 2, vec![Some(br#"{"n":3}"#), None, Some(b"")], true);
        let (sb, sa) = (
            parquet_schema(&MergeSource::File(before.clone())).unwrap(),
            parquet_schema(&MergeSource::File(after.clone())).unwrap(),
        );
        assert!(!sb.field_with_name("_value").unwrap().is_nullable() && sa.field_with_name("_value").unwrap().is_nullable());
        assert!(same_columns(&sb, &sa) && same_columns(&sa, &sb));

        let n = [ColumnSpec::new("n", ColumnType::Int64, &["/n"])];
        for (name, sources, want, want_n) in [
            (
                "ba.parquet",
                vec![before.clone(), after.clone()],
                vec![Some(br#"{"n":1}"#.as_slice()), Some(b""), Some(br#"{"n":3}"#), None, Some(b"")],
                vec![Some(1), None, Some(3), None, None],
            ),
            (
                "ab.parquet",
                vec![after.clone(), before.clone()],
                vec![Some(br#"{"n":3}"#.as_slice()), None, Some(b""), Some(br#"{"n":1}"#), Some(b"")],
                vec![Some(3), None, None, Some(1), None],
            ),
            ("b.parquet", vec![before.clone()], vec![Some(br#"{"n":1}"#.as_slice()), Some(b"")], vec![Some(1), None]),
        ] {
            let out = dir.path().join(name);
            let sources: Vec<MergeSource> = sources.into_iter().map(MergeSource::File).collect();
            let merged = merge_parquet(&sources, &out, &ColumnarConfig::default(), 0, &n).unwrap();
            assert_eq!(merged.rows, want.len(), "{name}");
            let batch = read(&out);
            assert!(batch.schema_ref().field_with_name("_value").unwrap().is_nullable(), "{name}");
            let got = batch.column(1).as_any().downcast_ref::<BinaryArray>().unwrap();
            assert_eq!(got.iter().collect::<Vec<_>>(), want, "{name}");
            let got_n = batch.column(2).as_any().downcast_ref::<Int64Array>().unwrap();
            assert_eq!(got_n.iter().collect::<Vec<_>>(), want_n, "{name}");
            // Merged with either kind again.
            let written = parquet_schema(&MergeSource::File(out)).unwrap();
            assert!(same_columns(&written, &layout(&sb, &n)) && same_columns(&written, &layout(&sa, &n)));
        }
    }

    #[test]
    fn the_schema_is_read_from_a_files_last_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = messages(dir.path(), "f.parquet", 50, vec![]);
        let bytes = Bytes::from(std::fs::read(&path).unwrap());
        let size = bytes.len() as u64;
        let whole = parquet_schema(&MergeSource::File(path)).unwrap();
        // Too short a tail says how many bytes hold the footer.
        let needed = parquet_schema_of_tail(&bytes.slice(bytes.len() - 16..), size).unwrap().unwrap_err();
        assert!(needed > 16 && (needed as u64) <= size);
        let schema = parquet_schema_of_tail(&bytes.slice(bytes.len() - needed..), size).unwrap().unwrap();
        assert!(same_columns(&schema, &whole));
    }
}
