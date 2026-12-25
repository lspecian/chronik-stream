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
use chronik_common::txn::Fate;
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

/// Where an idempotent or transactional producer stands in a partition: the
/// epoch and the last sequence of its newest batch there, as the leader
/// accepted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerSeq {
    pub producer_id: i64,
    pub epoch: i16,
    pub last_sequence: i32,
    /// Offset of that batch's last record.
    pub last_offset: i64,
    /// That batch's newest record time, for [`PRODUCER_EXPIRY_MS`].
    pub last_timestamp: i64,
}

/// A producer with no batch in a partition for this long (record time,
/// against the partition's newest) is forgotten there, so the state does not
/// grow with every producer that ever wrote. Kafka's
/// `transactional.id.expiration.ms` default.
pub const PRODUCER_EXPIRY_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Open and aborted transactions of the log below `through`, and where each
/// producer stands there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxnState {
    /// Batches below this offset are accounted for; applying one again does
    /// nothing.
    pub through: i64,
    pub open: Vec<OpenTxn>,
    pub aborted: Vec<AbortedTxn>,
    /// The producers' sequences. Without them a broker knew a producer only
    /// from the WAL: once a quiet partition's WAL was archived, a restarted
    /// broker leading it refused the producer's next batch as out of order
    /// (#289), which a librdkafka producer takes as fatal.
    #[serde(default)]
    pub producers: Vec<ProducerSeq>,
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
        // A producer whose newest batch was cut away: its sequence before
        // that batch is not kept, so it is forgotten here; the WAL replay
        // after a truncation reads what the log still holds of it.
        self.producers.retain(|p| p.last_offset < end);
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
        self.open.is_empty() && self.aborted.is_empty() && self.producers.is_empty()
    }

    /// Account for a data batch of an idempotent or transactional producer
    /// (`base_sequence` >= 0; markers are outside the sequence space): the
    /// rules a leader applies when it accepts one. A batch of an older epoch
    /// changes nothing; a newer epoch starts the producer over.
    pub fn apply_sequenced(&mut self, record: &CanonicalRecord) {
        if record.producer_id < 0 || record.base_sequence < 0 || record.is_control || record.records.is_empty() {
            return;
        }
        if record.base_offset < self.through {
            return;
        }
        let last_sequence = record.base_sequence.wrapping_add(record.records.len() as i32 - 1);
        let seq = ProducerSeq {
            producer_id: record.producer_id,
            epoch: record.producer_epoch,
            last_sequence,
            last_offset: record.last_offset(),
            last_timestamp: record.max_timestamp,
        };
        match self.producers.iter_mut().find(|p| p.producer_id == record.producer_id) {
            Some(p) if record.producer_epoch < p.epoch => {}
            Some(p) => *p = seq,
            None => self.producers.push(seq),
        }
    }

    /// Forget producers with no batch for [`PRODUCER_EXPIRY_MS`] before the
    /// newest one's.
    fn expire_producers(&mut self) {
        let Some(newest) = self.producers.iter().map(|p| p.last_timestamp).max() else { return };
        self.producers.retain(|p| p.last_timestamp >= newest.saturating_sub(PRODUCER_EXPIRY_MS));
    }
}

/// What a `read_committed` consumer is given of a partition, as its log says
/// at one moment: nothing at or above the last stable offset, no transaction
/// marker, no record of an aborted transaction. The stores search and SQL
/// answer from hold exactly that.
///
/// A fate once [`Fate::Visible`] or [`Fate::Hidden`] never changes (short of
/// a truncation of the log), so a view taken earlier only ever decides less.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedView {
    /// The last stable offset: the first offset of the oldest open
    /// transaction, `i64::MAX` without one.
    pub stable_end: i64,
    pub aborted: Vec<AbortedTxn>,
}

impl Default for CommittedView {
    fn default() -> Self {
        Self::all()
    }
}

/// See [`CommittedView`]; `offset` is any offset of the batch.
fn fate_at(
    stable_end: i64,
    aborted: &[AbortedTxn],
    producer_id: i64,
    is_transactional: bool,
    is_control: bool,
    offset: i64,
) -> Fate {
    if offset >= stable_end {
        return Fate::Undecided;
    }
    if is_control {
        return Fate::Hidden;
    }
    let in_aborted = is_transactional
        && aborted
            .iter()
            .any(|t| t.producer_id == producer_id && t.first_offset <= offset && offset <= t.last_offset);
    if in_aborted {
        Fate::Hidden
    } else {
        Fate::Visible
    }
}

impl CommittedView {
    /// A partition without transactions: everything but markers is visible.
    pub fn all() -> Self {
        Self { stable_end: i64::MAX, aborted: Vec::new() }
    }

    /// The fate of a batch with these header fields; `offset` is any of its
    /// offsets.
    pub fn fate_at(&self, producer_id: i64, is_transactional: bool, is_control: bool, offset: i64) -> Fate {
        fate_at(self.stable_end, &self.aborted, producer_id, is_transactional, is_control, offset)
    }

    pub fn fate(&self, batch: &CanonicalRecord) -> Fate {
        let offset = batch.records.first().map_or(batch.base_offset, |r| r.offset);
        self.fate_at(batch.producer_id, batch.is_transactional, batch.is_control, offset)
    }

    /// Whether every batch is decided (none at or above the last stable
    /// offset).
    pub fn decides(&self, batches: &[CanonicalRecord]) -> bool {
        batches.iter().all(|b| self.fate(b) != Fate::Undecided)
    }

    pub fn is_visible(&self, batch: &CanonicalRecord) -> bool {
        self.fate(batch) == Fate::Visible
    }

    /// The batches a consumer is given, in their order.
    pub fn visible(&self, batches: &[CanonicalRecord]) -> Vec<CanonicalRecord> {
        batches.iter().filter(|b| self.is_visible(b)).cloned().collect()
    }

    /// [`Self::visible`] in place.
    pub fn retain_visible(&self, batches: &mut Vec<CanonicalRecord>) {
        batches.retain(|b| self.is_visible(b));
    }

    /// Whether a consumer is given any of them.
    pub fn any_visible(&self, batches: &[CanonicalRecord]) -> bool {
        batches.iter().any(|b| self.is_visible(b))
    }
}

/// The transaction fields of a WAL payload's batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchHeader {
    pub producer_id: i64,
    pub is_transactional: bool,
    pub is_control: bool,
    pub base_offset: i64,
}

impl BatchHeader {
    /// Read from a V2 WAL payload (`flags`, `canonical_data`). A Kafka v2
    /// batch says it in its header, so nothing is decoded; `None` for a
    /// payload that cannot be read.
    pub fn of_wal_payload(flags: u8, data: &[u8]) -> Option<Self> {
        const HEADER: usize = 61;
        let v2 = flags & chronik_wal::WAL_FLAG_KAFKA_BATCH != 0 && data.len() >= HEADER && data[16] == 2;
        if v2 {
            let field = |at: usize| i64::from_be_bytes(data[at..at + 8].try_into().unwrap_or_default());
            let attributes = u16::from_be_bytes([data[21], data[22]]);
            return Some(Self {
                producer_id: field(43),
                is_transactional: attributes & 0x10 != 0,
                is_control: attributes & 0x20 != 0,
                base_offset: field(0),
            });
        }
        let batch = CanonicalRecord::from_wal_payload(flags, data).ok()?;
        Some(Self {
            producer_id: batch.producer_id,
            is_transactional: batch.is_transactional,
            is_control: batch.is_control,
            base_offset: batch.base_offset,
        })
    }
}

impl TxnState {
    /// The partition as a `read_committed` consumer sees it now.
    pub fn view(&self) -> CommittedView {
        CommittedView { stable_end: self.stable_end(), aborted: self.aborted.clone() }
    }

    /// The last stable offset, `i64::MAX` when no transaction is open.
    pub fn stable_end(&self) -> i64 {
        self.open.iter().map(|t| t.first_offset).min().unwrap_or(i64::MAX)
    }

    /// [`CommittedView::fate_at`] without copying the state.
    pub fn fate_at(&self, producer_id: i64, is_transactional: bool, is_control: bool, offset: i64) -> Fate {
        fate_at(self.stable_end(), &self.aborted, producer_id, is_transactional, is_control, offset)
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
    let sequenced = |r: &&CanonicalRecord| r.producer_id >= 0 && r.base_sequence >= 0 && !r.is_control;
    if !records.iter().any(|r| TxnBatch::of_record(r).is_some() || sequenced(&r)) {
        return Ok(());
    }
    let mut state = load(store, topic, partition).await?.unwrap_or_default();
    let before = state.clone();
    for record in records {
        state.apply_sequenced(record);
        if let Some(batch) = TxnBatch::of_record(record) {
            state.apply(batch, record.producer_id, record.base_offset);
        }
    }
    state.expire_producers();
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

    /// `n` records from `base` of an idempotent producer at `epoch`, first
    /// sequence `seq`, written at `time` ms.
    fn idem(base: i64, n: i64, producer_id: i64, epoch: i16, seq: i32, time: i64) -> CanonicalRecord {
        CanonicalRecord {
            base_offset: base,
            partition_leader_epoch: 0,
            producer_id,
            producer_epoch: epoch,
            base_sequence: seq,
            is_transactional: false,
            is_control: false,
            compression: crate::canonical_record::CompressionType::None,
            timestamp_type: crate::canonical_record::TimestampType::CreateTime,
            base_timestamp: time,
            max_timestamp: time,
            records: (base..base + n)
                .map(|o| crate::canonical_record::CanonicalRecordEntry {
                    offset: o,
                    timestamp: time,
                    key: None,
                    value: Some(b"v".to_vec()),
                    headers: vec![],
                    attributes: 0,
                })
                .collect(),
            compressed_records_wire_bytes: None,
            original_v1_wire_format: None,
            original_v2_wire_format: None,
        }
    }

    fn seqs(state: &TxnState) -> Vec<(i64, i16, i32)> {
        let mut v: Vec<_> = state.producers.iter().map(|p| (p.producer_id, p.epoch, p.last_sequence)).collect();
        v.sort();
        v
    }

    #[test]
    fn a_producer_s_last_sequence_is_kept_per_partition() {
        let mut state = TxnState::default();
        state.apply_sequenced(&idem(0, 3, 1, 0, 0, 1_000));
        state.apply_sequenced(&idem(3, 2, 1, 0, 3, 2_000));
        state.apply_sequenced(&idem(5, 4, 2, 0, 0, 2_000));
        assert_eq!(seqs(&state), vec![(1, 0, 4), (2, 0, 3)]);
        state.apply_sequenced(&idem(9, 1, 1, 1, 0, 3_000));
        assert_eq!(seqs(&state), vec![(1, 1, 0), (2, 0, 3)], "a new epoch starts the producer over");
        state.apply_sequenced(&idem(10, 5, 1, 0, 5, 3_000));
        assert_eq!(seqs(&state), vec![(1, 1, 0), (2, 0, 3)], "an older epoch's batch changes nothing");
        state.apply_sequenced(&idem(11, 2, -1, -1, -1, 3_000));
        assert_eq!(state.producers.len(), 2, "a plain producer has no sequence");
    }

    #[test]
    fn a_producer_cut_away_or_idle_for_a_week_is_forgotten() {
        let mut state = TxnState::default();
        state.apply_sequenced(&idem(0, 3, 1, 0, 0, 1_000));
        state.apply_sequenced(&idem(3, 3, 2, 0, 0, 1_000));
        state.truncate(4);
        assert_eq!(seqs(&state), vec![(1, 0, 2)], "producer 2's newest batch was cut away");
        state.apply_sequenced(&idem(4, 1, 3, 0, 0, 1_000 + PRODUCER_EXPIRY_MS + 1));
        state.expire_producers();
        assert_eq!(seqs(&state), vec![(3, 0, 0)]);
    }

    #[tokio::test]
    async fn archiving_a_segment_stores_where_its_producers_stand() {
        use crate::object_store::{LocalBackend, ObjectStoreConfig, StorageBackend};
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBackend::new(ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.path().to_string_lossy().to_string() },
            ..Default::default()
        })
        .await
        .unwrap();
        // No transaction at all: idempotent batches alone are stored too.
        record_segment(&store, "t", 2, &[idem(0, 3, 1, 0, 0, 1_000), idem(3, 1, 1, 0, 3, 1_000)]).await.unwrap();
        let state = load(&store, "t", 2).await.unwrap().expect("a state for the partition");
        assert_eq!(seqs(&state), vec![(1, 0, 3)]);
        assert_eq!(state.through, 4);
        // The same segment again (a re-archive) changes nothing.
        record_segment(&store, "t", 2, &[idem(0, 3, 1, 0, 0, 1_000)]).await.unwrap();
        assert_eq!(seqs(&load(&store, "t", 2).await.unwrap().unwrap()), vec![(1, 0, 3)]);
        // A segment of plain records writes nothing.
        record_segment(&store, "t", 5, &[idem(0, 3, -1, -1, -1, 1_000)]).await.unwrap();
        assert!(load(&store, "t", 5).await.unwrap().is_none());
    }

    #[test]
    fn a_view_gives_what_a_read_committed_consumer_reads() {
        let state = TxnState {
            through: 0,
            open: vec![OpenTxn { producer_id: 9, first_offset: 50 }, OpenTxn { producer_id: 5, first_offset: 70 }],
            aborted: vec![aborted(7, 10, 20)],
            ..Default::default()
        };
        let view = state.view();
        assert_eq!(view.stable_end, 50, "the first offset of the oldest open transaction");
        assert_eq!(view.fate_at(-1, false, false, 5), Fate::Visible, "a record of no transaction");
        assert_eq!(view.fate_at(7, true, false, 15), Fate::Hidden, "a record of the aborted transaction");
        assert_eq!(view.fate_at(8, true, false, 15), Fate::Visible, "another producer's, among them: committed");
        assert_eq!(view.fate_at(7, false, false, 15), Fate::Visible, "the producer's records outside a transaction");
        assert_eq!(view.fate_at(7, true, false, 30), Fate::Visible, "its next transaction, committed");
        assert_eq!(view.fate_at(7, true, true, 20), Fate::Hidden, "a marker");
        assert_eq!(view.fate_at(8, true, true, 31), Fate::Hidden, "a COMMIT marker too");
        assert_eq!(view.fate_at(-1, false, false, 50), Fate::Undecided, "at the last stable offset");
        assert_eq!(view.fate_at(-1, false, false, 60), Fate::Undecided, "a plain record behind an open transaction");
        assert_eq!(view.fate_at(8, true, true, 60), Fate::Undecided, "a marker behind it");
        // The state answers as its view does.
        assert_eq!(state.fate_at(7, true, false, 15), Fate::Hidden);
        assert_eq!(state.fate_at(-1, false, false, 60), Fate::Undecided);
    }

    #[test]
    fn without_an_open_transaction_everything_is_decided() {
        let state = TxnState { through: 0, aborted: vec![aborted(7, 10, 20)], ..Default::default() };
        assert_eq!(state.stable_end(), i64::MAX);
        assert_eq!(state.fate_at(-1, false, false, i64::MAX - 1), Fate::Visible);
        assert_eq!(CommittedView::all().fate_at(7, true, false, 15), Fate::Visible);
        assert_eq!(CommittedView::all().fate_at(7, true, true, 15), Fate::Hidden, "markers are never shown");
    }

    #[test]
    fn a_batch_says_its_transaction_in_its_wal_payload() {
        use crate::kafka_records::{CompressionType, KafkaRecordBatch};
        // A Kafka batch, as produce writes it: read from its header bytes.
        let mut wire = KafkaRecordBatch::new(40, 1_700_000_000_000, 7, 0, 0, CompressionType::None, true);
        wire.add_record(None, Some(bytes::Bytes::from_static(b"v")), vec![], 1_700_000_000_000);
        let payload = CanonicalRecord::from_kafka_batch(&wire.encode().unwrap()).unwrap().to_wal_payload().unwrap();
        assert_ne!(payload.flags & chronik_wal::WAL_FLAG_KAFKA_BATCH, 0);
        assert_eq!(
            BatchHeader::of_wal_payload(payload.flags, &payload.data),
            Some(BatchHeader { producer_id: 7, is_transactional: true, is_control: false, base_offset: 40 })
        );
        // The same batch as a decoded record (no wire bytes kept).
        let mut decoded = CanonicalRecord::from_kafka_batch(&wire.encode().unwrap()).unwrap();
        decoded.original_v2_wire_format = None;
        decoded.is_control = true;
        let payload = decoded.to_wal_payload().unwrap();
        assert_eq!(payload.flags & chronik_wal::WAL_FLAG_KAFKA_BATCH, 0);
        assert_eq!(
            BatchHeader::of_wal_payload(payload.flags, &payload.data),
            Some(BatchHeader { producer_id: 7, is_transactional: true, is_control: true, base_offset: 40 })
        );
        assert_eq!(BatchHeader::of_wal_payload(0, b"junk"), None);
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
            ..Default::default()
        };
        state.truncate(50);
        assert_eq!(state.aborted, vec![aborted(7, 10, 20)]);
        assert_eq!(state.open, vec![OpenTxn { producer_id: 8, first_offset: 40 }]);
        assert_eq!(state.through, 50);
    }

    #[test]
    fn a_moved_log_start_drops_aborted_transactions_below_it() {
        let mut state = TxnState { through: 100, aborted: vec![aborted(7, 10, 20), aborted(8, 40, 60)], ..Default::default() };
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
