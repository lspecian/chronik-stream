//! Write to Parquet what the seal-time pass missed.
//!
//! The WalIndexer writes a columnar topic's records to Parquet once, when it
//! seals the WAL segment that holds them. Records archived before
//! `columnar.enabled` was set on the topic, or that a seal-time write missed,
//! have no WAL segment left; they survive in this node's archives.
//!
//! Each pass, for every columnar topic, this compares the offsets this node
//! has archived with the ranges its Parquet segments cover, reads the missing
//! ones back from the log (`FetchHandler::read_local_range`) and writes them
//! (`WalIndexer::write_parquet_records`, which skips anything a concurrent
//! seal-time write covered first).
//!
//! Parquet holds what a `read_committed` consumer is given, and each file is
//! listed with every offset read for it, so a file ends right before a record
//! that has a row (or at the end of the gap): the transaction markers and
//! aborted records after its last row belong to it, not to nothing.
//!
//! A range that yields no rows would look missing on every pass, so progress
//! is kept per partition (per process) as the offset through which every gap
//! has been written; after a restart each gap is read once more and only what
//! is still uncovered is written.
//!
//! Env: `CHRONIK_COLUMNAR_CATCHUP` (default on), `_DELAY_SECS` (120),
//! `_INTERVAL_SECS` (300), `_MAX_RECORDS` (1,000,000 per pass).

use crate::fetch_handler::FetchHandler;
use crate::vector_catchup::{archived_ranges, read_log, LogRead};
use chronik_common::metadata::traits::MetadataStore;
use chronik_storage::canonical_record::CanonicalRecord;
use chronik_storage::txn_state::CommittedView;
use chronik_storage::WalIndexer;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Records per Parquet file written by the catch-up (about one sealed WAL
/// segment's worth at the default rotation size).
const FILE_RECORDS: usize = 200_000;

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

pub fn enabled() -> bool {
    !matches!(
        std::env::var("CHRONIK_COLUMNAR_CATCHUP").ok().as_deref().map(str::trim),
        Some("false" | "0" | "off" | "no")
    )
}

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PassOutcome {
    /// Records read back from the log and written to Parquet.
    pub records: usize,
    /// Parquet files written.
    pub files: usize,
    /// Partitions with a gap still open at the end of the pass.
    pub partitions_behind: usize,
}

pub fn spawn(metadata_store: Arc<dyn MetadataStore>, wal_indexer: Arc<WalIndexer>, fetch: Arc<FetchHandler>) {
    if !enabled() {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(env_u64("CHRONIK_COLUMNAR_CATCHUP_DELAY_SECS", 120))).await;
        let interval = Duration::from_secs(env_u64("CHRONIK_COLUMNAR_CATCHUP_INTERVAL_SECS", 300).max(1));
        let budget = env_u64("CHRONIK_COLUMNAR_CATCHUP_MAX_RECORDS", 1_000_000) as usize;
        let mut done_through: HashMap<(String, i32), i64> = HashMap::new();
        loop {
            run_pass(metadata_store.as_ref(), &wal_indexer, &fetch, budget, &mut done_through).await;
            tokio::time::sleep(interval).await;
        }
    });
}

/// The parts of `archived` (inclusive ranges, any order) that `covered`
/// (merged, ascending) does not hold, above `done_through`; merged, ascending.
pub fn uncovered(archived: &[(i64, i64)], covered: &[(i64, i64)], done_through: i64) -> Vec<(i64, i64)> {
    let mut archived: Vec<(i64, i64)> = archived
        .iter()
        .map(|&(lo, hi)| (lo.max(done_through.saturating_add(1)), hi))
        .filter(|(lo, hi)| lo <= hi)
        .collect();
    archived.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (lo, hi) in archived {
        match merged.last_mut() {
            Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    let mut gaps = Vec::new();
    for (lo, hi) in merged {
        let mut next = lo;
        for &(clo, chi) in covered {
            if chi < next || clo > hi {
                continue;
            }
            if clo > next {
                gaps.push((next, clo - 1));
            }
            next = next.max(chi.saturating_add(1));
            if next > hi {
                break;
            }
        }
        if next <= hi {
            gaps.push((next, hi));
        }
    }
    gaps
}

pub async fn run_pass(
    metadata_store: &dyn MetadataStore,
    wal_indexer: &WalIndexer,
    fetch: &FetchHandler,
    budget: usize,
    done_through: &mut HashMap<(String, i32), i64>,
) -> PassOutcome {
    let mut outcome = PassOutcome::default();
    let topics = match metadata_store.list_topics().await {
        Ok(t) => t,
        Err(e) => {
            debug!("columnar catch-up: could not list topics: {}", e);
            return outcome;
        }
    };
    let live: std::collections::HashSet<&str> = topics.iter().map(|t| t.name.as_str()).collect();
    done_through.retain(|(topic, _), _| live.contains(topic.as_str()));
    for topic in topics.iter().filter(|t| t.config.is_columnar_enabled()) {
        for (partition, archived) in archived_ranges(metadata_store, wal_indexer, &topic.name).await {
            let key = (topic.name.clone(), partition);
            let done = done_through.get(&key).copied().unwrap_or(-1);
            let covered = match wal_indexer.parquet_coverage(&topic.name, partition).await {
                Ok(c) => c,
                Err(e) => {
                    debug!(topic = %topic.name, partition, "columnar catch-up: coverage unavailable: {}", e);
                    continue;
                }
            };
            let gaps = uncovered(&archived, &covered, done);
            debug!(topic = %topic.name, partition, done, gaps = ?gaps, "columnar catch-up: coverage");
            if gaps.is_empty() {
                continue;
            }
            let mut through = done;
            let mut open = false;
            for (lo, hi) in gaps {
                if outcome.records >= budget {
                    open = true;
                    break;
                }
                match catch_up_range(wal_indexer, fetch, &topic.name, partition, lo, hi, budget - outcome.records)
                    .await
                {
                    Ok(step) => {
                        outcome.records += step.records;
                        outcome.files += step.files;
                        if step.through < hi {
                            open = true;
                            break;
                        }
                        through = hi;
                    }
                    Err(e) => {
                        warn!(topic = %topic.name, partition, lo, hi, "columnar catch-up could not complete a range: {}", e);
                        open = true;
                        break;
                    }
                }
            }
            if through > done {
                done_through.insert(key, through);
            }
            if open {
                outcome.partitions_behind += 1;
            }
        }
    }
    if outcome.records > 0 || outcome.partitions_behind > 0 {
        info!(
            records = outcome.records,
            files = outcome.files,
            partitions_behind = outcome.partitions_behind,
            "columnar catch-up pass: wrote archived records Parquet was missing"
        );
    }
    outcome
}

struct Step {
    records: usize,
    files: usize,
    /// Every offset up to here was read and written (or has no rows).
    through: i64,
}

/// The batches of `pending` that make the next file, taken out of it.
///
/// At the end of the gap (`last`): all of them. Before it: those before the
/// last batch that has a row, which stays with what follows it to open the
/// next file, so that no file to come is left with only batches that have no
/// row. Empty when that leaves no row to write, unless `must_progress`: then
/// whatever has one goes, so a pass always gets somewhere.
fn take_file(
    pending: &mut Vec<CanonicalRecord>,
    view: &CommittedView,
    last: bool,
    must_progress: bool,
) -> Vec<CanonicalRecord> {
    if last {
        return std::mem::take(pending);
    }
    let cut = pending.iter().rposition(|b| view.is_visible(b)).unwrap_or(0);
    if view.any_visible(&pending[..cut]) {
        let rest = pending.split_off(cut);
        return std::mem::replace(pending, rest);
    }
    if must_progress {
        return std::mem::take(pending);
    }
    Vec::new()
}

fn records_in(batches: &[CanonicalRecord]) -> usize {
    batches.iter().map(|b| b.records.len()).sum()
}

/// Read `[lo, hi]` back from the log, at most `budget` records, and write it
/// to Parquet in files of about `FILE_RECORDS`.
async fn catch_up_range(
    wal_indexer: &WalIndexer,
    fetch: &FetchHandler,
    topic: &str,
    partition: i32,
    lo: i64,
    hi: i64,
    budget: usize,
) -> chronik_common::Result<Step> {
    // Archived offsets are below every open transaction, so one view decides
    // them all, for good.
    let view = wal_indexer.committed_view(topic, partition);
    let mut step = Step { records: 0, files: 0, through: lo - 1 };
    let mut next = lo;
    let mut pending: Vec<CanonicalRecord> = Vec::new();
    let mut pending_count = 0usize;
    loop {
        let last = next > hi;
        let finished = last || step.records + pending_count >= budget;
        if pending_count > 0 && (finished || pending_count >= FILE_RECORDS) {
            let file = take_file(&mut pending, &view, last, finished && step.records == 0);
            if let Some(file_through) = file.iter().map(|b| b.last_offset()).max() {
                let file_count = records_in(&file);
                let (bytes, _) = wal_indexer
                    .write_parquet_records(topic, partition, file)
                    .await
                    .map_err(|e| chronik_common::Error::Internal(format!("Parquet write failed: {}", e)))?;
                step.records += file_count;
                if bytes > 0 {
                    step.files += 1;
                }
                pending_count -= file_count;
                step.through = file_through;
            }
        }
        if finished {
            if last {
                step.through = hi;
            }
            return Ok(step);
        }
        // A file that is full and waits for a record with a row reads on in
        // small steps.
        let room = (budget - step.records - pending_count).min(FILE_RECORDS.saturating_sub(pending_count).max(1024));
        let LogRead { batches, count, through } = read_log(fetch, topic, partition, next, hi, room).await?;
        if through < next {
            // The log holds nothing at or after `next` (compacted, retained
            // away): nothing more to write in this gap.
            next = hi + 1;
            continue;
        }
        pending.extend(batches);
        pending_count += count;
        if pending_count == 0 {
            step.through = through;
        }
        next = through + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::{take_file, uncovered};
    use chronik_storage::canonical_record::CanonicalRecord;
    use chronik_storage::txn_state::{AbortedTxn, CommittedView};

    /// One batch of one record at `offset`: a plain one, or one of the
    /// aborted transaction of producer 7.
    fn batch(offset: i64, aborted: bool) -> CanonicalRecord {
        let mut b = CanonicalRecord {
            base_offset: offset,
            partition_leader_epoch: 0,
            producer_id: -1,
            producer_epoch: -1,
            base_sequence: -1,
            is_transactional: false,
            is_control: false,
            compression: chronik_storage::canonical_record::CompressionType::None,
            timestamp_type: chronik_storage::canonical_record::TimestampType::CreateTime,
            base_timestamp: 0,
            max_timestamp: 0,
            records: vec![chronik_storage::canonical_record::CanonicalRecordEntry {
                offset,
                timestamp: 0,
                key: None,
                value: Some(b"v".to_vec()),
                headers: vec![],
                attributes: 0,
            }],
            compressed_records_wire_bytes: None,
            original_v1_wire_format: None,
            original_v2_wire_format: None,
        };
        if aborted {
            b.producer_id = 7;
            b.is_transactional = true;
        }
        b
    }

    fn view() -> CommittedView {
        CommittedView {
            stable_end: i64::MAX,
            aborted: vec![AbortedTxn { producer_id: 7, first_offset: 0, last_offset: 1_000 }],
        }
    }

    fn offsets(batches: &[CanonicalRecord]) -> Vec<i64> {
        batches.iter().map(|b| b.base_offset).collect()
    }

    #[test]
    fn a_file_ends_right_before_the_last_record_with_a_row() {
        // 0 1 have rows, 2 has none, 3 has one, 4 has none: the file is 0..2
        // and 3 4 open the next, which then stands for 4 too.
        let mut pending = vec![batch(0, false), batch(1, false), batch(2, true), batch(3, false), batch(4, true)];
        let file = take_file(&mut pending, &view(), false, false);
        assert_eq!(offsets(&file), vec![0, 1, 2]);
        assert_eq!(offsets(&pending), vec![3, 4]);
    }

    #[test]
    fn the_end_of_a_gap_takes_everything() {
        let mut pending = vec![batch(3, false), batch(4, true)];
        let file = take_file(&mut pending, &view(), true, false);
        assert_eq!(offsets(&file), vec![3, 4]);
        assert!(pending.is_empty());
    }

    #[test]
    fn a_file_without_a_row_waits_for_one() {
        // Only the last batch has a row: nothing to write before it.
        let mut pending = vec![batch(0, true), batch(1, true), batch(2, false)];
        assert!(take_file(&mut pending, &view(), false, false).is_empty());
        assert_eq!(pending.len(), 3);
        // A pass that wrote nothing yet takes it all rather than read it again.
        let file = take_file(&mut pending, &view(), false, true);
        assert_eq!(offsets(&file), vec![0, 1, 2]);
    }

    #[test]
    fn gaps_are_archived_offsets_parquet_does_not_cover() {
        // The 10M case: only one high segment made it to Parquet.
        assert_eq!(uncovered(&[(0, 99), (100, 199), (200, 299)], &[(200, 249)], -1), vec![(0, 199), (250, 299)]);
    }

    #[test]
    fn fully_covered_has_no_gap() {
        assert!(uncovered(&[(0, 99)], &[(0, 49), (50, 99)], -1).is_empty());
        assert!(uncovered(&[(0, 99)], &[(0, 99)], -1).is_empty());
    }

    #[test]
    fn interior_holes_are_found() {
        assert_eq!(uncovered(&[(0, 99)], &[(0, 9), (20, 29), (90, 99)], -1), vec![(10, 19), (30, 89)]);
    }

    #[test]
    fn progress_hides_processed_gaps() {
        assert_eq!(uncovered(&[(0, 99)], &[(40, 49)], 59), vec![(60, 99)]);
        assert!(uncovered(&[(0, 99)], &[], 99).is_empty());
    }

    #[test]
    fn nothing_covered_means_every_archived_offset_merged() {
        assert_eq!(uncovered(&[(10, 19), (0, 9), (30, 39)], &[], -1), vec![(0, 19), (30, 39)]);
    }
}
