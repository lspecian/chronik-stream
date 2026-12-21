//! Merging Parquet segment files into one.
//!
//! A partition's columnar data arrives as one small file per flush (a sealed
//! WAL segment, a catch-up batch). Merging rewrites a run of them, in offset
//! order, into one file with the topic's writer settings, so the number of
//! files a query opens stays proportional to the time it covers rather than
//! to the flushes that wrote it (#190). The policy (which files, when) and the
//! swap in the segment catalogue live in `chronik-storage`; this is the file
//! work only.

use anyhow::{anyhow, Context, Result};
use arrow_schema::SchemaRef;
use bytes::Bytes;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use std::fs::File;
use std::path::{Path, PathBuf};

use crate::config::ColumnarConfig;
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

/// Whether two files can be merged: the same columns, of the same types, in
/// the same order (schema metadata aside).
pub fn same_columns(a: &SchemaRef, b: &SchemaRef) -> bool {
    a.fields() == b.fields()
}

/// Write `sources`, in order, as one Parquet file at `out` with the writer
/// settings of `config`. Every source must have the first one's columns. Rows
/// are streamed one batch at a time: memory is bounded by a row group, not by
/// the merged file. A source is opened only while it is read.
///
/// Rows whose `_offset` is below `log_start` are deleted records (#206) and
/// are left out; 0 keeps every row.
pub fn merge_parquet(sources: &[MergeSource], out: &Path, config: &ColumnarConfig, log_start: i64) -> Result<MergedParquet> {
    let first = sources.first().ok_or_else(|| anyhow!("nothing to merge"))?;
    let schema = parquet_schema(first)?;
    let offset_column = schema.index_of("_offset").ok();
    if log_start > 0 && offset_column.is_none() {
        return Err(anyhow!("no _offset column to leave out what lies below offset {log_start}"));
    }
    let props = ParquetSegmentWriter::new((*schema).clone(), config.clone()).build_writer_properties()?;
    let file = File::create(out).with_context(|| format!("creating {}", out.display()))?;
    let mut writer = ArrowWriter::try_new(file, schema.clone(), Some(props))?;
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
            writer.write(&batch)?;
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
    use arrow_array::{Int64Array, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use std::sync::Arc;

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
        let merged = merge_parquet(&[MergeSource::File(a), MergeSource::File(b)], &out, &ColumnarConfig::default(), 120).unwrap();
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
        assert!(merge_parquet(&[MergeSource::File(a), MergeSource::File(b)], &out, &ColumnarConfig::default(), 0).is_err());
    }
}
