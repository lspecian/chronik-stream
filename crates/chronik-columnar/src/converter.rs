//! Record conversion from Kafka records to Arrow RecordBatch.
//!
//! Converts CanonicalRecord instances to Arrow RecordBatch format for columnar storage.

use anyhow::{anyhow, Result};
use arrow_array::{
    Array, ArrayRef, BinaryArray, Int32Array, Int64Array,
    Int8Array, RecordBatch, StringArray,
};
use arrow_schema::{DataType, Schema};
use std::sync::Arc;

use crate::json_schema::InferredJsonSchema;
use crate::projection::{ColumnSpec, ColumnType, Projected};
use crate::schema::kafka_message_schema;

/// A minimal representation of a Kafka record for conversion.
/// This mirrors the essential fields from CanonicalRecord.
#[derive(Debug, Clone)]
pub struct KafkaRecord {
    /// Topic name.
    pub topic: String,
    /// Partition number.
    pub partition: i32,
    /// Message offset.
    pub offset: i64,
    /// Timestamp in milliseconds.
    pub timestamp_ms: i64,
    /// Timestamp type (0=CreateTime, 1=LogAppendTime).
    pub timestamp_type: i8,
    /// Message key (optional).
    pub key: Option<Vec<u8>>,
    /// Message value/payload; `None` for a record without one (a tombstone),
    /// which is not a record with an empty one.
    pub value: Option<Vec<u8>>,
    /// Message headers as key-value pairs.
    pub headers: Vec<(String, Option<Vec<u8>>)>,
    /// Embedding vector (optional, for vector-enabled topics).
    /// The embedding is generated asynchronously by the WalIndexer.
    pub embedding: Option<Vec<f32>>,
}

/// Converter for transforming Kafka records to Arrow format.
pub struct RecordBatchConverter {
    schema: Schema,
}

impl Default for RecordBatchConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordBatchConverter {
    /// Create a new converter with the standard Kafka schema.
    pub fn new() -> Self {
        Self {
            schema: kafka_message_schema(),
        }
    }

    /// Create a converter with a custom schema.
    pub fn with_schema(schema: Schema) -> Self {
        Self { schema }
    }

    /// Get the schema used by this converter.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// Convert a batch of Kafka records to an Arrow RecordBatch.
    pub fn convert(&self, records: &[KafkaRecord]) -> Result<RecordBatch> {
        if records.is_empty() {
            return Err(anyhow!("Cannot convert empty record batch"));
        }

        let num_rows = records.len();

        // Build column arrays
        let topics: StringArray = records.iter().map(|r| Some(r.topic.as_str())).collect();

        let partitions: Int32Array = records.iter().map(|r| Some(r.partition)).collect();

        let offsets: Int64Array = records.iter().map(|r| Some(r.offset)).collect();

        // Build timestamp array with timezone using builder
        let timestamps = {
            use arrow_array::builder::TimestampMillisecondBuilder;
            let mut builder = TimestampMillisecondBuilder::new()
                .with_timezone("UTC");
            for record in records {
                builder.append_value(record.timestamp_ms);
            }
            builder.finish()
        };

        let timestamp_types: Int8Array = records.iter().map(|r| Some(r.timestamp_type)).collect();

        let keys: BinaryArray = records.iter().map(|r| r.key.as_deref()).collect();

        let values: BinaryArray = records.iter().map(|r| r.value.as_deref()).collect();

        // For headers, we create a simplified representation for now
        // Full Map type support requires more complex construction
        let headers = self.build_headers_array(records)?;

        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(topics),
            Arc::new(partitions),
            Arc::new(offsets),
            Arc::new(timestamps),
            Arc::new(timestamp_types),
            Arc::new(keys),
            Arc::new(values),
            headers,
        ];

        // Handle embedding column if schema has it
        if let Some(embedding_dims) = self.embedding_dimensions() {
            let embedding_array = self.build_embedding_array(records, embedding_dims)?;
            columns.push(embedding_array);
        }

        // Verify we have the right number of columns
        if columns.len() != self.schema.fields().len() {
            return Err(anyhow!(
                "Column count mismatch: got {}, expected {}",
                columns.len(),
                self.schema.fields().len()
            ));
        }

        // Verify all columns have the same length
        for (i, col) in columns.iter().enumerate() {
            if col.len() != num_rows {
                return Err(anyhow!(
                    "Column {} has {} rows, expected {}",
                    i,
                    col.len(),
                    num_rows
                ));
            }
        }

        RecordBatch::try_new(Arc::new(self.schema.clone()), columns)
            .map_err(|e| anyhow!("Failed to create RecordBatch: {}", e))
    }

    /// Convert records to RecordBatch with additional JSON-extracted columns.
    ///
    /// Parses each record's `value` as JSON and extracts fields according to
    /// the provided `InferredJsonSchema`. Non-JSON values produce null columns.
    pub fn convert_with_json(
        &self,
        records: &[KafkaRecord],
        json_schema: &InferredJsonSchema,
    ) -> Result<RecordBatch> {
        let columns: Vec<ColumnSpec> = json_schema
            .fields
            .iter()
            .filter_map(crate::projection::column_from_inferred)
            .collect();
        self.convert_with_columns(records, &columns)
    }

    /// Convert records to a RecordBatch carrying the envelope plus one typed
    /// column per projected column (issue #73). Each value is parsed once; a
    /// value that is not JSON (an empty one, none at all), or lacks a column,
    /// yields NULL there.
    pub fn convert_with_columns(
        &self,
        records: &[KafkaRecord],
        columns: &[ColumnSpec],
    ) -> Result<RecordBatch> {
        use arrow_array::builder::{BooleanBuilder, Float64Builder, Int64Builder, StringBuilder, TimestampNanosecondBuilder};

        if records.is_empty() {
            return Err(anyhow!("Cannot convert empty record batch"));
        }
        let base_batch = self.convert(records)?;
        if columns.is_empty() {
            return Ok(base_batch);
        }

        enum Builder {
            Str(StringBuilder),
            Int(Int64Builder),
            Float(Float64Builder),
            Bool(BooleanBuilder),
            Ts(TimestampNanosecondBuilder),
        }
        let mut builders: Vec<Builder> = columns
            .iter()
            .map(|c| match c.ty {
                ColumnType::String | ColumnType::Json => Builder::Str(StringBuilder::with_capacity(records.len(), records.len() * 16)),
                ColumnType::Int64 => Builder::Int(Int64Builder::with_capacity(records.len())),
                ColumnType::Float64 => Builder::Float(Float64Builder::with_capacity(records.len())),
                ColumnType::Boolean => Builder::Bool(BooleanBuilder::with_capacity(records.len())),
                ColumnType::Timestamp => Builder::Ts(
                    TimestampNanosecondBuilder::with_capacity(records.len())
                        .with_timezone(crate::projection::TIMESTAMP_TZ),
                ),
            })
            .collect();

        for record in records {
            let parsed: Option<serde_json::Value> =
                record.value.as_deref().and_then(|value| serde_json::from_slice(value).ok());
            for (spec, builder) in columns.iter().zip(builders.iter_mut()) {
                let value = parsed.as_ref().and_then(|v| spec.extract(v));
                match (builder, value) {
                    (Builder::Str(b), Some(Projected::Str(s))) => b.append_value(s),
                    (Builder::Int(b), Some(Projected::Int(i))) => b.append_value(i),
                    (Builder::Float(b), Some(Projected::Float(f))) => b.append_value(f),
                    (Builder::Bool(b), Some(Projected::Bool(x))) => b.append_value(x),
                    (Builder::Ts(b), Some(Projected::TimestampNanos(n))) => b.append_value(n),
                    (Builder::Str(b), _) => b.append_null(),
                    (Builder::Int(b), _) => b.append_null(),
                    (Builder::Float(b), _) => b.append_null(),
                    (Builder::Bool(b), _) => b.append_null(),
                    (Builder::Ts(b), _) => b.append_null(),
                }
            }
        }

        let mut fields: Vec<arrow_schema::FieldRef> = base_batch.schema().fields().iter().cloned().collect();
        let mut arrays: Vec<ArrayRef> = base_batch.columns().to_vec();
        for (spec, builder) in columns.iter().zip(builders) {
            fields.push(Arc::new(spec.arrow_field()));
            arrays.push(match builder {
                Builder::Str(mut b) => Arc::new(b.finish()),
                Builder::Int(mut b) => Arc::new(b.finish()),
                Builder::Float(mut b) => Arc::new(b.finish()),
                Builder::Bool(mut b) => Arc::new(b.finish()),
                Builder::Ts(mut b) => Arc::new(b.finish()),
            });
        }
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
            .map_err(|e| anyhow!("Failed to create extended RecordBatch: {}", e))
    }

    /// Build the headers array as a Map type.
    fn build_headers_array(&self, records: &[KafkaRecord]) -> Result<ArrayRef> {
        use arrow_array::builder::{
            BinaryBuilder, MapBuilder, MapFieldNames, StringBuilder,
        };

        let key_builder = StringBuilder::new();
        let value_builder = BinaryBuilder::new();
        // The names `kafka_message_schema` gives them; arrow's defaults differ.
        let names = MapFieldNames {
            entry: "entries".to_string(),
            key: "keys".to_string(),
            value: "values".to_string(),
        };
        let mut map_builder = MapBuilder::new(Some(names), key_builder, value_builder);


        for record in records {
            if record.headers.is_empty() {
                map_builder.append(true)?;
            } else {
                for (key, value) in &record.headers {
                    map_builder.keys().append_value(key);
                    match value {
                        Some(v) => map_builder.values().append_value(v),
                        None => map_builder.values().append_null(),
                    }
                }
                map_builder.append(true)?;
            }
        }

        Ok(Arc::new(map_builder.finish()))
    }

    /// Get the embedding dimensions if the schema has an _embedding column.
    fn embedding_dimensions(&self) -> Option<i32> {
        self.schema
            .field_with_name("_embedding")
            .ok()
            .and_then(|f| {
                if let DataType::FixedSizeList(_, dims) = f.data_type() {
                    Some(*dims)
                } else {
                    None
                }
            })
    }

    /// Build the embedding array as a FixedSizeList<Float32>.
    fn build_embedding_array(&self, records: &[KafkaRecord], dimensions: i32) -> Result<ArrayRef> {
        use arrow_array::builder::{FixedSizeListBuilder, Float32Builder};

        let value_builder = Float32Builder::new();
        let mut list_builder = FixedSizeListBuilder::new(value_builder, dimensions);

        for record in records {
            match &record.embedding {
                Some(embedding) => {
                    // Validate embedding dimensions
                    if embedding.len() != dimensions as usize {
                        return Err(anyhow!(
                            "Embedding dimension mismatch: got {}, expected {}",
                            embedding.len(),
                            dimensions
                        ));
                    }

                    // Append each value in the embedding
                    for value in embedding {
                        list_builder.values().append_value(*value);
                    }
                    list_builder.append(true);
                }
                None => {
                    // Append null embedding (placeholder zeros for the list, then null marker)
                    for _ in 0..dimensions {
                        list_builder.values().append_null();
                    }
                    list_builder.append(false); // Mark as null
                }
            }
        }

        Ok(Arc::new(list_builder.finish()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{FixedSizeListArray, Float32Array};

    fn make_test_record(offset: i64) -> KafkaRecord {
        KafkaRecord {
            topic: "test-topic".to_string(),
            partition: 0,
            offset,
            timestamp_ms: 1704067200000 + offset, // 2024-01-01 + offset ms
            timestamp_type: 0,
            key: Some(format!("key-{}", offset).into_bytes()),
            value: Some(format!("value-{}", offset).into_bytes()),
            headers: vec![("header1".to_string(), Some(b"value1".to_vec()))],
            embedding: None,
        }
    }

    fn make_test_record_with_embedding(offset: i64, dims: usize) -> KafkaRecord {
        let mut record = make_test_record(offset);
        // Create a simple embedding: values based on offset
        record.embedding = Some((0..dims).map(|i| (offset as f32) + (i as f32) * 0.01).collect());
        record
    }

    #[test]
    fn test_convert_single_record() {
        let converter = RecordBatchConverter::new();
        let records = vec![make_test_record(0)];
        let batch = converter.convert(&records).unwrap();

        assert_eq!(batch.num_rows(), 1);
        assert_eq!(batch.num_columns(), 8);
    }

    #[test]
    fn test_convert_multiple_records() {
        let converter = RecordBatchConverter::new();
        let records: Vec<_> = (0..100).map(make_test_record).collect();
        let batch = converter.convert(&records).unwrap();

        assert_eq!(batch.num_rows(), 100);
    }

    #[test]
    fn test_convert_empty_fails() {
        let converter = RecordBatchConverter::new();
        let records: Vec<KafkaRecord> = vec![];
        assert!(converter.convert(&records).is_err());
    }

    #[test]
    fn test_null_key() {
        let converter = RecordBatchConverter::new();
        let mut record = make_test_record(0);
        record.key = None;
        let batch = converter.convert(&[record]).unwrap();

        let key_col = batch
            .column_by_name("_key")
            .unwrap()
            .as_any()
            .downcast_ref::<BinaryArray>()
            .unwrap();
        assert!(key_col.is_null(0));
    }

    #[test]
    fn test_empty_headers() {
        let converter = RecordBatchConverter::new();
        let mut record = make_test_record(0);
        record.headers = vec![];
        let batch = converter.convert(&[record]).unwrap();
        assert_eq!(batch.num_rows(), 1);
    }

    #[test]
    fn test_convert_with_embedding() {
        use crate::schema::kafka_message_schema_with_embedding;

        let schema = kafka_message_schema_with_embedding(384);
        let converter = RecordBatchConverter::with_schema(schema);

        let records: Vec<_> = (0..10)
            .map(|i| make_test_record_with_embedding(i, 384))
            .collect();

        let batch = converter.convert(&records).unwrap();

        assert_eq!(batch.num_rows(), 10);
        assert_eq!(batch.num_columns(), 9); // 8 base + embedding

        // Verify embedding column exists and has correct type
        let embedding_col = batch.column_by_name("_embedding").unwrap();
        let embedding_array = embedding_col
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .expect("Expected FixedSizeListArray");

        assert_eq!(embedding_array.len(), 10);
        assert_eq!(embedding_array.value_length(), 384);
    }

    #[test]
    fn test_convert_with_null_embeddings() {
        use crate::schema::kafka_message_schema_with_embedding;

        let schema = kafka_message_schema_with_embedding(384);
        let converter = RecordBatchConverter::with_schema(schema);

        // Mix of records with and without embeddings
        let mut records: Vec<_> = (0..5).map(make_test_record).collect();
        records.extend((5..10).map(|i| make_test_record_with_embedding(i, 384)));

        let batch = converter.convert(&records).unwrap();

        let embedding_col = batch.column_by_name("_embedding").unwrap();
        let embedding_array = embedding_col
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .expect("Expected FixedSizeListArray");

        // First 5 should be null, last 5 should have values
        for i in 0..5 {
            assert!(embedding_array.is_null(i), "Row {} should be null", i);
        }
        for i in 5..10 {
            assert!(!embedding_array.is_null(i), "Row {} should not be null", i);
        }
    }

    #[test]
    fn test_embedding_dimension_mismatch() {
        use crate::schema::kafka_message_schema_with_embedding;

        let schema = kafka_message_schema_with_embedding(384);
        let converter = RecordBatchConverter::with_schema(schema);

        // Create record with wrong embedding size
        let mut record = make_test_record(0);
        record.embedding = Some(vec![0.0; 100]); // Wrong size!

        let result = converter.convert(&[record]);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("dimension mismatch"));
    }

    #[test]
    fn test_convert_with_json_basic() {
        let converter = RecordBatchConverter::new();
        let records = vec![
            KafkaRecord {
                topic: "test".to_string(),
                partition: 0,
                offset: 0,
                timestamp_ms: 1000,
                timestamp_type: 0,
                key: None,
                value: Some(br#"{"name":"Alice","age":30,"score":9.5}"#.to_vec()),
                headers: vec![],
                embedding: None,
            },
            KafkaRecord {
                topic: "test".to_string(),
                partition: 0,
                offset: 1,
                timestamp_ms: 1001,
                timestamp_type: 0,
                key: None,
                value: Some(br#"{"name":"Bob","age":25,"score":8.0}"#.to_vec()),
                headers: vec![],
                embedding: None,
            },
        ];

        let values: Vec<&[u8]> = records.iter().filter_map(|r| r.value.as_deref()).collect();
        let json_schema = InferredJsonSchema::infer(&values, 64).unwrap();

        let batch = converter.convert_with_json(&records, &json_schema).unwrap();

        // 8 base + 3 JSON columns
        assert_eq!(batch.num_rows(), 2);
        assert!(batch.num_columns() > 8);

        // Verify JSON columns exist
        assert!(batch.column_by_name("name").is_some());
        assert!(batch.column_by_name("age").is_some());
        assert!(batch.column_by_name("score").is_some());

        // Verify values
        let name_col = batch.column_by_name("name").unwrap()
            .as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(name_col.value(0), "Alice");
        assert_eq!(name_col.value(1), "Bob");

        let age_col = batch.column_by_name("age").unwrap()
            .as_any().downcast_ref::<Int64Array>().unwrap();
        assert_eq!(age_col.value(0), 30);
        assert_eq!(age_col.value(1), 25);
    }

    #[test]
    fn test_convert_with_json_null_values() {
        let converter = RecordBatchConverter::new();
        let records = vec![
            KafkaRecord {
                topic: "test".to_string(),
                partition: 0,
                offset: 0,
                timestamp_ms: 1000,
                timestamp_type: 0,
                key: None,
                value: Some(br#"{"name":"Alice"}"#.to_vec()), // missing "age"
                headers: vec![],
                embedding: None,
            },
            KafkaRecord {
                topic: "test".to_string(),
                partition: 0,
                offset: 1,
                timestamp_ms: 1001,
                timestamp_type: 0,
                key: None,
                value: Some(b"not json at all".to_vec()), // not JSON
                headers: vec![],
                embedding: None,
            },
        ];

        let json_values = vec![br#"{"name":"Alice","age":30}"#.as_ref()];
        let json_schema = InferredJsonSchema::infer(&json_values, 64).unwrap();

        let batch = converter.convert_with_json(&records, &json_schema).unwrap();
        assert_eq!(batch.num_rows(), 2);

        let name_col = batch.column_by_name("name").unwrap()
            .as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(name_col.value(0), "Alice");
        assert!(name_col.is_null(1)); // not JSON → null

        let age_col = batch.column_by_name("age").unwrap()
            .as_any().downcast_ref::<Int64Array>().unwrap();
        assert!(age_col.is_null(0)); // missing field → null
        assert!(age_col.is_null(1)); // not JSON → null
    }

    /// A record without a value (a tombstone) is NULL, one with an empty
    /// value is not, in the batch and in the Parquet file written from it;
    /// neither has a projected column.
    #[test]
    fn a_tombstone_is_null_and_an_empty_value_is_empty() {
        use crate::projection::{ColumnSpec, ColumnType};
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

        let record = |offset: i64, value: Option<&[u8]>| KafkaRecord { value: value.map(<[u8]>::to_vec), ..make_test_record(offset) };
        let records = [record(0, Some(br#"{"n":7}"#)), record(1, None), record(2, Some(b""))];
        let columns = [ColumnSpec::new("n", ColumnType::Int64, &["/n"])];
        let batch = RecordBatchConverter::new().convert_with_columns(&records, &columns).unwrap();
        assert!(batch.schema().field_with_name("_value").unwrap().is_nullable());

        let check = |batch: &RecordBatch| {
            let values = batch.column_by_name("_value").unwrap().as_any().downcast_ref::<BinaryArray>().unwrap();
            assert_eq!(
                (0..3).map(|i| values.is_valid(i).then(|| values.value(i))).collect::<Vec<_>>(),
                [Some(br#"{"n":7}"#.as_slice()), None, Some(b"".as_slice())]
            );
            let n = batch.column_by_name("n").unwrap().as_any().downcast_ref::<Int64Array>().unwrap();
            assert_eq!((0..3).map(|i| n.is_valid(i).then(|| n.value(i))).collect::<Vec<_>>(), [Some(7), None, None]);
        };
        check(&batch);

        let writer = crate::writer::ParquetSegmentWriter::new((*batch.schema()).clone(), crate::config::ColumnarConfig::default());
        let (bytes, _) = writer.write_to_bytes(&[batch]).unwrap();
        let mut reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap().build().unwrap();
        let read = reader.next().unwrap().unwrap();
        assert!(read.schema().field_with_name("_value").unwrap().is_nullable());
        check(&read);
    }

    #[test]
    fn test_embedding_values_preserved() {
        use crate::schema::kafka_message_schema_with_embedding;

        let schema = kafka_message_schema_with_embedding(4); // Small dims for easy testing
        let converter = RecordBatchConverter::with_schema(schema);

        let mut record = make_test_record(0);
        record.embedding = Some(vec![1.0, 2.0, 3.0, 4.0]);

        let batch = converter.convert(&[record]).unwrap();

        let embedding_col = batch.column_by_name("_embedding").unwrap();
        let embedding_array = embedding_col
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .expect("Expected FixedSizeListArray");

        // Get the inner values
        let values = embedding_array.value(0);
        let float_array = values.as_any().downcast_ref::<Float32Array>().unwrap();

        assert_eq!(float_array.value(0), 1.0);
        assert_eq!(float_array.value(1), 2.0);
        assert_eq!(float_array.value(2), 3.0);
        assert_eq!(float_array.value(3), 4.0);
    }
}
