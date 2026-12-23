//! `/_sql` over Parquet that is only in the object store.
//!
//! With `CHRONIK_COLUMNAR_USE_OBJECT_STORE` a Parquet segment is registered
//! under its key in the store. DataFusion reads such a file through its own
//! object-store trait, so [`BucketReader`] presents the store this node
//! archives to (any backend, with its prefix, credentials and retries) as a
//! read-only one, registered under [`URL_PREFIX`]. Only ranges are fetched:
//! footers, and the column chunks a query needs.

use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use chronik_columnar::datafusion::execution::object_store::ObjectStoreUrl;
use chronik_columnar::datafusion::object_store::{
    self as df_store, path::Path, CopyOptions, GetOptions, GetResult, GetResultPayload, ListResult,
    MultipartUpload, ObjectMeta, ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use chronik_storage::object_store::{ObjectMetadata, ObjectStoreError, ObjectStoreTrait};
use chronik_storage::WalIndexer;
use futures::stream::{BoxStream, StreamExt};

/// Where the node's store is registered in the query engine.
const URL_PREFIX: &str = "chronik-store://node/";

/// Let `engine` read the Parquet segments registered by their store key.
pub fn attach(engine: &chronik_columnar::ColumnarQueryEngine, indexer: &WalIndexer) {
    let url = ObjectStoreUrl::parse(URL_PREFIX).expect("a constant URL");
    engine.register_object_store(&url, Arc::new(BucketReader(indexer.object_store())));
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

#[async_trait::async_trait]
impl ObjectStore for BucketReader {
    async fn get_opts(&self, location: &Path, options: GetOptions) -> df_store::Result<GetResult> {
        let key = location.as_ref();
        let meta = meta(location.clone(), &self.0.head(key).await.map_err(error)?);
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
            self.0.get_range(key, range.start, range.end - range.start).await.map_err(error)?
        };
        Ok(GetResult {
            payload: GetResultPayload::Stream(futures::stream::once(async { Ok(data) }).boxed()),
            meta,
            range,
            attributes: Default::default(),
            extensions: Default::default(),
        })
    }

    /// One GET per run of near ranges, without the HEAD `get_opts` needs.
    async fn get_ranges(&self, location: &Path, ranges: &[Range<u64>]) -> df_store::Result<Vec<Bytes>> {
        df_store::coalesce_ranges(
            ranges,
            |r| async move { self.0.get_range(location.as_ref(), r.start, r.end - r.start).await.map_err(error) },
            df_store::OBJECT_STORE_COALESCE_DEFAULT,
        )
        .await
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
