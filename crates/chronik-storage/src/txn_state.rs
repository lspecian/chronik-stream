//! The transactions of a partition's archived log.
//!
//! A `read_committed` consumer is told which transactions were aborted, and
//! is held back behind the ones still open. The broker learns both from the
//! log: as it is written, and at boot by replaying the WAL. A segment that is
//! archived has its WAL deleted, and the WAL no longer tells. This file keeps
//! what the archived part of the log said, per partition, in the object store
//! beside the raw segments. The indexer writes it before the WAL goes; a boot
//! loads it and replays only the WAL that is left.

use crate::canonical_record::CanonicalRecord;
use crate::object_store::errors::{ObjectStoreError, ObjectStoreResult};
use crate::object_store::ObjectStore;
use serde::{Deserialize, Serialize};

const PREFIX: &str = "txn-index/";

/// A transaction with records in the log and no end marker yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTxn {
    pub producer_id: i64,
    pub first_offset: i64,
}

/// An aborted transaction: its first record and its ABORT marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbortedTxn {
    pub producer_id: i64,
    pub first_offset: i64,
    pub last_offset: i64,
}

/// What a batch means for its producer's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnBatch {
    /// Records written inside a transaction.
    Data,
    Commit,
    Abort,
}

impl TxnBatch {
    /// `first_record_key` is the key of the batch's first record: for a control
    /// batch it holds the marker (i16 version, i16 type: 0 = ABORT, 1 = COMMIT).
    pub fn of(producer_id: i64, is_transactional: bool, is_control: bool, first_record_key: Option<&[u8]>) -> Option<Self> {
        if producer_id < 0 {
            return None;
        }
        if is_control {
            return match first_record_key.filter(|k| k.len() >= 4).map(|k| i16::from_be_bytes([k[2], k[3]])) {
                Some(1) => Some(Self::Commit),
                Some(0) => Some(Self::Abort),
                _ => None,
            };
        }
        is_transactional.then_some(Self::Data)
    }

    pub fn of_record(record: &CanonicalRecord) -> Option<Self> {
        Self::of(
            record.producer_id,
            record.is_transactional,
            record.is_control,
            record.records.first().and_then(|r| r.key.as_deref()),
        )
    }
}

/// Open and aborted transactions of the log below `through`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxnState {
    /// Batches below this offset are accounted for; applying one again does
    /// nothing.
    pub through: i64,
    pub open: Vec<OpenTxn>,
    pub aborted: Vec<AbortedTxn>,
}

impl TxnState {
    /// Account for the batch at `base_offset`.
    pub fn apply(&mut self, batch: TxnBatch, producer_id: i64, base_offset: i64) {
        if base_offset < self.through {
            return;
        }
        let open = self.open.iter().position(|t| t.producer_id == producer_id);
        match (batch, open) {
            (TxnBatch::Data, None) => self.open.push(OpenTxn { producer_id, first_offset: base_offset }),
            (TxnBatch::Data, Some(_)) => {}
            (TxnBatch::Commit, Some(i)) => {
                self.open.swap_remove(i);
            }
            (TxnBatch::Abort, Some(i)) => {
                let txn = self.open.swap_remove(i);
                self.aborted.push(AbortedTxn { producer_id, first_offset: txn.first_offset, last_offset: base_offset });
            }
            // A marker for a transaction with no records in this partition.
            (TxnBatch::Commit | TxnBatch::Abort, None) => {}
        }
    }

    /// The log now ends at `end`: forget what was above it. A transaction
    /// whose ABORT marker was cut away is open again.
    pub fn truncate(&mut self, end: i64) {
        self.open.retain(|t| t.first_offset < end);
        let mut reopened = Vec::new();
        self.aborted.retain(|t| {
            if t.first_offset >= end {
                return false;
            }
            if t.last_offset >= end {
                reopened.push(OpenTxn { producer_id: t.producer_id, first_offset: t.first_offset });
                return false;
            }
            true
        });
        for txn in reopened {
            if !self.open.iter().any(|t| t.producer_id == txn.producer_id) {
                self.open.push(txn);
            }
        }
        self.through = self.through.min(end);
    }

    /// The log now starts at `start`: aborted transactions wholly below it
    /// have no records left to drop. Returns whether any went.
    pub fn trim_below(&mut self, start: i64) -> bool {
        let before = self.aborted.len();
        self.aborted.retain(|t| t.last_offset >= start);
        self.aborted.len() != before
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty() && self.aborted.is_empty()
    }
}

fn key(topic: &str, partition: i32) -> String {
    format!("{PREFIX}{topic}/{partition}.json")
}

fn parse_key(key: &str) -> Option<(String, i32)> {
    let rest = &key[key.rfind(PREFIX)? + PREFIX.len()..];
    let (topic, file) = rest.rsplit_once('/')?;
    let partition = file.strip_suffix(".json")?.parse().ok()?;
    Some((topic.to_string(), partition))
}

/// The partition's state, `None` when its archived log held no transaction.
pub async fn load(store: &dyn ObjectStore, topic: &str, partition: i32) -> ObjectStoreResult<Option<TxnState>> {
    match store.get(&key(topic, partition)).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| ObjectStoreError::Other(format!("{}: {}", key(topic, partition), e))),
        Err(ObjectStoreError::NotFound { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn save(store: &dyn ObjectStore, topic: &str, partition: i32, state: &TxnState) -> ObjectStoreResult<()> {
    let bytes = serde_json::to_vec(state).map_err(|e| ObjectStoreError::Other(e.to_string()))?;
    store.put(&key(topic, partition), bytes.into()).await
}

/// Forget the partition's state (its topic or its copy here is gone).
pub async fn remove(store: &dyn ObjectStore, topic: &str, partition: i32) -> ObjectStoreResult<()> {
    match store.delete(&key(topic, partition)).await {
        Ok(()) | Err(ObjectStoreError::NotFound { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Forget every partition of a deleted topic. A topic created again under
/// the name must not inherit its aborted transactions.
pub async fn remove_topic(store: &dyn ObjectStore, topic: &str) -> ObjectStoreResult<()> {
    for object in store.list(&format!("{PREFIX}{topic}/")).await? {
        if let Some((_, partition)) = parse_key(&object.key) {
            remove(store, topic, partition).await?;
        }
    }
    Ok(())
}

/// Every partition with a state in the store.
pub async fn load_all(store: &dyn ObjectStore) -> ObjectStoreResult<Vec<(String, i32, TxnState)>> {
    let mut states = Vec::new();
    for object in store.list(PREFIX).await? {
        let Some((topic, partition)) = parse_key(&object.key) else { continue };
        if let Some(state) = load(store, &topic, partition).await? {
            states.push((topic, partition, state));
        }
    }
    Ok(states)
}

/// Account for a segment that is being archived: `records` are its batches,
/// in offset order. Call it once the raw segment is stored and before the WAL
/// is deleted. A partition that never saw a transaction gets no file and
/// costs nothing here.
pub async fn record_segment(
    store: &dyn ObjectStore,
    topic: &str,
    partition: i32,
    records: &[CanonicalRecord],
) -> ObjectStoreResult<()> {
    let batches: Vec<(TxnBatch, i64, i64)> = records
        .iter()
        .filter_map(|r| TxnBatch::of_record(r).map(|b| (b, r.producer_id, r.base_offset)))
        .collect();
    if batches.is_empty() {
        return Ok(());
    }
    let mut state = load(store, topic, partition).await?.unwrap_or_default();
    let before = state.clone();
    for (batch, producer_id, base_offset) in batches {
        state.apply(batch, producer_id, base_offset);
    }
    let end = records.iter().map(|r| r.last_offset() + 1).max().unwrap_or(0);
    state.through = state.through.max(end);
    if state == before {
        return Ok(());
    }
    save(store, topic, partition, &state).await
}

/// The archive was cut at `end` (a follower truncated its log, or the
/// partition is being removed when `end` is 0).
pub async fn cut(store: &dyn ObjectStore, topic: &str, partition: i32, end: i64) -> ObjectStoreResult<()> {
    if end <= 0 {
        return remove(store, topic, partition).await;
    }
    let Some(mut state) = load(store, topic, partition).await? else { return Ok(()) };
    let before = state.clone();
    state.truncate(end);
    if state == before {
        return Ok(());
    }
    save(store, topic, partition, &state).await
}

/// The log start moved to `start`.
pub async fn trim(store: &dyn ObjectStore, topic: &str, partition: i32, start: i64) -> ObjectStoreResult<()> {
    let Some(mut state) = load(store, topic, partition).await? else { return Ok(()) };
    let before = state.clone();
    state.trim_below(start);
    if state == before {
        return Ok(());
    }
    save(store, topic, partition, &state).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aborted(producer_id: i64, first_offset: i64, last_offset: i64) -> AbortedTxn {
        AbortedTxn { producer_id, first_offset, last_offset }
    }

    #[test]
    fn a_marker_key_says_commit_or_abort() {
        assert_eq!(TxnBatch::of(7, true, false, None), Some(TxnBatch::Data));
        assert_eq!(TxnBatch::of(7, true, true, Some(&[0, 0, 0, 1])), Some(TxnBatch::Commit));
        assert_eq!(TxnBatch::of(7, true, true, Some(&[0, 0, 0, 0])), Some(TxnBatch::Abort));
        assert_eq!(TxnBatch::of(7, false, false, None), None, "idempotent, not transactional");
        assert_eq!(TxnBatch::of(-1, true, false, None), None);
    }

    #[test]
    fn a_transaction_ending_in_a_later_segment_is_still_recorded() {
        // Segment 1: producer 7 writes at 10 and 14; producer 8 commits.
        let mut state = TxnState::default();
        state.apply(TxnBatch::Data, 7, 10);
        state.apply(TxnBatch::Data, 8, 12);
        state.apply(TxnBatch::Data, 7, 14);
        state.apply(TxnBatch::Commit, 8, 16);
        state.through = 20;
        assert_eq!(state.open, vec![OpenTxn { producer_id: 7, first_offset: 10 }]);
        assert!(state.aborted.is_empty());

        // Segment 2: its ABORT marker.
        state.apply(TxnBatch::Abort, 7, 25);
        assert!(state.open.is_empty());
        assert_eq!(state.aborted, vec![aborted(7, 10, 25)]);
    }

    #[test]
    fn a_segment_archived_twice_counts_once() {
        let mut state = TxnState::default();
        for _ in 0..2 {
            state.apply(TxnBatch::Data, 7, 10);
            state.apply(TxnBatch::Abort, 7, 11);
            state.through = 12;
        }
        assert_eq!(state.aborted, vec![aborted(7, 10, 11)]);
        assert!(state.open.is_empty());
    }

    #[test]
    fn a_cut_reopens_a_transaction_whose_marker_went() {
        let mut state = TxnState {
            through: 100,
            open: vec![OpenTxn { producer_id: 9, first_offset: 90 }],
            aborted: vec![aborted(7, 10, 20), aborted(8, 40, 60), aborted(6, 70, 80)],
        };
        state.truncate(50);
        assert_eq!(state.aborted, vec![aborted(7, 10, 20)]);
        assert_eq!(state.open, vec![OpenTxn { producer_id: 8, first_offset: 40 }]);
        assert_eq!(state.through, 50);
    }

    #[test]
    fn a_moved_log_start_drops_aborted_transactions_below_it() {
        let mut state = TxnState { through: 100, open: vec![], aborted: vec![aborted(7, 10, 20), aborted(8, 40, 60)] };
        state.trim_below(21);
        assert_eq!(state.aborted, vec![aborted(8, 40, 60)]);
        state.trim_below(60);
        assert_eq!(state.aborted, vec![aborted(8, 40, 60)], "its marker is still in the log");
    }

    #[test]
    fn keys_parse_back_with_any_prefix_and_dots_in_topics() {
        assert_eq!(parse_key(&key("orders.v1", 3)), Some(("orders.v1".to_string(), 3)));
        assert_eq!(parse_key("node-2/txn-index/t/0.json"), Some(("t".to_string(), 0)));
        assert_eq!(parse_key("txn-index/t/x.json"), None);
    }
}
