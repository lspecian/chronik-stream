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
//! each node copies the legacy objects into its namespace (server-side copies)
//! and records it with a marker, so a node whose WAL no longer holds the records
//! still serves them. The copy runs in the background — tens of gigabytes take
//! longer than a broker may take to start — and resumes after a restart with
//! what is not yet in the namespace. Until it is done the node's store
//! ([`AdoptingStore`]) reads a data object the namespace lacks from the shared
//! prefix, lists both, and records a delete of a legacy object as a tombstone
//! in the namespace instead of touching the shared copy, which other nodes
//! still read. The legacy objects are left in place for the operator to remove
//! once every node has its marker.
//!
//! Single-node and local stores are unchanged: one writer, nothing to separate.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use chronik_storage::object_store::{
    GetOptions, ListOptions, MultipartUpload, MultipartUploadPart, ObjectMetadata, ObjectStoreError,
    ObjectStoreResult, PutOptions,
};
use chronik_storage::ObjectStoreTrait;
use futures::stream::{self, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::{info, warn};

/// What marks a node's namespace as set up (the legacy archive adopted).
const LAYOUT_MARKER: &str = ".layout-v1";

/// Where, in a node's namespace, deletes of legacy objects made during the
/// adoption are recorded (`<this>/<key>`), so a restart does not copy them back.
const TOMBSTONES: &str = ".layout-v1-deleted/";

/// Server-side copies in flight at once.
const COPY_CONCURRENCY: usize = 16;

/// Key locks (striped): a copy and a write or delete of the same key do not interleave.
const LOCK_STRIPES: usize = 64;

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

/// The store a cluster node on a shared remote store keeps its data in.
/// `node` is the store at the node's namespace, `shared` the one at the shared
/// prefix. When the namespace is marked as set up this is `node` itself;
/// otherwise an [`AdoptingStore`] over both, with the copy started in the
/// background (it retries until it completes).
pub async fn node_store(
    node: Arc<dyn ObjectStoreTrait>,
    shared: Arc<dyn ObjectStoreTrait>,
    node_id: u64,
) -> chronik_common::Result<Arc<dyn ObjectStoreTrait>> {
    let marker = in_namespace(node_id, LAYOUT_MARKER);
    if shared.exists(&marker).await.map_err(|e| chronik_common::Error::Internal(e.to_string()))? {
        return Ok(node);
    }
    let store = Arc::new(AdoptingStore::new(node, shared, node_id));
    let adopting = store.clone();
    tokio::spawn(async move { adopting.adopt().await });
    Ok(store)
}

/// A node's store while the legacy archive is being copied into its namespace:
/// the namespace over the shared prefix's data objects. Writes go to the
/// namespace only; reads and lists of data keys see the namespace first and
/// the shared copy where the namespace has none; a delete of a legacy object
/// leaves the shared copy and hides it from this node. Once the copy is done
/// (`adopted`) every call is the namespace's alone.
pub struct AdoptingStore {
    node: Arc<dyn ObjectStoreTrait>,
    shared: Arc<dyn ObjectStoreTrait>,
    node_id: u64,
    prefixes: Vec<String>,
    adopted: AtomicBool,
    /// Legacy keys this node deleted (mirrors the tombstones in the namespace).
    deleted: Mutex<HashSet<String>>,
    locks: Vec<tokio::sync::Mutex<()>>,
}

impl AdoptingStore {
    fn new(node: Arc<dyn ObjectStoreTrait>, shared: Arc<dyn ObjectStoreTrait>, node_id: u64) -> Self {
        Self {
            node,
            shared,
            node_id,
            prefixes: legacy_data_prefixes(),
            adopted: AtomicBool::new(false),
            deleted: Mutex::new(HashSet::new()),
            locks: (0..LOCK_STRIPES).map(|_| tokio::sync::Mutex::new(())).collect(),
        }
    }

    /// Whether `key` may still have its only copy at the shared prefix.
    fn legacy(&self, key: &str) -> bool {
        !self.adopted.load(Ordering::Acquire) && self.prefixes.iter().any(|p| key.starts_with(p.as_str()))
    }

    /// Whether `key` is legacy and this node has not deleted it: the shared copy counts.
    fn shared_counts(&self, key: &str) -> bool {
        self.legacy(key) && !self.deleted.lock().unwrap().contains(key)
    }

    async fn lock(&self, key: &str) -> tokio::sync::MutexGuard<'_, ()> {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        self.locks[(h.finish() as usize) % LOCK_STRIPES].lock().await
    }

    /// Lock `key` when a copy could race with a write of it.
    async fn lock_if_legacy(&self, key: &str) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if self.legacy(key) {
            Some(self.lock(key).await)
        } else {
            None
        }
    }

    /// Copy the legacy objects into the namespace, retrying until done.
    async fn adopt(self: Arc<Self>) {
        let mut wait = Duration::from_secs(5);
        loop {
            match self.adopt_once().await {
                Ok(()) => return,
                Err(e) => {
                    warn!(
                        node_id = self.node_id,
                        "Object store: adopting the shared archive is not complete ({e}); retrying in {}s \
                         (until then this node reads the legacy objects from the shared prefix)",
                        wait.as_secs()
                    );
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(Duration::from_secs(300));
                }
            }
        }
    }

    async fn adopt_once(&self) -> Result<(), String> {
        let text = |e: ObjectStoreError| e.to_string();
        for t in self.node.list(TOMBSTONES).await.map_err(text)? {
            if let Some(key) = t.key.strip_prefix(TOMBSTONES) {
                self.deleted.lock().unwrap().insert(key.to_string());
            }
        }
        let mut legacy = Vec::new();
        let mut present = HashSet::new();
        for prefix in &self.prefixes {
            legacy.extend(self.shared.list(prefix).await.map_err(text)?);
            present.extend(self.node.list(prefix).await.map_err(text)?.into_iter().map(|o| o.key));
        }
        let todo: Vec<ObjectMetadata> = {
            let deleted = self.deleted.lock().unwrap();
            legacy.iter().filter(|o| !present.contains(&o.key) && !deleted.contains(&o.key)).cloned().collect()
        };
        let todo_bytes: u64 = todo.iter().map(|o| o.size).sum();
        let total = todo.len();
        if !todo.is_empty() {
            info!(
                node_id = self.node_id,
                objects = legacy.len(),
                to_copy = todo.len(),
                bytes = todo_bytes,
                "Object store: adopting the archive written at the shared prefix into this node's namespace (in the background)"
            );
        }

        let progress = Progress {
            copied: AtomicU64::new(0),
            copied_bytes: AtomicU64::new(0),
            last_report: Mutex::new(Instant::now()),
            total,
            total_bytes: todo_bytes,
        };
        let results: Vec<Option<String>> = stream::iter(todo.into_iter())
            .map(|object| self.copy_one(object, &progress))
            .buffer_unordered(COPY_CONCURRENCY)
            .collect()
            .await;
        let failed = results.into_iter().flatten().count();
        if failed > 0 {
            return Err(format!("{failed} of {total} objects could not be copied"));
        }
        let note = format!("adopted {} objects from the shared prefix\n", legacy.len());
        self.shared
            .put(&in_namespace(self.node_id, LAYOUT_MARKER), note.into_bytes().into())
            .await
            .map_err(text)?;
        self.adopted.store(true, Ordering::Release);
        // The tombstones only served the adoption.
        for t in self.node.list(TOMBSTONES).await.unwrap_or_default() {
            let _ = self.node.delete(&t.key).await;
        }
        if !legacy.is_empty() {
            info!(
                node_id = self.node_id,
                objects = legacy.len(),
                "Object store: archive adopted; the copies at the shared prefix can be deleted once every node has node-<id>/{}",
                LAYOUT_MARKER
            );
        }
        Ok(())
    }

    /// Copy one legacy object into the namespace unless this node wrote or
    /// deleted it since the listing (its own version wins). The key, if it failed.
    async fn copy_one(&self, object: ObjectMetadata, progress: &Progress) -> Option<String> {
        let key = object.key;
        let _guard = self.lock(&key).await;
        if self.deleted.lock().unwrap().contains(&key) {
            return None;
        }
        match self.node.exists(&key).await {
            Ok(true) => return None,
            Ok(false) => {}
            Err(e) => {
                warn!("Object store: could not check {} in node-{}/: {}", key, self.node_id, e);
                return Some(key);
            }
        }
        let to = in_namespace(self.node_id, &key);
        if let Err(e) = self.shared.copy(&key, &to).await {
            warn!("Object store: could not copy {} to {}: {}", key, to, e);
            return Some(key);
        }
        progress.copied(self.node_id, object.size);
        None
    }

    /// Whether the namespace lacks `key` and the shared copy stands in for it.
    async fn read_shared(&self, key: &str) -> ObjectStoreResult<bool> {
        Ok(self.shared_counts(key) && !self.node.exists(key).await?)
    }
}

/// How far an adoption pass is, logged every 30 seconds.
struct Progress {
    copied: AtomicU64,
    copied_bytes: AtomicU64,
    last_report: Mutex<Instant>,
    total: usize,
    total_bytes: u64,
}

impl Progress {
    fn copied(&self, node_id: u64, size: u64) {
        let n = self.copied.fetch_add(1, Ordering::Relaxed) + 1;
        let b = self.copied_bytes.fetch_add(size, Ordering::Relaxed) + size;
        let mut last = self.last_report.lock().unwrap();
        if last.elapsed() >= Duration::from_secs(30) {
            *last = Instant::now();
            info!(
                node_id,
                "Object store: adopting the shared archive: {} of {} objects, {} of {} bytes",
                n,
                self.total,
                b,
                self.total_bytes
            );
        }
    }
}

fn not_found(r: &ObjectStoreResult<impl Sized>) -> bool {
    matches!(r, Err(ObjectStoreError::NotFound { .. }))
}

#[async_trait]
impl ObjectStoreTrait for AdoptingStore {
    fn local_path(&self, key: &str) -> Option<std::path::PathBuf> {
        if self.legacy(key) {
            None
        } else {
            self.node.local_path(key)
        }
    }

    async fn put_with_options(&self, key: &str, data: Bytes, options: PutOptions) -> ObjectStoreResult<()> {
        let _guard = self.lock_if_legacy(key).await;
        self.node.put_with_options(key, data, options).await
    }

    async fn put_file(&self, key: &str, path: &std::path::Path) -> ObjectStoreResult<()> {
        let _guard = self.lock_if_legacy(key).await;
        self.node.put_file(key, path).await
    }

    async fn get_with_options(&self, key: &str, options: GetOptions) -> ObjectStoreResult<Bytes> {
        let r = self.node.get_with_options(key, options.clone()).await;
        if not_found(&r) && self.shared_counts(key) {
            return self.shared.get_with_options(key, options).await;
        }
        r
    }

    async fn get_range(&self, key: &str, offset: u64, length: u64) -> ObjectStoreResult<Bytes> {
        let r = self.node.get_range(key, offset, length).await;
        if not_found(&r) && self.shared_counts(key) {
            return self.shared.get_range(key, offset, length).await;
        }
        r
    }

    async fn get_suffix(&self, key: &str, length: u64) -> ObjectStoreResult<(Bytes, u64)> {
        let r = self.node.get_suffix(key, length).await;
        if not_found(&r) && self.shared_counts(key) {
            return self.shared.get_suffix(key, length).await;
        }
        r
    }

    async fn delete(&self, key: &str) -> ObjectStoreResult<()> {
        if !self.legacy(key) {
            return self.node.delete(key).await;
        }
        let _guard = self.lock(key).await;
        let hide = !self.deleted.lock().unwrap().contains(key) && self.shared.exists(key).await?;
        if hide {
            self.node.put(&format!("{TOMBSTONES}{key}"), Bytes::new()).await?;
            self.deleted.lock().unwrap().insert(key.to_string());
        }
        match self.node.delete(key).await {
            Err(ObjectStoreError::NotFound { .. }) if hide => Ok(()),
            r => r,
        }
    }

    async fn delete_batch(&self, keys: &[String]) -> ObjectStoreResult<Vec<ObjectStoreResult<()>>> {
        let mut results = Vec::with_capacity(keys.len());
        for key in keys {
            results.push(self.delete(key).await);
        }
        Ok(results)
    }

    async fn list_with_options(&self, prefix: &str, options: ListOptions) -> ObjectStoreResult<Vec<ObjectMetadata>> {
        let mut objects = self.node.list_with_options(prefix, options.clone()).await?;
        let overlaps = |p: &String| p.starts_with(prefix) || prefix.starts_with(p.as_str());
        if self.adopted.load(Ordering::Acquire) || !self.prefixes.iter().any(overlaps) {
            return Ok(objects);
        }
        let limit = options.limit;
        let all = ListOptions { limit: None, continuation_token: None, ..options };
        let own: HashSet<String> = objects.iter().map(|o| o.key.clone()).collect();
        let shared: Vec<ObjectMetadata> = self.shared.list_with_options(prefix, all).await?;
        objects.extend(shared.into_iter().filter(|o| !own.contains(&o.key) && self.shared_counts(&o.key)));
        objects.sort_by(|a, b| a.key.cmp(&b.key));
        if let Some(limit) = limit {
            objects.truncate(limit);
        }
        Ok(objects)
    }

    async fn exists(&self, key: &str) -> ObjectStoreResult<bool> {
        if self.node.exists(key).await? {
            return Ok(true);
        }
        Ok(self.shared_counts(key) && self.shared.exists(key).await?)
    }

    async fn head(&self, key: &str) -> ObjectStoreResult<ObjectMetadata> {
        let r = self.node.head(key).await;
        if not_found(&r) && self.shared_counts(key) {
            return self.shared.head(key).await;
        }
        r
    }

    async fn copy(&self, from_key: &str, to_key: &str) -> ObjectStoreResult<()> {
        let _guard = self.lock_if_legacy(to_key).await;
        if self.read_shared(from_key).await? {
            return self.shared.copy(from_key, &in_namespace(self.node_id, to_key)).await;
        }
        self.node.copy(from_key, to_key).await
    }

    async fn start_multipart_upload(&self, key: &str) -> ObjectStoreResult<MultipartUpload> {
        self.node.start_multipart_upload(key).await
    }

    async fn upload_part(
        &self,
        upload: &MultipartUpload,
        part_number: u32,
        data: Bytes,
    ) -> ObjectStoreResult<MultipartUploadPart> {
        self.node.upload_part(upload, part_number, data).await
    }

    async fn complete_multipart_upload(
        &self,
        upload: &MultipartUpload,
        parts: Vec<MultipartUploadPart>,
    ) -> ObjectStoreResult<()> {
        let _guard = self.lock_if_legacy(&upload.key).await;
        self.node.complete_multipart_upload(upload, parts).await
    }

    async fn abort_multipart_upload(&self, upload: &MultipartUpload) -> ObjectStoreResult<()> {
        self.node.abort_multipart_upload(upload).await
    }

    async fn presign_get(&self, key: &str, expires_in: Duration) -> ObjectStoreResult<String> {
        if self.read_shared(key).await? {
            return self.shared.presign_get(key, expires_in).await;
        }
        self.node.presign_get(key, expires_in).await
    }

    async fn presign_put(&self, key: &str, expires_in: Duration) -> ObjectStoreResult<String> {
        self.node.presign_put(key, expires_in).await
    }

    async fn stream_to_writer(&self, key: &str, writer: Pin<Box<dyn AsyncWrite + Send>>) -> ObjectStoreResult<u64> {
        if self.read_shared(key).await? {
            return self.shared.stream_to_writer(key, writer).await;
        }
        self.node.stream_to_writer(key, writer).await
    }

    async fn stream_from_reader(
        &self,
        key: &str,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
    ) -> ObjectStoreResult<()> {
        let _guard = self.lock_if_legacy(key).await;
        self.node.stream_from_reader(key, reader, content_length).await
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

    async fn local(dir: &std::path::Path) -> Arc<dyn ObjectStoreTrait> {
        use chronik_storage::object_store::{ObjectStoreConfig, ObjectStoreFactory, StorageBackend};
        std::fs::create_dir_all(dir).unwrap();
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

    const LEGACY: [&str; 3] = [
        "segments/t/0/0-9.segment",
        "tantivy_indexes/t/partition-0/segment-0-9-r1.tar",
        "columnar/t/partition=0/a.parquet",
    ];

    /// A shared store holding a legacy archive, a DR image and another node's
    /// namespace; and node 1's namespace store over it.
    async fn stores(dir: &std::path::Path) -> (Arc<dyn ObjectStoreTrait>, Arc<dyn ObjectStoreTrait>) {
        let shared = local(dir).await;
        for key in LEGACY.iter().copied().chain(["dr/catalog/node-1.img", "node-2/segments/t/0/0-9.segment"]) {
            shared.put(key, Bytes::from(format!("shared {key}"))).await.unwrap();
        }
        (shared, local(&dir.join("node-1")).await)
    }

    async fn wait_adopted(store: &Arc<dyn ObjectStoreTrait>, shared: &Arc<dyn ObjectStoreTrait>) {
        for _ in 0..500 {
            if shared.exists("node-1/.layout-v1").await.unwrap() {
                // The marker is written just before the flag flips.
                tokio::time::sleep(Duration::from_millis(20)).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = store;
        panic!("adoption did not finish");
    }

    /// The legacy data objects are copied into the namespace (images under dr/
    /// and other nodes' namespaces are not), and a marked namespace is used as is.
    #[tokio::test]
    async fn the_shared_archive_is_adopted_once() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, node) = stores(dir.path()).await;
        let store = node_store(node.clone(), shared.clone(), 1).await.unwrap();
        wait_adopted(&store, &shared).await;
        for key in LEGACY {
            assert_eq!(node.get(key).await.unwrap(), Bytes::from(format!("shared {key}")), "{key} adopted");
            assert!(shared.exists(key).await.unwrap(), "{key} left in place");
        }
        assert!(!node.exists("dr/catalog/node-1.img").await.unwrap(), "images stay shared");
        assert!(!node.exists("node-2/segments/t/0/0-9.segment").await.unwrap(), "other namespaces untouched");

        // Marked: the namespace store itself, and a new legacy object is not picked up.
        shared.put("segments/t/0/10-19.segment", Bytes::from_static(b"y")).await.unwrap();
        let again = node_store(node.clone(), shared.clone(), 1).await.unwrap();
        assert!(!again.exists("segments/t/0/10-19.segment").await.unwrap());
    }

    /// Before the copy, the node reads, lists and deletes as if the legacy
    /// objects were its own — without touching the shared copies — and the
    /// copy then skips what the node wrote or deleted meanwhile.
    #[tokio::test]
    async fn until_adopted_the_shared_copies_stand_in() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, node) = stores(dir.path()).await;
        let adopting = Arc::new(AdoptingStore::new(node.clone(), shared.clone(), 1));
        let store: Arc<dyn ObjectStoreTrait> = adopting.clone();

        // Reads fall through to the shared prefix.
        let seg = "segments/t/0/0-9.segment";
        assert_eq!(store.get(seg).await.unwrap(), Bytes::from(format!("shared {seg}")));
        assert_eq!(store.get_range(seg, 0, 6).await.unwrap(), Bytes::from_static(b"shared"));
        assert!(store.exists(seg).await.unwrap());
        assert_eq!(store.head(seg).await.unwrap().size, format!("shared {seg}").len() as u64);
        assert!(!store.exists("dr/catalog/node-1.img").await.unwrap(), "only data prefixes fall through");
        assert!(not_found(&store.get("segments/t/0/99-99.segment").await));

        // Lists merge both, the namespace's version winning.
        store.put("segments/t/1/0-4.segment", Bytes::from_static(b"own")).await.unwrap();
        let keys: Vec<String> = store.list("segments/").await.unwrap().into_iter().map(|o| o.key).collect();
        assert_eq!(keys, vec!["segments/t/0/0-9.segment".to_string(), "segments/t/1/0-4.segment".to_string()]);
        assert_eq!(store.list_with_options("segments/", ListOptions { limit: Some(1), ..Default::default() }).await.unwrap().len(), 1);

        // A write replaces the legacy object for this node only.
        let tar = "tantivy_indexes/t/partition-0/segment-0-9-r1.tar";
        store.put(tar, Bytes::from_static(b"rebuilt")).await.unwrap();
        assert_eq!(store.get(tar).await.unwrap(), Bytes::from_static(b"rebuilt"));

        // A delete hides the legacy object from this node and leaves the shared copy.
        store.delete(seg).await.unwrap();
        assert!(!store.exists(seg).await.unwrap());
        assert!(not_found(&store.get(seg).await));
        assert!(!store.list("segments/t/0/").await.unwrap().iter().any(|o| o.key == seg));
        assert!(shared.exists(seg).await.unwrap(), "other nodes still read it");

        // The copy skips both, and a restart remembers the delete.
        let restarted = Arc::new(AdoptingStore::new(node.clone(), shared.clone(), 1));
        restarted.adopt_once().await.unwrap();
        assert!(!node.exists(seg).await.unwrap(), "a deleted object is not copied back");
        assert_eq!(node.get(tar).await.unwrap(), Bytes::from_static(b"rebuilt"), "the node's own version wins");
        let parquet = "columnar/t/partition=0/a.parquet";
        assert_eq!(node.get(parquet).await.unwrap(), Bytes::from(format!("shared {parquet}")));
        assert!(node.list(TOMBSTONES).await.unwrap().is_empty(), "tombstones go once adopted");
        assert!(shared.exists("node-1/.layout-v1").await.unwrap());

        // Adopted: the namespace alone.
        assert!(!restarted.exists(seg).await.unwrap());
        assert!(!restarted.legacy(parquet));
    }

    /// A copy that fails leaves the namespace unmarked; the next pass copies
    /// only what is still missing.
    #[tokio::test]
    async fn an_interrupted_adoption_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, node) = stores(dir.path()).await;
        // As if an earlier pass copied one object before the broker stopped.
        node.put(LEGACY[0], Bytes::from_static(b"copied earlier")).await.unwrap();
        let store = Arc::new(AdoptingStore::new(node.clone(), shared.clone(), 1));
        store.adopt_once().await.unwrap();
        assert_eq!(node.get(LEGACY[0]).await.unwrap(), Bytes::from_static(b"copied earlier"));
        for key in &LEGACY[1..] {
            assert!(node.exists(key).await.unwrap(), "{key} copied");
        }
    }
}
