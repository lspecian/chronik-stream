//! Parquet written ahead of the indexer, to make room in the SQL hot buffer.
//!
//! `/_sql` serves a columnar topic's records from memory until they are in
//! Parquet, which the indexer writes when it archives their WAL segment, 30 to
//! 60 s later. A partition written to faster than that fills the hot buffer
//! (#247), so the buffer asks for its oldest records to be written now
//! ([`EarlyFlush`]). Archiving the segment is no way to do it sooner: that
//! seals the segment and builds its search archive first.
//!
//! The records are read back from the WAL, not taken from the buffer, which
//! does not hold their headers. They are written like the indexer's
//! (`WalIndexer::create_parquet_segment`, which skips offsets Parquet already
//! holds), so the indexer later finds them covered. The partition's archive
//! lock is held throughout: a follower cutting its log waits, then removes
//! what this wrote above the cut with the rest.
//!
//! Only what a `read_committed` consumer is given is written, so a file ends
//! below the first transaction still open; the hot buffer holds nothing
//! above it either.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use chronik_columnar::{EarlyFlush, HotDataBuffer};
use chronik_common::metadata::traits::MetadataStore;
use chronik_common::txn::Fate;
use chronik_common::{Error, Result};
use chronik_wal::{WalManager, WalRecord};
use tokio::sync::{mpsc, Semaphore};
use tracing::{debug, info, warn};

use crate::canonical_record::CanonicalRecord;
use crate::object_store::ObjectStore;
use crate::txn_state::CommittedView;
use crate::wal_indexer::{Committed, TopicPartition, WalIndexer, WalIndexerConfig};

/// A file is full at this many bytes of keys and values, or records.
const FILE_BYTES: usize = 32 << 20;
const FILE_RECORDS: usize = 500_000;
/// Less than this is left for the indexer: many small files are slow to read.
const MIN_FILE_BYTES: usize = 8 << 20;
const MIN_FILE_RECORDS: usize = 50_000;
/// Messages per WAL read.
const READ_MESSAGES: usize = 16_384;
/// Partitions written at once.
const CONCURRENT: usize = 2;

/// What the writer works with: the indexer's own parts.
#[derive(Clone)]
pub(crate) struct EarlyParquet {
    pub config: WalIndexerConfig,
    pub object_store: Arc<dyn ObjectStore>,
    pub metadata_store: Arc<dyn MetadataStore>,
    pub wal_manager: Arc<WalManager>,
    pub buffer: Arc<HotDataBuffer>,
    pub committed: Committed,
}

struct Requests {
    /// Partitions asked for and not yet finished.
    pending: Arc<Mutex<HashSet<(String, i32)>>>,
    queue: mpsc::UnboundedSender<(String, i32)>,
}

impl EarlyFlush for Requests {
    fn request(&self, topic: &str, partition: i32) {
        let key = (topic.to_string(), partition);
        if self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone()) {
            let _ = self.queue.send(key);
        }
    }
}

impl EarlyParquet {
    /// Serve the buffer's requests, on threads of their own at background
    /// priority, until the process ends; and drop its idle rows.
    pub fn start(self) {
        let pending = Arc::new(Mutex::new(HashSet::new()));
        let (queue, mut requests) = mpsc::unbounded_channel();
        let buffer = self.buffer.clone();
        buffer.attach_early_flush(Arc::new(Requests { pending: pending.clone(), queue }));
        let run = async move {
            let slots = Arc::new(Semaphore::new(CONCURRENT));
            let mut idle = tokio::time::interval(std::time::Duration::from_secs(10));
            loop {
                let (topic, partition) = tokio::select! {
                    request = requests.recv() => match request {
                        Some(request) => request,
                        None => return,
                    },
                    _ = idle.tick() => {
                        buffer.drop_idle().await;
                        continue;
                    }
                };
                let Ok(slot) = slots.clone().acquire_owned().await else { return };
                let (this, pending) = (self.clone(), pending.clone());
                tokio::spawn(async move {
                    if let Err(e) = this.write(&topic, partition).await {
                        warn!(topic = %topic, partition, "Early Parquet write failed; the indexer will write these records: {}", e);
                    }
                    pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&(topic, partition));
                    drop(slot);
                });
            }
        };
        let spawned = std::thread::Builder::new().name("early-parquet".into()).spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(CONCURRENT)
                .thread_name("early-parquet")
                .on_thread_start(crate::background::lower_current_thread_priority)
                .enable_all()
                .build();
            match runtime {
                Ok(runtime) => runtime.block_on(run),
                Err(e) => warn!("No runtime for early Parquet writes: {}", e),
            }
        });
        if let Err(e) = spawned {
            warn!("No thread for early Parquet writes: {}", e);
        }
    }

    /// Write the partition's records after its last Parquet offset, a file at
    /// a time, until what is left would not fill one. Returns files written.
    pub async fn write(&self, topic: &str, partition: i32) -> Result<usize> {
        let mut files = 0;
        loop {
            let lock = self.wal_manager.archive_lock(topic, partition);
            let _archiving = lock.lock().await;
            // Read anew for every file: the topic may be gone, or no longer
            // columnar, and the indexer may have written in between.
            let columnar = self
                .metadata_store
                .get_topic(topic)
                .await
                .map_err(|e| Error::Internal(format!("read topic: {e}")))?
                .is_some_and(|t| t.config.is_columnar_enabled());
            if !columnar {
                return Ok(files);
            }
            let end = parquet_end(self.metadata_store.as_ref(), topic, partition).await?;
            let tp = TopicPartition::new(topic.to_string(), partition);
            let view = self.committed.view(&tp);
            let (batches, records, bytes) = self.read_after(topic, partition, end, &view).await?;
            let full = records >= FILE_RECORDS || bytes >= FILE_BYTES;
            // The first file makes the room that was asked for; more only
            // when they are whole.
            if !full && (files > 0 || (records < MIN_FILE_RECORDS && bytes < MIN_FILE_BYTES)) {
                return Ok(files);
            }
            let last = batches.iter().map(|b| b.last_offset()).max().unwrap_or(end);
            WalIndexer::create_parquet_segment(&self.config, &self.object_store, &self.metadata_store, &tp, batches, &view).await?;
            self.buffer.flushed_early(topic, partition, last);
            files += 1;
            info!(topic = %topic, partition, from = end + 1, to = last, records, "Wrote Parquet early to make room in the SQL hot buffer");
            if !full {
                return Ok(files);
            }
        }
    }

    /// The batches after offset `end` and below the first transaction still
    /// open, up to a file's worth, with the count and size of the records
    /// `view` lets through (the file's rows).
    async fn read_after(
        &self,
        topic: &str,
        partition: i32,
        end: i64,
        view: &CommittedView,
    ) -> Result<(Vec<CanonicalRecord>, usize, usize)> {
        let (mut batches, mut records, mut bytes) = (Vec::new(), 0, 0);
        let mut from = end + 1;
        let mut undecided = false;
        while !undecided && records < FILE_RECORDS && bytes < FILE_BYTES {
            let read = self
                .wal_manager
                .read_shared_bounded(topic, partition, from, READ_MESSAGES, FILE_BYTES / 4)
                .await
                .map_err(|e| Error::Internal(format!("read WAL: {e}")))?;
            let Some(next) = read.iter().map(|r| r.get_last_offset() + 1).max().filter(|&n| n > from) else {
                break;
            };
            for record in &read {
                let WalRecord::V2 { flags, canonical_data, .. } = record.as_ref();
                let mut batch = CanonicalRecord::from_wal_payload(*flags, canonical_data)?;
                // Two copies of the batch as it came, of no use to Parquet.
                batch.compressed_records_wire_bytes = None;
                batch.original_v1_wire_format = None;
                batch.original_v2_wire_format = None;
                batch.records.retain(|r| r.offset >= from);
                if batch.records.is_empty() {
                    continue;
                }
                match view.fate(&batch) {
                    Fate::Undecided => {
                        undecided = true;
                        break;
                    }
                    Fate::Hidden => {}
                    Fate::Visible => {
                        records += batch.records.len();
                        bytes += batch
                            .records
                            .iter()
                            .map(|r| r.key.as_ref().map_or(0, Vec::len) + r.value.as_ref().map_or(0, Vec::len))
                            .sum::<usize>();
                    }
                }
                batches.push(batch);
            }
            from = next;
        }
        debug!(topic, partition, end, records, bytes, "Read for an early Parquet write");
        Ok((batches, records, bytes))
    }
}

/// The highest offset the partition's Parquet files hold, -1 for none.
pub async fn parquet_end(store: &dyn MetadataStore, topic: &str, partition: i32) -> Result<i64> {
    let segments = store
        .list_parquet_segments(topic, Some(partition))
        .await
        .map_err(|e| Error::Internal(format!("list Parquet segments: {e}")))?;
    Ok(segments.iter().map(|s| s.max_offset).max().unwrap_or(-1))
}
