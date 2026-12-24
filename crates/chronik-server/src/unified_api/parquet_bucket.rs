//! `/_sql` over Parquet that is only in the object store.
//!
//! With `CHRONIK_COLUMNAR_USE_OBJECT_STORE` a Parquet segment is registered
//! under its key in the store. DataFusion reads such a file through its own
//! object-store trait, so [`BucketReader`] presents the store this node
//! archives to (any backend, with its prefix, credentials and retries) as a
//! read-only one, registered under [`URL_PREFIX`]. Only ranges are fetched:
//! footers, and the column chunks a query needs.
//!
//! A registered Parquet object does not change, so two things are answered
//! from memory (#268):
//! - its size. DataFusion asks for each file of a table on every statement
//!   (a HEAD each, about 1 ms: 73 files cost 75 ms before any data was
//!   read); the metadata store holds the size it was written with
//!   ([`note_topic`], told by the table's file listing).
//! - the ranges read ([`ReadCache`], `CHRONIK_SQL_REMOTE_CACHE_BYTES`): a
//!   repeated statement reads the same column chunks.
//!
//! Footers are kept by DataFusion's own file metadata cache, which checks an
//! entry against the object's size and time: both come from the registry
//! here, so they are the same on every statement.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use chronik_columnar::datafusion::execution::object_store::ObjectStoreUrl;
use chronik_columnar::datafusion::object_store::{
    self as df_store, path::Path, CopyOptions, GetOptions, GetResult, GetResultPayload, ListResult,
    MultipartUpload, ObjectMeta, ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use chronik_monitoring::MetricsRecorder;
use chronik_storage::object_store::{ObjectMetadata, ObjectStoreError, ObjectStoreTrait};
use chronik_storage::WalIndexer;
use futures::stream::{BoxStream, StreamExt};

/// Where the node's store is registered in the query engine.
const URL_PREFIX: &str = "chronik-store://node/";

/// How long an object no listing of its topic names any more stays known: a
/// query that listed it a moment ago may still be about to read it.
const FORGET_AFTER: Duration = Duration::from_secs(60);

/// Memory for ranges read from the store, when `CHRONIK_SQL_REMOTE_CACHE_BYTES`
/// is not set.
const DEFAULT_READ_CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// Let `engine` read the Parquet segments registered by their store key.
pub fn attach(engine: &chronik_columnar::ColumnarQueryEngine, indexer: &WalIndexer) {
    let url = ObjectStoreUrl::parse(URL_PREFIX).expect("a constant URL");
    engine.register_object_store(&url, Arc::new(BucketReader(indexer.object_store())));
}

/// Whether `readable` (from [`readable`]) is read from the store.
pub fn in_store(readable: &str) -> bool {
    readable.starts_with(URL_PREFIX)
}

/// What the metadata store says of a Parquet object: its size and when it
/// was registered (seconds). An object written again under its key is
/// registered again, with its new size and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Known {
    size: u64,
    registered_at: i64,
}

#[derive(Default)]
struct KnownObjects {
    objects: HashMap<String, (Known, Instant)>,
    by_topic: HashMap<String, HashSet<String>>,
}

/// One node reads one store: the objects its registry names, by key.
static KNOWN: LazyLock<Mutex<KnownObjects>> = LazyLock::new(Default::default);

/// The Parquet objects of `topic` a listing just named, each with the size
/// and registration time of its metadata entry. Objects of the topic no
/// listing named for [`FORGET_AFTER`] are forgotten.
pub fn note_topic(topic: &str, objects: impl IntoIterator<Item = (String, u64, i64)>) {
    note_topic_at(topic, objects, Instant::now());
}

fn note_topic_at(topic: &str, objects: impl IntoIterator<Item = (String, u64, i64)>, now: Instant) {
    let mut known = KNOWN.lock().unwrap();
    let KnownObjects { objects: by_key, by_topic } = &mut *known;
    let keys = by_topic.entry(topic.to_string()).or_default();
    for (key, size, registered_at) in objects {
        if size == 0 {
            continue; // an entry without a size: the store is asked
        }
        by_key.insert(key.clone(), (Known { size, registered_at }, now));
        keys.insert(key);
    }
    keys.retain(|key| match by_key.get(key) {
        Some((_, noted)) if now.duration_since(*noted) < FORGET_AFTER => true,
        _ => {
            by_key.remove(key);
            false
        }
    });
    if keys.is_empty() {
        by_topic.remove(topic);
    }
}

fn known(key: &str) -> Option<Known> {
    KNOWN.lock().unwrap().objects.get(key).map(|(known, _)| *known)
}

/// Ranges read from the store, least recently used dropped first.
struct ReadCache {
    budget: u64,
    state: Mutex<ReadCacheState>,
}

/// An object as registered (or unknown: zeroes) and a range of it.
type RangeKey = (Arc<str>, u64, i64, u64, u64);

#[derive(Default)]
struct ReadCacheState {
    entries: HashMap<RangeKey, (Bytes, u64)>,
    order: BTreeMap<u64, RangeKey>,
    bytes: u64,
    clock: u64,
}

impl ReadCache {
    fn new(budget: u64) -> Self {
        Self { budget, state: Mutex::default() }
    }

    fn shared() -> &'static ReadCache {
        static CACHE: LazyLock<ReadCache> = LazyLock::new(|| {
            ReadCache::new(chronik_common::env::bytes("CHRONIK_SQL_REMOTE_CACHE_BYTES").unwrap_or(DEFAULT_READ_CACHE_BYTES))
        });
        &CACHE
    }

    fn key(key: &str, range: &Range<u64>) -> RangeKey {
        let object = known(key).unwrap_or(Known { size: 0, registered_at: 0 });
        (Arc::from(key), object.size, object.registered_at, range.start, range.end)
    }

    fn get(&self, key: &RangeKey) -> Option<Bytes> {
        if self.budget == 0 {
            return None;
        }
        let mut s = self.state.lock().unwrap();
        s.clock += 1;
        let now = s.clock;
        let (data, tick) = s.entries.get_mut(key)?;
        let (data, old) = (data.clone(), std::mem::replace(tick, now));
        s.order.remove(&old);
        s.order.insert(now, key.clone());
        Some(data)
    }

    /// Keeps a copy of `data`: what the store returned may be a slice of a
    /// larger read, which a kept slice would hold in memory whole.
    fn put(&self, key: RangeKey, data: &Bytes) {
        let bytes = data.len() as u64;
        if bytes == 0 || bytes > self.budget / 4 {
            return; // one read may not take over the cache
        }
        let mut s = self.state.lock().unwrap();
        s.clock += 1;
        let now = s.clock;
        if let Some((old, tick)) = s.entries.remove(&key) {
            s.order.remove(&tick);
            s.bytes -= old.len() as u64;
        }
        while s.bytes + bytes > self.budget {
            let Some((_, oldest)) = s.order.pop_first() else { break };
            if let Some((gone, _)) = s.entries.remove(&oldest) {
                s.bytes -= gone.len() as u64;
            }
        }
        s.order.insert(now, key.clone());
        s.entries.insert(key, (Bytes::copy_from_slice(data), now));
        s.bytes += bytes;
        MetricsRecorder::set_sql_remote_cache_bytes(s.bytes);
    }
}

/// Where to read a Parquet segment registered as `registered`: the file
/// itself, its local copy, or the store. `None`: a local file that is gone (a
/// stale entry of a previous run).
pub fn readable(indexer: Option<&WalIndexer>, registered: &str) -> Option<String> {
    if registered.contains("://") || std::path::Path::new(registered).exists() {
        return Some(registered.to_string());
    }
    let indexer = indexer?;
    if !indexer.is_parquet_store_key(registered) {
        return None;
    }
    let local = indexer
        .local_parquet_twin(registered)
        .into_iter()
        .chain(indexer.object_store().local_path(registered).map(|p| p.to_string_lossy().into_owned()))
        .find(|p| std::path::Path::new(p).exists());
    Some(local.unwrap_or_else(|| format!("{URL_PREFIX}{registered}")))
}

struct BucketReader(Arc<dyn ObjectStoreTrait>);

impl std::fmt::Debug for BucketReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BucketReader")
    }
}

impl std::fmt::Display for BucketReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BucketReader")
    }
}

fn error(e: ObjectStoreError) -> df_store::Error {
    match e {
        ObjectStoreError::NotFound { key } => df_store::Error::NotFound { path: key.clone(), source: key.into() },
        e => df_store::Error::Generic { store: "chronik", source: Box::new(e) },
    }
}

fn read_only(operation: &str) -> df_store::Error {
    df_store::Error::NotImplemented { operation: operation.into(), implementer: "BucketReader".into() }
}

fn meta(location: Path, m: &ObjectMetadata) -> ObjectMeta {
    ObjectMeta {
        location,
        last_modified: chrono::DateTime::from_timestamp_millis(m.last_modified as i64).unwrap_or_default(),
        size: m.size,
        e_tag: m.etag.clone(),
        version: None,
    }
}

impl BucketReader {
    /// One ranged GET.
    async fn fetch(&self, key: &str, range: Range<u64>) -> df_store::Result<Bytes> {
        let data = self.0.get_range(key, range.start, range.end - range.start).await.map_err(error)?;
        MetricsRecorder::record_sql_remote_read(data.len() as u64);
        Ok(data)
    }

    /// One range, from the read cache when it holds it.
    async fn read(&self, key: &str, range: Range<u64>) -> df_store::Result<Bytes> {
        let cache = ReadCache::shared();
        let cache_key = ReadCache::key(key, &range);
        if let Some(data) = cache.get(&cache_key) {
            MetricsRecorder::record_sql_remote_cache_hits(1);
            return Ok(data);
        }
        let data = self.fetch(key, range).await?;
        cache.put(cache_key, &data);
        Ok(data)
    }
}

#[async_trait::async_trait]
impl ObjectStore for BucketReader {
    async fn get_opts(&self, location: &Path, options: GetOptions) -> df_store::Result<GetResult> {
        let key = location.as_ref();
        let meta = match known(key) {
            Some(object) => ObjectMeta {
                location: location.clone(),
                last_modified: chrono::DateTime::from_timestamp(object.registered_at, 0).unwrap_or_default(),
                size: object.size,
                e_tag: None,
                version: None,
            },
            None => {
                tracing::debug!(key, "size of an object no listing named: asking the store");
                MetricsRecorder::record_sql_remote_head();
                meta(location.clone(), &self.0.head(key).await.map_err(error)?)
            }
        };
        options.check_preconditions(&meta)?;
        let range = match &options.range {
            None => 0..meta.size,
            Some(r) => r
                .as_range(meta.size)
                .map_err(|e| df_store::Error::Generic { store: "chronik", source: Box::new(e) })?,
        };
        let data = if options.head || range.is_empty() {
            Bytes::new()
        } else {
            self.read(key, range.clone()).await?
        };
        Ok(GetResult {
            payload: GetResultPayload::Stream(futures::stream::once(async { Ok(data) }).boxed()),
            meta,
            range,
            attributes: Default::default(),
            extensions: Default::default(),
        })
    }

    /// The ranges not in the read cache, one GET per run of near ones.
    async fn get_ranges(&self, location: &Path, ranges: &[Range<u64>]) -> df_store::Result<Vec<Bytes>> {
        let key = location.as_ref();
        let cache = ReadCache::shared();
        let keys: Vec<RangeKey> = ranges.iter().map(|r| ReadCache::key(key, r)).collect();
        let mut out: Vec<Option<Bytes>> = keys.iter().map(|k| cache.get(k)).collect();
        let hits = out.iter().filter(|data| data.is_some()).count();
        if hits > 0 {
            MetricsRecorder::record_sql_remote_cache_hits(hits as u64);
        }
        let missing: Vec<usize> = (0..ranges.len()).filter(|&i| out[i].is_none()).collect();
        if !missing.is_empty() {
            let wanted: Vec<Range<u64>> = missing.iter().map(|&i| ranges[i].clone()).collect();
            let fetched = df_store::coalesce_ranges(&wanted, |r| self.fetch(key, r), df_store::OBJECT_STORE_COALESCE_DEFAULT).await?;
            for (&i, data) in missing.iter().zip(fetched) {
                cache.put(keys[i].clone(), &data);
                out[i] = Some(data);
            }
        }
        Ok(out.into_iter().map(|data| data.expect("every range was cached or fetched")).collect())
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, df_store::Result<ObjectMeta>> {
        let store = Arc::clone(&self.0);
        let prefix = prefix.map(|p| format!("{p}/")).unwrap_or_default();
        futures::stream::once(async move {
            let objects = store.list(&prefix).await.map_err(error)?;
            Ok(futures::stream::iter(objects.into_iter().map(|o| Ok(meta(Path::parse(&o.key)?, &o)))))
        })
        .flat_map(|r: df_store::Result<_>| match r {
            Ok(objects) => objects.boxed(),
            Err(e) => futures::stream::once(async { Err(e) }).boxed(),
        })
        .boxed()
    }

    async fn list_with_delimiter(&self, _: Option<&Path>) -> df_store::Result<ListResult> {
        Err(read_only("list_with_delimiter"))
    }

    async fn put_opts(&self, _: &Path, _: PutPayload, _: PutOptions) -> df_store::Result<PutResult> {
        Err(read_only("put"))
    }

    async fn put_multipart_opts(&self, _: &Path, _: PutMultipartOptions) -> df_store::Result<Box<dyn MultipartUpload>> {
        Err(read_only("put_multipart"))
    }

    fn delete_stream(&self, locations: BoxStream<'static, df_store::Result<Path>>) -> BoxStream<'static, df_store::Result<Path>> {
        locations.map(|_| Err(read_only("delete"))).boxed()
    }

    async fn copy_opts(&self, _: &Path, _: &Path, _: CopyOptions) -> df_store::Result<()> {
        Err(read_only("copy"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listing makes its objects known by the size and time registered;
    /// one written again is known by its new entry; one no listing names any
    /// more is forgotten after a while, not at once.
    #[test]
    fn objects_are_known_by_what_the_registry_says_of_them() {
        let t0 = Instant::now();
        let a = ("t-known/a.parquet".to_string(), 100, 7);
        let b = ("t-known/b.parquet".to_string(), 200, 8);
        note_topic_at("t-known", [a.clone(), b.clone(), ("t-known/sizeless.parquet".to_string(), 0, 9)], t0);
        assert_eq!(known("t-known/a.parquet"), Some(Known { size: 100, registered_at: 7 }));
        assert_eq!(known("t-known/b.parquet"), Some(Known { size: 200, registered_at: 8 }));
        assert_eq!(known("t-known/sizeless.parquet"), None);
        assert_eq!(known("t-known/other.parquet"), None);

        // Written again: its new size and time.
        note_topic_at("t-known", [("t-known/a.parquet".to_string(), 150, 20), b.clone()], t0 + Duration::from_secs(1));
        assert_eq!(known("t-known/a.parquet"), Some(Known { size: 150, registered_at: 20 }));

        // A narrower listing (another query's scope) forgets nothing yet.
        note_topic_at("t-known", [b.clone()], t0 + Duration::from_secs(2));
        assert!(known("t-known/a.parquet").is_some());
        // Merged away for good: forgotten once no listing named it for a while.
        note_topic_at("t-known", [b.clone()], t0 + Duration::from_secs(2) + FORGET_AFTER);
        assert_eq!(known("t-known/a.parquet"), None);
        assert!(known("t-known/b.parquet").is_some());
        // Another topic's listing leaves this one's alone.
        note_topic_at("t-known-2", [], t0 + Duration::from_secs(3) + 3 * FORGET_AFTER);
        assert!(known("t-known/b.parquet").is_some());
    }

    #[test]
    fn the_read_cache_keeps_its_budget_and_the_ranges_used_last() {
        let cache = ReadCache::new(1000);
        let key = |i: u64| -> RangeKey { (Arc::from("k"), 5000, 1, i * 100, i * 100 + 200) };
        for i in 0..5 {
            cache.put(key(i), &Bytes::from(vec![i as u8; 200]));
        }
        assert_eq!(cache.state.lock().unwrap().bytes, 1000);
        assert!(cache.get(&key(0)).is_some()); // used: now the newest
        cache.put(key(5), &Bytes::from(vec![5; 200]));
        assert!(cache.get(&key(1)).is_none(), "the least recently used range goes first");
        assert_eq!(cache.get(&key(0)).unwrap().as_ref(), &[0u8; 200][..]);
        assert_eq!(cache.state.lock().unwrap().bytes, 1000);

        // A read larger than a quarter of the budget is not kept; nothing is with no budget.
        cache.put(key(9), &Bytes::from(vec![9; 300]));
        assert!(cache.get(&key(9)).is_none());
        let off = ReadCache::new(0);
        off.put(key(0), &Bytes::from(vec![0; 10]));
        assert!(off.get(&key(0)).is_none());

        // The same range of the object as registered again is another entry.
        let rewritten: RangeKey = (Arc::from("k"), 5100, 2, 0, 200);
        assert!(cache.get(&rewritten).is_none());
    }
}
