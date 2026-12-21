//! Tests for the Kafka protocol implementation.

use bytes::{Buf, Bytes, BytesMut, BufMut};
use chronik_protocol::{
    compression::{CompressionHandler, CompressionType, MessageBatch},
    records::{RecordBatch, RecordHeader, RecordAttributes, TimestampType},
    kafka_protocol::{ApiKey, ErrorCode, RequestHeader},
};

/// Test message batching without compression
#[test]
fn test_message_batch_no_compression() {
    let mut batch = MessageBatch::new(CompressionType::None);
    
    // Add messages
    for i in 0..5 {
        let msg = Bytes::from(format!("message-{}", i));
        assert!(batch.add(msg).unwrap());
    }
    
    assert_eq!(batch.len(), 5);
    assert!(!batch.is_empty());
    
    // Build batch
    let result = batch.build().unwrap();
    assert_eq!(result.len(), 45); // Sum of "message-0" through "message-4"
}

/// Test message batching with compression
#[test]
fn test_message_batch_with_compression() {
    let mut batch = MessageBatch::new(CompressionType::Gzip);
    
    // Add compressible messages
    for i in 0..20 {
        let msg = Bytes::from(format!("This is a repetitive message number {} with padding", i));
        assert!(batch.add(msg).unwrap());
    }
    
    let compressed = batch.build().unwrap();
    
    // Build uncompressed version for comparison
    let mut uncompressed_batch = MessageBatch::new(CompressionType::None);
    for i in 0..20 {
        let msg = Bytes::from(format!("This is a repetitive message number {} with padding", i));
        uncompressed_batch.add(msg).unwrap();
    }
    let uncompressed = uncompressed_batch.build().unwrap();
    
    // Compressed should be smaller
    assert!(compressed.len() < uncompressed.len());
}

/// Test compression handler
#[test]
fn test_compression_handler() {
    let data = b"This is test data that should be compressed. ".repeat(10);
    
    // Test gzip
    let compressed = CompressionHandler::compress(&data, CompressionType::Gzip).unwrap();
    assert!(compressed.len() < data.len());
    
    let decompressed = CompressionHandler::decompress(&compressed, CompressionType::Gzip).unwrap();
    assert_eq!(&decompressed[..], &data[..]);
    
    // Test no compression
    let uncompressed = CompressionHandler::compress(&data, CompressionType::None).unwrap();
    assert_eq!(&uncompressed[..], &data[..]);
}

/// Test record batch creation and encoding
#[test]
fn test_record_batch() {
    let mut batch = RecordBatch::new(100, 12345, 1);
    
    // Add records
    batch.add_record(
        Some(Bytes::from("key1")),
        Some(Bytes::from("value1")),
        vec![],
    );
    
    batch.add_record(
        Some(Bytes::from("key2")),
        Some(Bytes::from("value2")),
        vec![RecordHeader {
            key: "header-key".to_string(),
            value: Some(Bytes::from("header-value")),
        }],
    );
    
    // Add a tombstone (null value)
    batch.add_record(
        Some(Bytes::from("key3")),
        None,
        vec![],
    );
    
    assert_eq!(batch.records.len(), 3);
    assert_eq!(batch.last_offset_delta, 2);
    
    // Encode
    let encoded = batch.encode().unwrap();
    assert!(!encoded.is_empty());
    
    // Basic structure validation - encoded batch has complex format
    // First 4 bytes is batch length, then 8 bytes base_offset
    assert!(encoded.len() > 61); // Minimum batch header size
}

/// Test record attributes
#[test]
fn test_record_attributes() {
    // Test encoding
    let attrs = RecordAttributes {
        compression: CompressionType::Gzip,
        timestamp_type: TimestampType::LogAppendTime,
        is_transactional: true,
        is_control_batch: false,
    };
    
    let byte = attrs.to_byte();
    assert_eq!(byte & 0x07, 1); // Gzip = 1
    assert_ne!(byte & 0x08, 0); // LogAppendTime flag set
    assert_ne!(byte & 0x10, 0); // Transactional flag set
    assert_eq!(byte & 0x20, 0); // Control batch flag not set
    
    // Test decoding
    let decoded = RecordAttributes::from_byte(byte);
    assert_eq!(decoded.compression.id(), CompressionType::Gzip.id());
    assert_eq!(decoded.timestamp_type, TimestampType::LogAppendTime);
    assert!(decoded.is_transactional);
    assert!(!decoded.is_control_batch);
}

/// Test request header encoding/decoding
#[test]
fn test_request_header() {
    let mut buf = BytesMut::new();
    
    let header = RequestHeader {
        api_key: ApiKey::Metadata,
        api_version: 12,
        correlation_id: 999,
        client_id: Some("my-client".to_string()),
    };
    
    // Encode with flexible version
    header.encode(&mut buf, true);
    
    // Decode
    let mut data = buf.freeze();
    let decoded = RequestHeader::decode(&mut data, true).unwrap();
    
    assert_eq!(decoded.api_key as i16, ApiKey::Metadata as i16);
    assert_eq!(decoded.api_version, 12);
    assert_eq!(decoded.correlation_id, 999);
    assert_eq!(decoded.client_id, Some("my-client".to_string()));
}

/// Test error codes
#[test]
fn test_error_codes() {
    assert_eq!(ErrorCode::None.code(), 0);
    assert_eq!(ErrorCode::UnknownTopicOrPartition.code(), 3);
    assert_eq!(ErrorCode::UnsupportedVersion.code(), 35);
    assert_eq!(ErrorCode::TopicAlreadyExists.code(), 36);
}

/// Test API key mapping
#[test]
fn test_api_key_mapping() {
    assert_eq!(ApiKey::from_i16(0), Some(ApiKey::Produce));
    assert_eq!(ApiKey::from_i16(1), Some(ApiKey::Fetch));
    assert_eq!(ApiKey::from_i16(3), Some(ApiKey::Metadata));
    assert_eq!(ApiKey::from_i16(18), Some(ApiKey::ApiVersions));
    assert_eq!(ApiKey::from_i16(999), None); // Invalid
}

/// Test DescribeConfigs request/response
#[tokio::test]
async fn test_describe_configs() {
    use chronik_protocol::handler::ProtocolHandler;
    use chronik_common::metadata::{InMemoryMetadataStore, MetadataStore, TopicConfig};
    use bytes::BytesMut;

    // DescribeConfigs reports a topic's actual config, so the topic must exist
    // (an unknown topic is UNKNOWN_TOPIC_OR_PARTITION).
    let store = std::sync::Arc::new(InMemoryMetadataStore::new());
    store.create_topic("test-topic", TopicConfig::default()).await.unwrap();
    let handler = ProtocolHandler::with_metadata_store(store);

    // Build a DescribeConfigs request (v0)
    let mut request_buf = BytesMut::new();
    
    // Request header
    request_buf.put_i16(32); // ApiKey::DescribeConfigs
    request_buf.put_i16(0);  // Version 0
    request_buf.put_i32(999); // Correlation ID
    request_buf.put_i16(11); // Client ID length (corrected from 10 to 11)
    request_buf.put_slice(b"test-client"); // 11 bytes
    
    // Request body
    request_buf.put_i32(1); // 1 resource
    request_buf.put_i8(2);  // Resource type: TOPIC
    request_buf.put_i16(10); // Resource name length
    request_buf.put_slice(b"test-topic");
    // No configuration keys in v0
    
    // Add length prefix
    let mut final_buf = BytesMut::new();
    final_buf.put_i32(request_buf.len() as i32);
    final_buf.extend_from_slice(&request_buf);
    
    // Handle request - skip the length prefix (first 4 bytes)
    let response = handler.handle_request(&final_buf[4..]).await.unwrap();
    
    // Verify response
    assert_eq!(response.header.correlation_id, 999);
    assert!(!response.body.is_empty());
    
    // Parse response body. The correlation_id lives in the wire header (asserted
    // above), NOT in the body — the DescribeConfigs v0 body starts with throttle_time.
    let mut body = response.body.clone();

    // Throttle time
    let throttle_time = body.get_i32();
    assert_eq!(throttle_time, 0);
    
    // Results array
    let result_count = body.get_i32();
    assert_eq!(result_count, 1);
    
    // First result
    let error_code = body.get_i16();
    assert_eq!(error_code, 0); // No error
    
    // Error message (null)
    let msg_len = body.get_i16();
    assert_eq!(msg_len, -1);
    
    // Resource type
    let resource_type = body.get_i8();
    assert_eq!(resource_type, 2); // TOPIC
    
    // Resource name
    let name_len = body.get_i16() as usize;
    assert_eq!(name_len, 10);
    let mut name_bytes = vec![0u8; name_len];
    body.copy_to_slice(&mut name_bytes);
    assert_eq!(&name_bytes, b"test-topic");
    
    // Configs array
    let config_count = body.get_i32();
    assert!(config_count > 0); // Should have some configs
    
    // Check first config
    let config_name_len = body.get_i16() as usize;
    assert!(config_name_len > 0);
    let mut config_name = vec![0u8; config_name_len];
    body.copy_to_slice(&mut config_name);
    let config_name_str = String::from_utf8(config_name).unwrap();
    
    // Should be one of our default configs
    assert!(["retention.ms", "segment.ms", "segment.bytes", "min.insync.replicas", 
             "compression.type", "cleanup.policy", "max.message.bytes"]
        .contains(&config_name_str.as_str()));
}
