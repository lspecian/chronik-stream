//! Segment Index Registry - Track Tantivy segments for efficient query planning
//!
//! This module maintains an in-memory and persistent registry of all Tantivy segments,
//! enabling efficient query planning for fetch and search requests. Parquet segments are
//! read and written through the node's metadata store (`attach_parquet_catalog`), the one
//! record `/_sql` reads, so removals here reach SQL too. The index tracks:
//! - Segment location (object store path)
//! - Offset ranges (min/max offsets)
//! - Timestamp ranges (min/max timestamps)
//! - Record counts
//! - Creation timestamps
//!
//! The index is used by:
//! - Fetch handler to determine which Tantivy segments to query for offset/timestamp ranges

use chronik_common::{Result, Error};
use chronik_common::metadata::MetadataStore;
pub use chronik_common::metadata::ParquetSegmentMetadata;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn, debug};

/// Metadata for a single Tantivy segment
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SegmentMetadata {
    /// Unique segment ID (generated from topic-partition-base_offset-last_offset)
    pub segment_id: String,

    /// Topic name
    pub topic: String,

    /// Partition number
    pub partition: i32,

    /// Minimum offset in this segment (inclusive)
    pub min_offset: i64,

    /// Maximum offset in this segment (inclusive)
    pub max_offset: i64,

    /// Number of records in this segment
    pub record_count: usize,

    /// Minimum timestamp in this segment
    pub min_timestamp: i64,

    /// Maximum timestamp in this segment
    pub max_timestamp: i64,

    /// Object store path (e.g., "tantivy_indexes/topic/partition-0/segment-0-1000.tar")
    pub object_store_path: String,

    /// Size in bytes (archive file size)
    pub size_bytes: u64,

    /// Creation timestamp (when segment was indexed)
    pub created_at: i64,

    /// Compression type used
    pub compression: String,
}

impl SegmentMetadata {
    /// Check if this segment contains the given offset
    pub fn contains_offset(&self, offset: i64) -> bool {
        offset >= self.min_offset && offset <= self.max_offset
    }

    /// Check if this segment overlaps with the given offset range
    pub fn overlaps_offset_range(&self, start: i64, end: i64) -> bool {
        // Segment overlaps if: segment_start <= range_end AND segment_end >= range_start
        self.min_offset <= end && self.max_offset >= start
    }

    /// Check if this segment overlaps with the given timestamp range
    pub fn overlaps_timestamp_range(&self, start: i64, end: i64) -> bool {
        self.min_timestamp <= end && self.max_timestamp >= start
    }
}


/// Topic-partition identifier
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TopicPartition {
    pub topic: String,
    pub partition: i32,
}

impl TopicPartition {
    pub fn new(topic: String, partition: i32) -> Self {
        Self { topic, partition }
    }

    pub fn key(&self) -> String {
        format!("{}-{}", self.topic, self.partition)
    }
}

/// In-memory segment index with persistence
pub struct SegmentIndex {
    /// Map from topic-partition to list of Tantivy segments (sorted by min_offset)
    /// Using BTreeMap for automatic sorting by offset
    segments: Arc<RwLock<HashMap<TopicPartition, BTreeMap<i64, SegmentMetadata>>>>,

    /// Where Parquet segments are registered: the node's metadata store, the
    /// one record `/_sql`, the columnar catch-up and the hot buffer read.
    /// Attached once (`attach_parquet_catalog`); until then the index holds no
    /// Parquet segments. It kept a copy of its own, saved on every Parquet
    /// write and never read back, so after a restart retention, truncation
    /// and topic deletion did not see any Parquet file written before it, and
    /// nothing they removed left the metadata store.
    parquet_catalog: std::sync::OnceLock<Arc<dyn MetadataStore>>,

    /// Path to persistence file (JSON format)
    persistence_path: Option<PathBuf>,

    /// Whether auto-save is enabled
    auto_save: bool,

    /// True once the persisted catalogue has been read (or there is none to
    /// read). Until then the index answers as if no archive existed, which
    /// readers that act on "not archived" must not mistake for the truth.
    loaded: tokio::sync::watch::Sender<bool>,

    /// Held from taking the snapshot to renaming it into place, one per file.
    /// Saves shared one temporary file: two at once (the indexer and a merge,
    /// or two merges) wrote it in turn and the second rename found it gone
    /// ("Failed to rename index file") after its change was already made in
    /// memory, and the file on disk could keep the older of the two states.
    /// Taking the snapshot under the lock makes the last file written the
    /// newest state.
    save_lock: tokio::sync::Mutex<()>,
}

impl SegmentIndex {
    /// Create a new segment index without persistence
    pub fn new() -> Self {
        Self {
            segments: Arc::new(RwLock::new(HashMap::new())),
            parquet_catalog: std::sync::OnceLock::new(),
            persistence_path: None,
            auto_save: false,
            loaded: tokio::sync::watch::Sender::new(true),
            save_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Create a new segment index with persistence
    pub fn with_persistence(path: PathBuf, auto_save: bool) -> Self {
        Self {
            segments: Arc::new(RwLock::new(HashMap::new())),
            parquet_catalog: std::sync::OnceLock::new(),
            persistence_path: Some(path),
            auto_save,
            loaded: tokio::sync::watch::Sender::new(false),
            save_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Register Parquet segments in `catalog` (the node's metadata store). A
    /// second call is ignored.
    pub fn attach_parquet_catalog(&self, catalog: Arc<dyn MetadataStore>) {
        let _ = self.parquet_catalog.set(catalog);
    }

    /// The partition's log start, as DeleteRecords and retention stored it
    /// in the metadata store (0 when none is, or no store is attached).
    /// Archives and Parquet files may straddle it (merges make files of many
    /// segments); what lies below it is deleted and must not be read.
    pub async fn log_start(&self, topic: &str, partition: i32) -> i64 {
        let Some(catalog) = self.parquet_catalog.get() else { return 0 };
        match catalog.get_partition_offset(topic, partition as u32).await {
            Ok(Some((_, log_start))) => log_start.max(0),
            _ => 0,
        }
    }

    /// The Parquet segments of a topic-partition, by offset.
    pub async fn get_parquet_segments_for_partition(
        &self,
        topic: &str,
        partition: i32,
    ) -> Result<Vec<ParquetSegmentMetadata>> {
        let Some(catalog) = self.parquet_catalog.get() else { return Ok(Vec::new()) };
        let mut segments = catalog
            .list_parquet_segments(topic, Some(partition))
            .await
            .map_err(|e| Error::Internal(format!("listing Parquet segments of {topic}-{partition}: {e}")))?;
        segments.sort_by_key(|s| (s.min_offset, s.max_offset));
        Ok(segments)
    }

    /// The Parquet segments of every partition of a topic.
    pub async fn get_parquet_segments_for_topic(&self, topic: &str) -> Result<Vec<ParquetSegmentMetadata>> {
        let Some(catalog) = self.parquet_catalog.get() else { return Ok(Vec::new()) };
        catalog
            .list_parquet_segments(topic, None)
            .await
            .map_err(|e| Error::Internal(format!("listing Parquet segments of {topic}: {e}")))
    }

    /// Remove a Parquet segment; `false` if it was not registered.
    pub async fn remove_parquet_segment(&self, topic: &str, partition: i32, segment_id: &str) -> Result<bool> {
        let Some(catalog) = self.parquet_catalog.get() else { return Ok(false) };
        let present = catalog
            .get_parquet_segment(topic, partition, segment_id)
            .await
            .map_err(|e| Error::Internal(format!("reading Parquet segment {segment_id}: {e}")))?
            .is_some();
        if !present {
            return Ok(false);
        }
        catalog
            .delete_parquet_segment(topic, partition, segment_id)
            .await
            .map_err(|e| Error::Internal(format!("removing Parquet segment {segment_id}: {e}")))?;
        info!(topic = %topic, partition, segment_id = %segment_id, "Removed Parquet segment from index");
        Ok(true)
    }

    /// Replace the Parquet segments `old_ids` of a topic-partition by
    /// `merged`, in one step. `false` (and no change) when one of them is no
    /// longer registered.
    pub async fn replace_parquet_segments(&self, old_ids: &[String], merged: ParquetSegmentMetadata) -> Result<bool> {
        let catalog = self
            .parquet_catalog
            .get()
            .ok_or_else(|| Error::Internal("no Parquet catalogue attached".into()))?;
        catalog
            .replace_parquet_segments(&merged.topic.clone(), merged.partition, old_ids.to_vec(), merged)
            .await
            .map_err(|e| Error::Internal(format!("replacing Parquet segments: {e}")))
    }

    /// Add a segment to the index
    pub async fn add_segment(&self, metadata: SegmentMetadata) -> Result<()> {
        let tp = TopicPartition::new(metadata.topic.clone(), metadata.partition);

        let mut segments = self.segments.write().await;
        let partition_segments = segments.entry(tp.clone()).or_insert_with(BTreeMap::new);

        // Insert using min_offset as key for automatic sorting
        partition_segments.insert(metadata.min_offset, metadata.clone());

        info!(
            topic = %tp.topic,
            partition = tp.partition,
            segment_id = %metadata.segment_id,
            min_offset = metadata.min_offset,
            max_offset = metadata.max_offset,
            "Added segment to index"
        );

        drop(segments); // Release lock before save

        // Auto-save if enabled
        if self.auto_save {
            self.save().await?;
        }

        Ok(())
    }

    /// Replace the segments `old_ids` of a partition with `merged`, in one
    /// step under the index lock — or do nothing and answer `false` if any of
    /// them is no longer registered (a truncation or topic delete removed it
    /// while the merge ran: registering the merge would bring its records
    /// back). Readers see either the old segments or the merged one, never
    /// both, so no offset is ever covered twice.
    pub async fn replace_segments(&self, old_ids: &[String], merged: SegmentMetadata) -> Result<bool> {
        let tp = TopicPartition::new(merged.topic.clone(), merged.partition);
        let mut segments = self.segments.write().await;
        let Some(partition_segments) = segments.get_mut(&tp) else {
            return Ok(false);
        };
        let present = old_ids
            .iter()
            .all(|id| partition_segments.values().any(|s| &s.segment_id == id));
        if !present {
            return Ok(false);
        }
        partition_segments.retain(|_, s| !old_ids.contains(&s.segment_id));
        partition_segments.insert(merged.min_offset, merged.clone());
        info!(
            topic = %tp.topic,
            partition = tp.partition,
            replaced = old_ids.len(),
            segment_id = %merged.segment_id,
            min_offset = merged.min_offset,
            max_offset = merged.max_offset,
            "Merged segments in index"
        );
        drop(segments);
        if self.auto_save {
            self.save().await?;
        }
        Ok(true)
    }

    /// Remove a segment from the index
    pub async fn remove_segment(&self, topic: &str, partition: i32, segment_id: &str) -> Result<bool> {
        let tp = TopicPartition::new(topic.to_string(), partition);

        let mut segments = self.segments.write().await;

        if let Some(partition_segments) = segments.get_mut(&tp) {
            // Find and remove the segment
            let mut removed = false;
            partition_segments.retain(|_, seg| {
                if seg.segment_id == segment_id {
                    removed = true;
                    false
                } else {
                    true
                }
            });

            if removed {
                info!(
                    topic = %topic,
                    partition = partition,
                    segment_id = %segment_id,
                    "Removed segment from index"
                );

                drop(segments); // Release lock before save

                // Auto-save if enabled
                if self.auto_save {
                    self.save().await?;
                }

                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Find all segments that overlap with the given offset range
    pub async fn find_segments_by_offset_range(
        &self,
        topic: &str,
        partition: i32,
        start_offset: i64,
        end_offset: i64,
    ) -> Result<Vec<SegmentMetadata>> {
        let tp = TopicPartition::new(topic.to_string(), partition);

        let segments = self.segments.read().await;

        if let Some(partition_segments) = segments.get(&tp) {
            let matching = partition_segments
                .values()
                .filter(|seg| seg.overlaps_offset_range(start_offset, end_offset))
                .cloned()
                .collect();

            debug!(
                topic = %topic,
                partition = partition,
                start_offset = start_offset,
                end_offset = end_offset,
                count = partition_segments.len(),
                "Found matching segments by offset range"
            );

            Ok(matching)
        } else {
            Ok(Vec::new())
        }
    }

    /// Find all segments that overlap with the given timestamp range
    pub async fn find_segments_by_timestamp_range(
        &self,
        topic: &str,
        partition: i32,
        start_timestamp: i64,
        end_timestamp: i64,
    ) -> Result<Vec<SegmentMetadata>> {
        let tp = TopicPartition::new(topic.to_string(), partition);

        let segments = self.segments.read().await;

        if let Some(partition_segments) = segments.get(&tp) {
            let matching: Vec<SegmentMetadata> = partition_segments
                .values()
                .filter(|seg| seg.overlaps_timestamp_range(start_timestamp, end_timestamp))
                .cloned()
                .collect();

            debug!(
                topic = %topic,
                partition = partition,
                start_timestamp = start_timestamp,
                end_timestamp = end_timestamp,
                count = matching.len(),
                "Found matching segments by timestamp range"
            );

            Ok(matching)
        } else {
            Ok(Vec::new())
        }
    }

    /// Get all segments for a topic-partition
    pub async fn get_segments_for_partition(&self, topic: &str, partition: i32) -> Result<Vec<SegmentMetadata>> {
        let tp = TopicPartition::new(topic.to_string(), partition);

        let segments = self.segments.read().await;

        if let Some(partition_segments) = segments.get(&tp) {
            Ok(partition_segments.values().cloned().collect())
        } else {
            Ok(Vec::new())
        }
    }

    /// Get all segments across all topic-partitions
    pub async fn get_all_segments(&self) -> Result<Vec<SegmentMetadata>> {
        let segments = self.segments.read().await;

        let mut all_segments = Vec::new();
        for partition_segments in segments.values() {
            all_segments.extend(partition_segments.values().cloned());
        }

        Ok(all_segments)
    }

    /// Get all cold segments for a topic across every partition. Used by
    /// `/_search` to fan a full-text query across a topic's cold Tantivy
    /// segments regardless of which partition (hence which node-local leader)
    /// produced them.
    pub async fn get_segments_for_topic(&self, topic: &str) -> Result<Vec<SegmentMetadata>> {
        let segments = self.segments.read().await;

        let mut topic_segments = Vec::new();
        for (tp, partition_segments) in segments.iter() {
            if tp.topic == topic {
                topic_segments.extend(partition_segments.values().cloned());
            }
        }

        Ok(topic_segments)
    }

    // =========================================================================
    // Parquet Segment Methods (for columnar storage / SQL queries)
    // =========================================================================













    /// Get statistics about the index (Tantivy segments only, use get_combined_stats for both)
    pub async fn get_stats(&self) -> IndexStats {
        let segments = self.segments.read().await;

        let total_partitions = segments.len();
        let mut total_segments = 0;
        let mut total_records = 0;
        let mut total_bytes = 0;

        for partition_segments in segments.values() {
            total_segments += partition_segments.len();
            for seg in partition_segments.values() {
                total_records += seg.record_count;
                total_bytes += seg.size_bytes;
            }
        }

        IndexStats {
            total_partitions,
            total_segments,
            total_records,
            total_bytes,
        }
    }



    /// Save the Tantivy index to disk (JSON format)
    pub async fn save(&self) -> Result<()> {
        if let Some(ref path) = self.persistence_path {
            let _saving = self.save_lock.lock().await;
            let segments = self.segments.read().await;

            // Convert to serializable format
            let serializable: HashMap<String, Vec<SegmentMetadata>> = segments
                .iter()
                .map(|(tp, segs)| {
                    (tp.key(), segs.values().cloned().collect())
                })
                .collect();
            // Writers wait for the snapshot only, not for the file.
            drop(segments);

            let json = serde_json::to_string_pretty(&serializable)
                .map_err(|e| Error::Internal(format!("Failed to serialize index: {}", e)))?;

            // Ensure parent directory exists
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await
                    .map_err(|e| Error::Internal(format!("Failed to create index directory: {}", e)))?;
            }

            // Write to temp file first, then rename (atomic)
            let temp_path = path.with_extension("tmp");
            tokio::fs::write(&temp_path, json).await
                .map_err(|e| Error::Internal(format!("Failed to write index: {}", e)))?;

            tokio::fs::rename(&temp_path, path).await
                .map_err(|e| Error::Internal(format!("Failed to rename index file: {}", e)))?;

            debug!(path = %path.display(), "Saved segment index to disk");

            Ok(())
        } else {
            Ok(()) // No persistence configured
        }
    }



    /// Load the Tantivy index from disk. Marks the index loaded whether or not
    /// the read succeeds (a failed read starts empty, as before).
    pub async fn load(&self) -> Result<()> {
        let result = self.load_from_disk().await;
        self.loaded.send_replace(true);
        result
    }

    /// Wait until the persisted catalogue has been read, at most `timeout`.
    /// Returns whether it was.
    pub async fn wait_loaded(&self, timeout: std::time::Duration) -> bool {
        let mut rx = self.loaded.subscribe();
        let loaded = matches!(tokio::time::timeout(timeout, rx.wait_for(|v| *v)).await, Ok(Ok(_)));
        loaded
    }

    async fn load_from_disk(&self) -> Result<()> {
        if let Some(ref path) = self.persistence_path {
            if !path.exists() {
                info!("Segment index file does not exist, starting with empty index");
                return Ok(());
            }

            let json = tokio::fs::read_to_string(path).await
                .map_err(|e| Error::Internal(format!("Failed to read index: {}", e)))?;

            let serializable: HashMap<String, Vec<SegmentMetadata>> = serde_json::from_str(&json)
                .map_err(|e| Error::Internal(format!("Failed to deserialize index: {}", e)))?;

            let mut segments = self.segments.write().await;
            segments.clear();

            // Convert back to internal format
            for (key, segs) in serializable {
                // Parse topic-partition key
                let parts: Vec<&str> = key.rsplitn(2, '-').collect();
                if parts.len() != 2 {
                    warn!("Invalid topic-partition key in index: {}", key);
                    continue;
                }

                let partition: i32 = match parts[0].parse() {
                    Ok(p) => p,
                    Err(_) => {
                        warn!("Invalid partition number in key: {}", key);
                        continue;
                    }
                };

                let topic = parts[1].to_string();
                let tp = TopicPartition::new(topic, partition);

                let mut btree = BTreeMap::new();
                for seg in segs {
                    btree.insert(seg.min_offset, seg);
                }

                segments.insert(tp, btree);
            }

            info!(
                path = %path.display(),
                partitions = segments.len(),
                "Loaded segment index from disk"
            );

            Ok(())
        } else {
            Ok(()) // No persistence configured
        }
    }



    /// Clear all Tantivy segments from the index
    pub async fn clear(&self) -> Result<()> {
        let mut segments = self.segments.write().await;
        segments.clear();

        info!("Cleared Tantivy segment index");

        drop(segments);

        // Auto-save if enabled
        if self.auto_save {
            self.save().await?;
        }

        Ok(())
    }


}

impl Default for SegmentIndex {
    fn default() -> Self {
        Self::new()
    }
}

/// Statistics about the Tantivy segment index
#[derive(Debug, Clone)]
pub struct IndexStats {
    pub total_partitions: usize,
    pub total_segments: usize,
    pub total_records: usize,
    pub total_bytes: u64,
}


#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_segment(topic: &str, partition: i32, min_offset: i64, max_offset: i64) -> SegmentMetadata {
        SegmentMetadata {
            segment_id: format!("{}-{}-{}-{}", topic, partition, min_offset, max_offset),
            topic: topic.to_string(),
            partition,
            min_offset,
            max_offset,
            record_count: (max_offset - min_offset + 1) as usize,
            min_timestamp: min_offset * 1000,
            max_timestamp: max_offset * 1000,
            object_store_path: format!("segments/{}/{}/segment-{}-{}.tar", topic, partition, min_offset, max_offset),
            size_bytes: 1024 * 1024,
            created_at: chrono::Utc::now().timestamp(),
            compression: "snappy".to_string(),
        }
    }

    #[tokio::test]
    async fn test_add_and_get_segments() {
        let index = SegmentIndex::new();

        let seg1 = create_test_segment("test-topic", 0, 0, 99);
        let seg2 = create_test_segment("test-topic", 0, 100, 199);

        index.add_segment(seg1.clone()).await.unwrap();
        index.add_segment(seg2.clone()).await.unwrap();

        let all_segs = index.get_all_segments().await.unwrap();
        assert_eq!(all_segs.len(), 2);
        assert_eq!(all_segs[0].min_offset, 0);
        assert_eq!(all_segs[1].min_offset, 100);
    }

    #[tokio::test]
    async fn test_find_by_offset_range() {
        let index = SegmentIndex::new();

        index.add_segment(create_test_segment("test-topic", 0, 0, 99)).await.unwrap();
        index.add_segment(create_test_segment("test-topic", 0, 100, 199)).await.unwrap();
        index.add_segment(create_test_segment("test-topic", 0, 200, 299)).await.unwrap();

        // Query range that overlaps first two segments
        let matching = index.find_segments_by_offset_range("test-topic", 0, 50, 150).await.unwrap();
        assert_eq!(matching.len(), 2);

        // Query range within single segment
        let matching = index.find_segments_by_offset_range("test-topic", 0, 10, 20).await.unwrap();
        assert_eq!(matching.len(), 1);

        // Query range that spans all segments
        let matching = index.find_segments_by_offset_range("test-topic", 0, 0, 299).await.unwrap();
        assert_eq!(matching.len(), 3);
    }

    #[tokio::test]
    async fn test_remove_segment() {
        let index = SegmentIndex::new();

        let seg = create_test_segment("test-topic", 0, 0, 99);
        index.add_segment(seg.clone()).await.unwrap();

        let removed = index.remove_segment("test-topic", 0, &seg.segment_id).await.unwrap();
        assert!(removed);

        let all_segs = index.get_all_segments().await.unwrap();
        assert_eq!(all_segs.len(), 0);
    }

    /// Saves at once (the indexer and parallel merges) all succeed, and the
    /// file holds every change: they shared one temporary file, and the
    /// second rename failed after its change was made in memory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_saves_all_succeed_and_persist_everything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("segment_index.json");
        let index = Arc::new(SegmentIndex::with_persistence(path.clone(), true));
        let tasks: Vec<_> = (0..64)
            .map(|p| {
                let index = index.clone();
                tokio::spawn(async move { index.add_segment(create_test_segment("t", p, 0, 9)).await })
            })
            .collect();
        for t in tasks {
            t.await.unwrap().expect("every save succeeds");
        }
        let reloaded = SegmentIndex::with_persistence(path, false);
        reloaded.load().await.unwrap();
        assert_eq!(reloaded.get_all_segments().await.unwrap().len(), 64);
    }

    #[tokio::test]
    async fn test_segment_metadata_overlap() {
        let seg = create_test_segment("test", 0, 100, 199);

        // Test contains_offset
        assert!(seg.contains_offset(100));
        assert!(seg.contains_offset(150));
        assert!(seg.contains_offset(199));
        assert!(!seg.contains_offset(99));
        assert!(!seg.contains_offset(200));

        // Test overlaps_offset_range
        assert!(seg.overlaps_offset_range(50, 150));   // Overlaps left
        assert!(seg.overlaps_offset_range(150, 250));  // Overlaps right
        assert!(seg.overlaps_offset_range(120, 180));  // Inside
        assert!(seg.overlaps_offset_range(0, 300));    // Contains
        assert!(!seg.overlaps_offset_range(0, 99));    // Before
        assert!(!seg.overlaps_offset_range(200, 300)); // After
    }

    #[tokio::test]
    async fn test_get_stats() {
        let index = SegmentIndex::new();

        index.add_segment(create_test_segment("topic1", 0, 0, 99)).await.unwrap();
        index.add_segment(create_test_segment("topic1", 1, 0, 99)).await.unwrap();
        index.add_segment(create_test_segment("topic2", 0, 0, 99)).await.unwrap();

        let stats = index.get_stats().await;
        assert_eq!(stats.total_partitions, 3);
        assert_eq!(stats.total_segments, 3);
        assert_eq!(stats.total_records, 300); // 100 records per segment
    }

}
