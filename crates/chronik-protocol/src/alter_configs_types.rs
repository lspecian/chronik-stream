//! AlterConfigs API types

use serde::{Deserialize, Serialize};
use crate::parser::{Decoder, Encoder, KafkaDecodable, KafkaEncodable};
use chronik_common::{Result, Error};

/// AlterConfigs is flexible (compact strings and arrays, tagged fields) from v2.
fn flexible(version: i16) -> bool {
    version >= 2
}

fn read_str(decoder: &mut Decoder, version: i16) -> Result<Option<String>> {
    if flexible(version) { decoder.read_compact_string() } else { decoder.read_string() }
}

fn read_len(decoder: &mut Decoder, version: i16, what: &str) -> Result<usize> {
    let len = if flexible(version) {
        decoder.read_unsigned_varint()? as i64 - 1
    } else {
        decoder.read_i32()? as i64
    };
    if len < 0 {
        return Err(Error::Protocol(format!("Invalid {what} count")));
    }
    Ok(len as usize)
}

fn write_str(encoder: &mut Encoder, version: i16, value: Option<&str>) {
    if flexible(version) { encoder.write_compact_string(value) } else { encoder.write_string(value) }
}

fn write_len(encoder: &mut Encoder, version: i16, len: usize) {
    if flexible(version) { encoder.write_compact_array_len(len) } else { encoder.write_i32(len as i32) }
}

fn end_struct(encoder: &mut Encoder, version: i16) {
    if flexible(version) {
        encoder.write_tagged_fields();
    }
}

/// Configuration entry to alter
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlterConfigsResource {
    /// Resource type (2 = Topic, 4 = Broker)
    pub resource_type: i8,
    /// Resource name
    pub resource_name: String,
    /// Configurations to alter
    pub configs: Vec<AlterableConfig>,
}

impl KafkaDecodable for AlterConfigsResource {
    fn decode(decoder: &mut Decoder, version: i16) -> Result<Self> {
        let resource_type = decoder.read_i8()?;
        let resource_name = read_str(decoder, version)?
            .ok_or_else(|| Error::Protocol("Resource name cannot be null".into()))?;

        let config_count = read_len(decoder, version, "config")?;
        let mut configs = Vec::with_capacity(config_count.min(1024));
        for _ in 0..config_count {
            configs.push(AlterableConfig::decode(decoder, version)?);
        }
        if flexible(version) {
            decoder.skip_tagged_fields()?;
        }

        Ok(AlterConfigsResource {
            resource_type,
            resource_name,
            configs,
        })
    }
}

impl KafkaEncodable for AlterConfigsResource {
    fn encode(&self, encoder: &mut Encoder, version: i16) -> Result<()> {
        encoder.write_i8(self.resource_type);
        write_str(encoder, version, Some(&self.resource_name));
        write_len(encoder, version, self.configs.len());
        for config in &self.configs {
            config.encode(encoder, version)?;
        }
        end_struct(encoder, version);
        Ok(())
    }
}

/// Configuration to alter
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlterableConfig {
    /// Configuration key
    pub name: String,
    /// Configuration value
    pub value: Option<String>,
}

impl KafkaDecodable for AlterableConfig {
    fn decode(decoder: &mut Decoder, version: i16) -> Result<Self> {
        let name = read_str(decoder, version)?
            .ok_or_else(|| Error::Protocol("Config name cannot be null".into()))?;
        let value = read_str(decoder, version)?;
        if flexible(version) {
            decoder.skip_tagged_fields()?;
        }

        Ok(AlterableConfig {
            name,
            value,
        })
    }
}

impl KafkaEncodable for AlterableConfig {
    fn encode(&self, encoder: &mut Encoder, version: i16) -> Result<()> {
        write_str(encoder, version, Some(&self.name));
        write_str(encoder, version, self.value.as_deref());
        end_struct(encoder, version);
        Ok(())
    }
}

/// AlterConfigs request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlterConfigsRequest {
    /// Resources to alter configurations for
    pub resources: Vec<AlterConfigsResource>,
    /// Whether to validate only without altering
    pub validate_only: bool,
}

impl KafkaDecodable for AlterConfigsRequest {
    fn decode(decoder: &mut Decoder, version: i16) -> Result<Self> {
        let resource_count = read_len(decoder, version, "resource")?;
        let mut resources = Vec::with_capacity(resource_count.min(1024));
        for _ in 0..resource_count {
            resources.push(AlterConfigsResource::decode(decoder, version)?);
        }

        let validate_only = decoder.read_i8()? != 0;
        if flexible(version) {
            decoder.skip_tagged_fields()?;
        }

        Ok(AlterConfigsRequest {
            resources,
            validate_only,
        })
    }
}

impl KafkaEncodable for AlterConfigsRequest {
    fn encode(&self, encoder: &mut Encoder, version: i16) -> Result<()> {
        write_len(encoder, version, self.resources.len());
        for resource in &self.resources {
            resource.encode(encoder, version)?;
        }
        encoder.write_i8(if self.validate_only { 1 } else { 0 });
        end_struct(encoder, version);
        Ok(())
    }
}

/// AlterConfigs response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlterConfigsResponse {
    /// Throttle time in milliseconds
    pub throttle_time_ms: i32,
    /// Results for each resource
    pub resources: Vec<AlterConfigsResourceResponse>,
}

impl KafkaEncodable for AlterConfigsResponse {
    fn encode(&self, encoder: &mut Encoder, version: i16) -> Result<()> {
        encoder.write_i32(self.throttle_time_ms);
        write_len(encoder, version, self.resources.len());
        for resource in &self.resources {
            resource.encode(encoder, version)?;
        }
        end_struct(encoder, version);
        Ok(())
    }
}

/// Response for a single resource
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlterConfigsResourceResponse {
    /// Error code
    pub error_code: i16,
    /// Error message
    pub error_message: Option<String>,
    /// Resource type
    pub resource_type: i8,
    /// Resource name
    pub resource_name: String,
}

impl KafkaEncodable for AlterConfigsResourceResponse {
    fn encode(&self, encoder: &mut Encoder, version: i16) -> Result<()> {
        encoder.write_i16(self.error_code);
        write_str(encoder, version, self.error_message.as_deref());
        encoder.write_i8(self.resource_type);
        write_str(encoder, version, Some(&self.resource_name));
        end_struct(encoder, version);
        Ok(())
    }
}

/// Error codes for AlterConfigs
pub mod error_codes {
    pub const NONE: i16 = 0;
    pub const INVALID_REQUEST: i16 = 42;
    pub const INVALID_CONFIG: i16 = 40;
    pub const CONFIG_NOT_FOUND: i16 = 76;
    pub const CLUSTER_AUTHORIZATION_FAILED: i16 = 31;
    pub const TOPIC_AUTHORIZATION_FAILED: i16 = 29;
    pub const UNKNOWN_TOPIC_OR_PARTITION: i16 = 3;
}
#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use kafka_protocol::protocol::{Decodable, Encodable, StrBytes};

    /// A request Kafka's own client encodes decodes here, and the answer
    /// decodes with Kafka's schema, at every version (v2 is flexible).
    #[test]
    fn request_and_response_match_the_kafka_schema_at_every_version() {
        use kafka_protocol::messages::alter_configs_request::{AlterConfigsResource as KResource, AlterableConfig as KConfig};
        for version in 0..=2 {
            let request = kafka_protocol::messages::AlterConfigsRequest::default()
                .with_validate_only(true)
                .with_resources(vec![KResource::default()
                    .with_resource_type(2)
                    .with_resource_name(StrBytes::from_static_str("orders"))
                    .with_configs(vec![KConfig::default()
                        .with_name(StrBytes::from_static_str("retention.ms"))
                        .with_value(Some(StrBytes::from_static_str("1000")))])]);
            let mut wire = BytesMut::new();
            request.encode(&mut wire, version).unwrap();
            let mut wire = wire.freeze();
            let mut decoder = Decoder::new(&mut wire);
            let ours = AlterConfigsRequest::decode(&mut decoder, version).unwrap_or_else(|e| panic!("v{version}: {e}"));
            assert!(wire.is_empty(), "v{version}: {} request bytes left over", wire.len());
            assert!(ours.validate_only);
            assert_eq!(ours.resources[0].resource_name, "orders", "v{version}");
            assert_eq!(ours.resources[0].configs[0].name, "retention.ms", "v{version}");
            assert_eq!(ours.resources[0].configs[0].value.as_deref(), Some("1000"), "v{version}");

            let response = AlterConfigsResponse {
                throttle_time_ms: 3,
                resources: vec![AlterConfigsResourceResponse {
                    error_code: error_codes::INVALID_CONFIG,
                    error_message: Some("bad value".into()),
                    resource_type: 2,
                    resource_name: "orders".into(),
                }],
            };
            let mut buf = BytesMut::new();
            response.encode(&mut Encoder::new(&mut buf), version).unwrap();
            let mut bytes = buf.freeze();
            let decoded = kafka_protocol::messages::AlterConfigsResponse::decode(&mut bytes, version)
                .unwrap_or_else(|e| panic!("v{version}: {e}"));
            assert!(bytes.is_empty(), "v{version}: {} response bytes left over", bytes.len());
            assert_eq!(decoded.throttle_time_ms, 3);
            assert_eq!(decoded.responses[0].error_code, error_codes::INVALID_CONFIG, "v{version}");
            assert_eq!(decoded.responses[0].resource_name.as_str(), "orders", "v{version}");
        }
    }
}
