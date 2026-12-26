// DescribeLogDirs API types for Kafka protocol
// API key 35, version 0-4

use bytes::{BufMut, BytesMut};
use chronik_common::Result;
use crate::kafka_protocol::ProtocolUtils;
use serde::{Deserialize, Serialize};

// DescribeLogDirs Request Types

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DescribeLogDirsRequest {
    pub topics: Option<Vec<DescribeLogDirsTopic>>,  // null = all topics
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DescribeLogDirsTopic {
    pub topic: String,
    pub partitions: Vec<i32>,
}

// DescribeLogDirs Response Types

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DescribeLogDirsResponse {
    pub throttle_time_ms: i32,
    pub error_code: i16,  // v4+
    pub results: Vec<DescribeLogDirsResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DescribeLogDirsResult {
    pub error_code: i16,
    pub log_dir: String,
    pub topics: Vec<DescribeLogDirsTopicResult>,
    pub total_bytes: i64,  // v4+ - total size of the log directory
    pub usable_bytes: i64,  // v4+ - usable bytes in the log directory
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DescribeLogDirsTopicResult {
    pub topic: String,
    pub partitions: Vec<DescribeLogDirsPartitionResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DescribeLogDirsPartitionResult {
    pub partition: i32,
    pub size: i64,
    pub offset_lag: i64,
    pub is_future_key: bool,
}

// Decoder implementations

impl DescribeLogDirsRequest {
    pub fn decode(decoder: &mut crate::parser::Decoder, version: i16) -> Result<Self> {
        // Topics array (nullable)
        let topics = if version >= 2 {
            // Compact array in v2+
            let topic_count = decoder.read_unsigned_varint()?;
            if topic_count == 0 {
                None
            } else {
                let mut topics = Vec::with_capacity((topic_count - 1) as usize);
                for _ in 0..(topic_count - 1) {
                    let topic = decoder.read_compact_string()?.unwrap_or_default();

                    let partition_count = decoder.read_unsigned_varint()?;
                    let mut partitions = Vec::with_capacity((partition_count - 1) as usize);
                    for _ in 0..(partition_count - 1) {
                        partitions.push(decoder.read_i32()?);
                    }

                    topics.push(DescribeLogDirsTopic { topic, partitions });

                    // Tagged fields
                    let _tag_count = decoder.read_unsigned_varint()?;
                }
                Some(topics)
            }
        } else {
            // Regular array in v0-1
            let topic_count = decoder.read_i32()?;
            if topic_count < 0 {
                None
            } else {
                let mut topics = Vec::with_capacity(topic_count as usize);
                for _ in 0..topic_count {
                    let topic = decoder.read_string()?.unwrap_or_default();

                    let partition_count = decoder.read_i32()?;
                    let mut partitions = Vec::with_capacity(partition_count as usize);
                    for _ in 0..partition_count {
                        partitions.push(decoder.read_i32()?);
                    }

                    topics.push(DescribeLogDirsTopic { topic, partitions });
                }
                Some(topics)
            }
        };

        // Tagged fields in v2+
        if version >= 2 {
            let _tag_count = decoder.read_unsigned_varint()?;
        }

        Ok(DescribeLogDirsRequest { topics })
    }
}

// Encoder implementations

impl DescribeLogDirsResponse {
    /// Encodes the response as Kafka's DescribeLogDirsResponse schema lays it
    /// out: `error_code` from v3, `total_bytes`/`usable_bytes` from v4, compact
    /// arrays and strings plus tagged fields from v2, and `is_future_key` at
    /// every version (it was written from v1 only, and the Java client read v0
    /// answers one byte short: "Buffer underflow", so `kafka-log-dirs.sh` died).
    pub fn encode_to_bytes(&self, version: i16) -> Result<BytesMut> {
        let flexible = version >= 2;
        let mut buffer = BytesMut::new();
        let put_len = |buffer: &mut BytesMut, len: usize| {
            if flexible {
                ProtocolUtils::write_compact_array_len(buffer, len);
            } else {
                buffer.put_i32(len as i32);
            }
        };
        let put_str = |buffer: &mut BytesMut, s: &str| {
            if flexible {
                ProtocolUtils::write_compact_string(buffer, Some(s));
            } else {
                buffer.put_i16(s.len() as i16);
                buffer.put_slice(s.as_bytes());
            }
        };

        buffer.put_i32(self.throttle_time_ms);
        if version >= 3 {
            buffer.put_i16(self.error_code);
        }
        put_len(&mut buffer, self.results.len());
        for result in &self.results {
            buffer.put_i16(result.error_code);
            put_str(&mut buffer, &result.log_dir);
            put_len(&mut buffer, result.topics.len());
            for topic in &result.topics {
                put_str(&mut buffer, &topic.topic);
                put_len(&mut buffer, topic.partitions.len());
                for partition in &topic.partitions {
                    buffer.put_i32(partition.partition);
                    buffer.put_i64(partition.size);
                    buffer.put_i64(partition.offset_lag);
                    buffer.put_i8(partition.is_future_key as i8);
                    if flexible {
                        buffer.put_u8(0); // tagged fields
                    }
                }
                if flexible {
                    buffer.put_u8(0);
                }
            }
            if version >= 4 {
                buffer.put_i64(result.total_bytes);
                buffer.put_i64(result.usable_bytes);
            }
            if flexible {
                buffer.put_u8(0);
            }
        }
        if flexible {
            buffer.put_u8(0);
        }
        Ok(buffer)
    }
}

// Error codes specific to DescribeLogDirs
pub mod error_codes {
    pub const NONE: i16 = 0;
    pub const UNKNOWN_TOPIC_OR_PARTITION: i16 = 3;
    pub const KAFKA_STORAGE_ERROR: i16 = 56;
    pub const LOG_DIR_NOT_FOUND: i16 = 57;
    pub const NOT_CONTROLLER: i16 = 41;
    pub const UNKNOWN_SERVER_ERROR: i16 = -1;
}
#[cfg(test)]
mod tests {
    use super::*;
    use kafka_protocol::protocol::Decodable;

    /// A request Kafka's schema encodes decodes at every advertised version:
    /// all topics, and a list of topics and partitions.
    #[test]
    fn request_decodes_at_every_version() {
        use kafka_protocol::messages::describe_log_dirs_request::DescribableLogDirTopic;
        use kafka_protocol::protocol::{Encodable, StrBytes};
        for version in 0..=4 {
            for topics in [
                None,
                Some(vec![
                    DescribableLogDirTopic::default()
                        .with_topic(kafka_protocol::messages::TopicName(StrBytes::from_static_str("orders")))
                        .with_partitions(vec![0, 2]),
                    DescribableLogDirTopic::default()
                        .with_topic(kafka_protocol::messages::TopicName(StrBytes::from_static_str("logs")))
                        .with_partitions(vec![]),
                ]),
            ] {
                let all = topics.is_none();
                let mut buf = bytes::BytesMut::new();
                kafka_protocol::messages::DescribeLogDirsRequest::default()
                    .with_topics(topics)
                    .encode(&mut buf, version)
                    .unwrap();
                let mut bytes = buf.freeze();
                let mut decoder = crate::parser::Decoder::new(&mut bytes);
                let decoded = DescribeLogDirsRequest::decode(&mut decoder, version).unwrap();
                assert_eq!(decoder.remaining(), 0, "v{version}: bytes left over");
                match decoded.topics {
                    None => assert!(all, "v{version}"),
                    Some(t) => {
                        assert!(!all, "v{version}");
                        assert_eq!(t.len(), 2);
                        assert_eq!((t[0].topic.as_str(), t[0].partitions.clone()), ("orders", vec![0, 2]), "v{version}");
                        assert_eq!((t[1].topic.as_str(), t[1].partitions.len()), ("logs", 0), "v{version}");
                    }
                }
            }
        }
    }

    /// Every version decodes with Kafka's own schema, to the last byte.
    #[test]
    fn response_matches_the_kafka_schema_at_every_version() {
        let response = DescribeLogDirsResponse {
            throttle_time_ms: 3,
            error_code: 0,
            results: vec![DescribeLogDirsResult {
                error_code: 0,
                log_dir: "/data".into(),
                topics: (0..200)
                    .map(|t| DescribeLogDirsTopicResult {
                        topic: format!("topic-{t}"),
                        partitions: vec![DescribeLogDirsPartitionResult {
                            partition: 1,
                            size: 4096,
                            offset_lag: 0,
                            is_future_key: false,
                        }],
                    })
                    .collect(),
                total_bytes: 1 << 40,
                usable_bytes: 1 << 39,
            }],
        };
        for version in 0..=4 {
            let mut bytes = response.encode_to_bytes(version).unwrap().freeze();
            let decoded = kafka_protocol::messages::DescribeLogDirsResponse::decode(&mut bytes, version)
                .unwrap_or_else(|e| panic!("v{version}: {e}"));
            assert!(bytes.is_empty(), "v{version}: {} bytes left over", bytes.len());
            assert_eq!(decoded.throttle_time_ms, 3);
            let dir = &decoded.results[0];
            assert_eq!(dir.log_dir.as_str(), "/data", "v{version}");
            assert_eq!(dir.topics.len(), 200, "v{version}");
            assert_eq!(dir.topics[199].name.0.as_str(), "topic-199", "v{version}");
            assert_eq!(dir.topics[0].partitions[0].partition_size, 4096, "v{version}");
            if version >= 4 {
                assert_eq!(dir.total_bytes, 1 << 40);
            }
        }
    }
}
