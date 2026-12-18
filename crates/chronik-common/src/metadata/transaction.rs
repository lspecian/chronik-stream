//! Transaction coordinator state for exactly-once semantics (EOS).
//!
//! Every `transactional.id` has one [`TransactionMetadata`] in the cluster
//! catalog: the producer bound to it, its epoch (for fencing), the current
//! transaction's state, the partitions it wrote to (where EndTxn writes its
//! COMMIT or ABORT markers) and the offsets it sent (TxnOffsetCommit), which
//! become committed group offsets only when the transaction commits. The
//! state changes only through catalog commands, so it is the same on every
//! node and survives a change of coordinator (the catalog leader).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Lifecycle state of a transaction, mirroring Kafka's TransactionState.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransactionState {
    /// Producer registered (InitProducerId); no transaction in progress.
    Empty,
    /// A transaction is in progress: partitions and offsets are being added
    /// and records produced.
    Ongoing,
    /// Decided to commit; COMMIT markers are being written.
    PrepareCommit,
    /// Decided to abort (EndTxn, timeout, or a new producer session); ABORT
    /// markers are being written.
    PrepareAbort,
    /// COMMIT markers written, offsets committed.
    CompleteCommit,
    /// ABORT markers written.
    CompleteAbort,
}

impl TransactionState {
    /// No transaction in progress or being completed.
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Empty | Self::CompleteCommit | Self::CompleteAbort)
    }

    /// Decided, markers not yet all written.
    pub fn is_completing(&self) -> bool {
        matches!(self, Self::PrepareCommit | Self::PrepareAbort)
    }
}

/// An offset a transaction sent for a group, committed when it commits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingOffset {
    pub offset: i64,
    pub metadata: Option<String>,
    pub commit_timestamp_ms: i64,
}

/// Coordinator state of one `transactional.id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransactionMetadata {
    pub transactional_id: String,
    /// The producer id bound to this transactional id.
    pub producer_id: i64,
    /// Bumped by every new producer session, and by a timeout abort, to
    /// fence the producer of the previous one.
    pub producer_epoch: i16,
    pub state: TransactionState,
    pub timeout_ms: i32,
    /// Partitions written in the current transaction (AddPartitionsToTxn).
    pub partitions: BTreeSet<(String, u32)>,
    /// Groups enrolled in the current transaction (AddOffsetsToTxn).
    pub groups: BTreeSet<String>,
    /// Offsets sent in the current transaction, keyed (group, topic, partition).
    pub pending_offsets: BTreeMap<(String, String, u32), PendingOffset>,
    /// When the current transaction started (its first enrollment), in the
    /// proposer's clock; its timeout counts from here.
    pub start_ms: i64,
    pub last_updated_ms: i64,
}

/// Why a transactional request was refused. Each maps to the Kafka error the
/// client expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxnError {
    /// The transactional id is unknown, or bound to another producer id.
    UnknownProducerId,
    /// The producer's epoch is not the current one: a newer session or a
    /// timeout abort replaced it.
    ProducerFenced,
    /// A transaction is still being completed; retry.
    ConcurrentTransactions,
    /// The request does not fit the transaction's state.
    InvalidTxnState,
    /// A partition or topic the request names does not exist.
    UnknownTopicOrPartition,
    /// The requested transaction timeout is not positive or above the maximum.
    InvalidTransactionTimeout,
}

impl TxnError {
    pub fn kafka_code(&self) -> i16 {
        match self {
            Self::UnknownProducerId => 49,       // INVALID_PRODUCER_ID_MAPPING
            Self::ProducerFenced => 90,          // PRODUCER_FENCED
            Self::ConcurrentTransactions => 51,  // CONCURRENT_TRANSACTIONS
            Self::InvalidTxnState => 48,         // INVALID_TXN_STATE
            Self::UnknownTopicOrPartition => 3,  // UNKNOWN_TOPIC_OR_PARTITION
            Self::InvalidTransactionTimeout => 50, // INVALID_TRANSACTION_TIMEOUT
        }
    }
}

impl std::fmt::Display for TxnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self)
    }
}

/// A transactional request to the coordinator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TxnOp {
    /// InitProducerId with a transactional id.
    Init { transactional_id: String, timeout_ms: i32 },
    AddPartitions { transactional_id: String, producer_id: i64, producer_epoch: i16, partitions: Vec<(String, u32)> },
    AddOffsets { transactional_id: String, producer_id: i64, producer_epoch: i16, group_id: String },
    /// TxnOffsetCommit: (topic, partition, offset, metadata).
    CommitOffsets {
        transactional_id: String,
        producer_id: i64,
        producer_epoch: i16,
        group_id: String,
        offsets: Vec<(String, u32, i64, Option<String>)>,
    },
    /// EndTxn: decide to commit or abort.
    End { transactional_id: String, producer_id: i64, producer_epoch: i16, commit: bool },
    /// Every marker of a decided transaction is written: finish it (commit
    /// its offsets, if it commits).
    Complete { transactional_id: String, producer_id: i64, producer_epoch: i16, commit: bool },
    /// Abort a transaction open past its timeout, fencing its producer.
    Expire { transactional_id: String, producer_id: i64, producer_epoch: i16 },
}

/// The coordinator's answer: the producer's id and epoch and, for a decided
/// transaction, the partitions its markers go to (with that epoch).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TxnOutcome {
    pub producer_id: i64,
    pub producer_epoch: i16,
    pub partitions: Vec<(String, u32)>,
}

/// Longest transaction timeout a producer may ask for (Kafka's
/// `transaction.max.timeout.ms` default).
pub const MAX_TRANSACTION_TIMEOUT_MS: i32 = 900_000;
