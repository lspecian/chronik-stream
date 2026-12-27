//! Search and vector search are shown what a `read_committed` consumer is
//! given, also of the newest records.
//!
//! Produce hands every batch of a searchable or vector topic to the hot
//! indexes right after its WAL write. What becomes of a batch is not always
//! known then: a record of a transaction counts once the transaction commits
//! and never if it aborts, and every record written while a transaction is
//! open, in it or not, lies at or above the last stable offset, which a
//! consumer does not read past. So a batch goes on at once when the
//! partition's transaction index (`TransactionIndex`, kept from the log)
//! says it is visible, is dropped when it is a transaction marker or belongs
//! to an aborted transaction, and waits here while a transaction that began
//! at or below it is open. Batches that wait go on, in offset order, when the
//! marker that decides them is written.
//!
//! The archives are filtered the same way where they are built
//! (`chronik_storage::wal_indexer`), and the SQL hot buffer where it reads
//! the log (`chronik_columnar::hot_buffer`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chronik_columnar::hot_vector_batcher::{MicroBatcherHandle, PendingEmbed};
use chronik_common::metadata::traits::MetadataStore;
use chronik_common::txn::Fate;
use chronik_search::hot_text_index::{HotDoc, HotTextIndex, HotTicket};
use chronik_storage::canonical_record::CanonicalRecord;
use dashmap::DashMap;
use tracing::debug;

use crate::transaction_index::TransactionIndex;

/// Records of one partition that may wait when there is no hot text index to
/// say how many it holds.
const DEFAULT_MOST_WAITING: usize = 1_000_000;
/// How often batches that wait are looked at without a marker having been
/// written here (leadership moved, a log cut).
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// What decides a batch's fate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batch {
    pub producer_id: i64,
    pub is_transactional: bool,
    pub is_control: bool,
    pub first_offset: i64,
    pub last_offset: i64,
    pub records: usize,
}

type Key = (String, i32);

struct Waiting<T> {
    /// By first offset.
    batches: BTreeMap<i64, (Batch, T)>,
    records: usize,
}

impl<T> Default for Waiting<T> {
    fn default() -> Self {
        Self { batches: BTreeMap::new(), records: 0 }
    }
}

/// What became of a batch offered to the [`Gate`].
#[derive(Debug, PartialEq)]
pub enum Offered<T> {
    /// Its fate is known ([`Fate::Visible`] or [`Fate::Hidden`]).
    Decided(Fate, T),
    /// It waits; [`Gate::decided`] returns it later.
    Waits,
    /// It would have to wait, and too much does already.
    Full(T),
}

/// The batches of each partition whose fate is not known yet, with what is
/// to be done with them (`T`).
pub struct Gate<T> {
    waiting: DashMap<Key, Arc<Mutex<Waiting<T>>>>,
}

impl<T> Default for Gate<T> {
    fn default() -> Self {
        Self { waiting: DashMap::new() }
    }
}

impl<T> Gate<T> {
    /// Offer a batch. `fate` reads the batch's fate now; it is asked again
    /// with the partition locked before the batch is made to wait, so a
    /// batch never starts waiting after [`Self::decided`] looked for it on
    /// behalf of the marker that decided it.
    pub fn offer(&self, topic: &str, partition: i32, batch: Batch, payload: T, most: usize, fate: impl Fn() -> Fate) -> Offered<T> {
        // Without a lock: almost every batch is decided when it arrives.
        match fate() {
            Fate::Undecided => {}
            decided => return Offered::Decided(decided, payload),
        }
        let slot = self.waiting.entry((topic.to_string(), partition)).or_default().clone();
        let mut waiting = slot.lock().unwrap_or_else(|e| e.into_inner());
        match fate() {
            Fate::Undecided => {}
            decided => return Offered::Decided(decided, payload),
        }
        if waiting.records + batch.records > most {
            return Offered::Full(payload);
        }
        waiting.records += batch.records;
        waiting.batches.insert(batch.first_offset, (batch, payload));
        Offered::Waits
    }

    /// The partition's waiting batches whose fate is known now, lowest
    /// offset first, taken out. It stops at the first that still waits:
    /// nothing above an undecided batch is decided.
    pub fn decided(&self, topic: &str, partition: i32, fate: impl Fn(&Batch) -> Fate) -> Vec<(Fate, Batch, T)> {
        let Some(slot) = self.waiting.get(&(topic.to_string(), partition)).map(|e| e.clone()) else {
            return Vec::new();
        };
        let mut waiting = slot.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while let Some(entry) = waiting.batches.first_entry() {
            let decided = match fate(&entry.get().0) {
                Fate::Undecided => break,
                decided => decided,
            };
            let (batch, payload) = entry.remove();
            waiting.records -= batch.records;
            out.push((decided, batch, payload));
        }
        out
    }

    /// The partition's log was cut at `end`: what waited at or above it is
    /// gone. Returns how many batches went.
    pub fn truncate(&self, topic: &str, partition: i32, end: i64) -> usize {
        let Some(slot) = self.waiting.get(&(topic.to_string(), partition)).map(|e| e.clone()) else {
            return 0;
        };
        let mut waiting = slot.lock().unwrap_or_else(|e| e.into_inner());
        let cut = waiting.batches.split_off(&end);
        waiting.records -= cut.values().map(|(b, _)| b.records).sum::<usize>();
        cut.len()
    }

    pub fn forget_partition(&self, topic: &str, partition: i32) {
        self.waiting.remove(&(topic.to_string(), partition));
    }

    pub fn forget_topic(&self, topic: &str) {
        self.waiting.retain(|(t, _), _| t != topic);
    }

    /// Records of the partition that wait.
    #[cfg(test)]
    pub fn waiting_records(&self, topic: &str, partition: i32) -> usize {
        self.waiting
            .get(&(topic.to_string(), partition))
            .map_or(0, |slot| slot.lock().unwrap_or_else(|e| e.into_inner()).records)
    }

    /// Partitions with a batch that waits.
    fn waiting_partitions(&self) -> Vec<Key> {
        self.waiting
            .iter()
            .filter(|e| !e.value().lock().unwrap_or_else(|e| e.into_inner()).batches.is_empty())
            .map(|e| e.key().clone())
            .collect()
    }
}

/// A batch's copies for the hot indexes.
pub struct Shadow {
    /// For the hot text index: the batch and its place in the order the
    /// partition's batches are added in. A ticket dropped holds nothing up.
    pub text: Option<(CanonicalRecord, HotTicket)>,
    /// For the hot vector index.
    pub vectors: Vec<PendingEmbed>,
}

/// The way from produce to the hot text and hot vector indexes (see the
/// module docs).
pub struct HotShadows {
    txn: Arc<TransactionIndex>,
    metadata_store: Arc<dyn MetadataStore>,
    hot_text: OnceLock<Arc<HotTextIndex>>,
    hot_vectors: OnceLock<Arc<OnceLock<MicroBatcherHandle>>>,
    gate: Gate<Shadow>,
    sweeping: AtomicBool,
}

impl HotShadows {
    pub fn new(txn: Arc<TransactionIndex>, metadata_store: Arc<dyn MetadataStore>) -> Self {
        Self {
            txn,
            metadata_store,
            hot_text: OnceLock::new(),
            hot_vectors: OnceLock::new(),
            gate: Gate::default(),
            sweeping: AtomicBool::new(false),
        }
    }

    pub fn set_hot_text(&self, index: Arc<HotTextIndex>) {
        let _ = self.hot_text.set(index);
    }

    pub fn set_hot_vectors(&self, slot: Arc<OnceLock<MicroBatcherHandle>>) {
        let _ = self.hot_vectors.set(slot);
    }

    fn fate(&self, topic: &str, partition: i32, batch: &Batch) -> Fate {
        self.txn.fate_at(topic, partition, batch.producer_id, batch.is_transactional, batch.is_control, batch.first_offset)
    }

    /// Hand a batch on its way to the hot indexes: at once, never, or when
    /// the transactions it waits for have ended. Never blocks.
    pub fn offer(self: &Arc<Self>, topic: &str, partition: i32, batch: Batch, shadow: Shadow) {
        let most = self.hot_text.get().map_or(DEFAULT_MOST_WAITING, |hot| hot.hard_max_docs());
        match self.gate.offer(topic, partition, batch, shadow, most, || self.fate(topic, partition, &batch)) {
            Offered::Decided(fate, shadow) => self.pass(topic, partition, &batch, fate, shadow),
            Offered::Waits => self.sweep(),
            Offered::Full(shadow) => {
                // Too many records wait for a transaction to end to keep
                // them all in memory: these become searchable when archived,
                // like records the hot index has no room for.
                if let (Some(_), Some(hot)) = (&shadow.text, self.hot_text.get()) {
                    let (hot, topic) = (hot.clone(), topic.to_string());
                    tokio::spawn(async move {
                        if let Err(e) = hot.note_skipped(&topic, partition, batch.records as u64, batch.last_offset).await {
                            debug!(topic = %topic, partition, "hot text index: skipped records not noted: {}", e);
                        }
                    });
                }
            }
        }
    }

    /// Hand on the partition's waiting batches whose fate is known now.
    /// Called when a transaction marker was written to it.
    pub fn release(&self, topic: &str, partition: i32) {
        for (fate, batch, shadow) in self.gate.decided(topic, partition, |batch| self.fate(topic, partition, batch)) {
            self.pass(topic, partition, &batch, fate, shadow);
        }
    }

    /// The partition's log was cut at `end`.
    pub fn truncate(&self, topic: &str, partition: i32, end: i64) {
        self.gate.truncate(topic, partition, end);
    }

    pub fn forget_partition(&self, topic: &str, partition: i32) {
        self.gate.forget_partition(topic, partition);
    }

    pub fn forget_topic(&self, topic: &str) {
        self.gate.forget_topic(topic);
    }

    fn pass(&self, topic: &str, partition: i32, batch: &Batch, fate: Fate, shadow: Shadow) {
        match fate {
            Fate::Visible => {
                if let Some((record, ticket)) = shadow.text {
                    self.add_text(topic, partition, record, ticket);
                }
                if let Some(handle) = self.hot_vectors.get().and_then(|slot| slot.get()) {
                    for item in shadow.vectors {
                        handle.enqueue(item);
                    }
                }
            }
            // The ticket goes with the shadow, which lets later batches
            // through; the index is told that nothing is missing there.
            Fate::Hidden | Fate::Undecided => {
                if let (Some(_), Some(hot)) = (&shadow.text, self.hot_text.get()) {
                    hot.note_hidden(topic, partition, batch.first_offset, batch.last_offset);
                }
            }
        }
    }

    /// Fire-and-forget shadow of a batch into the in-memory hot index: the
    /// add runs on a spawned task so the produce path never waits on the
    /// Tantivy write lock.
    ///
    /// No disk I/O. No backpressure. If the hot index falls behind, cold path
    /// still catches every record from WAL.
    fn add_text(&self, topic: &str, partition: i32, record: CanonicalRecord, ticket: HotTicket) {
        let Some(hot) = self.hot_text.get() else { return };
        if record.records.is_empty() {
            return;
        }
        let hot = Arc::clone(hot);
        let topic_owned = topic.to_string();
        let metadata_store = Arc::clone(&self.metadata_store);
        let docs = HotDoc::of_batch(record);
        // Queued until added: throttled topics count these as pending. At
        // the hot index's memory bound the batch is left to the archive.
        if !hot.try_queue(topic, partition, &docs) {
            drop(ticket);
            let (records, last) = (docs.len() as u64, docs.last().map(HotDoc::offset).unwrap_or(-1));
            tokio::spawn(async move {
                if let Err(e) = hot.note_skipped(&topic_owned, partition, records, last).await {
                    tracing::debug!(topic = %topic_owned, partition, "hot_text_index note_skipped failed: {}", e);
                }
            });
            return;
        }
        tokio::spawn(async move {
            // HP-3 Item 1: per-topic hot opt-out. Already gated on
            // is_topic_searchable at the call site; this is the extra check
            // for `searchable.hot.enabled=false`. Doing the lookup in the
            // spawned task keeps the produce path off the metadata read.
            let hot_enabled = match metadata_store.get_topic(&topic_owned).await {
                Ok(Some(meta)) => {
                    hot.set_value_text_indexed(&topic_owned, meta.config.is_value_text_indexed());
                    meta.config.is_searchable_hot_enabled()
                }
                _ => true,
            };
            if hot_enabled {
                // Added in its turn, and counted as added then.
                ticket.add(docs).await;
            } else {
                drop(ticket);
                hot.note_done(&topic_owned, partition, &docs);
            }
        });
    }

    /// Look at what waits every [`SWEEP_INTERVAL`], from the first batch
    /// that waits on: a marker written here releases at once
    /// ([`Self::release`]), one that reaches this node another way (it
    /// follows the partition now, its log was cut) is found here.
    fn sweep(self: &Arc<Self>) {
        if self.sweeping.swap(true, Ordering::AcqRel) {
            return;
        }
        let this = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SWEEP_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(this) = this.upgrade() else { return };
                for (topic, partition) in this.gate.waiting_partitions() {
                    this.release(&topic, partition);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &[u8] = &[0, 0, 0, 1];
    const ABORT: &[u8] = &[0, 0, 0, 0];

    fn data(producer_id: i64, offset: i64, transactional: bool) -> Batch {
        Batch { producer_id, is_transactional: transactional, is_control: false, first_offset: offset, last_offset: offset, records: 1 }
    }

    /// Write `batch` to the partition's log as the produce path does (the
    /// transaction index hears of it first), then offer it.
    fn write(txn: &TransactionIndex, gate: &Gate<i64>, batch: Batch, marker: Option<&[u8]>) -> Offered<i64> {
        txn.apply_log_batch("t", 0, batch.producer_id, batch.is_transactional, batch.is_control, marker, batch.first_offset);
        gate.offer("t", 0, batch, batch.first_offset, 100, || fate(txn, &batch))
    }

    fn fate(txn: &TransactionIndex, batch: &Batch) -> Fate {
        txn.fate_at("t", 0, batch.producer_id, batch.is_transactional, batch.is_control, batch.first_offset)
    }

    fn marker(producer_id: i64, offset: i64) -> Batch {
        Batch { producer_id, is_transactional: true, is_control: true, first_offset: offset, last_offset: offset, records: 1 }
    }

    fn released(txn: &TransactionIndex, gate: &Gate<i64>) -> Vec<(Fate, i64)> {
        gate.decided("t", 0, |b| fate(txn, b)).into_iter().map(|(f, _, offset)| (f, offset)).collect()
    }

    #[test]
    fn records_outside_a_transaction_pass_at_once() {
        let (txn, gate) = (TransactionIndex::new(), Gate::default());
        assert_eq!(write(&txn, &gate, data(-1, 0, false), None), Offered::Decided(Fate::Visible, 0));
        assert_eq!(gate.waiting_records("t", 0), 0);
    }

    #[test]
    fn a_transaction_and_what_follows_it_wait_for_its_commit() {
        let (txn, gate) = (TransactionIndex::new(), Gate::default());
        assert_eq!(write(&txn, &gate, data(7, 0, true), None), Offered::Waits);
        // A record of no transaction, behind the open one: not read past it.
        assert_eq!(write(&txn, &gate, data(-1, 1, false), None), Offered::Waits);
        assert!(released(&txn, &gate).is_empty(), "nothing is decided while the transaction is open");
        // The marker itself is never shown.
        assert_eq!(write(&txn, &gate, marker(7, 2), Some(COMMIT)), Offered::Decided(Fate::Hidden, 2));
        assert_eq!(released(&txn, &gate), vec![(Fate::Visible, 0), (Fate::Visible, 1)]);
        assert_eq!(gate.waiting_records("t", 0), 0);
    }

    #[test]
    fn an_aborted_transaction_is_dropped_and_the_rest_passes() {
        let (txn, gate) = (TransactionIndex::new(), Gate::default());
        assert_eq!(write(&txn, &gate, data(7, 0, true), None), Offered::Waits);
        assert_eq!(write(&txn, &gate, data(-1, 1, false), None), Offered::Waits);
        assert_eq!(write(&txn, &gate, data(7, 2, true), None), Offered::Waits);
        assert_eq!(write(&txn, &gate, marker(7, 3), Some(ABORT)), Offered::Decided(Fate::Hidden, 3));
        assert_eq!(released(&txn, &gate), vec![(Fate::Hidden, 0), (Fate::Visible, 1), (Fate::Hidden, 2)]);
    }

    #[test]
    fn the_older_open_transaction_holds_a_committed_one_back() {
        let (txn, gate) = (TransactionIndex::new(), Gate::default());
        assert_eq!(write(&txn, &gate, data(7, 0, true), None), Offered::Waits);
        assert_eq!(write(&txn, &gate, data(8, 1, true), None), Offered::Waits);
        // 8 commits; its marker waits too, behind 7's first record.
        assert_eq!(write(&txn, &gate, marker(8, 2), Some(COMMIT)), Offered::Waits);
        assert!(released(&txn, &gate).is_empty());
        assert_eq!(write(&txn, &gate, marker(7, 3), Some(COMMIT)), Offered::Decided(Fate::Hidden, 3));
        assert_eq!(released(&txn, &gate), vec![(Fate::Visible, 0), (Fate::Visible, 1), (Fate::Hidden, 2)]);
    }

    #[test]
    fn no_more_waits_than_allowed() {
        let (txn, gate) = (TransactionIndex::new(), Gate::default());
        txn.apply_log_batch("t", 0, 7, true, false, None, 0);
        let big = Batch { records: 60, ..data(7, 0, true) };
        assert_eq!(gate.offer("t", 0, big, 0, 100, || fate(&txn, &big)), Offered::Waits);
        let next = Batch { records: 60, ..data(7, 60, true) };
        assert_eq!(gate.offer("t", 0, next, 60, 100, || fate(&txn, &next)), Offered::Full(60));
        assert_eq!(gate.waiting_records("t", 0), 60);
    }

    #[test]
    fn a_cut_log_takes_what_waited_above_the_cut() {
        let (txn, gate) = (TransactionIndex::new(), Gate::default());
        write(&txn, &gate, data(7, 0, true), None);
        write(&txn, &gate, data(7, 1, true), None);
        write(&txn, &gate, data(7, 2, true), None);
        assert_eq!(gate.truncate("t", 0, 1), 2);
        assert_eq!(gate.waiting_records("t", 0), 1);
    }
}
