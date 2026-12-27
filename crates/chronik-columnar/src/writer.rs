//! Parquet segment writer for columnar storage.
//!
//! Writes Arrow RecordBatches to Parquet files with configurable compression,
//! row groups, bloom filters, and statistics.

use anyhow::{anyhow, Result};
use arrow_array::RecordBatch;
use arrow_schema::Schema;
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, Encoding};
use parquet::file::properties::{WriterProperties, WriterPropertiesBuilder};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::{ColumnarConfig, CompressionCodec, StatisticsLevel};
use crate::converter::{KafkaRecord, RecordBatchConverter};
use crate::projection::ColumnSpec;

/// Record bytes (key, value, headers) one conversion slice holds at most.
/// Arrow's string and binary arrays address their bytes with 32-bit offsets,
/// so one batch cannot hold a column of more than 2 GiB: a segment whose
/// values passed that panicked the indexer, and the broker with it (#275).
/// A projected string column holds at most what the values do, so a slice
/// this size keeps every column far below the limit.
pub const SLICE_BYTES: usize = 256 << 20;

/// Convert `records` (in offset order) and write them as one Parquet file,
/// a slice of at most `slice_bytes` of record bytes at a time: each slice is
/// converted, written into the file and dropped before the next, so neither
/// an Arrow column nor the memory a conversion holds grows with the segment.
/// Row groups are cut by the configured row count as before, whatever the
/// slices.
pub fn write_records(
    mut records: Vec<KafkaRecord>,
    columns: &[ColumnSpec],
    config: ColumnarConfig,
    slice_bytes: usize,
) -> Result<(Vec<u8>, ParquetWriteStats)> {
    if records.is_empty() {
        return Err(anyhow!("Cannot write an empty segment"));
    }
    let converter = RecordBatchConverter::new();
    let mut next_slice = |records: &mut Vec<KafkaRecord>| -> Result<RecordBatch> {
        let rest = records.split_off(slice_len(records, slice_bytes));
        let batch = converter.convert_with_columns(records, columns)?;
        *records = rest;
        Ok(batch)
    };
    let first = next_slice(&mut records)?;
    let props = ParquetSegmentWriter::new((*first.schema()).clone(), config).build_writer_properties()?;
    let mut buffer = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buffer, first.schema(), Some(props))?;
    let mut total_rows = first.num_rows();
    writer.write(&first)?;
    drop(first);
    while !records.is_empty() {
        let batch = next_slice(&mut records)?;
        total_rows += batch.num_rows();
        writer.write(&batch)?;
    }
    let metadata = writer.close()?;
    let stats = ParquetWriteStats {
        num_rows: total_rows,
        num_row_groups: metadata.row_groups().len(),
        file_size_bytes: metadata.row_groups().iter().map(|rg| rg.total_byte_size() as u64).sum(),
    };
    Ok((buffer, stats))
}

/// How many of `records` the first slice takes: as many as fit in
/// `slice_bytes`, and at least one (a single larger record goes alone).
fn slice_len(records: &[KafkaRecord], slice_bytes: usize) -> usize {
    let mut bytes = 0usize;
    for (i, r) in records.iter().enumerate() {
        bytes += r.key.as_ref().map_or(0, Vec::len)
            + r.value.as_ref().map_or(0, Vec::len)
            + r.headers.iter().map(|(k, v)| k.len() + v.as_ref().map_or(0, Vec::len)).sum::<usize>();
        if bytes > slice_bytes && i > 0 {
            return i;
        }
    }
    records.len()
}

/// Writer for creating Parquet segment files from Arrow RecordBatches.
pub struct ParquetSegmentWriter {
    config: ColumnarConfig,
    schema: Arc<Schema>,
}

impl ParquetSegmentWriter {
    /// Create a new Parquet segment writer.
    pub fn new(schema: Schema, config: ColumnarConfig) -> Self {
        Self {
            config,
            schema: Arc::new(schema),
        }
    }

    /// Get the schema used by this writer.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// Write a batch of records to a Parquet file.
    pub fn write_to_file(&self, batches: &[RecordBatch], path: &Path) -> Result<ParquetWriteStats> {
        let file = File::create(path)?;
        self.write_to_writer(batches, file)
    }

    /// Write batches to any writer implementing Write.
    pub fn write_to_writer<W: Write + Send>(
        &self,
        batches: &[RecordBatch],
        writer: W,
    ) -> Result<ParquetWriteStats> {
        if batches.is_empty() {
            return Err(anyhow!("Cannot write empty batch list"));
        }

        let props = self.build_writer_properties()?;
        let mut arrow_writer = ArrowWriter::try_new(writer, self.schema.clone(), Some(props))?;

        let mut total_rows = 0;
        for batch in batches {
            total_rows += batch.num_rows();
            arrow_writer.write(batch)?;
        }

        let metadata = arrow_writer.close()?;

        Ok(ParquetWriteStats {
            num_rows: total_rows,
            num_row_groups: metadata.row_groups().len(),
            file_size_bytes: metadata
                .row_groups()
                .iter()
                .map(|rg| rg.total_byte_size() as u64)
                .sum(),
        })
    }

    /// Write batches to a byte buffer.
    pub fn write_to_bytes(&self, batches: &[RecordBatch]) -> Result<(Vec<u8>, ParquetWriteStats)> {
        let mut buffer = Vec::new();
        let stats = self.write_to_writer(batches, &mut buffer)?;
        Ok((buffer, stats))
    }

    /// Parquet writer properties from config (compression, row groups, pages,
    /// statistics, bloom filters): what a file written here is written with.
    pub fn build_writer_properties(&self) -> Result<WriterProperties> {
        let mut builder = WriterProperties::builder()
            .set_compression(self.map_compression())
            .set_max_row_group_row_count(Some(self.config.row_group_size))
            .set_data_page_size_limit(self.config.page_size)
            .set_encoding(Encoding::PLAIN);
        builder = self.configure_dictionaries(builder);

        // Set statistics level
        builder = self.set_statistics_level(builder);

        // Configure bloom filters for specified columns
        if self.config.bloom_filter_enabled {
            builder = self.configure_bloom_filters(builder);
        }

        Ok(builder.build())
    }

    /// Map our compression codec to Parquet compression.
    fn map_compression(&self) -> Compression {
        match self.config.compression {
            CompressionCodec::None => Compression::UNCOMPRESSED,
            CompressionCodec::Snappy => Compression::SNAPPY,
            CompressionCodec::Gzip => Compression::GZIP(Default::default()),
            CompressionCodec::Lz4 => Compression::LZ4,
            CompressionCodec::Zstd => {
                Compression::ZSTD(parquet::basic::ZstdLevel::try_new(
                    self.config.compression_level as i32,
                ).unwrap_or_default())
            }
        }
    }

    /// Set statistics collection level.
    fn set_statistics_level(&self, builder: WriterPropertiesBuilder) -> WriterPropertiesBuilder {
        match self.config.statistics {
            StatisticsLevel::None => builder.set_statistics_enabled(
                parquet::file::properties::EnabledStatistics::None,
            ),
            StatisticsLevel::Chunk => builder.set_statistics_enabled(
                parquet::file::properties::EnabledStatistics::Chunk,
            ),
            StatisticsLevel::Full => builder.set_statistics_enabled(
                parquet::file::properties::EnabledStatistics::Page,
            ),
        }
    }

    /// Dictionary encoding: every column, none, or only the listed ones.
    fn configure_dictionaries(&self, mut builder: WriterPropertiesBuilder) -> WriterPropertiesBuilder {
        let listed = &self.config.dictionary_columns;
        if !self.config.dictionary_enabled || listed.is_empty() {
            return builder.set_dictionary_enabled(self.config.dictionary_enabled);
        }
        builder = builder.set_dictionary_enabled(false);
        for column in listed {
            builder = builder.set_column_dictionary_enabled(
                parquet::schema::types::ColumnPath::from(column.as_str()),
                true,
            );
        }
        builder
    }

    /// Configure bloom filters for specified columns.
    fn configure_bloom_filters(&self, mut builder: WriterPropertiesBuilder) -> WriterPropertiesBuilder {
        for col_name in &self.config.bloom_filter_columns {
            // Parquet bloom filter configuration
            builder = builder.set_column_bloom_filter_enabled(
                parquet::schema::types::ColumnPath::from(col_name.as_str()),
                true,
            );
        }
        builder
    }
}

/// Statistics from a Parquet write operation.
#[derive(Debug, Clone)]
pub struct ParquetWriteStats {
    /// Total number of rows written.
    pub num_rows: usize,
    /// Number of row groups created.
    pub num_row_groups: usize,
    /// Total file size in bytes.
    pub file_size_bytes: u64,
}

/// Generate the Parquet file path for a topic/partition/segment.
pub fn parquet_path(
    base_dir: &Path,
    topic: &str,
    partition: i32,
    segment_id: u64,
    config: &ColumnarConfig,
) -> PathBuf {
    use crate::config::PartitioningStrategy;

    match config.partitioning {
        PartitioningStrategy::None => {
            base_dir
                .join(topic)
                .join(format!("partition={}", partition))
                .join(format!("{:020}.parquet", segment_id))
        }
        PartitioningStrategy::Hourly => {
            // For hourly partitioning, segment_id encodes the hour
            let hour = segment_id / 3600;
            base_dir
                .join(topic)
                .join(format!("partition={}", partition))
                .join(format!("hour={:010}", hour))
                .join(format!("{:020}.parquet", segment_id))
        }
        PartitioningStrategy::Daily => {
            // For daily partitioning, segment_id encodes the day
            let day = segment_id / 86400;
            base_dir
                .join(topic)
                .join(format!("partition={}", partition))
                .join(format!("day={:010}", day))
                .join(format!("{:020}.parquet", segment_id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::converter::{KafkaRecord, RecordBatchConverter};
    use crate::schema::kafka_message_schema;
    use tempfile::tempdir;

    fn make_test_records(count: usize) -> Vec<KafkaRecord> {
        (0..count)
            .map(|i| KafkaRecord {
                topic: "test-topic".to_string(),
                partition: 0,
                offset: i as i64,
                timestamp_ms: 1704067200000 + i as i64,
                timestamp_type: 0,
                key: Some(format!("key-{}", i).into_bytes()),
                value: Some(format!("value-{}", i).into_bytes()),
                headers: vec![],
                embedding: None,
            })
            .collect()
    }

    #[test]
    fn test_write_parquet_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.parquet");

        let config = ColumnarConfig::default();
        let schema = kafka_message_schema();
        let writer = ParquetSegmentWriter::new(schema, config);

        let converter = RecordBatchConverter::new();
        let records = make_test_records(100);
        let batch = converter.convert(&records).unwrap();

        let stats = writer.write_to_file(&[batch], &path).unwrap();
        assert_eq!(stats.num_rows, 100);
        assert!(path.exists());
    }

    #[test]
    fn test_write_to_bytes() {
        let config = ColumnarConfig::default();
        let schema = kafka_message_schema();
        let writer = ParquetSegmentWriter::new(schema, config);

        let converter = RecordBatchConverter::new();
        let records = make_test_records(50);
        let batch = converter.convert(&records).unwrap();

        let (bytes, stats) = writer.write_to_bytes(&[batch]).unwrap();
        assert_eq!(stats.num_rows, 50);
        assert!(!bytes.is_empty());
        // Parquet magic bytes: PAR1
        assert_eq!(&bytes[..4], b"PAR1");
    }

    fn sized_records(n: usize, value_len: usize) -> Vec<KafkaRecord> {
        (0..n)
            .map(|i| KafkaRecord {
                topic: "t".into(),
                partition: 0,
                offset: i as i64,
                timestamp_ms: 1_700_000_000_000 + i as i64,
                timestamp_type: 0,
                key: None,
                value: Some(format!("{{\"msg\":\"{}\",\"n\":{}}}", "x".repeat(value_len), i).into_bytes()),
                headers: vec![],
                embedding: None,
            })
            .collect()
    }

    fn offsets_of(bytes: Vec<u8>) -> Vec<i64> {
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
        let reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap().build().unwrap();
        let mut out = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let col = batch.column_by_name("_offset").unwrap();
            let col = col.as_any().downcast_ref::<arrow_array::Int64Array>().unwrap();
            out.extend(col.iter().map(Option::unwrap));
        }
        out
    }

    /// A segment written in many small slices is one file with every record,
    /// in offset order, its projected column included, row groups cut by
    /// rows as when it was written whole.
    #[test]
    fn a_segment_is_written_in_slices() {
        let columns = vec![crate::projection::parse_columns("n:int64:/n").unwrap().remove(0)];
        let config = ColumnarConfig { row_group_size: 1_000, ..Default::default() };
        let (whole, whole_stats) = write_records(sized_records(5_000, 100), &columns, config.clone(), usize::MAX).unwrap();
        let (sliced, stats) = write_records(sized_records(5_000, 100), &columns, config, 10_000).unwrap();
        assert_eq!(stats.num_rows, 5_000);
        assert_eq!(stats.num_row_groups, whole_stats.num_row_groups);
        assert_eq!(offsets_of(sliced.clone()), (0..5_000).collect::<Vec<_>>());
        assert_eq!(offsets_of(whole), offsets_of(sliced));
    }

    /// A slice takes records up to its byte budget; one larger record goes
    /// alone instead of not at all.
    #[test]
    fn slices_hold_their_budget_and_a_large_record_goes_alone() {
        let records = sized_records(10, 1_000);
        let each = records[0].value.as_ref().unwrap().len();
        assert_eq!(slice_len(&records, each * 3), 3);
        assert_eq!(slice_len(&records, each / 2), 1);
        assert_eq!(slice_len(&records, usize::MAX), 10);
    }

    /// Values over 2 GiB in one segment: one batch cannot hold them (Arrow's
    /// offsets are 32-bit; it panicked the indexer and the broker, #275),
    /// slices can. Needs ~6 GB of memory: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn a_segment_over_2gib_of_values_is_written() {
        let records = sized_records(2_300, 1 << 20);
        let whole = std::panic::catch_unwind(|| RecordBatchConverter::new().convert(&records).map(|_| ()));
        assert!(!matches!(whole, Ok(Ok(()))), "one batch held more than 2 GiB of values");
        let (bytes, stats) = write_records(records, &[], ColumnarConfig::default(), SLICE_BYTES).unwrap();
        assert_eq!(stats.num_rows, 2_300);
        assert_eq!(offsets_of(bytes).len(), 2_300);
    }

    #[test]
    fn test_compression_mapping() {
        let config = ColumnarConfig { compression: CompressionCodec::Snappy, ..Default::default() };

        let schema = kafka_message_schema();
        let writer = ParquetSegmentWriter::new(schema, config);

        let compression = writer.map_compression();
        assert!(matches!(compression, Compression::SNAPPY));
    }

    fn written_with(config: ColumnarConfig) -> (Vec<u8>, parquet::file::metadata::ParquetMetaData) {
        let batch = RecordBatchConverter::new().convert(&make_test_records(20_000)).unwrap();
        let bytes = ParquetSegmentWriter::new(kafka_message_schema(), config).write_to_bytes(&[batch]).unwrap().0;
        let metadata = parquet::file::metadata::ParquetMetaDataReader::new()
            .parse_and_finish(&bytes::Bytes::from(bytes.clone()))
            .unwrap();
        (bytes, metadata)
    }

    fn column<'a>(
        metadata: &'a parquet::file::metadata::ParquetMetaData,
        name: &str,
    ) -> &'a parquet::file::metadata::ColumnChunkMetaData {
        metadata.row_group(0).columns().iter().find(|c| c.column_path().string() == name).unwrap()
    }

    /// Only the listed columns get a bloom filter, sized for the rows of
    /// their row group (about 13 bits a row), and none when turned off.
    #[test]
    fn a_bloom_filter_is_written_for_the_listed_columns_only() {
        let bloom = |enabled: bool, columns: &[&str]| ColumnarConfig {
            bloom_filter_enabled: enabled,
            bloom_filter_columns: columns.iter().map(|c| c.to_string()).collect(),
            row_group_size: 10_000,
            ..Default::default()
        };
        let (plain, metadata) = written_with(ColumnarConfig { row_group_size: 10_000, ..Default::default() });
        assert!(metadata.row_group(0).columns().iter().all(|c| c.bloom_filter_offset().is_none()));

        let (listed, metadata) = written_with(bloom(true, &["_key"]));
        assert!(column(&metadata, "_key").bloom_filter_offset().is_some());
        assert!(column(&metadata, "_offset").bloom_filter_offset().is_none());
        let cost = listed.len() - plain.len();
        assert!(cost > 0 && cost < 64 * 1024, "two row groups of 10,000 rows cost {cost} bytes of bloom filter");

        let (_, metadata) = written_with(bloom(false, &["_key"]));
        assert!(column(&metadata, "_key").bloom_filter_offset().is_none());
    }

    /// Every codec a topic may name writes a file that reads back.
    #[test]
    fn every_codec_a_topic_may_name_is_written() {
        for codec in ["none", "snappy", "gzip", "lz4", "zstd"] {
            let config = ColumnarConfig { compression: codec.parse().unwrap(), ..Default::default() };
            let (_, metadata) = written_with(config);
            assert_eq!(metadata.file_metadata().num_rows(), 20_000, "{codec}");
        }
    }

    /// The level, the dictionary, the statistics and the row group size of
    /// the config are the file's.
    #[test]
    fn the_files_follow_the_writer_settings() {
        let (level3, metadata) = written_with(ColumnarConfig::default());
        assert_eq!(metadata.num_row_groups(), 1);
        assert!(column(&metadata, "_key").statistics().is_some());
        assert!(column(&metadata, "_key").dictionary_page_offset().is_some());

        let (level19, _) = written_with(ColumnarConfig { compression_level: 19, ..Default::default() });
        assert!(level19.len() < level3.len(), "level 19: {} bytes, level 3: {}", level19.len(), level3.len());

        let (_, metadata) = written_with(ColumnarConfig { dictionary_enabled: false, ..Default::default() });
        assert!(metadata.row_group(0).columns().iter().all(|c| c.dictionary_page_offset().is_none()));

        let only = ColumnarConfig { dictionary_columns: vec!["_key".to_string()], ..Default::default() };
        let (_, metadata) = written_with(only);
        assert!(column(&metadata, "_key").dictionary_page_offset().is_some());
        assert!(column(&metadata, "_value").dictionary_page_offset().is_none());

        let none = ColumnarConfig { statistics: StatisticsLevel::None, ..Default::default() };
        let (_, metadata) = written_with(none);
        assert!(metadata.row_group(0).columns().iter().all(|c| c.statistics().is_none()));

        let (_, metadata) = written_with(ColumnarConfig { row_group_size: 5_000, ..Default::default() });
        assert_eq!(metadata.num_row_groups(), 4);
    }

    #[test]
    fn test_parquet_path_no_partitioning() {
        let config = ColumnarConfig { partitioning: crate::config::PartitioningStrategy::None, ..Default::default() };
        let path = parquet_path(
            Path::new("/data"),
            "my-topic",
            0,
            12345,
            &config,
        );
        assert_eq!(
            path.to_string_lossy(),
            "/data/my-topic/partition=0/00000000000000012345.parquet"
        );
    }

    #[test]
    fn test_parquet_path_daily_partitioning() {
        let mut config = ColumnarConfig::default();
        config.partitioning = crate::config::PartitioningStrategy::Daily;

        let path = parquet_path(
            Path::new("/data"),
            "my-topic",
            2,
            172800, // 2 days in seconds
            &config,
        );
        assert!(path.to_string_lossy().contains("day="));
    }
}
