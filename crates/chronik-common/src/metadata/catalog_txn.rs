//! The transaction coordinator's state machine, part of the catalog's apply.
//!
//! Every transactional request is a [`CatalogCommand::Txn`](super::CatalogCommand)
//! decided here, so the coordinator's state is the same on every node and
//! moves with catalog leadership. Times come from the command (`now_ms`, the
//! proposer's clock): apply never reads a clock.

use super::super::transaction::{
    TransactionMetadata, TransactionState, TxnError, TxnOp, TxnOutcome, PendingOffset,
    MAX_TRANSACTION_TIMEOUT_MS,
};
use super::{CatalogState, GroupOffset};

impl CatalogState {
    /// Reserve `count` producer ids; returns the first. Ids start at 1.
    pub(super) fn take_producer_ids(&mut self, count: i64) -> i64 {
        let first = self.next_producer_id.max(1);
        self.next_producer_id = first + count.max(1);
        first
    }

    pub(super) fn apply_txn(&mut self, op: TxnOp, now_ms: i64) -> Result<TxnOutcome, TxnError> {
        match op {
            TxnOp::Init { transactional_id, timeout_ms } => self.txn_init(transactional_id, timeout_ms, now_ms),
            TxnOp::AddPartitions { transactional_id, producer_id, producer_epoch, partitions } => {
                for (topic, partition) in &partitions {
                    if !self.partition_known(topic, *partition) {
                        return Err(TxnError::UnknownTopicOrPartition);
                    }
                }
                let txn = self.txn_open(&transactional_id, producer_id, producer_epoch, now_ms)?;
                txn.partitions.extend(partitions);
                Ok(outcome(txn, false))
            }
            TxnOp::AddOffsets { transactional_id, producer_id, producer_epoch, group_id } => {
                let txn = self.txn_open(&transactional_id, producer_id, producer_epoch, now_ms)?;
                txn.groups.insert(group_id);
                Ok(outcome(txn, false))
            }
            TxnOp::CommitOffsets { transactional_id, producer_id, producer_epoch, group_id, offsets } => {
                for (topic, partition, _, _) in &offsets {
                    if !self.partition_known(topic, *partition) {
                        return Err(TxnError::UnknownTopicOrPartition);
                    }
                }
                let txn = self.txn_current(&transactional_id, producer_id, producer_epoch)?;
                match txn.state {
                    TransactionState::Ongoing => {}
                    s if s.is_completing() => return Err(TxnError::ConcurrentTransactions),
                    _ => return Err(TxnError::InvalidTxnState),
                }
                txn.groups.insert(group_id.clone());
                for (topic, partition, offset, metadata) in offsets {
                    txn.pending_offsets.insert(
                        (group_id.clone(), topic, partition),
                        PendingOffset { offset, metadata, commit_timestamp_ms: now_ms },
                    );
                }
                txn.last_updated_ms = now_ms;
                Ok(outcome(txn, false))
            }
            TxnOp::End { transactional_id, producer_id, producer_epoch, commit } => {
                let txn = self.txn_current(&transactional_id, producer_id, producer_epoch)?;
                let (prepare, complete) = decided(commit);
                match txn.state {
                    TransactionState::Ongoing => {
                        txn.state = prepare;
                        txn.last_updated_ms = now_ms;
                        Ok(outcome(txn, true))
                    }
                    // A retried EndTxn with the same decision.
                    s if s == prepare => Ok(outcome(txn, true)),
                    s if s == complete => Ok(outcome(txn, false)),
                    TransactionState::PrepareCommit | TransactionState::PrepareAbort => {
                        Err(TxnError::ConcurrentTransactions)
                    }
                    _ => Err(TxnError::InvalidTxnState),
                }
            }
            TxnOp::Complete { transactional_id, producer_id, producer_epoch, commit } => {
                let (prepare, complete) = decided(commit);
                let txn = self.txn_current(&transactional_id, producer_id, producer_epoch)?;
                if txn.state == complete {
                    return Ok(outcome(txn, false));
                }
                if txn.state != prepare {
                    return Err(TxnError::InvalidTxnState);
                }
                let pending = std::mem::take(&mut txn.pending_offsets);
                txn.state = complete;
                txn.partitions.clear();
                txn.groups.clear();
                txn.last_updated_ms = now_ms;
                let answer = outcome(txn, false);
                if commit {
                    for ((group, topic, partition), p) in pending {
                        // A topic deleted meanwhile loses its offset, as a
                        // plain commit to it would be refused.
                        if self.partition_known(&topic, partition) {
                            self.offsets.insert(
                                (group, topic, partition),
                                GroupOffset {
                                    offset: p.offset,
                                    metadata: p.metadata,
                                    commit_timestamp_ms: p.commit_timestamp_ms,
                                },
                            );
                        }
                    }
                }
                Ok(answer)
            }
            TxnOp::Expire { transactional_id, producer_id, producer_epoch } => {
                let txn = self.txn_current(&transactional_id, producer_id, producer_epoch)?;
                if txn.state != TransactionState::Ongoing
                    || now_ms.saturating_sub(txn.start_ms) <= txn.timeout_ms as i64
                {
                    return Err(TxnError::InvalidTxnState);
                }
                // The epoch moves so the timed-out producer is fenced: its
                // late EndTxn or AddPartitions is refused.
                Self::bump_for_abort(txn, now_ms);
                Ok(outcome(txn, true))
            }
        }
    }

    fn txn_init(&mut self, transactional_id: String, timeout_ms: i32, now_ms: i64) -> Result<TxnOutcome, TxnError> {
        if timeout_ms <= 0 || timeout_ms > MAX_TRANSACTION_TIMEOUT_MS {
            return Err(TxnError::InvalidTransactionTimeout);
        }
        let Some(txn) = self.transactions.get_mut(&transactional_id) else {
            let producer_id = self.take_producer_ids(1);
            let txn = TransactionMetadata {
                transactional_id: transactional_id.clone(),
                producer_id,
                producer_epoch: 0,
                state: TransactionState::Empty,
                timeout_ms,
                partitions: Default::default(),
                groups: Default::default(),
                pending_offsets: Default::default(),
                start_ms: now_ms,
                last_updated_ms: now_ms,
            };
            let answer = outcome(&txn, false);
            self.transactions.insert(transactional_id, txn);
            return Ok(answer);
        };
        match txn.state {
            TransactionState::Ongoing => {
                // A new session while the old one's transaction is open: abort
                // it (fencing its producer) and let the client retry once the
                // ABORT markers are written.
                Self::bump_for_abort(txn, now_ms);
                Err(TxnError::ConcurrentTransactions)
            }
            TransactionState::PrepareCommit | TransactionState::PrepareAbort => {
                Err(TxnError::ConcurrentTransactions)
            }
            _ => {
                let exhausted = txn.producer_epoch >= i16::MAX - 1;
                txn.timeout_ms = timeout_ms;
                txn.state = TransactionState::Empty;
                txn.last_updated_ms = now_ms;
                if exhausted {
                    let producer_id = self.take_producer_ids(1);
                    let txn = self.transactions.get_mut(&transactional_id).expect("present");
                    txn.producer_id = producer_id;
                    txn.producer_epoch = 0;
                    Ok(outcome(txn, false))
                } else {
                    txn.producer_epoch += 1;
                    Ok(outcome(txn, false))
                }
            }
        }
    }

    /// Bump the epoch and decide to abort the open transaction. Its offsets
    /// are dropped now; its markers go out with the new epoch.
    fn bump_for_abort(txn: &mut TransactionMetadata, now_ms: i64) {
        txn.producer_epoch = txn.producer_epoch.saturating_add(1);
        txn.state = TransactionState::PrepareAbort;
        txn.pending_offsets.clear();
        txn.last_updated_ms = now_ms;
    }

    /// The transaction of this producer session, fenced by epoch.
    fn txn_current(
        &mut self,
        transactional_id: &str,
        producer_id: i64,
        producer_epoch: i16,
    ) -> Result<&mut TransactionMetadata, TxnError> {
        let txn = self.transactions.get_mut(transactional_id).ok_or(TxnError::UnknownProducerId)?;
        if txn.producer_id != producer_id {
            return Err(TxnError::UnknownProducerId);
        }
        if txn.producer_epoch != producer_epoch {
            return Err(TxnError::ProducerFenced);
        }
        Ok(txn)
    }

    /// As [`txn_current`], starting a transaction if none is in progress.
    fn txn_open(
        &mut self,
        transactional_id: &str,
        producer_id: i64,
        producer_epoch: i16,
        now_ms: i64,
    ) -> Result<&mut TransactionMetadata, TxnError> {
        let txn = self.txn_current(transactional_id, producer_id, producer_epoch)?;
        match txn.state {
            TransactionState::Ongoing => {}
            s if s.is_completing() => return Err(TxnError::ConcurrentTransactions),
            _ => {
                txn.state = TransactionState::Ongoing;
                txn.partitions.clear();
                txn.groups.clear();
                txn.pending_offsets.clear();
                txn.start_ms = now_ms;
            }
        }
        txn.last_updated_ms = now_ms;
        Ok(txn)
    }

    fn partition_known(&self, topic: &str, partition: u32) -> bool {
        self.topics.get(topic).map(|t| partition < t.config.partition_count).unwrap_or(false)
    }

    /// The coordinator state of a transactional id.
    pub fn transaction(&self, transactional_id: &str) -> Option<&TransactionMetadata> {
        self.transactions.get(transactional_id)
    }

    /// Every transactional id's state.
    pub fn transactions(&self) -> impl Iterator<Item = &TransactionMetadata> {
        self.transactions.values()
    }

    /// Whether an open transaction holds offsets for this group's partition,
    /// not yet committed (OffsetFetch `require_stable`).
    pub fn has_pending_offset(&self, group: &str, topic: &str, partition: u32) -> bool {
        let key = (group.to_string(), topic.to_string(), partition);
        self.transactions.values().any(|t| t.pending_offsets.contains_key(&key))
    }
}

fn decided(commit: bool) -> (TransactionState, TransactionState) {
    if commit {
        (TransactionState::PrepareCommit, TransactionState::CompleteCommit)
    } else {
        (TransactionState::PrepareAbort, TransactionState::CompleteAbort)
    }
}

/// The answer to a request: partitions only for a decided transaction.
fn outcome(txn: &TransactionMetadata, with_partitions: bool) -> TxnOutcome {
    TxnOutcome {
        producer_id: txn.producer_id,
        producer_epoch: txn.producer_epoch,
        partitions: if with_partitions { txn.partitions.iter().cloned().collect() } else { Vec::new() },
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::metadata::transaction::{TransactionState, TxnError, TxnOp, TxnOutcome};
    use crate::metadata::traits::{BrokerMetadata, BrokerStatus, TopicConfig};

    struct Coord {
        s: CatalogState,
        index: u64,
    }

    impl Coord {
        /// A catalog with one broker and topics `in` (1 partition) and `out` (2).
        fn new() -> Self {
            let mut c = Coord { s: CatalogState::default(), index: 0 };
            let at = chrono::DateTime::from_timestamp_millis(1_000).unwrap();
            c.cmd(CatalogCommand::RegisterBroker {
                broker: BrokerMetadata {
                    broker_id: 1,
                    host: "n1".into(),
                    port: 9092,
                    rack: None,
                    status: BrokerStatus::Online,
                    created_at: at,
                    updated_at: at,
                },
            });
            for (name, partitions) in [("in", 1), ("out", 2)] {
                c.cmd(CatalogCommand::CreateTopic {
                    name: name.into(),
                    config: TopicConfig { partition_count: partitions, replication_factor: 1, ..TopicConfig::default() },
                    auto_created: false,
                    replicas: None,
                    timestamp_ms: 1_000,
                });
            }
            c
        }

        /// Apply through the log encoding, as every node does.
        fn cmd(&mut self, cmd: CatalogCommand) -> CatalogResult {
            self.index += 1;
            self.s.apply_entry(self.index, 1, &cmd.encode()).0
        }

        fn txn(&mut self, op: TxnOp, now_ms: i64) -> Result<TxnOutcome, TxnError> {
            match self.cmd(CatalogCommand::Txn { op, now_ms }) {
                CatalogResult::Txn(o) => Ok(o),
                CatalogResult::Err(CatalogError::Txn(e)) => Err(e),
                other => panic!("unexpected {:?}", other),
            }
        }

        fn init(&mut self, tid: &str, now_ms: i64) -> Result<TxnOutcome, TxnError> {
            self.txn(TxnOp::Init { transactional_id: tid.into(), timeout_ms: 10_000 }, now_ms)
        }

        fn add(&mut self, tid: &str, o: &TxnOutcome, parts: &[(&str, u32)], now_ms: i64) -> Result<TxnOutcome, TxnError> {
            let partitions = parts.iter().map(|(t, p)| (t.to_string(), *p)).collect();
            self.txn(
                TxnOp::AddPartitions {
                    transactional_id: tid.into(),
                    producer_id: o.producer_id,
                    producer_epoch: o.producer_epoch,
                    partitions,
                },
                now_ms,
            )
        }

        fn offsets(&mut self, tid: &str, o: &TxnOutcome, offset: i64, now_ms: i64) -> Result<TxnOutcome, TxnError> {
            self.txn(
                TxnOp::AddOffsets {
                    transactional_id: tid.into(),
                    producer_id: o.producer_id,
                    producer_epoch: o.producer_epoch,
                    group_id: "g".into(),
                },
                now_ms,
            )?;
            self.txn(
                TxnOp::CommitOffsets {
                    transactional_id: tid.into(),
                    producer_id: o.producer_id,
                    producer_epoch: o.producer_epoch,
                    group_id: "g".into(),
                    offsets: vec![("in".into(), 0, offset, None)],
                },
                now_ms,
            )
        }

        fn end(&mut self, tid: &str, o: &TxnOutcome, commit: bool, now_ms: i64) -> Result<TxnOutcome, TxnError> {
            self.txn(
                TxnOp::End {
                    transactional_id: tid.into(),
                    producer_id: o.producer_id,
                    producer_epoch: o.producer_epoch,
                    commit,
                },
                now_ms,
            )
        }

        /// What the coordinator does once markers are written.
        fn complete(&mut self, tid: &str, commit: bool, now_ms: i64) -> Result<TxnOutcome, TxnError> {
            let t = self.s.transaction(tid).unwrap().clone();
            self.txn(
                TxnOp::Complete {
                    transactional_id: tid.into(),
                    producer_id: t.producer_id,
                    producer_epoch: t.producer_epoch,
                    commit,
                },
                now_ms,
            )
        }

        fn state(&self, tid: &str) -> TransactionState {
            self.s.transaction(tid).unwrap().state
        }

        fn committed(&self) -> Option<i64> {
            self.s.group_offset("g", "in", 0).map(|o| o.offset)
        }
    }

    /// Offsets sent in a transaction are committed only when it commits:
    /// an aborted transaction's offsets are dropped, an open one's are not
    /// visible, a committed one's are (bug: TxnOffsetCommit committed at once).
    #[test]
    fn offsets_commit_only_with_the_transaction() {
        let mut c = Coord::new();
        let p = c.init("tx", 100).unwrap();
        c.add("tx", &p, &[("out", 0)], 110).unwrap();
        c.offsets("tx", &p, 50, 120).unwrap();
        assert_eq!(c.committed(), None, "an open transaction's offset is visible");
        assert!(c.s.has_pending_offset("g", "in", 0));
        let decided = c.end("tx", &p, false, 130).unwrap();
        assert_eq!(decided.partitions, vec![("out".to_string(), 0)]);
        assert_eq!(c.state("tx"), TransactionState::PrepareAbort);
        c.complete("tx", false, 140).unwrap();
        assert_eq!(c.committed(), None, "an aborted transaction's offset was committed");

        c.add("tx", &p, &[("out", 1)], 150).unwrap();
        c.offsets("tx", &p, 70, 160).unwrap();
        assert_eq!(c.committed(), None);
        c.end("tx", &p, true, 170).unwrap();
        assert_eq!(c.committed(), None, "committed before its markers were written");
        c.complete("tx", true, 180).unwrap();
        assert_eq!(c.committed(), Some(70));
        assert!(!c.s.has_pending_offset("g", "in", 0));
        assert_eq!(c.state("tx"), TransactionState::CompleteCommit);
    }

    /// A new session (InitProducerId) while a transaction is open aborts it
    /// and fences the old producer, so its records are never committed by
    /// the new session.
    #[test]
    fn a_new_session_aborts_the_open_transaction() {
        let mut c = Coord::new();
        let old = c.init("tx", 100).unwrap();
        c.add("tx", &old, &[("out", 0)], 110).unwrap();
        c.offsets("tx", &old, 5, 115).unwrap();

        assert_eq!(c.init("tx", 120), Err(TxnError::ConcurrentTransactions));
        let t = c.s.transaction("tx").unwrap().clone();
        assert_eq!(t.state, TransactionState::PrepareAbort);
        assert_eq!(t.producer_epoch, old.producer_epoch + 1);
        assert!(t.pending_offsets.is_empty());
        // Still being aborted: the retry waits.
        assert_eq!(c.init("tx", 125), Err(TxnError::ConcurrentTransactions));
        // The old producer is fenced everywhere.
        assert_eq!(c.end("tx", &old, true, 126), Err(TxnError::ProducerFenced));
        assert_eq!(c.add("tx", &old, &[("out", 1)], 126), Err(TxnError::ProducerFenced));

        c.complete("tx", false, 130).unwrap();
        let new = c.init("tx", 140).unwrap();
        assert_eq!(new.producer_id, old.producer_id);
        assert_eq!(new.producer_epoch, old.producer_epoch + 2);
        assert_eq!(c.committed(), None);
    }

    /// A transaction open past its timeout can be expired: it is aborted with
    /// a new epoch, so the late producer's EndTxn is refused.
    #[test]
    fn an_expired_transaction_fences_its_producer() {
        let mut c = Coord::new();
        let p = c.init("tx", 0).unwrap();
        c.add("tx", &p, &[("out", 0)], 1_000).unwrap();
        let expire = TxnOp::Expire { transactional_id: "tx".into(), producer_id: p.producer_id, producer_epoch: p.producer_epoch };
        assert_eq!(c.txn(expire.clone(), 10_999), Err(TxnError::InvalidTxnState), "expired before its timeout");
        let o = c.txn(expire.clone(), 11_001).unwrap();
        assert_eq!(o.producer_epoch, p.producer_epoch + 1);
        assert_eq!(o.partitions, vec![("out".to_string(), 0)]);
        assert_eq!(c.txn(expire, 11_002), Err(TxnError::ProducerFenced), "expired twice");
        assert_eq!(c.end("tx", &p, true, 12_000), Err(TxnError::ProducerFenced));
        c.complete("tx", false, 12_500).unwrap();
        assert_eq!(c.state("tx"), TransactionState::CompleteAbort);
    }

    /// EndTxn retried with the same decision is answered again; a different
    /// decision is refused.
    #[test]
    fn end_is_idempotent_for_one_decision() {
        let mut c = Coord::new();
        let p = c.init("tx", 0).unwrap();
        c.add("tx", &p, &[("out", 0), ("out", 1)], 10).unwrap();
        let first = c.end("tx", &p, true, 20).unwrap();
        assert_eq!(first.partitions.len(), 2);
        assert_eq!(c.end("tx", &p, true, 21).unwrap(), first);
        assert_eq!(c.end("tx", &p, false, 22), Err(TxnError::ConcurrentTransactions));
        assert_eq!(c.add("tx", &p, &[("out", 0)], 23), Err(TxnError::ConcurrentTransactions));
        c.complete("tx", true, 30).unwrap();
        assert!(c.end("tx", &p, true, 31).unwrap().partitions.is_empty());
        assert_eq!(c.end("tx", &p, false, 32), Err(TxnError::InvalidTxnState));
        // Completing twice changes nothing.
        c.complete("tx", true, 33).unwrap();
        assert_eq!(c.state("tx"), TransactionState::CompleteCommit);
    }

    /// Requests name partitions and producers the coordinator knows.
    #[test]
    fn unknown_partitions_and_producers_are_refused() {
        let mut c = Coord::new();
        let p = c.init("tx", 0).unwrap();
        assert_eq!(c.add("tx", &p, &[("out", 2)], 1), Err(TxnError::UnknownTopicOrPartition));
        assert_eq!(c.add("tx", &p, &[("nope", 0)], 1), Err(TxnError::UnknownTopicOrPartition));
        let stranger = TxnOutcome { producer_id: p.producer_id + 1, producer_epoch: 0, partitions: vec![] };
        assert_eq!(c.add("tx", &stranger, &[("out", 0)], 1), Err(TxnError::UnknownProducerId));
        assert_eq!(c.add("other", &p, &[("out", 0)], 1), Err(TxnError::UnknownProducerId));
        assert_eq!(
            c.txn(TxnOp::Init { transactional_id: "tx2".into(), timeout_ms: 0 }, 1),
            Err(TxnError::InvalidTransactionTimeout)
        );
        // Offsets outside a transaction are refused.
        assert_eq!(
            c.txn(
                TxnOp::CommitOffsets {
                    transactional_id: "tx".into(),
                    producer_id: p.producer_id,
                    producer_epoch: p.producer_epoch,
                    group_id: "g".into(),
                    offsets: vec![("in".into(), 0, 1, None)],
                },
                2
            ),
            Err(TxnError::InvalidTxnState)
        );
    }

    /// Producer ids come from one counter: transactional ids and reserved
    /// blocks never overlap, and the counter is part of the snapshot.
    #[test]
    fn producer_ids_never_repeat() {
        let mut c = Coord::new();
        let a = c.init("a", 0).unwrap().producer_id;
        let CatalogResult::ProducerIds { first } = c.cmd(CatalogCommand::AllocateProducerIds { count: 1000 }) else {
            panic!()
        };
        let b = c.init("b", 0).unwrap().producer_id;
        assert!(a >= 1);
        assert!(first > a && b >= first + 1000);
        let restored = CatalogState::from_snapshot(&c.s.to_snapshot()).unwrap();
        let mut r = Coord { s: restored, index: c.index };
        let CatalogResult::ProducerIds { first: next } = r.cmd(CatalogCommand::AllocateProducerIds { count: 1 }) else {
            panic!()
        };
        assert!(next > b);
        assert_eq!(r.s.transaction("a"), c.s.transaction("a"));
    }
}
