//! Recent archived files kept on local disk as well as in a remote store
//! (`local.retention.ms`, `local.retention.bytes`; #261).
//!
//! With a remote object store every archived file (raw segments, search
//! archives) lives in the bucket only, so a fetch or a search of anything
//! past the WAL reads it from there. [`LocalWindowStore`] sits in front of
//! the remote store: a file of a topic with a local window is written to the
//! bucket first, then kept on local disk too; reads use the local copy when
//! there is one; a delete removes both. [`LocalWindowStore::trim`] drops
//! local copies once they are outside their topic's window, oldest first;
//! the bucket copy stays until the topic's own retention deletes it.
//!
//! The local copies are always a subset of the bucket: a copy is made only
//! after the bucket accepted the file, and removed when it is deleted there.
//! A failed local write is logged and leaves the file bucket-only.
//!
//! A file's age is the time since its local copy was written. A merged file
//! is written new, so its copy stays for a window from the merge even when
//! it holds older records.

use async_trait::async_trait;
use bytes::Bytes;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::{debug, info, warn};

use crate::object_store::{
    backends::LocalBackend,
    config::ObjectStoreConfig,
    errors::{ObjectStoreError, ObjectStoreResult},
    storage::{
        GetOptions, ListOptions, MultipartUpload, MultipartUploadPart, ObjectMetadata, ObjectStore,
        PutOptions,
    },
};

/// The topic configs naming a topic's local window.
pub const LOCAL_RETENTION_MS: &str = "local.retention.ms";
pub const LOCAL_RETENTION_BYTES: &str = "local.retention.bytes";

/// How much of a partition's archived files stays on local disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// Copies younger than this stay; `None`: no time limit.
    pub max_age: Option<Duration>,
    /// The newest copies adding up to at most this many bytes stay, per
    /// partition; `None`: no size limit.
    pub max_bytes: Option<u64>,
}

impl Window {
    /// A topic's window: its `local.retention.ms` and `local.retention.bytes`,
    /// each falling back to the node's default (`default_ms`, `default_bytes`:
    /// `CHRONIK_LOCAL_RETENTION_MS` / `_BYTES`). `None` when neither is set
    /// anywhere, or either is 0: no local copies. A negative value (Kafka's
    /// -1 and -2) or an unset one is no limit on that side.
    pub fn resolve(
        config: &HashMap<String, String>,
        default_ms: Option<i64>,
        default_bytes: Option<i64>,
    ) -> Option<Window> {
        let read = |name: &str| config.get(name).and_then(|v| v.trim().parse::<i64>().ok());
        let ms = read(LOCAL_RETENTION_MS).or(default_ms);
        let bytes = read(LOCAL_RETENTION_BYTES).or(default_bytes);
        if ms.is_none() && bytes.is_none() {
            return None;
        }
        if ms == Some(0) || bytes == Some(0) {
            return None;
        }
        Some(Window {
            max_age: ms.filter(|v| *v > 0).map(|v| Duration::from_millis(v as u64)),
            max_bytes: bytes.filter(|v| *v > 0).map(|v| v as u64),
        })
    }
}

/// Every topic's window, as last read from the topics' configs.
pub struct LocalWindows {
    default_ms: Option<i64>,
    default_bytes: Option<i64>,
    topics: RwLock<HashMap<String, Option<Window>>>,
}

impl LocalWindows {
    pub fn new(default_ms: Option<i64>, default_bytes: Option<i64>) -> Self {
        Self { default_ms, default_bytes, topics: RwLock::new(HashMap::new()) }
    }

    /// From `CHRONIK_LOCAL_RETENTION_MS` and `CHRONIK_LOCAL_RETENTION_BYTES`.
    pub fn from_env() -> Self {
        let read = |name: &str| {
            std::env::var(name).ok().and_then(|v| match v.trim().parse::<i64>() {
                Ok(n) => Some(n),
                Err(_) => {
                    warn!("{}={:?} is not a number; ignored", name, v);
                    None
                }
            })
        };
        Self::new(read("CHRONIK_LOCAL_RETENTION_MS"), read("CHRONIK_LOCAL_RETENTION_BYTES"))
    }

    /// Replace what is known of the topics: name → its configs.
    pub fn set_topics<'a>(&self, topics: impl IntoIterator<Item = (&'a str, &'a HashMap<String, String>)>) {
        let map = topics
            .into_iter()
            .map(|(name, config)| (name.to_string(), Window::resolve(config, self.default_ms, self.default_bytes)))
            .collect();
        *self.topics.write().unwrap() = map;
    }

    /// `topic`'s window; a topic not seen yet has the node's default.
    pub fn window(&self, topic: &str) -> Option<Window> {
        if let Some(w) = self.topics.read().unwrap().get(topic) {
            return *w;
        }
        Window::resolve(&HashMap::new(), self.default_ms, self.default_bytes)
    }

    /// Whether the file at `key` is kept locally when it is written.
    pub fn keeps(&self, key: &str) -> bool {
        partition_of(key).is_some_and(|(topic, _)| self.window(topic).is_some())
    }
}

/// The topic and partition of an archived file's key: raw segments
/// (`segments/<topic>/<partition>/...`), search archives
/// (`tantivy_indexes/<topic>/partition-<n>/...`, the archive and its side files) and
/// Parquet files (`<columnar prefix>/<topic>/partition=<n>/...`). Other keys
/// (disaster-recovery images, transaction state) are never kept locally.
pub fn partition_of(key: &str) -> Option<(&str, i32)> {
    let mut parts = key.split('/');
    let kind = parts.next()?;
    let topic = parts.next().filter(|t| !t.is_empty())?;
    let p = parts.next()?;
    parts.next()?; // a file below the partition, not the directory
    let partition = match kind {
        "segments" => p.parse().ok()?,
        "dr" | "txn-index" => return None,
        _ => p.strip_prefix("partition-").or_else(|| p.strip_prefix("partition="))?.parse().ok()?,
    };
    Some((topic, partition))
}

/// What a trim pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Trimmed {
    pub kept_files: u64,
    pub kept_bytes: u64,
    pub removed_files: u64,
    pub removed_bytes: u64,
}

/// A remote store with a local window in front of it; see the module docs.
pub struct LocalWindowStore {
    remote: Arc<dyn ObjectStore>,
    local: LocalBackend,
    root: PathBuf,
    windows: Arc<LocalWindows>,
}

impl LocalWindowStore {
    pub async fn new(remote: Arc<dyn ObjectStore>, root: PathBuf, windows: Arc<LocalWindows>) -> ObjectStoreResult<Self> {
        let local = LocalBackend::new(ObjectStoreConfig::local(root.to_string_lossy().into_owned())).await?;
        Ok(Self { remote, local, root, windows })
    }

    pub fn windows(&self) -> &Arc<LocalWindows> {
        &self.windows
    }

    /// The local copy of `key`, if there is one.
    fn copy_of(&self, key: &str) -> Option<PathBuf> {
        if partition_of(key).is_none() {
            return None;
        }
        let path = self.root.join(key);
        path.is_file().then_some(path)
    }

    async fn drop_local(&self, key: &str) {
        if let Some(path) = self.copy_of(key) {
            if let Err(e) = tokio::fs::remove_file(&path).await {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!("Local window: could not remove {}: {}", path.display(), e);
                }
            }
        }
    }

    /// Remove the local copies outside their topic's window: per partition,
    /// newest first, a copy stays while it is younger than the window's age
    /// and the copies kept so far, itself included, fit in its bytes.
    /// Interrupted writes (`.partial` files) go too.
    pub async fn trim(&self) -> Trimmed {
        let root = self.root.clone();
        let files = tokio::task::spawn_blocking(move || walk(&root)).await.unwrap_or_default();
        let now = SystemTime::now();
        let mut by_partition: HashMap<(String, i32), Vec<(PathBuf, u64, SystemTime)>> = HashMap::new();
        let mut doomed: Vec<(PathBuf, u64)> = Vec::new();
        for (path, size, mtime) in files {
            let key = path.strip_prefix(&self.root).ok().map(|k| k.to_string_lossy().into_owned());
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            match key.as_deref().and_then(partition_of) {
                Some((topic, partition)) if !name.ends_with(".partial") => {
                    by_partition.entry((topic.to_string(), partition)).or_default().push((path, size, mtime));
                }
                _ => doomed.push((path, size)),
            }
        }
        let mut done = Trimmed::default();
        for ((topic, _), mut files) in by_partition {
            let window = self.windows.window(&topic);
            files.sort_by(|a, b| b.2.cmp(&a.2));
            let mut bytes = 0u64;
            for (path, size, mtime) in files {
                let keep = window.is_some_and(|w| {
                    let age = now.duration_since(mtime).unwrap_or_default();
                    w.max_age.is_none_or(|max| age <= max) && w.max_bytes.is_none_or(|max| bytes + size <= max)
                });
                if keep {
                    bytes += size;
                    done.kept_files += 1;
                    done.kept_bytes += size;
                } else {
                    doomed.push((path, size));
                }
            }
        }
        for (path, size) in doomed {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {
                    done.removed_files += 1;
                    done.removed_bytes += size;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!("Local window: could not remove {}: {}", path.display(), e),
            }
        }
        if done.removed_files > 0 {
            info!(
                "Local window: removed {} local copies ({} bytes); {} kept ({} bytes)",
                done.removed_files, done.removed_bytes, done.kept_files, done.kept_bytes
            );
        }
        done
    }
}

/// Every file under `root`: path, size, modification time.
fn walk(root: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let mut out = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if meta.is_file() {
                out.push((entry.path(), meta.len(), meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
            }
        }
    }
    out
}

#[async_trait]
impl ObjectStore for LocalWindowStore {
    fn local_path(&self, key: &str) -> Option<PathBuf> {
        self.copy_of(key)
    }

    fn keeps_locally(&self, key: &str) -> bool {
        self.windows.keeps(key)
    }

    async fn put_with_options(&self, key: &str, data: Bytes, options: PutOptions) -> ObjectStoreResult<()> {
        self.remote.put_with_options(key, data.clone(), options).await?;
        if self.windows.keeps(key) {
            if let Err(e) = self.local.put(key, data).await {
                warn!("Local window: no local copy of {}: {}", key, e);
            }
        }
        Ok(())
    }

    async fn put_file(&self, key: &str, path: &Path) -> ObjectStoreResult<()> {
        // The bucket first: the file stays where it is if that fails, so the
        // caller can try again.
        self.remote.put_file(key, path).await?;
        if self.windows.keeps(key) {
            if let Err(e) = self.local.put_file(key, path).await {
                warn!("Local window: no local copy of {}: {}", key, e);
            }
        }
        Ok(())
    }

    async fn get_with_options(&self, key: &str, options: GetOptions) -> ObjectStoreResult<Bytes> {
        if self.copy_of(key).is_some() {
            match self.local.get_with_options(key, options.clone()).await {
                Ok(b) => return Ok(b),
                Err(e) => debug!("Local window: {} unreadable locally, reading the bucket: {}", key, e),
            }
        }
        self.remote.get_with_options(key, options).await
    }

    async fn get_range(&self, key: &str, offset: u64, length: u64) -> ObjectStoreResult<Bytes> {
        if self.copy_of(key).is_some() {
            match self.local.get_range(key, offset, length).await {
                Ok(b) => return Ok(b),
                Err(e) => debug!("Local window: {} unreadable locally, reading the bucket: {}", key, e),
            }
        }
        self.remote.get_range(key, offset, length).await
    }

    async fn get_suffix(&self, key: &str, length: u64) -> ObjectStoreResult<(Bytes, u64)> {
        if self.copy_of(key).is_some() {
            match self.local.get_suffix(key, length).await {
                Ok(b) => return Ok(b),
                Err(e) => debug!("Local window: {} unreadable locally, reading the bucket: {}", key, e),
            }
        }
        self.remote.get_suffix(key, length).await
    }

    async fn delete(&self, key: &str) -> ObjectStoreResult<()> {
        let result = self.remote.delete(key).await;
        if result.is_ok() || matches!(result, Err(ObjectStoreError::NotFound { .. })) {
            self.drop_local(key).await;
        }
        result
    }

    async fn delete_batch(&self, keys: &[String]) -> ObjectStoreResult<Vec<ObjectStoreResult<()>>> {
        let results = self.remote.delete_batch(keys).await?;
        for (key, r) in keys.iter().zip(&results) {
            if r.is_ok() || matches!(r, Err(ObjectStoreError::NotFound { .. })) {
                self.drop_local(key).await;
            }
        }
        Ok(results)
    }

    async fn list_with_options(&self, prefix: &str, options: ListOptions) -> ObjectStoreResult<Vec<ObjectMetadata>> {
        self.remote.list_with_options(prefix, options).await
    }

    async fn exists(&self, key: &str) -> ObjectStoreResult<bool> {
        if self.copy_of(key).is_some() {
            return Ok(true);
        }
        self.remote.exists(key).await
    }

    async fn head(&self, key: &str) -> ObjectStoreResult<ObjectMetadata> {
        if self.copy_of(key).is_some() {
            if let Ok(m) = self.local.head(key).await {
                return Ok(m);
            }
        }
        self.remote.head(key).await
    }

    async fn copy(&self, from_key: &str, to_key: &str) -> ObjectStoreResult<()> {
        self.remote.copy(from_key, to_key).await?;
        if self.copy_of(from_key).is_some() && self.windows.keeps(to_key) {
            if let Err(e) = self.local.copy(from_key, to_key).await {
                warn!("Local window: no local copy of {}: {}", to_key, e);
            }
        }
        Ok(())
    }

    async fn start_multipart_upload(&self, key: &str) -> ObjectStoreResult<MultipartUpload> {
        self.remote.start_multipart_upload(key).await
    }

    async fn upload_part(&self, upload: &MultipartUpload, part_number: u32, data: Bytes) -> ObjectStoreResult<MultipartUploadPart> {
        self.remote.upload_part(upload, part_number, data).await
    }

    async fn complete_multipart_upload(&self, upload: &MultipartUpload, parts: Vec<MultipartUploadPart>) -> ObjectStoreResult<()> {
        self.remote.complete_multipart_upload(upload, parts).await
    }

    async fn abort_multipart_upload(&self, upload: &MultipartUpload) -> ObjectStoreResult<()> {
        self.remote.abort_multipart_upload(upload).await
    }

    async fn presign_get(&self, key: &str, expires_in: Duration) -> ObjectStoreResult<String> {
        self.remote.presign_get(key, expires_in).await
    }

    async fn presign_put(&self, key: &str, expires_in: Duration) -> ObjectStoreResult<String> {
        self.remote.presign_put(key, expires_in).await
    }

    async fn stream_to_writer(&self, key: &str, writer: Pin<Box<dyn AsyncWrite + Send>>) -> ObjectStoreResult<u64> {
        if self.copy_of(key).is_some() {
            return self.local.stream_to_writer(key, writer).await;
        }
        self.remote.stream_to_writer(key, writer).await
    }

    async fn stream_from_reader(
        &self,
        key: &str,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
    ) -> ObjectStoreResult<()> {
        self.remote.stream_from_reader(key, reader, content_length).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn a_window_comes_from_the_topic_then_the_node() {
        let none = cfg(&[]);
        assert_eq!(Window::resolve(&none, None, None), None, "nothing set: no local copies");
        let w = Window::resolve(&cfg(&[(LOCAL_RETENTION_MS, "3600000")]), None, None).unwrap();
        assert_eq!(w, Window { max_age: Some(Duration::from_secs(3600)), max_bytes: None });
        let w = Window::resolve(&cfg(&[(LOCAL_RETENTION_BYTES, "1000")]), Some(60_000), None).unwrap();
        assert_eq!(w, Window { max_age: Some(Duration::from_secs(60)), max_bytes: Some(1000) });
        let w = Window::resolve(&none, Some(-1), None).unwrap();
        assert_eq!(w, Window { max_age: None, max_bytes: None }, "-1: everything stays local");
        assert_eq!(Window::resolve(&cfg(&[(LOCAL_RETENTION_MS, "0")]), Some(60_000), None), None, "0 turns it off");
        assert_eq!(Window::resolve(&none, Some(60_000), Some(0)), None);
    }

    #[test]
    fn only_archived_files_of_a_partition_are_kept() {
        assert_eq!(partition_of("segments/orders/3/segment-0-99.segment"), Some(("orders", 3)));
        assert_eq!(partition_of("idx/orders/partition-2/segment-0-99.tar"), Some(("orders", 2)));
        assert_eq!(partition_of("idx/orders/partition-2/segment-0-99.tar.terms"), Some(("orders", 2)));
        assert_eq!(partition_of("segments/orders/3"), None);
        assert_eq!(partition_of("dr/catalog/node-1.img"), None);
        assert_eq!(partition_of("txn-index/orders/3.json"), None);
        assert_eq!(partition_of("tantivy_indexes/orders/partition-0/segment-0-99.tar"), Some(("orders", 0)));
        assert_eq!(partition_of("columnar/orders/partition=1/hour=0000491000/00000000000000000000-00000000000000000099.parquet"), Some(("orders", 1)));
        assert_eq!(partition_of("columnar/orders/partition=1"), None);
    }

    async fn stores(windows: LocalWindows) -> (tempfile::TempDir, Arc<dyn ObjectStore>, LocalWindowStore) {
        let dir = tempfile::tempdir().unwrap();
        let remote: Arc<dyn ObjectStore> = Arc::new(
            LocalBackend::new(ObjectStoreConfig::local(dir.path().join("bucket").to_string_lossy().into_owned()))
                .await
                .unwrap(),
        );
        let store = LocalWindowStore::new(remote.clone(), dir.path().join("window"), Arc::new(windows)).await.unwrap();
        (dir, remote, store)
    }

    #[tokio::test]
    async fn a_file_with_a_window_is_in_the_bucket_and_on_disk_and_read_from_disk() {
        let windows = LocalWindows::new(None, None);
        windows.set_topics([("near", &cfg(&[(LOCAL_RETENTION_MS, "-1")])), ("far", &cfg(&[]))]);
        let (_d, remote, store) = stores(windows).await;
        let near = "segments/near/0/segment-0-9.segment";
        let far = "segments/far/0/segment-0-9.segment";
        store.put(near, Bytes::from_static(b"near records")).await.unwrap();
        store.put(far, Bytes::from_static(b"far records")).await.unwrap();
        assert!(remote.exists(near).await.unwrap() && remote.exists(far).await.unwrap(), "both in the bucket");
        assert!(store.local_path(near).is_some(), "the topic with a window has a local copy");
        assert!(store.local_path(far).is_none(), "the other has none");

        // The local copy answers: the bucket's is gone and it still reads.
        remote.delete(near).await.unwrap();
        assert_eq!(store.get(near).await.unwrap(), Bytes::from_static(b"near records"));
        assert_eq!(store.get_range(near, 5, 7).await.unwrap(), Bytes::from_static(b"records"));
        assert_eq!(store.get(far).await.unwrap(), Bytes::from_static(b"far records"));

        // A delete removes both.
        store.put(near, Bytes::from_static(b"near records")).await.unwrap();
        store.delete(near).await.unwrap();
        assert!(store.local_path(near).is_none() && !remote.exists(near).await.unwrap());
    }

    #[tokio::test]
    async fn a_failed_upload_keeps_no_local_copy_and_leaves_the_file() {
        struct Refusing;
        #[async_trait]
        impl ObjectStore for Refusing {
            async fn put_with_options(&self, _: &str, _: Bytes, _: PutOptions) -> ObjectStoreResult<()> {
                Err(ObjectStoreError::NetworkError { message: "down".into() })
            }
            async fn put_file(&self, _: &str, _: &Path) -> ObjectStoreResult<()> {
                Err(ObjectStoreError::NetworkError { message: "down".into() })
            }
            async fn get_with_options(&self, _: &str, _: GetOptions) -> ObjectStoreResult<Bytes> { unimplemented!() }
            async fn delete(&self, _: &str) -> ObjectStoreResult<()> { unimplemented!() }
            async fn delete_batch(&self, _: &[String]) -> ObjectStoreResult<Vec<ObjectStoreResult<()>>> { unimplemented!() }
            async fn list_with_options(&self, _: &str, _: ListOptions) -> ObjectStoreResult<Vec<ObjectMetadata>> { unimplemented!() }
            async fn exists(&self, _: &str) -> ObjectStoreResult<bool> { unimplemented!() }
            async fn head(&self, _: &str) -> ObjectStoreResult<ObjectMetadata> { unimplemented!() }
            async fn copy(&self, _: &str, _: &str) -> ObjectStoreResult<()> { unimplemented!() }
            async fn start_multipart_upload(&self, _: &str) -> ObjectStoreResult<MultipartUpload> { unimplemented!() }
            async fn upload_part(&self, _: &MultipartUpload, _: u32, _: Bytes) -> ObjectStoreResult<MultipartUploadPart> { unimplemented!() }
            async fn complete_multipart_upload(&self, _: &MultipartUpload, _: Vec<MultipartUploadPart>) -> ObjectStoreResult<()> { unimplemented!() }
            async fn abort_multipart_upload(&self, _: &MultipartUpload) -> ObjectStoreResult<()> { unimplemented!() }
            async fn presign_get(&self, _: &str, _: Duration) -> ObjectStoreResult<String> { unimplemented!() }
            async fn presign_put(&self, _: &str, _: Duration) -> ObjectStoreResult<String> { unimplemented!() }
            async fn stream_to_writer(&self, _: &str, _: Pin<Box<dyn AsyncWrite + Send>>) -> ObjectStoreResult<u64> { unimplemented!() }
            async fn stream_from_reader(&self, _: &str, _: Pin<Box<dyn AsyncRead + Send>>, _: Option<u64>) -> ObjectStoreResult<()> { unimplemented!() }
        }
        let dir = tempfile::tempdir().unwrap();
        let windows = Arc::new(LocalWindows::new(Some(-1), None));
        let store = LocalWindowStore::new(Arc::new(Refusing), dir.path().join("window"), windows).await.unwrap();
        let src = dir.path().join("built.tar");
        std::fs::write(&src, b"archive").unwrap();
        let key = "idx/t/partition-0/segment-0-9.tar";
        assert!(store.put_file(key, &src).await.is_err());
        assert!(store.local_path(key).is_none(), "nothing local the bucket does not hold");
        assert!(src.is_file(), "the file is still there to try again");
    }

    #[tokio::test]
    async fn a_trim_keeps_the_newest_copies_within_the_window() {
        let windows = LocalWindows::new(None, None);
        windows.set_topics([
            ("sized", &cfg(&[(LOCAL_RETENTION_BYTES, "250")])),
            ("timed", &cfg(&[(LOCAL_RETENTION_MS, "3600000")])),
            ("none", &cfg(&[(LOCAL_RETENTION_MS, "-1")])),
        ]);
        let (dir, remote, store) = stores(windows).await;
        let set_age = |key: &str, secs: u64| {
            let f = std::fs::File::options().write(true).open(dir.path().join("window").join(key)).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(secs)).unwrap();
        };
        for (i, age) in [(0, 300), (1, 200), (2, 100)] {
            let k = format!("segments/sized/0/segment-{i}.segment");
            store.put(&k, Bytes::from(vec![0u8; 100])).await.unwrap();
            set_age(&k, age);
            let k = format!("segments/timed/0/segment-{i}.segment");
            store.put(&k, Bytes::from(vec![0u8; 100])).await.unwrap();
            set_age(&k, [7200, 3000, 10][i]);
        }
        store.put("segments/none/0/segment-0.segment", Bytes::from(vec![0u8; 100])).await.unwrap();
        // The topic's window removed since: its copies go on the next trim.
        store.windows().set_topics([
            ("sized", &cfg(&[(LOCAL_RETENTION_BYTES, "250")])),
            ("timed", &cfg(&[(LOCAL_RETENTION_MS, "3600000")])),
            ("none", &cfg(&[])),
        ]);
        let t = store.trim().await;
        let local = |k: &str| store.local_path(k).is_some();
        assert!(!local("segments/sized/0/segment-0.segment"), "the oldest does not fit in 250 bytes");
        assert!(local("segments/sized/0/segment-1.segment") && local("segments/sized/0/segment-2.segment"));
        assert!(!local("segments/timed/0/segment-0.segment"), "two hours old, the window is one");
        assert!(local("segments/timed/0/segment-1.segment") && local("segments/timed/0/segment-2.segment"));
        assert!(!local("segments/none/0/segment-0.segment"));
        assert_eq!((t.kept_files, t.removed_files), (4, 3));
        for i in 0..3 {
            assert!(remote.exists(&format!("segments/sized/0/segment-{i}.segment")).await.unwrap(), "the bucket keeps every file");
        }
    }
}
