//! A look, once after boot, for files a power cut left empty or short.
//!
//! Files are forced to disk before anything depends on them
//! (`chronik_common::durable`), but those written up to v2.23.9 were not, and
//! disks fail too. Nothing noticed such a file: fetches went on after it as
//! if its offsets had never been written, and `/_sql` counted without it.
//!
//! - A Parquet file on this node's disk whose size is not the registered one
//!   is deregistered and removed. Its records are then missing from Parquet
//!   like any others, and the columnar catch-up writes them again.
//! - A raw segment that is empty, or (the newest of each partition, the ones a
//!   power cut can touch) shorter than its index says, is reported at ERROR,
//!   with its offsets, and counted in `chronik_log_segments_damaged`. It holds
//!   the log itself, so there is nothing on this node to rebuild it from; a
//!   fetch of its offsets is answered with an error rather than skipping them.
//! - A raw segment the metadata records and the store does not hold (the file
//!   deleted, the process killed before its record was; and every segment
//!   removed up to v2.23.10, which never dropped a record) has its record
//!   dropped. On a remote store too.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use chronik_common::metadata::traits::MetadataStore;
use tracing::{debug, error, info, warn};

use crate::archive::{forget_unheld, list_archived_segments, raw_segment_fault, recorded_segments};
use crate::object_store::ObjectStore;

/// Newest raw segments of a partition whose length is checked.
const NEWEST: usize = 8;

static DAMAGED: AtomicU64 = AtomicU64::new(0);

/// Raw segments the last check found damaged.
pub fn damaged_segments() -> u64 {
    DAMAGED.load(Ordering::Relaxed)
}

/// Check this node's files. Returns the raw segments found damaged and the
/// Parquet files dropped to be written again. No file of a remote store is
/// read: an object there is whole or absent; its Parquet files' local copies
/// count.
pub async fn run(metadata: &dyn MetadataStore, store: &dyn ObjectStore) -> (usize, usize) {
    let (mut damaged, mut dropped, mut forgotten) = (0, 0, 0);
    let topics = match metadata.list_topics().await {
        Ok(topics) => topics,
        Err(e) => {
            warn!("File check: topics unreadable: {}", e);
            return (0, 0);
        }
    };
    let local = store.local_path("segments").is_some();
    for topic in &topics {
        dropped += check_parquet(metadata, &topic.name).await;
        for partition in 0..topic.config.partition_count as i32 {
            // Before the listing: see `recorded_segments`.
            let recorded = recorded_segments(metadata, &topic.name, partition).await;
            if !local && recorded.is_empty() {
                continue;
            }
            let Ok(segments) = list_archived_segments(store, &topic.name, partition).await else { continue };
            forgotten += forget_unheld(metadata, &topic.name, partition, recorded, &segments).await;
            if !local {
                continue;
            }
            let newest = segments.len().saturating_sub(NEWEST);
            for (i, segment) in segments.iter().enumerate() {
                let fault = match segment.size_bytes {
                    0 => Some("empty".to_string()),
                    _ if i >= newest => raw_segment_fault(store, segment).await,
                    _ => None,
                };
                if let Some(fault) = fault {
                    damaged += 1;
                    error!(
                        topic = %topic.name, partition, from = segment.base_offset, to = segment.last_offset,
                        file = %segment.object_key,
                        "A file of the log is damaged ({}): this node cannot serve these records", fault
                    );
                }
            }
        }
    }
    DAMAGED.store(damaged as u64, Ordering::Relaxed);
    if forgotten > 0 {
        info!(records = forgotten, "File check: dropped the records of raw segments whose files are gone");
    }
    if damaged > 0 || dropped > 0 {
        warn!(damaged, dropped, "File check: found damaged files");
    } else {
        info!(topics = topics.len(), "File check: no damaged files");
    }
    (damaged, dropped)
}

async fn check_parquet(metadata: &dyn MetadataStore, topic: &str) -> usize {
    let Ok(segments) = metadata.list_parquet_segments(topic, None).await else { return 0 };
    let mut dropped = 0;
    for s in segments {
        // Not on this disk: in the object store.
        let Ok(file) = tokio::fs::metadata(Path::new(&s.object_store_path)).await else { continue };
        if file.len() == s.size_bytes {
            continue;
        }
        warn!(
            topic, partition = s.partition, from = s.min_offset, to = s.max_offset, file = %s.object_store_path,
            size = file.len(), registered = s.size_bytes,
            "A Parquet file is damaged: dropped, its records will be written again"
        );
        match metadata.delete_parquet_segment(topic, s.partition, &s.segment_id).await {
            Ok(()) => {
                dropped += 1;
                if let Err(e) = tokio::fs::remove_file(&s.object_store_path).await {
                    debug!(file = %s.object_store_path, "damaged Parquet file not removed: {}", e);
                }
            }
            Err(e) => warn!(topic, "Damaged Parquet file not deregistered: {}", e),
        }
    }
    dropped
}
