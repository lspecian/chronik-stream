//! Merging a partition's small Parquet files (#190).
//!
//! Every Parquet flush (a sealed WAL segment, a catch-up batch) writes one
//! file, so a columnar topic gained about 300 files an hour at 7K records an
//! hour, and after days a `/_sql` query over them ran out of file descriptors.
//! A background pass rewrites runs of a partition's files into one, per time
//! partition (`hour=`/`day=` directory):
//!
//! - **What merges.** Files consecutive in offset order, contiguous (a gap is
//!   left alone: the columnar catch-up fills gaps, and a merged file's range
//!   would hide one), in one time partition, with the same columns, and
//!   together under `CHRONIK_COLUMNAR_MERGE_TARGET_BYTES`. In the time
//!   partition still being written (the one holding the partition's newest
//!   file) a run needs four files and none more than half the result, as
//!   archive merges do, so a byte is rewritten a logarithmic number of times;
//!   an older time partition is merged whole, once.
//! - **The swap.** The merged file is registered in place of its sources in
//!   one metadata event (`replace_parquet_segments`): a query lists either the
//!   sources or the merged file. If a source left the catalogue meanwhile
//!   (retention, truncation, topic delete), nothing changes and the merged file
//!   is deleted.
//! - **The sources** are deleted `CHRONIK_COLUMNAR_MERGE_GRACE_SECS` later, so
//!   a query that listed them a moment ago still reads them. Files a crash left
//!   behind (a merged file never swapped in, sources never deleted) are swept
//!   once unreferenced for `CHRONIK_COLUMNAR_MERGE_ORPHAN_AGE_SECS`.
//! - **Columns declared later (#259).** A file written before the topic
//!   projected a column lacks it, and every query that uses the column
//!   computes it from the file's messages (about 50 ms per column and query
//!   over a small file, seconds over a day). A merge writes its result in the
//!   layout the topic's writer uses now, the missing columns computed once;
//!   and each pass writes again, on its own, any file no run took that lacks
//!   one, newest first, up to `CHRONIK_COLUMNAR_BACKFILL_BYTES` of files a
//!   pass. A file is checked by its footer alone (read by range from an
//!   object store), once per column set.

use crate::object_store::ObjectStore;
use crate::segment_index::{ParquetSegmentMetadata, SegmentIndex};
use crate::wal_indexer::WalIndexer;
use chronik_columnar::merge::{
    lacks_columns, merge_parquet, parquet_schema, parquet_schema_of_tail, same_columns, MergeSource,
};
use chronik_columnar::projection::ColumnSpec;
use chronik_common::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

/// What a merge pass may combine.
#[derive(Debug, Clone, Copy)]
pub struct ParquetMergePolicy {
    /// A merged file is kept under this size.
    pub target_bytes: u64,
    /// Fewest files merged at once in the time partition still being written.
    pub min_run: usize,
    /// Files under this size weigh as this size in the skew rule, so small
    /// ones always merge.
    pub tier_base_bytes: u64,
    /// How long merged-away files stay readable.
    pub grace: Duration,
    /// Unreferenced files older than this are swept.
    pub orphan_age: Duration,
    /// Bytes of files a pass writes again, each on its own, to give them the
    /// projected columns they lack (a file larger than this still goes, alone
    /// in its pass). 0: none.
    pub backfill_bytes: u64,
}

impl Default for ParquetMergePolicy {
    fn default() -> Self {
        Self {
            target_bytes: 256 * 1024 * 1024,
            min_run: 4,
            tier_base_bytes: 1024 * 1024,
            grace: Duration::from_secs(60),
            orphan_age: Duration::from_secs(3600),
            backfill_bytes: 1024 * 1024 * 1024,
        }
    }
}

/// What a pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ParquetMergeOutcome {
    /// Merged files registered.
    pub merges: usize,
    /// Files merged away.
    pub files_merged: usize,
    /// Bytes written by merges.
    pub bytes_written: u64,
    /// Runs given up because a source left the catalogue during the merge.
    pub raced: usize,
    /// Runs that failed (read, write or catalogue error).
    pub failed: usize,
    /// Unreferenced files swept.
    pub orphans_removed: usize,
    /// Files written again, alone, with the projected columns they lacked.
    pub backfilled: usize,
}

/// What writing one run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunOutcome {
    /// Files replaced (0: nothing to do).
    files: usize,
    /// Bytes of the file written.
    bytes: u64,
    /// One file, written again for the columns it lacked.
    backfill: bool,
}

impl RunOutcome {
    const NOTHING: Self = Self { files: 0, bytes: 0, backfill: false };
}

/// Registered Parquet paths known to hold every projected column of the set
/// with this fingerprint: files never change, so each is opened once per
/// column set. In memory only (a restart reads each footer once more).
fn checked() -> &'static std::sync::Mutex<HashMap<String, u64>> {
    static CHECKED: std::sync::OnceLock<std::sync::Mutex<HashMap<String, u64>>> = std::sync::OnceLock::new();
    CHECKED.get_or_init(Default::default)
}

fn weight(size: u64, policy: &ParquetMergePolicy) -> u64 {
    size.max(policy.tier_base_bytes.max(1))
}

/// Whether `run` may become one file. `open`: its time partition is still
/// being written, so it must hold `min_run` files and none more than half the
/// result (else every flush would rewrite the hour so far).
fn mergeable(run: &[ParquetSegmentMetadata], open: bool, policy: &ParquetMergePolicy) -> bool {
    let min = if open { policy.min_run.max(2) } else { 2 };
    if run.len() < min {
        return false;
    }
    let bytes: u64 = run.iter().map(|s| s.size_bytes).sum();
    if bytes > policy.target_bytes {
        return false;
    }
    if !open {
        return true;
    }
    let total: u64 = run.iter().map(|s| weight(s.size_bytes, policy)).sum();
    let largest = run.iter().map(|s| weight(s.size_bytes, policy)).max().unwrap_or(0);
    largest.saturating_mul(2) <= total
}

/// The runs worth merging among one partition's Parquet segments, the longest
/// from the left first in each stretch (consecutive, contiguous, one time
/// partition).
pub fn plan(mut segments: Vec<ParquetSegmentMetadata>, policy: &ParquetMergePolicy) -> Vec<Vec<ParquetSegmentMetadata>> {
    segments.sort_by_key(|s| (s.min_offset, s.max_offset));
    let mut stretches: Vec<Vec<ParquetSegmentMetadata>> = Vec::new();
    for s in segments {
        match stretches.last_mut() {
            Some(st)
                if st.last().is_some_and(|last| {
                    s.min_offset == last.max_offset + 1 && s.time_partition_key == last.time_partition_key
                }) =>
            {
                st.push(s)
            }
            _ => stretches.push(vec![s]),
        }
    }
    // The time partition the newest file is in is still being written.
    let open_key = stretches.last().and_then(|st| st.last()).map(|s| s.time_partition_key.clone());
    let mut runs = Vec::new();
    for stretch in stretches {
        let open = Some(&stretch[0].time_partition_key) == open_key.as_ref();
        let mut start = 0;
        while start < stretch.len() {
            let mut best = None;
            let mut bytes = 0u64;
            for end in start..stretch.len() {
                bytes += stretch[end].size_bytes;
                if bytes > policy.target_bytes {
                    break;
                }
                if mergeable(&stretch[start..=end], open, policy) {
                    best = Some(end);
                }
            }
            match best {
                Some(end) => {
                    runs.push(stretch[start..=end].to_vec());
                    start = end + 1;
                }
                None => start += 1,
            }
        }
    }
    runs
}

/// The runs to write for a partition whose log start is `log_start`: the
/// [`plan`] of its files that hold records at or above it (those wholly below
/// are retention's to delete), and, on its own, each file with at least half
/// of its offsets below it that no run takes
/// ([`crate::archive::worth_rewriting_above`]). In offset order.
pub fn plan_above(
    segments: Vec<ParquetSegmentMetadata>,
    log_start: i64,
    policy: &ParquetMergePolicy,
) -> Vec<Vec<ParquetSegmentMetadata>> {
    let segments: Vec<ParquetSegmentMetadata> = segments.into_iter().filter(|s| s.max_offset >= log_start).collect();
    let mut runs = plan(segments.clone(), policy);
    for s in segments {
        let taken = runs.iter().flatten().any(|r| r.segment_id == s.segment_id);
        if !taken && crate::archive::worth_rewriting_above(s.min_offset, s.max_offset, log_start) {
            runs.push(vec![s]);
        }
    }
    runs.sort_by_key(|r| r[0].min_offset);
    runs
}

/// The merged file's path: the first source's directory,
/// `<min>-<max>.merged.parquet` (offsets padded as the indexer pads them).
fn merged_path(first: &str, min: i64, max: i64) -> String {
    let name = format!("{:020}-{:020}.merged.parquet", min, max);
    match first.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{name}"),
        None => name,
    }
}

/// The path of a merged file written again over the same offsets (to fill
/// columns): another name than its source's, which is deleted after the swap.
fn rewritten_path(first: &str, min: i64, max: i64, stamp: u128) -> String {
    let name = format!("{:020}-{:020}.{}.merged.parquet", min, max, stamp);
    match first.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{name}"),
        None => name,
    }
}

/// Whether the registered file `s` lacks one of the projected `columns`, by
/// its footer: of the local file, else the last bytes of the store's object.
async fn file_lacks_columns(store: &Arc<dyn ObjectStore>, s: &ParquetSegmentMetadata, columns: &[ColumnSpec]) -> Result<bool> {
    let path = s.object_store_path.clone();
    let read = |e: String| Error::Internal(format!("reading the footer of {}: {e}", s.object_store_path));
    if Path::new(&path).is_file() {
        let columns = columns.to_vec();
        return tokio::task::spawn_blocking(move || {
            parquet_schema(&MergeSource::File(PathBuf::from(path))).map(|schema| lacks_columns(&schema, &columns))
        })
        .await
        .map_err(|e| read(e.to_string()))?
        .map_err(|e| read(e.to_string()));
    }
    let size = s.size_bytes;
    let mut tail = size.min(64 * 1024);
    loop {
        let bytes = if tail == 0 {
            store.get(&path).await
        } else {
            store.get_range(&path, size - tail, tail).await
        }
        .map_err(|e| read(e.to_string()))?;
        let file_size = if tail == 0 { bytes.len() as u64 } else { size };
        match parquet_schema_of_tail(&bytes, file_size).map_err(|e| read(e.to_string()))? {
            Ok(schema) => return Ok(lacks_columns(&schema, columns)),
            Err(needed) if tail > 0 && needed as u64 > tail && needed as u64 <= size => tail = needed as u64,
            Err(needed) => return Err(read(format!("its footer needs {needed} bytes, the file has {file_size}"))),
        }
    }
}

/// Where a source's bytes are: the local file at its path, else the object
/// store's copy.
async fn source(store: &Arc<dyn ObjectStore>, path: &str) -> Result<MergeSource> {
    if Path::new(path).is_file() {
        return Ok(MergeSource::File(PathBuf::from(path)));
    }
    let bytes = store.get(path).await.map_err(|e| Error::Internal(format!("reading {path}: {e}")))?;
    Ok(MergeSource::Bytes(bytes))
}

/// Delete a Parquet file from wherever it is (local disk, object store) and,
/// for an object-store key, its local copy (`CHRONIK_COLUMNAR_KEEP_LOCAL`).
async fn delete_file(store: &Arc<dyn ObjectStore>, path: &str, local_twin: Option<String>) {
    let on_disk = tokio::fs::remove_file(path).await.is_ok();
    let in_store = !on_disk && store.delete(path).await.is_ok();
    if let Some(twin) = local_twin {
        let _ = tokio::fs::remove_file(twin).await;
    }
    if !on_disk && !in_store {
        debug!("parquet merge: no file removed for {} (already gone)", path);
    }
}

/// Merge one run and swap it in, written in the layout of a topic that
/// projects `columns`. `Ok(None)`: a source left the catalogue during the
/// merge; nothing changed.
async fn merge_run(
    indexer: &WalIndexer,
    index: &Arc<SegmentIndex>,
    run: &[ParquetSegmentMetadata],
    policy: &ParquetMergePolicy,
    log_start: i64,
    columns: &[ColumnSpec],
) -> Result<Option<RunOutcome>> {
    let store = indexer.object_store();
    let (first, last) = (run.first().expect("a run"), run.last().expect("a run"));
    let (topic, partition) = (first.topic.clone(), first.partition);

    // Sources with the first one's columns only: a projection change splits
    // the run, and what precedes the change is merged now.
    let mut sources = Vec::with_capacity(run.len());
    let mut schema = None;
    for s in run {
        let src = source(&store, &s.object_store_path).await?;
        let this = {
            let src = src.clone();
            tokio::task::spawn_blocking(move || parquet_schema(&src))
                .await
                .map_err(|e| Error::Internal(format!("schema task: {e}")))?
                .map_err(|e| Error::Internal(format!("reading {}: {e}", s.object_store_path)))?
        };
        match &schema {
            None => schema = Some(this),
            Some(first) if same_columns(first, &this) => {}
            Some(_) => break,
        }
        sources.push(src);
    }
    // One file alone is rewritten only to leave out what lies below the log
    // start (`plan_above`), or for the projected columns it lacks.
    let lacking = schema.as_ref().is_some_and(|s| lacks_columns(s, columns));
    if sources.len() < 2 && first.min_offset >= log_start && !lacking {
        return Ok(Some(RunOutcome::NOTHING));
    }
    let backfill = sources.len() < 2 && lacking;
    // What lies below the log start is deleted: the result starts there.
    let min_offset = first.min_offset.max(log_start);
    let run = &run[..sources.len()];
    let last = run.last().unwrap_or(last);

    let columnar_config = match indexer.metadata_store().get_topic(&topic).await {
        Ok(Some(t)) => WalIndexer::columnar_config_of(&t.config),
        Ok(None) => return Ok(None), // deleted: its files go with it
        Err(e) => return Err(Error::Internal(format!("topic {topic}: {e}"))),
    };

    let mut key = merged_path(&first.object_store_path, min_offset, last.max_offset);
    if run.iter().any(|s| s.object_store_path == key) {
        // A merged file written again over the same offsets.
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        key = rewritten_path(&first.object_store_path, min_offset, last.max_offset, stamp);
    }
    let local = Path::new(&first.object_store_path).is_file();
    // A local merge is written beside its sources and renamed into place; a
    // remote one in the scratch directory, then uploaded.
    let scratch = crate::scratch::tempdir().map_err(|e| Error::Internal(format!("merge temp dir: {e}")))?;
    let tmp = if local {
        PathBuf::from(format!("{key}.tmp"))
    } else {
        scratch.path().join("merged.parquet")
    };
    let merged = {
        let (sources, tmp, columns) = (sources, tmp.clone(), columns.to_vec());
        tokio::task::spawn_blocking(move || merge_parquet(&sources, &tmp, &columnar_config, log_start, &columns))
            .await
            .map_err(|e| Error::Internal(format!("merge task: {e}")))?
    };
    let merged = match merged {
        Ok(m) => m,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(Error::Internal(format!("{topic}-{partition}: merging {} files: {e}", run.len())));
        }
    };
    if local {
        // On disk before its sources go.
        let to = PathBuf::from(&key);
        tokio::task::spawn_blocking(move || chronik_common::durable::rename(&tmp, &to))
            .await
            .map_err(std::io::Error::other)
            .and_then(|r| r)
            .map_err(|e| Error::Internal(format!("renaming {key}: {e}")))?;

    } else {
        store.put_file(&key, &tmp).await.map_err(|e| Error::Internal(format!("upload {key}: {e}")))?;
    }

    let expected: usize = run.iter().map(|s| s.record_count).sum();
    if merged.read != expected {
        // The catalogue's counts are what the indexer wrote; a file that
        // disagrees is not swapped in.
        delete_file(&store, &key, None).await;
        return Err(Error::Internal(format!(
            "{topic}-{partition}: read {} rows, the sources hold {expected}",
            merged.read
        )));
    }
    if merged.rows == 0 {
        // Everything below the log start: retention deletes the sources whole.
        delete_file(&store, &key, None).await;
        return Ok(Some(RunOutcome::NOTHING));
    }
    let entry = ParquetSegmentMetadata {
        segment_id: format!("{}-{}-{}-{}-parquet-merged", topic, partition, min_offset, last.max_offset),
        topic: topic.clone(),
        partition,
        min_offset,
        max_offset: last.max_offset,
        record_count: merged.rows,
        row_group_count: merged.row_groups,
        min_timestamp: run.iter().map(|s| s.min_timestamp).min().unwrap_or(first.min_timestamp),
        max_timestamp: run.iter().map(|s| s.max_timestamp).max().unwrap_or(last.max_timestamp),
        object_store_path: key.clone(),
        size_bytes: merged.bytes,
        created_at: chrono::Utc::now().timestamp(),
        compression: first.compression.clone(),
        time_partition_key: first.time_partition_key.clone(),
        schema_fingerprint: first.schema_fingerprint.clone(),
    };
    let old_ids: Vec<String> = run.iter().map(|s| s.segment_id.clone()).collect();
    let swapped = {
        // Serialized with the indexer's and the catch-up's Parquet writes for
        // the partition, which read what cold covers before they write.
        let lock = crate::wal_indexer::parquet_flush_lock_for(&topic, partition);
        let _held = lock.lock().await;
        index.replace_parquet_segments(&old_ids, entry).await?
    };
    if !swapped {
        delete_file(&store, &key, None).await;
        return Ok(None);
    }
    info!(
        topic = %topic,
        partition,
        files = run.len(),
        min_offset,
        max_offset = last.max_offset,
        rows = merged.rows,
        bytes = merged.bytes,
        backfill,
        "merged Parquet files"
    );

    // The sources, once nothing that listed them a moment ago still reads them.
    let doomed: Vec<(String, Option<String>)> = run
        .iter()
        .map(|s| (s.object_store_path.clone(), indexer.local_parquet_twin(&s.object_store_path)))
        .collect();
    let grace = policy.grace;
    tokio::spawn(async move {
        tokio::time::sleep(grace).await;
        for (path, twin) in doomed {
            delete_file(&store, &path, twin).await;
        }
    });
    Ok(Some(RunOutcome { files: run.len(), bytes: merged.bytes, backfill }))
}

/// Local Parquet files under the directories of `registered` that no entry
/// references and that are older than `min_age`: what a crash left (a merged
/// file never swapped in, sources never deleted, a `.tmp`). The age keeps the
/// sweep off a file the indexer has just written and is about to register.
async fn sweep_orphans(registered: &[ParquetSegmentMetadata], min_age: Duration) -> usize {
    let referenced: HashSet<&str> = registered.iter().map(|s| s.object_store_path.as_str()).collect();
    // Only directories whose registered files are local: an object-store key
    // is not a place on this disk, and the local copies kept beside uploaded
    // files are registered under their key, not their path.
    let dirs: HashSet<&Path> = registered
        .iter()
        .filter(|s| Path::new(&s.object_store_path).is_file())
        .filter_map(|s| Path::new(&s.object_store_path).parent())
        .collect();
    let mut removed = 0;
    for dir in dirs {
        let Ok(mut entries) = tokio::fs::read_dir(dir).await else { continue };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if !(name.ends_with(".parquet") || name.ends_with(".parquet.tmp")) {
                continue;
            }
            let Some(p) = path.to_str() else { continue };
            if referenced.contains(p) {
                continue;
            }
            let old = entry
                .metadata()
                .await
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= min_age);
            if old && tokio::fs::remove_file(&path).await.is_ok() {
                removed += 1;
                info!("parquet merge: removed unreferenced {}", p);
            }
        }
    }
    removed
}

/// One pass over every partition with Parquet files.
pub async fn merge_all(indexer: &WalIndexer, policy: &ParquetMergePolicy) -> ParquetMergeOutcome {
    let mut outcome = ParquetMergeOutcome::default();
    let index = indexer.segment_index().clone();
    let store = indexer.object_store();
    // What this pass may still write again for missing columns, and the
    // registered files it saw (the rest leave `checked`).
    let mut budget = policy.backfill_bytes;
    let mut registered: HashSet<String> = HashSet::new();
    fn tally(outcome: &mut ParquetMergeOutcome, done: RunOutcome) {
        match done {
            RunOutcome { files: 0, .. } => {}
            RunOutcome { backfill: true, bytes, .. } => {
                outcome.backfilled += 1;
                outcome.bytes_written += bytes;
            }
            RunOutcome { files, bytes, .. } => {
                outcome.merges += 1;
                outcome.files_merged += files;
                outcome.bytes_written += bytes;
            }
        }
    }
    let topics = match indexer.metadata_store().list_topics().await {
        Ok(t) => t,
        Err(e) => {
            warn!("parquet merge: cannot list topics: {}", e);
            return outcome;
        }
    };
    for topic in topics {
        let segments = match index.get_parquet_segments_for_topic(&topic.name).await {
            Ok(s) if !s.is_empty() => s,
            _ => continue,
        };
        let mut partitions: Vec<i32> = segments.iter().map(|s| s.partition).collect();
        partitions.sort_unstable();
        partitions.dedup();
        outcome.orphans_removed += sweep_orphans(&segments, policy.orphan_age).await;
        registered.extend(segments.iter().map(|s| s.object_store_path.clone()));
        // The columns the topic's writer writes now, and queries read.
        let (columns, _) = chronik_columnar::projection::effective_columns(&topic.config.config);
        let fingerprint = chronik_columnar::projection::fingerprint(&columns);
        for partition in partitions {
            let of_partition: Vec<_> = segments.iter().filter(|s| s.partition == partition).cloned().collect();
            let log_start = index.log_start(&topic.name, partition).await;
            let runs = plan_above(of_partition.clone(), log_start, policy);
            let taken: HashSet<String> = runs.iter().flatten().map(|s| s.segment_id.clone()).collect();
            for run in runs {
                match merge_run(indexer, &index, &run, policy, log_start, &columns).await {
                    Ok(Some(done)) => tally(&mut outcome, done),
                    Ok(None) => outcome.raced += 1,
                    Err(e) => {
                        outcome.failed += 1;
                        warn!(topic = %topic.name, partition, "parquet merge failed: {}", e);
                    }
                }
            }
            if columns.is_empty() {
                continue;
            }
            // The files no run took that lack a projected column, each
            // written again on its own: the newest first, which queries read
            // most.
            let mut alone: Vec<_> = of_partition
                .into_iter()
                .filter(|s| !taken.contains(&s.segment_id) && s.max_offset >= log_start)
                .collect();
            alone.sort_by_key(|s| std::cmp::Reverse(s.min_offset));
            for s in alone {
                let known = checked().lock().unwrap_or_else(|e| e.into_inner()).get(&s.object_store_path) == Some(&fingerprint);
                if known {
                    continue;
                }
                // Within the budget, or alone in a pass when larger than all of it.
                if s.size_bytes > budget && budget < policy.backfill_bytes {
                    continue;
                }
                if budget == 0 {
                    break;
                }
                match file_lacks_columns(&store, &s, &columns).await {
                    Ok(true) => {}
                    Ok(false) => {
                        checked().lock().unwrap_or_else(|e| e.into_inner()).insert(s.object_store_path.clone(), fingerprint);
                        continue;
                    }
                    Err(e) => {
                        debug!(topic = %topic.name, partition, "parquet backfill: {}", e);
                        continue;
                    }
                }
                match merge_run(indexer, &index, std::slice::from_ref(&s), policy, log_start, &columns).await {
                    Ok(Some(done)) => {
                        if done.files > 0 {
                            budget = budget.saturating_sub(s.size_bytes.max(1));
                        }
                        tally(&mut outcome, done);
                    }
                    Ok(None) => outcome.raced += 1,
                    Err(e) => {
                        outcome.failed += 1;
                        warn!(topic = %topic.name, partition, "parquet backfill failed: {}", e);
                    }
                }
            }
        }
    }
    checked().lock().unwrap_or_else(|e| e.into_inner()).retain(|path, _| registered.contains(path));
    outcome
}

/// Run merge passes in the background: first after
/// `CHRONIK_COLUMNAR_MERGE_DELAY_SECS` (default 120), then every
/// `CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS` (default 300), skipping a pass while
/// the indexer is behind. `CHRONIK_COLUMNAR_MERGE=false` turns it off.
/// `on_merge(merges, files, bytes, backfilled)` is told what each pass wrote
/// (metrics).
pub fn spawn(indexer: Arc<WalIndexer>, on_merge: impl Fn(u64, u64, u64, u64) + Send + 'static) {
    let env = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_string());
    if matches!(env("CHRONIK_COLUMNAR_MERGE").as_deref(), Some("false" | "0" | "off" | "no")) {
        return;
    }
    let secs = |name: &str, default: u64| env(name).and_then(|v| v.parse().ok()).unwrap_or(default);
    let mut policy = ParquetMergePolicy::default();
    if let Some(t) = chronik_common::env::bytes("CHRONIK_COLUMNAR_MERGE_TARGET_BYTES") {
        policy.target_bytes = t;
    }
    policy.grace = Duration::from_secs(secs("CHRONIK_COLUMNAR_MERGE_GRACE_SECS", 60));
    policy.orphan_age = Duration::from_secs(secs("CHRONIK_COLUMNAR_MERGE_ORPHAN_AGE_SECS", 3600));
    if let Some(b) = chronik_common::env::bytes("CHRONIK_COLUMNAR_BACKFILL_BYTES") {
        policy.backfill_bytes = b;
    }
    let delay = Duration::from_secs(secs("CHRONIK_COLUMNAR_MERGE_DELAY_SECS", 120));
    let interval = Duration::from_secs(secs("CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS", 300).max(1));
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        loop {
            if !crate::wal_indexer::indexing_behind() {
                let outcome = merge_all(&indexer, &policy).await;
                if outcome.merges > 0 || outcome.backfilled > 0 {
                    on_merge(
                        outcome.merges as u64,
                        outcome.files_merged as u64,
                        outcome.bytes_written,
                        outcome.backfilled as u64,
                    );
                }
                if outcome != ParquetMergeOutcome::default() {
                    info!(
                        merges = outcome.merges,
                        files = outcome.files_merged,
                        bytes = outcome.bytes_written,
                        backfilled = outcome.backfilled,
                        raced = outcome.raced,
                        failed = outcome.failed,
                        orphans = outcome.orphans_removed,
                        "parquet merge pass"
                    );
                }
            }
            tokio::time::sleep(interval).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const KB: u64 = 1024;

    fn seg(lo: i64, hi: i64, size: u64, hour: &str) -> ParquetSegmentMetadata {
        ParquetSegmentMetadata {
            segment_id: format!("t-0-{lo}-{hi}-parquet"),
            topic: "t".into(),
            partition: 0,
            min_offset: lo,
            max_offset: hi,
            record_count: (hi - lo + 1) as usize,
            row_group_count: 1,
            min_timestamp: 0,
            max_timestamp: 0,
            object_store_path: format!("/c/t/partition=0/hour={hour}/{lo:020}-{hi:020}.parquet"),
            size_bytes: size,
            created_at: 0,
            compression: "zstd".into(),
            time_partition_key: Some(hour.into()),
            schema_fingerprint: None,
        }
    }

    fn spans(runs: &[Vec<ParquetSegmentMetadata>]) -> Vec<(i64, i64)> {
        runs.iter().map(|r| (r[0].min_offset, r.last().unwrap().max_offset)).collect()
    }

    fn hour(h: &str, from: i64, n: i64, size: u64) -> Vec<ParquetSegmentMetadata> {
        (0..n).map(|i| seg(from + i * 10, from + i * 10 + 9, size, h)).collect()
    }

    #[test]
    fn a_closed_hour_becomes_one_file_and_the_open_one_merges_by_tiers() {
        let p = ParquetMergePolicy::default();
        let mut segs = hour("1", 0, 300, 10 * KB);
        segs.extend(hour("2", 3000, 3, 10 * KB));
        // Hour 1 is closed: all 300 in one run. Hour 2 holds the newest file
        // and only three: not yet.
        assert_eq!(spans(&plan(segs.clone(), &p)), vec![(0, 2999)]);
        segs.extend(hour("2", 3030, 1, 10 * KB));
        assert_eq!(spans(&plan(segs, &p)), vec![(0, 2999), (3000, 3039)]);
    }

    #[test]
    fn the_open_hour_does_not_rewrite_its_merged_file_for_each_flush() {
        let p = ParquetMergePolicy::default();
        // A merged 8 MB file then four flushes of 10 KB: rewriting 8 MB to
        // absorb 40 KB would happen on every pass.
        let mut segs = vec![seg(0, 999, 8 * 1024 * KB, "5")];
        segs.extend(hour("5", 1000, 4, 10 * KB));
        assert_eq!(spans(&plan(segs, &p)), vec![(1000, 1039)]);
    }

    #[test]
    fn a_merged_file_mostly_below_the_log_start_is_rewritten() {
        let p = ParquetMergePolicy::default();
        // The merged 8 MB file of the open hour and three flushes: nothing to
        // merge until its first half is below the log start; wholly below,
        // retention takes it.
        let mut segs = vec![seg(0, 999, 8 * 1024 * KB, "5")];
        segs.extend(hour("5", 1000, 3, 10 * KB));
        assert!(plan_above(segs.clone(), 400, &p).is_empty());
        assert_eq!(spans(&plan_above(segs.clone(), 500, &p)), vec![(0, 999)]);
        assert!(plan_above(segs, 1000, &p).is_empty());
    }

    #[test]
    fn a_gap_ends_a_run_and_the_target_caps_it() {
        let p = ParquetMergePolicy { target_bytes: 100 * KB, ..ParquetMergePolicy::default() };
        let mut segs = hour("1", 0, 3, 10 * KB);
        segs.extend(hour("1", 100, 3, 10 * KB)); // 30..99 missing: catch-up may fill it
        segs.extend(hour("2", 1000, 1, KB));
        assert_eq!(spans(&plan(segs, &p)), vec![(0, 29), (100, 129)]);
        let big = hour("1", 0, 25, 10 * KB);
        let mut with_open = big.clone();
        with_open.extend(hour("2", 1000, 1, KB));
        assert_eq!(spans(&plan(with_open, &p)), vec![(0, 99), (100, 199), (200, 249)]);
    }

    /// A crash leaves files no entry references (a merged file never swapped
    /// in, sources never deleted, a `.tmp`): they go once old enough, while
    /// registered files and anything else in the directory stay.
    #[tokio::test]
    async fn unreferenced_parquet_files_are_swept_once_old() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        for name in ["kept.parquet", "orphan.merged.parquet", "half.merged.parquet.tmp", "notes.txt"] {
            std::fs::write(path(name), b"x").unwrap();
        }
        let mut registered = seg(0, 9, 1, "1");
        registered.object_store_path = path("kept.parquet");
        let registered = vec![registered];

        assert_eq!(sweep_orphans(&registered, Duration::from_secs(3600)).await, 0, "too young to sweep");
        assert_eq!(sweep_orphans(&registered, Duration::ZERO).await, 2);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["kept.parquet", "notes.txt"]);
    }

    #[test]
    fn merged_files_sit_beside_their_sources() {
        assert_eq!(
            merged_path("/d/columnar/t/partition=0/hour=0000000005/00000000000000000000-00000000000000000009.parquet", 0, 99),
            "/d/columnar/t/partition=0/hour=0000000005/00000000000000000000-00000000000000000099.merged.parquet"
        );
        assert_eq!(merged_path("x.parquet", 1, 2), "00000000000000000001-00000000000000000002.merged.parquet");
        // A merged file written again over the same offsets gets another name.
        let merged = "/d/t/hour=5/00000000000000000000-00000000000000000099.merged.parquet";
        assert_eq!(merged_path(merged, 0, 99), merged);
        let again = rewritten_path(merged, 0, 99, 1234);
        assert_eq!(again, "/d/t/hour=5/00000000000000000000-00000000000000000099.1234.merged.parquet");
        assert!(again.ends_with(".parquet") && again != merged);
    }
}
