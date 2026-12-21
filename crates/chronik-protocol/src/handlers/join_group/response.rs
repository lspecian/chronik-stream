//! JoinGroup response encoding.
//!
//! Kafka's JoinGroupResponse schema: `throttle_time_ms` from v2,
//! `error_code`, `generation_id`, `protocol_type` from v7, `protocol_name`,
//! `leader`, `skip_assignment` from v9, `member_id`, then the members
//! (`member_id`, `group_instance_id` from v5, `metadata`); compact strings,
//! arrays and tagged fields from v6. Up to v2.23.5 the compact encoding began
//! at v9, so v6-v8 answers were unreadable (a client asking v6-v8, such as a
//! Java client of Kafka 2.4-2.8, could not join a group).

use bytes::BytesMut;
use chronik_common::Result;
use crate::parser::Encoder;
use crate::join_group_types::{JoinGroupResponse, JoinGroupResponseMember};

/// JoinGroup response encoder
pub struct JoinGroupResponseEncoder;

impl JoinGroupResponseEncoder {
    /// Encode `response` at `version`.
    pub fn encode(buf: &mut BytesMut, response: &JoinGroupResponse, version: i16) -> Result<()> {
        let flexible = version >= 6;
        let mut encoder = Encoder::new(buf);
        let mut string = |encoder: &mut Encoder, value: Option<&str>| {
            if flexible {
                encoder.write_compact_string(value);
            } else {
                encoder.write_string(value);
            }
        };

        if version >= 2 {
            encoder.write_i32(response.throttle_time_ms);
        }
        encoder.write_i16(response.error_code);
        encoder.write_i32(response.generation_id);
        // Both are written as "" when unset: protocol_name is not nullable
        // before v7, and clients treat "" and null alike.
        if version >= 7 {
            string(&mut encoder, Some(response.protocol_type.as_deref().unwrap_or("")));
        }
        string(&mut encoder, Some(response.protocol_name.as_deref().unwrap_or("")));
        string(&mut encoder, Some(&response.leader));
        if version >= 9 {
            encoder.write_bool(false); // skip_assignment
        }
        string(&mut encoder, Some(&response.member_id));
        if flexible {
            encoder.write_compact_array_len(response.members.len());
        } else {
            encoder.write_i32(response.members.len() as i32);
        }
        for member in &response.members {
            Self::encode_member(&mut encoder, member, version, flexible);
        }
        if flexible {
            encoder.write_tagged_fields();
        }
        Ok(())
    }

    fn encode_member(encoder: &mut Encoder, member: &JoinGroupResponseMember, version: i16, flexible: bool) {
        if flexible {
            encoder.write_compact_string(Some(&member.member_id));
            if version >= 5 {
                encoder.write_compact_string(member.group_instance_id.as_deref());
            }
            encoder.write_compact_bytes(Some(&member.metadata));
            encoder.write_tagged_fields();
        } else {
            encoder.write_string(Some(&member.member_id));
            if version >= 5 {
                encoder.write_string(member.group_instance_id.as_deref());
            }
            encoder.write_bytes(Some(&member.metadata));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use kafka_protocol::protocol::Decodable;

    /// Every version decodes with Kafka's own schema, to the last byte, with
    /// the members and their fields where the version has them.
    #[test]
    fn response_matches_the_kafka_schema_at_every_version() {
        let response = JoinGroupResponse {
            throttle_time_ms: 7,
            error_code: 0,
            generation_id: 3,
            protocol_type: Some("consumer".to_string()),
            protocol_name: Some("range".to_string()),
            leader: "member-1".to_string(),
            member_id: "member-1".to_string(),
            members: vec![
                JoinGroupResponseMember {
                    member_id: "member-1".to_string(),
                    group_instance_id: Some("instance-1".to_string()),
                    metadata: Bytes::from_static(&[0, 1, 2, 3]),
                },
                JoinGroupResponseMember {
                    member_id: "member-2".to_string(),
                    group_instance_id: None,
                    metadata: Bytes::from_static(&[9]),
                },
            ],
        };
        for version in 0..=9 {
            let mut buf = BytesMut::new();
            JoinGroupResponseEncoder::encode(&mut buf, &response, version).unwrap();
            let mut bytes = buf.freeze();
            let decoded = kafka_protocol::messages::JoinGroupResponse::decode(&mut bytes, version)
                .unwrap_or_else(|e| panic!("v{version}: {e:#}"));
            assert!(bytes.is_empty(), "v{version}: {} bytes left over", bytes.len());
            assert_eq!(decoded.generation_id, 3, "v{version}");
            assert_eq!(decoded.protocol_name.as_ref().map(|s| s.as_str()), Some("range"), "v{version}");
            assert_eq!(decoded.leader.as_str(), "member-1", "v{version}");
            assert_eq!(decoded.members.len(), 2, "v{version}");
            assert_eq!(decoded.members[1].member_id.as_str(), "member-2", "v{version}");
            assert_eq!(decoded.members[0].metadata.as_ref(), &[0, 1, 2, 3], "v{version}");
            if version >= 5 {
                assert_eq!(decoded.members[0].group_instance_id.as_ref().map(|s| s.as_str()), Some("instance-1"));
            }
            if version >= 7 {
                assert_eq!(decoded.protocol_type.as_ref().map(|s| s.as_str()), Some("consumer"));
            }
        }
    }

    /// A refusal (no protocol chosen) is readable at every version too.
    #[test]
    fn a_refusal_without_a_protocol_matches_the_schema() {
        let response = JoinGroupResponse {
            throttle_time_ms: 0,
            error_code: 16, // NOT_COORDINATOR
            generation_id: -1,
            protocol_type: None,
            protocol_name: None,
            leader: String::new(),
            member_id: String::new(),
            members: vec![],
        };
        for version in 0..=9 {
            let mut buf = BytesMut::new();
            JoinGroupResponseEncoder::encode(&mut buf, &response, version).unwrap();
            let mut bytes = buf.freeze();
            let decoded = kafka_protocol::messages::JoinGroupResponse::decode(&mut bytes, version)
                .unwrap_or_else(|e| panic!("v{version}: {e:#}"));
            assert!(bytes.is_empty(), "v{version}: {} bytes left over", bytes.len());
            assert_eq!(decoded.error_code, 16, "v{version}");
        }
    }
}
