//! What this node stores per topic and partition, by layer (#207).
//!
//! Every `CHRONIK_STORAGE_STATS_INTERVAL_SECS` (default 60; 0 turns it off)
//! each node adds up, for every partition of every topic it holds:
//!
//! - `wal`: its WAL segment files on local disk;
//! - `segments`: its raw segments in the object store (the records Kafka
//!   fetches once the WAL is gone);
//! - `parquet`: its registered Parquet files (`columnar.enabled`);
//! - `index`: its search archives (Tantivy) in the catalogue.
//!
//! The pass publishes `chronik_storage_usage_bytes` (the node's total) and
//! `chronik_topic_stored_bytes{topic,layer}`, and keeps the snapshot
//! `GET /_stats/topics` answers with (per partition too, with its offsets).
//! Figures are this node's copies: on a cluster each replica stores its own,
//! so call each node. In-memory indexes (hot text, hot vectors, the SQL hot
//! buffer) are not storage and are not counted.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock, RwLock};
use std::time::Duration;

use chronik_common::metadata::MetadataStore;
use chronik_monitoring::MetricsRecorder;
use chronik_storage::archive;
use chronik_storage::wal_indexer::WalIndexer;
use serde::Serialize;
use tracing::debug;

use crate::produce_handler::ProduceHandler;

/// Bytes of one partition or topic, by layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Layers {
    pub wal: u64,
    pub segments: u64,
    pub parquet: u64,
    pub index: u64,
    pub total: u64,
}

impl Layers {
    fn add(&mut self, other: &Layers) {
        self.wal += other.wal;
        self.segments += other.segments;
        self.parquet += other.parquet;
        self.index += other.index;
        self.total += other.total;
    }

    fn sealed(mut self) -> Self {
        self.total = self.wal + self.segments + self.parquet + self.index;
        self
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PartitionStats {
    pub partition: i32,
    pub log_start_offset: i64,
    pub high_watermark: i64,
    /// Offsets from the log start to the high watermark.
    pub records: i64,
    pub bytes: Layers,
}

#[derive(Debug, Clone, Serialize)]
pub struct TopicStats {
    pub topic: String,
    pub records: i64,
    pub bytes: Layers,
    pub partitions: Vec<PartitionStats>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub node_id: i32,
    /// When the pass that produced it ended (ms since the epoch).
    pub computed_at_ms: u64,
    pub bytes: Layers,
    pub topics: Vec<TopicStats>,
}

static SNAPSHOT: LazyLock<RwLock<Option<Arc<Snapshot>>>> = LazyLock::new(|| RwLock::new(None));
static COLLECTOR: OnceLock<Arc<Collector>> = OnceLock::new();

/// The last pass's snapshot; computed now if no pass has ended yet.
/// `None` when the node runs no collector.
pub async fn snapshot() -> Option<Arc<Snapshot>> {
    if let Some(s) = SNAPSHOT.read().ok().and_then(|s| s.clone()) {
        return Some(s);
    }
    let collector = COLLECTOR.get()?.clone();
    Some(collector.pass().await)
}

pub struct Collector {
    pub metadata_store: Arc<dyn MetadataStore>,
    pub wal_indexer: Arc<WalIndexer>,
    pub produce: Arc<ProduceHandler>,
    /// The message WAL's directory (`<data_dir>/wal`).
    pub wal_dir: PathBuf,
    pub node_id: i32,
}

/// Bytes of the files directly in `dir` (a partition's WAL segments); 0 when
/// it does not exist.
pub fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

impl Collector {
    /// What this node stores of one partition, by layer, read now.
    pub async fn partition(&self, topic: &str, partition: i32) -> PartitionStats {
        let index = self.wal_indexer.segment_index();
        let store = self.wal_indexer.object_store();
        let wal_dir = self.wal_dir.join(topic).join(partition.to_string());
        let wal = tokio::task::spawn_blocking(move || dir_bytes(&wal_dir)).await.unwrap_or(0);
        let segments = match archive::list_archived_segments(store.as_ref(), topic, partition).await {
            Ok(s) => s.iter().map(|s| s.size_bytes).sum(),
            Err(e) => {
                debug!("storage stats: cannot list the raw segments of {}-{}: {}", topic, partition, e);
                0
            }
        };
        let parquet = index
            .get_parquet_segments_for_partition(topic, partition)
            .await
            .map(|s| s.iter().map(|s| s.size_bytes).sum())
            .unwrap_or(0);
        let tantivy = index
            .get_segments_for_partition(topic, partition)
            .await
            .map(|s| s.iter().map(|s| s.size_bytes).sum())
            .unwrap_or(0);
        let log_start_offset = self.produce.get_log_start_offset(topic, partition).await;
        let high_watermark = self.produce.get_high_watermark(topic, partition).await.unwrap_or(0);
        PartitionStats {
            partition,
            log_start_offset,
            high_watermark,
            records: (high_watermark - log_start_offset).max(0),
            bytes: Layers { wal, segments, parquet, index: tantivy, total: 0 }.sealed(),
        }
    }

    /// One pass over every topic: stores the snapshot, publishes the metrics.
    pub async fn pass(&self) -> Arc<Snapshot> {
        let mut topics = Vec::new();
        let mut node = Layers::default();
        let mut metrics = Vec::new();
        let listed = match self.metadata_store.list_topics().await {
            Ok(t) => t,
            Err(e) => {
                debug!("storage stats: cannot list topics: {}", e);
                Vec::new()
            }
        };
        let mut by_name: BTreeMap<String, i32> = BTreeMap::new();
        for t in listed {
            by_name.insert(t.name, t.config.partition_count as i32);
        }
        for (name, partition_count) in by_name {
            let mut stats = TopicStats { topic: name.clone(), records: 0, bytes: Layers::default(), partitions: Vec::new() };
            for partition in 0..partition_count {
                let p = self.partition(&name, partition).await;
                stats.records += p.records;
                stats.bytes.add(&p.bytes);
                stats.partitions.push(p);
            }
            node.add(&stats.bytes);
            for (layer, n) in [
                ("wal", stats.bytes.wal),
                ("segments", stats.bytes.segments),
                ("parquet", stats.bytes.parquet),
                ("index", stats.bytes.index),
            ] {
                metrics.push((name.clone(), layer, n));
            }
            topics.push(stats);
        }
        MetricsRecorder::set_storage_usage(node.total, metrics);
        let snapshot = Arc::new(Snapshot {
            node_id: self.node_id,
            computed_at_ms: chrono::Utc::now().timestamp_millis().max(0) as u64,
            bytes: node,
            topics,
        });
        if let Ok(mut s) = SNAPSHOT.write() {
            *s = Some(snapshot.clone());
        }
        snapshot
    }
}

/// Start the periodic pass (unless `CHRONIK_STORAGE_STATS_INTERVAL_SECS=0`).
pub fn spawn(collector: Arc<Collector>) {
    let secs: u64 = std::env::var("CHRONIK_STORAGE_STATS_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(60);
    if secs == 0 {
        return;
    }
    let _ = COLLECTOR.set(collector.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        loop {
            collector.pass().await;
            tokio::time::sleep(Duration::from_secs(secs)).await;
        }
    });
}

/// DescribeLogDirs' answer, from the same figures as `/_stats/topics`, read
/// at the time of the request: one log directory, the data directory, with
/// its filesystem's total and usable bytes (statvfs), and for every partition
/// asked for that this node holds a copy of, the bytes it stores of it (all
/// layers). Partitions placed on other nodes only are left out, as Kafka
/// leaves out partitions a broker has no log of.
pub fn log_dirs_source(collector: Arc<Collector>, data_dir: PathBuf) -> chronik_protocol::handler::LogDirsSource {
    let data_dir = Arc::new(std::fs::canonicalize(&data_dir).unwrap_or(data_dir));
    Arc::new(move |asked| {
        let collector = collector.clone();
        let data_dir = data_dir.clone();
        Box::pin(async move { describe_log_dirs(&collector, &data_dir, asked).await })
    })
}

async fn describe_log_dirs(
    collector: &Collector,
    data_dir: &Path,
    asked: Option<Vec<chronik_protocol::describe_log_dirs_types::DescribeLogDirsTopic>>,
) -> Vec<chronik_protocol::describe_log_dirs_types::DescribeLogDirsResult> {
    use chronik_protocol::describe_log_dirs_types::{
        DescribeLogDirsPartitionResult, DescribeLogDirsResult, DescribeLogDirsTopicResult,
    };
    let store = &collector.metadata_store;
    // (topic, partitions asked for: None = all of them)
    let wanted: Vec<(String, Option<Vec<i32>>)> = match asked {
        Some(topics) => topics.into_iter().map(|t| (t.topic, Some(t.partitions))).collect(),
        None => match store.list_topics().await {
            Ok(topics) => {
                let mut names: Vec<String> = topics.into_iter().map(|t| t.name).collect();
                names.sort();
                names.into_iter().map(|n| (n, None)).collect()
            }
            Err(e) => {
                debug!("DescribeLogDirs: cannot list topics: {}", e);
                Vec::new()
            }
        },
    };
    let mut topics = Vec::new();
    for (topic, partitions) in wanted {
        let Ok(Some(meta)) = store.get_topic(&topic).await else { continue };
        let count = meta.config.partition_count as i32;
        let partitions = partitions.unwrap_or_else(|| (0..count).collect());
        let mut held = Vec::new();
        for partition in partitions {
            if partition < 0 || partition >= count {
                continue;
            }
            let here = match store.get_partition_replicas(&topic, partition as u32).await {
                Ok(Some(replicas)) if !replicas.is_empty() => replicas.contains(&collector.node_id),
                _ => true, // no placement recorded: a single node holds everything
            };
            if !here {
                continue;
            }
            let stats = collector.partition(&topic, partition).await;
            held.push(DescribeLogDirsPartitionResult {
                partition,
                size: stats.bytes.total.min(i64::MAX as u64) as i64,
                offset_lag: 0,
                is_future_key: false,
            });
        }
        if !held.is_empty() {
            topics.push(DescribeLogDirsTopicResult { topic, partitions: held });
        }
    }
    let dir = data_dir.to_path_buf();
    let (total_bytes, usable_bytes) =
        tokio::task::spawn_blocking(move || filesystem_space(&dir)).await.ok().flatten().unwrap_or((-1, -1));
    vec![DescribeLogDirsResult {
        error_code: 0,
        log_dir: data_dir.display().to_string(),
        topics,
        total_bytes,
        usable_bytes,
    }]
}

/// Total and usable bytes of the filesystem holding `dir` (what `df` shows
/// as its size and available space); `None` when statvfs fails.
#[allow(unsafe_code)] // statvfs: no safe wrapper in our dependencies
pub fn filesystem_space(dir: &Path) -> Option<(i64, i64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is a valid C string and `stat` a plain struct statvfs fills.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let unit = stat.f_frsize as u64;
    let total = (stat.f_blocks as u64).saturating_mul(unit);
    let usable = (stat.f_bavail as u64).saturating_mul(unit);
    Some((total.min(i64::MAX as u64) as i64, usable.min(i64::MAX as u64) as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partitions_wal_bytes_are_its_files() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(dir_bytes(&dir.path().join("missing")), 0);
        std::fs::write(dir.path().join("wal_0_0.log"), vec![0u8; 1000]).unwrap();
        std::fs::write(dir.path().join("wal_0_1.log"), vec![0u8; 234]).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        assert_eq!(dir_bytes(dir.path()), 1234);
    }

    #[test]
    fn filesystem_space_is_the_filesystems() {
        let dir = tempfile::tempdir().unwrap();
        let (total, usable) = filesystem_space(dir.path()).unwrap();
        assert!(total > 1 << 20, "total {total}");
        assert!(usable > 0 && usable <= total, "usable {usable} of {total}");
        assert!(filesystem_space(&dir.path().join("missing")).is_none());
    }

    #[test]
    fn totals_add_up() {
        let a = Layers { wal: 1, segments: 2, parquet: 3, index: 4, total: 0 }.sealed();
        assert_eq!(a.total, 10);
        let mut t = Layers::default();
        t.add(&a);
        t.add(&a);
        assert_eq!(t, Layers { wal: 2, segments: 4, parquet: 6, index: 8, total: 20 });
    }
}
