//! Distributed Query Router for cluster-mode query fan-out.
//!
//! Implements partition-aware scatter-gather for all unified API query endpoints.
//! When a query arrives at any node, the QueryRouter:
//! 1. Executes locally for this node's partitions
//! 2. Forwards to peer nodes that own other partitions (with X-Chronik-Depth: 1)
//! 3. Merges results and returns unified response
//!
//! Design inspired by Elasticsearch scatter-gather, Milvus multi-level reduction,
//! and CockroachDB DistSQL patterns. See docs/DISTRIBUTED_QUERY_LAYER.md.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use reqwest::Client;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use chronik_common::metadata::traits::MetadataStore;
use chronik_config::ClusterConfig;

use super::sql_handler::SqlResponse;
use super::vector_handler::{
    HybridSearchResponse, HybridSearchResultItem, VectorSearchResponse, VectorSearchResultItem,
};

// Re-export for use in handlers
pub use chronik_search::api::{HitsInfo, SearchResponse, ShardInfo, TotalHits};

/// HTTP header for loop prevention. Forwarded requests include this header.
/// Receiving nodes with depth >= 1 execute locally only (no further fan-out).
pub const DEPTH_HEADER: &str = "X-Chronik-Depth";

/// Asks a node to answer a forwarded `/_sql` query alone, from every partition
/// it holds a copy of, not only those it leads. Sent to a node holding an
/// in-sync copy of everything the query reads, for a query whose per-node
/// results cannot be combined (`SqlMerge::Unsupported`).
pub const SCOPE_HEADER: &str = "X-Chronik-Scope";
/// The [`SCOPE_HEADER`] value: every partition this node holds.
pub const SCOPE_REPLICAS: &str = "replicas";

/// Whether a forwarded request asks this node to answer from all its copies.
pub fn is_replica_scope(headers: &HeaderMap) -> bool {
    is_forwarded_request(headers)
        && headers.get(SCOPE_HEADER).and_then(|v| v.to_str().ok()) == Some(SCOPE_REPLICAS)
}

/// Check if this request was forwarded from another node (should not fan out further).
pub fn is_forwarded_request(headers: &HeaderMap) -> bool {
    headers
        .get(DEPTH_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u32>().ok())
        .map(|depth| depth >= 1)
        .unwrap_or(false)
}

/// A peer node in the cluster.
#[derive(Debug, Clone)]
pub struct PeerNode {
    pub node_id: u64,
    pub url: String,
}

/// How often the peer list is re-read from the catalog.
const PEER_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// The client every fan-out to a peer goes through. Its idle connections are
/// kept for reuse without a cap: a node answering many queries at once
/// fans each out to every peer, and with only a few kept (4, up to v2.23.1)
/// almost every fan-out opened a new connection; under ~1,000 concurrent
/// queries each broker held ~56K closed connections in TIME_WAIT (2 peers ×
/// the ephemeral port range) and new ones failed, so `/_sql` answered 503
/// and `/_search` a partial page.
fn peer_client(timeout: Duration, tls: Option<rustls::ClientConfig>) -> Client {
    let builder = Client::builder().timeout(timeout).pool_idle_timeout(Duration::from_secs(90));
    let builder = match tls {
        Some(tls) => builder.use_preconfigured_tls(tls),
        None => builder,
    };
    builder.build().expect("Failed to create reqwest client for QueryRouter")
}

/// A peer's Unified API address: its Kafka host, and a port from, in order,
/// `CHRONIK_UNIFIED_API_PORT_NODE_<id>`, `CHRONIK_UNIFIED_API_PORT`, or
/// `6091 + id` (what `main.rs` binds).
fn peer_node(node_id: u64, host: &str, scheme: &str, env_port: Option<u16>) -> PeerNode {
    let port = std::env::var(format!("CHRONIK_UNIFIED_API_PORT_NODE_{node_id}"))
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .or(env_port)
        .unwrap_or(6091 + node_id as u16);
    PeerNode { node_id, url: format!("{scheme}://{host}:{port}") }
}

/// Partition-to-node mapping for routing queries to the right nodes.
#[derive(Debug, Default)]
pub struct PartitionMap {
    /// topic -> partition -> leader_node_id
    pub leaders: HashMap<String, HashMap<u32, u64>>,
    /// topic -> partition -> all replica node IDs
    pub replicas: HashMap<String, HashMap<u32, Vec<u64>>>,
    /// topic -> partition -> the replicas holding its committed records: the
    /// published in-sync set, or the leader alone while none is published.
    pub in_sync: HashMap<String, HashMap<u32, Vec<u64>>>,
}

/// Configuration for query routing behavior.
#[derive(Debug, Clone)]
pub struct QueryRouterConfig {
    /// HTTP request timeout for peer calls
    pub timeout: Duration,
}

impl Default for QueryRouterConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(
                std::env::var("CHRONIK_QUERY_TIMEOUT_SECS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(30),
            ),
        }
    }
}

/// Distributed query router for cluster-mode scatter-gather.
///
/// Created once at startup from ClusterConfig and stored in UnifiedApiState.
/// In single-node mode, no QueryRouter is created (field is None).
#[derive(Clone)]
pub struct QueryRouter {
    /// HTTP client (connection-pooled, reused across requests)
    client: Client,
    /// All peer nodes in the cluster (excluding self), shared by clones and
    /// replaced when membership changes (see [`Self::refresh_peers`]).
    peers: Arc<std::sync::RwLock<Arc<Vec<PeerNode>>>>,
    /// This node's ID
    self_node_id: u64,
    /// `http` or `https`, and the `CHRONIK_UNIFIED_API_PORT` override: how a
    /// peer's URL is formed (see [`peer_node`]).
    scheme: &'static str,
    env_port: Option<u16>,
    /// Partition-to-node mapping (refreshed from metadata store)
    partition_map: Arc<RwLock<PartitionMap>>,
}

impl QueryRouter {
    /// Create a QueryRouter from cluster configuration.
    ///
    /// Computes peer unified API URLs from ClusterConfig peers:
    /// - Extract host from each peer's `kafka` address (e.g., "192.0.2.1" from "192.0.2.1:9092")
    /// - Port from CHRONIK_UNIFIED_API_PORT env var (default: 6092)
    /// - In K8s each pod has its own IP, all use the same port
    /// - Skip self (peer.id == config.node_id)
    pub fn new(cluster_config: &ClusterConfig) -> Self {
        let self_node_id = cluster_config.node_id;
        let config = QueryRouterConfig::default();

        // The unified-API port is per-peer, not cluster-global. `main.rs`
        // computes its own bind port as `6091 + node_id`, so each cluster
        // node ends up on a different port (6092 / 6093 / 6094 / ...).
        // For multi-host production deployments this is fine because the
        // env-overridable base port is the same across hosts; for single-
        // host test clusters (`tests/cluster/`) every peer must have its
        // own port or they all collide on the same URL — which silently
        // hides a third of the data on every distributed search and was
        // the root cause of the 4-of-18 zero-result items in the
        // LongMemEval-S pilot.
        //
        // Resolution order, per peer:
        //   1. `CHRONIK_UNIFIED_API_PORT_NODE_<id>` env override (rare)
        //   2. `CHRONIK_UNIFIED_API_PORT` if the env is set explicitly
        //      AND we're in a single-host config (kafka host matches
        //      ourselves) — same as before, preserves prod behaviour
        //   3. `6091 + peer.id`, matching `main.rs:unified_api_config.port`
        //
        // Production single-port deployments are unchanged because every
        // peer's id maps to the same `6092` when there's only one node
        // bound per host (id-1's port == 6092 on host A; id-2's port ==
        // 6093 on host B is moot since the URL uses host B's name).
        let env_port: Option<u16> = std::env::var("CHRONIK_UNIFIED_API_PORT")
            .ok()
            .and_then(|v| v.parse().ok());

        // Peers serve HTTPS when this node does (same configuration on every
        // broker); plain HTTP to an HTTPS port answered nothing, so every
        // distributed query silently lost the peers' share.
        let api_tls = crate::inter_broker::api_tls();
        let scheme = if api_tls.is_some() { "https" } else { "http" };
        let peers: Vec<PeerNode> = cluster_config
            .peers
            .iter()
            .filter(|peer| peer.id != self_node_id)
            .map(|peer| {
                let host = peer.kafka.rsplit_once(':').map(|(h, _)| h).unwrap_or("localhost");
                peer_node(peer.id, host, scheme, env_port)
            })
            .collect();

        info!(
            self_node_id = self_node_id,
            peer_count = peers.len(),
            peers = ?peers.iter().map(|p| &p.url).collect::<Vec<_>>(),
            "QueryRouter initialized"
        );

        let client = peer_client(config.timeout, api_tls);

        Self {
            client,
            peers: Arc::new(std::sync::RwLock::new(Arc::new(peers))),
            self_node_id,
            scheme,
            env_port,
            partition_map: Arc::new(RwLock::new(PartitionMap::default())),
        }
    }

    /// The peers as of the last refresh.
    fn peers(&self) -> Arc<Vec<PeerNode>> {
        self.peers.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Take the peer list from the catalog's brokers.
    ///
    /// The cluster config names the founding nodes only: a node added with
    /// `cluster add-node` is a registered broker but in no other node's config,
    /// and a removed node is unregistered but may still be in it. A router fixed
    /// at the config never asked an added node for the partitions it leads, so
    /// every distributed query silently lacked them. An empty broker list (the
    /// catalog not loaded yet) keeps the current peers.
    pub async fn refresh_peers(&self, metadata_store: &dyn MetadataStore) {
        let brokers = match metadata_store.list_brokers().await {
            Ok(brokers) if !brokers.is_empty() => brokers,
            Ok(_) => return,
            Err(e) => {
                debug!(error = %e, "Could not list brokers; keeping the current query peers");
                return;
            }
        };
        let mut peers: Vec<PeerNode> = brokers
            .iter()
            .filter(|b| b.broker_id >= 0 && b.broker_id as u64 != self.self_node_id)
            .map(|b| peer_node(b.broker_id as u64, &b.host, self.scheme, self.env_port))
            .collect();
        peers.sort_by_key(|p| p.node_id);
        let current = self.peers();
        let same = current.len() == peers.len()
            && current.iter().zip(&peers).all(|(a, b)| a.node_id == b.node_id && a.url == b.url);
        if same {
            return;
        }
        info!(
            peers = ?peers.iter().map(|p| &p.url).collect::<Vec<_>>(),
            "Query peers changed (cluster membership)"
        );
        *self.peers.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(peers);
    }

    /// Keep the peer list in step with cluster membership.
    pub fn start_peer_refresh(self: &Arc<Self>, metadata_store: Arc<dyn MetadataStore>) {
        let router = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(PEER_REFRESH_INTERVAL);
            loop {
                tick.tick().await;
                router.refresh_peers(metadata_store.as_ref()).await;
            }
        });
    }

    /// Refresh the partition map from the metadata store.
    ///
    /// Called before fan-out to ensure routing is current.
    /// Uses `get_partition_assignments()` which is lock-free (DashMap).
    pub async fn refresh_partition_map(&self, metadata_store: &dyn MetadataStore, topic: &str) {
        match metadata_store.get_partition_assignments(topic).await {
            Ok(assignments) => {
                let mut map = self.partition_map.write().await;
                // Build new leader/replica maps, then insert (avoids double mutable borrow)
                let mut new_leaders = HashMap::new();
                let mut new_replicas = HashMap::new();
                let mut new_in_sync = HashMap::new();
                for assignment in &assignments {
                    new_leaders.insert(assignment.partition, assignment.leader_id);
                    new_replicas.insert(assignment.partition, assignment.replicas.clone());
                    let in_sync = if assignment.isr.is_empty() {
                        vec![assignment.leader_id]
                    } else {
                        assignment.isr.clone()
                    };
                    new_in_sync.insert(assignment.partition, in_sync);
                }
                map.leaders.insert(topic.to_string(), new_leaders);
                map.replicas.insert(topic.to_string(), new_replicas);
                map.in_sync.insert(topic.to_string(), new_in_sync);
                debug!(
                    topic = topic,
                    partitions = assignments.len(),
                    "Partition map refreshed"
                );
            }
            Err(e) => {
                warn!(topic = topic, error = %e, "Failed to refresh partition map, using cached");
            }
        }
    }

    /// Check if all partitions for a topic are local (no fan-out needed).
    ///
    /// This is true when every partition has this node as a replica,
    /// meaning local execution returns complete results.
    pub async fn all_partitions_local(&self, topic: &str) -> bool {
        let map = self.partition_map.read().await;
        if let Some(replicas) = map.replicas.get(topic) {
            if replicas.is_empty() {
                return false; // No partition info, assume remote data exists
            }
            replicas
                .values()
                .all(|partition_replicas| partition_replicas.contains(&self.self_node_id))
        } else {
            false // No partition info for topic
        }
    }

    /// Does this node lead every partition of every known topic?
    ///
    /// The safe condition for skipping a query fan-out: if this node leads
    /// everything, no peer can hold a partition it does not already answer for,
    /// so there is nothing to merge and nothing to double-count. True on a
    /// single node; false on any real cluster, where leadership is spread.
    pub async fn leads_all_partitions(&self) -> bool {
        let map = self.partition_map.read().await;
        if map.leaders.is_empty() {
            return false;
        }
        for leaders in map.leaders.values() {
            for leader in leaders.values() {
                if *leader != self.self_node_id {
                    return false;
                }
            }
        }
        true
    }

    /// Partitions of `topic` this node leads, and therefore answers for.
    ///
    /// `None` means "no opinion — serve everything", which is the correct answer
    /// when the topic is absent from the partition map: a topic that has not been
    /// mapped yet must not silently return zero rows, because a query that
    /// under-reports looks like data loss while one that over-reports on a
    /// single-node deployment is merely the pre-existing behaviour.
    pub async fn led_partitions(&self, topic: &str) -> Option<HashSet<i32>> {
        let map = self.partition_map.read().await;
        let leaders = map.leaders.get(topic)?;
        Some(
            leaders
                .iter()
                .filter(|(_, leader)| **leader == self.self_node_id)
                .map(|(partition, _)| *partition as i32)
                .collect(),
        )
    }

    /// Partitions of `topic` this node holds a copy of, led or followed.
    ///
    /// What a node reads when it answers a whole query alone
    /// ([`Self::holders_of_all`]). `None` when the topic is not mapped.
    pub async fn replica_partitions(&self, topic: &str) -> Option<HashSet<i32>> {
        let map = self.partition_map.read().await;
        let replicas = map.replicas.get(topic)?;
        Some(
            replicas
                .iter()
                .filter(|(_, nodes)| nodes.contains(&self.self_node_id))
                .map(|(partition, _)| *partition as i32)
                .collect(),
        )
    }

    /// Nodes holding an in-sync copy of every partition of every topic in
    /// `topics`, this node first, then by id.
    ///
    /// Such a node can answer a query alone, from its own copies, instead of
    /// each node answering for the partitions it leads: the way to run what
    /// per-node results cannot be combined into (a join, a window, a distinct
    /// count). In sync means in the partition's published in-sync set, or its
    /// leader while none is published. Empty when a topic is not mapped or no
    /// node holds everything.
    pub async fn holders_of_all(&self, topics: &HashSet<String>) -> Vec<u64> {
        let map = self.partition_map.read().await;
        let mut candidates: Option<HashSet<u64>> = None;
        for topic in topics {
            let Some(partitions) = map.in_sync.get(topic) else {
                return Vec::new();
            };
            for in_sync in partitions.values() {
                let here: HashSet<u64> = in_sync.iter().copied().collect();
                candidates = Some(match candidates {
                    None => here,
                    Some(c) => c.intersection(&here).copied().collect(),
                });
            }
        }
        let mut holders: Vec<u64> = candidates.unwrap_or_default().into_iter().collect();
        holders.sort_by_key(|node| (*node != self.self_node_id, *node));
        holders
    }

    /// This node's id.
    pub fn self_node_id(&self) -> u64 {
        self.self_node_id
    }

    /// The peer with this node id, if it is a known peer.
    pub fn peer(&self, node_id: u64) -> Option<PeerNode> {
        self.peers().iter().find(|p| p.node_id == node_id).cloned()
    }

    /// POST `request_body` to one peer's `path`, marked as forwarded, with
    /// `headers` added. A peer that answered with an error status hands back
    /// that status and body ([`PeerAnswer::Status`]), so the caller can tell a
    /// refusal it should pass on from a node that could not answer at all.
    pub async fn post_peer<Req, Resp>(
        &self,
        path: &str,
        request_body: &Req,
        peer: &PeerNode,
        headers: &[(&str, &str)],
    ) -> Result<Resp, PeerAnswer>
    where
        Req: serde::Serialize + Send + Sync,
        Resp: serde::de::DeserializeOwned + Send + 'static,
    {
        let body = serde_json::to_vec(request_body)
            .map_err(|e| PeerAnswer::Failed(format!("request body could not be serialized: {e}")))?;
        let url = format!("{}{}", peer.url, path);
        let mut request = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .header(DEPTH_HEADER, "1");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        match request.body(body).send().await {
            Ok(resp) if resp.status().is_success() => resp
                .json::<Resp>()
                .await
                .map_err(|e| PeerAnswer::Failed(format!("response could not be parsed: {e}"))),
            Ok(resp) => {
                let status = resp.status().as_u16();
                let body = resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
                warn!(peer_id = peer.node_id, url = %url, status, "Peer returned error");
                Err(PeerAnswer::Status { status, body })
            }
            Err(e) => {
                warn!(peer_id = peer.node_id, url = %url, error = %e, "Peer request failed");
                Err(PeerAnswer::Failed(if e.is_timeout() {
                    format!("peer did not answer within the query timeout: {e}")
                } else {
                    format!("request failed: {e}")
                }))
            }
        }
    }

    /// Node ids that lead at least one partition of any topic in `topics`.
    ///
    /// This is who a fan-out actually depends on. Each node's providers restrict
    /// it to the partitions it leads, so a node leading none of the queried
    /// topics contributes nothing and its silence costs nothing — refusing a
    /// query because such a node is down would take a correct answer away. A
    /// cluster running one node short on purpose is the normal case for that:
    /// leadership has already failed over, the remaining nodes hold every
    /// partition, and the answer is whole.
    ///
    /// `self_node_id` is excluded: this node answered locally.
    pub async fn peers_leading_any(&self, topics: &HashSet<String>) -> HashSet<u64> {
        let map = self.partition_map.read().await;
        let mut leaders = HashSet::new();
        for (topic, partitions) in &map.leaders {
            if !topics.contains(topic) {
                continue;
            }
            for leader in partitions.values() {
                if *leader != self.self_node_id {
                    leaders.insert(*leader);
                }
            }
        }
        leaders
    }

    /// Refresh partition maps for all topics from the metadata store.
    ///
    /// Used by the SQL handler before checking `leads_all_partitions()` to
    /// ensure the partition map is current.
    pub async fn refresh_all_partition_maps(&self, metadata_store: &dyn MetadataStore) {
        if let Ok(topics) = metadata_store.list_topics().await {
            for topic in &topics {
                self.refresh_partition_map(metadata_store, &topic.name)
                    .await;
            }
        }
    }

    /// Get all peer nodes (for global queries like SQL that need all nodes).
    pub fn all_peers(&self) -> Vec<PeerNode> {
        self.peers().to_vec()
    }

    /// Fan out a POST request to target peer nodes and collect responses.
    ///
    /// - Sends the serialized request body to `{peer_url}{path}` with X-Chronik-Depth: 1
    /// - All peer requests run in parallel via tokio::spawn
    /// - Returns both the responses and the peers that did not answer
    ///
    /// The caller is handed the failures because only the caller knows what a
    /// missing peer costs. Issue #57: this used to return just the responses,
    /// so a peer that timed out, refused, or sent something unparseable was
    /// logged at `warn` and dropped, and the merge then summed whatever was
    /// left. `SELECT COUNT(*)` came back **0 with HTTP 200** on a loaded
    /// cluster, non-converging, indistinguishable from an empty topic. A
    /// relevance-ranked search can honestly serve a partial answer and say so;
    /// an aggregate cannot.
    pub async fn fan_out_post<Req, Resp>(
        &self,
        path: &str,
        request_body: &Req,
        target_nodes: &[PeerNode],
    ) -> FanOut<Resp>
    where
        Req: serde::Serialize + Send + Sync,
        Resp: serde::de::DeserializeOwned + Send + 'static,
    {
        if target_nodes.is_empty() {
            return FanOut::default();
        }

        let body = match serde_json::to_vec(request_body) {
            Ok(b) => b,
            Err(e) => {
                warn!(error = %e, "Failed to serialize fan-out request body");
                // Nothing was asked of anyone, so every peer counts as failed:
                // reporting zero failures here would tell the caller the
                // cluster agreed with a local-only answer.
                return FanOut {
                    responses: Vec::new(),
                    failures: target_nodes
                        .iter()
                        .map(|p| PeerFailure {
                            node_id: p.node_id,
                            reason: format!("request body could not be serialized: {e}"),
                        })
                        .collect(),
                };
            }
        };

        let mut handles = Vec::with_capacity(target_nodes.len());

        for peer in target_nodes {
            let url = format!("{}{}", peer.url, path);
            let client = self.client.clone();
            let body = body.clone();
            let peer_id = peer.node_id;

            let handle =
                tokio::spawn(async move { post_json::<Resp>(&client, url, body, peer_id, &[]).await });

            handles.push((peer.node_id, handle));
        }

        let mut out = FanOut {
            responses: Vec::with_capacity(handles.len()),
            failures: Vec::new(),
        };
        for (node_id, handle) in handles {
            match handle.await {
                Ok(Ok(resp)) => out.responses.push(resp),
                Ok(Err(reason)) => out.failures.push(PeerFailure { node_id, reason }),
                Err(e) => {
                    // A panicked task is still a peer that did not answer. It
                    // was previously logged and forgotten, which is the same
                    // silent under-count as a timeout.
                    warn!(node_id, error = %e, "Peer task panicked");
                    out.failures.push(PeerFailure {
                        node_id,
                        reason: format!("the task querying this peer panicked: {e}"),
                    });
                }
            }
        }

        out
    }
}

/// POST a JSON body to a peer, marked as forwarded (so it answers alone), and
/// parse its JSON answer; any failure as the reason it gives.
async fn post_json<Resp>(
    client: &Client,
    url: String,
    body: Vec<u8>,
    peer_id: u64,
    headers: &[(&str, &str)],
) -> Result<Resp, String>
where
    Resp: serde::de::DeserializeOwned,
{
    let start = Instant::now();
    let mut request = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header(DEPTH_HEADER, "1");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    match request.body(body).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<Resp>().await {
            Ok(parsed) => {
                debug!(
                    peer_id = peer_id,
                    url = %url,
                    latency_ms = start.elapsed().as_millis(),
                    "Peer response received"
                );
                Ok(parsed)
            }
            Err(e) => {
                warn!(peer_id = peer_id, url = %url, error = %e, "Failed to parse peer response");
                Err(format!("response could not be parsed: {e}"))
            }
        },
        Ok(resp) => {
            let status = resp.status();
            warn!(peer_id = peer_id, url = %url, status = %status, "Peer returned error");
            Err(format!("peer returned HTTP {status}"))
        }
        Err(e) => {
            warn!(peer_id = peer_id, url = %url, error = %e, "Peer request failed");
            Err(if e.is_timeout() {
                format!("peer did not answer within the query timeout: {e}")
            } else {
                format!("request failed: {e}")
            })
        }
    }
}

/// Why [`QueryRouter::post_peer`] has no answer.
#[derive(Debug)]
pub enum PeerAnswer {
    /// The peer answered with this error status and body.
    Status { status: u16, body: Vec<u8> },
    /// The peer could not be reached, or its answer read.
    Failed(String),
}

/// A peer that was asked and did not answer usefully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerFailure {
    pub node_id: u64,
    pub reason: String,
}

/// The outcome of a fan-out: what answered, and what did not.
///
/// Both halves matter. A caller that looks only at `responses` is back to the
/// behaviour that made `SELECT COUNT(*)` return 0 on a loaded cluster.
#[derive(Debug, Clone)]
pub struct FanOut<Resp> {
    pub responses: Vec<Resp>,
    pub failures: Vec<PeerFailure>,
}

impl<Resp> Default for FanOut<Resp> {
    fn default() -> Self {
        Self { responses: Vec::new(), failures: Vec::new() }
    }
}

impl<Resp> FanOut<Resp> {
    /// Whether every peer asked came back.
    pub fn is_complete(&self) -> bool {
        self.failures.is_empty()
    }

    /// `node_id: reason; node_id: reason` for an error message or a log line.
    pub fn failure_summary(&self) -> String {
        self.failures
            .iter()
            .map(|f| format!("node {}: {}", f.node_id, f.reason))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Split into the responses and the `node N: reason` lines, for a caller
    /// that serves a partial answer and reports which nodes are missing from it.
    pub fn into_parts(self) -> (Vec<Resp>, Vec<String>) {
        let notes = self
            .failures
            .iter()
            .map(|f| format!("node {}: {}", f.node_id, f.reason))
            .collect();
        (self.responses, notes)
    }
}

/// Record unanswered peers in the Elasticsearch `_shards` counters.
///
/// `merge_search_responses` sums `_shards` over the nodes that *replied*, so a
/// node that never answered left `failed` at zero and the response claimed every
/// shard succeeded. ES's own contract for a partial result is `_shards.failed`,
/// which is what a client checks, so that is what this sets.
pub fn note_unanswered_peers(resp: &mut chronik_search::api::SearchResponse, unanswered: usize) {
    if unanswered == 0 {
        return;
    }
    let missing = unanswered as u32;
    resp._shards.total = resp._shards.total.saturating_add(missing);
    resp._shards.failed = resp._shards.failed.saturating_add(missing);
    // The missing nodes' records are not in the total either.
    resp.hits.total.relation = "gte".to_string();
}

// ============================================================================
// Merge Functions — one per response type
// ============================================================================

/// Merge VectorSearchResponse results from multiple nodes.
///
/// Strategy: dedup by (partition, offset), keep highest score, sort, truncate to k.
/// Sum total_vectors across all nodes.
pub fn merge_vector_responses(
    local: VectorSearchResponse,
    peers: Vec<VectorSearchResponse>,
    k: usize,
) -> VectorSearchResponse {
    let mut best: HashMap<(i32, i64), VectorSearchResultItem> = HashMap::new();
    let mut total_vectors = local.total_vectors;
    let mut any_reranked = local.reranked;
    let model = local.model.clone();
    let execution_time_ms = local.execution_time_ms;

    // Insert local results
    for item in local.results {
        let key = (item.partition, item.offset);
        best.entry(key)
            .and_modify(|existing| {
                if item.score > existing.score {
                    *existing = item.clone();
                }
            })
            .or_insert(item);
    }

    // Insert peer results
    for peer_resp in peers {
        total_vectors += peer_resp.total_vectors;
        any_reranked = any_reranked || peer_resp.reranked;
        for item in peer_resp.results {
            let key = (item.partition, item.offset);
            best.entry(key)
                .and_modify(|existing| {
                    if item.score > existing.score {
                        *existing = item.clone();
                    }
                })
                .or_insert(item);
        }
    }

    let mut merged: Vec<VectorSearchResultItem> = best.into_values().collect();
    merged.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    merged.truncate(k);

    VectorSearchResponse {
        count: merged.len(),
        results: merged,
        total_vectors,
        execution_time_ms,
        reranked: any_reranked,
        model,
        // The caller sets this: only it knows which peers it asked.
        incomplete_nodes: Vec::new(),
    }
}

/// Merge HybridSearchResponse results from multiple nodes.
///
/// Each node returns locally RRF-fused results. The coordinator deduplicates
/// by (partition, offset), keeps the highest score, sorts, and truncates.
pub fn merge_hybrid_responses(
    local: HybridSearchResponse,
    peers: Vec<HybridSearchResponse>,
    k: usize,
) -> HybridSearchResponse {
    let mut best: HashMap<(i32, i64), HybridSearchResultItem> = HashMap::new();
    let mut total_vector = local.vector_results_count;
    let mut total_text = local.text_results_count;
    let mut any_reranked = local.reranked;
    let model = local.model.clone();
    let execution_time_ms = local.execution_time_ms;

    for item in local.results {
        let key = (item.partition, item.offset);
        best.entry(key)
            .and_modify(|existing| {
                if item.score > existing.score {
                    *existing = item.clone();
                }
            })
            .or_insert(item);
    }

    for peer_resp in peers {
        total_vector += peer_resp.vector_results_count;
        total_text += peer_resp.text_results_count;
        any_reranked = any_reranked || peer_resp.reranked;
        for item in peer_resp.results {
            let key = (item.partition, item.offset);
            best.entry(key)
                .and_modify(|existing| {
                    if item.score > existing.score {
                        *existing = item.clone();
                    }
                })
                .or_insert(item);
        }
    }

    let mut merged: Vec<HybridSearchResultItem> = best.into_values().collect();
    merged.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    merged.truncate(k);

    HybridSearchResponse {
        count: merged.len(),
        results: merged,
        vector_results_count: total_vector,
        text_results_count: total_text,
        execution_time_ms,
        reranked: any_reranked,
        model,
        // The caller sets this: only it knows which peers it asked.
        incomplete_nodes: Vec::new(),
    }
}

/// Merge SqlResponse results from multiple nodes.
///
/// Strategy: union all rows, truncate to limit.
/// KNOWN LIMITATION: aggregation queries (COUNT, SUM, GROUP BY) return
/// per-node partial results and cannot be correctly merged by row union.
pub fn merge_sql_responses(
    local: SqlResponse,
    peers: Vec<SqlResponse>,
    limit: usize,
    post: &MergePlan,
) -> SqlResponse {
    // #42: a projection (e.g. SELECT *) fanned across nodes can return zero rows
    // on the coordinator when the matching partitions live on peers — leaving
    // local.columns empty even though the peer rows are fully keyed. Carry the
    // first non-empty column set (schema order preserved) so the merged response
    // always describes its rows, instead of `columns: []` with populated `rows`.
    let mut columns = local.columns.clone();
    let execution_time_ms = local.execution_time_ms;
    // A node whose own answer the row cap cut leaves rows out of the union
    // whatever its size (#225).
    let cut_on_a_node = local.truncated || peers.iter().any(|p| p.truncated);
    let mut all_rows = local.rows;

    for peer_resp in peers {
        if columns.is_empty() && !peer_resp.columns.is_empty() {
            columns = peer_resp.columns.clone();
        }
        all_rows.extend(peer_resp.rows);
    }

    // Finished across the union, before the transport cap: each node ordered
    // and limited only its own partitions, so this is where the query's own
    // clauses actually get applied (#55).
    finish_rows(&mut columns, &mut all_rows, post);

    let truncated = cut_on_a_node || all_rows.len() > limit;
    all_rows.truncate(limit);
    let row_count = all_rows.len();

    SqlResponse {
        columns,
        rows: all_rows,
        row_count,
        execution_time_ms,
        partial: false,
        incomplete_nodes: Vec::new(),
        truncated,
    }
}

/// How a fanned-out query's per-node results may be combined.
///
/// Concatenation is right for a projection — each node now serves a disjoint set
/// of partitions, so the rows do not overlap. It is **wrong** for an aggregate:
/// `SELECT COUNT(*)` fanned across three nodes returns three partial counts, and
/// concatenating them produces three rows where the caller asked for one number.
#[derive(Debug, PartialEq)]
pub enum SqlMerge {
    /// Rows from each node are disjoint; append them, then finish the query's
    /// `ORDER BY` / `LIMIT` over the combined rows.
    Concatenate(MergePlan),
    /// One row per node; combine column by column with these functions, in the
    /// order the columns appear.
    ScalarAggregate { how: Vec<AggMerge>, post: MergePlan },
    /// Grouped results: re-aggregate by group key across nodes. Runs parallel to
    /// the response columns — `None` is a group key, `Some(op)` an aggregate.
    GroupedAggregate {
        how: Vec<Option<AggMerge>>,
        post: MergePlan,
    },
    /// Cannot be combined without changing the query. Better to say so than to
    /// return a number that looks right.
    Unsupported(String),
}

/// How a fanned-out query is adapted for the nodes and finished afterwards.
///
/// Two halves of the same decision. `node_sql` is what every node runs — which
/// is not always what the caller wrote, because a clause the nodes apply to
/// their own partitions can be wrong there and right here: each node's `LIMIT 5`
/// is its own five rows, and its `OFFSET 10` skips its own ten. Those clauses
/// are removed before the query goes out and re-applied once, over the union.
///
/// The rest is what the coordinator still owes when the rows arrive. Sorting the
/// union and taking n is what makes `ORDER BY id DESC LIMIT 5` the answer —
/// without it, three nodes returned 15 rows whose first five were not the top
/// five (#55). Taking the top n from each node's own top n is sound: a row in
/// the global top n is in its own node's top n, so no candidate is missing.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MergePlan {
    /// SQL for the nodes to run instead of the caller's, when they differ.
    pub node_sql: Option<String>,
    /// Output columns to sort by, outermost first. Empty means the query did
    /// not ask for an order.
    pub order_by: Vec<OrderKey>,
    /// The query's own `OFFSET`, applied once over the combined rows.
    pub offset: Option<usize>,
    /// The query's own `LIMIT`, applied once over the combined rows.
    pub limit: Option<usize>,
    /// AVG columns the nodes were asked for as a sum and a count, to divide
    /// once the partials are combined.
    pub derived: Vec<DerivedColumn>,
    /// A HAVING to apply to the combined groups, which the nodes did not run.
    pub having: Option<Predicate>,
    /// A COUNT(DISTINCT) rebuilt from the values the nodes returned.
    pub distinct_count: Option<DistinctCount>,
    /// A quantile rebuilt from the value counts the nodes returned.
    pub quantile: Option<QuantileColumn>,
    /// SQL the coordinator runs over the merged rows to rebuild the shape the
    /// nodes could not be asked for.
    pub finish_sql: Option<String>,
}

impl MergePlan {
    /// How many rows each node must be allowed to return for this merge to be
    /// exact, given the cap the response itself is held to.
    ///
    /// The node query asks for `offset + limit` candidates, which is all the
    /// merge can need — but a node cuts its reply to the cap *after* running
    /// the query, so a cap below that figure throws away candidates the page
    /// is made of. `LIMIT 3 OFFSET 3` over nodes capped at 4 returned
    /// `27, 20, 19` where the answer was `27, 26, 25`: the node holding 26 and
    /// 25 had offered them and had them cut off.
    ///
    /// The response cap is untouched by this — it still bounds what is sent
    /// back. This only widens what the nodes may contribute to the merge.
    pub fn node_fetch_rows(&self, response_limit: usize) -> usize {
        match self.limit {
            Some(limit) => {
                response_limit.max(limit.saturating_add(self.offset.unwrap_or(0)))
            }
            None => response_limit,
        }
    }
}

/// One `ORDER BY` term, resolved to the name of a column in the response.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderKey {
    pub column: String,
    pub descending: bool,
    pub nulls_first: bool,
}

/// How one aggregate column combines across nodes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AggMerge {
    Sum,
    Min,
    Max,
    /// An aggregate's accumulator state (`__chronik_partial_<f>`): the states
    /// are merged by the aggregate's own accumulator (#213).
    State,
}

/// Every aggregate the query engine can evaluate, lower-cased, aliases included.
///
/// Read from DataFusion's own registry rather than kept by hand. The previous
/// matcher recognised four names and treated every other function as a row-wise
/// expression, so `median`, `stddev`, `approx_percentile_cont`, `array_agg` and
/// the rest were fanned out and their per-node results simply concatenated —
/// three rows where the caller asked for one number, returned as `200 OK`
/// (issue #55). A hand-kept list is how that happens again the next time
/// DataFusion gains an aggregate.
fn aggregate_function_names() -> &'static std::collections::HashSet<String> {
    static NAMES: std::sync::OnceLock<std::collections::HashSet<String>> =
        std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        use chronik_columnar::datafusion::functions_aggregate::all_default_aggregate_functions;
        let mut set = std::collections::HashSet::new();
        for f in all_default_aggregate_functions() {
            set.insert(f.name().to_ascii_lowercase());
            for alias in f.aliases() {
                set.insert(alias.to_ascii_lowercase());
            }
        }
        set
    })
}

/// What one projected column needs from the merge.
#[derive(Debug, Clone, PartialEq)]
enum ColumnMerge {
    /// Carries no aggregate: a group key, or an ordinary projected value.
    RowWise,
    /// A whole-column aggregate that combines exactly across disjoint inputs.
    Mergeable(AggMerge),
    /// `AVG(expr)`. Not combinable from per-node derived, but exactly
    /// recoverable if the nodes are asked for `SUM(expr)` and `COUNT(expr)`
    /// instead and the division is done once, here. Carries the argument so the
    /// projection can be rewritten.
    Derived(Derived, String),
    /// `COUNT(DISTINCT expr)`. Rebuilt by collecting the distinct values
    /// themselves and counting them once combined. Carries the argument.
    DistinctCount(String),
    /// An expression with aggregates inside it: the aggregates are projected
    /// for the nodes and the shape around them is rebuilt by the engine here.
    Computed {
        rewritten: String,
        inner: Vec<String>,
    },
    /// `median(x)` or `percentile_cont(x, q)`. Rebuilt from how often each
    /// value occurs. Carries the argument and the fraction.
    Quantile(String, f64),
    /// An aggregate computed in two phases (`approx_distinct`,
    /// `approx_percentile_cont`, `approx_median`, `first_value`,
    /// `last_value`): the nodes return its accumulator's state, the
    /// coordinator merges the states and evaluates them once (#213). Carries
    /// the call the nodes run instead.
    State(String),
    /// Anything else, with the reason to hand back to the caller.
    Refuse(String),
}

/// Classify one projected expression for merging.
///
/// The rule is deliberately narrow: a column merges only when the expression is
/// *exactly* one mergeable aggregate. An aggregate buried inside arithmetic or
/// another call cannot be merged from its per-node results — `SUM(x)*2` fanned
/// across three nodes gives three doubled partials, and no combination of them
/// recovers the answer without re-deriving it from `SUM(x)` first.
fn classify_projection(expr: &SqlExprRef<'_>) -> ColumnMerge {
    use chronik_columnar::datafusion::sql::sqlparser::ast::Expr as SqlExpr;

    let calls = scan_aggregate_calls(expr.0);
    if calls.is_empty() {
        return ColumnMerge::RowWise;
    }

    if let Some(AggCall::Window(name)) = calls.iter().find(|c| matches!(c, AggCall::Window(_))) {
        return ColumnMerge::Refuse(format!(
            "{name}() OVER (...) is evaluated over one node's partitions only, so every node \
             restarts the window — ROW_NUMBER() returns 1, 2, 3 once per node."
        ));
    }

    // More than one aggregate in a column is no harder than one: each is asked
    // for separately and the expression joining them is applied to the combined
    // values. `SUM(x)/COUNT(x)` is exactly this, and it is what the old AVG
    // refusal used to recommend.

    // Exactly one aggregate. It has to *be* the column, not sit inside it.
    match expr.0 {
        SqlExpr::Function(f) if f.over.is_none() && is_aggregate_call(f) => {
            let name = function_bare_name(f);
            if function_is_distinct(f) {
                // A distinct count cannot be added up — a value held by two
                // nodes would count twice — but it can be rebuilt: ask the nodes
                // for their distinct values, combine those, and count what is
                // left. That moves values rather than a number, so it only works
                // while they fit in one response; the merge checks.
                if name == "count" {
                    return match single_argument(f) {
                        Some(arg) => ColumnMerge::DistinctCount(arg),
                        None => ColumnMerge::Refuse(
                            "COUNT(DISTINCT ...) needs a single argument to collect across nodes."
                                .to_string(),
                        ),
                    };
                }
                return ColumnMerge::Refuse(format!(
                    "{name}(DISTINCT ...) cannot be merged across nodes: each node de-duplicates \
                     only its own partitions, so a value held by two nodes is counted twice."
                ));
            }
            // Sketches and orderings: the nodes return the accumulator's state
            // and the coordinator finishes it, as DataFusion does across the
            // partitions of one query (#213).
            if let Some(partial) = chronik_columnar::partial_agg::partial_name(&name) {
                let mut call = f.clone();
                call.name = chronik_columnar::datafusion::sql::sqlparser::ast::ObjectName::from(vec![
                    chronik_columnar::datafusion::sql::sqlparser::ast::Ident::new(partial),
                ]);
                return ColumnMerge::State(SqlExpr::Function(call).to_string());
            }
            match name.as_str() {
                "count" | "sum" => ColumnMerge::Mergeable(AggMerge::Sum),
                "min" => ColumnMerge::Mergeable(AggMerge::Min),
                "max" => ColumnMerge::Mergeable(AggMerge::Max),
                // Each of these is a fixed formula over running totals, so the
                // nodes are asked for the totals and the formula is applied once.
                "avg" | "mean" => derived_column(f, name.as_str(), Derived::Average),
                "var" | "var_samp" | "var_sample" => {
                    derived_column(f, name.as_str(), Derived::VarSample)
                }
                "var_pop" | "var_population" => {
                    derived_column(f, name.as_str(), Derived::VarPopulation)
                }
                "stddev" | "stddev_samp" => derived_column(f, name.as_str(), Derived::StddevSample),
                "stddev_pop" => derived_column(f, name.as_str(), Derived::StddevPopulation),
                // A quantile is not derivable from per-node quantiles, but it is
                // derivable from how often each value occurs — and that is just
                // counts, which do merge.
                "median" => match single_argument(f) {
                    Some(arg) => ColumnMerge::Quantile(arg, 0.5),
                    None => ColumnMerge::Refuse(
                        "median needs a single argument to count across nodes.".to_string(),
                    ),
                },
                "percentile_cont" => match quantile_arguments(f) {
                    Some((arg, q)) => ColumnMerge::Quantile(arg, q),
                    None => ColumnMerge::Refuse(format!(
                        "{name} can be merged across nodes only as {name}(column, <literal \
                         fraction>): the fraction has to be known here to pick the value out of \
                         the combined counts."
                    )),
                },
                other => ColumnMerge::Refuse(format!(
                    "{other}(...) cannot be merged across nodes: it is not derivable from the \
                     per-node results, which would otherwise be returned one row per node."
                )),
            }
        }
        // An aggregate inside an expression cannot be merged from the wrapped
        // per-node values — the wrapping was already applied to each partial —
        // but the aggregates it is built from can be. So the nodes are asked for
        // those, and the wrapping is applied once, here, by the query engine
        // itself rather than by an evaluator written for the purpose.
        other => match detach_aggregates(other) {
            Some((rewritten, inner)) => ColumnMerge::Computed { rewritten, inner },
            None => ColumnMerge::Refuse(
                "an aggregate wrapped in an expression cannot be merged across nodes: the \
                 wrapping was already applied to each node's partial, and this expression is \
                 not one the coordinator can re-apply. Project the bare aggregate and apply \
                 the expression in the client."
                    .to_string(),
            ),
        },
    }
}

/// Pull the aggregates out of an expression, leaving a column reference behind.
///
/// `ROUND(AVG(x), 2)` becomes `ROUND(<name>, 2)` plus the `AVG(x)` that has to
/// be computed first. The nodes are then asked only for things that merge, and
/// the shape around them is rebuilt afterwards from the combined values.
fn detach_aggregates(
    expr: &chronik_columnar::datafusion::sql::sqlparser::ast::Expr,
) -> Option<(String, Vec<String>)> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        visit_expressions_mut, Expr as SqlExpr, Ident,
    };
    use std::ops::ControlFlow;

    let mut rewritten = expr.clone();
    let mut inner: Vec<String> = Vec::new();

    let _: ControlFlow<()> = visit_expressions_mut(&mut rewritten, |e| {
        if let SqlExpr::Function(f) = e {
            if f.over.is_none() && is_aggregate_call(f) {
                let name = format!("__chronik_detached_{}__", inner.len());
                inner.push(e.to_string());
                *e = SqlExpr::Identifier(Ident::new(name));
            }
        }
        ControlFlow::Continue(())
    });

    (!inner.is_empty()).then(|| (rewritten.to_string(), inner))
}

/// Project the running totals an `AVG` or a variance is rebuilt from.
///
/// Shared by the two places that need it — a column that *is* one of these, and
/// one that has one buried inside an expression — so the two cannot drift. They
/// did: the second path used to pass the aggregate through to the nodes
/// untouched, which turned each node's own average into a group key.
fn emit_derived_helpers(
    projection: &mut Vec<chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem>,
    how: &mut Vec<Option<AggMerge>>,
    derived: &mut Vec<DerivedColumn>,
    output: &str,
    kind: Derived,
    arg: &str,
) -> Result<(), String> {
    let sum = format!("__chronik_sum_{}", derived.len());
    let count = format!("__chronik_count_{}", derived.len());
    projection.push(parse_projection_item(&format!("SUM({arg})"), &sum)?);
    projection.push(parse_projection_item(&format!("COUNT({arg})"), &count)?);
    how.push(Some(AggMerge::Sum));
    how.push(Some(AggMerge::Sum));

    let sum_sq = kind
        .needs_squares()
        .then(|| format!("__chronik_sumsq_{}", derived.len()));
    if let Some(name) = sum_sq.as_ref() {
        projection.push(parse_projection_item(
            &format!("SUM(({arg}) * ({arg}))"),
            name,
        )?);
        how.push(Some(AggMerge::Sum));
    }

    derived.push(DerivedColumn {
        output: output.to_string(),
        kind,
        sum,
        count,
        sum_sq,
    });
    Ok(())
}
/// Project an aggregate's state in place of its value (#213): the nodes run
/// `call` (a `__chronik_partial_<f>`), the merge combines the states and the
/// finish evaluates them under `output`.
fn emit_state_helper(
    projection: &mut Vec<chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem>,
    how: &mut Vec<Option<AggMerge>>,
    derived: &mut Vec<DerivedColumn>,
    output: &str,
    call: &str,
) -> Result<(), String> {
    let helper = format!("__chronik_state_{}", derived.len());
    projection.push(parse_projection_item(call, &helper)?);
    how.push(Some(AggMerge::State));
    derived.push(DerivedColumn {
        output: output.to_string(),
        kind: Derived::State,
        sum: helper,
        count: String::new(),
        sum_sq: None,
    });
    Ok(())
}

/// The SQL sent to each node, how to merge each column, the derived columns,
/// and the SQL the coordinator runs over the merged rows.
type RewrittenAggregate = (String, Vec<Option<AggMerge>>, Vec<DerivedColumn>, String);

/// Plan the columns whose shape has to be rebuilt after the merge.
///
/// Each aggregate that was buried inside an expression is projected on its own
/// so the nodes return something that merges, and the expression is kept aside
/// to be applied to the combined values.
///
/// The classification of each detached aggregate goes through exactly the same
/// path as a top-level one, so an `AVG` inside a `ROUND` is still carried as a
/// sum and a count rather than being averaged per node.
fn plan_computed(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
    select: &chronik_columnar::datafusion::sql::sqlparser::ast::Select,
    columns: &[ColumnMerge],
) -> Result<RewrittenAggregate, String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem;

    let mut projection = Vec::new();
    let mut how: Vec<Option<AggMerge>> = Vec::new();
    let mut derived = Vec::new();
    // What the coordinator projects from the merged rows, in the caller's order.
    let mut finish_projection: Vec<String> = Vec::new();

    for (idx, (item, class)) in select.projection.iter().zip(columns).enumerate() {
        let name = match item {
            SelectItem::ExprWithAlias { alias, .. } => alias.value.clone(),
            SelectItem::UnnamedExpr(expr) => expr.to_string(),
            _ => return Err(UNREWRITABLE.to_string()),
        };

        let ColumnMerge::Computed { rewritten, inner } = class else {
            match class {
                // A group key, or an aggregate that merges as it stands: the
                // nodes project it unchanged and the coordinator passes it on.
                ColumnMerge::RowWise => {
                    projection.push(item.clone());
                    how.push(None);
                }
                ColumnMerge::Mergeable(op) => {
                    projection.push(item.clone());
                    how.push(Some(*op));
                }
                // An AVG or a variance beside a computed column still has to be
                // taken apart. Passing it through would have sent `AVG(x)` to
                // the nodes and then treated each node's own average as a group
                // key of its own — one row per node, quietly.
                ColumnMerge::Derived(kind, arg) => {
                    emit_derived_helpers(
                        &mut projection,
                        &mut how,
                        &mut derived,
                        &name,
                        *kind,
                        arg,
                    )?;
                }
                ColumnMerge::State(call) => {
                    emit_state_helper(&mut projection, &mut how, &mut derived, &name, call)?;
                }
                // These rewrite the query into something of a different shape —
                // a frequency table, or de-duplicated values — which cannot be
                // the same query as one carrying a computed column.
                ColumnMerge::Quantile(..) | ColumnMerge::DistinctCount(_) => {
                    return Err(
                        "a quantile or a distinct count cannot be merged across nodes in \
                                the same query as an aggregate wrapped in an expression: the two \
                                need the nodes to return different shapes. Ask for them \
                                separately."
                            .to_string(),
                    )
                }
                ColumnMerge::Refuse(why) => return Err(why.clone()),
                ColumnMerge::Computed { .. } => unreachable!("handled by the outer pattern"),
            }
            finish_projection.push(format!("{} AS {}", quote_ident(&name), quote_ident(&name)));
            continue;
        };

        // Name the detached aggregates apart per column, so two columns that
        // each contain `SUM(x)` do not collide on one helper.
        let mut expression = rewritten.clone();
        for (slot, aggregate) in inner.iter().enumerate() {
            let placeholder = format!("__chronik_detached_{slot}__");
            let helper = format!("__chronik_inner_{idx}_{slot}");
            expression = expression.replace(&placeholder, &helper);

            match classify_projection(&SqlExprRef(&parse_expression(aggregate)?)) {
                ColumnMerge::Mergeable(op) => {
                    projection.push(parse_projection_item(aggregate, &helper)?);
                    how.push(Some(op));
                }
                ColumnMerge::Derived(kind, arg) => emit_derived_helpers(
                    &mut projection,
                    &mut how,
                    &mut derived,
                    &helper,
                    kind,
                    &arg,
                )?,
                ColumnMerge::State(call) => {
                    emit_state_helper(&mut projection, &mut how, &mut derived, &helper, &call)?
                }
                ColumnMerge::Refuse(why) => return Err(why),
                _ => {
                    return Err(format!(
                        "{aggregate} cannot be merged across nodes inside an expression."
                    ))
                }
            }
        }

        finish_projection.push(format!("{expression} AS {}", quote_ident(&name)));
    }

    let node_sql =
        sql_with_projection(query, projection, false).ok_or_else(|| UNREWRITABLE.to_string())?;
    let finish_sql = format!(
        "SELECT {} FROM {MERGED_TABLE}",
        finish_projection.join(", ")
    );
    Ok((node_sql, how, derived, finish_sql))
}

/// The name the merged rows are registered under while the coordinator finishes
/// the query over them.
pub const MERGED_TABLE: &str = "__chronik_merged";

/// Quote an identifier so a generated column name cannot be read as syntax.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Parse a bare expression from its SQL text.
fn parse_expression(
    text: &str,
) -> Result<chronik_columnar::datafusion::sql::sqlparser::ast::Expr, String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem;
    match parse_projection_item(text, "__chronik_expr")? {
        SelectItem::ExprWithAlias { expr, .. } => Ok(expr),
        _ => Err(UNREWRITABLE.to_string()),
    }
}
/// Plan a quantile, which the nodes answer as a frequency table.
///
/// `SELECT k, median(x) AS m FROM t GROUP BY k` becomes
/// `SELECT k, x AS <value>, COUNT(*) AS <count> FROM t GROUP BY k, x`: every
/// node says how often it holds each value, the counts are summed per value by
/// the ordinary group merge, and the quantile is read off the total here.
fn plan_quantile(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
    select: &chronik_columnar::datafusion::sql::sqlparser::ast::Select,
    columns: &[ColumnMerge],
) -> Result<(String, Vec<Option<AggMerge>>, QuantileColumn), String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{GroupByExpr, SelectItem, SetExpr};

    if columns
        .iter()
        .filter(|c| matches!(c, ColumnMerge::Quantile(..)))
        .count()
        > 1
    {
        return Err(
            "only one quantile can be merged across nodes at a time: each one needs the \
                    counts of its own column. Ask for them one query at a time."
                .to_string(),
        );
    }
    if columns
        .iter()
        .any(|c| matches!(c, ColumnMerge::Mergeable(_) | ColumnMerge::Derived(..) | ColumnMerge::State(_)))
    {
        return Err(
            "a quantile cannot be merged across nodes alongside another aggregate: the \
                    nodes return a count per value, and the other aggregate would be computed \
                    over those rather than over the rows."
                .to_string(),
        );
    }
    // A distinct count is neither of those, and fell through this check to be
    // treated as a group key — which put `COUNT(DISTINCT x)` into the nodes'
    // GROUP BY and made them reject the query with a message about the rewrite
    // rather than about what was asked.
    if columns
        .iter()
        .any(|c| matches!(c, ColumnMerge::DistinctCount(_)))
    {
        return Err(
            "a quantile and a COUNT(DISTINCT ...) cannot be merged across nodes in the \
                    same query: one needs a count per value from the nodes and the other needs \
                    the values themselves. Ask for them separately."
                .to_string(),
        );
    }

    let mut projection = Vec::with_capacity(select.projection.len() + 1);
    let mut how = Vec::with_capacity(select.projection.len() + 1);
    let mut group_by = Vec::new();
    let mut keys = Vec::new();
    let mut spec = None;

    for (idx, (item, class)) in select.projection.iter().zip(columns).enumerate() {
        match class {
            ColumnMerge::Quantile(arg, fraction) => {
                // Named by `alias_bare_projection` if the caller left it out,
                // so this is a guard rather than the common path.
                let SelectItem::ExprWithAlias { alias, .. } = item else {
                    return Err(
                        "a quantile has to be given a name to be merged across nodes, \
                                because the nodes are asked for value counts instead. Write \
                                median(x) AS median_x."
                            .to_string(),
                    );
                };
                let value = format!("__chronik_q_value_{idx}");
                let count = format!("__chronik_q_count_{idx}");
                projection.push(parse_projection_item(arg, &value)?);
                projection.push(parse_projection_item("COUNT(*)", &count)?);
                how.push(None); // the value is a key of the merge
                how.push(Some(AggMerge::Sum)); // its count is what combines
                group_by.push(parse_group_by_expr(arg)?);
                spec = Some(QuantileColumn {
                    output: alias.value.clone(),
                    value,
                    count,
                    keys: Vec::new(),
                    fraction: *fraction,
                });
            }
            _ => {
                let (name, expr) = match item {
                    SelectItem::ExprWithAlias { alias, expr } => (alias.value.clone(), expr),
                    SelectItem::UnnamedExpr(expr) => (expr.to_string(), expr),
                    _ => return Err(UNREWRITABLE.to_string()),
                };
                keys.push(name);
                group_by.push(expr.clone());
                projection.push(item.clone());
                how.push(None);
            }
        }
    }

    let mut spec = spec.ok_or_else(|| UNREWRITABLE.to_string())?;
    spec.keys = keys;

    let mut rewritten = query.clone();
    rewritten.order_by = None;
    rewritten.limit_clause = None;
    strip_having(&mut rewritten);
    let SetExpr::Select(inner) = rewritten.body.as_mut() else {
        return Err(UNREWRITABLE.to_string());
    };
    inner.projection = projection;
    // Grouped by the caller's keys *and* the value, which is what turns the
    // query into a frequency table.
    inner.group_by = GroupByExpr::Expressions(group_by, Vec::new());

    Ok((rewritten.to_string(), how, spec))
}

/// Parse one GROUP BY term from its SQL text.
fn parse_group_by_expr(
    expr: &str,
) -> Result<chronik_columnar::datafusion::sql::sqlparser::ast::Expr, String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem;
    match parse_projection_item(expr, "__chronik_group")? {
        SelectItem::ExprWithAlias { expr, .. } => Ok(expr),
        _ => Err(UNREWRITABLE.to_string()),
    }
}
/// Plan a `COUNT(DISTINCT x)`, which is answered by moving values rather than
/// counts and so rewrites the query more heavily than the others.
///
/// `SELECT k, COUNT(DISTINCT x) AS c FROM t GROUP BY k` becomes
/// `SELECT DISTINCT k, x AS <helper> FROM t`: every node returns the pairs it
/// holds, the union is de-duplicated by the ordinary group merge, and the
/// counting happens here.
fn plan_distinct_count(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
    select: &chronik_columnar::datafusion::sql::sqlparser::ast::Select,
    columns: &[ColumnMerge],
) -> Result<(String, Vec<Option<AggMerge>>, DistinctCount), String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        Distinct, GroupByExpr, SelectItem, SetExpr,
    };

    // One at a time: two of them would need the values paired up, and every
    // pair of one value with another is a different question from counting
    // either of them.
    if columns
        .iter()
        .filter(|c| matches!(c, ColumnMerge::DistinctCount(_)))
        .count()
        > 1
    {
        return Err(
            "only one COUNT(DISTINCT ...) can be merged across nodes at a time; ask for \
                    them one query at a time."
                .to_string(),
        );
    }

    // Anything else aggregated alongside it would be computed over the
    // de-duplicated values rather than the rows.
    if columns
        .iter()
        .any(|c| matches!(c, ColumnMerge::Mergeable(_) | ColumnMerge::Derived(..) | ColumnMerge::State(_)))
    {
        return Err(
            "COUNT(DISTINCT ...) cannot be merged across nodes alongside another \
                    aggregate: the nodes return their distinct values, and the other aggregate \
                    would be computed over those rather than over the rows."
                .to_string(),
        );
    }

    let mut projection = Vec::with_capacity(select.projection.len());
    let mut how = Vec::with_capacity(select.projection.len());
    let mut keys = Vec::new();
    let mut spec = None;

    for (idx, (item, class)) in select.projection.iter().zip(columns).enumerate() {
        match class {
            ColumnMerge::DistinctCount(arg) => {
                // Named by `alias_bare_projection` if the caller left it out,
                // so this is a guard rather than the common path.
                let SelectItem::ExprWithAlias { alias, .. } = item else {
                    return Err(
                        "COUNT(DISTINCT ...) has to be given a name to be merged across \
                                nodes, because the nodes are asked for the values instead. Write \
                                COUNT(DISTINCT x) AS distinct_x."
                            .to_string(),
                    );
                };
                let value = format!("__chronik_distinct_{idx}");
                projection.push(parse_projection_item(arg, &value)?);
                how.push(None); // a key of the de-duplicating merge, not an aggregate
                spec = Some(DistinctCount {
                    output: alias.value.clone(),
                    value,
                    keys: Vec::new(),
                });
            }
            _ => {
                let name = match item {
                    SelectItem::ExprWithAlias { alias, .. } => alias.value.clone(),
                    SelectItem::UnnamedExpr(expr) => expr.to_string(),
                    _ => return Err(UNREWRITABLE.to_string()),
                };
                keys.push(name);
                projection.push(item.clone());
                how.push(None);
            }
        }
    }

    let mut spec = spec.ok_or_else(|| UNREWRITABLE.to_string())?;
    spec.keys = keys;

    // The nodes de-duplicate their own rows; the merge de-duplicates across
    // them. The grouping is gone because the counting has moved here.
    let mut rewritten = query.clone();
    rewritten.order_by = None;
    rewritten.limit_clause = None;
    strip_having(&mut rewritten);
    let SetExpr::Select(inner) = rewritten.body.as_mut() else {
        return Err(UNREWRITABLE.to_string());
    };
    inner.projection = projection;
    inner.distinct = Some(Distinct::Distinct);
    inner.group_by = GroupByExpr::Expressions(Vec::new(), Vec::new());

    Ok((rewritten.to_string(), how, spec))
}
/// Rewrite the projection so the nodes return what an AVG can be rebuilt from.
///
/// `AVG(x) AS a` becomes `SUM(x) AS <helper>, COUNT(x) AS <helper>`; the two
/// helpers merge by summing, and the division happens once over the totals.
/// Everything else is passed through untouched.
///
/// Returns the new projection, the merge op per resulting column, and the
/// derived to finish afterwards.
#[allow(clippy::type_complexity)]
fn rewrite_projection_for_derived(
    select: &chronik_columnar::datafusion::sql::sqlparser::ast::Select,
    columns: &[ColumnMerge],
) -> Result<
    (
        Vec<chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem>,
        Vec<Option<AggMerge>>,
        Vec<DerivedColumn>,
    ),
    String,
> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem;

    let mut projection = Vec::with_capacity(select.projection.len());
    let mut how = Vec::with_capacity(select.projection.len());
    let mut derived = Vec::new();

    for (idx, (item, class)) in select.projection.iter().zip(columns).enumerate() {
        if let ColumnMerge::State(call) = class {
            // Named by `alias_bare_projection` before this runs, as a derived
            // column is.
            let SelectItem::ExprWithAlias { alias, .. } = item else {
                return Err(
                    "this aggregate has to be given a name to be merged across nodes, because \
                     the nodes are asked for its state instead. Write approx_distinct(x) AS n."
                        .to_string(),
                );
            };
            emit_state_helper(&mut projection, &mut how, &mut derived, &alias.value, call)?;
            continue;
        }
        let ColumnMerge::Derived(kind, arg) = class else {
            projection.push(item.clone());
            how.push(match class {
                ColumnMerge::Mergeable(op) => Some(*op),
                _ => None,
            });
            continue;
        };

        // The response has to describe the query the caller wrote, and without
        // an alias there is no name to put the average back under — the engine
        // would have generated one from an expression that is no longer there.
        //
        // `alias_bare_projection` supplies that name before this runs, so this
        // is a guard on the planner rather than something a caller can hit by
        // leaving the alias out.
        let SelectItem::ExprWithAlias { alias, .. } = item else {
            return Err(
                "this aggregate has to be given a name to be merged across nodes, because the \
                 nodes are asked for the totals it is built from instead. Write AVG(x) AS \
                 avg_x."
                    .to_string(),
            );
        };

        let sum = format!("__chronik_sum_{idx}");
        let count = format!("__chronik_count_{idx}");
        projection.push(parse_projection_item(&format!("SUM({arg})"), &sum)?);
        projection.push(parse_projection_item(&format!("COUNT({arg})"), &count)?);
        how.push(Some(AggMerge::Sum));
        how.push(Some(AggMerge::Sum));

        // A variance also needs the squares. Summing them is exact and needs no
        // second pass: the nodes never have to see each other's rows.
        let sum_sq = kind
            .needs_squares()
            .then(|| format!("__chronik_sumsq_{idx}"));
        if let Some(name) = sum_sq.as_ref() {
            projection.push(parse_projection_item(
                &format!("SUM(({arg}) * ({arg}))"),
                name,
            )?);
            how.push(Some(AggMerge::Sum));
        }

        derived.push(DerivedColumn {
            output: alias.value.clone(),
            kind: *kind,
            sum,
            count,
            sum_sq,
        });
    }

    Ok((projection, how, derived))
}

/// Build one `SELECT` item by parsing it, rather than assembling the AST by
/// hand: the parser is the thing that decides what these nodes look like.
fn parse_projection_item(
    expr: &str,
    alias: &str,
) -> Result<chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem, String> {
    use chronik_columnar::datafusion::sql::parser::{DFParser, Statement};
    use chronik_columnar::datafusion::sql::sqlparser::ast::{SetExpr, Statement as AstStatement};

    let sql = format!("SELECT {expr} AS {alias} FROM __chronik_rewrite");
    let statements =
        DFParser::parse_sql(&sql).map_err(|e| format!("could not rewrite AVG: {e}"))?;
    let Some(Statement::Statement(ast)) = statements.front() else {
        return Err("could not rewrite AVG".to_string());
    };
    let AstStatement::Query(query) = ast.as_ref() else {
        return Err("could not rewrite AVG".to_string());
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Err("could not rewrite AVG".to_string());
    };
    select
        .projection
        .first()
        .cloned()
        .ok_or_else(|| "could not rewrite AVG".to_string())
}

/// The caller's query with a replacement projection and no ordering clauses.
///
/// `keep_order` has the same meaning as in [`sql_without_ordering`].
fn sql_with_projection(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
    projection: Vec<chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem>,
    keep_order: bool,
) -> Option<String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::SetExpr;

    let mut rewritten = query.clone();
    if !keep_order {
        rewritten.order_by = None;
    }
    rewritten.limit_clause = None;
    strip_having(&mut rewritten);
    let SetExpr::Select(select) = rewritten.body.as_mut() else {
        return None;
    };
    select.projection = projection;
    Some(rewritten.to_string())
}

/// Classify a function whose value is a formula over running totals.
fn derived_column(
    f: &chronik_columnar::datafusion::sql::sqlparser::ast::Function,
    name: &str,
    kind: Derived,
) -> ColumnMerge {
    match single_argument(f) {
        Some(arg) => ColumnMerge::Derived(kind, arg),
        // `AVG(*)` and the like: nothing to total up.
        None => ColumnMerge::Refuse(format!(
            "{name} cannot be merged across nodes unless it has a single argument, which is \
             what the nodes are asked to total."
        )),
    }
}
/// The single argument of a function call, rendered back to SQL.
fn single_argument(
    f: &chronik_columnar::datafusion::sql::sqlparser::ast::Function,
) -> Option<String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        FunctionArg, FunctionArgExpr, FunctionArguments,
    };
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    if list.args.len() != 1 {
        return None;
    }
    match &list.args[0] {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e.to_string()),
        FunctionArg::Named {
            arg: FunctionArgExpr::Expr(e),
            ..
        } => Some(e.to_string()),
        _ => None,
    }
}

/// The column and the fraction of a `percentile_cont(x, 0.95)` call.
fn quantile_arguments(
    f: &chronik_columnar::datafusion::sql::sqlparser::ast::Function,
) -> Option<(String, f64)> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        FunctionArg, FunctionArgExpr, FunctionArguments,
    };
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    if list.args.len() != 2 {
        return None;
    }
    let expr_of = |a: &FunctionArg| match a {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
        | FunctionArg::Named {
            arg: FunctionArgExpr::Expr(e),
            ..
        } => Some(e.clone()),
        _ => None,
    };
    let column = expr_of(&list.args[0])?.to_string();
    let fraction = json_literal(&expr_of(&list.args[1])?)?.as_f64()?;
    // A fraction outside [0, 1] picks no value; let the engine reject it.
    (0.0..=1.0)
        .contains(&fraction)
        .then_some((column, fraction))
}

/// A quantile rebuilt from how often each value occurs.
///
/// Nodes cannot combine their own quantiles — the median of three medians is
/// not the median — but they can each say how many times they hold each value,
/// and counts do combine. Adding those up gives the exact distribution, and the
/// quantile follows from walking it.
///
/// Exact, then, rather than estimated, and the traffic is one row per *distinct
/// value* rather than per row: a severity or status-code column is a handful of
/// rows however many billion records it summarises. A column of distinct floats
/// is the case this does not suit, and there the merge says so rather than
/// guessing — that is where a t-digest would earn its keep.
#[derive(Debug, Clone, PartialEq)]
pub struct QuantileColumn {
    /// The column the caller asked for.
    pub output: String,
    /// Helper columns holding each value and how often it occurs.
    pub value: String,
    pub count: String,
    /// The group keys the quantile is taken within; empty for the whole topic.
    pub keys: Vec<String>,
    /// Which quantile: 0.5 for a median.
    pub fraction: f64,
}

/// Collapse counted values into the quantile the caller asked for.
fn finish_quantile(
    columns: &mut Vec<String>,
    rows: &mut Vec<HashMap<String, serde_json::Value>>,
    spec: &QuantileColumn,
) {
    // Gather (value, count) per group, keeping the key values for the output.
    let mut order: Vec<String> = Vec::new();
    type Group = (HashMap<String, serde_json::Value>, Vec<(f64, f64)>);
    let mut groups: HashMap<String, Group> = HashMap::new();

    for row in rows.iter() {
        let identity = spec
            .keys
            .iter()
            .map(|k| row.get(k).unwrap_or(&serde_json::Value::Null).to_string())
            .collect::<Vec<_>>()
            .join("\u{1f}");

        let entry = groups.entry(identity.clone()).or_insert_with(|| {
            order.push(identity);
            let keys = spec
                .keys
                .iter()
                .map(|k| {
                    (
                        k.clone(),
                        row.get(k).cloned().unwrap_or(serde_json::Value::Null),
                    )
                })
                .collect();
            (keys, Vec::new())
        });

        // NULLs are not part of the distribution, as in any SQL quantile.
        let (Some(value), Some(count)) = (
            row.get(&spec.value).and_then(serde_json::Value::as_f64),
            row.get(&spec.count).and_then(serde_json::Value::as_f64),
        ) else {
            continue;
        };
        if count > 0.0 {
            entry.1.push((value, count));
        }
    }

    *rows = order
        .into_iter()
        .filter_map(|k| groups.remove(&k))
        .map(|(mut out, counted)| {
            out.insert(
                spec.output.clone(),
                quantile_of(counted, spec.fraction)
                    .and_then(serde_json::Number::from_f64)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null),
            );
            out
        })
        .collect();

    *columns = spec
        .keys
        .iter()
        .cloned()
        .chain(std::iter::once(spec.output.clone()))
        .collect();
}

/// The continuous quantile of a distribution given as (value, count) pairs.
///
/// Continuous, meaning it interpolates between the two values the fraction
/// falls between rather than snapping to one of them — the same definition
/// `percentile_cont` has, and the one that makes the median of an even number
/// of rows land halfway.
fn quantile_of(mut counted: Vec<(f64, f64)>, fraction: f64) -> Option<f64> {
    if counted.is_empty() {
        return None;
    }
    counted.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    let total: f64 = counted.iter().map(|(_, n)| n).sum();
    if total <= 0.0 {
        return None;
    }

    // Position in the sorted run of values, as SQL's percentile_cont defines it.
    let target = fraction * (total - 1.0);
    let lower_rank = target.floor();
    let upper_rank = target.ceil();

    // Walk the cumulative counts once, picking off both ranks.
    let (mut seen, mut low, mut high) = (0.0_f64, None, None);
    for (value, count) in &counted {
        let next = seen + count;
        if low.is_none() && lower_rank < next {
            low = Some(*value);
        }
        if high.is_none() && upper_rank < next {
            high = Some(*value);
            break;
        }
        seen = next;
    }

    let low = low.or_else(|| counted.last().map(|(v, _)| *v))?;
    let high = high.or_else(|| counted.last().map(|(v, _)| *v))?;
    Some(low + (high - low) * (target - lower_rank))
}
/// A `COUNT(DISTINCT x)` carried across the fan-out as the values themselves.
///
/// Counts cannot be added up when they are distinct counts — a value held by
/// two nodes would be counted twice — so the nodes are asked for their distinct
/// values instead, the union is de-duplicated, and what is left is counted.
///
/// That ships values rather than a number, so it is only exact while every
/// node's values fit in one response. When one does not, the merge says so
/// rather than returning a count that is quietly short.
#[derive(Debug, Clone, PartialEq)]
pub struct DistinctCount {
    /// The column the caller asked for.
    pub output: String,
    /// The helper column holding the values.
    pub value: String,
    /// The group keys the count is taken within; empty for a whole-topic count.
    pub keys: Vec<String>,
}

/// Collapse de-duplicated values into the counts the caller asked for.
fn finish_distinct_count(
    columns: &mut Vec<String>,
    rows: &mut Vec<HashMap<String, serde_json::Value>>,
    spec: &DistinctCount,
) {
    let mut order: Vec<String> = Vec::new();
    let mut counted: HashMap<String, HashMap<String, serde_json::Value>> = HashMap::new();

    for row in rows.iter() {
        let identity = spec
            .keys
            .iter()
            .map(|k| row.get(k).unwrap_or(&serde_json::Value::Null).to_string())
            .collect::<Vec<_>>()
            .join("\u{1f}");

        // SQL does not count NULL as a distinct value.
        let counts = !row
            .get(&spec.value)
            .map(serde_json::Value::is_null)
            .unwrap_or(true);

        let entry = counted.entry(identity.clone()).or_insert_with(|| {
            order.push(identity);
            let mut group: HashMap<String, serde_json::Value> = spec
                .keys
                .iter()
                .map(|k| {
                    (
                        k.clone(),
                        row.get(k).cloned().unwrap_or(serde_json::Value::Null),
                    )
                })
                .collect();
            group.insert(spec.output.clone(), serde_json::Value::from(0));
            group
        });

        if counts {
            let now = entry
                .get(&spec.output)
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0)
                + 1;
            entry.insert(spec.output.clone(), serde_json::Value::from(now));
        }
    }

    *rows = order
        .into_iter()
        .filter_map(|k| counted.remove(&k))
        .collect();
    *columns = spec
        .keys
        .iter()
        .cloned()
        .chain(std::iter::once(spec.output.clone()))
        .collect();
}
/// A column the nodes cannot combine, carried across the fan-out as the running
/// totals it *can* be rebuilt from.
///
/// An average is a sum over a count. A variance is those two plus the sum of
/// squares, since `E[x²] - E[x]²` needs nothing else — which makes both exact
/// here, not estimates: no sketch, no sampling, the same number a single node
/// holding all the rows would have produced.
#[derive(Debug, Clone, PartialEq)]
pub struct DerivedColumn {
    /// The column the caller asked for.
    pub output: String,
    /// What to rebuild from the totals.
    pub kind: Derived,
    /// The helper columns the nodes were asked for instead.
    pub sum: String,
    pub count: String,
    /// Only variance and standard deviation need the squares.
    pub sum_sq: Option<String>,
}

/// What a [`DerivedColumn`] rebuilds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Derived {
    Average,
    /// Sample variance and its root: the `n - 1` denominator, which is what
    /// plain `var` and `stddev` mean in this engine as in most.
    VarSample,
    StddevSample,
    /// Population variance and its root: the `n` denominator.
    VarPopulation,
    StddevPopulation,
    /// An aggregate's merged accumulator state, evaluated (#213). Its helper
    /// is `sum`; `count` is unused.
    State,
}

impl Derived {
    fn needs_squares(self) -> bool {
        !matches!(self, Derived::Average | Derived::State)
    }

    /// Rebuild the value from the combined totals.
    fn combine(self, sum: f64, sum_sq: f64, count: f64) -> Option<f64> {
        if count == 0.0 {
            return None;
        }
        match self {
            Derived::State => None,
            Derived::Average => Some(sum / count),
            Derived::VarPopulation | Derived::StddevPopulation => {
                // Clamped at zero: with floating point, a column of identical
                // values can land a hair below it and a negative variance is
                // worse than a zero one.
                let var = (sum_sq / count - (sum / count).powi(2)).max(0.0);
                Some(match self {
                    Derived::StddevPopulation => var.sqrt(),
                    _ => var,
                })
            }
            Derived::VarSample | Derived::StddevSample => {
                if count < 2.0 {
                    return None; // undefined for a single row, as in SQL
                }
                let var = ((sum_sq - sum * sum / count) / (count - 1.0)).max(0.0);
                Some(match self {
                    Derived::StddevSample => var.sqrt(),
                    _ => var,
                })
            }
        }
    }
}

/// Finish the derived: divide, name the result what the caller asked for, and
/// drop the helpers.
///
/// Averaging per-node derived is only right when every node holds the same
/// number of rows, which a partitioned topic does not guarantee. Summing the
/// sums and the counts and dividing once is exact regardless of how the rows
/// are spread.
pub fn finish_derived(response: &mut SqlResponse, derived: &[DerivedColumn]) {
    finish_derived_rows(&mut response.columns, &mut response.rows, derived);
}

/// The same, over the parts, for callers that have not built a response yet.
fn finish_derived_rows(
    columns: &mut Vec<String>,
    rows: &mut [HashMap<String, serde_json::Value>],
    derived: &[DerivedColumn],
) {
    if derived.is_empty() {
        return;
    }

    for row in rows.iter_mut() {
        for column in derived {
            if column.kind == Derived::State {
                let value = match row.remove(&column.sum) {
                    Some(serde_json::Value::String(state)) => state_value(&state),
                    _ => serde_json::Value::Null,
                };
                row.insert(column.output.clone(), value);
                continue;
            }
            let sum = row.get(&column.sum).and_then(serde_json::Value::as_f64);
            let count = row.get(&column.count).and_then(serde_json::Value::as_f64);
            let sum_sq = column
                .sum_sq
                .as_ref()
                .and_then(|c| row.get(c))
                .and_then(serde_json::Value::as_f64);

            // No rows contributed, so there is no value here — not zero.
            let value = match (sum, count) {
                (Some(s), Some(c)) => column
                    .kind
                    .combine(s, sum_sq.unwrap_or(0.0), c)
                    .and_then(serde_json::Number::from_f64)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null),
                _ => serde_json::Value::Null,
            };

            row.remove(&column.sum);
            row.remove(&column.count);
            if let Some(sq) = column.sum_sq.as_ref() {
                row.remove(sq);
            }
            row.insert(column.output.clone(), value);
        }
    }

    // Put the caller's column back where the helpers were, so the response
    // describes the query that was asked rather than the one that was sent.
    let mut rebuilt = Vec::with_capacity(columns.len());
    for column in columns.drain(..) {
        match derived.iter().find(|a| a.sum == column) {
            Some(avg) => rebuilt.push(avg.output.clone()),
            None => {
                let helper = derived
                    .iter()
                    .any(|d| d.count == column || d.sum_sq.as_deref() == Some(column.as_str()));
                if !helper {
                    rebuilt.push(column);
                }
            }
        }
    }
    *columns = rebuilt;
}
/// An aggregate's value from its merged state, as the response carries it.
fn state_value(state: &str) -> serde_json::Value {
    match chronik_columnar::partial_agg::evaluate_state([state]) {
        Ok(value) => match value.to_array() {
            Ok(array) => super::sql_handler::arrow_value_to_json(&array, 0),
            Err(e) => {
                warn!(error = %e, "could not read an aggregate's value");
                serde_json::Value::Null
            }
        },
        Err(e) => {
            warn!(error = %e, "could not evaluate a merged aggregate state");
            serde_json::Value::Null
        }
    }
}

/// An aggregate or window call found inside an expression.
enum AggCall {
    Aggregate,
    Window(String),
}

/// Newtype so the helpers above can take a borrowed `Expr` without dragging the
/// sqlparser import into every signature.
struct SqlExprRef<'a>(&'a chronik_columnar::datafusion::sql::sqlparser::ast::Expr);

fn function_bare_name(f: &chronik_columnar::datafusion::sql::sqlparser::ast::Function) -> String {
    f.name
        .0
        .last()
        .and_then(|p| p.as_ident())
        .map(|i| i.value.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_aggregate_call(f: &chronik_columnar::datafusion::sql::sqlparser::ast::Function) -> bool {
    aggregate_function_names().contains(&function_bare_name(f))
}

fn function_is_distinct(f: &chronik_columnar::datafusion::sql::sqlparser::ast::Function) -> bool {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        DuplicateTreatment, FunctionArguments,
    };
    matches!(&f.args, FunctionArguments::List(list)
        if list.duplicate_treatment == Some(DuplicateTreatment::Distinct))
}

/// Find every aggregate and window call anywhere inside an expression.
///
/// Walks the whole tree rather than looking at the outermost node, because the
/// outermost node is exactly what `ROUND(AVG(x), 2)` hides behind: that query
/// used to slip past the AVG refusal and return one average per node.
fn scan_aggregate_calls(
    expr: &chronik_columnar::datafusion::sql::sqlparser::ast::Expr,
) -> Vec<AggCall> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{visit_expressions, Expr as SqlExpr};
    use std::ops::ControlFlow;

    let mut found = Vec::new();
    let _: ControlFlow<()> = visit_expressions(expr, |e| {
        if let SqlExpr::Function(f) = e {
            if f.over.is_some() {
                found.push(AggCall::Window(function_bare_name(f)));
            } else if is_aggregate_call(f) {
                found.push(AggCall::Aggregate);
            }
        }
        ControlFlow::Continue(())
    });
    found
}

/// Whether anything in this query is an aggregate or window call.
fn query_has_aggregate(query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query) -> bool {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{visit_expressions, Expr as SqlExpr};
    use std::ops::ControlFlow;

    let mut found = false;
    let _: ControlFlow<()> = visit_expressions(query, |e| {
        if let SqlExpr::Function(f) = e {
            if f.over.is_some() || is_aggregate_call(f) {
                found = true;
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    found
}

/// Decide how to merge, from the query itself.
///
/// Deliberately conservative: anything not recognised as safely combinable is
/// [`SqlMerge::Unsupported`] rather than guessed at, because the alternative is
/// a plausible wrong number returned as `200 OK`. The previous version defaulted
/// the other way — an unrecognised projection was assumed to be row-wise — and
/// that default is what made `median`, `SUM(x)/COUNT(x)`, `COUNT(DISTINCT x)`
/// and `ROUND(AVG(x),2)` all answer wrongly and silently (#55).
pub fn sql_merge_strategy(sql: &str) -> SqlMerge {
    use chronik_columnar::datafusion::sql::parser::{DFParser, Statement};
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        GroupByExpr, SelectItem, SetExpr, Statement as AstStatement,
    };

    let Ok(statements) = DFParser::parse_sql(sql) else {
        return SqlMerge::Concatenate(MergePlan::default()); // unparseable here; the engine will reject it
    };
    let Some(Statement::Statement(ast)) = statements.front() else {
        return SqlMerge::Concatenate(MergePlan::default());
    };
    let AstStatement::Query(query) = ast.as_ref() else {
        return SqlMerge::Concatenate(MergePlan::default());
    };

    let SetExpr::Select(select) = query.body.as_ref() else {
        // UNION / INTERSECT / EXCEPT. Each operand was evaluated per node, so an
        // aggregate inside one of them arrives as partials that the set
        // operation has already been applied to.
        if query_has_aggregate(query) {
            return SqlMerge::Unsupported(
                "a set operation over aggregates cannot be merged across nodes: each node \
                 contributes its own partial of every branch."
                    .to_string(),
            );
        }
        if let SetExpr::SetOperation { set_quantifier, .. } = query.body.as_ref() {
            use chronik_columnar::datafusion::sql::sqlparser::ast::SetQuantifier;
            if !matches!(set_quantifier, SetQuantifier::All) {
                return SqlMerge::Unsupported(
                    "UNION/INTERSECT/EXCEPT de-duplicate, and each node can only de-duplicate \
                     its own partitions, so a row held by two nodes survives twice."
                        .to_string(),
                );
            }
        }
        return SqlMerge::Concatenate(MergePlan::default());
    };

    let grouped = match &select.group_by {
        GroupByExpr::Expressions(exprs, _) => !exprs.is_empty(),
        GroupByExpr::All(_) => true,
    };

    // A DISTINCT or GROUP BY inside a subquery has already been applied to each
    // node's own partitions before the outer query ran, so the outer result is
    // built on per-node de-duplication. `SELECT COUNT(*) FROM (SELECT DISTINCT
    // sev FROM t)` returned 9 on a three-node cluster where the answer was 3.
    if query_has_nested_dedup(query) {
        return SqlMerge::Unsupported(
            "a DISTINCT or GROUP BY inside a subquery cannot be merged across nodes: each node \
             de-duplicates only its own partitions, so the outer query counts the same value \
             once per node."
                .to_string(),
        );
    }

    // Two different topics cannot be combined by fanning out. Each node holds
    // its own partitions of both, and rows pair up by value, not by partition —
    // so a pair whose halves lead on different nodes is never formed anywhere.
    // Measured: a join of two 900-row topics on a shared id returned 316.
    //
    // A topic joined to itself is safe, because both sides of any pair are on
    // the same node by construction; that is why the self-join came back right
    // and hid this.
    if distinct_relation_count(query) > 1 {
        return SqlMerge::Unsupported(
            "a query over more than one topic cannot be merged across nodes: rows pair up by \
             value while the nodes are split by partition, so a pair whose sides lead on \
             different nodes is never matched. Query one topic per request and combine in the \
             client."
                .to_string(),
        );
    }

    // What one node computes from the rows of the partitions it leads, and the
    // coordinator cannot combine afterwards (#209, #210).
    if let Some(why) = per_node_only(query) {
        return SqlMerge::Unsupported(why);
    }

    // Classify every projected column.
    let mut columns: Vec<ColumnMerge> = Vec::new();
    for item in &select.projection {
        let expr = match item {
            SelectItem::UnnamedExpr(expr) => expr,
            SelectItem::ExprWithAlias { expr, .. } => expr,
            // `expr AS (a, b)` yields several columns from one expression;
            // nothing below knows which merges apply to each.
            SelectItem::ExprWithAliases { .. } => {
                return SqlMerge::Unsupported(
                    "a projection with several aliases (`expr AS (a, b)`) cannot be merged across nodes"
                        .to_string(),
                )
            }
            // `*` is never an aggregate.
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => {
                columns.push(ColumnMerge::RowWise);
                continue;
            }
        };
        columns.push(classify_projection(&SqlExprRef(expr)));
    }

    if let Some(ColumnMerge::Refuse(why)) =
        columns.iter().find(|c| matches!(c, ColumnMerge::Refuse(_)))
    {
        return SqlMerge::Unsupported(why.clone());
    }

    // Everything below applies the rest of the query by name over the merged
    // rows, and those names come from the SQL. The engine names an unaliased
    // column differently from the parser (`count(*)` against `COUNT(*)`), so
    // where a name is going to be used, the nodes are asked for the parser's —
    // see [`alias_bare_projection`] for what each of those lookups did when the
    // two disagreed. Queries that need no name keep the engine's own, so a
    // working query's column names do not change under it.
    let needs_names = query.order_by.is_some()
        || select.having.is_some()
        || columns.iter().any(|c| {
            matches!(
                c,
                // A derived column is rebuilt from running totals, so the name
                // it goes back under has to be known. Naming it here means a
                // bare `SELECT AVG(x) FROM t` is answered rather than refused
                // for want of an alias the caller should not have to write.
                ColumnMerge::Computed { .. }
                    | ColumnMerge::Quantile(..)
                    | ColumnMerge::DistinctCount(_)
                    | ColumnMerge::Derived(..)
                    | ColumnMerge::State(_)
            )
        });
    let base: &chronik_columnar::datafusion::sql::sqlparser::ast::Query = query;
    let normalized_query = needs_names
        .then(|| alias_bare_projection(select))
        .and_then(|(projection, changed)| {
            changed.then(|| {
                let mut rewritten = base.clone();
                if let SetExpr::Select(select) = rewritten.body.as_mut() {
                    select.projection = projection;
                }
                rewritten
            })
        });
    let normalized = normalized_query.is_some();
    let query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query =
        normalized_query.as_ref().unwrap_or(base);
    let select: &chronik_columnar::datafusion::sql::sqlparser::ast::Select =
        match query.body.as_ref() {
            SetExpr::Select(select) => select,
            _ => unreachable!("a non-Select body returned above"),
        };

    // A `SELECT *` orders by a column the SQL never names, so the nodes keep
    // their own ORDER BY: the engine then rejects a name that is not a column,
    // rather than the coordinator sorting by a column that is not there.
    let keep_node_ordering = projection_has_wildcard(select);

    // A HAVING is meant for the combined groups, so it is resolved to the
    // columns the response will carry and applied here rather than by the nodes.
    let having =
        match &select.having {
            None => None,
            Some(expr) => {
                let resolved = projection_names(select)
                    .and_then(|(names, by_text)| resolve_having(expr, &names, &by_text));
                match resolved {
                    Some(predicate) => Some(predicate),
                    None => return SqlMerge::Unsupported(
                        "this HAVING cannot be applied across nodes: it has to compare a column \
                         the query also projects against a literal, because the groups are only \
                         whole once they reach the coordinator. Project the aggregate and filter \
                         on that column."
                            .to_string(),
                    ),
                }
            }
        };

    // An expression with an aggregate inside it: the nodes are asked for the
    // aggregates alone, and the shape around them is rebuilt over the merged
    // values by the engine itself.
    if columns
        .iter()
        .any(|c| matches!(c, ColumnMerge::Computed { .. }))
    {
        let (node_sql, how, derived, finish_sql) = match plan_computed(query, select, &columns) {
            Ok(parts) => parts,
            Err(why) => return SqlMerge::Unsupported(why),
        };
        let order_by = match resolve_order_by(query, select) {
            Some(keys) => keys,
            None => return SqlMerge::Unsupported(UNORDERABLE.to_string()),
        };
        let plan = MergePlan {
            node_sql: Some(node_sql),
            order_by,
            offset: query_offset(query),
            limit: query_limit(query),
            derived,
            having,
            distinct_count: None,
            quantile: None,
            finish_sql: Some(finish_sql),
        };
        // Grouped or not, the merge is the same shape once the aggregates are
        // projected on their own: keys combine by key, aggregates by operator.
        return SqlMerge::GroupedAggregate { how, post: plan };
    }

    // A quantile is answered as a frequency table, which reshapes the query
    // rather than adjusting it.
    if columns
        .iter()
        .any(|c| matches!(c, ColumnMerge::Quantile(..)))
    {
        let (node_sql, how, spec) = match plan_quantile(query, select, &columns) {
            Ok(parts) => parts,
            Err(why) => return SqlMerge::Unsupported(why),
        };
        let order_by = match resolve_order_by(query, select) {
            Some(keys) => keys,
            None => return SqlMerge::Unsupported(UNORDERABLE.to_string()),
        };
        return SqlMerge::GroupedAggregate {
            how,
            post: MergePlan {
                node_sql: Some(node_sql),
                order_by,
                offset: query_offset(query),
                limit: query_limit(query),
                derived: Vec::new(),
                having,
                distinct_count: None,
                quantile: Some(spec),
                finish_sql: None,
            },
        };
    }

    // A distinct count reshapes the query rather than adjusting it, so it is
    // planned on its own before the ordinary aggregate paths.
    if columns
        .iter()
        .any(|c| matches!(c, ColumnMerge::DistinctCount(_)))
    {
        let (node_sql, how, spec) = match plan_distinct_count(query, select, &columns) {
            Ok(parts) => parts,
            Err(why) => return SqlMerge::Unsupported(why),
        };
        let order_by = match resolve_order_by(query, select) {
            Some(keys) => keys,
            None => return SqlMerge::Unsupported(UNORDERABLE.to_string()),
        };
        return SqlMerge::GroupedAggregate {
            how,
            post: MergePlan {
                node_sql: Some(node_sql),
                order_by,
                offset: query_offset(query),
                limit: query_limit(query),
                derived: Vec::new(),
                having,
                distinct_count: Some(spec),
                quantile: None,
                finish_sql: None,
            },
        };
    }

    // An AVG counts: it is an aggregate that produces one row per node, even
    // though it is carried across as a sum and a count rather than merged
    // directly. Leaving it out sent `SELECT AVG(x) AS a` down the row-wise path.
    let any_agg = columns
        .iter()
        .any(|c| matches!(c, ColumnMerge::Mergeable(_) | ColumnMerge::Derived(..) | ColumnMerge::State(_)));

    if grouped || select.distinct.is_some() {
        let Some(order_by) = resolve_order_by(query, select) else {
            return SqlMerge::Unsupported(
                "ORDER BY cannot be applied across nodes unless every term is a projected \
                 column: the groups are ranked only once they have been combined, and the \
                 coordinator can only sort by values the query returned."
                    .to_string(),
            );
        };

        // A LIMIT applied by each node to its own groups can cut a group that is
        // large overall but small there, before the groups are ever combined —
        // so the nodes are sent the query without it and it lands once, on the
        // merged groups. An AVG is rewritten here too.
        let (projection, how, derived) = match rewrite_projection_for_derived(select, &columns) {
            Ok(parts) => parts,
            Err(why) => return SqlMerge::Unsupported(why),
        };
        let rewritten =
            !derived.is_empty() || having.is_some() || needs_rewrite(query) || normalized;

        return SqlMerge::GroupedAggregate {
            how,
            post: MergePlan {
                node_sql: if rewritten {
                    match sql_with_projection(query, projection, keep_node_ordering) {
                        Some(sql) => Some(sql),
                        None => return SqlMerge::Unsupported(UNREWRITABLE.to_string()),
                    }
                } else {
                    None
                },
                order_by,
                offset: query_offset(query),
                limit: query_limit(query),
                derived,
                having,
                distinct_count: None,
                quantile: None,
                finish_sql: None,
            },
        };
    }

    if !any_agg {
        let Some(order_by) = resolve_order_by(query, select) else {
            return SqlMerge::Unsupported(
                "ORDER BY cannot be applied across nodes unless every term is a projected \
                 column: each node sorted only its own partitions, and the coordinator can \
                 only re-sort by values the query actually returned."
                    .to_string(),
            );
        };

        // An OFFSET is the clause that most needs this: each node skipping its
        // own ten rows skips thirty, and none of them the ten the caller meant.
        // The ORDER BY, by contrast, the nodes keep — see
        // [`sql_for_row_wise_nodes`] for why dropping it was what made a
        // top-N wrong as soon as the rows outnumbered the cap.
        let offset = query_offset(query);
        let limit = query_limit(query);
        // A page deeper than any node may return cannot be assembled: the
        // coordinator would be ranking rows it was never shown. The nodes can
        // be asked for more than the response cap, but not without limit.
        if let Some(limit) = limit {
            let needed = limit.saturating_add(offset.unwrap_or(0));
            if !order_by.is_empty() && needed > super::sql_handler::MAX_ROW_LIMIT {
                return SqlMerge::Unsupported(format!(
                    "this page is too deep to assemble across nodes: ordering it needs the \
                     first {needed} rows of every node, and a node may return at most {}. \
                     Narrow the query with WHERE, or page by a value — `WHERE id < <last \
                     seen>` — instead of by offset.",
                    super::sql_handler::MAX_ROW_LIMIT
                ));
            }
        }
        return SqlMerge::Concatenate(MergePlan {
            node_sql: (needs_rewrite(query) || normalized)
                .then(|| sql_for_row_wise_nodes(query, offset, limit)),
            order_by,
            offset,
            limit,
            derived: Vec::new(),
            having: None,
            distinct_count: None,
            quantile: None,
            finish_sql: None,
        });
    }

    // Mixing aggregates with bare columns without GROUP BY is not valid SQL the
    // engine would accept, but if it did there is no sound merge.
    if columns.iter().any(|c| matches!(c, ColumnMerge::RowWise)) {
        return SqlMerge::Unsupported(
            "mixing aggregate and non-aggregate columns cannot be merged across nodes.".to_string(),
        );
    }

    let (projection, how, derived) = match rewrite_projection_for_derived(select, &columns) {
        Ok(parts) => parts,
        Err(why) => return SqlMerge::Unsupported(why),
    };
    // Normalized as well as rewritten: a scalar `HAVING` is applied here by
    // name, so the nodes have to return the name it was resolved to.
    let node_sql = if derived.is_empty() && !normalized {
        None
    } else {
        match sql_with_projection(query, projection, false) {
            Some(sql) => Some(sql),
            None => return SqlMerge::Unsupported(UNREWRITABLE.to_string()),
        }
    };

    SqlMerge::ScalarAggregate {
        how: how
            .into_iter()
            .map(|op| op.expect("aggregate columns only, checked above"))
            .collect(),
        post: MergePlan {
            node_sql,
            derived,
            having,
            ..Default::default()
        },
    }
}

/// Said when an ORDER BY names something the response will not carry.
const UNORDERABLE: &str =
    "ORDER BY cannot be applied across nodes unless every term is a projected column: the rows \
     are only whole once they reach the coordinator, which can sort only by what the query \
     returned.";

/// Said when a query parses but cannot be put back together with a replacement
/// projection — a shape the rewriter does not know how to edit.
const UNREWRITABLE: &str =
    "this query cannot be rewritten to merge across nodes: project the aggregate on its own \
     and combine in the client.";

/// How many distinct real topics the query reads.
///
/// CTE names are excluded: `WITH a AS (SELECT ... FROM t) SELECT ... FROM a`
/// reads one topic, and counting `a` as a second would refuse a query that
/// merges correctly today.
fn distinct_relation_count(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
) -> usize {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        visit_relations, Query, Visit, Visitor,
    };
    use std::collections::HashSet;
    use std::ops::ControlFlow;

    // Names bound by a WITH clause anywhere in the query.
    struct CteNames(HashSet<String>);
    impl Visitor for CteNames {
        type Break = ();
        fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
            if let Some(with) = q.with.as_ref() {
                for cte in &with.cte_tables {
                    self.0.insert(cte.alias.name.value.to_ascii_lowercase());
                }
            }
            ControlFlow::Continue(())
        }
    }
    let mut ctes = CteNames(HashSet::new());
    let _ = query.visit(&mut ctes);

    let mut names: HashSet<String> = HashSet::new();
    let _: ControlFlow<()> = visit_relations(query, |name| {
        let text = name
            .0
            .last()
            .and_then(|p| p.as_ident())
            .map(|i| i.value.to_ascii_lowercase())
            .unwrap_or_default();
        if !ctes.0.contains(&text) {
            names.insert(text);
        }
        ControlFlow::Continue(())
    });
    names.len()
}
/// Why the query needs rows of more than one node at once, if it does.
///
/// Each node runs the query over the partitions it leads, and only what the
/// outermost query projects can be combined. Anything else that relates rows
/// to one another is computed by every node over its own share and comes back
/// wrong without an error:
/// - a window function anywhere: `LAG` in a subquery restarted every series
///   once per node (#209: 9,543 first points where there were 3,007);
/// - a join, a topic joined to itself included: a pair whose rows lead on
///   different nodes is formed nowhere (#210: 5,800 of 6,463 span pairs);
/// - a subquery used as a value (`IN`, `EXISTS`, a scalar): each node compares
///   against its own share of it;
/// - an aggregate, `LIMIT` or `OFFSET` inside a subquery: the outer query
///   reads one partial or one page per node.
fn per_node_only(query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query) -> Option<String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{Expr as SqlExpr, Query, SetExpr, Visit, Visitor};
    use std::ops::ControlFlow;

    fn joins(body: &SetExpr) -> bool {
        match body {
            SetExpr::Select(s) => s.from.len() > 1 || s.from.iter().any(|t| !t.joins.is_empty()),
            SetExpr::SetOperation { left, right, .. } => joins(left) || joins(right),
            SetExpr::Query(q) => joins(&q.body),
            _ => false,
        }
    }

    struct Scan {
        depth: usize,
        why: Option<String>,
    }
    impl Scan {
        fn stop(&mut self, why: &str) -> ControlFlow<()> {
            self.why = Some(why.to_string());
            ControlFlow::Break(())
        }
    }
    impl Visitor for Scan {
        type Break = ();
        fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
            self.depth += 1;
            if joins(&q.body) {
                return self.stop(
                    "a join is computed by each node over the partitions it leads, so a pair \
                     whose rows lead on different nodes is never formed, even when a topic is \
                     joined to itself. Fetch both sides and join them in the client.",
                );
            }
            if self.depth > 1 && (q.limit_clause.is_some() || q.fetch.is_some()) {
                return self.stop(
                    "a LIMIT or OFFSET inside a subquery is applied by each node to its own \
                     partitions, so the outer query reads one page per node.",
                );
            }
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _q: &Query) -> ControlFlow<()> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, e: &SqlExpr) -> ControlFlow<()> {
            match e {
                SqlExpr::Function(f) if f.over.is_some() => self.stop(&format!(
                    "{}() OVER (...) is evaluated by each node over its own partitions, wherever \
                     it appears (a subquery included), so every node restarts each window.",
                    function_bare_name(f)
                )),
                SqlExpr::Function(f) if self.depth > 1 && is_aggregate_call(f) => self.stop(
                    "an aggregate inside a subquery is computed by each node over its own \
                     partitions, and the outer query reads one partial per node. Aggregate in \
                     the outermost query.",
                ),
                SqlExpr::Subquery(_) | SqlExpr::InSubquery { .. } | SqlExpr::Exists { .. } => self.stop(
                    "a subquery used as a value (IN, EXISTS or a scalar subquery) is evaluated \
                     by each node over its own partitions, so each compares against its share \
                     of it.",
                ),
                _ => ControlFlow::Continue(()),
            }
        }
    }

    let mut scan = Scan { depth: 0, why: None };
    let _ = query.visit(&mut scan);
    scan.why
}

/// Whether any subquery de-duplicates: `DISTINCT`, `GROUP BY`, or a set
/// operation that is not `UNION ALL`.
///
/// Only nesting matters here — the outermost query's own `DISTINCT`/`GROUP BY`
/// is handled directly — so the outermost `Query` is skipped by depth.
fn query_has_nested_dedup(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
) -> bool {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        GroupByExpr, Query, SetExpr, SetQuantifier, Visit, Visitor,
    };
    use std::ops::ControlFlow;

    struct Scan {
        depth: usize,
        found: bool,
    }
    impl Visitor for Scan {
        type Break = ();
        fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
            self.depth += 1;
            if self.depth == 1 {
                return ControlFlow::Continue(()); // the outer query, handled elsewhere
            }
            match q.body.as_ref() {
                SetExpr::Select(s) => {
                    let grouped = match &s.group_by {
                        GroupByExpr::Expressions(e, _) => !e.is_empty(),
                        GroupByExpr::All(_) => true,
                    };
                    if s.distinct.is_some() || grouped {
                        self.found = true;
                        return ControlFlow::Break(());
                    }
                }
                SetExpr::SetOperation { set_quantifier, .. }
                    if !matches!(set_quantifier, SetQuantifier::All) => {
                        self.found = true;
                        return ControlFlow::Break(());
                    }
                _ => {}
            }
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _q: &Query) -> ControlFlow<()> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }
    }

    let mut scan = Scan {
        depth: 0,
        found: false,
    };
    let _ = query.visit(&mut scan);
    scan.found
}

/// The `LIMIT` expression, however the query spelled it.
fn query_limit_expr(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
) -> Option<&chronik_columnar::datafusion::sql::sqlparser::ast::Expr> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::LimitClause;
    match query.limit_clause.as_ref()? {
        LimitClause::LimitOffset { limit, .. } => limit.as_ref(),
        LimitClause::OffsetCommaLimit { limit, .. } => Some(limit),
    }
}

/// The `OFFSET` expression, however the query spelled it.
fn query_offset_expr(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
) -> Option<&chronik_columnar::datafusion::sql::sqlparser::ast::Expr> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::LimitClause;
    match query.limit_clause.as_ref()? {
        LimitClause::LimitOffset { offset, .. } => offset.as_ref().map(|o| &o.value),
        LimitClause::OffsetCommaLimit { offset, .. } => Some(offset),
    }
}

/// The query's own `OFFSET`, if it is a plain number.
fn query_offset(query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query) -> Option<usize> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{Expr as SqlExpr, Value, ValueWithSpan};
    match query_offset_expr(query)? {
        SqlExpr::Value(ValueWithSpan { value: Value::Number(n, _), .. }) => n.parse().ok(),
        _ => None,
    }
}

/// Whether the nodes need a different query from the caller's.
///
/// Only when a clause exists that the nodes would apply to their own partitions
/// and the coordinator must apply once instead. With none of them present the
/// caller's SQL is already the right thing to send, and leaving it untouched
/// keeps the common query byte-identical to what it was before.
fn needs_rewrite(query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query) -> bool {
    query.order_by.is_some() || query.limit_clause.is_some()
}
/// The query's own `LIMIT`, if it is a plain number.
fn query_limit(query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query) -> Option<usize> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{Expr as SqlExpr, Value, ValueWithSpan};
    match query_limit_expr(query)? {
        SqlExpr::Value(ValueWithSpan { value: Value::Number(n, _), .. }) => n.parse().ok(),
        _ => None,
    }
}

/// A `HAVING` clause resolved against the response's own columns.
///
/// Held apart from the SQL because it is evaluated after the groups are
/// combined, not by the nodes: each node would otherwise filter on its own
/// partial count and drop groups that clear the threshold only once the
/// partials are added up.
#[derive(Debug, Clone, PartialEq)]
pub enum Predicate {
    Compare {
        column: String,
        op: CmpOp,
        value: serde_json::Value,
    },
    And(Box<Predicate>, Box<Predicate>),
    Or(Box<Predicate>, Box<Predicate>),
    Not(Box<Predicate>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CmpOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

impl Predicate {
    /// Whether a merged row survives the filter.
    pub fn admits(&self, row: &HashMap<String, serde_json::Value>) -> bool {
        match self {
            Predicate::And(a, b) => a.admits(row) && b.admits(row),
            Predicate::Or(a, b) => a.admits(row) || b.admits(row),
            Predicate::Not(inner) => !inner.admits(row),
            Predicate::Compare { column, op, value } => {
                let Some(actual) = row.get(column) else {
                    return false;
                };
                // SQL comparisons against NULL are unknown, which filters out.
                if actual.is_null() || value.is_null() {
                    return false;
                }
                let ord = compare_json(actual, value);
                match op {
                    CmpOp::Eq => ord == std::cmp::Ordering::Equal,
                    CmpOp::NotEq => ord != std::cmp::Ordering::Equal,
                    CmpOp::Lt => ord == std::cmp::Ordering::Less,
                    CmpOp::LtEq => ord != std::cmp::Ordering::Greater,
                    CmpOp::Gt => ord == std::cmp::Ordering::Greater,
                    CmpOp::GtEq => ord != std::cmp::Ordering::Less,
                }
            }
        }
    }
}

/// Resolve a `HAVING` expression against the projected columns.
///
/// `HAVING COUNT(*) > 5` filters on a value the query also projects, so the
/// aggregate is matched to the column it was projected as and the comparison is
/// made there. Anything that cannot be tied to a projected column — or any
/// shape beyond comparisons joined by AND/OR/NOT — yields `None`, and the
/// caller turns that into a refusal rather than a guess.
fn resolve_having(
    expr: &chronik_columnar::datafusion::sql::sqlparser::ast::Expr,
    names: &[String],
    by_expr_text: &HashMap<String, String>,
) -> Option<Predicate> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        BinaryOperator, Expr as SqlExpr, UnaryOperator, Value,
    };

    match expr {
        SqlExpr::Nested(inner) => resolve_having(inner, names, by_expr_text),
        SqlExpr::UnaryOp {
            op: UnaryOperator::Not,
            expr: inner,
        } => Some(Predicate::Not(Box::new(resolve_having(
            inner,
            names,
            by_expr_text,
        )?))),
        SqlExpr::BinaryOp { left, op, right } => {
            if matches!(op, BinaryOperator::And | BinaryOperator::Or) {
                let l = Box::new(resolve_having(left, names, by_expr_text)?);
                let r = Box::new(resolve_having(right, names, by_expr_text)?);
                return Some(match op {
                    BinaryOperator::And => Predicate::And(l, r),
                    _ => Predicate::Or(l, r),
                });
            }

            let cmp = match op {
                BinaryOperator::Eq => CmpOp::Eq,
                BinaryOperator::NotEq => CmpOp::NotEq,
                BinaryOperator::Lt => CmpOp::Lt,
                BinaryOperator::LtEq => CmpOp::LtEq,
                BinaryOperator::Gt => CmpOp::Gt,
                BinaryOperator::GtEq => CmpOp::GtEq,
                _ => return None,
            };

            // Either side may be the literal; `5 < COUNT(*)` means the same as
            // `COUNT(*) > 5` with the comparison turned around.
            if let Some(value) = json_literal(right) {
                let column = resolve_output_column(left, names, by_expr_text)?;
                return Some(Predicate::Compare {
                    column,
                    op: cmp,
                    value,
                });
            }
            let value = json_literal(left)?;
            let column = resolve_output_column(right, names, by_expr_text)?;
            let flipped = match cmp {
                CmpOp::Lt => CmpOp::Gt,
                CmpOp::LtEq => CmpOp::GtEq,
                CmpOp::Gt => CmpOp::Lt,
                CmpOp::GtEq => CmpOp::LtEq,
                other => other,
            };
            Some(Predicate::Compare {
                column,
                op: flipped,
                value,
            })
        }
        _ => {
            let _ = Value::Null;
            None
        }
    }
}

/// Tie an expression to the name it was projected under.
fn resolve_output_column(
    expr: &chronik_columnar::datafusion::sql::sqlparser::ast::Expr,
    names: &[String],
    by_expr_text: &HashMap<String, String>,
) -> Option<String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::Expr as SqlExpr;
    if let SqlExpr::Identifier(id) = expr {
        if names.iter().any(|n| n.eq_ignore_ascii_case(&id.value)) {
            return Some(id.value.clone());
        }
    }
    by_expr_text.get(&expr.to_string()).cloned()
}

/// A literal as JSON, if that is what this expression is.
fn json_literal(
    expr: &chronik_columnar::datafusion::sql::sqlparser::ast::Expr,
) -> Option<serde_json::Value> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{Expr as SqlExpr, Value, ValueWithSpan};
    match expr {
        SqlExpr::Nested(inner) => json_literal(inner),
        SqlExpr::Value(ValueWithSpan { value: Value::Number(n, _), .. }) => n.parse::<f64>().ok().and_then(|f| {
            if f.fract() == 0.0 && f.abs() < i64::MAX as f64 {
                Some(serde_json::Value::from(f as i64))
            } else {
                serde_json::Number::from_f64(f).map(serde_json::Value::Number)
            }
        }),
        SqlExpr::Value(ValueWithSpan {
            value: Value::SingleQuotedString(s) | Value::DoubleQuotedString(s),
            ..
        }) => {
            Some(serde_json::Value::String(s.clone()))
        }
        SqlExpr::Value(ValueWithSpan { value: Value::Boolean(b), .. }) => Some(serde_json::Value::Bool(*b)),
        _ => None,
    }
}

/// The output name of every projected column, plus a lookup from the text of
/// the expression it came from.
#[allow(clippy::type_complexity)]
fn projection_names(
    select: &chronik_columnar::datafusion::sql::sqlparser::ast::Select,
) -> Option<(Vec<String>, HashMap<String, String>)> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem;

    let mut names = Vec::new();
    let mut by_expr_text = HashMap::new();
    for item in &select.projection {
        match item {
            SelectItem::ExprWithAlias { expr, alias } => {
                names.push(alias.value.clone());
                by_expr_text.insert(expr.to_string(), alias.value.clone());
            }
            SelectItem::UnnamedExpr(expr) => {
                let text = expr.to_string();
                names.push(text.clone());
                by_expr_text.insert(text.clone(), text);
            }
            // A wildcard's columns are not known from the SQL alone.
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => return None,
            SelectItem::ExprWithAliases { .. } => return None,
        }
    }
    Some((names, by_expr_text))
}

/// Give every unaliased projected column the name the planner resolved for it.
///
/// `ORDER BY`, `HAVING`, and the group keys of a reshaped query are all applied
/// by name over the merged rows, and the name the planner computes is the
/// parser's rendering of the expression — `COUNT(*)`, `UPPER(k)`. The engine
/// names those same columns `count(*)` and `upper(t.k)`, so every one of those
/// lookups missed, each one quietly:
///
/// - `ORDER BY COUNT(*) DESC LIMIT 10` found no such column, so the sort
///   compared null to null, did nothing, and the limit returned ten arbitrary
///   groups as the top ten.
/// - `HAVING COUNT(*) > 1` admitted no row at all, because a missing column
///   fails the comparison — the query returned empty.
/// - A quantile's or a distinct count's group keys all hashed to the same
///   identity, collapsing every group into one.
///
/// Asking the nodes for the name the planner already resolved makes the two
/// agree at the source, rather than teaching each of those three places to
/// guess what the engine would have called the column.
fn alias_bare_projection(
    select: &chronik_columnar::datafusion::sql::sqlparser::ast::Select,
) -> (
    Vec<chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem>,
    bool,
) {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{Expr as SqlExpr, Ident, SelectItem};

    let mut projection = Vec::with_capacity(select.projection.len());
    let mut changed = false;
    for item in &select.projection {
        match item {
            // A bare column is already named what the planner calls it, so it
            // is left exactly as the caller wrote it. Only the names the engine
            // would render differently need saying — `t.k` among them, which
            // the engine returns as `k`.
            SelectItem::UnnamedExpr(SqlExpr::Identifier(_)) => projection.push(item.clone()),
            SelectItem::UnnamedExpr(expr) => {
                changed = true;
                projection.push(SelectItem::ExprWithAlias {
                    expr: expr.clone(),
                    // Quoted, so a name like `COUNT(*)` is read as a name.
                    alias: Ident::with_quote('"', expr.to_string()),
                });
            }
            other => projection.push(other.clone()),
        }
    }
    (projection, changed)
}

/// Whether this projection returns columns the SQL does not name.
fn projection_has_wildcard(
    select: &chronik_columnar::datafusion::sql::sqlparser::ast::Select,
) -> bool {
    use chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem;
    select.projection.iter().any(|item| {
        matches!(
            item,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _)
        )
    })
}
/// Resolve the query's `ORDER BY` terms to output column names.
///
/// Returns `None` when a term cannot be tied to a column that is actually in
/// the response — the coordinator only has the returned rows, so it cannot sort
/// by a value the query did not project.
fn resolve_order_by(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
    select: &chronik_columnar::datafusion::sql::sqlparser::ast::Select,
) -> Option<Vec<OrderKey>> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{
        Expr as SqlExpr, OrderByKind, OrderBySort, SelectItem, Value, ValueWithSpan,
    };

    let Some(order_by) = query.order_by.as_ref() else {
        return Some(Vec::new());
    };
    // `ORDER BY ALL` names no column this can sort the merged rows by.
    let OrderByKind::Expressions(exprs) = &order_by.kind else {
        return None;
    };

    // Output name of each projected column, and the expression text it came
    // from, so `ORDER BY <same expression>` resolves as well as `ORDER BY alias`.
    let mut names: Vec<String> = Vec::new();
    let mut by_expr_text: HashMap<String, String> = HashMap::new();
    let mut has_wildcard = false;
    for item in &select.projection {
        match item {
            SelectItem::ExprWithAlias { expr, alias } => {
                names.push(alias.value.clone());
                by_expr_text.insert(expr.to_string(), alias.value.clone());
            }
            SelectItem::UnnamedExpr(expr) => {
                let text = expr.to_string();
                names.push(text.clone());
                by_expr_text.insert(text, expr.to_string());
            }
            // A wildcard's columns are not named by the SQL, but they are all
            // in the response, so a bare column name is still orderable — see
            // below. Refusing here turned `SELECT * FROM t ORDER BY ts LIMIT 10`
            // away, which is the commonest query there is against a stream.
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => has_wildcard = true,
            SelectItem::ExprWithAliases { .. } => return None,
        }
    }

    let mut keys = Vec::new();
    for term in exprs {
        let column = match &term.expr {
            SqlExpr::Identifier(id) => {
                let want = id.value.clone();
                if names.iter().any(|n| n.eq_ignore_ascii_case(&want)) {
                    want
                } else if has_wildcard {
                    // `SELECT *` returns every column of the topic, so a bare
                    // name is one of them or the query does not run at all: the
                    // nodes keep their own ORDER BY in this case precisely so
                    // the engine rejects a name that is not a column, rather
                    // than the coordinator sorting by a column that is absent.
                    want
                } else {
                    by_expr_text.get(&term.expr.to_string())?.clone()
                }
            }
            // ORDER BY 2 — an ordinal into the projection.
            SqlExpr::Value(ValueWithSpan { value: Value::Number(n, _), .. }) => {
                let idx: usize = n.parse().ok()?;
                names.get(idx.checked_sub(1)?)?.clone()
            }
            other => by_expr_text.get(&other.to_string())?.clone(),
        };
        let descending = match &term.options.sort {
            None | Some(OrderBySort::Asc) => false,
            Some(OrderBySort::Desc) => true,
            Some(OrderBySort::Using(_)) => return None,
        };

        keys.push(OrderKey {
            // DataFusion and Postgres both default to NULLS LAST ascending and
            // NULLS FIRST descending; follow that unless the query says.
            nulls_first: term.options.nulls_first.unwrap_or(descending),
            descending,
            column,
        });
    }
    Some(keys)
}

/// Finish a merged result: everything the nodes could not do for themselves,
/// in the order SQL means it.
///
/// The derived come first because the rest may refer to them — `HAVING
/// AVG(x) > 5` and `ORDER BY avg_x` name a column that does not exist until the
/// sums and counts have been divided.
fn finish_rows(
    columns: &mut Vec<String>,
    rows: &mut Vec<HashMap<String, serde_json::Value>>,
    plan: &MergePlan,
) {
    finish_derived_rows(columns, rows, &plan.derived);
    // When the coordinator still has a query to run, the filtering and ordering
    // wait for it: they may name a column that does not exist until it has.
    if plan.finish_sql.is_some() {
        return;
    }
    // The distinct values have been de-duplicated across every node by now, so
    // what is left to do is count them.
    if let Some(spec) = plan.distinct_count.as_ref() {
        finish_distinct_count(columns, rows, spec);
    }
    // Likewise the counted values: they are the whole distribution now.
    if let Some(spec) = plan.quantile.as_ref() {
        finish_quantile(columns, rows, spec);
    }
    apply_finish(rows, plan);
}
/// Order two JSON values the way SQL would.
///
/// Values of different types are grouped rather than interleaved, so a column
/// that came back mixed still produces a stable, explicable order instead of a
/// comparison that depends on which row arrived first.
fn compare_json(a: &serde_json::Value, b: &serde_json::Value) -> std::cmp::Ordering {
    use serde_json::Value as J;
    use std::cmp::Ordering;

    fn rank(v: &J) -> u8 {
        match v {
            J::Bool(_) => 0,
            J::Number(_) => 1,
            J::String(_) => 2,
            J::Array(_) => 3,
            J::Object(_) => 4,
            J::Null => 5,
        }
    }

    match (a, b) {
        (J::Number(x), J::Number(y)) => x
            .as_f64()
            .unwrap_or(f64::NAN)
            .partial_cmp(&y.as_f64().unwrap_or(f64::NAN))
            .unwrap_or(Ordering::Equal),
        (J::String(x), J::String(y)) => x.cmp(y),
        (J::Bool(x), J::Bool(y)) => x.cmp(y),
        _ => rank(a).cmp(&rank(b)),
    }
}

/// Finish a fanned-out query over the combined rows: sort, then limit.
pub fn apply_finish(rows: &mut Vec<HashMap<String, serde_json::Value>>, post: &MergePlan) {
    use serde_json::Value as J;
    use std::cmp::Ordering;

    // HAVING first, and only now that the groups are whole: a threshold applied
    // to a node's partial count drops groups that clear it once added up. It
    // comes before the sort so the sort is not done over rows that are about to
    // be dropped.
    if let Some(predicate) = post.having.as_ref() {
        rows.retain(|row| predicate.admits(row));
    }

    if !post.order_by.is_empty() {
        rows.sort_by(|a, b| {
            for key in &post.order_by {
                let l = a.get(&key.column).unwrap_or(&J::Null);
                let r = b.get(&key.column).unwrap_or(&J::Null);
                let (l_null, r_null) = (l.is_null(), r.is_null());
                let ord = match (l_null, r_null) {
                    (true, true) => Ordering::Equal,
                    (true, false) => {
                        if key.nulls_first {
                            Ordering::Less
                        } else {
                            Ordering::Greater
                        }
                    }
                    (false, true) => {
                        if key.nulls_first {
                            Ordering::Greater
                        } else {
                            Ordering::Less
                        }
                    }
                    (false, false) => {
                        let c = compare_json(l, r);
                        if key.descending {
                            c.reverse()
                        } else {
                            c
                        }
                    }
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
    }

    // Offset before limit, and both over the union: the nodes ran a query with
    // these clauses removed precisely so that they land once, here.
    if let Some(offset) = post.offset {
        if offset >= rows.len() {
            rows.clear();
        } else {
            rows.drain(..offset);
        }
    }

    if let Some(limit) = post.limit {
        rows.truncate(limit);
    }
}

/// Drop the `HAVING` from a query bound for the nodes.
///
/// The threshold is meant for the combined groups. Left in, each node applies
/// it to its own partial count, so a group that only clears the bar once the
/// partials are added up is dropped before anyone can add them up.
fn strip_having(query: &mut chronik_columnar::datafusion::sql::sqlparser::ast::Query) {
    use chronik_columnar::datafusion::sql::sqlparser::ast::SetExpr;
    if let SetExpr::Select(select) = query.body.as_mut() {
        select.having = None;
    }
}
/// The caller's query with `ORDER BY`, `LIMIT` and `OFFSET` removed.
///
/// Those clauses mean something different on a node than they do to the caller:
/// applied to one node's partitions they rank and cut the wrong set. Removing
/// them makes each node return its full contribution, which is what lets the
/// coordinator apply them once over the union. The `ORDER BY` goes too — it
/// costs each node a sort whose result is discarded by the merge.
/// The caller's query as the nodes should run it, for a row-wise result.
///
/// The `ORDER BY` stays, and the `LIMIT` becomes `offset + limit`. That is the
/// whole of distributed top-k: a row in the global top n is in its own node's
/// top n, so each node's own n candidates are all that can matter and the rest
/// need never be sent. The `OFFSET` does not go — each node skipping its own
/// ten skips thirty, and none of them the ten the caller meant.
///
/// Dropping the `ORDER BY` along with the `LIMIT`, which is what this used to
/// do, is what made `ORDER BY id DESC LIMIT 5` wrong on any topic larger than
/// the row cap: each node returned an arbitrary [`DEFAULT_ROW_LIMIT`] rows of
/// its own and the top five of *those* is not the top five. Under a thousand
/// rows nothing is cut and the answer is exact, which is why this measured as
/// correct over 900.
fn sql_for_row_wise_nodes(
    query: &chronik_columnar::datafusion::sql::sqlparser::ast::Query,
    offset: Option<usize>,
    limit: Option<usize>,
) -> String {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{Expr as SqlExpr, LimitClause, Value};

    let mut rewritten = query.clone();
    // Only a limit this understands is pushed down. A limit it cannot read is
    // not applied here either, so the nodes may as well return what they have.
    rewritten.limit_clause = limit.map(|n| LimitClause::LimitOffset {
        limit: Some(SqlExpr::value(Value::Number(
            n.saturating_add(offset.unwrap_or(0)).to_string(),
            false,
        ))),
        offset: None,
        limit_by: Vec::new(),
    });
    strip_having(&mut rewritten);
    rewritten.to_string()
}
/// Combine one row per node into a single row of aggregates.
///
/// Each node computed its aggregate over the partitions it leads, so the parts
/// are disjoint and combining them is exact — a summed COUNT is the true count,
/// not an estimate.
pub fn merge_scalar_aggregate(
    local: SqlResponse,
    peers: Vec<SqlResponse>,
    how: &[AggMerge],
) -> SqlResponse {
    // Same self-consistency guard as the projection merge (#42): if the
    // coordinator produced no local aggregate row its columns are empty, so adopt
    // the first peer's column set — otherwise the aggregate loop below has nothing
    // to fold over.
    let mut columns = local.columns.clone();
    let execution_time_ms = local.execution_time_ms;

    let mut rows: Vec<HashMap<String, serde_json::Value>> = Vec::new();
    rows.extend(local.rows);
    for peer in peers {
        if columns.is_empty() && !peer.columns.is_empty() {
            columns = peer.columns.clone();
        }
        rows.extend(peer.rows);
    }

    let mut merged: HashMap<String, serde_json::Value> = HashMap::new();
    for (idx, column) in columns.iter().enumerate() {
        let op = how.get(idx).copied().unwrap_or(AggMerge::Sum);
        let mut acc: Option<serde_json::Value> = None;

        for row in &rows {
            let Some(value) = row.get(column) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            acc = Some(match acc {
                None => value.clone(),
                Some(current) => combine_numbers(&current, value, op),
            });
        }

        merged.insert(column.clone(), acc.unwrap_or(serde_json::Value::Null));
    }

    SqlResponse {
        columns,
        rows: vec![merged],
        row_count: 1,
        execution_time_ms,
        partial: false,
        incomplete_nodes: Vec::new(),
        truncated: false,
    }
}

/// Finish a merged result by running the rest of the query over it.
///
/// The nodes were asked only for things that combine; what is left — the shape
/// wrapped around those aggregates — is applied here, once, to the combined
/// values. It is executed by the query engine rather than by an evaluator
/// written for the purpose, so the arithmetic, the null handling and the type
/// coercion are the same ones the query would have got on a single node.
///
/// Only the merged rows are involved, which is one row, or one per group.
///
/// `node_sql` is what the nodes were asked, so that a merge of no rows answers
/// as a single node would (#212): an ungrouped aggregate one row (`COUNT` 0,
/// the others NULL), a grouped one none. When no node sends a row, the merged
/// result carries no columns, and finishing it failed with "the merged result
/// has no columns to finish over".
pub async fn run_finish_sql(
    mut response: SqlResponse,
    finish_sql: &str,
    node_sql: Option<&str>,
) -> Result<SqlResponse, String> {
    use chronik_columnar::datafusion::prelude::SessionContext;

    let execution_time_ms = response.execution_time_ms;
    let truncated = response.truncated;

    if response.rows.is_empty() {
        if let Some((defaults, grouped)) = node_sql.and_then(node_projection) {
            if grouped {
                let columns = select_names(finish_sql).ok_or_else(|| UNREWRITABLE.to_string())?;
                return Ok(SqlResponse { columns, rows: Vec::new(), row_count: 0, ..response });
            }
            if response.columns.is_empty() {
                response.columns = defaults.iter().map(|(name, _)| name.clone()).collect();
            }
            response.rows.push(defaults.into_iter().collect());
        }
    }

    let batch = rows_to_record_batch(&response.columns, &response.rows)?;
    let ctx = SessionContext::new();
    chronik_columnar::udfs::register_udfs(&ctx)
        .map_err(|e| format!("could not prepare the coordinator's query context: {e}"))?;
    ctx.register_batch(MERGED_TABLE, batch)
        .map_err(|e| format!("could not stage the merged rows: {e}"))?;

    let batches = ctx
        .sql(finish_sql)
        .await
        .map_err(|e| format!("could not plan the final step of this query: {e}"))?
        .collect()
        .await
        .map_err(|e| format!("could not run the final step of this query: {e}"))?;

    let mut columns = Vec::new();
    let mut rows = Vec::new();
    for batch in &batches {
        if columns.is_empty() {
            columns = batch
                .schema()
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect();
        }
        for row_idx in 0..batch.num_rows() {
            let mut row = HashMap::new();
            for (col_idx, name) in columns.iter().enumerate() {
                row.insert(
                    name.clone(),
                    super::sql_handler::arrow_value_to_json(batch.column(col_idx), row_idx),
                );
            }
            rows.push(row);
        }
    }

    let row_count = rows.len();
    Ok(SqlResponse {
        columns,
        rows,
        row_count,
        execution_time_ms,
        partial: false,
        incomplete_nodes: Vec::new(),
        truncated,
    })
}

/// The outermost SELECT of `sql`, if it is one.
fn outer_select(sql: &str) -> Option<chronik_columnar::datafusion::sql::sqlparser::ast::Select> {
    use chronik_columnar::datafusion::sql::parser::{DFParser, Statement};
    use chronik_columnar::datafusion::sql::sqlparser::ast::{SetExpr, Statement as AstStatement};
    let statements = DFParser::parse_sql(sql).ok()?;
    let Some(Statement::Statement(ast)) = statements.front() else { return None };
    let AstStatement::Query(query) = ast.as_ref() else { return None };
    match query.body.as_ref() {
        SetExpr::Select(select) => Some((**select).clone()),
        _ => None,
    }
}

/// The name of each column a SELECT projects: its alias, else its text.
fn item_name(item: &chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem) -> Option<String> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::SelectItem;
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
        SelectItem::UnnamedExpr(expr) => Some(expr.to_string()),
        _ => None,
    }
}

/// The names of the columns `sql` projects.
fn select_names(sql: &str) -> Option<Vec<String>> {
    outer_select(sql)?.projection.iter().map(item_name).collect()
}

/// What a node answers for its query over no rows: each column with the value
/// an aggregate has over nothing (`COUNT` 0, anything else NULL), and whether
/// the query groups (then it answers no rows at all).
fn node_projection(node_sql: &str) -> Option<(Vec<(String, serde_json::Value)>, bool)> {
    use chronik_columnar::datafusion::sql::sqlparser::ast::{Expr as SqlExpr, GroupByExpr, SelectItem};
    let select = outer_select(node_sql)?;
    let grouped = match &select.group_by {
        GroupByExpr::Expressions(exprs, _) => !exprs.is_empty(),
        GroupByExpr::All(_) => true,
    };
    let mut columns = Vec::new();
    for item in &select.projection {
        let expr = match item {
            SelectItem::ExprWithAlias { expr, .. } | SelectItem::UnnamedExpr(expr) => expr,
            _ => return None,
        };
        let value = match expr {
            SqlExpr::Function(f) if function_bare_name(f) == "count" => serde_json::Value::from(0),
            _ => serde_json::Value::Null,
        };
        columns.push((item_name(item)?, value));
    }
    Some((columns, grouped))
}

/// Build an Arrow batch from merged rows.
///
/// The type of each column is taken from the values actually present: the
/// merged rows are JSON and carry no schema of their own. Integers stay
/// integers so a summed count does not come back as `60.0`, and a column that
/// mixes shapes falls back to text rather than guessing which one was meant.
fn rows_to_record_batch(
    columns: &[String],
    rows: &[HashMap<String, serde_json::Value>],
) -> Result<chronik_columnar::datafusion::arrow::record_batch::RecordBatch, String> {
    use chronik_columnar::datafusion::arrow::array::{
        ArrayRef, BooleanArray, Float64Array, Int64Array, StringArray,
    };
    use chronik_columnar::datafusion::arrow::datatypes::{DataType, Field, Schema};
    use chronik_columnar::datafusion::arrow::record_batch::RecordBatch;
    use serde_json::Value as J;
    use std::sync::Arc;

    let mut fields = Vec::with_capacity(columns.len());
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(columns.len());

    for name in columns {
        let values: Vec<&J> = rows
            .iter()
            .map(|r| r.get(name).unwrap_or(&J::Null))
            .collect();

        let (kind, nullable) = column_kind(&values);
        let array: ArrayRef = match kind {
            DataType::Int64 => Arc::new(values.iter().map(|v| v.as_i64()).collect::<Int64Array>()),
            DataType::Float64 => {
                Arc::new(values.iter().map(|v| v.as_f64()).collect::<Float64Array>())
            }
            DataType::Boolean => {
                Arc::new(values.iter().map(|v| v.as_bool()).collect::<BooleanArray>())
            }
            _ => Arc::new(
                values
                    .iter()
                    .map(|v| match v {
                        J::Null => None,
                        J::String(s) => Some(s.clone()),
                        other => Some(other.to_string()),
                    })
                    .collect::<StringArray>(),
            ),
        };
        fields.push(Field::new(name, array.data_type().clone(), nullable));
        arrays.push(array);
    }

    if arrays.is_empty() {
        return Err("the merged result has no columns to finish over".to_string());
    }

    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
        .map_err(|e| format!("could not stage the merged rows: {e}"))
}

/// Decide one column's type from the values in it.
fn column_kind(
    values: &[&serde_json::Value],
) -> (
    chronik_columnar::datafusion::arrow::datatypes::DataType,
    bool,
) {
    use chronik_columnar::datafusion::arrow::datatypes::DataType;
    use serde_json::Value as J;

    let mut nullable = false;
    let (mut ints, mut floats, mut bools, mut strings) = (0, 0, 0, 0);
    for value in values {
        match value {
            J::Null => nullable = true,
            // Anything that is not an i64 is carried as a float. That includes
            // a u64 above `i64::MAX`, which would otherwise be counted as an
            // integer and then read back with `as_i64` as *null* — losing the
            // value outright rather than approximating it.
            J::Number(n) if !n.is_i64() => floats += 1,
            J::Number(_) => ints += 1,
            J::Bool(_) => bools += 1,
            _ => strings += 1,
        }
    }

    let kind = match (ints, floats, bools, strings) {
        (_, 0, 0, 0) => DataType::Int64,
        // Integers and floats together are one numeric column.
        (_, _, 0, 0) => DataType::Float64,
        (0, 0, _, 0) => DataType::Boolean,
        _ => DataType::Utf8,
    };
    (kind, nullable)
}
/// Combine grouped results from every node by re-aggregating on the group key.
///
/// Each node grouped only the partitions it leads, so a key present on three
/// nodes arrives as three partial groups. Summing the counts of matching keys —
/// and taking the extremum of MIN/MAX — reconstructs the group exactly, because
/// the nodes' inputs are disjoint.
///
/// `how` runs parallel to the response columns: `None` marks a group key,
/// `Some(op)` an aggregate and the way it combines.
pub fn merge_grouped_aggregate(
    local: SqlResponse,
    peers: Vec<SqlResponse>,
    how: &[Option<AggMerge>],
    post: &MergePlan,
    limit: usize,
) -> SqlResponse {
    // Same self-consistency guard as the other merges (#42): a coordinator that
    // matched no rows describes no columns, so adopt the first peer's schema.
    let mut columns = local.columns.clone();
    let execution_time_ms = local.execution_time_ms;
    // A node the row cap cut is missing groups, or parts of them (#225).
    let cut_on_a_node = local.truncated || peers.iter().any(|p| p.truncated);

    let mut all_rows = local.rows;
    for peer in peers {
        if columns.is_empty() && !peer.columns.is_empty() {
            columns = peer.columns.clone();
        }
        all_rows.extend(peer.rows);
    }

    let key_columns: Vec<&String> = columns
        .iter()
        .enumerate()
        .filter(|(i, _)| how.get(*i).copied().flatten().is_none())
        .map(|(_, c)| c)
        .collect();

    // Group key -> merged row. Insertion order is kept so that a query without
    // ORDER BY still returns something stable rather than hash order.
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, HashMap<String, serde_json::Value>> = HashMap::new();

    for row in all_rows {
        // The rendered key values identify the group; JSON values are not
        // hashable, and rendering keeps 1 and "1" distinct.
        let identity = key_columns
            .iter()
            .map(|c| {
                row.get(c.as_str())
                    .unwrap_or(&serde_json::Value::Null)
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\u{1f}");

        match groups.get_mut(&identity) {
            None => {
                order.push(identity.clone());
                groups.insert(identity, row);
            }
            Some(existing) => {
                for (idx, column) in columns.iter().enumerate() {
                    let Some(op) = how.get(idx).copied().flatten() else {
                        continue; // a key column: already equal by construction
                    };
                    let Some(incoming) = row.get(column) else {
                        continue;
                    };
                    if incoming.is_null() {
                        continue;
                    }
                    let merged = match existing.get(column) {
                        Some(current) if !current.is_null() => {
                            combine_numbers(current, incoming, op)
                        }
                        _ => incoming.clone(),
                    };
                    existing.insert(column.clone(), merged);
                }
            }
        }
    }

    let mut rows: Vec<HashMap<String, serde_json::Value>> = order
        .into_iter()
        .filter_map(|k| groups.remove(&k))
        .collect();

    // The query's own HAVING and ORDER BY apply to the combined groups, not to
    // any one node's partial view of them.
    finish_rows(&mut columns, &mut rows, post);

    let truncated = cut_on_a_node || rows.len() > limit;
    rows.truncate(limit);
    let row_count = rows.len();

    SqlResponse {
        columns,
        rows,
        row_count,
        execution_time_ms,
        partial: false,
        incomplete_nodes: Vec::new(),
        truncated,
    }
}
/// Combine two aggregate values.
///
/// `MIN` and `MAX` are orderings rather than arithmetic, so they combine even
/// when the values are not numbers — and plenty of them are not. Only
/// millisecond timestamps survive as numbers; dates, timestamps of any other
/// precision, decimals, text and booleans all reach here as JSON strings or
/// bools. Keeping the accumulator for those returned whichever node answered
/// first, so `MAX(level)` and `MIN(created_at)` were right only by luck.
fn combine_numbers(
    a: &serde_json::Value,
    b: &serde_json::Value,
    op: AggMerge,
) -> serde_json::Value {
    if op == AggMerge::State {
        return match (a.as_str(), b.as_str()) {
            (Some(x), Some(y)) => match chronik_columnar::partial_agg::merge_states([x, y]) {
                Ok(merged) => serde_json::Value::String(merged),
                Err(e) => {
                    warn!(error = %e, "could not merge two nodes' aggregate states");
                    serde_json::Value::Null
                }
            },
            _ => serde_json::Value::Null,
        };
    }
    // Integers stay integers: a summed COUNT rendered as 60.0 is a worse answer
    // than 60, and JSON has no separate integer type to fall back on.
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        let out = match op {
            AggMerge::Sum => x.saturating_add(y),
            AggMerge::Min => x.min(y),
            AggMerge::Max => x.max(y),
            AggMerge::State => x, // handled above
        };
        return serde_json::Value::from(out);
    }

    if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
        let out = match op {
            AggMerge::Sum => x + y,
            AggMerge::Min => x.min(y),
            AggMerge::Max => x.max(y),
            AggMerge::State => x, // handled above
        };
        return serde_json::Number::from_f64(out)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null);
    }

    match op {
        // Ordered by the same rules the coordinator sorts by, so text, booleans
        // and formatted dates all compare. ISO-8601 is ordered lexically, which
        // is why a formatted timestamp compares correctly as text.
        AggMerge::Min | AggMerge::Max => {
            let ord = compare_json(a, b);
            let take_b = match op {
                AggMerge::Min => ord == std::cmp::Ordering::Greater,
                _ => ord == std::cmp::Ordering::Less,
            };
            if take_b {
                b.clone()
            } else {
                a.clone()
            }
        }
        // A SUM of values that are not numbers is not a query the engine
        // accepts, so there is nothing better to hand back than what came in.
        AggMerge::Sum | AggMerge::State => a.clone(),
    }
}

/// Merge Elasticsearch-compatible SearchResponse results from multiple nodes.
///
/// Strategy: merge hits by _score, sum total hits and shard counts.
///
/// Each response must hold its node's top `from + size` hits, unpaged (the
/// fan-out asks every node for `from: 0, size: from + size`); this merges
/// them in [`chronik_search::ranking::hit_order`] (by the request's `sort`
/// values first, when it has one) and pages once.
pub fn merge_search_responses(
    local: SearchResponse,
    peers: Vec<SearchResponse>,
    from: usize,
    size: usize,
    sort: Option<&chronik_search::sort::SortSpec>,
) -> SearchResponse {
    let mut all_hits = local.hits.hits;
    let mut shards_total = local._shards.total;
    let mut shards_successful = local._shards.successful;
    let mut shards_failed = local._shards.failed;
    // One node stopping at its time limit makes the whole answer partial.
    let mut timed_out = local.timed_out;
    let mut segments = local._segments;
    // Exact counts and aggregations: each node's partial covers the
    // partitions it leads, so they add up (finalised by the caller).
    let mut partial = local._chronik_partial;

    for peer_resp in peers {
        if let Some(p) = peer_resp._chronik_partial {
            match partial.as_mut() {
                Some(mine) => {
                    if let Err(e) = mine.merge(p) {
                        tracing::warn!("merging a peer's count/aggregations failed: {}", e);
                    }
                }
                None => partial = Some(p),
            }
        }
        timed_out |= peer_resp.timed_out;
        segments = chronik_search::api::SegmentStats::add(segments, peer_resp._segments);
        shards_total += peer_resp._shards.total;
        shards_successful += peer_resp._shards.successful;
        shards_failed += peer_resp._shards.failed;
        all_hits.extend(peer_resp.hits.hits);
    }

    // With RF=N the same document comes back from N nodes; `page` keeps one
    // copy of each (_index, _id) — the best-ranked, so the choice does not
    // depend on which node answered first.
    // The total is the number of DISTINCT documents. Summing each node's
    // total counted every replica: with RF=3 a topic holding one match
    // reported `"total": 3`. Every source returns at most `from + size` hits,
    // so fewer distinct hits than that means none was cut off and the count
    // is exact; otherwise it is a lower bound, which ES reports as "gte".
    let window = from.saturating_add(size);
    let (all_hits, found) = chronik_search::ranking::page(all_hits, from, size, sort);
    let total_value = found as u64;
    let total_relation = if found < window && !timed_out && shards_failed == 0 { "eq" } else { "gte" };

    let max_score = all_hits.first().and_then(|h| h._score);

    SearchResponse {
        took: local.took,
        timed_out,
        _shards: ShardInfo {
            total: shards_total,
            successful: shards_successful,
            skipped: 0,
            failed: shards_failed,
        },
        hits: HitsInfo {
            total: TotalHits {
                value: total_value,
                relation: total_relation.to_string(),
            },
            max_score,
            hits: all_hits,
        },
        aggregations: local.aggregations,
        _segments: segments,
        _chronik_partial: partial,
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// A second burst of concurrent fan-outs reuses the first burst's
    /// connections instead of opening new ones (each new one is a closed
    /// connection in TIME_WAIT later, and a broker under load ran out of ports).
    #[tokio::test]
    async fn peer_client_reuses_connections_across_bursts() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let n = match sock.read(&mut chunk).await { Ok(0) | Err(_) => return, Ok(n) => n };
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            buf.drain(..end + 4);
                            // Hold the answer a moment so a burst needs one connection per request.
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            if sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });

        let client = peer_client(Duration::from_secs(5), None);
        let url = format!("http://{addr}/");
        let burst = || async {
            let calls = (0..32).map(|_| client.get(&url).send());
            for r in futures::future::join_all(calls).await {
                assert_eq!(r.unwrap().text().await.unwrap(), "ok");
            }
        };
        burst().await;
        let first = accepted.load(Ordering::SeqCst);
        burst().await;
        let second = accepted.load(Ordering::SeqCst) - first;
        assert!(second <= 1, "second burst opened {second} new connections (first opened {first})");
    }

    #[test]
    fn test_is_forwarded_request_with_header() {
        let mut headers = HeaderMap::new();
        headers.insert(DEPTH_HEADER, "1".parse().unwrap());
        assert!(is_forwarded_request(&headers));
    }

    #[test]
    fn test_is_forwarded_request_high_depth() {
        let mut headers = HeaderMap::new();
        headers.insert(DEPTH_HEADER, "5".parse().unwrap());
        assert!(is_forwarded_request(&headers));
    }

    #[test]
    fn test_is_forwarded_request_without_header() {
        let headers = HeaderMap::new();
        assert!(!is_forwarded_request(&headers));
    }

    #[test]
    fn test_is_forwarded_request_depth_zero() {
        let mut headers = HeaderMap::new();
        headers.insert(DEPTH_HEADER, "0".parse().unwrap());
        assert!(!is_forwarded_request(&headers));
    }

    #[test]
    fn test_merge_vector_responses_dedup() {
        let local = VectorSearchResponse {
            results: vec![
                VectorSearchResultItem {
                    partition: 0,
                    offset: 100,
                    score: 0.9,
                    text_preview: None,
                },
                VectorSearchResultItem {
                    partition: 0,
                    offset: 200,
                    score: 0.8,
                    text_preview: None,
                },
            ],
            count: 2,
            total_vectors: 1000,
            execution_time_ms: 10,
            reranked: false,
            model: None,
            incomplete_nodes: Vec::new(),
        };

        let peer = VectorSearchResponse {
            results: vec![
                // Duplicate (0, 100) with lower score — should be dropped
                VectorSearchResultItem {
                    partition: 0,
                    offset: 100,
                    score: 0.7,
                    text_preview: None,
                },
                // New result from different partition
                VectorSearchResultItem {
                    partition: 1,
                    offset: 50,
                    score: 0.85,
                    text_preview: None,
                },
            ],
            count: 2,
            total_vectors: 2000,
            execution_time_ms: 15,
            reranked: false,
            model: None,
            incomplete_nodes: Vec::new(),
        };

        let merged = merge_vector_responses(local, vec![peer], 10);
        assert_eq!(merged.results.len(), 3); // 3 unique (partition, offset) pairs
        assert_eq!(merged.total_vectors, 3000); // 1000 + 2000
        assert_eq!(merged.results[0].score, 0.9); // Highest score first
        assert_eq!(merged.results[0].partition, 0);
        assert_eq!(merged.results[0].offset, 100);
        // (0, 100) kept score 0.9 (not 0.7)
    }

    #[test]
    fn test_merge_vector_responses_truncation() {
        let local = VectorSearchResponse {
            results: vec![
                VectorSearchResultItem {
                    partition: 0,
                    offset: 1,
                    score: 0.9,
                    text_preview: None,
                },
                VectorSearchResultItem {
                    partition: 0,
                    offset: 2,
                    score: 0.8,
                    text_preview: None,
                },
            ],
            count: 2,
            total_vectors: 100,
            execution_time_ms: 5,
            reranked: false,
            model: None,
            incomplete_nodes: Vec::new(),
        };

        let peer = VectorSearchResponse {
            results: vec![VectorSearchResultItem {
                partition: 1,
                offset: 1,
                score: 0.85,
                text_preview: None,
            }],
            count: 1,
            total_vectors: 200,
            execution_time_ms: 8,
            reranked: false,
            model: None,
            incomplete_nodes: Vec::new(),
        };

        let merged = merge_vector_responses(local, vec![peer], 2); // k=2
        assert_eq!(merged.results.len(), 2);
        assert_eq!(merged.results[0].score, 0.9);
        assert_eq!(merged.results[1].score, 0.85);
    }

    #[test]
    fn test_merge_hybrid_responses() {
        let local = HybridSearchResponse {
            results: vec![HybridSearchResultItem {
                partition: 0,
                offset: 10,
                score: 0.5,
                vector_rank: Some(1),
                text_rank: Some(2),
                text_preview: None,
            }],
            count: 1,
            vector_results_count: 5,
            text_results_count: 3,
            execution_time_ms: 20,
            reranked: false,
            model: None,
            incomplete_nodes: Vec::new(),
        };

        let peer = HybridSearchResponse {
            results: vec![HybridSearchResultItem {
                partition: 1,
                offset: 20,
                score: 0.7,
                vector_rank: Some(1),
                text_rank: None,
                text_preview: None,
            }],
            count: 1,
            vector_results_count: 8,
            text_results_count: 2,
            execution_time_ms: 25,
            reranked: false,
            model: None,
            incomplete_nodes: Vec::new(),
        };

        let merged = merge_hybrid_responses(local, vec![peer], 10);
        assert_eq!(merged.results.len(), 2);
        assert_eq!(merged.results[0].score, 0.7); // Higher score first
        assert_eq!(merged.vector_results_count, 13); // 5 + 8
        assert_eq!(merged.text_results_count, 5); // 3 + 2
    }

    #[test]
    fn test_merge_sql_responses_union() {
        let local = SqlResponse {
            columns: vec!["id".to_string(), "name".to_string()],
            rows: vec![{
                let mut row = HashMap::new();
                row.insert("id".to_string(), serde_json::json!(1));
                row.insert("name".to_string(), serde_json::json!("Alice"));
                row
            }],
            row_count: 1,
            execution_time_ms: 10,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };

        let peer = SqlResponse {
            columns: vec!["id".to_string(), "name".to_string()],
            rows: vec![{
                let mut row = HashMap::new();
                row.insert("id".to_string(), serde_json::json!(2));
                row.insert("name".to_string(), serde_json::json!("Bob"));
                row
            }],
            row_count: 1,
            execution_time_ms: 12,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };

        let merged = merge_sql_responses(local, vec![peer], 100, &MergePlan::default());
        assert_eq!(merged.row_count, 2);
        assert_eq!(merged.rows.len(), 2);
        assert!(!merged.truncated);
    }

    #[test]
    fn test_merge_sql_responses_truncation() {
        let local = SqlResponse {
            columns: vec!["id".to_string()],
            rows: vec![
                {
                    let mut row = HashMap::new();
                    row.insert("id".to_string(), serde_json::json!(1));
                    row
                },
                {
                    let mut row = HashMap::new();
                    row.insert("id".to_string(), serde_json::json!(2));
                    row
                },
            ],
            row_count: 2,
            execution_time_ms: 5,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };

        let peer = SqlResponse {
            columns: vec!["id".to_string()],
            rows: vec![{
                let mut row = HashMap::new();
                row.insert("id".to_string(), serde_json::json!(3));
                row
            }],
            row_count: 1,
            execution_time_ms: 8,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };

        let merged = merge_sql_responses(local, vec![peer], 2, &MergePlan::default()); // limit=2
        assert_eq!(merged.row_count, 2);
        assert!(merged.truncated);
    }

    /// #225: a node the row cap cut leaves rows out even when the union fits
    /// the limit, so the merge stays truncated.
    #[test]
    fn a_node_cut_by_the_row_cap_keeps_the_merge_truncated() {
        let response = |ids: &[i64], truncated: bool| SqlResponse {
            columns: vec!["id".to_string()],
            rows: ids.iter().map(|i| HashMap::from([("id".to_string(), serde_json::json!(i))])).collect(),
            row_count: ids.len(),
            execution_time_ms: 1,
            truncated,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        let merged = merge_sql_responses(response(&[1, 2], true), vec![response(&[], false)], 2, &MergePlan::default());
        assert_eq!(merged.row_count, 2);
        assert!(merged.truncated, "the coordinator's own answer was cut");
        let merged = merge_sql_responses(response(&[], false), vec![response(&[1], true)], 2, &MergePlan::default());
        assert!(merged.truncated, "a peer's answer was cut");
        let merged = merge_sql_responses(response(&[1], false), vec![response(&[2], false)], 2, &MergePlan::default());
        assert!(!merged.truncated, "nothing cut anywhere");
    }

    #[tokio::test]
    async fn test_peer_url_computation() {
        // Simulate ClusterConfig peers
        let config = ClusterConfig {
            enabled: true,
            node_id: 2,
            data_dir: "/tmp".to_string(),
            replication_factor: 3,
            min_insync_replicas: 2,
            peers: vec![
                chronik_config::NodeConfig {
                    id: 1,
                    kafka: "192.0.2.1:9092".to_string(),
                    wal: "192.0.2.1:9291".to_string(),
                    raft: "192.0.2.1:5001".to_string(),
                    replication: None,
                    addr: None,
                    raft_port: None,
                },
                chronik_config::NodeConfig {
                    id: 2,
                    kafka: "192.0.2.2:9093".to_string(),
                    wal: "192.0.2.2:9292".to_string(),
                    raft: "192.0.2.2:5002".to_string(),
                    replication: None,
                    addr: None,
                    raft_port: None,
                },
                chronik_config::NodeConfig {
                    id: 3,
                    kafka: "192.0.2.3:9094".to_string(),
                    wal: "192.0.2.3:9293".to_string(),
                    raft: "192.0.2.3:5003".to_string(),
                    replication: None,
                    addr: None,
                    raft_port: None,
                },
            ],
            bind: None,
            advertise: None,
            gossip: None,
            auto_recover: true,
        };

        // Defensively isolate this test from stray env vars that may have
        // been set by a previous test in the suite (the new resolution
        // order in `QueryRouter::new` consults env first).
        std::env::remove_var("CHRONIK_UNIFIED_API_PORT");
        std::env::remove_var("CHRONIK_UNIFIED_API_PORT_NODE_1");
        std::env::remove_var("CHRONIK_UNIFIED_API_PORT_NODE_3");

        let router = QueryRouter::new(&config);
        assert_eq!(router.all_peers().len(), 2); // Excludes self (node 2)
        assert_eq!(router.all_peers()[0].node_id, 1);
        // Per-peer port = 6091 + peer.id, matches main.rs's bind logic.
        // Previously this asserted 6092 for every peer — that was the bug
        // that hid a third of the data on every distributed search in
        // multi-port single-host configs (and was wrong in multi-host
        // configs too, just less visibly because hosts differ).
        assert_eq!(router.all_peers()[0].url, "http://192.0.2.1:6092");
        assert_eq!(router.all_peers()[1].node_id, 3);
        assert_eq!(router.all_peers()[1].url, "http://192.0.2.3:6094");
        assert_eq!(router.self_node_id, 2);

        // Membership changes come from the catalog: node 4 added with
        // `cluster add-node` (in no config here), node 3 removed. A clone
        // (what the handlers hold) sees the change too.
        let held = router.clone();
        let store = chronik_common::metadata::InMemoryMetadataStore::new();
        for (id, host) in [(1, "192.0.2.1"), (2, "192.0.2.2"), (4, "192.0.2.4")] {
            store
                .register_broker(chronik_common::metadata::traits::BrokerMetadata {
                    broker_id: id,
                    host: host.to_string(),
                    port: 9092,
                    rack: None,
                    status: chronik_common::metadata::traits::BrokerStatus::Online,
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                })
                .await
                .unwrap();
        }
        router.refresh_peers(&store).await;
        let urls: Vec<(u64, String)> = held.all_peers().into_iter().map(|p| (p.node_id, p.url)).collect();
        assert_eq!(
            urls,
            vec![(1, "http://192.0.2.1:6092".to_string()), (4, "http://192.0.2.4:6095".to_string())]
        );
    }

    #[test]
    fn test_peer_url_respects_per_node_env_override() {
        // Operator escape hatch: per-peer port via CHRONIK_UNIFIED_API_PORT_NODE_{id}
        // overrides the offset-derived default. Useful when a deployment
        // moves a node to a non-default port.
        //
        // Uses a high node-id (99) that no other test references, so it's
        // safe to run in parallel without `serial_test` — the env var name
        // contains the node id and won't clash with the default-port test.
        std::env::set_var("CHRONIK_UNIFIED_API_PORT_NODE_99", "16099");
        let config = ClusterConfig {
            enabled: true,
            node_id: 1,
            data_dir: "/tmp".to_string(),
            replication_factor: 3,
            min_insync_replicas: 2,
            peers: vec![chronik_config::NodeConfig {
                id: 99,
                kafka: "remote-host:9092".to_string(),
                wal: "remote-host:9291".to_string(),
                raft: "remote-host:5001".to_string(),
                replication: None,
                addr: None,
                raft_port: None,
            }],
            bind: None,
            advertise: None,
            gossip: None,
            auto_recover: true,
        };
        let router = QueryRouter::new(&config);
        assert_eq!(router.all_peers().len(), 1);
        assert_eq!(router.all_peers()[0].url, "http://remote-host:16099");
        std::env::remove_var("CHRONIK_UNIFIED_API_PORT_NODE_99");
    }
}

#[cfg(test)]
mod partition_ownership_tests {
    use super::*;

    /// A router with a known partition map and no peers to talk to.
    pub(super) fn router_with(self_node_id: u64, leaders: &[(&str, &[(u32, u64)])]) -> QueryRouter {
        let mut map = PartitionMap::default();
        for (topic, entries) in leaders {
            let per_topic: HashMap<u32, u64> = entries.iter().copied().collect();
            // Replicas: everyone replicates everything (RF = node_count), which
            // is the configuration #22 is about.
            let replicas: HashMap<u32, Vec<u64>> =
                entries.iter().map(|(p, _)| (*p, vec![1, 2, 3])).collect();
            map.leaders.insert(topic.to_string(), per_topic);
            map.replicas.insert(topic.to_string(), replicas);
        }

        QueryRouter {
            client: Client::new(),
            peers: Default::default(),
            self_node_id,
            scheme: "http",
            env_port: None,
            partition_map: Arc::new(RwLock::new(map)),
        }
    }

    /// #22, stated as a test: at RF=node_count every node is a replica of every
    /// partition, so a replica-based predicate said "everything is local, skip
    /// the fan-out" — on every node. Each then answered from whatever it could
    /// see locally, which is a partial and node-dependent subset. Leadership is
    /// what decides.
    #[tokio::test]
    async fn every_node_fans_out_at_full_replication() {
        let leaders: &[(u32, u64)] = &[(0, 1), (1, 2), (2, 3)];

        for node in [1u64, 2, 3] {
            let router = router_with(node, &[("orders", leaders)]);
            assert!(
                !router.leads_all_partitions().await,
                "node {} leads only one of three partitions and must fan out",
                node
            );
        }
    }

    /// A router whose partitions have these in-sync sets.
    fn router_in_sync(self_node_id: u64, topics: &[(&str, &[(u32, &[u64])])]) -> QueryRouter {
        let router = router_with(self_node_id, &[]);
        {
            let mut map = router.partition_map.try_write().unwrap();
            for (topic, partitions) in topics {
                let in_sync: HashMap<u32, Vec<u64>> =
                    partitions.iter().map(|(p, isr)| (*p, isr.to_vec())).collect();
                let leaders: HashMap<u32, u64> =
                    partitions.iter().map(|(p, isr)| (*p, isr[0])).collect();
                map.replicas.insert(topic.to_string(), in_sync.clone());
                map.leaders.insert(topic.to_string(), leaders);
                map.in_sync.insert(topic.to_string(), in_sync);
            }
        }
        router
    }

    fn topics(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// A node answers a whole query alone only if it holds an in-sync copy of
    /// every partition of every topic the query reads; this node comes first.
    #[tokio::test]
    async fn holders_of_all_are_the_nodes_in_sync_everywhere() {
        let all: &[u64] = &[1, 2, 3];
        let router = router_in_sync(2, &[("m", &[(0, all), (1, all)]), ("tr", &[(0, all)])]);
        assert_eq!(router.holders_of_all(&topics(&["m", "tr"])).await, vec![2, 1, 3]);

        // Node 3 fell out of one partition's in-sync set, node 2 out of another's.
        let router = router_in_sync(
            2,
            &[("m", &[(0, &[1, 2, 3]), (1, &[1, 3])]), ("tr", &[(0, &[3, 1])])],
        );
        assert_eq!(router.holders_of_all(&topics(&["m", "tr"])).await, vec![1, 3]);
        assert_eq!(router.holders_of_all(&topics(&["tr"])).await, vec![1, 3]);

        // Replication factor below the node count: nobody holds everything.
        let router = router_in_sync(1, &[("m", &[(0, &[1, 2]), (1, &[2, 3]), (2, &[3, 1])])]);
        assert!(router.holders_of_all(&topics(&["m"])).await.is_empty());

        // A topic the map does not know: no one can be shown to hold it.
        assert!(router.holders_of_all(&topics(&["m", "unknown"])).await.is_empty());
    }

    /// What a node answering alone reads: every partition it holds a copy of.
    #[tokio::test]
    async fn replica_partitions_are_led_and_followed_ones() {
        let router = router_in_sync(2, &[("m", &[(0, &[1, 2]), (1, &[2, 3]), (2, &[3, 1])])]);
        let held = router.replica_partitions("m").await.unwrap();
        assert_eq!(held, [0, 1].into_iter().collect::<HashSet<i32>>());
        assert_eq!(router.led_partitions("m").await.unwrap(), [1].into_iter().collect());
        assert!(router.replica_partitions("unknown").await.is_none());
    }

    /// The three nodes' led sets must partition the topic: every partition
    /// covered, none twice. That is what makes the merged result correct.
    #[tokio::test]
    async fn led_partitions_cover_every_partition_exactly_once() {
        let leaders: &[(u32, u64)] = &[(0, 1), (1, 2), (2, 3), (3, 1)];

        let mut seen: Vec<i32> = Vec::new();
        for node in [1u64, 2, 3] {
            let router = router_with(node, &[("orders", leaders)]);
            let led = router
                .led_partitions("orders")
                .await
                .expect("topic is mapped");
            seen.extend(led);
        }

        seen.sort_unstable();
        assert_eq!(
            seen,
            vec![0, 1, 2, 3],
            "partitions must be covered exactly once"
        );
    }

    /// A single node leads everything, so there is nothing to merge and no
    /// reason to pay for a fan-out.
    #[tokio::test]
    async fn a_lone_node_skips_the_fan_out() {
        let router = router_with(1, &[("orders", &[(0, 1), (1, 1), (2, 1)])]);
        assert!(router.leads_all_partitions().await);
    }

    /// An unmapped topic means "no opinion — serve everything", not "serve
    /// nothing". Returning an empty set here would make a query silently
    /// under-report while the map was still being populated, which is
    /// indistinguishable from data loss.
    #[tokio::test]
    async fn an_unmapped_topic_has_no_ownership_opinion() {
        let router = router_with(1, &[("orders", &[(0, 1)])]);
        assert!(router.led_partitions("not-a-topic").await.is_none());
    }

    /// With no map at all, neither predicate may claim the node can answer
    /// alone — a fresh node must not decide to skip the fan-out before it knows
    /// anything.
    #[tokio::test]
    async fn an_empty_map_never_claims_to_lead_everything() {
        let router = router_with(1, &[]);
        assert!(!router.leads_all_partitions().await);
    }
}

/// Issue #57: a fan-out that lost peers reported only what came back, and the
/// merge turned that into a confident wrong number.
#[cfg(test)]
mod fan_out_completeness_tests {
    use super::*;

    /// A fan-out with nothing missing is complete, and that is what lets a
    /// merge be trusted.
    #[test]
    fn a_full_fan_out_is_complete() {
        let fan_out: FanOut<u8> = FanOut { responses: vec![1, 2], failures: Vec::new() };
        assert!(fan_out.is_complete());
        assert_eq!(fan_out.failure_summary(), "");
    }

    /// The failure has to survive to the caller. Returning the responses alone
    /// is what let `SELECT COUNT(*)` answer 0 for a topic holding 2.55M records.
    #[test]
    fn a_lost_peer_is_reported_not_dropped() {
        let fan_out: FanOut<u8> = FanOut {
            responses: vec![7],
            failures: vec![
                PeerFailure { node_id: 2, reason: "peer returned HTTP 503".into() },
                PeerFailure {
                    node_id: 3,
                    reason: "peer did not answer within the query timeout".into(),
                },
            ],
        };

        assert!(
            !fan_out.is_complete(),
            "two peers did not answer, so this answer is not the cluster's"
        );

        let summary = fan_out.failure_summary();
        assert!(summary.contains("node 2"), "{summary}");
        assert!(summary.contains("node 3"), "{summary}");
        assert!(
            summary.contains("timeout"),
            "the reason has to reach the operator, not just the count: {summary}"
        );

        // And the partial-answer path keeps one line per node.
        let (responses, missing) = fan_out.into_parts();
        assert_eq!(responses, vec![7]);
        assert_eq!(missing.len(), 2);
    }

    /// An empty target list is not a failure: there was no one to ask.
    #[test]
    fn asking_nobody_is_complete() {
        let fan_out: FanOut<u8> = FanOut::default();
        assert!(fan_out.is_complete());
        assert!(fan_out.responses.is_empty());
    }

    /// Which peers a query actually depends on. A node that leads none of the
    /// queried partitions contributes nothing, so refusing a query because it
    /// is down would take away an answer that is in fact complete — the shape
    /// of a cluster deliberately running one node short, where leadership has
    /// already failed over to the nodes that remain.
    #[tokio::test]
    async fn only_peers_leading_the_queried_data_are_load_bearing() {
        // Node 3 is down and leads nothing; 1 and 2 share the partitions.
        let router = super::partition_ownership_tests::router_with(
            1,
            &[("orders", &[(0, 1), (1, 2), (2, 2)][..])],
        );

        let needed = router
            .peers_leading_any(&HashSet::from(["orders".to_string()]))
            .await;
        assert_eq!(
            needed,
            HashSet::from([2]),
            "only node 2 leads data this node does not; node 3 leads nothing and \
             this node itself answered locally"
        );
        assert!(
            !needed.contains(&3),
            "a node that leads no partition must not be able to refuse the query"
        );
        assert!(
            !needed.contains(&1),
            "the coordinator answers locally, so it is never its own peer"
        );

        // A topic the query does not touch must not drag its leaders in.
        let other = router
            .peers_leading_any(&HashSet::from(["unrelated".to_string()]))
            .await;
        assert!(other.is_empty());
    }

    /// And once a down node does lead part of the data, it becomes load-bearing
    /// again — this is the case that must refuse.
    #[tokio::test]
    async fn a_peer_leading_queried_data_is_load_bearing() {
        let router = super::partition_ownership_tests::router_with(
            1,
            &[("orders", &[(0, 1), (1, 2), (2, 3)][..])],
        );
        let needed = router
            .peers_leading_any(&HashSet::from(["orders".to_string()]))
            .await;
        assert_eq!(needed, HashSet::from([2, 3]));
    }

    /// `_shards.failed` is how an Elasticsearch client learns an answer is
    /// partial. `merge_search_responses` sums the shards of the nodes that
    /// *replied*, so without this a search missing a whole node still claimed
    /// every shard succeeded.
    #[test]
    fn unanswered_peers_show_up_in_the_shard_counters() {
        fn resp(total: u32, successful: u32) -> chronik_search::api::SearchResponse {
            chronik_search::api::SearchResponse {
                took: 1,
                timed_out: false,
                _shards: chronik_search::api::ShardInfo {
                    total,
                    successful,
                    skipped: 0,
                    failed: 0,
                },
                hits: chronik_search::api::HitsInfo {
                    total: chronik_search::api::TotalHits {
                        value: 0,
                        relation: "eq".to_string(),
                    },
                    max_score: None,
                    hits: Vec::new(),
                },
                aggregations: None,
                _segments: None,
                _chronik_partial: None,
            }
        }

        let mut complete = resp(3, 3);
        note_unanswered_peers(&mut complete, 0);
        assert_eq!(complete._shards.failed, 0);
        assert_eq!(complete._shards.total, 3, "nothing missing, nothing added");

        let mut partial = resp(2, 2);
        note_unanswered_peers(&mut partial, 2);
        assert_eq!(
            partial._shards.failed, 2,
            "a client checking _shards.failed must see the two nodes that went missing"
        );
        assert_eq!(
            partial._shards.total, 4,
            "and total must count the shards that were supposed to answer"
        );
        assert_eq!(complete.hits.total.relation, "eq");
        assert_eq!(partial.hits.total.relation, "gte", "the missing nodes' records are not counted");
    }

    /// With RF=3 every node holds every record and answers with it. The hits
    /// were already deduplicated, but the total summed each node's own count,
    /// so one matching record reported `"total": 3`.
    #[test]
    fn search_total_counts_each_document_once_across_replicas() {
        fn resp(ids: &[&str]) -> chronik_search::api::SearchResponse {
            let hits: Vec<chronik_search::api::Hit> = ids
                .iter()
                .map(|id| chronik_search::api::Hit {
                    _index: "t".to_string(),
                    _id: id.to_string(),
                    _score: Some(1.0),
                    _source: serde_json::json!({}),
                    highlight: None,
                    sort: None,
                })
                .collect();
            chronik_search::api::SearchResponse {
                took: 1,
                timed_out: false,
                _shards: chronik_search::api::ShardInfo { total: 1, successful: 1, skipped: 0, failed: 0 },
                hits: chronik_search::api::HitsInfo {
                    total: chronik_search::api::TotalHits {
                        value: hits.len() as u64,
                        relation: "eq".to_string(),
                    },
                    max_score: Some(1.0),
                    hits,
                },
                aggregations: None,
                _segments: None,
                _chronik_partial: None,
            }
        }

        let merged = merge_search_responses(resp(&["0-42"]), vec![resp(&["0-42"]), resp(&["0-42"])], 0, 10, None);
        assert_eq!(merged.hits.hits.len(), 1);
        assert_eq!(merged.hits.total.value, 1, "one record, three replicas");
        assert_eq!(merged.hits.total.relation, "eq");

        // Disjoint partitions led by different nodes still add up.
        let merged = merge_search_responses(resp(&["0-1"]), vec![resp(&["1-1"]), resp(&["2-1", "0-1"])], 0, 10, None);
        assert_eq!(merged.hits.total.value, 3);

        // Hitting `size` means a source may have been cut off: a lower bound.
        let merged = merge_search_responses(resp(&["0-1", "0-2"]), vec![resp(&["0-3"])], 0, 2, None);
        assert_eq!(merged.hits.hits.len(), 2);
        assert_eq!(merged.hits.total.value, 3);

        // One node stopping at its time limit makes the merged answer partial,
        // and its count a lower bound, however few hits came back.
        let mut slow = resp(&["1-7"]);
        slow.timed_out = true;
        let merged = merge_search_responses(resp(&["0-1"]), vec![slow], 0, 10, None);
        assert!(merged.timed_out, "a peer's timed_out must survive the merge");
        assert_eq!(merged.hits.total.value, 2);
        assert_eq!(merged.hits.total.relation, "gte");
        // A node that could not search an archive (damaged, awaiting its
        // rebuild) answers partially, in `_shards.failed`: the merged total is
        // a lower bound too, though it recounts the hits itself.
        let mut missing_archive = resp(&["1-7"]);
        missing_archive._shards.failed = 1;
        let merged = merge_search_responses(resp(&["0-1"]), vec![missing_archive], 0, 10, None);
        assert_eq!(merged.hits.total.value, 2);
        assert_eq!(merged.hits.total.relation, "gte", "a node's failed shard must survive the merge");
        assert_eq!(merged._shards.failed, 1);
        // Paging happens once, on the merged list: three nodes each hold their
        // top `from + size`; page 2 is the merged list's hits 3-4, and pages
        // tile it with no repeats. (Each node skipping `from` itself lost them.)
        let nodes = || {
            (
                resp(&["0-1", "0-4", "0-7"]),
                vec![resp(&["1-2", "1-5", "1-8"]), resp(&["2-3", "2-6", "0-1"])],
            )
        };
        let mut seen = Vec::new();
        for from in [0, 2, 4, 6, 8] {
            let (l, p) = nodes();
            let page = merge_search_responses(l, p, from, 2, None);
            assert!(page.hits.hits.len() <= 2);
            seen.extend(page.hits.hits.into_iter().map(|h| h._id));
        }
        let (l, p) = nodes();
        let all: Vec<String> =
            merge_search_responses(l, p, 0, 100, None).hits.hits.into_iter().map(|h| h._id).collect();
        assert_eq!(all.len(), 8, "eight distinct records");
        assert_eq!(seen, all, "pages tile the merged list exactly");

        let mut slow_local = resp(&[]);
        slow_local.timed_out = true;
        assert!(merge_search_responses(slow_local, vec![resp(&["0-1"])], 0, 10, None).timed_out);
        assert_eq!(merged.hits.total.relation, "gte");
    }
}

#[cfg(test)]
mod sql_merge_tests {
    use super::*;

    fn row(pairs: &[(&str, i64)]) -> HashMap<String, serde_json::Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::from(*v)))
            .collect()
    }

    fn resp(columns: &[&str], rows: Vec<HashMap<String, serde_json::Value>>) -> SqlResponse {
        SqlResponse {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            row_count: rows.len(),
            rows,
            execution_time_ms: 1,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        }
    }

    #[test]
    fn a_projection_is_concatenated() {
        assert_eq!(
            sql_merge_strategy("SELECT _offset, _value FROM orders"),
            SqlMerge::Concatenate(MergePlan::default())
        );
        assert_eq!(
            sql_merge_strategy("SELECT * FROM orders"),
            SqlMerge::Concatenate(MergePlan::default())
        );
    }

    /// #42: a fanned-out `SELECT *` can match zero rows on the coordinator (the
    /// partitions live on peers), so its `columns` is empty. The merge must
    /// recover the column set from a peer instead of returning populated `rows`
    /// with `columns: []`.
    #[test]
    fn projection_merge_recovers_columns_from_a_peer_when_local_is_empty() {
        let local = resp(&[], vec![]); // coordinator held no matching rows
        let peer = resp(
            &["_offset", "_value"],
            vec![row(&[("_offset", 7), ("_value", 42)])],
        );
        let merged = merge_sql_responses(local, vec![peer], 100, &MergePlan::default());
        assert_eq!(
            merged.columns,
            vec!["_offset", "_value"],
            "#42: merged columns must be recovered from the peer, not left empty"
        );
        assert_eq!(merged.row_count, 1);
    }

    /// Same guard on the aggregate path: an empty local column set must not
    /// silently drop the peer's aggregate.
    #[test]
    fn aggregate_merge_recovers_columns_when_local_is_empty() {
        let local = resp(&[], vec![]);
        let peer = resp(&["n"], vec![row(&[("n", 5)])]);
        let merged = merge_scalar_aggregate(local, vec![peer], &[AggMerge::Sum]);
        assert_eq!(merged.columns, vec!["n"]);
        assert_eq!(merged.rows[0].get("n"), Some(&serde_json::Value::from(5)));
    }

    #[test]
    fn count_and_sum_are_summed_min_and_max_are_extrema() {
        assert_eq!(
            scalar_ops("SELECT COUNT(*) FROM orders"),
            vec![AggMerge::Sum]
        );
        assert_eq!(
            scalar_ops("SELECT SUM(amount), MIN(amount), MAX(amount) FROM orders"),
            vec![AggMerge::Sum, AggMerge::Min, AggMerge::Max]
        );
    }

    /// The whole point of this analysis: three partial counts must become one
    /// total, not three rows.
    #[test]
    fn partial_counts_become_one_total() {
        let local = resp(&["c"], vec![row(&[("c", 0)])]);
        let peers = vec![
            resp(&["c"], vec![row(&[("c", 59)])]),
            resp(&["c"], vec![row(&[("c", 1)])]),
        ];

        let merged = merge_scalar_aggregate(local, peers, &[AggMerge::Sum]);
        assert_eq!(merged.row_count, 1, "a scalar aggregate returns one row");
        assert_eq!(merged.rows[0]["c"], serde_json::Value::from(60));
    }

    /// A summed COUNT must stay an integer — 60, not 60.0.
    #[test]
    fn summed_counts_stay_integers() {
        let merged = merge_scalar_aggregate(
            resp(&["c"], vec![row(&[("c", 2)])]),
            vec![resp(&["c"], vec![row(&[("c", 3)])])],
            &[AggMerge::Sum],
        );
        assert!(
            merged.rows[0]["c"].is_i64(),
            "got {:?}",
            merged.rows[0]["c"]
        );
        assert_eq!(merged.rows[0]["c"], serde_json::Value::from(5));
    }

    #[test]
    fn min_and_max_pick_extremes_not_sums() {
        let local = resp(&["lo", "hi"], vec![row(&[("lo", 5), ("hi", 5)])]);
        let peers = vec![resp(&["lo", "hi"], vec![row(&[("lo", 2), ("hi", 9)])])];
        let merged = merge_scalar_aggregate(local, peers, &[AggMerge::Min, AggMerge::Max]);
        assert_eq!(merged.rows[0]["lo"], serde_json::Value::from(2));
        assert_eq!(merged.rows[0]["hi"], serde_json::Value::from(9));
    }

    /// AVG must be refused, not approximated.
    ///
    /// The average of per-node derived equals the true average only when every
    /// node holds the same number of rows, which a partitioned topic does not
    /// guarantee. So the nodes are asked for the sum and the count instead, and
    /// the division happens once — exact however the rows are spread.
    #[test]
    fn avg_is_carried_as_a_sum_and_a_count() {
        let SqlMerge::ScalarAggregate { how, post } =
            sql_merge_strategy("SELECT AVG(amount) AS avg_amount FROM orders")
        else {
            panic!("AVG should now be answered");
        };
        assert_eq!(how, vec![AggMerge::Sum, AggMerge::Sum]);
        let node_sql = post
            .node_sql
            .as_deref()
            .expect("nodes get a rewritten query");
        assert!(
            node_sql.contains("SUM(amount)") && node_sql.contains("COUNT(amount)"),
            "the nodes must be asked for a sum and a count, got {node_sql}"
        );
        assert!(
            !node_sql.contains("AVG"),
            "no node should compute an average of its own rows"
        );

        // Two nodes holding very different row counts: the naive mean of the
        // per-node derived would be 15, the true average is 12.
        let avg = &post.derived[0];
        let mut merged = SqlResponse {
            columns: vec![avg.sum.clone(), avg.count.clone()],
            rows: vec![HashMap::from([
                (avg.sum.clone(), serde_json::Value::from(1200)),
                (avg.count.clone(), serde_json::Value::from(100)),
            ])],
            row_count: 1,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        finish_derived(&mut merged, &post.derived);
        assert_eq!(merged.columns, vec!["avg_amount".to_string()]);
        assert_eq!(merged.rows[0]["avg_amount"], serde_json::Value::from(12.0));
    }

    /// Dividing by a zero count is no rows, not zero.
    #[test]
    fn an_average_over_no_rows_is_null() {
        let derived = vec![DerivedColumn {
            output: "a".into(),
            kind: Derived::Average,
            sum: "s".into(),
            count: "n".into(),
            sum_sq: None,
        }];
        let mut merged = SqlResponse {
            columns: vec!["s".into(), "n".into()],
            rows: vec![HashMap::from([
                ("s".to_string(), serde_json::Value::Null),
                ("n".to_string(), serde_json::Value::from(0)),
            ])],
            row_count: 1,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        finish_derived(&mut merged, &derived);
        assert!(merged.rows[0]["a"].is_null());
    }

    /// An unnamed AVG used to be refused: the nodes are asked for a sum and a
    /// count, so the column the engine would have generated is for an
    /// expression that is no longer in the query, and there was nowhere to put
    /// the average back. The nodes are now asked for that name too, so the
    /// average comes back under the expression the caller wrote.
    #[test]
    fn an_unnamed_avg_is_answered_under_the_name_the_caller_wrote() {
        let SqlMerge::ScalarAggregate { post, .. } =
            sql_merge_strategy("SELECT AVG(amount) FROM orders")
        else {
            panic!("an unnamed average is answered, not refused");
        };
        assert_eq!(post.derived.len(), 1);
        assert_eq!(post.derived[0].output, "AVG(amount)");
    }

    /// GROUP BY is re-aggregated by key across nodes: the same key arrives once
    /// per node and the partial groups are combined.
    #[test]
    fn group_by_is_re_aggregated_by_key() {
        let SqlMerge::GroupedAggregate { how, .. } =
            sql_merge_strategy("SELECT k, COUNT(*) AS c FROM orders GROUP BY k")
        else {
            panic!("GROUP BY should now merge by key");
        };
        assert_eq!(
            how,
            vec![None, Some(AggMerge::Sum)],
            "k is a key, c a count"
        );

        // Three nodes, each having grouped only its own partitions.
        let local = resp(&["k", "c"], vec![row(&[("k", 1), ("c", 10)])]);
        let peers = vec![
            resp(
                &["k", "c"],
                vec![row(&[("k", 1), ("c", 5)]), row(&[("k", 2), ("c", 7)])],
            ),
            resp(&["k", "c"], vec![row(&[("k", 2), ("c", 3)])]),
        ];
        let merged = merge_grouped_aggregate(local, peers, &how, &MergePlan::default(), 1000);
        assert_eq!(merged.rows.len(), 2, "two distinct keys, not four partials");

        let mut counts: Vec<(i64, i64)> = merged
            .rows
            .iter()
            .map(|r| (r["k"].as_i64().unwrap(), r["c"].as_i64().unwrap()))
            .collect();
        counts.sort();
        assert_eq!(counts, vec![(1, 15), (2, 10)]);
    }

    /// DISTINCT is the same merge with every column a key, so a value held by
    /// two nodes collapses to one row instead of surviving twice.
    #[test]
    fn distinct_collapses_values_held_by_more_than_one_node() {
        let SqlMerge::GroupedAggregate { how, .. } =
            sql_merge_strategy("SELECT DISTINCT k FROM orders")
        else {
            panic!("DISTINCT should now merge by key");
        };
        assert_eq!(how, vec![None]);

        let local = resp(&["k"], vec![row(&[("k", 1)])]);
        let peers = vec![
            resp(&["k"], vec![row(&[("k", 1)]), row(&[("k", 2)])]),
            resp(&["k"], vec![row(&[("k", 1)])]),
        ];
        let merged = merge_grouped_aggregate(local, peers, &how, &MergePlan::default(), 1000);
        assert_eq!(merged.rows.len(), 2, "k=1 was held by all three nodes");
    }

    /// A per-node LIMIT drops groups before the groups combine, so the nodes are
    /// sent the query without it and it lands on the merged groups instead.
    /// This is the top-N-by-group every grouped dashboard is made of.
    #[test]
    fn group_by_with_a_limit_runs_the_nodes_without_it() {
        let SqlMerge::GroupedAggregate { how, post } =
            sql_merge_strategy("SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC LIMIT 2")
        else {
            panic!("GROUP BY with LIMIT should now be answered");
        };
        assert_eq!(
            post.node_sql.as_deref(),
            Some("SELECT k, COUNT(*) AS c FROM t GROUP BY k"),
            "the nodes must not apply the caller's ORDER BY or LIMIT"
        );
        assert_eq!(post.limit, Some(2));

        // k=2 is the largest group overall (11) while being the smaller of the
        // two groups on one node, which is exactly what a per-node LIMIT 2
        // would have thrown away.
        let local = resp(&["k", "c"], vec![row(&[("k", 1), ("c", 4)])]);
        let peers = vec![
            resp(
                &["k", "c"],
                vec![row(&[("k", 2), ("c", 9)]), row(&[("k", 3), ("c", 1)])],
            ),
            resp(
                &["k", "c"],
                vec![row(&[("k", 2), ("c", 2)]), row(&[("k", 1), ("c", 1)])],
            ),
        ];
        let merged = merge_grouped_aggregate(local, peers, &how, &post, 1000);
        let ranked: Vec<(i64, i64)> = merged
            .rows
            .iter()
            .map(|r| (r["k"].as_i64().unwrap(), r["c"].as_i64().unwrap()))
            .collect();
        assert_eq!(ranked, vec![(2, 11), (1, 5)], "the top two groups overall");
    }

    /// A threshold belongs to the combined groups. Left with the nodes, a group
    /// of 4 + 4 would be dropped by both for failing `> 5`, when together it is
    /// 8 and clears it.
    #[test]
    fn having_filters_the_combined_groups_not_each_node_s() {
        let SqlMerge::GroupedAggregate { how, post } =
            sql_merge_strategy("SELECT k, COUNT(*) AS c FROM t GROUP BY k HAVING COUNT(*) > 5")
        else {
            panic!("GROUP BY with HAVING should now be answered");
        };
        assert_eq!(
            post.node_sql.as_deref(),
            Some("SELECT k, COUNT(*) AS c FROM t GROUP BY k"),
            "the nodes must not apply the threshold to their own partials"
        );

        let local = resp(&["k", "c"], vec![row(&[("k", 1), ("c", 4)])]);
        let peers = vec![
            resp(
                &["k", "c"],
                vec![row(&[("k", 1), ("c", 4)]), row(&[("k", 2), ("c", 2)])],
            ),
            resp(&["k", "c"], vec![row(&[("k", 2), ("c", 1)])]),
        ];
        let merged = merge_grouped_aggregate(local, peers, &how, &post, 1000);
        let kept: Vec<(i64, i64)> = merged
            .rows
            .iter()
            .map(|r| (r["k"].as_i64().unwrap(), r["c"].as_i64().unwrap()))
            .collect();
        assert_eq!(
            kept,
            vec![(1, 8)],
            "k=1 is 8 once combined and stays; k=2 is 3 and goes"
        );
    }

    /// The threshold may be written either way round, and joined with AND/OR.
    #[test]
    fn having_handles_the_comparison_either_way_round() {
        let plan = |sql: &str| match sql_merge_strategy(sql) {
            SqlMerge::GroupedAggregate { post, .. } => post.having.expect("a predicate"),
            other => panic!("expected a grouped merge, got {other:?}"),
        };

        let row_of = |c: i64| {
            HashMap::from([
                ("k".to_string(), serde_json::Value::from(1)),
                ("c".to_string(), serde_json::Value::from(c)),
            ])
        };

        let gt = plan("SELECT k, COUNT(*) AS c FROM t GROUP BY k HAVING COUNT(*) > 5");
        assert!(gt.admits(&row_of(6)) && !gt.admits(&row_of(5)));

        // `5 < COUNT(*)` is the same threshold written backwards.
        let flipped = plan("SELECT k, COUNT(*) AS c FROM t GROUP BY k HAVING 5 < COUNT(*)");
        assert!(flipped.admits(&row_of(6)) && !flipped.admits(&row_of(5)));

        // Filtering on the projected name works too.
        let by_alias = plan("SELECT k, COUNT(*) AS c FROM t GROUP BY k HAVING c >= 6");
        assert!(by_alias.admits(&row_of(6)) && !by_alias.admits(&row_of(5)));

        let ranged = plan("SELECT k, COUNT(*) AS c FROM t GROUP BY k HAVING c > 2 AND c < 10");
        assert!(
            ranged.admits(&row_of(6)) && !ranged.admits(&row_of(1)) && !ranged.admits(&row_of(11))
        );
    }

    /// A HAVING that names something the query does not project cannot be
    /// applied here, and is said so rather than dropped.
    #[test]
    fn a_having_on_an_unprojected_aggregate_is_refused() {
        assert!(refusal("SELECT k FROM t GROUP BY k HAVING SUM(amount) > 5").contains("HAVING"));
    }

    /// A null from a node that holds no rows must not erase another node's value.
    #[test]
    fn a_node_with_no_rows_does_not_erase_the_answer() {
        let local = resp(
            &["c"],
            vec![HashMap::from([("c".to_string(), serde_json::Value::Null)])],
        );
        let peers = vec![resp(&["c"], vec![row(&[("c", 7)])])];
        let merged = merge_scalar_aggregate(local, peers, &[AggMerge::Sum]);
        assert_eq!(merged.rows[0]["c"], serde_json::Value::from(7));
    }

    // ---- #55: everything below returned a wrong answer as 200 OK, measured on
    // a real three-node cluster over 900 rows whose true values were known.

    fn refusal(sql: &str) -> String {
        match sql_merge_strategy(sql) {
            SqlMerge::Unsupported(why) => why,
            other => panic!("expected a refusal for {sql}, got {other:?}"),
        }
    }

    fn scalar_ops(sql: &str) -> Vec<AggMerge> {
        match sql_merge_strategy(sql) {
            SqlMerge::ScalarAggregate { how, .. } => how,
            other => panic!("expected a scalar aggregate for {sql}, got {other:?}"),
        }
    }

    /// `COUNT(DISTINCT sev)` returned **9** where the answer was 3: the matcher
    /// keyed on the function name and never looked at the DISTINCT, so three
    /// nodes' de-duplicated counts were summed.
    ///
    /// It is not summed now — it is rebuilt. The nodes return the distinct
    /// values they hold, the union is de-duplicated, and counting happens once.
    #[test]
    fn count_distinct_is_rebuilt_from_the_values() {
        let SqlMerge::GroupedAggregate { how, post } =
            sql_merge_strategy("SELECT COUNT(DISTINCT sev) AS c FROM t")
        else {
            panic!("COUNT(DISTINCT) should now be answered");
        };
        assert_eq!(how, vec![None], "the value is a key of the de-duplication");
        let spec = post.distinct_count.as_ref().expect("a distinct-count plan");
        assert_eq!(spec.output, "c");
        assert!(
            spec.keys.is_empty(),
            "no GROUP BY, so one count for the topic"
        );

        let node_sql = post.node_sql.as_deref().expect("a rewritten query");
        assert!(
            node_sql.starts_with("SELECT DISTINCT sev AS "),
            "the nodes must be asked for values, not a count: {node_sql}"
        );

        // sev=a is held by two of the three nodes and must still count once.
        let value = &spec.value;
        let of = |v: &str| HashMap::from([(value.clone(), serde_json::Value::from(v))]);
        let as_resp = |rows: Vec<HashMap<String, serde_json::Value>>| SqlResponse {
            columns: vec![value.clone()],
            rows,
            row_count: 0,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        let merged = merge_grouped_aggregate(
            as_resp(vec![of("a"), of("b")]),
            vec![as_resp(vec![of("a")]), as_resp(vec![of("c")])],
            &how,
            &post,
            1000,
        );
        assert_eq!(merged.columns, vec!["c".to_string()]);
        assert_eq!(merged.rows[0]["c"], serde_json::Value::from(3));
    }

    /// Counted within a GROUP BY, the values are de-duplicated per key.
    #[test]
    fn count_distinct_within_a_group_counts_per_key() {
        let SqlMerge::GroupedAggregate { how, post } = sql_merge_strategy(
            "SELECT day AS day, COUNT(DISTINCT user) AS users FROM t GROUP BY day",
        ) else {
            panic!("grouped COUNT(DISTINCT) should be answered");
        };
        let spec = post.distinct_count.as_ref().expect("a distinct-count plan");
        assert_eq!(spec.keys, vec!["day".to_string()]);

        let value = spec.value.clone();
        let pair = |day: i64, user: &str| {
            HashMap::from([
                ("day".to_string(), serde_json::Value::from(day)),
                (value.clone(), serde_json::Value::from(user)),
            ])
        };
        let as_resp = |rows: Vec<HashMap<String, serde_json::Value>>| SqlResponse {
            columns: vec!["day".to_string(), value.clone()],
            rows,
            row_count: 0,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        // ann appears on day 1 from two nodes; day 2 has only bob.
        let merged = merge_grouped_aggregate(
            as_resp(vec![pair(1, "ann"), pair(2, "bob")]),
            vec![as_resp(vec![pair(1, "ann"), pair(1, "cat")])],
            &how,
            &post,
            1000,
        );
        let mut got: Vec<(i64, i64)> = merged
            .rows
            .iter()
            .map(|r| (r["day"].as_i64().unwrap(), r["users"].as_i64().unwrap()))
            .collect();
        got.sort();
        assert_eq!(got, vec![(1, 2), (2, 1)]);
    }

    /// Counting distinct values alongside another aggregate would compute that
    /// aggregate over the de-duplicated values instead of the rows.
    #[test]
    fn count_distinct_beside_another_aggregate_is_refused() {
        assert!(
            refusal("SELECT COUNT(*) AS n, COUNT(DISTINCT x) AS d FROM t")
                .contains("alongside another aggregate")
        );
        assert!(
            refusal("SELECT COUNT(DISTINCT x) AS a, COUNT(DISTINCT y) AS b FROM t")
                .contains("one query at a time")
        );
    }

    /// `median`, `stddev`, `approx_percentile_cont`, `array_agg` … every
    /// aggregate the old four-name matcher did not know was treated as a
    /// row-wise expression and its per-node results concatenated — one row per
    /// node where the caller asked for one number.
    #[test]
    fn aggregates_that_cannot_be_combined_are_refused() {
        for sql in [
            "SELECT array_agg(x) AS a FROM t",
            "SELECT corr(x, y) AS c FROM t",
        ] {
            let _ = refusal(sql);
        }
    }

    /// A variance needs no sketch and no second pass: the sum, the sum of
    /// squares and the count are each summable, and `E[x²] - E[x]²` does the
    /// rest. So the nodes are asked for those three and the answer is exact —
    /// the same number one node holding every row would have produced.
    #[test]
    fn variance_and_stddev_are_rebuilt_from_running_totals() {
        for (sql, kind) in [
            ("SELECT stddev(x) AS s FROM t", Derived::StddevSample),
            (
                "SELECT stddev_pop(x) AS s FROM t",
                Derived::StddevPopulation,
            ),
            ("SELECT var(x) AS s FROM t", Derived::VarSample),
            ("SELECT var_pop(x) AS s FROM t", Derived::VarPopulation),
        ] {
            let SqlMerge::ScalarAggregate { how, post } = sql_merge_strategy(sql) else {
                panic!("{sql} should now be answered");
            };
            assert_eq!(how, vec![AggMerge::Sum; 3], "sum, count and sum of squares");
            assert_eq!(post.derived[0].kind, kind);
            let node_sql = post.node_sql.as_deref().expect("a rewritten query");
            assert!(
                node_sql.contains("SUM((x) * (x))"),
                "the nodes must be asked for the squares, got {node_sql}"
            );
        }
    }

    /// Checked against values worked out by hand: 2, 4, 4, 4, 5, 5, 7, 9 has
    /// mean 5, population variance 4 and sample variance 32/7.
    #[test]
    fn the_variance_formula_matches_the_textbook() {
        let (sum, sum_sq, n) = (40.0, 232.0, 8.0);
        assert_eq!(Derived::Average.combine(sum, sum_sq, n), Some(5.0));
        assert_eq!(Derived::VarPopulation.combine(sum, sum_sq, n), Some(4.0));
        assert_eq!(Derived::StddevPopulation.combine(sum, sum_sq, n), Some(2.0));
        assert_eq!(Derived::VarSample.combine(sum, sum_sq, n), Some(32.0 / 7.0));

        // A single row has no sample variance, and no rows has nothing at all.
        assert_eq!(Derived::VarSample.combine(3.0, 9.0, 1.0), None);
        assert_eq!(Derived::Average.combine(0.0, 0.0, 0.0), None);

        // Identical values must not come out as a negative variance.
        assert_eq!(Derived::VarPopulation.combine(9.0, 27.0, 3.0), Some(0.0));
    }

    /// The sharpest one: AVG was correctly refused, and wrapping it in any
    /// function walked straight past that refusal. `ROUND(AVG(n),2)` returned
    /// 8.54, 8.63, 8.31 for a column whose average was 8.5.
    ///
    /// It does not evade anything now because there is nothing to evade: the
    /// wrapping is taken off, the aggregate underneath is merged properly, and
    /// the wrapping goes back on over the combined value.
    #[test]
    fn wrapping_an_aggregate_no_longer_evades_the_merge() {
        for sql in [
            "SELECT ROUND(AVG(x), 2) AS a FROM t",
            "SELECT SUM(x) * 2 AS s FROM t",
            "SELECT CAST(SUM(x) AS BIGINT) AS s FROM t",
        ] {
            let SqlMerge::GroupedAggregate { post, .. } = sql_merge_strategy(sql) else {
                panic!("{sql} should be taken apart, not refused");
            };
            let node_sql = post.node_sql.as_deref().expect("a rewritten query");
            assert!(
                !node_sql.contains("ROUND") && !node_sql.contains("CAST"),
                "the wrapping must not go to the nodes: {node_sql}"
            );
            assert!(
                post.finish_sql.is_some(),
                "and must be applied here instead"
            );
        }
    }

    /// `SUM(x)/COUNT(x)` is what the AVG refusal used to tell callers to write,
    /// and it was itself unguarded: three nodes, three ratios, none of them the
    /// answer. Several aggregates in one column are no harder than one — each
    /// is asked for separately and the expression joins the combined values.
    #[test]
    fn several_aggregates_in_one_column_are_each_merged() {
        for sql in [
            "SELECT SUM(x)/COUNT(x) AS r FROM t",
            "SELECT SUM(x) + SUM(y) AS s FROM t",
        ] {
            let SqlMerge::GroupedAggregate { how, post } = sql_merge_strategy(sql) else {
                panic!("{sql} should be taken apart, not refused");
            };
            assert_eq!(
                how,
                vec![Some(AggMerge::Sum), Some(AggMerge::Sum)],
                "both aggregates go to the nodes on their own"
            );
            assert!(post.finish_sql.is_some());
        }
    }

    /// `ROW_NUMBER() OVER (ORDER BY id)` returned 1,2,3,4,5 once per node.
    #[test]
    fn window_functions_are_refused() {
        assert!(refusal("SELECT ROW_NUMBER() OVER (ORDER BY ts) AS rn FROM t").contains("OVER"));
    }

    /// `SELECT COUNT(*) FROM (SELECT DISTINCT sev FROM t)` returned 9 where the
    /// answer was 3 — the de-duplication happened per node, one level down.
    #[test]
    fn a_dedup_inside_a_subquery_is_refused() {
        assert!(
            refusal("SELECT COUNT(*) AS c FROM (SELECT DISTINCT k FROM t)").contains("subquery")
        );
    }

    /// `SELECT COUNT(*) FROM t UNION ALL SELECT COUNT(*) FROM t` returned six
    /// rows of per-node partials instead of two totals.
    #[test]
    fn a_set_operation_over_aggregates_is_refused() {
        let _ = refusal("SELECT COUNT(*) AS c FROM t UNION ALL SELECT COUNT(*) AS c FROM u");
        // UNION (no ALL) de-duplicates, and each node can only de-duplicate its own.
        let _ = refusal("SELECT k FROM t UNION SELECT k FROM u");
        // …but UNION ALL of plain projections is still just concatenation.
        assert!(matches!(
            sql_merge_strategy("SELECT k FROM t UNION ALL SELECT k FROM u"),
            SqlMerge::Concatenate(_)
        ));
    }

    /// Three nodes each skipping their own ten rows skips thirty, and none of
    /// them the ten the caller meant. The nodes run without it and the page is
    /// taken once, from the ordered union.
    #[test]
    fn offset_is_taken_once_over_the_merged_rows() {
        let SqlMerge::Concatenate(post) =
            sql_merge_strategy("SELECT k FROM t ORDER BY k LIMIT 2 OFFSET 3")
        else {
            panic!("OFFSET should now be answered");
        };
        // The nodes keep the order and fetch `offset + limit` candidates —
        // enough that the page cannot be missing a row — but never the OFFSET.
        assert_eq!(
            post.node_sql.as_deref(),
            Some("SELECT k FROM t ORDER BY k LIMIT 5")
        );
        assert_eq!((post.offset, post.limit), (Some(3), Some(2)));

        let local = resp(&["k"], vec![row(&[("k", 1)]), row(&[("k", 4)])]);
        let peers = vec![
            resp(&["k"], vec![row(&[("k", 2)]), row(&[("k", 5)])]),
            resp(&["k"], vec![row(&[("k", 3)]), row(&[("k", 6)])]),
        ];
        let merged = merge_sql_responses(local, peers, 1000, &post);
        let ks: Vec<i64> = merged
            .rows
            .iter()
            .map(|r| r["k"].as_i64().unwrap())
            .collect();
        assert_eq!(ks, vec![4, 5], "rows 4 and 5 of 1..6, not each node's own");
    }

    /// The coordinator can only sort by values the query actually returned.
    ///
    /// A wildcard *does* return them, which is why it is no longer refused —
    /// see [`planner_name_tests::a_wildcard_can_be_ordered_by_a_column_it_returns`](super::planner_name_tests).
    #[test]
    fn ordering_by_an_unprojected_column_is_refused() {
        assert!(refusal("SELECT k FROM t ORDER BY ts DESC LIMIT 5").contains("ORDER BY"));
    }

    /// `ORDER BY id DESC LIMIT 5` over three nodes returned 15 rows whose first
    /// five were 900, 899, 895, 889, 871 — the true top five were 900..896.
    /// The order and the limit belong to the union, not to each node.
    #[test]
    fn order_by_and_limit_are_applied_to_the_merged_rows() {
        let strategy = sql_merge_strategy("SELECT id FROM t ORDER BY id DESC LIMIT 5");
        let SqlMerge::Concatenate(post) = strategy else {
            panic!("a projection with ORDER BY should still concatenate");
        };
        assert_eq!(post.limit, Some(5));
        assert_eq!(post.order_by.len(), 1);
        assert_eq!(post.order_by[0].column, "id");
        assert!(post.order_by[0].descending);

        // Three nodes, each already sorted and limited to its own top rows.
        let local = resp(&["id"], vec![row(&[("id", 900)]), row(&[("id", 895)])]);
        let peers = vec![
            resp(&["id"], vec![row(&[("id", 899)]), row(&[("id", 893)])]),
            resp(&["id"], vec![row(&[("id", 898)]), row(&[("id", 897)])]),
        ];
        let merged = merge_sql_responses(local, peers, 1000, &post);
        let ids: Vec<i64> = merged
            .rows
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![900, 899, 898, 897, 895]);
    }

    /// A LIMIT with no ORDER BY still has to mean "at most n rows", not n per node.
    #[test]
    fn a_limit_without_an_order_still_bounds_the_merged_rows() {
        let SqlMerge::Concatenate(post) = sql_merge_strategy("SELECT id FROM t LIMIT 5") else {
            panic!("expected concatenation");
        };
        let local = resp(&["id"], vec![row(&[("id", 1)]), row(&[("id", 2)])]);
        let peers = vec![
            resp(&["id"], vec![row(&[("id", 3)]), row(&[("id", 4)])]),
            resp(&["id"], vec![row(&[("id", 5)]), row(&[("id", 6)])]),
        ];
        let merged = merge_sql_responses(local, peers, 1000, &post);
        assert_eq!(
            merged.rows.len(),
            5,
            "LIMIT 5 must not return 5 rows per node"
        );
    }

    /// Ascending order puts NULLs last, matching DataFusion and Postgres.
    #[test]
    fn nulls_sort_last_ascending_and_first_descending() {
        let mut rows = vec![
            HashMap::from([("v".to_string(), serde_json::Value::Null)]),
            HashMap::from([("v".to_string(), serde_json::Value::from(2))]),
            HashMap::from([("v".to_string(), serde_json::Value::from(1))]),
        ];
        apply_finish(
            &mut rows,
            &MergePlan {
                order_by: vec![OrderKey {
                    column: "v".into(),
                    descending: false,
                    nulls_first: false,
                }],
                ..Default::default()
            },
        );
        assert_eq!(rows[0]["v"], serde_json::Value::from(1));
        assert_eq!(rows[1]["v"], serde_json::Value::from(2));
        assert!(rows[2]["v"].is_null());
    }

    /// The aggregates that genuinely do combine must keep working.
    #[test]
    fn the_mergeable_aggregates_are_untouched() {
        assert_eq!(
            scalar_ops("SELECT COUNT(*) AS c, SUM(x) AS s FROM t"),
            vec![AggMerge::Sum, AggMerge::Sum]
        );
        assert_eq!(
            scalar_ops("SELECT MIN(x) AS a, MAX(x) AS b FROM t"),
            vec![AggMerge::Min, AggMerge::Max]
        );
        assert_eq!(
            scalar_ops("SELECT COUNT(*) AS c FROM t WHERE sev = 'ERROR'"),
            vec![AggMerge::Sum]
        );
    }

    /// A join of two topics returned 316 where the answer was 900: rows pair up
    /// by value, the nodes are split by partition, and a pair whose sides lead
    /// on different nodes is formed nowhere.
    #[test]
    fn a_query_over_two_topics_is_refused() {
        assert!(
            refusal("SELECT COUNT(*) AS c FROM logs a JOIN side b ON a.id = b.id")
                .contains("more than one topic")
        );
        assert!(
            refusal("SELECT COUNT(*) AS c FROM logs WHERE id IN (SELECT id FROM side)")
                .contains("more than one topic")
        );
    }

    /// A CTE over a single topic is still a single topic, and merges.
    #[test]
    fn a_cte_over_one_topic_is_merged() {
        assert_eq!(
            scalar_ops("WITH a AS (SELECT id FROM logs) SELECT COUNT(*) AS c FROM a"),
            vec![AggMerge::Sum]
        );
        assert_eq!(
            scalar_ops("SELECT COUNT(*) AS c FROM (SELECT id FROM logs WHERE id > 3) s"),
            vec![AggMerge::Sum]
        );
    }

    /// A topic joined to itself is not co-located: a pair whose rows lead on
    /// different nodes was formed nowhere (#210: 5,800 of 6,463 span pairs).
    #[test]
    fn a_self_join_is_refused() {
        for sql in [
            "SELECT COUNT(*) AS c FROM logs a JOIN logs b ON a.id = b.id",
            "SELECT COUNT(*) AS c FROM logs a, logs b WHERE a.id = b.id",
            "WITH a AS (SELECT id FROM logs) SELECT COUNT(*) AS c FROM a JOIN a b ON a.id = b.id",
        ] {
            assert!(refusal(sql).contains("join"), "{sql}");
        }
    }

    /// A window function one level down was computed per node (#209: LAG
    /// restarted every series once per node).
    #[test]
    fn a_window_function_in_a_subquery_is_refused() {
        let sql = "SELECT COUNT(*) AS c FROM (SELECT LAG(v) OVER (PARTITION BY name ORDER BY ts) AS prev FROM m) t WHERE prev IS NULL";
        assert!(refusal(sql).contains("OVER"), "{sql}");
        assert!(refusal("WITH w AS (SELECT ROW_NUMBER() OVER (ORDER BY ts) AS rn FROM m) SELECT rn FROM w").contains("OVER"));
    }

    /// Partials and pages taken per node inside a subquery, and subqueries used
    /// as values, are refused.
    #[test]
    fn per_node_subquery_results_are_refused() {
        for (sql, word) in [
            ("SELECT c * 2 AS d FROM (SELECT COUNT(*) AS c FROM m) s", "aggregate"),
            ("SELECT COUNT(*) AS c FROM (SELECT v FROM m LIMIT 10) s", "LIMIT"),
            ("SELECT COUNT(*) AS c FROM m WHERE v > (SELECT AVG(v) FROM m)", "subquery"),
            ("SELECT COUNT(*) AS c FROM m WHERE id IN (SELECT id FROM m WHERE v > 3)", "subquery"),
            ("SELECT COUNT(*) AS c FROM m a WHERE EXISTS (SELECT 1 FROM m b WHERE b.id = a.id)", "subquery"),
        ] {
            assert!(refusal(sql).contains(word), "{sql}: {}", refusal(sql));
        }
    }

    /// A grouped AVG must survive the merge with its value intact.
    ///
    /// It did not: the division ran inside the merge and then again in the
    /// handler, where the sum and count columns had already been consumed, so
    /// the second pass overwrote every value with null. Only the cluster caught
    /// it, which is why it is pinned here.
    #[test]
    fn a_grouped_average_is_divided_exactly_once() {
        let SqlMerge::GroupedAggregate { how, post } =
            sql_merge_strategy("SELECT k, AVG(x) AS avg_x FROM t GROUP BY k")
        else {
            panic!("grouped AVG should be answered");
        };

        let d = &post.derived[0];
        let group = |k: i64, sum: i64, count: i64| {
            HashMap::from([
                ("k".to_string(), serde_json::Value::from(k)),
                (d.sum.clone(), serde_json::Value::from(sum)),
                (d.count.clone(), serde_json::Value::from(count)),
            ])
        };
        let cols = vec!["k".to_string(), d.sum.clone(), d.count.clone()];
        let as_resp = |rows: Vec<HashMap<String, serde_json::Value>>| SqlResponse {
            columns: cols.clone(),
            rows,
            row_count: 0,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };

        // 30 over 3 rows here, 70 over 7 there: the true average is 10, while
        // averaging the per-node averages would give 10 only by luck — use
        // lopsided values so the difference shows.
        let merged = merge_grouped_aggregate(
            as_resp(vec![group(1, 30, 3)]),
            vec![as_resp(vec![group(1, 170, 7)])],
            &how,
            &post,
            1000,
        );

        assert_eq!(merged.rows.len(), 1);
        assert_eq!(
            merged.rows[0]["avg_x"],
            serde_json::Value::from(20.0),
            "200 over 10 rows, not the mean of 10 and 24.3"
        );
        assert_eq!(merged.columns, vec!["k".to_string(), "avg_x".to_string()]);
    }

    /// A quantile is not derivable from per-node quantiles — the median of
    /// three medians is not the median — but it is derivable from how often
    /// each value occurs, and counts do combine. So the nodes are asked for a
    /// frequency table and the answer is exact, not estimated.
    #[test]
    fn a_quantile_is_rebuilt_from_value_counts() {
        let SqlMerge::GroupedAggregate { how, post } =
            sql_merge_strategy("SELECT median(x) AS m FROM t")
        else {
            panic!("median should now be answered");
        };
        assert_eq!(
            how,
            vec![None, Some(AggMerge::Sum)],
            "value, then its count"
        );

        let spec = post.quantile.as_ref().expect("a quantile plan");
        assert_eq!(spec.fraction, 0.5);
        let node_sql = post.node_sql.as_deref().expect("a rewritten query");
        assert!(
            node_sql.contains("COUNT(*)") && node_sql.contains("GROUP BY x"),
            "the nodes must be asked for a frequency table: {node_sql}"
        );
        assert!(
            !node_sql.contains("median"),
            "no node should take a median of its own rows"
        );

        // 1 once, 2 twice, 3 once across three nodes: 1,2,2,3 has median 2.
        let (v, c) = (spec.value.clone(), spec.count.clone());
        let bucket = |value: i64, count: i64| {
            HashMap::from([
                (v.clone(), serde_json::Value::from(value)),
                (c.clone(), serde_json::Value::from(count)),
            ])
        };
        let as_resp = |rows: Vec<HashMap<String, serde_json::Value>>| SqlResponse {
            columns: vec![v.clone(), c.clone()],
            rows,
            row_count: 0,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        let merged = merge_grouped_aggregate(
            as_resp(vec![bucket(1, 1), bucket(2, 1)]),
            vec![as_resp(vec![bucket(2, 1)]), as_resp(vec![bucket(3, 1)])],
            &how,
            &post,
            1000,
        );
        assert_eq!(merged.columns, vec!["m".to_string()]);
        assert_eq!(merged.rows[0]["m"], serde_json::Value::from(2.0));
    }

    /// Worked out by hand against the definition `percentile_cont` uses, so an
    /// off-by-one in the walk over cumulative counts cannot hide.
    #[test]
    fn the_quantile_walk_matches_percentile_cont() {
        // 10, 20, 30, 40 — position is fraction * (n - 1), interpolated.
        let d = || vec![(10.0, 1.0), (20.0, 1.0), (30.0, 1.0), (40.0, 1.0)];
        assert_eq!(quantile_of(d(), 0.0), Some(10.0));
        assert_eq!(quantile_of(d(), 1.0), Some(40.0));
        assert_eq!(
            quantile_of(d(), 0.5),
            Some(25.0),
            "halfway between 20 and 30"
        );
        assert_eq!(quantile_of(d(), 0.25), Some(17.5));

        // Repeated values must count as many times as they occur: 1,1,1,9 has
        // median 1, not 5.
        assert_eq!(quantile_of(vec![(1.0, 3.0), (9.0, 1.0)], 0.5), Some(1.0));

        // Order of arrival must not matter — the nodes answer in any order.
        assert_eq!(quantile_of(vec![(9.0, 1.0), (1.0, 3.0)], 0.5), Some(1.0));

        assert_eq!(quantile_of(Vec::new(), 0.5), None);
    }

    /// The fraction has to be a literal, because it is applied here rather than
    /// by the nodes.
    ///
    /// An unnamed quantile used to be refused too, for want of a name to put
    /// the answer back under. The nodes are now asked for that name, so
    /// `SELECT median(x) FROM t` is answered — see
    /// [`planner_name_tests`](super::planner_name_tests).
    #[test]
    fn a_quantile_needs_a_literal_fraction() {
        // The approximate one merges its sketch (#213); a fraction that is not
        // a literal is refused by the engine itself, on one node as on three.
        assert!(matches!(
            sql_merge_strategy("SELECT approx_percentile_cont(x, y) AS p FROM t"),
            SqlMerge::ScalarAggregate { .. } | SqlMerge::GroupedAggregate { .. }
        ));

        let SqlMerge::GroupedAggregate { post, .. } = sql_merge_strategy("SELECT median(x) FROM t")
        else {
            panic!("an unnamed median is answered under the name the caller wrote");
        };
        let spec = post.quantile.as_ref().expect("a quantile plan");
        assert_eq!(spec.output, "median(x)");
        assert!(spec.keys.is_empty(), "no GROUP BY means one distribution");
    }

    /// `ROUND(AVG(x), 2)` walked past the AVG refusal and returned one average
    /// per node. The wrapping cannot be merged, but what it wraps can: the
    /// nodes are asked for the sum and the count, and the rounding is applied
    /// once, here.
    #[test]
    fn an_aggregate_inside_an_expression_is_taken_apart() {
        let SqlMerge::GroupedAggregate { how, post } =
            sql_merge_strategy("SELECT ROUND(AVG(x), 2) AS a FROM t")
        else {
            panic!("a wrapped aggregate should now be answered");
        };

        let node_sql = post.node_sql.as_deref().expect("a rewritten query");
        assert!(
            node_sql.contains("SUM(x)") && node_sql.contains("COUNT(x)"),
            "the nodes must be asked for the totals: {node_sql}"
        );
        assert!(
            !node_sql.contains("ROUND"),
            "no node should round its own partial: {node_sql}"
        );
        assert_eq!(how, vec![Some(AggMerge::Sum), Some(AggMerge::Sum)]);

        let finish = post.finish_sql.as_deref().expect("a finishing query");
        assert!(
            finish.contains("ROUND") && finish.contains(MERGED_TABLE),
            "the rounding belongs to the coordinator: {finish}"
        );
    }

    /// `SUM(x)/COUNT(x)` is what the old AVG refusal told callers to write, and
    /// it was unguarded. Both aggregates are now projected and the division is
    /// done over the totals.
    #[test]
    fn a_ratio_of_two_aggregates_is_taken_apart() {
        let SqlMerge::GroupedAggregate { how, post } =
            sql_merge_strategy("SELECT SUM(x) / COUNT(x) AS r FROM t")
        else {
            panic!("a ratio of aggregates should now be answered");
        };
        assert_eq!(how, vec![Some(AggMerge::Sum), Some(AggMerge::Sum)]);
        let node_sql = post.node_sql.as_deref().unwrap();
        assert!(node_sql.contains("SUM(x)") && node_sql.contains("COUNT(x)"));
    }

    /// A computed column after the first, built from two aggregates, named its
    /// second helper `__chronik_inner_1_1_0` (#211): renaming the first
    /// placeholder made a name the second placeholder was a prefix of.
    #[test]
    fn a_later_computed_column_of_two_aggregates_keeps_its_helpers() {
        let SqlMerge::GroupedAggregate { post, .. } =
            sql_merge_strategy("SELECT name, SUM(v) / COUNT(v) AS a FROM t GROUP BY name")
        else {
            panic!("expected a computed plan");
        };
        let finish = post.finish_sql.as_deref().unwrap();
        let node_sql = post.node_sql.as_deref().unwrap();
        for helper in ["__chronik_inner_1_0", "__chronik_inner_1_1"] {
            assert!(finish.contains(helper) && node_sql.contains(helper), "{helper}: {node_sql} / {finish}");
        }
        assert!(!finish.contains("__chronik_inner_1_1_0"), "{finish}");
    }

    /// Two columns that each contain `SUM(x)` must not share one helper.
    #[test]
    fn two_computed_columns_do_not_collide() {
        let SqlMerge::GroupedAggregate { post, .. } =
            sql_merge_strategy("SELECT SUM(x) * 2 AS a, SUM(x) * 3 AS b FROM t")
        else {
            panic!("expected a computed plan");
        };
        let finish = post.finish_sql.as_deref().unwrap();
        assert!(finish.contains("__chronik_inner_0_0"));
        assert!(finish.contains("__chronik_inner_1_0"));
    }

    /// The finishing step is run by the query engine over the merged rows, so
    /// the arithmetic is the engine's. Exercised end to end on real values.
    #[tokio::test]
    async fn the_coordinator_finishes_the_query_with_the_engine() {
        let SqlMerge::GroupedAggregate { how, post } =
            sql_merge_strategy("SELECT ROUND(AVG(x), 2) AS a FROM t")
        else {
            panic!("expected a computed plan");
        };

        let d = &post.derived[0];
        let partial = |sum: i64, count: i64| SqlResponse {
            columns: vec![d.sum.clone(), d.count.clone()],
            rows: vec![HashMap::from([
                (d.sum.clone(), serde_json::Value::from(sum)),
                (d.count.clone(), serde_json::Value::from(count)),
            ])],
            row_count: 1,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };

        // 10 over 3 and 90 over 7: the true average is 10, and the mean of the
        // per-node averages would have been about 8.1.
        let merged =
            merge_grouped_aggregate(partial(10, 3), vec![partial(90, 7)], &how, &post, 100);
        let finished = run_finish_sql(merged, post.finish_sql.as_deref().unwrap(), None)
            .await
            .expect("the coordinator should finish the query");

        assert_eq!(finished.columns, vec!["a".to_string()]);
        assert_eq!(finished.rows[0]["a"], serde_json::Value::from(10.0));
    }

    /// No node sent a row (#212): the finish failed with "the merged result has
    /// no columns to finish over". A single node answers an ungrouped
    /// aggregate over nothing with one row, a grouped one with none.
    #[tokio::test]
    async fn a_computed_column_over_no_rows_answers_as_one_node_would() {
        let empty = || SqlResponse {
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        for (sql, want) in [
            ("SELECT SUM(v) / COUNT(v) AS a FROM t WHERE name = 'x'", Some(serde_json::Value::Null)),
            ("SELECT COUNT(v) + 1 AS a FROM t WHERE name = 'x'", Some(serde_json::Value::from(1))),
            ("SELECT name, SUM(v) / COUNT(v) AS a FROM t WHERE name = 'x' GROUP BY name", None),
        ] {
            let SqlMerge::GroupedAggregate { how, post } = sql_merge_strategy(sql) else {
                panic!("expected a computed plan: {sql}");
            };
            let merged = merge_grouped_aggregate(empty(), vec![empty(), empty()], &how, &post, 100);
            let finished = run_finish_sql(merged, post.finish_sql.as_deref().unwrap(), post.node_sql.as_deref())
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            match want {
                Some(value) => {
                    assert_eq!(finished.columns, vec!["a".to_string()], "{sql}");
                    assert_eq!(finished.rows.len(), 1, "{sql}");
                    assert_eq!(finished.rows[0]["a"], value, "{sql}");
                }
                None => {
                    assert_eq!(finished.columns, vec!["name".to_string(), "a".to_string()], "{sql}");
                    assert!(finished.rows.is_empty(), "{sql}");
                }
            }
        }
    }

    /// A group key rides through the finishing step untouched, and the
    /// expression is applied per group.
    #[tokio::test]
    async fn a_computed_column_is_finished_per_group() {
        let SqlMerge::GroupedAggregate { how, post } =
            sql_merge_strategy("SELECT k, SUM(x) * 2 AS doubled FROM t GROUP BY k")
        else {
            panic!("expected a computed plan");
        };

        let helper = "__chronik_inner_1_0";
        let group = |k: i64, sum: i64| {
            HashMap::from([
                ("k".to_string(), serde_json::Value::from(k)),
                (helper.to_string(), serde_json::Value::from(sum)),
            ])
        };
        let as_resp = |rows: Vec<HashMap<String, serde_json::Value>>| SqlResponse {
            columns: vec!["k".to_string(), helper.to_string()],
            rows,
            row_count: 0,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };

        let merged = merge_grouped_aggregate(
            as_resp(vec![group(1, 5)]),
            vec![as_resp(vec![group(1, 3), group(2, 4)])],
            &how,
            &post,
            100,
        );
        let finished = run_finish_sql(merged, post.finish_sql.as_deref().unwrap(), None)
            .await
            .expect("finishes");

        let mut got: Vec<(i64, i64)> = finished
            .rows
            .iter()
            .map(|r| (r["k"].as_i64().unwrap(), r["doubled"].as_i64().unwrap()))
            .collect();
        got.sort();
        assert_eq!(got, vec![(1, 16), (2, 8)], "k=1 is 5+3 doubled");
    }

    /// The merged rows carry no schema of their own, so the staging has to take
    /// the type from the values — and keep integers integral.
    #[test]
    fn staged_columns_take_their_type_from_the_values() {
        use chronik_columnar::datafusion::arrow::datatypes::DataType;
        let j = serde_json::Value::from;

        assert_eq!(column_kind(&[&j(1), &j(2)]).0, DataType::Int64);
        let f = serde_json::Value::from(2.5_f64);
        assert_eq!(column_kind(&[&j(1), &f]).0, DataType::Float64);
        assert_eq!(
            column_kind(&[&serde_json::Value::Bool(true)]).0,
            DataType::Boolean
        );
        assert_eq!(
            column_kind(&[&serde_json::Value::String("a".into())]).0,
            DataType::Utf8
        );
        // A column that mixes shapes falls back to text rather than guessing.
        assert_eq!(
            column_kind(&[&j(1), &serde_json::Value::String("a".into())]).0,
            DataType::Utf8
        );
        // Nulls alone are still a column, and every case is nullable-aware.
        assert!(column_kind(&[&serde_json::Value::Null, &j(1)]).1);
    }

    /// An AVG or a variance sitting *beside* a computed column still has to be
    /// taken apart.
    ///
    /// It was not: the computed planner passed anything that was not a plain
    /// mergeable aggregate straight through to the nodes, so `AVG(x)` went out
    /// as `AVG(x)` and each node's own average came back as a group key of its
    /// own — one row per node, quietly, which is the exact failure this whole
    /// issue is about. Found by reviewing the code rather than by a test, so
    /// here is the test.
    #[test]
    fn an_aggregate_beside_a_computed_column_is_still_taken_apart() {
        for sql in [
            "SELECT AVG(x) AS a, ROUND(AVG(y), 2) AS b FROM t",
            "SELECT stddev(x) AS s, SUM(y) * 2 AS d FROM t",
            "SELECT k, AVG(x) AS a, SUM(y) * 2 AS d FROM t GROUP BY k",
        ] {
            let SqlMerge::GroupedAggregate { how, post } = sql_merge_strategy(sql) else {
                panic!("{sql} should be answered");
            };
            let node_sql = post.node_sql.as_deref().expect("a rewritten query");
            for forbidden in ["AVG(", "STDDEV(", "stddev("] {
                assert!(
                    !node_sql.contains(forbidden),
                    "{forbidden} must not reach the nodes in {sql}: {node_sql}"
                );
            }
            // Every aggregate column combines; only a group key may be a key.
            let keys = how.iter().filter(|h| h.is_none()).count();
            assert_eq!(
                keys,
                usize::from(sql.contains("GROUP BY")),
                "no per-node aggregate may be treated as a group key: {how:?}"
            );
        }
    }

    /// A quantile and a computed column need the nodes to return different
    /// shapes — a frequency table and bare aggregates — so asking for both in
    /// one query is refused rather than answered from the wrong one.
    #[test]
    fn a_quantile_beside_a_computed_column_is_refused() {
        assert!(
            refusal("SELECT median(x) AS m, SUM(y) * 2 AS d FROM t").contains("separately"),
            "the two shapes cannot be asked for at once"
        );
        assert!(
            refusal("SELECT COUNT(DISTINCT x) AS c, SUM(y) * 2 AS d FROM t").contains("separately")
        );
    }

    /// A scalar aggregate can carry a HAVING — `SELECT COUNT(*) FROM t HAVING
    /// COUNT(*) > 5` is a row or no row — and it belongs to the combined total.
    ///
    /// The plan carried it and nothing applied it: the handler's scalar branch
    /// divided the averages and stopped, so the threshold was silently dropped
    /// and a count of 3 came back from a query that asked for counts above 5.
    /// Found by reading the branches, not by a test.
    #[test]
    fn a_having_on_a_scalar_aggregate_is_not_dropped() {
        let SqlMerge::ScalarAggregate { how, post } =
            sql_merge_strategy("SELECT COUNT(*) AS c FROM t HAVING COUNT(*) > 5")
        else {
            panic!("a scalar aggregate with HAVING should be answered");
        };
        assert_eq!(how, vec![AggMerge::Sum]);
        let predicate = post.having.as_ref().expect("the threshold is in the plan");

        // Three nodes totalling 3 must not survive `> 5`; totalling 9 must.
        let short = HashMap::from([("c".to_string(), serde_json::Value::from(3))]);
        let over = HashMap::from([("c".to_string(), serde_json::Value::from(9))]);
        assert!(!predicate.admits(&short));
        assert!(predicate.admits(&over));

        // And applying the plan has to actually remove the row.
        let mut rows = vec![short];
        apply_finish(&mut rows, &post);
        assert!(
            rows.is_empty(),
            "the threshold has to be applied, not carried"
        );
    }
}

/// A coordinator that applies the rest of a query by name must be asking the
/// nodes for those names.
///
/// The planner's name for an unaliased column is the parser's rendering of the
/// expression — `COUNT(*)`, `UPPER(k)`. The engine names the same columns
/// `count(*)` and `upper(t.k)`. Every name-based step was therefore looking up
/// a column that was not there, and each failed quietly in its own way: the
/// sort did nothing and `LIMIT` returned arbitrary rows as the top N, `HAVING`
/// admitted nothing and returned empty, and a quantile's groups collapsed into
/// one. The tests here hold the two sides together.
#[cfg(test)]
mod planner_name_tests {
    use super::*;

    fn row(pairs: &[(&str, i64)]) -> HashMap<String, serde_json::Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::from(*v)))
            .collect()
    }

    fn plan_of(sql: &str) -> MergePlan {
        match sql_merge_strategy(sql) {
            SqlMerge::Concatenate(post)
            | SqlMerge::GroupedAggregate { post, .. }
            | SqlMerge::ScalarAggregate { post, .. } => post,
            SqlMerge::Unsupported(why) => panic!("expected a plan for {sql}, refused: {why}"),
        }
    }

    /// Every column name this predicate looks up.
    fn predicate_columns(predicate: &Predicate, into: &mut Vec<String>) {
        match predicate {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                predicate_columns(a, into);
                predicate_columns(b, into);
            }
            Predicate::Not(inner) => predicate_columns(inner, into),
            Predicate::Compare { column, .. } => into.push(column.clone()),
        }
    }

    /// The output names a query is *guaranteed* to come back with: explicit
    /// aliases, and bare column references, which the engine names as written.
    /// An unaliased expression is not one of them — that is the whole bug.
    fn guaranteed_names(sql: &str) -> Option<Vec<String>> {
        use chronik_columnar::datafusion::sql::parser::{DFParser, Statement};
        use chronik_columnar::datafusion::sql::sqlparser::ast::{
            Expr as SqlExpr, SelectItem, SetExpr, Statement as AstStatement,
        };

        let statements = DFParser::parse_sql(sql).expect("the planner's own SQL must parse");
        let Some(Statement::Statement(ast)) = statements.front() else {
            panic!("not a statement: {sql}");
        };
        let AstStatement::Query(query) = ast.as_ref() else {
            panic!("not a query: {sql}");
        };
        let SetExpr::Select(select) = query.body.as_ref() else {
            return Some(Vec::new());
        };

        let mut names = Vec::new();
        for item in &select.projection {
            match item {
                SelectItem::ExprWithAlias { alias, .. } => names.push(alias.value.clone()),
                SelectItem::UnnamedExpr(SqlExpr::Identifier(id)) => names.push(id.value.clone()),
                // `SELECT *` returns columns this cannot enumerate; the engine
                // validates the name instead, because the ORDER BY is left in.
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => return None,
                SelectItem::ExprWithAliases { .. } => return None,
                SelectItem::UnnamedExpr(_) => {}
            }
        }
        Some(names)
    }

    /// The invariant, over every shape the planner can produce. This is the
    /// test that catches the whole family at once: all three bugs were one
    /// root cause, and each was found only by reading a different branch.
    #[test]
    fn every_name_the_coordinator_uses_is_one_the_nodes_are_asked_for() {
        for sql in [
            "SELECT k, COUNT(*) FROM t GROUP BY k ORDER BY COUNT(*) DESC LIMIT 2",
            "SELECT k, COUNT(*) FROM t GROUP BY k ORDER BY 2 DESC LIMIT 2",
            "SELECT k, COUNT(*) FROM t GROUP BY k HAVING COUNT(*) > 1",
            "SELECT k, COUNT(*) FROM t GROUP BY k HAVING COUNT(*) > 1 ORDER BY COUNT(*)",
            "SELECT k, AVG(v) FROM t GROUP BY k ORDER BY AVG(v) DESC",
            "SELECT UPPER(k), SUM(v) FROM t GROUP BY UPPER(k) ORDER BY UPPER(k)",
            "SELECT t.k, COUNT(*) FROM t GROUP BY t.k ORDER BY COUNT(*) DESC",
            "SELECT COUNT(*) FROM t HAVING COUNT(*) > 5",
            "SELECT AVG(v) FROM t",
            "SELECT k, median(v) AS m FROM t GROUP BY k ORDER BY m DESC LIMIT 2",
            "SELECT UPPER(k), median(v) AS m FROM t GROUP BY UPPER(k)",
            "SELECT UPPER(k), COUNT(DISTINCT v) AS d FROM t GROUP BY UPPER(k)",
            "SELECT k, ROUND(AVG(v), 2) FROM t GROUP BY k ORDER BY 2 DESC",
            "SELECT UPPER(k), ROUND(AVG(v), 2) AS b FROM t GROUP BY UPPER(k)",
            "SELECT k, SUM(v) * 2 FROM t GROUP BY k ORDER BY 2 DESC",
            "SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC LIMIT 2",
            "SELECT _offset, _value FROM t ORDER BY _offset DESC LIMIT 5",
            // No aggregate at all, and still a name the engine renders its own
            // way: `lower(t.k)` against the planner's `LOWER(k)`.
            "SELECT LOWER(k) FROM t ORDER BY LOWER(k) LIMIT 3",
            "SELECT k, COUNT(*), ROUND(AVG(v), 2) AS b FROM t GROUP BY k ORDER BY b DESC",
        ] {
            let plan = plan_of(sql);
            // With no rewrite the caller's SQL went out as it stood, and the
            // planner then used no names of its own.
            let node_sql = plan.node_sql.clone().unwrap_or_else(|| sql.to_string());
            let Some(guaranteed) = guaranteed_names(&node_sql) else {
                continue; // a wildcard; the engine checks the name
            };

            let mut wanted: Vec<String> = plan.order_by.iter().map(|k| k.column.clone()).collect();
            if let Some(predicate) = plan.having.as_ref() {
                predicate_columns(predicate, &mut wanted);
            }
            if let Some(spec) = plan.quantile.as_ref() {
                wanted.extend(spec.keys.iter().cloned());
            }
            if let Some(spec) = plan.distinct_count.as_ref() {
                wanted.extend(spec.keys.iter().cloned());
            }
            // A derived column is created by the coordinator after the merge,
            // so it is a name the plan supplies rather than one it looks up.
            let created: Vec<String> = plan.derived.iter().map(|d| d.output.clone()).collect();
            let quantile_output = plan.quantile.as_ref().map(|s| s.output.clone());
            let distinct_output = plan.distinct_count.as_ref().map(|s| s.output.clone());

            for name in wanted {
                let known = guaranteed.contains(&name)
                    || created.contains(&name)
                    || quantile_output.as_deref() == Some(name.as_str())
                    || distinct_output.as_deref() == Some(name.as_str())
                    // The computed path aliases its own output in finish_sql.
                    || plan.finish_sql.as_deref().is_some_and(|s| {
                        s.contains(&format!("AS \"{}\"", name.replace('"', "\"\"")))
                    });
                assert!(
                    known,
                    "{sql}\n  the coordinator looks up {name:?}, which the nodes are never \
                     asked for.\n  node SQL: {node_sql}\n  guaranteed: {guaranteed:?}"
                );
            }
        }
    }

    /// `ORDER BY COUNT(*) DESC LIMIT 10` — the canonical top-N. The nodes are
    /// asked for the name the sort will use, so the sort happens; before this,
    /// the comparison found null against null on every row, left the order
    /// untouched, and `LIMIT` returned ten arbitrary groups as the top ten.
    #[test]
    fn top_n_by_an_unaliased_count_is_actually_sorted() {
        let plan = plan_of("SELECT k, COUNT(*) FROM t GROUP BY k ORDER BY COUNT(*) DESC LIMIT 2");
        assert_eq!(plan.order_by.len(), 1);
        assert_eq!(plan.order_by[0].column, "COUNT(*)");
        assert!(plan.order_by[0].descending);
        assert_eq!(plan.limit, Some(2));
        let node_sql = plan.node_sql.as_deref().expect("the name has to be asked for");
        assert!(
            node_sql.contains(r#"COUNT(*) AS "COUNT(*)""#),
            "the nodes must be asked for the name the sort uses: {node_sql}"
        );
        assert!(
            !node_sql.contains("LIMIT"),
            "the limit belongs to the merged groups: {node_sql}"
        );

        // And the sort does order the rows it is given.
        let mut rows = vec![
            row(&[("COUNT(*)", 3)]),
            row(&[("COUNT(*)", 9)]),
            row(&[("COUNT(*)", 5)]),
        ];
        apply_finish(&mut rows, &plan);
        let counts: Vec<i64> = rows
            .iter()
            .map(|r| r["COUNT(*)"].as_i64().unwrap())
            .collect();
        assert_eq!(counts, vec![9, 5], "descending, then cut to the limit");
    }

    /// `HAVING COUNT(*) > 1` on an unaliased count returned *no rows at all*: a
    /// column that is absent fails the comparison, so every group was dropped.
    #[test]
    fn having_on_an_unaliased_count_keeps_the_groups_that_clear_it() {
        let plan = plan_of("SELECT k, COUNT(*) FROM t GROUP BY k HAVING COUNT(*) > 1");
        let node_sql = plan.node_sql.as_deref().expect("the name has to be asked for");
        assert!(
            node_sql.contains(r#"COUNT(*) AS "COUNT(*)""#),
            "the nodes must be asked for the name HAVING filters on: {node_sql}"
        );
        assert!(
            !node_sql.contains("HAVING"),
            "the threshold belongs to the combined groups: {node_sql}"
        );

        let mut rows = vec![row(&[("COUNT(*)", 1)]), row(&[("COUNT(*)", 4)])];
        apply_finish(&mut rows, &plan);
        assert_eq!(rows.len(), 1, "the group with 4 rows clears the threshold");
        assert_eq!(rows[0]["COUNT(*)"], serde_json::Value::from(4));
    }

    /// An expression group key is looked up per row to decide which group a
    /// quantile's counts belong to. Named `UPPER(k)` by the planner and
    /// `upper(t.k)` by the engine, every row hashed to the same identity and
    /// the groups collapsed into one.
    #[test]
    fn an_expression_group_key_is_named_so_a_quantiles_groups_survive() {
        let plan = plan_of("SELECT UPPER(k), median(v) AS m FROM t GROUP BY UPPER(k)");
        let spec = plan.quantile.as_ref().expect("a quantile plan");
        assert_eq!(spec.keys, vec!["UPPER(k)".to_string()]);
        let node_sql = plan.node_sql.as_deref().expect("a reshaped query");
        assert!(
            node_sql.contains(r#"UPPER(k) AS "UPPER(k)""#),
            "the nodes must be asked for the key the groups are gathered by: {node_sql}"
        );
    }

    /// `SELECT * FROM t ORDER BY ts LIMIT 10` is the commonest query there is
    /// against a stream, and it was refused: a wildcard's columns are not named
    /// by the SQL, so the sort column could not be proved to be in the
    /// response. It is — the nodes keep their own ORDER BY, so the engine
    /// rejects a name that is not a column instead of the coordinator sorting
    /// by one that is absent.
    #[test]
    fn a_wildcard_can_be_ordered_by_a_column_it_returns() {
        let plan = plan_of("SELECT * FROM t WHERE v > 1 ORDER BY v DESC LIMIT 5 OFFSET 2");
        assert_eq!(plan.order_by.len(), 1);
        assert_eq!(plan.order_by[0].column, "v");
        assert!(plan.order_by[0].descending);
        assert_eq!(plan.limit, Some(5));
        assert_eq!(plan.offset, Some(2));

        let node_sql = plan.node_sql.as_deref().expect("the offset is taken here");
        assert!(
            node_sql.contains("ORDER BY"),
            "the nodes keep the sort so the engine validates the column: {node_sql}"
        );
        assert!(
            node_sql.contains("LIMIT 7"),
            "each node need only offer the 7 candidates the page could come \
             from, not everything it holds: {node_sql}"
        );
        assert!(
            !node_sql.contains("OFFSET"),
            "a node skipping its own rows skips the wrong ones: {node_sql}"
        );
    }

    /// An ORDER BY a wildcard cannot supply is still refused: the response
    /// carries `k`, not `LOWER(k)`, so there is nothing to sort by.
    #[test]
    fn a_wildcard_does_not_excuse_an_unprojected_expression() {
        assert!(matches!(
            sql_merge_strategy("SELECT * FROM t ORDER BY LOWER(k) LIMIT 2"),
            SqlMerge::Unsupported(_)
        ));
    }

    /// A quantile is answered as a count per value and a distinct count as the
    /// values themselves. Asked together, the distinct count matched neither
    /// guard and was treated as a group key — which put `COUNT(DISTINCT v)`
    /// into the nodes' GROUP BY, so the engine rejected the rewrite with a
    /// message about SQL the caller never wrote.
    #[test]
    fn a_quantile_and_a_distinct_count_are_refused_together() {
        let SqlMerge::Unsupported(why) = sql_merge_strategy(
            "SELECT k, median(v) AS m, COUNT(DISTINCT v) AS d FROM t GROUP BY k",
        ) else {
            panic!("a quantile beside a distinct count has no single node shape");
        };
        assert!(why.contains("separately"), "{why}");
    }

    /// With the name now asked for, a bare `AVG` no longer has to be aliased by
    /// the caller to be answered at all.
    #[test]
    fn a_bare_average_is_answered_rather_than_refused() {
        let plan = plan_of("SELECT AVG(v) FROM t");
        assert_eq!(plan.derived.len(), 1);
        assert_eq!(plan.derived[0].output, "AVG(v)");
    }

    /// The names only change where they were wrong. A query that needs no name
    /// of its own is still sent exactly as the caller wrote it, so its columns
    /// come back named as the engine names them — the same on one node as on
    /// three.
    #[test]
    fn a_query_needing_no_name_is_sent_unchanged() {
        for sql in [
            "SELECT k, COUNT(*) FROM t GROUP BY k",
            "SELECT COUNT(*) FROM t",
            "SELECT k, SUM(v) FROM t GROUP BY k",
            "SELECT _offset, _value FROM t",
        ] {
            assert!(
                plan_of(sql).node_sql.is_none(),
                "{sql} must reach the nodes unchanged, keeping the engine's column names"
            );
        }
    }
}

/// The coordinator's own finishing query, run for real.
///
/// The names the planner resolves are now asked of the nodes, which means the
/// finishing step has to be able to *reference* a column called `UPPER(k)` or
/// `COUNT(*)`. That is what [`quote_ident`] is for, and nothing proved it
/// worked end to end: the computed path builds its SQL as text at plan time,
/// so a name the engine cannot parse fails only when a query runs.
#[cfg(test)]
mod finish_sql_tests {
    use super::*;

    #[tokio::test]
    async fn a_finishing_query_can_name_an_unaliased_group_key() {
        let SqlMerge::GroupedAggregate { post, .. } = sql_merge_strategy(
            "SELECT UPPER(k), ROUND(AVG(v), 2) AS b FROM t GROUP BY UPPER(k)",
        ) else {
            panic!("a wrapped aggregate is answered by finishing on the coordinator");
        };
        let finish_sql = post.finish_sql.as_deref().expect("a finishing step");
        let derived = post.derived.first().expect("the inner AVG is carried as totals");

        // What the nodes return, merged: the group key under the name the
        // planner asked for, plus the totals the average is rebuilt from.
        let mut merged = SqlResponse {
            columns: vec![
                "UPPER(k)".to_string(),
                derived.sum.clone(),
                derived.count.clone(),
            ],
            rows: vec![HashMap::from([
                ("UPPER(k)".to_string(), serde_json::json!("A")),
                (derived.sum.clone(), serde_json::json!(10)),
                (derived.count.clone(), serde_json::json!(4)),
            ])],
            row_count: 1,
            execution_time_ms: 1,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        finish_derived(&mut merged, &post.derived);

        let finished = run_finish_sql(merged, finish_sql, None)
            .await
            .expect("the finishing query must be valid SQL over the merged rows");

        assert_eq!(finished.row_count, 1);
        let row = &finished.rows[0];
        assert_eq!(
            row.get("UPPER(k)"),
            Some(&serde_json::json!("A")),
            "the group key keeps the name the nodes were asked for: {:?}",
            finished.columns
        );
        assert_eq!(
            row.get("b").and_then(|v| v.as_f64()),
            Some(2.5),
            "10 / 4, rounded: {:?}",
            finished.columns
        );
    }

    /// The same for a name that is only a name because it is quoted.
    #[tokio::test]
    async fn a_finishing_query_can_name_a_count_star_column() {
        let sql = "SELECT COUNT(*), ROUND(AVG(v), 2) AS b FROM t";
        let SqlMerge::GroupedAggregate { how, post } = sql_merge_strategy(sql) else {
            panic!("a wrapped aggregate is answered by finishing on the coordinator");
        };
        // The count must be summed, not treated as a key: keyed, each node's
        // own count would become a group of its own and the query would return
        // one row per node.
        assert_eq!(
            how,
            vec![Some(AggMerge::Sum), Some(AggMerge::Sum), Some(AggMerge::Sum)],
            "count, then the average's sum and count"
        );
        let finish_sql = post.finish_sql.as_deref().expect("a finishing step");
        let derived = post.derived.first().expect("the inner AVG is carried as totals");

        let mut merged = SqlResponse {
            columns: vec![
                "COUNT(*)".to_string(),
                derived.sum.clone(),
                derived.count.clone(),
            ],
            rows: vec![HashMap::from([
                ("COUNT(*)".to_string(), serde_json::json!(7)),
                (derived.sum.clone(), serde_json::json!(9)),
                (derived.count.clone(), serde_json::json!(2)),
            ])],
            row_count: 1,
            execution_time_ms: 1,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        finish_derived(&mut merged, &post.derived);

        let finished = run_finish_sql(merged, finish_sql, None)
            .await
            .expect("the finishing query must be valid SQL over the merged rows");
        let row = &finished.rows[0];
        assert_eq!(row.get("COUNT(*)"), Some(&serde_json::json!(7)));
        assert_eq!(row.get("b").and_then(|v| v.as_f64()), Some(4.5));
    }
}

/// `MIN` and `MAX` over values that are not numbers.
///
/// Only millisecond timestamps come back from Arrow as JSON numbers. Dates,
/// timestamps of every other precision, decimals, text and booleans arrive as
/// strings or bools, and the combiner kept the accumulator for anything it
/// could not read as a number — so the answer was whichever node replied
/// first. Measured against nothing: it is right one time in three.
#[cfg(test)]
mod ordering_merge_tests {
    use super::*;

    fn combine_all(values: &[serde_json::Value], op: AggMerge) -> serde_json::Value {
        values
            .iter()
            .skip(1)
            .fold(values[0].clone(), |acc, v| combine_numbers(&acc, v, op))
    }

    #[test]
    fn max_of_text_is_the_greatest_not_the_first() {
        let nodes = [
            serde_json::json!("warn"),
            serde_json::json!("error"),
            serde_json::json!("info"),
        ];
        assert_eq!(combine_all(&nodes, AggMerge::Max), serde_json::json!("warn"));
        assert_eq!(
            combine_all(&nodes, AggMerge::Min),
            serde_json::json!("error")
        );
    }

    /// The order of arrival must not matter: the nodes answer in any order, and
    /// the coordinator's own partitions are merely the ones that arrive first.
    #[test]
    fn the_order_the_nodes_answer_in_does_not_change_the_answer() {
        let a = serde_json::json!("2026-01-02T00:00:00");
        let b = serde_json::json!("2026-03-04T05:06:07");
        let c = serde_json::json!("2025-12-31T23:59:59");

        for order in [[&a, &b, &c], [&c, &b, &a], [&b, &a, &c]] {
            let values: Vec<serde_json::Value> = order.iter().map(|v| (*v).clone()).collect();
            assert_eq!(
                combine_all(&values, AggMerge::Min),
                c,
                "the earliest timestamp, whichever node holds it"
            );
            assert_eq!(combine_all(&values, AggMerge::Max), b);
        }
    }

    /// A timestamp that reaches the merge already formatted is ordered as text,
    /// and ISO-8601 is ordered lexically — which is the only reason this works.
    #[test]
    fn a_formatted_timestamp_orders_chronologically() {
        let earlier = serde_json::json!("2026-11-07T09:00:00");
        let later = serde_json::json!("2026-11-07T09:00:00.123");
        assert_eq!(
            combine_numbers(&later, &earlier, AggMerge::Min),
            earlier,
            "sub-second precision must not sort before the whole second"
        );
        assert_eq!(combine_numbers(&earlier, &later, AggMerge::Max), later);
    }

    #[test]
    fn booleans_compare_as_false_then_true() {
        let f = serde_json::json!(false);
        let t = serde_json::json!(true);
        assert_eq!(combine_numbers(&f, &t, AggMerge::Max), t);
        assert_eq!(combine_numbers(&t, &f, AggMerge::Min), f);
    }

    /// Numbers keep the paths they had: an integer count stays an integer, so a
    /// summed COUNT does not come back as `60.0`.
    #[test]
    fn numbers_are_unaffected() {
        let x = serde_json::json!(3);
        let y = serde_json::json!(9);
        assert_eq!(combine_numbers(&x, &y, AggMerge::Sum), serde_json::json!(12));
        assert_eq!(combine_numbers(&x, &y, AggMerge::Min), serde_json::json!(3));
        assert_eq!(combine_numbers(&x, &y, AggMerge::Max), serde_json::json!(9));
        assert!(combine_numbers(&x, &y, AggMerge::Sum).is_i64());
    }

    /// Through the real merge, not just the combiner: three nodes each
    /// reporting their own maximum level.
    #[test]
    fn the_grouped_merge_takes_the_greatest_text_across_nodes() {
        let node = |k: &str, level: &str| {
            HashMap::from([
                ("k".to_string(), serde_json::json!(k)),
                ("m".to_string(), serde_json::json!(level)),
            ])
        };
        let local = SqlResponse {
            columns: vec!["k".to_string(), "m".to_string()],
            rows: vec![node("a", "info")],
            row_count: 1,
            execution_time_ms: 1,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        };
        let peers = vec![
            SqlResponse {
                columns: vec!["k".to_string(), "m".to_string()],
                rows: vec![node("a", "warn")],
                row_count: 1,
                execution_time_ms: 1,
                truncated: false,
                partial: false,
                incomplete_nodes: Vec::new(),
            },
            SqlResponse {
                columns: vec!["k".to_string(), "m".to_string()],
                rows: vec![node("a", "error")],
                row_count: 1,
                execution_time_ms: 1,
                truncated: false,
                partial: false,
                incomplete_nodes: Vec::new(),
            },
        ];
        let merged = merge_grouped_aggregate(
            local,
            peers,
            &[None, Some(AggMerge::Max)],
            &MergePlan::default(),
            100,
        );
        assert_eq!(merged.row_count, 1, "one group");
        assert_eq!(
            merged.rows[0]["m"],
            serde_json::json!("warn"),
            "the greatest across the three, not the coordinator's own"
        );
    }
}

/// A top-N over more rows than one response can carry.
///
/// Every node caps its reply at [`super::sql_handler::DEFAULT_ROW_LIMIT`]
/// rows. The node query used to have its `ORDER BY` removed along with its
/// `LIMIT`, so each node returned an arbitrary thousand of its own rows and the
/// coordinator ranked *those* — the true top five need not have been among
/// them. Nothing smaller than the cap can show it: over 900 rows nothing is
/// cut and the answer comes out exact, which is how this was measured as
/// correct on a real cluster.
#[cfg(test)]
mod top_k_tests {
    use super::*;

    /// The node's cap, small enough to bite.
    const CAP: usize = 4;

    /// Run a node's share of the query, as a node would: execute, then cut to
    /// the cap, which is the step that loses rows.
    async fn node_answer(ids: &[i64], sql: &str, cap: usize) -> SqlResponse {
        use chronik_columnar::datafusion::arrow::array::Int64Array;
        use chronik_columnar::datafusion::arrow::datatypes::{DataType, Field, Schema};
        use chronik_columnar::datafusion::arrow::record_batch::RecordBatch;
        use chronik_columnar::datafusion::prelude::SessionContext;
        use std::sync::Arc;

        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(ids.to_vec()))]).unwrap();
        let ctx = SessionContext::new();
        ctx.register_batch("t", batch).unwrap();

        let batches = ctx.sql(sql).await.unwrap().collect().await.unwrap();
        let mut rows = Vec::new();
        for batch in &batches {
            for row_idx in 0..batch.num_rows() {
                rows.push(HashMap::from([(
                    "id".to_string(),
                    super::super::sql_handler::arrow_value_to_json(batch.column(0), row_idx),
                )]));
            }
        }
        let truncated = rows.len() > cap;
        rows.truncate(cap);
        SqlResponse {
            columns: vec!["id".to_string()],
            row_count: rows.len(),
            rows,
            execution_time_ms: 1,
            truncated,
            partial: false,
            incomplete_nodes: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_top_n_is_exact_when_a_node_holds_more_rows_than_the_cap() {
        let sql = "SELECT id FROM t ORDER BY id DESC LIMIT 3";
        let SqlMerge::Concatenate(post) = sql_merge_strategy(sql) else {
            panic!("a projection with ORDER BY concatenates");
        };
        let node_sql = post.node_sql.as_deref().expect("the limit is re-applied here");
        // Exactly what the handler allows each node to contribute.
        let cap = post.node_fetch_rows(CAP);

        // Ten rows per node, three nodes, and the whole of the true top three
        // sitting on one of them.
        let answers = [
            node_answer(&(1..=10).collect::<Vec<_>>(), node_sql, cap).await,
            node_answer(&(11..=20).collect::<Vec<_>>(), node_sql, cap).await,
            node_answer(&(21..=30).collect::<Vec<_>>(), node_sql, cap).await,
        ];
        let [local, peer_a, peer_b] = answers;

        let merged = merge_sql_responses(local, vec![peer_a, peer_b], 1000, &post);
        let ids: Vec<i64> = merged
            .rows
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![30, 29, 28],
            "the true top three of 1..30, not the top three of whatever each \
             node happened to return first"
        );
    }

    /// The reason it works: each node is asked for the order, so the rows it
    /// gives up are its own best candidates and never reach the cap.
    #[tokio::test]
    async fn a_node_offers_only_the_candidates_that_could_win() {
        let SqlMerge::Concatenate(post) =
            sql_merge_strategy("SELECT id FROM t ORDER BY id DESC LIMIT 3")
        else {
            panic!("a projection with ORDER BY concatenates");
        };
        let node_sql = post.node_sql.as_deref().unwrap();
        let cap = post.node_fetch_rows(CAP);
        let answer = node_answer(&(1..=10).collect::<Vec<_>>(), node_sql, cap).await;
        assert!(
            !answer.truncated,
            "asked for three of its ten rows, a node has nothing to truncate"
        );
        let ids: Vec<i64> = answer
            .rows
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![10, 9, 8], "its own top three, in order");
    }

    /// With a page, the candidates are `offset + limit` deep: the row that ends
    /// up first on page two is the third-best on some node, and dropping it
    /// would shift the whole page.
    #[tokio::test]
    async fn a_page_asks_each_node_for_enough_to_fill_it() {
        let SqlMerge::Concatenate(post) =
            sql_merge_strategy("SELECT id FROM t ORDER BY id DESC LIMIT 3 OFFSET 3")
        else {
            panic!("a projection with ORDER BY concatenates");
        };
        let node_sql = post.node_sql.as_deref().unwrap();
        let cap = post.node_fetch_rows(CAP);
        assert!(node_sql.contains("LIMIT 6"), "{node_sql}");

        let answers = [
            node_answer(&(1..=10).collect::<Vec<_>>(), node_sql, cap).await,
            node_answer(&(11..=20).collect::<Vec<_>>(), node_sql, cap).await,
            node_answer(&(21..=30).collect::<Vec<_>>(), node_sql, cap).await,
        ];
        let [local, peer_a, peer_b] = answers;
        let merged = merge_sql_responses(local, vec![peer_a, peer_b], 1000, &post);
        let ids: Vec<i64> = merged
            .rows
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![27, 26, 25], "rows 4..6 of 30 down to 1");
    }
}

#[cfg(test)]
mod fetch_cap_tests {
    use super::*;

    /// The response cap and what the nodes may contribute are different
    /// numbers, and conflating them cost the page its rows.
    #[test]
    fn a_page_widens_what_the_nodes_may_return_without_widening_the_response() {
        let plan = MergePlan {
            offset: Some(2_000),
            limit: Some(20),
            ..Default::default()
        };
        assert_eq!(
            plan.node_fetch_rows(super::super::sql_handler::DEFAULT_ROW_LIMIT),
            2_020,
            "every candidate for rows 2000..2020 has to be allowed through"
        );
    }

    /// Never narrower than the response cap: a query with a small LIMIT still
    /// lets the nodes answer as fully as they otherwise would.
    #[test]
    fn a_small_limit_does_not_narrow_what_the_nodes_may_return() {
        let plan = MergePlan {
            limit: Some(5),
            ..Default::default()
        };
        assert_eq!(plan.node_fetch_rows(1_000), 1_000);
    }

    #[test]
    fn no_limit_leaves_the_cap_alone() {
        assert_eq!(MergePlan::default().node_fetch_rows(1_000), 1_000);
    }

    /// Past the point where a node could supply the candidates, the answer
    /// cannot be assembled at all — so it is refused rather than approximated.
    /// Keyset pagination is the way through, and the message says so.
    #[test]
    fn a_page_deeper_than_a_node_may_return_is_refused() {
        let sql = format!(
            "SELECT id FROM t ORDER BY id DESC LIMIT 20 OFFSET {}",
            super::super::sql_handler::MAX_ROW_LIMIT
        );
        let SqlMerge::Unsupported(why) = sql_merge_strategy(&sql) else {
            panic!("a page past the fetch ceiling cannot be assembled");
        };
        assert!(why.contains("page by a value"), "{why}");
    }

    /// Up to the ceiling it is answered, so the refusal is a ceiling and not a
    /// discouragement.
    #[test]
    fn a_page_within_reach_is_answered() {
        let sql = format!(
            "SELECT id FROM t ORDER BY id DESC LIMIT 20 OFFSET {}",
            super::super::sql_handler::MAX_ROW_LIMIT - 20
        );
        let SqlMerge::Concatenate(post) = sql_merge_strategy(&sql) else {
            panic!("a page within the ceiling is answered");
        };
        assert_eq!(
            post.node_fetch_rows(1_000),
            super::super::sql_handler::MAX_ROW_LIMIT
        );
    }

    /// Without an ORDER BY there is no ranking to get wrong — which rows a
    /// bare OFFSET skips is unspecified in SQL — so it is not refused.
    #[test]
    fn an_unordered_deep_offset_is_not_refused() {
        let sql = format!(
            "SELECT id FROM t LIMIT 20 OFFSET {}",
            super::super::sql_handler::MAX_ROW_LIMIT + 1
        );
        assert!(matches!(
            sql_merge_strategy(&sql),
            SqlMerge::Concatenate(_)
        ));
    }
}

#[cfg(test)]
mod staging_type_tests {
    use super::*;
    use chronik_columnar::datafusion::arrow::datatypes::DataType;

    fn kind(values: &[serde_json::Value]) -> (DataType, bool) {
        let refs: Vec<&serde_json::Value> = values.iter().collect();
        column_kind(&refs)
    }

    #[test]
    fn counts_stay_integers() {
        let (ty, nullable) = kind(&[serde_json::json!(1), serde_json::json!(60)]);
        assert_eq!(ty, DataType::Int64, "a summed COUNT must not become 60.0");
        assert!(!nullable);
    }

    /// A u64 past `i64::MAX` was counted as an integer and then read back with
    /// `as_i64`, which gives `None` — so the value was staged as null and the
    /// finishing query computed over nothing.
    #[test]
    fn a_number_too_large_for_i64_survives_as_a_float() {
        let big = serde_json::json!(u64::MAX);
        assert_eq!(kind(std::slice::from_ref(&big)).0, DataType::Float64);
        assert!(
            big.as_f64().is_some(),
            "and the staged array can read it back"
        );
    }

    #[test]
    fn mixed_shapes_fall_back_to_text_rather_than_guessing() {
        assert_eq!(
            kind(&[serde_json::json!(1), serde_json::json!("x")]).0,
            DataType::Utf8
        );
        assert_eq!(
            kind(&[serde_json::json!(true), serde_json::json!(1)]).0,
            DataType::Utf8
        );
    }

    #[test]
    fn integers_and_floats_are_one_numeric_column() {
        assert_eq!(
            kind(&[serde_json::json!(1), serde_json::json!(1.5)]).0,
            DataType::Float64
        );
    }

    #[test]
    fn an_all_null_column_is_nullable() {
        let (_, nullable) = kind(&[serde_json::Value::Null, serde_json::Value::Null]);
        assert!(nullable);
    }
}

/// Aggregates answered in two phases (#213): each node returns its
/// accumulator's state, the coordinator merges the states and evaluates them.
///
/// Run end to end in process: three "nodes" each execute the planner's node
/// query over their share of the rows (with the engine's UDFs registered, as a
/// node has them), the answers are merged as the handler merges them, and the
/// result is compared with one engine running the caller's query over every row.
#[cfg(test)]
mod state_merge_tests {
    use super::*;
    use chronik_columnar::datafusion::arrow::array::{Int64Array, StringArray};
    use chronik_columnar::datafusion::arrow::datatypes::{DataType, Field, Schema};
    use chronik_columnar::datafusion::arrow::record_batch::RecordBatch;
    use chronik_columnar::datafusion::prelude::SessionContext;
    use std::sync::Arc;

    /// `(k, v, ts)` rows: k cycles over four keys, v and ts follow the row.
    fn rows(range: std::ops::Range<i64>) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, false),
            Field::new("v", DataType::Int64, false),
            Field::new("ts", DataType::Int64, false),
        ]));
        let k: Vec<String> = range.clone().map(|i| format!("k{}", i % 4)).collect();
        let v: Vec<i64> = range.clone().map(|i| (i * 7919) % 1000).collect();
        let ts: Vec<i64> = range.collect();
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(k)),
                Arc::new(Int64Array::from(v)),
                Arc::new(Int64Array::from(ts)),
            ],
        )
        .unwrap()
    }

    async fn run(batch: RecordBatch, sql: &str) -> SqlResponse {
        let ctx = SessionContext::new();
        chronik_columnar::udfs::register_udfs(&ctx).unwrap();
        ctx.register_batch("t", batch).unwrap();
        let df = ctx.sql(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        let columns: Vec<String> =
            df.schema().fields().iter().map(|f| f.name().clone()).collect();
        let batches = df.collect().await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        let mut out = Vec::new();
        for b in &batches {
            for r in 0..b.num_rows() {
                let mut row = HashMap::new();
                for (i, c) in columns.iter().enumerate() {
                    row.insert(
                        c.clone(),
                        super::super::sql_handler::arrow_value_to_json(b.column(i), r),
                    );
                }
                out.push(row);
            }
        }
        SqlResponse {
            columns,
            row_count: out.len(),
            rows: out,
            execution_time_ms: 0,
            truncated: false,
            partial: false,
            incomplete_nodes: Vec::new(),
        }
    }

    /// The caller's query answered by three nodes holding 0..400, 400..700 and
    /// 700..1200, merged as `execute_sql_inner` merges them.
    async fn distributed(sql: &str) -> SqlResponse {
        let strategy = sql_merge_strategy(sql);
        let (node_sql, post) = match &strategy {
            SqlMerge::ScalarAggregate { post, .. } | SqlMerge::GroupedAggregate { post, .. } => {
                (post.node_sql.clone().unwrap_or_else(|| sql.to_string()), post.clone())
            }
            other => panic!("{sql} should merge, got {other:?}"),
        };
        let mut answers = Vec::new();
        for range in [0..400, 400..700, 700..1200] {
            answers.push(run(rows(range), &node_sql).await);
        }
        let first = answers.remove(0);
        match strategy {
            SqlMerge::ScalarAggregate { how, post } => {
                let mut merged = merge_scalar_aggregate(first, answers, &how);
                finish_derived(&mut merged, &post.derived);
                apply_finish(&mut merged.rows, &post);
                merged
            }
            SqlMerge::GroupedAggregate { how, .. } => {
                let merged = merge_grouped_aggregate(first, answers, &how, &post, usize::MAX);
                match post.finish_sql.as_deref() {
                    None => merged,
                    Some(finish_sql) => {
                        let mut finished =
                            run_finish_sql(merged, finish_sql, post.node_sql.as_deref())
                                .await
                                .unwrap_or_else(|e| panic!("{sql}: {e}"));
                        apply_finish(&mut finished.rows, &post);
                        finished
                    }
                }
            }
            _ => unreachable!(),
        }
    }

    async fn single(sql: &str) -> SqlResponse {
        run(rows(0..1200), sql).await
    }

    fn num(row: &HashMap<String, serde_json::Value>, c: &str) -> f64 {
        row.get(c)
            .and_then(|v| v.as_f64())
            .unwrap_or_else(|| panic!("{c} is not a number in {row:?}"))
    }

    #[test]
    fn approximate_aggregates_are_planned_as_states() {
        for sql in [
            "SELECT approx_distinct(v) AS d FROM t",
            "SELECT approx_median(v) AS m FROM t",
            "SELECT approx_percentile_cont(v, 0.95) AS p FROM t",
            "SELECT approx_percentile_cont(0.95) WITHIN GROUP (ORDER BY v) AS p FROM t",
            "SELECT last_value(v ORDER BY ts) AS l FROM t",
            "SELECT k, first_value(v ORDER BY ts) AS f FROM t GROUP BY k",
        ] {
            let (how, post) = match sql_merge_strategy(sql) {
                SqlMerge::ScalarAggregate { how, post } => {
                    (how.into_iter().map(Some).collect::<Vec<_>>(), post)
                }
                SqlMerge::GroupedAggregate { how, post } => (how, post),
                other => panic!("{sql}: {other:?}"),
            };
            assert!(how.contains(&Some(AggMerge::State)), "{sql}: {how:?}");
            let node_sql = post.node_sql.as_deref().unwrap_or_default();
            assert!(node_sql.contains("__chronik_partial_"), "{sql}: {node_sql}");
        }
    }

    /// The exact quantiles keep their exact path.
    #[test]
    fn exact_quantiles_are_not_states() {
        let SqlMerge::GroupedAggregate { post, .. } =
            sql_merge_strategy("SELECT median(v) AS m FROM t")
        else {
            panic!("median is answered");
        };
        assert!(post.quantile.is_some());
    }

    #[tokio::test]
    async fn approx_distinct_matches_one_node() {
        let sql = "SELECT k, approx_distinct(v) AS d, COUNT(*) AS n FROM t GROUP BY k ORDER BY k";
        let (got, want) = (distributed(sql).await, single(sql).await);
        assert_eq!(got.rows.len(), 4);
        for (g, w) in got.rows.iter().zip(&want.rows) {
            assert_eq!(g["k"], w["k"]);
            assert_eq!(num(g, "n"), num(w, "n"));
            // HyperLogLog registers merge exactly: the same sketch either way.
            assert_eq!(num(g, "d"), num(w, "d"), "{g:?} vs {w:?}");
        }
    }

    #[tokio::test]
    async fn approx_percentiles_are_close_to_one_node() {
        let sql = "SELECT approx_median(v) AS m, approx_percentile_cont(v, 0.9) AS p, \
                   approx_percentile_cont(0.1) WITHIN GROUP (ORDER BY v) AS q FROM t";
        let (got, want) = (distributed(sql).await, single(sql).await);
        for c in ["m", "p", "q"] {
            let (g, w) = (num(&got.rows[0], c), num(&want.rows[0], c));
            assert!((g - w).abs() <= 10.0, "{c}: {g} vs {w}");
        }
    }

    #[tokio::test]
    async fn last_and_first_value_follow_their_ordering_across_nodes() {
        // The last row by ts is on the third node, the first on the first.
        let sql = "SELECT k, last_value(v ORDER BY ts) AS l, first_value(v ORDER BY ts) AS f \
                   FROM t GROUP BY k ORDER BY k";
        let (got, want) = (distributed(sql).await, single(sql).await);
        assert_eq!(got.rows, want.rows);
    }

    #[tokio::test]
    async fn a_state_inside_an_expression_is_finished() {
        let sql = "SELECT k, ROUND(approx_percentile_cont(v, 0.5)) AS p, COUNT(*) AS n \
                   FROM t GROUP BY k HAVING COUNT(*) > 0 ORDER BY p DESC LIMIT 2";
        let (got, want) = (distributed(sql).await, single(sql).await);
        assert_eq!(got.rows.len(), 2, "{:?}", got.rows);
        for (g, w) in got.rows.iter().zip(&want.rows) {
            assert!((num(g, "p") - num(w, "p")).abs() <= 10.0, "{g:?} vs {w:?}");
            assert_eq!(num(g, "n"), num(w, "n"));
        }
    }

    #[tokio::test]
    async fn no_matching_rows_answers_as_one_node_does() {
        let sql = "SELECT approx_distinct(v) AS d, last_value(v ORDER BY ts) AS l FROM t WHERE v < 0";
        let (got, want) = (distributed(sql).await, single(sql).await);
        assert_eq!(got.rows, want.rows);
    }
}
