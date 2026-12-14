//! Where each node of a cluster keeps its data in a shared object store.
//!
//! Every node archives every partition it holds — leader or follower — and
//! names the objects by topic, partition and offsets alone
//! (`segments/<topic>/<partition>/<min>-<max>.segment`, Tantivy archives,
//! Parquet). With one local directory per node that is harmless. In one remote
//! bucket the replicas would write the same keys: overlapping objects from
//! different nodes under one name, three uploads of every byte, and a node
//! trimming its archive (retention, a divergent log cut) would delete objects
//! the other nodes still list — records their WAL no longer holds.
//!
//! So in cluster mode with a remote store, a node's data lives under
//! `<prefix>/node-<id>/`: its own replica, which only it writes and deletes.
//! Cluster-wide images stay at the shared prefix — disaster recovery reads every
//! node's catalog and local images from there (`metadata_dr`).
//!
//! Single-node and local stores are unchanged: one writer, nothing to separate.

/// The store prefix of `node_id`'s data under the shared `prefix`.
pub fn node_prefix(prefix: Option<&str>, node_id: u64) -> String {
    match prefix.map(|p| p.trim_end_matches('/')).filter(|p| !p.is_empty()) {
        Some(p) => format!("{p}/node-{node_id}"),
        None => format!("node-{node_id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_prefixes_sit_under_the_shared_one() {
        assert_eq!(node_prefix(Some("stress"), 2), "stress/node-2");
        assert_eq!(node_prefix(Some("stress/"), 2), "stress/node-2");
        assert_eq!(node_prefix(None, 1), "node-1");
        assert_eq!(node_prefix(Some(""), 3), "node-3");
    }
}
