//! Error responses for requests whose handler failed.
//!
//! When a handler returns an error, the client must still get an answer it can
//! decode, in the shape of the API it called, carrying the error where that
//! API carries errors: on every topic, partition, group or resource the
//! request named, and at the top level where the response has one. This is
//! Kafka's `AbstractRequest::getErrorResponse`.
//!
//! The answer is built with the message types `kafka-protocol` generates from
//! Kafka's own schemas, so each version's layout (flexible encoding, fields
//! added or removed) is the schema's, not hand-written. Up to v2.23.5 these
//! bodies were written by hand: most APIs got a bare 2-byte error code that no
//! client could decode (librdkafka "Read underflow", #192), and Produce,
//! Fetch, Metadata, CreateTopics and OffsetCommit got an empty *success* body
//! with the error code dropped.
//!
//! No answer at all (`None`, the caller closes the connection) when the
//! request cannot be decoded, for an API or version Chronik does not
//! advertise, and for an `acks=0` Produce, whose client reads no response
//! (Kafka closes the connection in each of these cases too).

use bytes::{Bytes, BytesMut};
use kafka_protocol::messages::*;
use kafka_protocol::protocol::{Decodable, Encodable, StrBytes};

/// The framed response (4-byte length, header, body) for `request` (the
/// request as read off the wire after its length: header, then body) failing
/// with `error_code`, or `None` if the connection should be closed instead.
pub fn build(request: &[u8], error_code: i16) -> Option<Vec<u8>> {
    if request.len() < 4 {
        return None;
    }
    let api_key = ApiKey::try_from(i16::from_be_bytes([request[0], request[1]])).ok()?;
    let version = i16::from_be_bytes([request[2], request[3]]);
    let advertised = chronik_protocol::parser::supported_api_versions();
    let range = advertised.get(&chronik_protocol::parser::ApiKey::from_i16(api_key as i16)?)?;
    if version < range.min || version > range.max {
        return None;
    }
    let mut bytes = Bytes::copy_from_slice(request);
    let header = RequestHeader::decode(&mut bytes, api_key.request_header_version(version)).ok()?;
    let request = RequestKind::decode(api_key, &mut bytes, version).ok()?;
    let response = error_response(request, version, error_code)?;

    let mut out = BytesMut::new();
    out.extend_from_slice(&[0, 0, 0, 0]);
    ResponseHeader::default()
        .with_correlation_id(header.correlation_id)
        .encode(&mut out, api_key.response_header_version(version))
        .ok()?;
    if let Err(e) = response.encode(&mut out, version) {
        tracing::error!(?api_key, version, "cannot encode the error response: {e}");
        return None;
    }
    let size = (out.len() - 4) as i32;
    out[0..4].copy_from_slice(&size.to_be_bytes());
    Some(out.to_vec())
}

fn s(text: &str) -> StrBytes {
    StrBytes::from_string(text.to_string())
}

/// The response for `request` failing with `e`, as Kafka builds it.
fn error_response(request: RequestKind, version: i16, e: i16) -> Option<ResponseKind> {
    use RequestKind as Q;
    use ResponseKind as R;
    Some(match request {
        Q::Produce(r) => {
            if r.acks == 0 {
                return None;
            }
            R::Produce(ProduceResponse::default().with_responses(
                r.topic_data
                    .iter()
                    .map(|t| {
                        produce_response::TopicProduceResponse::default().with_name(t.name.clone()).with_partition_responses(
                            t.partition_data
                                .iter()
                                .map(|p| {
                                    produce_response::PartitionProduceResponse::default()
                                        .with_index(p.index)
                                        .with_error_code(e)
                                        .with_base_offset(-1)
                                        .with_log_append_time_ms(-1)
                                        .with_log_start_offset(-1)
                                })
                                .collect(),
                        )
                    })
                    .collect(),
            ))
        }
        Q::Fetch(r) => {
            let mut resp = FetchResponse::default().with_responses(
                r.topics
                    .iter()
                    .map(|t| {
                        fetch_response::FetchableTopicResponse::default()
                            .with_topic(t.topic.clone())
                            .with_topic_id(t.topic_id)
                            .with_partitions(
                                t.partitions
                                    .iter()
                                    .map(|p| {
                                        fetch_response::PartitionData::default()
                                            .with_partition_index(p.partition)
                                            .with_error_code(e)
                                            .with_high_watermark(-1)
                                            .with_last_stable_offset(-1)
                                            .with_log_start_offset(-1)
                                            .with_records(Some(Bytes::new()))
                                    })
                                    .collect(),
                            )
                    })
                    .collect(),
            );
            if version >= 7 {
                resp.error_code = e;
                resp.session_id = 0;
            }
            R::Fetch(resp)
        }
        Q::ListOffsets(r) => R::ListOffsets(ListOffsetsResponse::default().with_topics(
            r.topics
                .iter()
                .map(|t| {
                    list_offsets_response::ListOffsetsTopicResponse::default().with_name(t.name.clone()).with_partitions(
                        t.partitions
                            .iter()
                            .map(|p| {
                                let mut part = list_offsets_response::ListOffsetsPartitionResponse::default()
                                    .with_partition_index(p.partition_index)
                                    .with_error_code(e);
                                if version >= 1 {
                                    part.timestamp = -1;
                                    part.offset = -1;
                                }
                                part
                            })
                            .collect(),
                    )
                })
                .collect(),
        )),
        Q::Metadata(r) => R::Metadata(MetadataResponse::default().with_topics(
            r.topics
                .unwrap_or_default()
                .iter()
                .map(|t| {
                    metadata_response::MetadataResponseTopic::default()
                        .with_error_code(e)
                        .with_name(t.name.clone())
                        .with_topic_id(t.topic_id)
                })
                .collect(),
        )),
        Q::OffsetCommit(r) => R::OffsetCommit(OffsetCommitResponse::default().with_topics(
            r.topics
                .iter()
                .map(|t| {
                    offset_commit_response::OffsetCommitResponseTopic::default().with_name(t.name.clone()).with_partitions(
                        t.partitions
                            .iter()
                            .map(|p| {
                                offset_commit_response::OffsetCommitResponsePartition::default()
                                    .with_partition_index(p.partition_index)
                                    .with_error_code(e)
                            })
                            .collect(),
                    )
                })
                .collect(),
        )),
        Q::OffsetFetch(r) => {
            if version >= 8 {
                R::OffsetFetch(OffsetFetchResponse::default().with_groups(
                    r.groups
                        .iter()
                        .map(|g| {
                            offset_fetch_response::OffsetFetchResponseGroup::default()
                                .with_group_id(g.group_id.clone())
                                .with_error_code(e)
                        })
                        .collect(),
                ))
            } else {
                let mut resp = OffsetFetchResponse::default().with_topics(
                    r.topics
                        .unwrap_or_default()
                        .iter()
                        .map(|t| {
                            offset_fetch_response::OffsetFetchResponseTopic::default().with_name(t.name.clone()).with_partitions(
                                t.partition_indexes
                                    .iter()
                                    .map(|p| {
                                        offset_fetch_response::OffsetFetchResponsePartition::default()
                                            .with_partition_index(*p)
                                            .with_committed_offset(-1)
                                            .with_metadata(Some(s("")))
                                            .with_error_code(e)
                                    })
                                    .collect(),
                            )
                        })
                        .collect(),
                );
                if version >= 2 {
                    resp.error_code = e;
                }
                R::OffsetFetch(resp)
            }
        }
        Q::FindCoordinator(r) => {
            if version >= 4 {
                R::FindCoordinator(FindCoordinatorResponse::default().with_coordinators(
                    r.coordinator_keys
                        .iter()
                        .map(|k| {
                            find_coordinator_response::Coordinator::default()
                                .with_key(k.clone())
                                .with_node_id(BrokerId(-1))
                                .with_host(s(""))
                                .with_port(-1)
                                .with_error_code(e)
                        })
                        .collect(),
                ))
            } else {
                R::FindCoordinator(
                    FindCoordinatorResponse::default()
                        .with_error_code(e)
                        .with_node_id(BrokerId(-1))
                        .with_host(s(""))
                        .with_port(-1),
                )
            }
        }
        Q::JoinGroup(_) => {
            let mut resp = JoinGroupResponse::default()
                .with_error_code(e)
                .with_generation_id(-1)
                .with_leader(s(""))
                .with_member_id(s(""));
            resp.protocol_name = if version >= 7 { None } else { Some(s("")) };
            R::JoinGroup(resp)
        }
        Q::SyncGroup(_) => R::SyncGroup(SyncGroupResponse::default().with_error_code(e)),
        Q::Heartbeat(_) => R::Heartbeat(HeartbeatResponse::default().with_error_code(e)),
        Q::LeaveGroup(r) => {
            let mut resp = LeaveGroupResponse::default().with_error_code(e);
            if version >= 3 {
                resp.members = r
                    .members
                    .iter()
                    .map(|m| {
                        leave_group_response::MemberResponse::default()
                            .with_member_id(m.member_id.clone())
                            .with_group_instance_id(m.group_instance_id.clone())
                            .with_error_code(e)
                    })
                    .collect();
            }
            R::LeaveGroup(resp)
        }
        Q::DescribeGroups(r) => R::DescribeGroups(DescribeGroupsResponse::default().with_groups(
            r.groups
                .iter()
                .map(|g| {
                    describe_groups_response::DescribedGroup::default()
                        .with_group_id(g.clone())
                        .with_error_code(e)
                })
                .collect(),
        )),
        Q::ListGroups(_) => R::ListGroups(ListGroupsResponse::default().with_error_code(e)),
        Q::SaslHandshake(_) => R::SaslHandshake(SaslHandshakeResponse::default().with_error_code(e)),
        Q::SaslAuthenticate(_) => {
            R::SaslAuthenticate(SaslAuthenticateResponse::default().with_error_code(e))
        }
        Q::ApiVersions(_) => R::ApiVersions(ApiVersionsResponse::default().with_error_code(e)),
        Q::CreateTopics(r) => R::CreateTopics(CreateTopicsResponse::default().with_topics(
            r.topics
                .iter()
                .map(|t| {
                    create_topics_response::CreatableTopicResult::default()
                        .with_name(t.name.clone())
                        .with_error_code(e)
                })
                .collect(),
        )),
        Q::DeleteTopics(r) => {
            let names: Vec<Option<TopicName>> = if version >= 6 {
                r.topics.iter().map(|t| t.name.clone()).collect()
            } else {
                r.topic_names.iter().cloned().map(Some).collect()
            };
            R::DeleteTopics(DeleteTopicsResponse::default().with_responses(
                names
                    .into_iter()
                    .map(|n| delete_topics_response::DeletableTopicResult::default().with_name(n).with_error_code(e))
                    .collect(),
            ))
        }
        Q::DeleteRecords(r) => R::DeleteRecords(DeleteRecordsResponse::default().with_topics(
            r.topics
                .iter()
                .map(|t| {
                    delete_records_response::DeleteRecordsTopicResult::default()
                        .with_name(t.name.clone())
                        .with_partitions(
                            t.partitions
                                .iter()
                                .map(|p| {
                                    delete_records_response::DeleteRecordsPartitionResult::default()
                                        .with_partition_index(p.partition_index)
                                        .with_low_watermark(-1)
                                        .with_error_code(e)
                                })
                                .collect(),
                        )
                })
                .collect(),
        )),
        Q::InitProducerId(_) => R::InitProducerId(
            InitProducerIdResponse::default()
                .with_error_code(e)
                .with_producer_id(ProducerId(-1))
                .with_producer_epoch(-1),
        ),
        Q::OffsetForLeaderEpoch(r) => R::OffsetForLeaderEpoch(OffsetForLeaderEpochResponse::default().with_topics(
            r.topics
                .iter()
                .map(|t| {
                    offset_for_leader_epoch_response::OffsetForLeaderTopicResult::default()
                        .with_topic(t.topic.clone())
                        .with_partitions(
                            t.partitions
                                .iter()
                                .map(|p| {
                                    offset_for_leader_epoch_response::EpochEndOffset::default()
                                        .with_partition(p.partition)
                                        .with_error_code(e)
                                        .with_end_offset(-1)
                                })
                                .collect(),
                        )
                })
                .collect(),
        )),
        Q::AddPartitionsToTxn(r) => {
            let topic_results = |topics: &[add_partitions_to_txn_request::AddPartitionsToTxnTopic]| {
                topics
                    .iter()
                    .map(|t| {
                        add_partitions_to_txn_response::AddPartitionsToTxnTopicResult::default()
                            .with_name(t.name.clone())
                            .with_results_by_partition(
                                t.partitions
                                    .iter()
                                    .map(|p| {
                                        add_partitions_to_txn_response::AddPartitionsToTxnPartitionResult::default()
                                            .with_partition_index(*p)
                                            .with_partition_error_code(e)
                                    })
                                    .collect(),
                            )
                    })
                    .collect::<Vec<_>>()
            };
            if version >= 4 {
                R::AddPartitionsToTxn(
                    AddPartitionsToTxnResponse::default().with_error_code(e).with_results_by_transaction(
                        r.transactions
                            .iter()
                            .map(|t| {
                                add_partitions_to_txn_response::AddPartitionsToTxnResult::default()
                                    .with_transactional_id(t.transactional_id.clone())
                                    .with_topic_results(topic_results(&t.topics))
                            })
                            .collect(),
                    ),
                )
            } else {
                R::AddPartitionsToTxn(
                    AddPartitionsToTxnResponse::default()
                        .with_results_by_topic_v3_and_below(topic_results(&r.v3_and_below_topics)),
                )
            }
        }
        Q::AddOffsetsToTxn(_) => R::AddOffsetsToTxn(AddOffsetsToTxnResponse::default().with_error_code(e)),
        Q::EndTxn(_) => R::EndTxn(EndTxnResponse::default().with_error_code(e)),
        Q::WriteTxnMarkers(r) => R::WriteTxnMarkers(WriteTxnMarkersResponse::default().with_markers(
            r.markers
                .iter()
                .map(|m| {
                    write_txn_markers_response::WritableTxnMarkerResult::default()
                        .with_producer_id(m.producer_id)
                        .with_topics(
                            m.topics
                                .iter()
                                .map(|t| {
                                    write_txn_markers_response::WritableTxnMarkerTopicResult::default()
                                        .with_name(t.name.clone())
                                        .with_partitions(
                                            t.partition_indexes
                                                .iter()
                                                .map(|p| {
                                                    write_txn_markers_response::WritableTxnMarkerPartitionResult::default()
                                                        .with_partition_index(*p)
                                                        .with_error_code(e)
                                                })
                                                .collect(),
                                        )
                                })
                                .collect(),
                        )
                })
                .collect(),
        )),
        Q::TxnOffsetCommit(r) => R::TxnOffsetCommit(TxnOffsetCommitResponse::default().with_topics(
            r.topics
                .iter()
                .map(|t| {
                    txn_offset_commit_response::TxnOffsetCommitResponseTopic::default()
                        .with_name(t.name.clone())
                        .with_partitions(
                            t.partitions
                                .iter()
                                .map(|p| {
                                    txn_offset_commit_response::TxnOffsetCommitResponsePartition::default()
                                        .with_partition_index(p.partition_index)
                                        .with_error_code(e)
                                })
                                .collect(),
                        )
                })
                .collect(),
        )),
        Q::DescribeAcls(_) => R::DescribeAcls(DescribeAclsResponse::default().with_error_code(e)),
        Q::CreateAcls(r) => R::CreateAcls(CreateAclsResponse::default().with_results(
            r.creations
                .iter()
                .map(|_| create_acls_response::AclCreationResult::default().with_error_code(e))
                .collect(),
        )),
        Q::DeleteAcls(r) => R::DeleteAcls(DeleteAclsResponse::default().with_filter_results(
            r.filters
                .iter()
                .map(|_| delete_acls_response::DeleteAclsFilterResult::default().with_error_code(e))
                .collect(),
        )),
        Q::DescribeConfigs(r) => R::DescribeConfigs(DescribeConfigsResponse::default().with_results(
            r.resources
                .iter()
                .map(|c| {
                    describe_configs_response::DescribeConfigsResult::default()
                        .with_error_code(e)
                        .with_resource_type(c.resource_type)
                        .with_resource_name(c.resource_name.clone())
                })
                .collect(),
        )),
        Q::AlterConfigs(r) => R::AlterConfigs(AlterConfigsResponse::default().with_responses(
            r.resources
                .iter()
                .map(|c| {
                    alter_configs_response::AlterConfigsResourceResponse::default()
                        .with_error_code(e)
                        .with_resource_type(c.resource_type)
                        .with_resource_name(c.resource_name.clone())
                })
                .collect(),
        )),
        Q::IncrementalAlterConfigs(r) => R::IncrementalAlterConfigs(
            IncrementalAlterConfigsResponse::default().with_responses(
                r.resources
                    .iter()
                    .map(|c| {
                        incremental_alter_configs_response::AlterConfigsResourceResponse::default()
                            .with_error_code(e)
                            .with_resource_type(c.resource_type)
                            .with_resource_name(c.resource_name.clone())
                    })
                    .collect(),
            ),
        ),
        Q::AlterReplicaLogDirs(r) => R::AlterReplicaLogDirs(AlterReplicaLogDirsResponse::default().with_results(
            r.dirs
                .iter()
                .flat_map(|d| d.topics.iter())
                .map(|t| {
                    alter_replica_log_dirs_response::AlterReplicaLogDirTopicResult::default()
                        .with_topic_name(t.name.clone())
                        .with_partitions(
                            t.partitions
                                .iter()
                                .map(|p| {
                                    alter_replica_log_dirs_response::AlterReplicaLogDirPartitionResult::default()
                                        .with_partition_index(*p)
                                        .with_error_code(e)
                                })
                                .collect(),
                        )
                })
                .collect(),
        )),
        Q::DescribeLogDirs(_) => {
            let mut resp = DescribeLogDirsResponse::default();
            if version >= 3 {
                resp.error_code = e;
            } else {
                // No top-level code before v3: one log dir result carries it.
                resp.results = vec![describe_log_dirs_response::DescribeLogDirsResult::default().with_error_code(e)];
            }
            R::DescribeLogDirs(resp)
        }
        Q::CreatePartitions(r) => R::CreatePartitions(CreatePartitionsResponse::default().with_results(
            r.topics
                .iter()
                .map(|t| {
                    create_partitions_response::CreatePartitionsTopicResult::default()
                        .with_name(t.name.clone())
                        .with_error_code(e)
                })
                .collect(),
        )),
        Q::CreateDelegationToken(_) => {
            R::CreateDelegationToken(CreateDelegationTokenResponse::default().with_error_code(e))
        }
        Q::RenewDelegationToken(_) => {
            R::RenewDelegationToken(RenewDelegationTokenResponse::default().with_error_code(e))
        }
        Q::ExpireDelegationToken(_) => {
            R::ExpireDelegationToken(ExpireDelegationTokenResponse::default().with_error_code(e))
        }
        Q::DescribeDelegationToken(_) => {
            R::DescribeDelegationToken(DescribeDelegationTokenResponse::default().with_error_code(e))
        }
        Q::DeleteGroups(r) => R::DeleteGroups(DeleteGroupsResponse::default().with_results(
            r.groups_names
                .iter()
                .map(|g| {
                    delete_groups_response::DeletableGroupResult::default()
                        .with_group_id(g.clone())
                        .with_error_code(e)
                })
                .collect(),
        )),
        Q::ElectLeaders(r) => {
            let mut resp = ElectLeadersResponse::default().with_replica_election_results(
                r.topic_partitions
                    .unwrap_or_default()
                    .iter()
                    .map(|t| {
                        elect_leaders_response::ReplicaElectionResult::default()
                            .with_topic(t.topic.clone())
                            .with_partition_result(
                                t.partitions
                                    .iter()
                                    .map(|p| {
                                        elect_leaders_response::PartitionResult::default()
                                            .with_partition_id(*p)
                                            .with_error_code(e)
                                    })
                                    .collect(),
                            )
                    })
                    .collect(),
            );
            if version >= 1 {
                resp.error_code = e;
            }
            R::ElectLeaders(resp)
        }
        Q::AlterPartitionReassignments(r) => R::AlterPartitionReassignments(
            AlterPartitionReassignmentsResponse::default().with_error_code(e).with_responses(
                r.topics
                    .iter()
                    .map(|t| {
                        alter_partition_reassignments_response::ReassignableTopicResponse::default()
                            .with_name(t.name.clone())
                            .with_partitions(
                                t.partitions
                                    .iter()
                                    .map(|p| {
                                        alter_partition_reassignments_response::ReassignablePartitionResponse::default()
                                            .with_partition_index(p.partition_index)
                                            .with_error_code(e)
                                    })
                                    .collect(),
                            )
                    })
                    .collect(),
            ),
        ),
        Q::ListPartitionReassignments(_) => R::ListPartitionReassignments(
            ListPartitionReassignmentsResponse::default().with_error_code(e),
        ),
        Q::OffsetDelete(_) => R::OffsetDelete(OffsetDeleteResponse::default().with_error_code(e)),
        Q::DescribeClientQuotas(_) => {
            R::DescribeClientQuotas(DescribeClientQuotasResponse::default().with_error_code(e))
        }
        Q::AlterClientQuotas(r) => R::AlterClientQuotas(AlterClientQuotasResponse::default().with_entries(
            r.entries
                .iter()
                .map(|q| {
                    alter_client_quotas_response::EntryData::default().with_error_code(e).with_entity(
                        q.entity
                            .iter()
                            .map(|x| {
                                alter_client_quotas_response::EntityData::default()
                                    .with_entity_type(x.entity_type.clone())
                                    .with_entity_name(x.entity_name.clone())
                            })
                            .collect(),
                    )
                })
                .collect(),
        )),
        Q::DescribeUserScramCredentials(_) => R::DescribeUserScramCredentials(
            DescribeUserScramCredentialsResponse::default().with_error_code(e),
        ),
        Q::AlterUserScramCredentials(r) => {
            let mut users: Vec<StrBytes> = r.deletions.iter().map(|d| d.name.clone()).collect();
            users.extend(r.upsertions.iter().map(|u| u.name.clone()));
            users.dedup();
            R::AlterUserScramCredentials(AlterUserScramCredentialsResponse::default().with_results(
                users
                    .into_iter()
                    .map(|u| {
                        alter_user_scram_credentials_response::AlterUserScramCredentialsResult::default()
                            .with_user(u)
                            .with_error_code(e)
                    })
                    .collect(),
            ))
        }
        Q::DescribeCluster(_) => R::DescribeCluster(DescribeClusterResponse::default().with_error_code(e)),
        Q::DescribeProducers(r) => R::DescribeProducers(DescribeProducersResponse::default().with_topics(
            r.topics
                .iter()
                .map(|t| {
                    describe_producers_response::TopicResponse::default().with_name(t.name.clone()).with_partitions(
                        t.partition_indexes
                            .iter()
                            .map(|p| {
                                describe_producers_response::PartitionResponse::default()
                                    .with_partition_index(*p)
                                    .with_error_code(e)
                            })
                            .collect(),
                    )
                })
                .collect(),
        )),
        // Requests only brokers and controllers of a Kafka cluster send to
        // each other; Chronik's peers never do. The error goes at the top.
        Q::LeaderAndIsr(_) => R::LeaderAndIsr(LeaderAndIsrResponse::default().with_error_code(e)),
        Q::StopReplica(_) => R::StopReplica(StopReplicaResponse::default().with_error_code(e)),
        Q::UpdateMetadata(_) => R::UpdateMetadata(UpdateMetadataResponse::default().with_error_code(e)),
        Q::ControlledShutdown(_) => {
            R::ControlledShutdown(ControlledShutdownResponse::default().with_error_code(e))
        }
        Q::Vote(_) => R::Vote(VoteResponse::default().with_error_code(e)),
        Q::BeginQuorumEpoch(_) => R::BeginQuorumEpoch(BeginQuorumEpochResponse::default().with_error_code(e)),
        Q::EndQuorumEpoch(_) => R::EndQuorumEpoch(EndQuorumEpochResponse::default().with_error_code(e)),
        Q::DescribeQuorum(_) => R::DescribeQuorum(DescribeQuorumResponse::default().with_error_code(e)),
        Q::AlterPartition(_) => R::AlterPartition(AlterPartitionResponse::default().with_error_code(e)),
        Q::UpdateFeatures(_) => R::UpdateFeatures(UpdateFeaturesResponse::default().with_error_code(e)),
        Q::Envelope(_) => R::Envelope(EnvelopeResponse::default().with_error_code(e)),
        Q::FetchSnapshot(_) => R::FetchSnapshot(FetchSnapshotResponse::default().with_error_code(e)),
        Q::BrokerRegistration(_) => {
            R::BrokerRegistration(BrokerRegistrationResponse::default().with_error_code(e))
        }
        Q::BrokerHeartbeat(_) => R::BrokerHeartbeat(BrokerHeartbeatResponse::default().with_error_code(e)),
        Q::UnregisterBroker(_) => R::UnregisterBroker(UnregisterBrokerResponse::default().with_error_code(e)),
        // Not advertised: `build` refuses them before decoding.
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request of every advertised API at every advertised version, with
    /// one topic, partition, group or resource where the request has them.
    fn sample_request(key: ApiKey, version: i16) -> RequestKind {
        let topic = TopicName(s("t"));
        let group = GroupId(s("g"));
        use RequestKind as Q;
        match key {
            ApiKey::Produce => Q::Produce(
                ProduceRequest::default().with_acks(1).with_timeout_ms(1000).with_topic_data(vec![
                    produce_request::TopicProduceData::default()
                        .with_name(topic)
                        .with_partition_data(vec![produce_request::PartitionProduceData::default().with_index(3)]),
                ]),
            ),
            ApiKey::Fetch => Q::Fetch(FetchRequest::default().with_topics(vec![fetch_request::FetchTopic::default()
                .with_topic(if version < 13 { topic } else { TopicName::default() })
                .with_topic_id(if version >= 13 { uuid::Uuid::from_u128(7) } else { uuid::Uuid::nil() })
                .with_partitions(vec![fetch_request::FetchPartition::default().with_partition(3)])])),
            ApiKey::ListOffsets => Q::ListOffsets(ListOffsetsRequest::default().with_topics(vec![
                list_offsets_request::ListOffsetsTopic::default()
                    .with_name(topic)
                    .with_partitions(vec![list_offsets_request::ListOffsetsPartition::default().with_partition_index(3)]),
            ])),
            ApiKey::Metadata => Q::Metadata(MetadataRequest::default().with_topics(Some(vec![
                metadata_request::MetadataRequestTopic::default().with_name(Some(topic)),
            ]))),
            ApiKey::OffsetCommit => Q::OffsetCommit(OffsetCommitRequest::default().with_group_id(group).with_topics(vec![
                offset_commit_request::OffsetCommitRequestTopic::default().with_name(topic).with_partitions(vec![
                    offset_commit_request::OffsetCommitRequestPartition::default().with_partition_index(3),
                ]),
            ])),
            ApiKey::OffsetFetch => {
                if version >= 8 {
                    Q::OffsetFetch(OffsetFetchRequest::default().with_groups(vec![
                        offset_fetch_request::OffsetFetchRequestGroup::default().with_group_id(group),
                    ]))
                } else {
                    Q::OffsetFetch(OffsetFetchRequest::default().with_group_id(group).with_topics(Some(vec![
                        offset_fetch_request::OffsetFetchRequestTopic::default()
                            .with_name(topic)
                            .with_partition_indexes(vec![3]),
                    ])))
                }
            }
            ApiKey::FindCoordinator => {
                if version >= 4 {
                    Q::FindCoordinator(FindCoordinatorRequest::default().with_coordinator_keys(vec![s("g")]))
                } else {
                    Q::FindCoordinator(FindCoordinatorRequest::default().with_key(s("g")))
                }
            }
            ApiKey::JoinGroup => Q::JoinGroup(JoinGroupRequest::default().with_group_id(group)),
            ApiKey::SyncGroup => Q::SyncGroup(SyncGroupRequest::default().with_group_id(group)),
            ApiKey::Heartbeat => Q::Heartbeat(HeartbeatRequest::default().with_group_id(group)),
            ApiKey::LeaveGroup => {
                let r = LeaveGroupRequest::default().with_group_id(group);
                Q::LeaveGroup(if version >= 3 {
                    r.with_members(vec![leave_group_request::MemberIdentity::default().with_member_id(s("m"))])
                } else {
                    r.with_member_id(s("m"))
                })
            }
            ApiKey::DescribeGroups => Q::DescribeGroups(DescribeGroupsRequest::default().with_groups(vec![group])),
            ApiKey::DeleteTopics => Q::DeleteTopics(if version >= 6 {
                DeleteTopicsRequest::default()
                    .with_topics(vec![delete_topics_request::DeleteTopicState::default().with_name(Some(topic))])
            } else {
                DeleteTopicsRequest::default().with_topic_names(vec![topic])
            }),
            ApiKey::CreateTopics => Q::CreateTopics(CreateTopicsRequest::default().with_topics(vec![
                create_topics_request::CreatableTopic::default().with_name(topic).with_num_partitions(1).with_replication_factor(1),
            ])),
            ApiKey::DescribeConfigs => Q::DescribeConfigs(DescribeConfigsRequest::default().with_resources(vec![
                describe_configs_request::DescribeConfigsResource::default().with_resource_type(2).with_resource_name(s("t")),
            ])),
            ApiKey::AddPartitionsToTxn => Q::AddPartitionsToTxn(
                AddPartitionsToTxnRequest::default().with_v3_and_below_topics(vec![
                    add_partitions_to_txn_request::AddPartitionsToTxnTopic::default().with_name(topic).with_partitions(vec![3]),
                ]),
            ),
            ApiKey::TxnOffsetCommit => Q::TxnOffsetCommit(TxnOffsetCommitRequest::default().with_group_id(group).with_topics(vec![
                txn_offset_commit_request::TxnOffsetCommitRequestTopic::default().with_name(topic).with_partitions(vec![
                    txn_offset_commit_request::TxnOffsetCommitRequestPartition::default().with_partition_index(3),
                ]),
            ])),
            ApiKey::DeleteGroups => Q::DeleteGroups(DeleteGroupsRequest::default().with_groups_names(vec![group])),
            ApiKey::DeleteRecords => Q::DeleteRecords(DeleteRecordsRequest::default().with_topics(vec![
                delete_records_request::DeleteRecordsTopic::default().with_name(topic).with_partitions(vec![
                    delete_records_request::DeleteRecordsPartition::default().with_partition_index(3),
                ]),
            ])),
            ApiKey::OffsetForLeaderEpoch => Q::OffsetForLeaderEpoch(OffsetForLeaderEpochRequest::default().with_topics(vec![
                offset_for_leader_epoch_request::OffsetForLeaderTopic::default().with_topic(topic).with_partitions(vec![
                    offset_for_leader_epoch_request::OffsetForLeaderPartition::default().with_partition(3),
                ]),
            ])),
            ApiKey::CreatePartitions => Q::CreatePartitions(CreatePartitionsRequest::default().with_topics(vec![
                create_partitions_request::CreatePartitionsTopic::default().with_name(topic).with_count(2),
            ])),
            ApiKey::CreateAcls => Q::CreateAcls(
                CreateAclsRequest::default().with_creations(vec![create_acls_request::AclCreation::default()
                    .with_resource_type(2)
                    .with_resource_pattern_type(3)
                    .with_operation(2)
                    .with_permission_type(3)]),
            ),
            ApiKey::DeleteAcls => Q::DeleteAcls(
                DeleteAclsRequest::default().with_filters(vec![delete_acls_request::DeleteAclsFilter::default()
                    .with_resource_type_filter(2)
                    .with_pattern_type_filter(3)
                    .with_operation(2)
                    .with_permission_type(3)]),
            ),
            ApiKey::DescribeAcls => Q::DescribeAcls(
                DescribeAclsRequest::default().with_resource_type_filter(2).with_pattern_type_filter(3).with_operation(2).with_permission_type(3),
            ),
            ApiKey::AlterConfigs => Q::AlterConfigs(AlterConfigsRequest::default().with_resources(vec![
                alter_configs_request::AlterConfigsResource::default().with_resource_type(2).with_resource_name(s("t")),
            ])),
            ApiKey::IncrementalAlterConfigs => Q::IncrementalAlterConfigs(
                IncrementalAlterConfigsRequest::default().with_resources(vec![
                    incremental_alter_configs_request::AlterConfigsResource::default()
                        .with_resource_type(2)
                        .with_resource_name(s("t")),
                ]),
            ),
            ApiKey::AlterReplicaLogDirs => Q::AlterReplicaLogDirs(AlterReplicaLogDirsRequest::default().with_dirs(vec![
                alter_replica_log_dirs_request::AlterReplicaLogDir::default().with_path(s("/d")).with_topics(vec![
                    alter_replica_log_dirs_request::AlterReplicaLogDirTopic::default().with_name(topic).with_partitions(vec![3]),
                ]),
            ])),
            ApiKey::DescribeLogDirs => Q::DescribeLogDirs(DescribeLogDirsRequest::default().with_topics(Some(vec![
                describe_log_dirs_request::DescribableLogDirTopic::default().with_topic(topic).with_partitions(vec![3]),
            ]))),
            ApiKey::ElectLeaders => Q::ElectLeaders(ElectLeadersRequest::default().with_topic_partitions(Some(vec![
                elect_leaders_request::TopicPartitions::default().with_topic(topic).with_partitions(vec![3]),
            ]))),
            ApiKey::AlterClientQuotas => Q::AlterClientQuotas(AlterClientQuotasRequest::default().with_entries(vec![
                alter_client_quotas_request::EntryData::default().with_entity(vec![
                    alter_client_quotas_request::EntityData::default().with_entity_type(s("user")).with_entity_name(Some(s("u"))),
                ]),
            ])),
            ApiKey::AlterUserScramCredentials => Q::AlterUserScramCredentials(
                AlterUserScramCredentialsRequest::default().with_deletions(vec![
                    alter_user_scram_credentials_request::ScramCredentialDeletion::default().with_name(s("u")).with_mechanism(1),
                ]),
            ),
            ApiKey::DescribeProducers => Q::DescribeProducers(DescribeProducersRequest::default().with_topics(vec![
                describe_producers_request::TopicRequest::default().with_name(topic).with_partition_indexes(vec![3]),
            ])),
            ApiKey::WriteTxnMarkers => Q::WriteTxnMarkers(WriteTxnMarkersRequest::default().with_markers(vec![
                write_txn_markers_request::WritableTxnMarker::default().with_topics(vec![
                    write_txn_markers_request::WritableTxnMarkerTopic::default().with_name(topic).with_partition_indexes(vec![3]),
                ]),
            ])),
            _ => RequestKind::decode(key, &mut default_request_bytes(key, version), version)
                .expect("default request decodes"),
        }
    }

    /// The bytes of `key`'s request with every field at its default.
    fn default_request_bytes(key: ApiKey, version: i16) -> Bytes {
        let mut out = BytesMut::new();
        let request = match key {
            ApiKey::ApiVersions => RequestKind::ApiVersions(ApiVersionsRequest::default()),
            ApiKey::SaslHandshake => RequestKind::SaslHandshake(SaslHandshakeRequest::default()),
            ApiKey::SaslAuthenticate => RequestKind::SaslAuthenticate(SaslAuthenticateRequest::default()),
            ApiKey::ListGroups => RequestKind::ListGroups(ListGroupsRequest::default()),
            ApiKey::InitProducerId => RequestKind::InitProducerId(InitProducerIdRequest::default()),
            ApiKey::AddOffsetsToTxn => RequestKind::AddOffsetsToTxn(AddOffsetsToTxnRequest::default()),
            ApiKey::EndTxn => RequestKind::EndTxn(EndTxnRequest::default()),
            ApiKey::WriteTxnMarkers => RequestKind::WriteTxnMarkers(WriteTxnMarkersRequest::default()),
            ApiKey::AlterConfigs => RequestKind::AlterConfigs(AlterConfigsRequest::default()),
            ApiKey::IncrementalAlterConfigs => {
                RequestKind::IncrementalAlterConfigs(IncrementalAlterConfigsRequest::default())
            }
            ApiKey::AlterReplicaLogDirs => RequestKind::AlterReplicaLogDirs(AlterReplicaLogDirsRequest::default()),
            ApiKey::DescribeLogDirs => RequestKind::DescribeLogDirs(DescribeLogDirsRequest::default()),
            ApiKey::CreateDelegationToken => {
                RequestKind::CreateDelegationToken(CreateDelegationTokenRequest::default())
            }
            ApiKey::RenewDelegationToken => RequestKind::RenewDelegationToken(RenewDelegationTokenRequest::default()),
            ApiKey::ExpireDelegationToken => {
                RequestKind::ExpireDelegationToken(ExpireDelegationTokenRequest::default())
            }
            ApiKey::DescribeDelegationToken => {
                RequestKind::DescribeDelegationToken(DescribeDelegationTokenRequest::default())
            }
            ApiKey::ElectLeaders => RequestKind::ElectLeaders(ElectLeadersRequest::default()),
            ApiKey::AlterPartitionReassignments => {
                RequestKind::AlterPartitionReassignments(AlterPartitionReassignmentsRequest::default())
            }
            ApiKey::ListPartitionReassignments => {
                RequestKind::ListPartitionReassignments(ListPartitionReassignmentsRequest::default())
            }
            ApiKey::OffsetDelete => RequestKind::OffsetDelete(OffsetDeleteRequest::default()),
            ApiKey::DescribeClientQuotas => RequestKind::DescribeClientQuotas(DescribeClientQuotasRequest::default()),
            ApiKey::AlterClientQuotas => RequestKind::AlterClientQuotas(AlterClientQuotasRequest::default()),
            ApiKey::DescribeUserScramCredentials => {
                RequestKind::DescribeUserScramCredentials(DescribeUserScramCredentialsRequest::default())
            }
            ApiKey::AlterUserScramCredentials => {
                RequestKind::AlterUserScramCredentials(AlterUserScramCredentialsRequest::default())
            }
            ApiKey::DescribeCluster => RequestKind::DescribeCluster(DescribeClusterRequest::default()),
            ApiKey::DescribeProducers => RequestKind::DescribeProducers(DescribeProducersRequest::default()),
            ApiKey::LeaderAndIsr => RequestKind::LeaderAndIsr(LeaderAndIsrRequest::default()),
            ApiKey::StopReplica => RequestKind::StopReplica(StopReplicaRequest::default()),
            ApiKey::UpdateMetadata => RequestKind::UpdateMetadata(UpdateMetadataRequest::default()),
            ApiKey::ControlledShutdown => RequestKind::ControlledShutdown(ControlledShutdownRequest::default()),
            ApiKey::Vote => RequestKind::Vote(VoteRequest::default()),
            ApiKey::BeginQuorumEpoch => RequestKind::BeginQuorumEpoch(BeginQuorumEpochRequest::default()),
            ApiKey::EndQuorumEpoch => RequestKind::EndQuorumEpoch(EndQuorumEpochRequest::default()),
            ApiKey::DescribeQuorum => RequestKind::DescribeQuorum(DescribeQuorumRequest::default()),
            ApiKey::AlterPartition => RequestKind::AlterPartition(AlterPartitionRequest::default()),
            ApiKey::UpdateFeatures => RequestKind::UpdateFeatures(UpdateFeaturesRequest::default()),
            ApiKey::Envelope => RequestKind::Envelope(EnvelopeRequest::default()),
            ApiKey::FetchSnapshot => RequestKind::FetchSnapshot(FetchSnapshotRequest::default()),
            ApiKey::BrokerRegistration => RequestKind::BrokerRegistration(BrokerRegistrationRequest::default()),
            ApiKey::BrokerHeartbeat => RequestKind::BrokerHeartbeat(BrokerHeartbeatRequest::default()),
            ApiKey::UnregisterBroker => RequestKind::UnregisterBroker(UnregisterBrokerRequest::default()),
            other => panic!("no sample request for {other:?}"),
        };
        request.encode(&mut out, version).unwrap_or_else(|e| panic!("{key:?} v{version}: {e}"));
        out.freeze()
    }

    fn frame(key: ApiKey, version: i16, request: &RequestKind) -> Vec<u8> {
        let mut out = BytesMut::new();
        RequestHeader::default()
            .with_request_api_key(key as i16)
            .with_request_api_version(version)
            .with_correlation_id(42)
            .with_client_id(Some(s("test")))
            .encode(&mut out, key.request_header_version(version))
            .unwrap();
        request.encode(&mut out, version).unwrap_or_else(|e| panic!("{key:?} v{version}: {e}"));
        out.to_vec()
    }

    /// Every advertised API at every advertised version answers a failure
    /// with its own response, which decodes whole (nothing left over), keeps
    /// the correlation id, and carries the error code.
    #[test]
    fn every_advertised_version_answers_in_its_own_shape() {
        let mut checked = 0;
        let mut missing = Vec::new();
        for (key, range) in chronik_protocol::parser::supported_api_versions() {
            let key = ApiKey::try_from(key as i16).expect("known key");
            for version in range.min..=range.max {
                let request = sample_request(key, version);
                let bytes = build(&frame(key, version, &request), 15)
                    .unwrap_or_else(|| panic!("{key:?} v{version}: no error response"));
                let size = i32::from_be_bytes(bytes[0..4].try_into().unwrap()) as usize;
                assert_eq!(size, bytes.len() - 4, "{key:?} v{version}");
                let mut body = Bytes::copy_from_slice(&bytes[4..]);
                let header = ResponseHeader::decode(&mut body, key.response_header_version(version)).unwrap();
                assert_eq!(header.correlation_id, 42, "{key:?} v{version}");
                let response = ResponseKind::decode(key, &mut body, version)
                    .unwrap_or_else(|e| panic!("{key:?} v{version}: {e}"));
                assert!(body.is_empty(), "{key:?} v{version}: {} bytes left over", body.len());
                let text = format!("{response:?}");
                if !(text.contains("error_code: 15") || text.contains("partition_error_code: 15")) {
                    missing.push(format!("{key:?} v{version}: {text}"));
                }
                checked += 1;
            }
        }
        assert!(missing.is_empty(), "error code missing:\n{}", missing.join("\n"));
        assert!(checked > 150, "only {checked} versions checked");
    }

    /// The failure lands on each partition the Produce named, with the
    /// offsets Kafka reports for a failed append.
    #[test]
    fn a_failed_produce_reports_each_partition_failed() {
        for version in 0..=9 {
            let request = sample_request(ApiKey::Produce, version);
            let bytes = build(&frame(ApiKey::Produce, version, &request), 56).unwrap();
            let mut body = Bytes::copy_from_slice(&bytes[4..]);
            ResponseHeader::decode(&mut body, ApiKey::Produce.response_header_version(version)).unwrap();
            let ResponseKind::Produce(r) = ResponseKind::decode(ApiKey::Produce, &mut body, version).unwrap() else {
                unreachable!()
            };
            assert_eq!(r.responses.len(), 1, "v{version}");
            assert_eq!(r.responses[0].name.0.as_str(), "t");
            let p = &r.responses[0].partition_responses[0];
            assert_eq!((p.index, p.error_code, p.base_offset), (3, 56, -1), "v{version}");
        }
    }

    /// An acks=0 Produce gets no answer (its client reads none), so the
    /// connection is closed instead, as Kafka does.
    #[test]
    fn a_failed_acks0_produce_gets_no_answer() {
        let RequestKind::Produce(r) = sample_request(ApiKey::Produce, 7) else { unreachable!() };
        let request = RequestKind::Produce(r.with_acks(0));
        assert!(build(&frame(ApiKey::Produce, 7, &request), 56).is_none());
    }

    /// A request that cannot be decoded, or an unadvertised version, closes
    /// the connection rather than answering with bytes nobody can read.
    #[test]
    fn undecodable_or_unadvertised_requests_get_no_answer() {
        let mut bad = frame(ApiKey::Metadata, 9, &sample_request(ApiKey::Metadata, 9));
        bad.truncate(bad.len() - 3);
        assert!(build(&bad, 15).is_none());
        assert!(build(&[0, 3], 15).is_none());
        let too_new = frame(ApiKey::Produce, 10, &sample_request(ApiKey::Produce, 10));
        assert!(build(&too_new, 15).is_none());
    }
}
