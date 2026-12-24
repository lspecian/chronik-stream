//! Per-partition transaction index for `read_committed` fetch (EOS layer 6).
//!
//! To serve `read_committed` correctly the broker must tell the consumer two things
//! per partition:
//!   1. the **Last Stable Offset (LSO)** — the offset up to which all transactions
//!      have completed (committed or aborted). A `read_committed` consumer never
//!      reads past the LSO, so records of an in-flight transaction stay invisible
//!      until it ends.
//!   2. the **aborted transactions** list — `(producer_id, first_offset)` pairs the
//!      consumer uses (together with the ABORT control markers in the log) to drop
//!      the aborted producer's records.
//!
//! The index is a function of the partition's log. While the broker runs it is
//! updated from each batch as it lands (produce on the leader, replication on
//! followers). At boot, and after a follower truncation, it is built again
//! from two sources: what the archived part of the log said
//! (`chronik_storage::txn_state`, written by the indexer before a segment's
//! WAL is deleted) and the WAL that is left. Up to v2.23.10 only the WAL was
//! read, so after a restart the aborted transactions of archived records were
//! forgotten and their records were served to `read_committed` consumers.

use chronik_storage::txn_state::{TxnBatch, TxnState};
use dashmap::DashMap;

pub use chronik_storage::txn_state::AbortedTxn;

/// Shared, lock-free-per-partition transaction index.
#[derive(Default)]
pub struct TransactionIndex {
    partitions: DashMap<(String, i32), TxnState>,
}

impl TransactionIndex {
    pub fn new() -> Self {
        Self { partitions: DashMap::new() }
    }

    /// A transactional (non-control) data batch landed at `base_offset`. Records the
    /// first offset of this producer's transaction on the partition (idempotent —
    /// only the first batch of a transaction sets the first offset).
    pub fn on_transactional_produce(&self, topic: &str, partition: i32, producer_id: i64, base_offset: i64) {
        self.apply(topic, partition, TxnBatch::Data, producer_id, base_offset);
    }

    /// A COMMIT marker was written: the transaction's records are now stable.
    pub fn on_commit(&self, topic: &str, partition: i32, producer_id: i64, marker_offset: i64) {
        self.apply(topic, partition, TxnBatch::Commit, producer_id, marker_offset);
    }

    /// An ABORT marker was written: close the transaction and remember it so
    /// `read_committed` consumers can drop its records.
    pub fn on_abort(&self, topic: &str, partition: i32, producer_id: i64, marker_offset: i64) {
        self.apply(topic, partition, TxnBatch::Abort, producer_id, marker_offset);
    }

    fn apply(&self, topic: &str, partition: i32, batch: TxnBatch, producer_id: i64, base_offset: i64) {
        // A marker for a partition with no state has nothing to close.
        if batch != TxnBatch::Data && !self.partitions.contains_key(&(topic.to_string(), partition)) {
            return;
        }
        self.partitions
            .entry((topic.to_string(), partition))
            .or_default()
            .apply(batch, producer_id, base_offset);
    }

    /// Apply one batch's effect on the index as it lands in *this node's* copy of
    /// the partition log, from the batch's CanonicalRecord-level attributes.
    ///
    /// This is the log-derived update. It is called on the leader (produce path) and
    /// on followers (replication apply) so the index is a deterministic function of
    /// the replicated log — NOT of which node happened to run the EndTxn RPC. In a
    /// cluster the transaction coordinator and a partition's leader are often
    /// different nodes; updating the index from an RPC handler on the coordinator
    /// left the leader's (and followers') index stale, so `read_committed` on the
    /// leader saw a stuck LSO / leaked aborts. Driving it from the log fixes that.
    ///
    /// `first_record_key` is the key of the batch's first record — for a control
    /// batch it encodes the marker type (i16 version, i16 type: 0 = ABORT,
    /// 1 = COMMIT). Non-transactional / non-producer batches are ignored.
    #[allow(clippy::too_many_arguments)] // one argument per record-batch header field it reads
    pub fn apply_log_batch(
        &self,
        topic: &str,
        partition: i32,
        producer_id: i64,
        is_transactional: bool,
        is_control: bool,
        first_record_key: Option<&[u8]>,
        base_offset: i64,
    ) {
        if let Some(batch) = TxnBatch::of(producer_id, is_transactional, is_control, first_record_key) {
            self.apply(topic, partition, batch, producer_id, base_offset);
        }
    }

    /// A batch read back from the WAL (boot, truncation). One the index
    /// already accounts for (below what [`Self::seed`] loaded) does nothing.
    pub fn apply_wal_record(&self, topic: &str, partition: i32, record: &chronik_wal::record::WalRecord) {
        let chronik_wal::record::WalRecord::V2 { flags, canonical_data, .. } = record;
        // A Kafka batch says in its attributes (bytes 21..23: 0x10
        // transactional, 0x20 control) whether it matters here, so the rest
        // are skipped without decoding them.
        if flags & chronik_wal::WAL_FLAG_KAFKA_BATCH != 0
            && canonical_data.get(22).is_some_and(|attrs| attrs & 0x30 == 0)
        {
            return;
        }
        let Ok(canonical) = chronik_storage::CanonicalRecord::from_wal_payload(*flags, canonical_data) else {
            return;
        };
        if let Some(batch) = TxnBatch::of_record(&canonical) {
            self.apply(topic, partition, batch, canonical.producer_id, canonical.base_offset);
        }
    }

    /// Start the partition from what its archived log said, replacing what
    /// the index held for it.
    pub fn seed(&self, topic: &str, partition: i32, archived: Option<TxnState>) {
        let key = (topic.to_string(), partition);
        match archived {
            Some(state) => {
                self.partitions.insert(key, state);
            }
            None => {
                self.partitions.remove(&key);
            }
        }
    }

    /// The partition's log now starts at `start`: aborted transactions wholly
    /// below it have nothing left to drop. Returns whether any went.
    pub fn trim_below(&self, topic: &str, partition: i32, start: i64) -> bool {
        match self.partitions.get_mut(&(topic.to_string(), partition)) {
            Some(mut state) => state.trim_below(start),
            None => false,
        }
    }

    pub fn forget_partition(&self, topic: &str, partition: i32) {
        self.partitions.remove(&(topic.to_string(), partition));
    }

    pub fn forget_topic(&self, topic: &str) {
        self.partitions.retain(|key, _| key.0 != topic);
    }

    /// The Last Stable Offset for a partition given its current high watermark.
    /// If any transaction is open, the LSO is the lowest open first-offset; otherwise
    /// it is the high watermark (everything is stable).
    pub fn last_stable_offset(&self, topic: &str, partition: i32, high_watermark: i64) -> i64 {
        match self.partitions.get(&(topic.to_string(), partition)) {
            Some(state) => state.open.iter().map(|t| t.first_offset).min().unwrap_or(high_watermark),
            None => high_watermark,
        }
    }

    /// Aborted transactions with records in `[from, upper)`: those a fetch
    /// from `from` bounded by `upper` has to report. One that ended before
    /// `from` has no record left in that range.
    pub fn aborted_in(&self, topic: &str, partition: i32, from: i64, upper: i64) -> Vec<AbortedTxn> {
        match self.partitions.get(&(topic.to_string(), partition)) {
            Some(state) => state
                .aborted
                .iter()
                .copied()
                .filter(|a| a.first_offset < upper && a.last_offset >= from)
                .collect(),
            None => Vec::new(),
        }
    }

    /// Aborted transactions whose first offset is below `upper`.
    pub fn aborted_below(&self, topic: &str, partition: i32, upper: i64) -> Vec<AbortedTxn> {
        self.aborted_in(topic, partition, 0, upper)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronik_storage::txn_state::OpenTxn;

    #[test]
    fn lso_reflects_open_transactions() {
        let idx = TransactionIndex::new();
        // No transactions: LSO = HWM.
        assert_eq!(idx.last_stable_offset("t", 0, 100), 100);

        // Producer 5 opens a txn at offset 10.
        idx.on_transactional_produce("t", 0, 5, 10);
        assert_eq!(idx.last_stable_offset("t", 0, 100), 10, "LSO capped at open txn's first offset");

        // Another producer opens later; LSO stays at the lowest.
        idx.on_transactional_produce("t", 0, 6, 40);
        assert_eq!(idx.last_stable_offset("t", 0, 100), 10);

        // Commit 5: LSO advances to the next open txn (40).
        idx.on_commit("t", 0, 5, 50);
        assert_eq!(idx.last_stable_offset("t", 0, 100), 40);

        // Commit 6: nothing open, LSO = HWM.
        idx.on_commit("t", 0, 6, 51);
        assert_eq!(idx.last_stable_offset("t", 0, 100), 100);
    }

    #[test]
    fn aborted_transactions_are_recorded_and_filtered_by_offset() {
        let idx = TransactionIndex::new();
        idx.on_transactional_produce("t", 0, 7, 20);
        idx.on_abort("t", 0, 7, 30);
        // After abort, the txn is closed (LSO = HWM) but recorded as aborted.
        assert_eq!(idx.last_stable_offset("t", 0, 100), 100);
        let ab = idx.aborted_below("t", 0, 100);
        assert_eq!(ab.len(), 1);
        assert_eq!(ab[0].producer_id, 7);
        assert_eq!(ab[0].first_offset, 20);
        // A fetch that ends before the aborted txn's first offset must not list it.
        assert!(idx.aborted_below("t", 0, 15).is_empty());
    }

    #[test]
    fn commit_does_not_record_as_aborted() {
        let idx = TransactionIndex::new();
        idx.on_transactional_produce("t", 0, 8, 5);
        idx.on_commit("t", 0, 8, 6);
        assert!(idx.aborted_below("t", 0, 1000).is_empty());
    }

    #[test]
    fn a_fetch_is_told_only_the_aborts_that_reach_into_its_range() {
        let idx = TransactionIndex::new();
        idx.on_transactional_produce("t", 0, 7, 20);
        idx.on_abort("t", 0, 7, 30);
        idx.on_transactional_produce("t", 0, 8, 60);
        idx.on_abort("t", 0, 8, 70);
        let first_offsets = |from, upper| -> Vec<i64> {
            idx.aborted_in("t", 0, from, upper).iter().map(|a| a.first_offset).collect()
        };
        assert_eq!(first_offsets(0, 100), vec![20, 60]);
        assert_eq!(first_offsets(25, 100), vec![20, 60], "a fetch from inside the transaction still needs it");
        assert_eq!(first_offsets(31, 100), vec![60], "the first ended before this fetch starts");
        assert_eq!(first_offsets(31, 60), Vec::<i64>::new());
    }

    #[test]
    fn a_boot_continues_from_what_the_archived_log_said() {
        let idx = TransactionIndex::new();
        // Archived: producer 7 aborted at 10..=20, producer 8 open since 30.
        idx.seed("t", 0, Some(TxnState {
            through: 40,
            open: vec![OpenTxn { producer_id: 8, first_offset: 30 }],
            aborted: vec![AbortedTxn { producer_id: 7, first_offset: 10, last_offset: 20 }],
        }));
        assert_eq!(idx.last_stable_offset("t", 0, 100), 30);
        // A WAL segment kept for followers holds batches the archive counted.
        idx.on_transactional_produce("t", 0, 7, 10);
        idx.on_abort("t", 0, 7, 20);
        assert_eq!(idx.aborted_below("t", 0, 100).len(), 1, "not counted twice");
        // The WAL that is left: producer 8's ABORT marker.
        idx.on_abort("t", 0, 8, 45);
        assert_eq!(idx.last_stable_offset("t", 0, 100), 100);
        assert_eq!(idx.aborted_below("t", 0, 100).len(), 2);
    }

    #[test]
    fn a_marker_alone_creates_no_state() {
        let idx = TransactionIndex::new();
        idx.on_commit("t", 0, 5, 10);
        idx.on_abort("t", 0, 5, 11);
        assert!(idx.partitions.is_empty());
    }
}
