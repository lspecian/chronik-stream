//! Sends one well-formed request for every API version a broker advertises
//! and decodes each answer with Kafka's own (generated) schemas, so a response
//! Chronik encodes by hand that a Kafka client would misread shows up here:
//! a decode error, bytes left over, a wrong correlation id, or no answer.
//! DescribeLogDirs v0 lacked a byte and the Java client died with "Buffer
//! underflow"; DescribeConfigs failures were 2 bytes and librdkafka answered
//! "Read underflow" (#192). Used by `tests/cluster/e2e/wire_schema.sh`.
//!
//! Usage: wire-probe <host:port> [topic]
//!   The topic (default `wire-probe`) is created if missing and is the one the
//!   requests name. Prints one line per version: `ok`, or what went wrong.
//!   Exits 1 if any version failed.
//!
//! Requests are valid but harmless: they name the probe topic, a probe group,
//! nonexistent users and transactions. Inter-broker and KRaft-only APIs are
//! sent too when advertised; a broker that is not their peer refuses them in
//! a well-formed answer.

use bytes::{Bytes, BytesMut};
use kafka_protocol::messages::*;
use kafka_protocol::protocol::{Decodable, Encodable, StrBytes};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

fn s(v: &str) -> StrBytes {
    StrBytes::from_string(v.to_string())
}

struct Conn {
    addr: String,
    stream: Option<TcpStream>,
    correlation: i32,
}

enum Outcome {
    Answer(Bytes),
    Closed,
    Failed(String),
}

impl Conn {
    fn new(addr: &str) -> Self {
        Conn { addr: addr.to_string(), stream: None, correlation: 0 }
    }

    /// Sends `request` at `version` and reads one answer.
    fn call(&mut self, key: ApiKey, version: i16, request: &RequestKind) -> (i32, Outcome) {
        self.correlation += 1;
        let correlation = self.correlation;
        let mut frame = BytesMut::new();
        frame.extend_from_slice(&[0; 4]);
        let header = RequestHeader::default()
            .with_request_api_key(key as i16)
            .with_request_api_version(version)
            .with_correlation_id(correlation)
            .with_client_id(Some(s("wire-probe")));
        if let Err(e) = header.encode(&mut frame, key.request_header_version(version)) {
            return (correlation, Outcome::Failed(format!("request header does not encode: {e}")));
        }
        if let Err(e) = request.encode(&mut frame, version) {
            return (correlation, Outcome::Failed(format!("request does not encode: {e}")));
        }
        let size = (frame.len() - 4) as i32;
        frame[0..4].copy_from_slice(&size.to_be_bytes());

        if self.stream.is_none() {
            match TcpStream::connect(&self.addr) {
                Ok(st) => {
                    st.set_read_timeout(Some(Duration::from_secs(15))).ok();
                    self.stream = Some(st);
                }
                Err(e) => return (correlation, Outcome::Failed(format!("connect: {e}"))),
            }
        }
        let stream = self.stream.as_mut().unwrap();
        if let Err(e) = stream.write_all(&frame) {
            self.stream = None;
            return (correlation, Outcome::Failed(format!("write: {e}")));
        }
        let mut len = [0u8; 4];
        match stream.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                self.stream = None;
                return (correlation, Outcome::Closed);
            }
            Err(e) => {
                self.stream = None;
                return (correlation, Outcome::Failed(format!("no answer: {e}")));
            }
        }
        let len = i32::from_be_bytes(len);
        if !(0..=64 << 20).contains(&len) {
            self.stream = None;
            return (correlation, Outcome::Failed(format!("answer size {len}")));
        }
        let mut body = vec![0u8; len as usize];
        if let Err(e) = stream.read_exact(&mut body) {
            self.stream = None;
            return (correlation, Outcome::Failed(format!("short answer: {e}")));
        }
        (correlation, Outcome::Answer(Bytes::from(body)))
    }

    /// Calls and decodes; `Err` says what is wrong with the answer (with the
    /// answer in hex when `WIRE_PROBE_DUMP` is set).
    fn check(&mut self, key: ApiKey, version: i16, request: &RequestKind) -> Result<ResponseKind, String> {
        let (correlation, outcome) = self.call(key, version, request);
        let body = match outcome {
            Outcome::Answer(b) => b,
            Outcome::Closed => return Err("connection closed without an answer".into()),
            Outcome::Failed(e) => return Err(e),
        };
        let raw = body.clone();
        Self::decode(key, version, correlation, body).map_err(|e| {
            if std::env::var_os("WIRE_PROBE_DUMP").is_some() {
                let hex: Vec<String> = raw.iter().take(400).map(|b| format!("{b:02x}")).collect();
                format!("{e}\n    answer ({} bytes): {}", raw.len(), hex.join(" "))
            } else {
                e
            }
        })
    }

    fn decode(key: ApiKey, version: i16, correlation: i32, mut body: Bytes) -> Result<ResponseKind, String> {
        let header = ResponseHeader::decode(&mut body, key.response_header_version(version))
            .map_err(|e| format!("response header: {e:#}"))?;
        if header.correlation_id != correlation {
            return Err(format!("correlation id {} for request {correlation}", header.correlation_id));
        }
        let response = ResponseKind::decode(key, &mut body, version).map_err(|e| format!("decode: {e:#}"))?;
        if !body.is_empty() {
            return Err(format!("{} bytes left over after the response", body.len()));
        }
        Ok(response)
    }
}

/// A valid request for `key` at `version` naming `topic` (whose id is
/// `topic_id`, for the versions that name topics by id).
fn request(key: ApiKey, version: i16, topic: &str, topic_id: uuid::Uuid) -> RequestKind {
    let t = || TopicName(s(topic));
    let group = || GroupId(s("wire-probe-group"));
    use RequestKind as Q;
    match key {
        ApiKey::Produce => Q::Produce(ProduceRequest::default().with_acks(1).with_timeout_ms(5000).with_topic_data(vec![
            produce_request::TopicProduceData::default()
                .with_name(t())
                .with_partition_data(vec![produce_request::PartitionProduceData::default()
                    .with_index(0)
                    .with_records(Some(record_batch(version)))]),
        ])),
        ApiKey::Fetch => Q::Fetch(
            FetchRequest::default().with_max_wait_ms(10).with_max_bytes(1 << 20).with_topics(vec![
                fetch_request::FetchTopic::default()
                    .with_topic(if version < 13 { t() } else { TopicName::default() })
                    .with_topic_id(if version >= 13 { topic_id } else { uuid::Uuid::nil() })
                    .with_partitions(vec![fetch_request::FetchPartition::default()
                        .with_partition(0)
                        .with_partition_max_bytes(1 << 20)]),
            ]),
        ),
        ApiKey::ListOffsets => Q::ListOffsets(ListOffsetsRequest::default().with_replica_id(BrokerId(-1)).with_topics(vec![
            list_offsets_request::ListOffsetsTopic::default().with_name(t()).with_partitions(vec![
                list_offsets_request::ListOffsetsPartition::default().with_partition_index(0).with_timestamp(-1),
            ]),
        ])),
        ApiKey::Metadata => Q::Metadata(MetadataRequest::default().with_topics(Some(vec![
            metadata_request::MetadataRequestTopic::default().with_name(Some(t())),
        ]))),
        ApiKey::OffsetCommit => Q::OffsetCommit(
            OffsetCommitRequest::default()
                .with_group_id(group())
                .with_generation_id_or_member_epoch(-1)
                .with_topics(vec![offset_commit_request::OffsetCommitRequestTopic::default().with_name(t()).with_partitions(
                    vec![offset_commit_request::OffsetCommitRequestPartition::default().with_partition_index(0)],
                )]),
        ),
        ApiKey::OffsetFetch => {
            if version >= 8 {
                Q::OffsetFetch(OffsetFetchRequest::default().with_groups(vec![
                    offset_fetch_request::OffsetFetchRequestGroup::default().with_group_id(group()).with_topics(Some(vec![
                        offset_fetch_request::OffsetFetchRequestTopics::default().with_name(t()).with_partition_indexes(vec![0]),
                    ])),
                ]))
            } else {
                Q::OffsetFetch(OffsetFetchRequest::default().with_group_id(group()).with_topics(Some(vec![
                    offset_fetch_request::OffsetFetchRequestTopic::default().with_name(t()).with_partition_indexes(vec![0]),
                ])))
            }
        }
        ApiKey::FindCoordinator => {
            if version >= 4 {
                Q::FindCoordinator(FindCoordinatorRequest::default().with_coordinator_keys(vec![s("wire-probe-group")]))
            } else {
                Q::FindCoordinator(FindCoordinatorRequest::default().with_key(s("wire-probe-group")))
            }
        }
        // A new member joins (from v4 it is first told MEMBER_ID_REQUIRED, an
        // answer the group code encodes itself); it expires with its session.
        // The others name a member that never joined, so each is refused.
        ApiKey::JoinGroup => Q::JoinGroup(
            JoinGroupRequest::default()
                .with_group_id(group())
                .with_session_timeout_ms(10_000)
                .with_rebalance_timeout_ms(10_000)
                .with_member_id(s(""))
                .with_protocol_type(s("consumer"))
                .with_protocols(vec![join_group_request::JoinGroupRequestProtocol::default().with_name(s("range"))]),
        ),
        ApiKey::SyncGroup => Q::SyncGroup(SyncGroupRequest::default().with_group_id(group()).with_member_id(s("not-a-member"))),
        ApiKey::Heartbeat => Q::Heartbeat(HeartbeatRequest::default().with_group_id(group()).with_member_id(s("not-a-member"))),
        ApiKey::LeaveGroup => {
            let r = LeaveGroupRequest::default().with_group_id(group());
            Q::LeaveGroup(if version >= 3 {
                r.with_members(vec![leave_group_request::MemberIdentity::default().with_member_id(s("not-a-member"))])
            } else {
                r.with_member_id(s("not-a-member"))
            })
        }
        ApiKey::DescribeGroups => Q::DescribeGroups(DescribeGroupsRequest::default().with_groups(vec![group()])),
        ApiKey::ListGroups => Q::ListGroups(ListGroupsRequest::default()),
        ApiKey::SaslHandshake => Q::SaslHandshake(SaslHandshakeRequest::default().with_mechanism(s("PLAIN"))),
        ApiKey::SaslAuthenticate => Q::SaslAuthenticate(SaslAuthenticateRequest::default()),
        ApiKey::ApiVersions => Q::ApiVersions(
            ApiVersionsRequest::default()
                .with_client_software_name(s("wire-probe"))
                .with_client_software_version(s("1")),
        ),
        ApiKey::CreateTopics => Q::CreateTopics(CreateTopicsRequest::default().with_timeout_ms(10_000).with_validate_only(version >= 1).with_topics(vec![
            create_topics_request::CreatableTopic::default()
                .with_name(TopicName(s(&format!("{topic}-new"))))
                .with_num_partitions(1)
                .with_replication_factor(1),
        ])),
        ApiKey::DeleteTopics => Q::DeleteTopics(if version >= 6 {
            DeleteTopicsRequest::default().with_timeout_ms(10_000).with_topics(vec![
                delete_topics_request::DeleteTopicState::default().with_name(Some(TopicName(s("wire-probe-absent")))),
            ])
        } else {
            DeleteTopicsRequest::default().with_timeout_ms(10_000).with_topic_names(vec![TopicName(s("wire-probe-absent"))])
        }),
        ApiKey::DeleteRecords => Q::DeleteRecords(DeleteRecordsRequest::default().with_timeout_ms(10_000).with_topics(vec![
            delete_records_request::DeleteRecordsTopic::default().with_name(t()).with_partitions(vec![
                delete_records_request::DeleteRecordsPartition::default().with_partition_index(0).with_offset(0),
            ]),
        ])),
        ApiKey::InitProducerId => Q::InitProducerId(
            InitProducerIdRequest::default().with_transaction_timeout_ms(60_000).with_producer_id(ProducerId(-1)).with_producer_epoch(-1),
        ),
        ApiKey::OffsetForLeaderEpoch => Q::OffsetForLeaderEpoch(
            OffsetForLeaderEpochRequest::default().with_replica_id(BrokerId(-1)).with_topics(vec![
                offset_for_leader_epoch_request::OffsetForLeaderTopic::default().with_topic(t()).with_partitions(vec![
                    offset_for_leader_epoch_request::OffsetForLeaderPartition::default()
                        .with_partition(0)
                        .with_current_leader_epoch(-1)
                        .with_leader_epoch(0),
                ]),
            ]),
        ),
        // Transactions: an id no producer holds, so each is refused.
        ApiKey::AddPartitionsToTxn => Q::AddPartitionsToTxn(if version >= 4 {
            AddPartitionsToTxnRequest::default().with_transactions(vec![
                add_partitions_to_txn_request::AddPartitionsToTxnTransaction::default()
                    .with_transactional_id(TransactionalId(s("wire-probe-txn")))
                    .with_producer_id(ProducerId(1))
                    .with_topics(vec![add_partitions_to_txn_request::AddPartitionsToTxnTopic::default()
                        .with_name(t())
                        .with_partitions(vec![0])]),
            ])
        } else {
            AddPartitionsToTxnRequest::default()
                .with_v3_and_below_transactional_id(TransactionalId(s("wire-probe-txn")))
                .with_v3_and_below_producer_id(ProducerId(1))
                .with_v3_and_below_topics(vec![add_partitions_to_txn_request::AddPartitionsToTxnTopic::default()
                    .with_name(t())
                    .with_partitions(vec![0])])
        }),
        ApiKey::AddOffsetsToTxn => Q::AddOffsetsToTxn(
            AddOffsetsToTxnRequest::default()
                .with_transactional_id(TransactionalId(s("wire-probe-txn")))
                .with_producer_id(ProducerId(1))
                .with_group_id(group()),
        ),
        ApiKey::EndTxn => Q::EndTxn(
            EndTxnRequest::default().with_transactional_id(TransactionalId(s("wire-probe-txn"))).with_producer_id(ProducerId(1)),
        ),
        ApiKey::TxnOffsetCommit => Q::TxnOffsetCommit(
            TxnOffsetCommitRequest::default()
                .with_transactional_id(TransactionalId(s("wire-probe-txn")))
                .with_group_id(group())
                .with_producer_id(ProducerId(1))
                .with_topics(vec![txn_offset_commit_request::TxnOffsetCommitRequestTopic::default().with_name(t()).with_partitions(
                    vec![txn_offset_commit_request::TxnOffsetCommitRequestPartition::default().with_partition_index(0)],
                )]),
        ),
        ApiKey::WriteTxnMarkers => Q::WriteTxnMarkers(WriteTxnMarkersRequest::default()),
        ApiKey::DescribeAcls => Q::DescribeAcls(
            DescribeAclsRequest::default().with_resource_type_filter(1).with_pattern_type_filter(if version >= 1 { 1 } else { 3 }).with_operation(1).with_permission_type(1),
        ),
        // ACL writes: an empty batch, so nothing is created or deleted.
        ApiKey::CreateAcls => Q::CreateAcls(CreateAclsRequest::default()),
        ApiKey::DeleteAcls => Q::DeleteAcls(DeleteAclsRequest::default()),
        ApiKey::DescribeConfigs => Q::DescribeConfigs(DescribeConfigsRequest::default().with_resources(vec![
            describe_configs_request::DescribeConfigsResource::default().with_resource_type(2).with_resource_name(s(topic)),
        ])),
        ApiKey::AlterConfigs => Q::AlterConfigs(AlterConfigsRequest::default().with_validate_only(true).with_resources(vec![
            alter_configs_request::AlterConfigsResource::default().with_resource_type(2).with_resource_name(s(topic)),
        ])),
        ApiKey::IncrementalAlterConfigs => Q::IncrementalAlterConfigs(
            IncrementalAlterConfigsRequest::default().with_validate_only(true).with_resources(vec![
                incremental_alter_configs_request::AlterConfigsResource::default()
                    .with_resource_type(2)
                    .with_resource_name(s(topic)),
            ]),
        ),
        ApiKey::DescribeLogDirs => Q::DescribeLogDirs(DescribeLogDirsRequest::default().with_topics(Some(vec![
            describe_log_dirs_request::DescribableLogDirTopic::default().with_topic(t()).with_partitions(vec![0]),
        ]))),
        ApiKey::CreatePartitions => Q::CreatePartitions(CreatePartitionsRequest::default().with_timeout_ms(10_000).with_validate_only(true).with_topics(vec![
            create_partitions_request::CreatePartitionsTopic::default().with_name(t()).with_count(1),
        ])),
        ApiKey::DeleteGroups => Q::DeleteGroups(DeleteGroupsRequest::default().with_groups_names(vec![GroupId(s("wire-probe-absent"))])),
        ApiKey::OffsetDelete => Q::OffsetDelete(OffsetDeleteRequest::default().with_group_id(GroupId(s("wire-probe-absent"))).with_topics(vec![
            offset_delete_request::OffsetDeleteRequestTopic::default().with_name(t()).with_partitions(vec![
                offset_delete_request::OffsetDeleteRequestPartition::default().with_partition_index(0),
            ]),
        ])),
        ApiKey::DescribeUserScramCredentials => Q::DescribeUserScramCredentials(
            DescribeUserScramCredentialsRequest::default().with_users(Some(vec![
                describe_user_scram_credentials_request::UserName::default().with_name(s("wire-probe-absent")),
            ])),
        ),
        ApiKey::AlterUserScramCredentials => Q::AlterUserScramCredentials(
            AlterUserScramCredentialsRequest::default().with_deletions(vec![
                alter_user_scram_credentials_request::ScramCredentialDeletion::default()
                    .with_name(s("wire-probe-absent"))
                    .with_mechanism(2),
            ]),
        ),
        ApiKey::DescribeCluster => Q::DescribeCluster(DescribeClusterRequest::default()),
        ApiKey::DescribeProducers => Q::DescribeProducers(DescribeProducersRequest::default().with_topics(vec![
            describe_producers_request::TopicRequest::default().with_name(t()).with_partition_indexes(vec![0]),
        ])),
        ApiKey::DescribeClientQuotas => Q::DescribeClientQuotas(DescribeClientQuotasRequest::default()),
        ApiKey::ElectLeaders => Q::ElectLeaders(ElectLeadersRequest::default().with_timeout_ms(10_000).with_topic_partitions(Some(vec![
            elect_leaders_request::TopicPartitions::default().with_topic(t()).with_partitions(vec![0]),
        ]))),
        ApiKey::ListPartitionReassignments => Q::ListPartitionReassignments(ListPartitionReassignmentsRequest::default()),
        ApiKey::AlterPartitionReassignments => Q::AlterPartitionReassignments(AlterPartitionReassignmentsRequest::default()),
        ApiKey::AlterClientQuotas => Q::AlterClientQuotas(AlterClientQuotasRequest::default().with_validate_only(true)),
        ApiKey::AlterReplicaLogDirs => Q::AlterReplicaLogDirs(AlterReplicaLogDirsRequest::default()),
        ApiKey::DescribeDelegationToken => Q::DescribeDelegationToken(DescribeDelegationTokenRequest::default()),
        ApiKey::CreateDelegationToken => Q::CreateDelegationToken(CreateDelegationTokenRequest::default()),
        ApiKey::RenewDelegationToken => Q::RenewDelegationToken(RenewDelegationTokenRequest::default()),
        ApiKey::ExpireDelegationToken => Q::ExpireDelegationToken(ExpireDelegationTokenRequest::default()),
        ApiKey::LeaderAndIsr => Q::LeaderAndIsr(LeaderAndIsrRequest::default()),
        ApiKey::StopReplica => Q::StopReplica(StopReplicaRequest::default()),
        ApiKey::UpdateMetadata => Q::UpdateMetadata(UpdateMetadataRequest::default()),
        ApiKey::ControlledShutdown => Q::ControlledShutdown(ControlledShutdownRequest::default()),
        ApiKey::Vote => Q::Vote(VoteRequest::default()),
        ApiKey::BeginQuorumEpoch => Q::BeginQuorumEpoch(BeginQuorumEpochRequest::default()),
        ApiKey::EndQuorumEpoch => Q::EndQuorumEpoch(EndQuorumEpochRequest::default()),
        ApiKey::DescribeQuorum => Q::DescribeQuorum(DescribeQuorumRequest::default()),
        ApiKey::AlterPartition => Q::AlterPartition(AlterPartitionRequest::default()),
        ApiKey::UpdateFeatures => Q::UpdateFeatures(UpdateFeaturesRequest::default().with_validate_only(true)),
        ApiKey::Envelope => Q::Envelope(EnvelopeRequest::default()),
        ApiKey::FetchSnapshot => Q::FetchSnapshot(FetchSnapshotRequest::default()),
        ApiKey::BrokerRegistration => Q::BrokerRegistration(BrokerRegistrationRequest::default()),
        ApiKey::BrokerHeartbeat => Q::BrokerHeartbeat(BrokerHeartbeatRequest::default()),
        ApiKey::UnregisterBroker => Q::UnregisterBroker(UnregisterBrokerRequest::default()),
        ApiKey::ListTransactions => Q::ListTransactions(ListTransactionsRequest::default()),
        ApiKey::DescribeTransactions => Q::DescribeTransactions(
            DescribeTransactionsRequest::default().with_transactional_ids(vec![TransactionalId(s("wire-probe-txn"))]),
        ),
        other => panic!("wire-probe has no request for {other:?}"),
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(addr) = args.next() else {
        eprintln!("usage: wire-probe <host:port> [topic]");
        std::process::exit(2);
    };
    let topic = args.next().unwrap_or_else(|| "wire-probe".into());
    let mut conn = Conn::new(&addr);

    // What the broker advertises (v0: every broker answers it).
    let advertised = match conn.check(ApiKey::ApiVersions, 0, &RequestKind::ApiVersions(ApiVersionsRequest::default())) {
        Ok(ResponseKind::ApiVersions(r)) if r.error_code == 0 => r.api_keys,
        Ok(r) => {
            eprintln!("ApiVersions v0 refused: {r:?}");
            std::process::exit(1)
        }
        Err(e) => {
            eprintln!("ApiVersions v0: {e}");
            std::process::exit(1)
        }
    };

    // The probe topic, and its id for Fetch v13.
    let create = RequestKind::CreateTopics(CreateTopicsRequest::default().with_timeout_ms(10_000).with_topics(vec![
        create_topics_request::CreatableTopic::default().with_name(TopicName(s(&topic))).with_num_partitions(1).with_replication_factor(-1),
    ]));
    let _ = conn.check(ApiKey::CreateTopics, 4, &create);
    let mut topic_id = uuid::Uuid::nil();
    for _ in 0..30 {
        let meta = RequestKind::Metadata(MetadataRequest::default().with_topics(Some(vec![
            metadata_request::MetadataRequestTopic::default().with_name(Some(TopicName(s(&topic)))),
        ])));
        if let Ok(ResponseKind::Metadata(r)) = conn.check(ApiKey::Metadata, 12, &meta) {
            if let Some(t) = r.topics.first().filter(|t| t.error_code == 0 && !t.partitions.is_empty()) {
                topic_id = t.topic_id;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    let (mut ok, mut failed) = (0, 0);
    for api in &advertised {
        let Ok(key) = ApiKey::try_from(api.api_key) else {
            println!("api {} v{}..{}: unknown to Kafka's schemas", api.api_key, api.min_version, api.max_version);
            failed += 1;
            continue;
        };
        let known = key.valid_versions();
        for version in api.min_version..=api.max_version {
            if version > known.max {
                println!("{key:?} v{version}: advertised, but Kafka's schemas (3.x) stop at v{}", known.max);
                failed += 1;
                continue;
            }
            match conn.check(key, version, &request(key, version, &topic, topic_id)) {
                Ok(resp) => match broker_failures(&resp) {
                    bad if bad.is_empty() => {
                        println!("{key:?} v{version}: ok");
                        ok += 1;
                    }
                    bad => {
                        println!("{key:?} v{version}: FAIL answered with broker-side error codes {bad:?}");
                        failed += 1;
                    }
                },
                Err(e) => {
                    println!("{key:?} v{version}: FAIL {e}");
                    failed += 1;
                }
            }
        }
    }
    // A version past what the broker serves. ApiVersions is answered at v0
    // with UNSUPPORTED_VERSION and the supported list (a client newer than the
    // broker starts that way); any other API gets the connection closed, as
    // Kafka does.
    let newest = |key: ApiKey| advertised.iter().find(|a| a.api_key == key as i16).map(|a| a.max_version);
    if let Some(max) = newest(ApiKey::ApiVersions) {
        let version = max + 1;
        let mut frame = BytesMut::new();
        frame.extend_from_slice(&[0; 4]);
        RequestHeader::default()
            .with_request_api_key(ApiKey::ApiVersions as i16)
            .with_request_api_version(version)
            .with_correlation_id(9001)
            .with_client_id(Some(s("wire-probe")))
            .encode(&mut frame, 2)
            .unwrap();
        frame.extend_from_slice(&[0, 0, 0]); // empty compact strings, no tags
        let size = (frame.len() - 4) as i32;
        frame[0..4].copy_from_slice(&size.to_be_bytes());
        let verdict = (|| -> Result<String, String> {
            let mut st = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
            st.set_read_timeout(Some(Duration::from_secs(15))).ok();
            st.write_all(&frame).map_err(|e| e.to_string())?;
            let mut len = [0u8; 4];
            st.read_exact(&mut len).map_err(|e| format!("no answer: {e}"))?;
            let mut body = vec![0u8; i32::from_be_bytes(len) as usize];
            st.read_exact(&mut body).map_err(|e| e.to_string())?;
            let mut body = Bytes::from(body);
            let header = ResponseHeader::decode(&mut body, 0).map_err(|e| format!("{e:#}"))?;
            let r = ApiVersionsResponse::decode(&mut body, 0).map_err(|e| format!("v0 answer: {e:#}"))?;
            if header.correlation_id != 9001 || r.error_code != 35 || r.api_keys.is_empty() || !body.is_empty() {
                return Err(format!("correlation {}, error {}, {} APIs, {} bytes left", header.correlation_id, r.error_code, r.api_keys.len(), body.len()));
            }
            Ok(format!("v0 answer, UNSUPPORTED_VERSION, {} APIs", r.api_keys.len()))
        })();
        match verdict {
            Ok(v) => { println!("ApiVersions v{version} (unsupported): ok, {v}"); ok += 1 }
            Err(e) => { println!("ApiVersions v{version} (unsupported): FAIL {e}"); failed += 1 }
        }
    }
    // Any API served below its newest schema version (Metadata if it is).
    let below = advertised.iter().filter_map(|a| ApiKey::try_from(a.api_key).ok().map(|k| (k, a.max_version))).find(|(k, max)| {
        *k != ApiKey::ApiVersions && *max < k.valid_versions().max
    });
    if let Some((key, max)) = below {
        let version = max + 1;
        let mut c = Conn::new(&addr);
        match c.call(key, version, &request(key, version, &topic, topic_id)).1 {
            Outcome::Closed => { println!("{key:?} v{version} (unsupported): ok, connection closed"); ok += 1 }
            Outcome::Answer(b) => { println!("{key:?} v{version} (unsupported): FAIL answered {} bytes instead of closing", b.len()); failed += 1 }
            Outcome::Failed(e) => { println!("{key:?} v{version} (unsupported): FAIL {e}"); failed += 1 }
        }
    }

    println!("wire-probe: {ok} ok, {failed} failed");
    std::process::exit(if failed == 0 { 0 } else { 1 });
}

/// Error codes in an answer that say the broker failed or did not understand
/// the request (unknown server error, corrupt message, unsupported version,
/// invalid request, storage error), as opposed to an answer about what the
/// request asked. A well-formed probe request never deserves one: an answer
/// carrying one in the right shape means a request parser or handler failed
/// and the generic error answer was sent instead.
fn broker_failures(resp: &ResponseKind) -> Vec<i64> {
    const BROKER_SIDE: [i64; 5] = [-1, 2, 35, 42, 56];
    let text = format!("{resp:?}");
    let mut found = Vec::new();
    for part in text.split("error_code: ").skip(1) {
        let digits: String = part.chars().take_while(|c| *c == '-' || c.is_ascii_digit()).collect();
        if let Ok(code) = digits.parse::<i64>() {
            if BROKER_SIDE.contains(&code) && !found.contains(&code) {
                found.push(code);
            }
        }
    }
    found
}

/// One record in the message format a client speaking this Produce version
/// writes: magic 0 for v0-1, magic 1 for v2, a v2 record batch from v3.
fn record_batch(produce_version: i16) -> Bytes {
    use kafka_protocol::records::*;
    let magic = match produce_version {
        0 | 1 => 0,
        2 => 1,
        _ => 2,
    };
    let record = Record {
        transactional: false,
        control: false,
        partition_leader_epoch: NO_PARTITION_LEADER_EPOCH,
        producer_id: NO_PRODUCER_ID,
        producer_epoch: NO_PRODUCER_EPOCH,
        timestamp_type: TimestampType::Creation,
        offset: 0,
        sequence: NO_SEQUENCE,
        timestamp: 1_700_000_000_000,
        key: Some(Bytes::from_static(b"k")),
        value: Some(Bytes::from(format!("wire-probe produce v{produce_version}"))),
        headers: Default::default(),
    };
    let mut buf = BytesMut::new();
    RecordBatchEncoder::encode(&mut buf, [&record], &RecordEncodeOptions { version: magic, compression: Compression::None })
        .expect("encode record batch");
    buf.freeze()
}
