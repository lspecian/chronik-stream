//! Where each node of a cluster keeps its data in a shared object store.
//!
//! Every node archives every partition it holds — leader or follower — and
//! names the objects by topic, partition and offsets alone
//! (`segments/<topic>/<partition>/<min>-<max>.segment`, Tantivy archives,
//! Parquet). With one local directory per node that is harmless. In one remote
//! bucket the replicas wrote the same keys: overlapping objects from different
//! nodes under one name, three uploads of every byte, and a node trimming its
//! archive (retention, a divergent log cut) deleted objects the other nodes
//! still listed — records their WAL no longer held.
//!
//! So in cluster mode with a remote store, a node's data lives under
//! `<prefix>/node-<id>/`: its own replica, which only it writes and deletes.
//! Cluster-wide images stay at the shared prefix — disaster recovery reads every
//! node's catalog and local images from there (`metadata_dr`).
//!
//! A cluster that archived under the shared prefix before this keeps that data:
//! on first start each node copies the legacy objects into its namespace
//! (server-side copies) and records it with a marker, so a node whose WAL no
//! longer holds the records still serves them. The legacy objects are left in
//! place for the operator to remove once every node has its marker.
//!
//! Single-node and local stores are unchanged: one writer, nothing to separate.

use std::sync::Arc;

use chronik_storage::ObjectStoreTrait;
use futures::stream::{self, StreamExt};
use tracing::{info, warn};

/// What marks a node's namespace as set up (the legacy archive adopted).
const LAYOUT_MARKER: &str = ".layout-v1";

/// Top-level prefixes of data objects (raw segments, Tantivy archives,
/// Parquet), as written at the shared prefix before per-node namespaces.
fn legacy_data_prefixes() -> Vec<String> {
    let columnar = std::env::var("CHRONIK_COLUMNAR_S3_PREFIX").unwrap_or_else(|_| "columnar".to_string());
    vec!["segments/".to_string(), "tantivy_indexes/".to_string(), format!("{}/", columnar.trim_end_matches('/'))]
}

/// The store prefix of `node_id`'s data under the shared `prefix`.
pub fn node_prefix(prefix: Option<&str>, node_id: u64) -> String {
    match prefix.map(|p| p.trim_end_matches('/')).filter(|p| !p.is_empty()) {
        Some(p) => format!("{p}/node-{node_id}"),
        None => format!("node-{node_id}"),
    }
}

/// The key, relative to the shared prefix, of `key` in `node_id`'s namespace.
fn in_namespace(node_id: u64, key: &str) -> String {
    format!("node-{node_id}/{key}")
}

/// Copy what was archived at the shared prefix into `node_id`'s namespace,
/// once. `shared` is the store at the shared prefix. Fails rather than start
/// without data the node may need; copies are idempotent, so a restart retries.
pub async fn adopt_legacy_archive(shared: &Arc<dyn ObjectStoreTrait>, node_id: u64) -> chronik_common::Result<()> {
    let marker = in_namespace(node_id, LAYOUT_MARKER);
    let internal = |e: chronik_storage::object_store::ObjectStoreError| chronik_common::Error::Internal(e.to_string());
    if shared.exists(&marker).await.map_err(internal)? {
        return Ok(());
    }
    let mut keys = Vec::new();
    let mut bytes = 0u64;
    for prefix in legacy_data_prefixes() {
        for object in shared.list(&prefix).await.map_err(internal)? {
            bytes += object.size;
            keys.push(object.key);
        }
    }
    if !keys.is_empty() {
        info!(
            node_id,
            objects = keys.len(),
            bytes,
            "Object store: adopting the archive written at the shared prefix into this node's namespace"
        );
    }
    let failed: Vec<String> = stream::iter(keys.iter().cloned())
        .map(|key| {
            let shared = shared.clone();
            async move {
                let to = in_namespace(node_id, &key);
                match shared.copy(&key, &to).await {
                    Ok(()) => None,
                    Err(e) => {
                        warn!("Object store: could not copy {} to {}: {}", key, to, e);
                        Some(key)
                    }
                }
            }
        })
        .buffer_unordered(16)
        .filter_map(|f| async move { f })
        .collect()
        .await;
    if !failed.is_empty() {
        return Err(chronik_common::Error::Internal(format!(
            "adopting the shared archive: {} of {} objects could not be copied into node-{}/ (retried at the next start)",
            failed.len(),
            keys.len(),
            node_id
        )));
    }
    let note = format!("adopted {} objects ({} bytes) from the shared prefix\n", keys.len(), bytes);
    shared.put(&marker, note.into_bytes().into()).await.map_err(internal)?;
    if !keys.is_empty() {
        info!(
            node_id,
            objects = keys.len(),
            "Object store: archive adopted; the copies at the shared prefix can be deleted once every node has node-<id>/{}",
            LAYOUT_MARKER
        );
    }
    Ok(())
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

    async fn local(dir: &std::path::Path) -> Arc<dyn ObjectStoreTrait> {
        use chronik_storage::object_store::{ObjectStoreConfig, ObjectStoreFactory, StorageBackend};
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            connection: Default::default(),
            performance: Default::default(),
            retry: Default::default(),
            auth: Default::default(),
            default_metadata: None,
            encryption: None,
        };
        Arc::from(ObjectStoreFactory::create(config).await.unwrap())
    }

    /// The legacy data objects are copied into the namespace once (images
    /// under dr/ and other nodes' namespaces are not), and a second start does
    /// nothing.
    #[tokio::test]
    async fn the_shared_archive_is_adopted_once() {
        let dir = tempfile::tempdir().unwrap();
        let shared = local(dir.path()).await;
        for key in [
            "segments/t/0/0-9.segment",
            "tantivy_indexes/t/partition-0/segment-0-9-r1.tar",
            "columnar/t/partition=0/a.parquet",
            "dr/catalog/node-1.img",
            "node-2/segments/t/0/0-9.segment",
        ] {
            shared.put(key, bytes::Bytes::from_static(b"x")).await.unwrap();
        }
        adopt_legacy_archive(&shared, 1).await.unwrap();
        for key in ["segments/t/0/0-9.segment", "tantivy_indexes/t/partition-0/segment-0-9-r1.tar", "columnar/t/partition=0/a.parquet"] {
            assert!(shared.exists(&format!("node-1/{key}")).await.unwrap(), "{key} adopted");
            assert!(shared.exists(key).await.unwrap(), "{key} left in place");
        }
        assert!(!shared.exists("node-1/dr/catalog/node-1.img").await.unwrap(), "images stay shared");
        assert!(!shared.exists("node-1/node-2/segments/t/0/0-9.segment").await.unwrap(), "other namespaces untouched");
        assert!(shared.exists("node-1/.layout-v1").await.unwrap());

        // Marked: a new legacy object is not picked up again.
        shared.put("segments/t/0/10-19.segment", bytes::Bytes::from_static(b"y")).await.unwrap();
        adopt_legacy_archive(&shared, 1).await.unwrap();
        assert!(!shared.exists("node-1/segments/t/0/10-19.segment").await.unwrap());
    }
}
