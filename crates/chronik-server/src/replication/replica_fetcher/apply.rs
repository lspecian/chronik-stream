//! Applying fetched records to a follower's local log (RP-2.4).
//!
//! A Fetch response carries the leader's raw RecordBatch bytes — the producer's
//! original wire format, CRC and all. The follower must append exactly those
//! bytes so its log is byte-identical to the leader's; re-encoding would change
//! the CRC-32C on any compressed batch and Java clients would reject it.
//!
//! The decision of *what* to append is separated from the act of appending.
//! [`plan_batches`] is pure — it walks the blob, compares each batch against the
//! follower's current position, and classifies it — so every ordering hazard
//! (duplicate, gap, straddle) is unit-testable without a WAL, a socket or a
//! cluster. The three cluster-only bugs the push stack shipped were all of this
//! shape, and none of them could be reached from a unit test.

use std::sync::Arc;

use chronik_common::metadata::traits::MetadataStore;
use chronik_common::{Error, Result};
use chronik_storage::canonical_record::CanonicalRecord;
use tracing::{debug, warn};

/// Byte offsets within a v2 RecordBatch header.
const BATCH_LENGTH_OFFSET: usize = 8;
const MAGIC_OFFSET: usize = 16;
const LAST_OFFSET_DELTA_OFFSET: usize = 23;
const RECORD_COUNT_OFFSET: usize = 57;
/// Smallest possible v2 batch header: through the record-count field.
const MIN_BATCH_HEADER: usize = 61;

/// One record batch located within a fetched blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchFrame {
    /// Start of the batch within the blob.
    pub start: usize,
    /// One past the end of the batch within the blob.
    pub end: usize,
    pub base_offset: i64,
    /// Offset of the last record in the batch.
    pub last_offset: i64,
    pub record_count: i32,
}

impl BatchFrame {
    /// The follower's LEO after applying this batch.
    pub fn next_offset(&self) -> i64 {
        self.last_offset + 1
    }
}

/// What a follower should do with one batch, given where its log currently ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchAction {
    /// Append it — it continues the log exactly.
    Apply(BatchFrame),
    /// Already present. The leader returns whole batches from the one
    /// containing the requested offset, so the first batch of a response can
    /// repeat data the follower already has.
    Skip(BatchFrame),
}

/// Why a fetched blob could not be applied as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyRefusal {
    /// The batch starts beyond where the follower's log ends. Appending would
    /// leave a hole. Usually means the leader's retention has moved past this
    /// replica; the follower must reset rather than invent continuity.
    Gap { expected: i64, found: i64 },
    /// The batch spans the follower's current end — part known, part new. The
    /// follower only ever advances by whole batches, so this cannot happen
    /// against a log that shares this leader's history. It means divergence,
    /// which needs epoch-based truncation (RP-3) rather than a blind append.
    Straddle { expected: i64, base_offset: i64, last_offset: i64 },
    /// The blob is not a well-formed sequence of v2 batches.
    Malformed(String),
}

impl std::fmt::Display for ApplyRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyRefusal::Gap { expected, found } => write!(
                f,
                "fetched batch starts at {found} but the local log ends at {expected} — appending would leave a hole"
            ),
            ApplyRefusal::Straddle { expected, base_offset, last_offset } => write!(
                f,
                "fetched batch spans [{base_offset}, {last_offset}] across the local log end {expected} — logs have diverged"
            ),
            ApplyRefusal::Malformed(why) => write!(f, "malformed record blob: {why}"),
        }
    }
}

/// Walk a fetched blob and decide what to do with each batch.
///
/// `expected_offset` is the follower's LEO — the offset its log will next
/// accept. Returns the actions in log order, or the first refusal encountered.
#[cfg(test)]
pub fn plan_batches(bytes: &[u8], expected_offset: i64) -> std::result::Result<Vec<BatchAction>, ApplyRefusal> {
    plan_batches_with(bytes, expected_offset, false)
}

/// [`plan_batches`], optionally taking a batch that spans the log end as the
/// leader holds it (`mirror`): appended whole, the log end moving to its last
/// offset. Only for a copy rebuilt from empty by this same leader, whose log
/// is then a byte-for-byte prefix of the leader's, so a batch reaching below
/// its end is an overlap inside the leader's own log, not a divergence. Old
/// write bugs left such overlaps (Thunderbird: a batch [351, 1466] after one
/// ending at 650); refusing them rebuilt the copy from 0, met the same batch,
/// and rebuilt again — 1,091 times in 13 minutes on one partition.
pub fn plan_batches_with(
    bytes: &[u8],
    expected_offset: i64,
    mirror: bool,
) -> std::result::Result<Vec<BatchAction>, ApplyRefusal> {
    let mut actions = Vec::new();
    let mut cursor = expected_offset;
    let mut pos = 0usize;
    let len = bytes.len();

    while pos < len {
        // Both a v2 batch and a legacy (v0/v1) message keep their magic byte
        // at position 16, so the format is known before anything else is read.
        if len - pos <= MAGIC_OFFSET {
            break;
        }
        let leading_magic = bytes[pos + MAGIC_OFFSET] as i8;
        if leading_magic == 0 || leading_magic == 1 {
            match legacy_run(bytes, pos, cursor)? {
                LegacyRun::Partial => break,
                LegacyRun::AlreadyHave { end } => {
                    pos = end;
                    continue;
                }
                LegacyRun::Run(frame) => {
                    if frame.base_offset != cursor {
                        // See the v2 gap below: apply what precedes the hole.
                        if has_applies(&actions) {
                            break;
                        }
                        return Err(ApplyRefusal::Gap { expected: cursor, found: frame.base_offset });
                    }
                    cursor = frame.next_offset();
                    pos = frame.end;
                    actions.push(BatchAction::Apply(frame));
                    continue;
                }
            }
        }

        // A trailing partial batch is normal: the leader truncates the blob at
        // its byte budget. Stop cleanly and let the next fetch pick it up.
        if len - pos < MIN_BATCH_HEADER {
            break;
        }

        let base_offset = read_i64(bytes, pos);
        let batch_length = read_i32(bytes, pos + BATCH_LENGTH_OFFSET);
        if batch_length < 9 {
            return Err(ApplyRefusal::Malformed(format!(
                "batch at byte {pos} declared length {batch_length}"
            )));
        }

        let end = pos + 12 + batch_length as usize;
        if end > len {
            break; // partial trailing batch
        }

        let magic = bytes[pos + MAGIC_OFFSET] as i8;
        if magic != 2 {
            return Err(ApplyRefusal::Malformed(format!(
                "batch at byte {pos} has magic {magic}, only v2 batches can be replicated"
            )));
        }

        let last_offset_delta = read_i32(bytes, pos + LAST_OFFSET_DELTA_OFFSET);
        if last_offset_delta < 0 {
            return Err(ApplyRefusal::Malformed(format!(
                "batch at byte {pos} declared a negative last_offset_delta {last_offset_delta}"
            )));
        }
        let record_count = read_i32(bytes, pos + RECORD_COUNT_OFFSET);

        let frame = BatchFrame {
            start: pos,
            end,
            base_offset,
            last_offset: base_offset + last_offset_delta as i64,
            record_count,
        };

        if frame.last_offset < cursor {
            // Entirely below the log end — a duplicate, drop it.
            actions.push(BatchAction::Skip(frame));
        } else if frame.base_offset == cursor || (frame.base_offset < cursor && mirror) {
            cursor = frame.next_offset();
            actions.push(BatchAction::Apply(frame));
        } else if frame.base_offset < cursor {
            return Err(ApplyRefusal::Straddle {
                expected: cursor,
                base_offset: frame.base_offset,
                last_offset: frame.last_offset,
            });
        } else {
            // A hole after batches this blob already extends the log with:
            // apply those, and let the next fetch, which starts at the hole,
            // meet it at its first batch. Refusing the whole blob lost them:
            // the caller answers a gap by moving its position past the hole
            // (the records there are absent on the leader), so the batches
            // before it were skipped, never written. Seen on signal-stream: a
            // leader serving 0..5 then 9.. gave followers copies starting at 9.
            if has_applies(&actions) {
                break;
            }
            return Err(ApplyRefusal::Gap {
                expected: cursor,
                found: frame.base_offset,
            });
        }

        pos = end;
    }

    Ok(actions)
}

fn has_applies(actions: &[BatchAction]) -> bool {
    actions.iter().any(|a| matches!(a, BatchAction::Apply(_)))
}

/// A legacy message: offset(8) size(4) crc(4) magic(1) attributes(1), then a
/// key and a value of at least a length field each.
const LEGACY_MIN_MESSAGE: i32 = 4 + 1 + 1 + 4 + 4;
const LEGACY_ATTRIBUTES_OFFSET: usize = 17;

/// What one stretch of legacy (v0/v1) messages contributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyRun {
    /// Not even one whole message is available yet.
    Partial,
    /// Every whole message here is below the follower's log end.
    AlreadyHave { end: usize },
    /// Consecutive messages starting at or after the log end.
    Run(BatchFrame),
}

/// Frame a run of consecutive legacy messages starting at `start`.
///
/// A topic written by an old client (v0/v1 message format) is stored and served
/// in that format — the leader returns the producer's original message set with
/// offsets rewritten, since the legacy CRC does not cover the offset field. This
/// used to be refused outright ("only v2 batches can be replicated"), and the
/// refusal was not a backoff: the follower fetched the same offset again at
/// once, forever. Measured on a live cluster: two followers re-reading a
/// handful of such partitions continuously, the leader logging every message
/// of every re-read, 3.5–5 cores per node burnt on it — and those partitions
/// had never been replicated at all, so their replication factor was one.
///
/// Each legacy message is an independent unit with its own CRC, so unlike a v2
/// batch a run may be cut anywhere: messages below `cursor` are dropped rather
/// than treated as divergence, and a gap in offsets ends the run.
fn legacy_run(bytes: &[u8], start: usize, cursor: i64) -> std::result::Result<LegacyRun, ApplyRefusal> {
    let len = bytes.len();
    let mut pos = start;
    let mut first: Option<(usize, i64)> = None;
    let mut last_offset = 0i64;
    let mut count = 0i32;

    while len - pos > LEGACY_ATTRIBUTES_OFFSET {
        let magic = bytes[pos + MAGIC_OFFSET] as i8;
        if magic != 0 && magic != 1 {
            break; // a v2 batch follows; the caller frames it
        }
        let size = read_i32(bytes, pos + 8);
        if size < LEGACY_MIN_MESSAGE {
            return Err(ApplyRefusal::Malformed(format!(
                "legacy message at byte {pos} declared size {size}"
            )));
        }
        let end = pos + 12 + size as usize;
        if end > len {
            break; // partial trailing message
        }
        if bytes[pos + LEGACY_ATTRIBUTES_OFFSET] & 0x07 != 0 {
            // A compressed wrapper holds many records under one offset; the
            // leader's own offset rewrite assumes one record per message, so
            // there is no consistent answer to copy here.
            return Err(ApplyRefusal::Malformed(format!(
                "compressed legacy message at byte {pos} cannot be replicated"
            )));
        }

        let offset = read_i64(bytes, pos);
        match first {
            None if offset < cursor => {} // already in the local log
            None => {
                first = Some((pos, offset));
                last_offset = offset;
                count = 1;
            }
            Some(_) if offset == last_offset + 1 => {
                last_offset = offset;
                count += 1;
            }
            Some(_) => break, // not consecutive — let the caller judge it
        }
        pos = end;
    }

    Ok(match first {
        Some((run_start, base_offset)) => LegacyRun::Run(BatchFrame {
            start: run_start,
            end: pos,
            base_offset,
            last_offset,
            record_count: count,
        }),
        None if pos > start => LegacyRun::AlreadyHave { end: pos },
        None => LegacyRun::Partial,
    })
}

/// Append one batch to the follower's local log, with the same side effects the
/// leader's produce path applies.
///
/// `wait_for_fsync` is what the caller uses to amortise the group commit across
/// a multi-batch response; see `apply_fetched_records`. It never means "skip the
/// fsync" — only "do not wait for this one here".
pub async fn apply_canonical_batch(
    wal_manager: &Arc<chronik_wal::WalManager>,
    topic: &str,
    partition: i32,
    canonical: &CanonicalRecord,
    produce_handler: Option<&Arc<crate::produce_handler::ProduceHandler>>,
    metadata_store: Option<&Arc<dyn MetadataStore>>,
    wait_for_fsync: bool,
) -> Result<i64> {
    let record_count = canonical.records.len() as i32;
    if record_count == 0 {
        return Ok(canonical.base_offset);
    }
    let base_offset = canonical.base_offset;
    let last_offset = base_offset + record_count as i64 - 1;
    let next_offset = last_offset + 1;

    let serialized = canonical
        .to_wal_payload()
        .map_err(|e| Error::Internal(format!("Failed to serialize replicated batch: {e}")))?;

    // A follower must apply the same transaction-index updates as the leader,
    // or read_committed served from this node computes a different LSO and
    // aborted list than the leader would. Before the batch is in the log, as
    // on the leader: what reads the log for search and SQL asks the index
    // about every batch it finds, and one the index had not heard of would
    // pass for a record outside any transaction.
    if let Some(handler) = produce_handler {
        let first_key = canonical.records.first().and_then(|r| r.key.as_deref());
        handler.transaction_index().apply_log_batch(
            topic,
            partition,
            canonical.producer_id,
            canonical.is_transactional,
            canonical.is_control,
            first_key,
            canonical.base_offset,
        );
    }

    wal_manager
        .append_canonical_with_acks(
            topic.to_string(),
            partition,
            serialized,
            base_offset,
            last_offset,
            record_count,
            if wait_for_fsync { 1 } else { 0 },
        )
        .await
        .map_err(|e| {
            Error::Internal(format!(
                "Failed to append replicated batch {topic}-{partition} [{base_offset}, {last_offset}]: {e}"
            ))
        })?;

    if let Some(handler) = produce_handler {
        // RP-3: record the epoch this batch was written under, exactly as the
        // leader did when it produced it.
        //
        // Without this a follower builds no epoch history at all while it
        // replicates — `observe_append` was called only from the leader's
        // produce path and from the startup WAL scan. A replica promoted by
        // failover could then answer `OffsetForLeaderEpoch` only for epochs it
        // had produced under itself, and returned "I cannot say" for the very
        // history it had just finished replicating.
        //
        // Measured on a cluster: after a failover the new leader answered -1 and
        // the returning replica logged "not truncating — the leader cannot say
        // where our epoch ended". Truncation after a leader change was therefore
        // impossible, which is the one case RP-3.3 exists for.
        //
        // The epoch travels in the batch itself, so a follower learns the same
        // history from the same bytes. Batches predating RP-3 carry -1 and
        // `observe_append` ignores those.
        handler.leader_epochs().observe_append(
            topic,
            partition,
            canonical.partition_leader_epoch,
            base_offset,
        );

        // Producer sequences, so this replica recognises a producer's resend
        // when it becomes the leader.
        handler
            .observe_producer_batch(
                topic,
                partition,
                crate::produce_handler::LogProducerBatch {
                    producer_id: canonical.producer_id,
                    producer_epoch: canonical.producer_epoch,
                    base_sequence: canonical.base_sequence,
                    record_count: canonical.records.len() as i32,
                    is_control: canonical.is_control,
                },
            )
            .await;

        if let Err(e) = handler.update_high_watermark(topic, partition, next_offset).await {
            warn!("Failed to update watermark for {}-{} to {}: {}", topic, partition, next_offset, e);
        }
    }

    // ListOffsets reads the metadata store, not the ProduceHandler, so both
    // have to move or a follower serves stale end offsets.
    if let Some(store) = metadata_store {
        if let Err(e) = store
            .update_partition_offset(topic, partition as u32, next_offset, 0)
            .await
        {
            warn!(
                "Failed to update metadata offset for {}-{} to {}: {}",
                topic, partition, next_offset, e
            );
        }
    }

    debug!(
        "Replicated {}-{} [{}, {}] ({} records)",
        topic, partition, base_offset, last_offset, record_count
    );

    Ok(next_offset)
}

/// Decode and append every applicable batch in a fetched blob.
///
/// Returns the follower's LEO afterwards. A refusal aborts before any append,
/// so a blob is either applied in full or not at all.
#[allow(clippy::too_many_arguments)]
pub async fn apply_fetched_records(
    wal_manager: &Arc<chronik_wal::WalManager>,
    topic: &str,
    partition: i32,
    records: &[u8],
    expected_offset: i64,
    produce_handler: Option<&Arc<crate::produce_handler::ProduceHandler>>,
    metadata_store: Option<&Arc<dyn MetadataStore>>,
    mirror: bool,
) -> std::result::Result<i64, ApplyRefusal> {
    let actions = plan_batches_with(records, expected_offset, mirror)?;

    // A response routinely carries several batches, and waiting for each one's
    // fsync in turn cost one group-commit interval apiece — measured as the
    // whole of the follower's apply time once the read side was fixed (RP-9).
    //
    // They all go to the same partition queue, in order, from this one task, so
    // enqueuing them and waiting on the last is equivalent: the commit that
    // includes the final write cannot have skipped the ones already ahead of it
    // in the queue. Every batch is still fsynced before this function returns,
    // and so before the follower's next fetch reports the new position — which
    // is what `acks=all` is waiting on.
    let last_apply = actions
        .iter()
        .rposition(|a| matches!(a, BatchAction::Apply(_)));

    let mut leo = expected_offset;
    for (index, action) in actions.into_iter().enumerate() {
        let frame = match action {
            BatchAction::Skip(frame) => {
                debug!(
                    "Skipping already-replicated {}-{} [{}, {}]",
                    topic, partition, frame.base_offset, frame.last_offset
                );
                continue;
            }
            BatchAction::Apply(frame) => frame,
        };
        let wait_for_fsync = Some(index) == last_apply;

        let wire = &records[frame.start..frame.end];
        let canonical = CanonicalRecord::from_kafka_batch(wire).map_err(|e| {
            ApplyRefusal::Malformed(format!(
                "batch {topic}-{partition} at offset {} did not decode: {e}",
                frame.base_offset
            ))
        })?;
        // The plan read only headers; the decode read everything. If they
        // disagree about where this lands, appending would put records at
        // offsets the leader does not have them at.
        if canonical.base_offset != frame.base_offset
            || canonical.records.len() as i32 != frame.record_count
        {
            return Err(ApplyRefusal::Malformed(format!(
                "batch {topic}-{partition} planned as [{}, {}] ({} records) decoded as base {} with {} records",
                frame.base_offset,
                frame.last_offset,
                frame.record_count,
                canonical.base_offset,
                canonical.records.len()
            )));
        }

        match apply_canonical_batch(
            wal_manager,
            topic,
            partition,
            &canonical,
            produce_handler,
            metadata_store,
            wait_for_fsync,
        )
        .await
        {
            Ok(next) => leo = next,
            Err(e) => {
                // A failed append must not advance the follower's position:
                // the next fetch has to re-request this offset, not skip it.
                return Err(ApplyRefusal::Malformed(format!(
                    "append failed at offset {}: {e}",
                    frame.base_offset
                )));
            }
        }
    }

    Ok(leo)
}

fn read_i32(bytes: &[u8], pos: usize) -> i32 {
    i32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
}

fn read_i64(bytes: &[u8], pos: usize) -> i64 {
    i64::from_be_bytes([
        bytes[pos],
        bytes[pos + 1],
        bytes[pos + 2],
        bytes[pos + 3],
        bytes[pos + 4],
        bytes[pos + 5],
        bytes[pos + 6],
        bytes[pos + 7],
    ])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Build a minimal but structurally valid v2 batch header. The record body
    /// is filler — `plan_batches` reads only the header, which is the point:
    /// it can classify batches without paying to decode them.
    pub(crate) fn batch(base_offset: i64, record_count: i32, body_padding: usize) -> Vec<u8> {
        let mut b = Vec::new();
        let payload_len = MIN_BATCH_HEADER - 12 + body_padding;
        b.extend_from_slice(&base_offset.to_be_bytes());
        b.extend_from_slice(&(payload_len as i32).to_be_bytes());
        b.extend_from_slice(&(-1i32).to_be_bytes()); // partition_leader_epoch
        b.push(2); // magic
        b.extend_from_slice(&0u32.to_be_bytes()); // crc
        b.extend_from_slice(&0i16.to_be_bytes()); // attributes
        b.extend_from_slice(&(record_count - 1).to_be_bytes()); // last_offset_delta
        b.extend_from_slice(&0i64.to_be_bytes()); // base_timestamp
        b.extend_from_slice(&0i64.to_be_bytes()); // max_timestamp
        b.extend_from_slice(&(-1i64).to_be_bytes()); // producer_id
        b.extend_from_slice(&(-1i16).to_be_bytes()); // producer_epoch
        b.extend_from_slice(&(-1i32).to_be_bytes()); // base_sequence
        b.extend_from_slice(&record_count.to_be_bytes());
        b.extend(std::iter::repeat_n(0u8, body_padding));
        assert_eq!(b.len(), MIN_BATCH_HEADER + body_padding);
        b
    }

    fn blob(batches: &[Vec<u8>]) -> Vec<u8> {
        batches.iter().flat_map(|b| b.iter().copied()).collect()
    }

    #[test]
    fn contiguous_batches_are_all_applied() {
        let bytes = blob(&[batch(0, 5, 0), batch(5, 3, 8), batch(8, 1, 0)]);

        let actions = plan_batches(&bytes, 0).expect("contiguous blob plans cleanly");

        assert_eq!(actions.len(), 3);
        let applied: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                BatchAction::Apply(f) => Some((f.base_offset, f.last_offset)),
                _ => None,
            })
            .collect();
        assert_eq!(applied, vec![(0, 4), (5, 7), (8, 8)]);
    }

    /// The leader answers a fetch with whole batches starting from the one that
    /// *contains* the requested offset, so a follower routinely re-receives a
    /// batch it already has. Treating that as an error would wedge replication
    /// permanently; treating it as new would duplicate records.
    #[test]
    fn already_replicated_batches_are_skipped_not_reapplied() {
        let bytes = blob(&[batch(0, 5, 0), batch(5, 5, 0), batch(10, 5, 0)]);

        let actions = plan_batches(&bytes, 10).expect("plans cleanly");

        assert_eq!(actions.len(), 3);
        assert!(matches!(actions[0], BatchAction::Skip(_)));
        assert!(matches!(actions[1], BatchAction::Skip(_)));
        match actions[2] {
            BatchAction::Apply(f) => assert_eq!((f.base_offset, f.last_offset), (10, 14)),
            _ => panic!("the batch at the log end must be applied"),
        }
    }

    /// A hole is the failure mode that silently loses data: the follower's log
    /// would report an end offset it cannot actually serve. It must refuse.
    #[test]
    fn a_gap_is_refused_rather_than_papered_over() {
        let bytes = blob(&[batch(100, 5, 0)]);

        let err = plan_batches(&bytes, 40).expect_err("a hole must not be appended");

        assert_eq!(err, ApplyRefusal::Gap { expected: 40, found: 100 });
    }

    /// The batches before a hole are applied; the hole is reported by the next
    /// fetch, which starts at it. Refusing the whole blob lost them, because
    /// the caller answers a gap by moving past the hole.
    #[test]
    fn the_batches_before_a_hole_are_applied() {
        let bytes = blob(&[batch(0, 5, 0), batch(5, 5, 0), batch(50, 5, 0)]);

        let actions = plan_batches(&bytes, 0).expect("the batches before the hole apply");
        let applied: Vec<(i64, i64)> = actions
            .iter()
            .map(|a| match a {
                BatchAction::Apply(f) => (f.base_offset, f.last_offset),
                _ => panic!("only applies expected"),
            })
            .collect();
        assert_eq!(applied, vec![(0, 4), (5, 9)]);

        // The next fetch starts at 10 and meets the hole first.
        let err = plan_batches(&bytes, 10).expect_err("the hole is refused at the log end");
        assert_eq!(err, ApplyRefusal::Gap { expected: 10, found: 50 });
    }

    #[test]
    fn the_legacy_messages_before_a_hole_are_applied() {
        let mut bytes = legacy_set(10..13);
        bytes.extend(legacy_set(20..22));
        let actions = plan_batches(&bytes, 10).expect("the messages before the hole apply");
        assert!(matches!(actions.last(), Some(BatchAction::Apply(_))));
        assert!(actions.iter().all(|a| matches!(a, BatchAction::Apply(f) if f.base_offset < 13)));
        assert_eq!(
            plan_batches(&bytes, 13).expect_err("the hole is refused at the log end"),
            ApplyRefusal::Gap { expected: 13, found: 20 }
        );
    }

    /// A batch straddling the log end means the two logs share offsets but not
    /// content. Appending would interleave two histories. This is precisely
    /// what RP-3's epoch-based truncation exists to resolve, and until then the
    /// only safe answer is to stop.
    #[test]
    fn a_straddling_batch_is_reported_as_divergence() {
        let bytes = blob(&[batch(5, 10, 0)]);

        let err = plan_batches(&bytes, 8).expect_err("a straddle must be refused");

        assert_eq!(
            err,
            ApplyRefusal::Straddle { expected: 8, base_offset: 5, last_offset: 14 }
        );
    }

    /// A copy rebuilt from empty by this leader mirrors the leader's own
    /// overlap: the straddling batch is appended whole, the log end moving past
    /// it, instead of being refused (which rebuilt the copy again, forever).
    #[test]
    fn a_mirroring_copy_takes_the_leaders_overlapping_batch() {
        let bytes = blob(&[batch(351, 1116, 0), batch(1467, 5, 0)]);

        let actions = plan_batches_with(&bytes, 651, true).expect("a mirror takes the leader's batches");
        let planned: Vec<(i64, i64)> = actions
            .iter()
            .map(|a| match a {
                BatchAction::Apply(f) => (f.base_offset, f.last_offset),
                _ => panic!("only applies expected"),
            })
            .collect();
        assert_eq!(planned, vec![(351, 1466), (1467, 1471)]);
        assert!(plan_batches(&bytes, 651).is_err(), "without mirroring it is still a straddle");
    }

    /// The leader truncates its response at a byte budget, so the last batch is
    /// routinely cut in half. That is normal flow control, not corruption: keep
    /// the whole batches and let the next fetch collect the rest.
    #[test]
    fn a_partial_trailing_batch_is_left_for_the_next_fetch() {
        let full = blob(&[batch(0, 5, 0), batch(5, 5, 0)]);
        let cut = &full[..full.len() - 20];

        let actions = plan_batches(cut, 0).expect("a truncated tail is not an error");

        assert_eq!(actions.len(), 1, "only the complete batch is planned");
        match actions[0] {
            BatchAction::Apply(f) => assert_eq!(f.next_offset(), 5),
            _ => panic!("the first batch should apply"),
        }
    }

    /// A tail too short to even hold a header is the same situation.
    #[test]
    fn a_stub_tail_is_ignored() {
        let mut bytes = blob(&[batch(0, 5, 0)]);
        bytes.extend_from_slice(&[0u8; 7]);

        let actions = plan_batches(&bytes, 0).expect("a stub tail is not an error");
        assert_eq!(actions.len(), 1);
    }

    /// An empty response is the steady state of a caught-up follower.
    #[test]
    fn an_empty_blob_plans_nothing() {
        let actions = plan_batches(&[], 42).expect("empty is fine");
        assert!(actions.is_empty());
    }

    /// One v1 (magic 1) legacy message, uncompressed unless `attributes` says.
    fn legacy_message(offset: i64, value: &[u8], attributes: u8) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_be_bytes()); // crc (not checked on this path)
        body.push(1); // magic v1
        body.push(attributes);
        body.extend_from_slice(&1_700_000_000_000i64.to_be_bytes()); // timestamp
        body.extend_from_slice(&(-1i32).to_be_bytes()); // null key
        body.extend_from_slice(&(value.len() as i32).to_be_bytes());
        body.extend_from_slice(value);

        let mut m = Vec::new();
        m.extend_from_slice(&offset.to_be_bytes());
        m.extend_from_slice(&(body.len() as i32).to_be_bytes());
        m.extend(body);
        m
    }

    fn legacy_set(offsets: std::ops::Range<i64>) -> Vec<u8> {
        offsets
            .flat_map(|o| legacy_message(o, format!("v{o}").as_bytes(), 0))
            .collect()
    }

    /// The live-cluster case: a topic written by an old client could never be
    /// replicated, and the refusal made the follower re-fetch forever.
    #[test]
    fn a_legacy_message_set_is_applied_as_one_run() {
        let bytes = legacy_set(10..13);
        let actions = plan_batches(&bytes, 10).expect("legacy messages replicate");
        assert_eq!(
            actions,
            vec![BatchAction::Apply(BatchFrame {
                start: 0,
                end: bytes.len(),
                base_offset: 10,
                last_offset: 12,
                record_count: 3,
            })]
        );
    }

    /// Legacy messages stand alone, so a run is cut at the log end rather than
    /// treated as divergence.
    #[test]
    fn a_legacy_run_is_trimmed_to_the_log_end() {
        let bytes = legacy_set(10..13);
        let skip = legacy_message(10, b"v10", 0).len();
        let actions = plan_batches(&bytes, 11).unwrap();
        assert_eq!(
            actions,
            vec![BatchAction::Apply(BatchFrame {
                start: skip,
                end: bytes.len(),
                base_offset: 11,
                last_offset: 12,
                record_count: 2,
            })]
        );
    }

    #[test]
    fn legacy_messages_already_present_are_skipped() {
        let bytes = legacy_set(10..13);
        assert!(plan_batches(&bytes, 13).unwrap().is_empty());
    }

    #[test]
    fn a_legacy_gap_is_refused() {
        let err = plan_batches(&legacy_set(15..17), 10).expect_err("a hole must not be appended");
        assert_eq!(err, ApplyRefusal::Gap { expected: 10, found: 15 });
    }

    #[test]
    fn a_compressed_legacy_message_is_refused() {
        let bytes = legacy_message(10, b"compressed", 0x01);
        let err = plan_batches(&bytes, 10).expect_err("compressed legacy is not copyable");
        assert!(matches!(err, ApplyRefusal::Malformed(_)));
    }

    /// A topic can switch format mid-log when its producer is upgraded.
    #[test]
    fn a_v2_batch_after_a_legacy_run_is_framed_too() {
        let mut bytes = legacy_set(0..2);
        let legacy_len = bytes.len();
        bytes.extend(batch(2, 3, 0));
        let actions = plan_batches(&bytes, 0).unwrap();
        assert_eq!(actions.len(), 2);
        assert!(matches!(actions[0], BatchAction::Apply(f) if f.base_offset == 0 && f.record_count == 2));
        assert!(matches!(actions[1], BatchAction::Apply(f) if f.start == legacy_len && f.base_offset == 2));
    }

    /// The frame and the decode must agree, or records land at the wrong
    /// offsets — and the decoder took its base from the SECOND message whenever
    /// the first sat at offset 0.
    #[test]
    fn a_legacy_run_decodes_to_the_planned_offsets() {
        for range in [10..13, 0..3] {
            let bytes = legacy_set(range.clone());
            let canonical = CanonicalRecord::from_kafka_batch(&bytes).expect("decodes");
            let offsets: Vec<i64> = canonical.records.iter().map(|r| r.offset).collect();
            assert_eq!(canonical.base_offset, range.start, "range {range:?}");
            assert_eq!(offsets, range.clone().collect::<Vec<_>>(), "range {range:?}");
        }
    }

    #[test]
    fn a_nonsense_batch_length_is_rejected() {
        let mut bytes = batch(0, 5, 0);
        bytes[BATCH_LENGTH_OFFSET..BATCH_LENGTH_OFFSET + 4].copy_from_slice(&1i32.to_be_bytes());

        let err = plan_batches(&bytes, 0).expect_err("a tiny batch length is malformed");
        assert!(matches!(err, ApplyRefusal::Malformed(_)));
    }

    /// A single-record batch has `last_offset_delta == 0`, so the arithmetic
    /// has to be inclusive-of-base or every batch would look one record short.
    #[test]
    fn a_single_record_batch_advances_by_exactly_one() {
        let bytes = batch(77, 1, 0);

        let actions = plan_batches(&bytes, 77).unwrap();
        match actions[0] {
            BatchAction::Apply(f) => {
                assert_eq!(f.last_offset, 77);
                assert_eq!(f.next_offset(), 78);
            }
            _ => panic!("expected an apply"),
        }
    }

    /// Byte ranges must be exact — an off-by-one here would hand
    /// `from_kafka_batch` a clipped batch and corrupt the follower's log.
    #[test]
    fn frames_carry_exact_byte_ranges() {
        let first = batch(0, 2, 4);
        let second = batch(2, 2, 0);
        let bytes = blob(&[first.clone(), second.clone()]);

        let actions = plan_batches(&bytes, 0).unwrap();
        let frames: Vec<BatchFrame> = actions
            .iter()
            .map(|a| match a {
                BatchAction::Apply(f) | BatchAction::Skip(f) => *f,
            })
            .collect();

        assert_eq!(frames[0].start, 0);
        assert_eq!(frames[0].end, first.len());
        assert_eq!(&bytes[frames[0].start..frames[0].end], first.as_slice());
        assert_eq!(&bytes[frames[1].start..frames[1].end], second.as_slice());
    }
}
