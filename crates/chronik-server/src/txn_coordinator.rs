//! Ending transactions: writing their COMMIT or ABORT markers.
//!
//! The coordinator's state lives in the cluster catalog
//! (`chronik_common::metadata::catalog_txn`); this module does the part only a
//! broker can: once the catalog has decided a transaction (EndTxn, a timeout,
//! or a new producer session aborting the old one), write a control marker to
//! every partition it wrote to, through the normal produce path (forwarded to
//! each partition's leader, acks=all), then tell the catalog the transaction
//! is complete. Completing a commit is what commits its offsets.
//!
//! EndTxn answers once the markers are written and the transaction completed,
//! so a client reading right after sees the outcome. If writing fails, the
//! decision stands (it is in the catalog): EndTxn still answers success, as
//! Kafka does, and the completer finishes it. The completer runs on the
//! coordinator (the catalog leader) and also aborts transactions open past
//! their timeout, fencing their producer.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chronik_common::metadata::transaction::{TransactionMetadata, TransactionState, TxnOp, TxnOutcome};
use chronik_common::metadata::MetadataStore;
use chronik_protocol::types::{ProduceRequest, ProduceRequestPartition, ProduceRequestTopic};
use chronik_storage::control_batch::{build_end_txn_marker, ControlMarker};
use tracing::{info, warn};

use crate::consumer_group::GroupManager;
use crate::wal_integration::WalProduceHandler;

/// How often the completer looks for transactions to finish or expire.
const COMPLETER_INTERVAL: Duration = Duration::from_millis(200);

/// UNKNOWN_TOPIC_OR_PARTITION: a marker for a deleted topic has nowhere to go.
const UNKNOWN_TOPIC_OR_PARTITION: i16 = 3;

pub struct TxnCoordinator {
    metadata_store: Arc<dyn MetadataStore>,
    wal_handler: Arc<WalProduceHandler>,
    group_manager: Arc<GroupManager>,
    /// Transactional ids whose markers are being written, so EndTxn and the
    /// completer do not write the same markers at once.
    finishing: Mutex<HashSet<String>>,
}

impl TxnCoordinator {
    pub fn new(
        metadata_store: Arc<dyn MetadataStore>,
        wal_handler: Arc<WalProduceHandler>,
        group_manager: Arc<GroupManager>,
    ) -> Arc<Self> {
        Arc::new(Self { metadata_store, wal_handler, group_manager, finishing: Mutex::new(HashSet::new()) })
    }

    fn is_coordinator(&self) -> bool {
        self.group_manager.coordination_is_local() != Some(false)
    }

    /// EndTxn: decide, write the markers, complete. Returns the Kafka error code.
    pub async fn end_txn(&self, transactional_id: &str, producer_id: i64, producer_epoch: i16, commit: bool) -> i16 {
        use chronik_protocol::end_txn_types::error_codes;
        if !self.is_coordinator() {
            return error_codes::NOT_COORDINATOR;
        }
        let op = TxnOp::End { transactional_id: transactional_id.to_string(), producer_id, producer_epoch, commit };
        match self.metadata_store.execute_txn(op).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                info!("EndTxn '{}' refused: {}", transactional_id, e);
                return e.kafka_code();
            }
            Err(e) => {
                warn!("EndTxn '{}' failed: {}", transactional_id, e);
                return error_codes::COORDINATOR_NOT_AVAILABLE;
            }
        }
        // Decided. Finish it now unless it is already complete (a retry).
        if let Ok(Some(txn)) = self.metadata_store.get_transaction(transactional_id).await {
            if txn.state.is_completing() {
                if let Err(e) = self.finish(&txn).await {
                    warn!("EndTxn '{}': {}; the coordinator retries", transactional_id, e);
                }
            }
        }
        error_codes::NONE
    }

    /// Write the markers of a decided transaction and complete it.
    async fn finish(&self, txn: &TransactionMetadata) -> Result<(), String> {
        let commit = match txn.state {
            TransactionState::PrepareCommit => true,
            TransactionState::PrepareAbort => false,
            _ => return Ok(()),
        };
        if !self.finishing.lock().unwrap().insert(txn.transactional_id.clone()) {
            return Err("already being finished".into());
        }
        let result = self.write_markers_and_complete(txn, commit).await;
        self.finishing.lock().unwrap().remove(&txn.transactional_id);
        result
    }

    async fn write_markers_and_complete(&self, txn: &TransactionMetadata, commit: bool) -> Result<(), String> {
        self.write_markers(txn, commit).await?;
        let op = TxnOp::Complete {
            transactional_id: txn.transactional_id.clone(),
            producer_id: txn.producer_id,
            producer_epoch: txn.producer_epoch,
            commit,
        };
        match self.metadata_store.execute_txn(op).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(format!("complete refused: {}", e)),
            Err(e) => Err(format!("complete failed: {}", e)),
        }
    }

    /// One marker per partition, written with acks=all. Done when every
    /// partition took it, or its topic no longer exists.
    async fn write_markers(&self, txn: &TransactionMetadata, commit: bool) -> Result<(), String> {
        if txn.partitions.is_empty() {
            return Ok(());
        }
        let marker = if commit { ControlMarker::Commit } else { ControlMarker::Abort };
        let ts = chrono::Utc::now().timestamp_millis();
        let mut by_topic: HashMap<String, Vec<ProduceRequestPartition>> = HashMap::new();
        for (topic, partition) in &txn.partitions {
            by_topic.entry(topic.clone()).or_default().push(ProduceRequestPartition {
                index: *partition as i32,
                records: build_end_txn_marker(0, txn.producer_id, txn.producer_epoch, marker, ts),
            });
        }
        let request = ProduceRequest {
            transactional_id: Some(txn.transactional_id.clone()),
            acks: -1,
            timeout_ms: 30_000,
            topics: by_topic.into_iter().map(|(name, partitions)| ProduceRequestTopic { name, partitions }).collect(),
        };
        let response = self.wal_handler.handle_produce(request, 0).await.map_err(|e| e.to_string())?;
        let mut failed = Vec::new();
        for topic in &response.topics {
            for p in &topic.partitions {
                if p.error_code == 0 {
                    continue;
                }
                if p.error_code == UNKNOWN_TOPIC_OR_PARTITION && !self.partition_exists(&topic.name, p.index).await {
                    continue;
                }
                failed.push(format!("{}-{} (error {})", topic.name, p.index, p.error_code));
            }
        }
        if failed.is_empty() {
            info!(
                "Transaction '{}' {}: {} marker(s) written",
                txn.transactional_id,
                if commit { "committed" } else { "aborted" },
                txn.partitions.len()
            );
            Ok(())
        } else {
            Err(format!("markers not written to {}", failed.join(", ")))
        }
    }

    async fn partition_exists(&self, topic: &str, partition: i32) -> bool {
        match self.metadata_store.get_topic(topic).await {
            Ok(Some(t)) => (partition as u32) < t.config.partition_count,
            Ok(None) => false,
            // Unknown: keep retrying rather than drop a marker.
            Err(_) => true,
        }
    }

    /// Finish decided transactions and abort timed-out ones, while this node
    /// coordinates.
    pub fn spawn_completer(self: &Arc<Self>) {
        let this = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(COMPLETER_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if this.is_coordinator() {
                    this.complete_pass().await;
                }
            }
        });
    }

    async fn complete_pass(&self) {
        let Ok(txns) = self.metadata_store.list_transactions().await else { return };
        let now_ms = chrono::Utc::now().timestamp_millis();
        for txn in txns {
            match txn.state {
                s if s.is_completing() => {
                    if let Err(e) = self.finish(&txn).await {
                        warn!("Transaction '{}' not finished yet: {}", txn.transactional_id, e);
                    }
                }
                TransactionState::Ongoing if now_ms.saturating_sub(txn.start_ms) > txn.timeout_ms as i64 => {
                    self.expire(&txn).await;
                }
                _ => {}
            }
        }
    }

    async fn expire(&self, txn: &TransactionMetadata) {
        let op = TxnOp::Expire {
            transactional_id: txn.transactional_id.clone(),
            producer_id: txn.producer_id,
            producer_epoch: txn.producer_epoch,
        };
        let outcome: TxnOutcome = match self.metadata_store.execute_txn(op).await {
            Ok(Ok(o)) => o,
            // Ended or fenced meanwhile.
            Ok(Err(_)) => return,
            Err(e) => {
                warn!("Expiring transaction '{}' failed: {}", txn.transactional_id, e);
                return;
            }
        };
        info!(
            "Transaction '{}' timed out after {} ms: aborting, producer epoch now {}",
            txn.transactional_id, txn.timeout_ms, outcome.producer_epoch
        );
        if let Ok(Some(current)) = self.metadata_store.get_transaction(&txn.transactional_id).await {
            if let Err(e) = self.finish(&current).await {
                warn!("Transaction '{}' not finished yet: {}", txn.transactional_id, e);
            }
        }
    }
}
