//! The search archive catalogue, from the archives themselves.
//!
//! The catalogue (`segment_index.json`) is on the node's disk only. After a
//! disaster-recovery restore the archives are still in the object store and
//! nothing referred to them, so searches found none of the restored records
//! (#231). Each archive says what it holds (its metadata file, read with its
//! tail), so the catalogue is rebuilt from a listing: nothing has to be
//! uploaded for it, and archives made after the last image are found too.

use std::sync::Arc;

use chronik_common::{Error, Result};
use futures::StreamExt;
use tracing::{info, warn};

use crate::object_store::ObjectStore;
use crate::remote_archive::RangeCache;
use crate::segment_index::{SegmentIndex, SegmentMetadata};

/// Archives read at once.
const CONCURRENCY: usize = 16;

/// Register in `index` every archive of `topics` found under `base` in
/// `store`. Returns how many.
///
/// Archives may overlap (a merge's sources, before they are deleted): the
/// widest wins and those overlapping it are left out, or their records would
/// be counted twice.
pub async fn rebuild(store: &Arc<dyn ObjectStore>, index: &SegmentIndex, base: &str, topics: &[String]) -> Result<usize> {
    let mut found: Vec<(String, i32, String, u64, u64)> = Vec::new();
    for topic in topics {
        let prefix = format!("{base}/{topic}/");
        let objects = store.list(&prefix).await.map_err(|e| Error::Internal(format!("listing {prefix}: {e}")))?;
        for o in objects {
            if let Some(partition) = partition_of(&o.key) {
                found.push((topic.clone(), partition, o.key, o.size, o.last_modified));
            }
        }
    }
    let cache = Arc::new(RangeCache::new(0));
    let read: Vec<Option<SegmentMetadata>> = futures::stream::iter(found)
        .map(|(topic, partition, key, size, modified_ms)| {
            let (store, cache) = (store.clone(), cache.clone());
            async move {
                match describe(&store, cache, &key).await {
                    Ok(m) => Some(SegmentMetadata {
                        segment_id: format!("{topic}-{partition}-{}-{}", m.base_offset, m.last_offset),
                        topic,
                        partition,
                        min_offset: m.base_offset,
                        max_offset: m.last_offset,
                        record_count: m.record_count,
                        min_timestamp: m.min_timestamp,
                        max_timestamp: m.max_timestamp,
                        object_store_path: key,
                        size_bytes: size,
                        created_at: (modified_ms / 1000) as i64,
                        compression: "snappy".to_string(),
                    }),
                    Err(e) => {
                        warn!(archive = %key, "not put back in the search catalogue, it cannot be read: {}", e);
                        None
                    }
                }
            }
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    let kept = widest(read.into_iter().flatten().collect());
    let registered = kept.len();
    for m in kept {
        index.add_segment(m).await?;
    }
    if registered > 0 {
        info!(archives = registered, "search catalogue rebuilt from the object store");
    }
    Ok(registered)
}

/// The partition of an archive key, `…/partition-<n>/segment-….tar`.
fn partition_of(key: &str) -> Option<i32> {
    let (dir, file) = key.rsplit_once('/')?;
    if !file.starts_with("segment-") || !file.ends_with(".tar") {
        return None;
    }
    dir.rsplit('/').next()?.strip_prefix("partition-")?.parse().ok()
}

/// What an archive says it holds.
async fn describe(
    store: &Arc<dyn ObjectStore>,
    cache: Arc<RangeCache>,
    key: &str,
) -> Result<crate::tantivy_segment::SegmentMetadata> {
    let files = crate::remote_archive::open(store.clone(), key, cache)
        .await
        .map_err(|e| Error::Internal(e.to_string()))?;
    match files {
        // Only its metadata file, not the index.
        Some(files) => {
            let file = files
                .get("metadata.json")
                .cloned()
                .ok_or_else(|| Error::Internal("no metadata.json".into()))?;
            let bytes = tokio::task::spawn_blocking(move || file.read_bytes(0..file.len()))
                .await
                .map_err(|e| Error::Internal(e.to_string()))?
                .map_err(|e| Error::Internal(e.to_string()))?;
            serde_json::from_slice(bytes.as_slice()).map_err(|e| Error::Internal(format!("metadata.json: {e}")))
        }
        None => Ok(crate::archive_merge::open_source(store, key).await?.metadata().clone()),
    }
}

/// Per partition, the archives covering most offsets, no two overlapping.
fn widest(mut archives: Vec<SegmentMetadata>) -> Vec<SegmentMetadata> {
    archives.sort_by_key(|a| (a.min_offset - a.max_offset, a.min_offset));
    let mut kept: Vec<SegmentMetadata> = Vec::new();
    for a in archives {
        let clash = kept
            .iter()
            .any(|k| k.topic == a.topic && k.partition == a.partition && k.overlaps_offset_range(a.min_offset, a.max_offset));
        if !clash {
            kept.push(a);
        }
    }
    kept.sort_by(|a, b| (&a.topic, a.partition, a.min_offset).cmp(&(&b.topic, b.partition, b.min_offset)));
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(partition: i32, lo: i64, hi: i64) -> SegmentMetadata {
        SegmentMetadata {
            segment_id: format!("t-{partition}-{lo}-{hi}"),
            topic: "t".into(),
            partition,
            min_offset: lo,
            max_offset: hi,
            record_count: (hi - lo + 1) as usize,
            min_timestamp: 0,
            max_timestamp: 0,
            object_store_path: format!("tantivy_indexes/t/partition-{partition}/segment-{lo}-{hi}.tar"),
            size_bytes: 1,
            created_at: 0,
            compression: "snappy".into(),
        }
    }

    #[test]
    fn a_merge_wins_over_its_sources() {
        let kept = widest(vec![archive(0, 0, 9), archive(0, 10, 19), archive(0, 0, 19), archive(0, 20, 29), archive(1, 5, 9)]);
        let ranges: Vec<_> = kept.iter().map(|a| (a.partition, a.min_offset, a.max_offset)).collect();
        assert_eq!(ranges, [(0, 0, 19), (0, 20, 29), (1, 5, 9)]);
    }

    #[test]
    fn only_archives_name_a_partition() {
        assert_eq!(partition_of("p/tantivy_indexes/a-b/partition-12/segment-0-9.tar"), Some(12));
        assert_eq!(partition_of("tantivy_indexes/t/partition-3/segment-0-9-r2.tar"), Some(3));
        assert_eq!(partition_of("tantivy_indexes/t/partition-3/segment-0-9.tar.terms"), None);
        assert_eq!(partition_of("tantivy_indexes/t/other/segment-0-9.tar"), None);
    }
}
