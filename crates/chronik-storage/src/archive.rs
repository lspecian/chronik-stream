//! What this node's archive holds for a partition, and how to cut it.
//!
//! The WAL indexer moves sealed WAL into the object store as raw segments keyed
//! `segments/<topic>/<partition>/<min>-<max>.segment`, and — for searchable and
//! columnar topics — into Tantivy and Parquet segments tracked by the
//! [`SegmentIndex`]. Once the WAL copy is reclaimed, the archive is the only
//! local record of those offsets, so anything that asks "where does this log
//! end?" or "discard everything above X" must ask the archive too.
//!
//! The key is the index: listing the store answers for every partition this
//! node holds. Each raw segment also has a record in the node's metadata
//! (`SegmentMetadata`, written by the indexer after the file), read where the
//! store is not at hand (DescribeLogDirs, the vector catch-up, fetch when the
//! store cannot be listed). Whatever removes a raw segment's file here removes
//! its record with it ([`truncate_archive`], [`trim_archive_below`]); up to
//! v2.23.10 nothing did, and a node's metadata listed every raw segment it had
//! ever archived.

use std::collections::HashSet;
use std::sync::Arc;

use chronik_common::metadata::traits::{MetadataStore, SegmentMetadata};
use tracing::{debug, info, warn};

use crate::object_store::storage::ObjectStore;
use crate::segment_index::SegmentIndex;

/// Leads a chunked raw segment: an index, then the batches in independently
/// compressed chunks, so a fetch decompresses only the chunk it serves.
///
/// ```text
/// magic (8) | index length L (u32 LE) | index: bincode Vec<RawChunk> (L bytes) | chunks
/// ```
///
/// Each chunk is zstd(bincode `Vec<CanonicalRecord>`); `RawChunk::offset` is
/// relative to the first byte after the index.
const RAW_SEGMENT_CHUNKED_MAGIC: &[u8; 8] = b"CHRNKC1\n";

/// Uncompressed bytes per chunk: what one fetch decodes. A batch larger than
/// this is a chunk of its own.
const RAW_SEGMENT_CHUNK_BYTES: u64 = 1 << 20;

/// zstd level for raw segments: written once per sealed WAL segment in the
/// background indexer, read on every archive fetch.
const RAW_SEGMENT_ZSTD_LEVEL: i32 = 3;

/// Bytes read to find a chunked segment's index: header and index of a
/// segment of up to ~2,000 chunks in one read.
const RAW_SEGMENT_HEAD_BYTES: u64 = 64 * 1024;

/// One chunk of a chunked raw segment.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RawChunk {
    /// Lowest base offset of a batch in the chunk.
    pub base_offset: i64,
    /// Highest last offset of a batch in the chunk.
    pub last_offset: i64,
    offset: u64,
    len: u64,
}

fn internal(what: &str, e: impl std::fmt::Display) -> chronik_common::Error {
    chronik_common::Error::Internal(format!("{what}: {e}"))
}

/// Length of a v2 record batch's header, up to its records.
const V2_BATCH_HEADER_BYTES: usize = 61;

/// Whether `wire` is a v2 record batch with `batch`'s offsets, leader epoch
/// and number of records: `batch` is still what decoding `wire` gives.
fn wire_holds(batch: &crate::canonical_record::CanonicalRecord, wire: &[u8]) -> bool {
    if wire.len() < V2_BATCH_HEADER_BYTES || wire[16] != 2 {
        return false;
    }
    let i32_at = |at: usize| i32::from_be_bytes([wire[at], wire[at + 1], wire[at + 2], wire[at + 3]]);
    let base_offset = i64::from_be_bytes(wire[..8].try_into().expect("8 bytes"));
    let Some(last) = batch.records.last() else {
        return false;
    };
    base_offset == batch.base_offset
        && i64::from(i32_at(8)) + 12 == wire.len() as i64
        && i32_at(12) == batch.partition_leader_epoch
        && base_offset + i64::from(i32_at(23)) == last.offset
        && i64::from(i32_at(57)) == batch.records.len() as i64
}

/// What a raw segment stores of `batch`. A batch decoded from a v2 wire batch
/// holds its records three times: decoded, as the records section of the wire
/// batch, and inside the whole wire batch a fetch returns. Records a producer
/// compressed do not compress again, so they cost the segment their size a
/// second time (#269). Only the wire batch is stored; [`whole`] decodes it
/// again on read. A batch that is no longer what its wire bytes say (records
/// trimmed off it), a v0/v1 message set and a batch built in memory are
/// stored as they are.
fn stored(batch: &crate::canonical_record::CanonicalRecord) -> std::borrow::Cow<'_, crate::canonical_record::CanonicalRecord> {
    use crate::canonical_record::CanonicalRecord;
    match batch.original_v2_wire_format.as_deref() {
        Some(wire) if wire_holds(batch, wire) => std::borrow::Cow::Owned(CanonicalRecord {
            base_offset: batch.base_offset,
            partition_leader_epoch: batch.partition_leader_epoch,
            producer_id: batch.producer_id,
            producer_epoch: batch.producer_epoch,
            base_sequence: batch.base_sequence,
            is_transactional: batch.is_transactional,
            is_control: batch.is_control,
            compression: batch.compression,
            timestamp_type: batch.timestamp_type,
            base_timestamp: batch.base_timestamp,
            max_timestamp: batch.max_timestamp,
            records: Vec::new(),
            compressed_records_wire_bytes: None,
            original_v1_wire_format: None,
            original_v2_wire_format: Some(wire.to_vec()),
        }),
        _ => std::borrow::Cow::Borrowed(batch),
    }
}

/// A batch as it was before [`stored`]: one that holds nothing but its v2
/// wire batch is decoded from it.
fn whole(batch: crate::canonical_record::CanonicalRecord) -> chronik_common::Result<crate::canonical_record::CanonicalRecord> {
    match &batch.original_v2_wire_format {
        Some(wire) if batch.records.is_empty() && batch.compressed_records_wire_bytes.is_none() => {
            crate::canonical_record::CanonicalRecord::from_kafka_batch(wire)
                .map_err(|e| internal("decode a raw segment's wire batch", e))
        }
        _ => Ok(batch),
    }
}

/// A raw segment's bytes: the WAL's batches (bincode `Vec<CanonicalRecord>`,
/// each as [`stored`]) in compressed chunks of about
/// [`RAW_SEGMENT_CHUNK_BYTES`] behind [`RAW_SEGMENT_CHUNKED_MAGIC`].
pub fn encode_raw_segment(records: &[crate::canonical_record::CanonicalRecord]) -> chronik_common::Result<Vec<u8>> {
    let mut index = Vec::new();
    let mut body = Vec::new();
    let mut chunk = Vec::new();
    let (mut pending, mut base_offset, mut last_offset) = (0u64, i64::MAX, i64::MIN);
    for (i, batch) in records.iter().enumerate() {
        let kept = stored(batch);
        pending += bincode::serialized_size(kept.as_ref()).map_err(|e| internal("size raw segment batch", e))?;
        base_offset = base_offset.min(batch.base_offset);
        last_offset = last_offset.max(batch.last_offset());
        chunk.push(kept);
        if pending >= RAW_SEGMENT_CHUNK_BYTES || i + 1 == records.len() {
            let plain = bincode::serialize(&chunk).map_err(|e| internal("serialize raw segment chunk", e))?;
            let compressed = zstd::stream::encode_all(plain.as_slice(), RAW_SEGMENT_ZSTD_LEVEL)
                .map_err(|e| internal("compress raw segment chunk", e))?;
            index.push(RawChunk { base_offset, last_offset, offset: body.len() as u64, len: compressed.len() as u64 });
            body.extend_from_slice(&compressed);
            chunk.clear();
            (pending, base_offset, last_offset) = (0, i64::MAX, i64::MIN);
        }
    }
    let index = bincode::serialize(&index).map_err(|e| internal("serialize raw segment index", e))?;
    let mut out = Vec::with_capacity(RAW_SEGMENT_CHUNKED_MAGIC.len() + 4 + index.len() + body.len());
    out.extend_from_slice(RAW_SEGMENT_CHUNKED_MAGIC);
    out.extend_from_slice(&(index.len() as u32).to_le_bytes());
    out.extend_from_slice(&index);
    out.extend_from_slice(&body);
    Ok(out)
}

/// The index of a chunked segment and where its chunks start, from the head
/// of the file. `Ok(None)` when the head is not a chunked segment's;
/// `Err(needed)` when the index runs past `head` (read that many bytes).
/// A chunked segment's index and where its chunks start, or the bytes of
/// head needed to read the index.
type ChunkedHead = std::result::Result<(Vec<RawChunk>, u64), u64>;

fn parse_chunked_head(head: &[u8]) -> chronik_common::Result<Option<ChunkedHead>> {
    let Some(rest) = head.strip_prefix(RAW_SEGMENT_CHUNKED_MAGIC.as_slice()) else {
        return Ok(None);
    };
    let len_bytes: [u8; 4] = rest
        .get(..4)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| internal("raw segment index", "truncated header"))?;
    let index_len = u32::from_le_bytes(len_bytes) as u64;
    let data_start = RAW_SEGMENT_CHUNKED_MAGIC.len() as u64 + 4 + index_len;
    if (head.len() as u64) < data_start {
        return Ok(Some(Err(data_start)));
    }
    let index: Vec<RawChunk> = bincode::deserialize(&rest[4..4 + index_len as usize])
        .map_err(|e| internal("deserialize raw segment index", e))?;
    Ok(Some(Ok((index, data_start))))
}

fn decode_chunk(compressed: &[u8]) -> chronik_common::Result<Vec<crate::canonical_record::CanonicalRecord>> {
    let plain = zstd::stream::decode_all(compressed).map_err(|e| internal("decompress raw segment chunk", e))?;
    let batches: Vec<crate::canonical_record::CanonicalRecord> =
        bincode::deserialize(&plain).map_err(|e| internal("deserialize raw segment chunk", e))?;
    batches.into_iter().map(whole).collect()
}

/// Every batch of a raw segment.
pub fn decode_raw_segment(data: &[u8]) -> chronik_common::Result<Vec<crate::canonical_record::CanonicalRecord>> {
    let (index, data_start) = parse_chunked_head(data)?
        .ok_or_else(|| internal("raw segment", "not a chunked raw segment"))?
        .map_err(|_| internal("raw segment", "truncated index"))?;
    let mut records = Vec::new();
    for chunk in &index {
        let from = (data_start + chunk.offset) as usize;
        let bytes = data
            .get(from..from + chunk.len as usize)
            .ok_or_else(|| internal("raw segment", "truncated chunk"))?;
        records.extend(decode_chunk(bytes)?);
    }
    Ok(records)
}

/// A raw segment's index, with what is needed to read its chunks.
pub struct ChunkedSegment {
    key: String,
    data_start: u64,
    pub chunks: Vec<RawChunk>,
}

impl ChunkedSegment {
    /// Chunks that can hold batches overlapping `[from, below)`, by base offset.
    pub fn overlapping(&self, from: i64, below: i64) -> Vec<usize> {
        let mut picked: Vec<usize> = (0..self.chunks.len())
            .filter(|&i| self.chunks[i].last_offset >= from && self.chunks[i].base_offset < below)
            .collect();
        picked.sort_by_key(|&i| self.chunks[i].base_offset);
        picked
    }

    /// The batches of chunk `i`, read with one ranged read.
    pub async fn read_chunk(
        &self,
        store: &dyn ObjectStore,
        i: usize,
    ) -> chronik_common::Result<Vec<crate::canonical_record::CanonicalRecord>> {
        let chunk = &self.chunks[i];
        let bytes = store
            .get_range(&self.key, self.data_start + chunk.offset, chunk.len)
            .await
            .map_err(|e| internal(&format!("read raw segment chunk {}", self.key), e))?;
        if bytes.len() as u64 != chunk.len {
            return Err(internal(&format!("raw segment {}", self.key), "chunk shorter than its index says"));
        }
        decode_chunk(&bytes)
    }

    /// Batches overlapping `[from, below)` in base-offset order, reading
    /// chunks until about `budget` bytes of batches are gathered. A chunk
    /// whose range overlaps what is gathered is always read too: batches are
    /// not always stored in offset order, and one stored further on can sort
    /// before the last one gathered.
    pub async fn read_range(
        &self,
        store: &dyn ObjectStore,
        from: i64,
        below: i64,
        budget: usize,
    ) -> chronik_common::Result<Vec<crate::canonical_record::CanonicalRecord>> {
        let mut out = Vec::new();
        let mut gathered = 0usize;
        let mut highest = i64::MIN;
        for i in self.overlapping(from, below) {
            if gathered >= budget && self.chunks[i].base_offset > highest {
                break;
            }
            for c in self.read_chunk(store, i).await? {
                if c.last_offset() < from || c.base_offset >= below {
                    continue;
                }
                gathered += batch_bytes(&c);
                highest = highest.max(c.last_offset());
                out.push(c);
            }
        }
        out.sort_by_key(|c| c.base_offset);
        Ok(out)
    }
}

/// About how many bytes a batch takes on the wire.
fn batch_bytes(c: &crate::canonical_record::CanonicalRecord) -> usize {
    c.original_v2_wire_format
        .as_ref()
        .or(c.original_v1_wire_format.as_ref())
        .or(c.compressed_records_wire_bytes.as_ref())
        .map(|b| b.len())
        .unwrap_or_else(|| {
            c.records
                .iter()
                .map(|r| 32 + r.key.as_ref().map_or(0, |k| k.len()) + r.value.as_ref().map_or(0, |v| v.len()))
                .sum()
        })
}

/// Read a raw segment's index for a fetch: one ranged read of its head (two
/// when the index is larger); its chunks are read as the fetch needs them
/// ([`ChunkedSegment::read_range`]).
pub async fn read_raw_segment(store: &dyn ObjectStore, key: &str) -> chronik_common::Result<ChunkedSegment> {
    let read_err = |e| internal(&format!("read raw segment {key}"), e);
    let head = store.get_range(key, 0, RAW_SEGMENT_HEAD_BYTES).await.map_err(read_err)?;
    let parsed = match parse_chunked_head(&head)? {
        Some(Err(needed)) => parse_chunked_head(&store.get_range(key, 0, needed).await.map_err(read_err)?)?,
        parsed => parsed,
    };
    match parsed {
        Some(Ok((chunks, data_start))) => Ok(ChunkedSegment { key: key.to_string(), data_start, chunks }),
        Some(Err(_)) => Err(internal(&format!("raw segment {key}"), "index unreadable")),
        None => Err(internal(&format!("raw segment {key}"), "not a chunked raw segment")),
    }
}

/// What is wrong with a raw segment's file, judged by its length: `None` when
/// it is as long as its index says (its chunks are not read). A file that has
/// gone meanwhile has nothing wrong with it.
pub async fn raw_segment_fault(store: &dyn ObjectStore, segment: &ArchivedSegment) -> Option<String> {
    match read_raw_segment(store, &segment.object_key).await {
        Ok(read) => {
            let end = read.data_start + read.chunks.iter().map(|c| c.offset + c.len).max().unwrap_or(0);
            (segment.size_bytes < end).then(|| format!("{} bytes of {end}", segment.size_bytes))
        }
        Err(_) if !store.exists(&segment.object_key).await.unwrap_or(true) => None,
        Err(e) => Some(e.to_string()),
    }
}

/// One raw segment in the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedSegment {
    pub base_offset: i64,
    pub last_offset: i64,
    pub object_key: String,
    /// Stored size in bytes.
    pub size_bytes: u64,
    /// When it was written (ms since the epoch): when its records were
    /// archived, so never earlier than their own timestamps.
    pub last_modified_ms: u64,
}

/// Prefix under which a partition's raw segments live.
pub fn archived_segment_prefix(topic: &str, partition: i32) -> String {
    format!("segments/{}/{}/", topic, partition)
}

/// Key of the raw segment holding `[min_offset, max_offset]`.
pub fn archived_segment_key(topic: &str, partition: i32, min_offset: i64, max_offset: i64) -> String {
    format!("segments/{}/{}/{}-{}.segment", topic, partition, min_offset, max_offset)
}

/// `(base, last)` from a raw segment key, or `None` for anything else under the prefix.
pub fn parse_archived_segment_key(key: &str) -> Option<(i64, i64)> {
    let name = key.rsplit('/').next()?.strip_suffix(".segment")?;
    let (lo, hi) = name.split_once('-')?;
    let (base, last) = (lo.parse::<i64>().ok()?, hi.parse::<i64>().ok()?);
    (base >= 0 && last >= base).then_some((base, last))
}

/// Every raw segment this node's store holds for the partition, in base-offset order.
pub async fn list_archived_segments(
    store: &dyn ObjectStore,
    topic: &str,
    partition: i32,
) -> crate::object_store::errors::ObjectStoreResult<Vec<ArchivedSegment>> {
    let mut segments: Vec<ArchivedSegment> = store
        .list(&archived_segment_prefix(topic, partition))
        .await?
        .into_iter()
        .filter_map(|o| {
            let (base_offset, last_offset) = parse_archived_segment_key(&o.key)?;
            Some(ArchivedSegment { base_offset, last_offset, object_key: o.key, size_bytes: o.size, last_modified_ms: o.last_modified })
        })
        .collect();
    segments.sort_by_key(|s| (s.base_offset, s.last_offset));
    Ok(segments)
}

/// One past the highest offset the archive holds for the partition; 0 when it
/// holds nothing or cannot be listed.
///
/// A store that cannot be listed answers 0 rather than an error because every
/// caller takes the maximum of this and what it already knows — an unknown
/// archive must not lower anything.
pub async fn archived_high_watermark(store: &dyn ObjectStore, topic: &str, partition: i32) -> i64 {
    match list_archived_segments(store, topic, partition).await {
        Ok(segments) => segments.iter().map(|s| s.last_offset + 1).max().unwrap_or(0),
        Err(e) => {
            debug!("archive: cannot list {}-{}: {}", topic, partition, e);
            0
        }
    }
}

/// The result of [`truncate_archive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveCut {
    /// Where the log is actually cut. At most the requested offset; lower when
    /// an archived segment straddled it, because a segment is removed whole.
    pub cut: i64,
    /// One past the highest offset still archived below the cut, if any is.
    pub archived_end: Option<i64>,
    /// Raw, Tantivy and Parquet segments removed.
    pub removed: usize,
}

/// Where a cut at `target` actually lands, given archived ranges `[base, last]`.
///
/// A segment that straddles the cut holds records on both sides and is removed
/// whole, so the cut moves down to its base — and that new cut may straddle
/// another (overlapping) segment, so repeat until nothing straddles. The
/// records between the final cut and the target are re-fetched from the leader.
pub fn settle_cut(target: i64, ranges: &[(i64, i64)]) -> i64 {
    let mut cut = target.max(0);
    loop {
        let lowered = ranges
            .iter()
            .filter(|(base, last)| *base < cut && *last >= cut)
            .map(|(base, _)| *base)
            .min();
        match lowered {
            Some(base) => cut = base,
            None => return cut,
        }
    }
}

/// Where a cut at `target` would land, without removing anything.
pub async fn plan_archive_cut(
    store: &dyn ObjectStore,
    segment_index: Option<&Arc<SegmentIndex>>,
    topic: &str,
    partition: i32,
    target: i64,
) -> crate::object_store::errors::ObjectStoreResult<i64> {
    let ranges = archived_ranges(store, segment_index, topic, partition).await?;
    Ok(settle_cut(target, &ranges))
}

/// Remove everything this node archived at or above `cut` for the partition.
///
/// `cut` must already be settled (see [`plan_archive_cut`]); any segment still
/// straddling it is lowered here too, so the returned [`ArchiveCut::cut`] is
/// authoritative. A follower that truncates a divergent log has to do this:
/// otherwise its archive keeps the records it just discarded, the fetch tier
/// serves them, and a restart reads its log end out of them. The metadata
/// records of the raw segments removed go with them.
pub async fn truncate_archive(
    store: &dyn ObjectStore,
    segment_index: Option<&Arc<SegmentIndex>>,
    metadata: &dyn MetadataStore,
    topic: &str,
    partition: i32,
    cut: i64,
) -> crate::object_store::errors::ObjectStoreResult<ArchiveCut> {
    let recorded = recorded_segments(metadata, topic, partition).await;
    let ranges = archived_ranges(store, segment_index, topic, partition).await?;
    let cut = settle_cut(cut, &ranges);
    let mut removed = 0usize;

    for segment in list_archived_segments(store, topic, partition).await? {
        if segment.last_offset < cut {
            continue;
        }
        match store.delete(&segment.object_key).await {
            Ok(()) => removed += 1,
            Err(e) => {
                // A segment left behind keeps the discarded records servable.
                // Fail the cut: the caller refuses to resume replication on a
                // log it could not repair.
                warn!(
                    "archive: could not remove {} while cutting {}-{} at {}: {}",
                    segment.object_key, topic, partition, cut, e
                );
                return Err(e);
            }
        }
    }

    if let Some(index) = segment_index {
        removed += remove_indexed_from(store, index, topic, partition, cut).await;
    }
    // The transactions of what was cut away, too: a read_committed consumer
    // must not be told about an abort this log no longer holds.
    crate::txn_state::cut(store, topic, partition, cut).await?;

    let left = list_archived_segments(store, topic, partition).await?;
    forget_unheld(metadata, topic, partition, recorded, &left).await;
    let archived_end = left.iter().map(|s| s.last_offset + 1).max();

    if removed > 0 {
        info!(
            "archive: cut {}-{} at {} ({} segment(s) removed, archive now ends at {:?})",
            topic, partition, cut, removed, archived_end
        );
    }
    Ok(ArchiveCut { cut, archived_end, removed })
}

/// Where retention moves a partition's log start: one past the last of the
/// oldest raw segments it deletes, or `None` when it deletes none.
///
/// As in Kafka, whole segments go, oldest first, and the first one kept stops
/// the scan: a segment goes when it is older than `retention_ms` (by when it
/// was written: never earlier than its records' own timestamps), or when the
/// partition's archive would still hold at least `retention_bytes` without
/// it. The newest segment always stays: it carries the partition's end, which
/// a restart reads back once the WAL is reclaimed.
///
/// Only raw segments decide it. A merged Tantivy archive or Parquet file may
/// straddle the new start: searches and SQL read it from the start up (as
/// they do after a DeleteRecords), and it is rewritten without what lies
/// below once enough of it does. Up to v2.23.5 the start moved down to such a
/// file's start instead, and merges make files from offset 0: retention never
/// deleted anything again (#206).
pub fn retention_start(
    segments: &[ArchivedSegment],
    retention_ms: Option<i64>,
    retention_bytes: Option<i64>,
    now_ms: u64,
) -> Option<i64> {
    let retention_ms = retention_ms.filter(|ms| *ms >= 0);
    let retention_bytes = retention_bytes.filter(|b| *b >= 0);
    if retention_ms.is_none() && retention_bytes.is_none() {
        return None;
    }
    let mut ordered: Vec<&ArchivedSegment> = segments.iter().collect();
    ordered.sort_by_key(|s| (s.base_offset, s.last_offset));
    let newest = ordered.iter().map(|s| s.last_offset).max()?;
    let mut total: u64 = ordered.iter().map(|s| s.size_bytes).sum();
    let mut start: Option<i64> = None;
    for s in ordered {
        if s.last_offset == newest {
            break;
        }
        let expired = retention_ms.is_some_and(|ms| s.last_modified_ms.saturating_add(ms as u64) < now_ms);
        let oversize = retention_bytes.is_some_and(|b| total.saturating_sub(s.size_bytes) >= b as u64);
        if !(expired || oversize) {
            break;
        }
        total = total.saturating_sub(s.size_bytes);
        start = Some(start.unwrap_or(0).max(s.last_offset + 1));
    }
    start.filter(|&s| s > 0)
}

/// Remove what the archive holds entirely below `start` (the partition's log
/// start): raw segments, Tantivy and Parquet entries with their files and term
/// filters, and the metadata records of the raw segments. Anything that
/// reaches `start` or beyond stays. Returns how many were removed.
pub async fn trim_archive_below(
    store: &dyn ObjectStore,
    segment_index: Option<&Arc<SegmentIndex>>,
    metadata: &dyn MetadataStore,
    topic: &str,
    partition: i32,
    start: i64,
) -> crate::object_store::errors::ObjectStoreResult<usize> {
    let mut removed = 0usize;
    let recorded = recorded_segments(metadata, topic, partition).await;
    let mut left = Vec::new();
    let mut failed = None;
    for segment in list_archived_segments(store, topic, partition).await? {
        if segment.last_offset >= start || failed.is_some() {
            left.push(segment);
            continue;
        }
        match store.delete(&segment.object_key).await {
            Ok(()) => removed += 1,
            Err(e) => {
                failed = Some(e);
                left.push(segment);
            }
        }
    }
    // The records of the files that went, whether or not all of them did.
    forget_unheld(metadata, topic, partition, recorded, &left).await;
    if let Some(e) = failed {
        return Err(e);
    }
    // The whole copy is going (retention trims the transaction state itself,
    // and only for partitions that have one).
    if start == i64::MAX {
        if let Err(e) = crate::txn_state::remove(store, topic, partition).await {
            warn!("archive: transaction state of {}-{} not removed: {}", topic, partition, e);
        }
    }
    if let Some(index) = segment_index {
        let mut paths: HashSet<String> = HashSet::new();
        if let Ok(segments) = index.get_segments_for_partition(topic, partition).await {
            for s in segments.into_iter().filter(|s| s.max_offset < start) {
                if matches!(index.remove_segment(topic, partition, &s.segment_id).await, Ok(true)) {
                    removed += 1;
                    paths.insert(s.object_store_path);
                }
            }
        }
        if let Ok(segments) = index.get_parquet_segments_for_partition(topic, partition).await {
            for s in segments.into_iter().filter(|s| s.max_offset < start) {
                if matches!(index.remove_parquet_segment(topic, partition, &s.segment_id).await, Ok(true)) {
                    removed += 1;
                    paths.insert(s.object_store_path);
                }
            }
        }
        remove_files(store, paths).await;
    }
    if removed > 0 {
        info!("archive: {}-{} trimmed below {} ({} segment(s) removed)", topic, partition, start, removed);
    }
    Ok(removed)
}

/// Whether a file holding offsets `min..=max` (a merged archive or Parquet
/// file) straddles `log_start` with at least half of its offsets below it,
/// and is rewritten without them. Less than that is left to the next merge
/// that takes the file, or to a later log start: reads skip what lies below
/// in the meantime. Half bounds the rewriting to one more write of the file's
/// records, as a merge.
pub fn worth_rewriting_above(min: i64, max: i64, log_start: i64) -> bool {
    min < log_start && log_start <= max && (log_start - min).saturating_mul(2) >= max - min + 1
}

/// Every partition of `topic` this node holds anything archived for — raw
/// segments or Tantivy/Parquet index entries. A deleted topic is purged by
/// cutting each of these at 0.
pub async fn archived_partitions(
    store: &dyn ObjectStore,
    segment_index: Option<&Arc<SegmentIndex>>,
    topic: &str,
) -> crate::object_store::errors::ObjectStoreResult<Vec<i32>> {
    // The trailing slash keeps "orders" from matching "orders.eu".
    let prefix = format!("segments/{}/", topic);
    let mut partitions: HashSet<i32> = store
        .list(&prefix)
        .await?
        .into_iter()
        .filter_map(|o| o.key.strip_prefix(&prefix)?.split('/').next()?.parse::<i32>().ok())
        .collect();
    if let Some(index) = segment_index {
        if let Ok(segments) = index.get_segments_for_topic(topic).await {
            partitions.extend(segments.iter().map(|s| s.partition));
        }
        if let Ok(segments) = index.get_parquet_segments_for_topic(topic).await {
            partitions.extend(segments.iter().map(|s| s.partition));
        }
    }
    let mut partitions: Vec<i32> = partitions.into_iter().collect();
    partitions.sort_unstable();
    Ok(partitions)
}

/// The lowest offset a fetch can be served from the archive for the
/// partition: its raw segments and, where the raw tier lacks them, its Tantivy
/// archives (fetch falls back to those). `None` when neither holds anything.
/// Parquet is not counted: fetch never reads it.
pub async fn archived_low_watermark(
    store: &dyn ObjectStore,
    segment_index: Option<&Arc<SegmentIndex>>,
    topic: &str,
    partition: i32,
) -> Option<i64> {
    let raw = list_archived_segments(store, topic, partition)
        .await
        .ok()
        .and_then(|segments| segments.first().map(|s| s.base_offset));
    let indexed = match segment_index {
        Some(index) => index
            .get_segments_for_partition(topic, partition)
            .await
            .ok()
            .and_then(|segments| segments.iter().map(|s| s.min_offset).min()),
        None => None,
    };
    match (raw, indexed) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The raw segments the node's metadata records for the partition.
///
/// Read it before listing the store. The indexer writes a segment's file, then
/// its record, so a record read first whose file a later listing lacks is of
/// a file that is gone, never of one just written.
pub(crate) async fn recorded_segments(metadata: &dyn MetadataStore, topic: &str, partition: i32) -> Vec<SegmentMetadata> {
    match metadata.list_segments(topic, Some(partition as u32)).await {
        Ok(recorded) => recorded,
        Err(e) => {
            debug!("archive: raw segment records of {}-{} unreadable: {}", topic, partition, e);
            Vec::new()
        }
    }
}

/// Drop the records among `recorded` (see [`recorded_segments`]) of raw
/// segments the store does not hold: `held` is the partition's listing, less
/// what the caller removed. Returns how many went.
///
/// So the records follow the files wherever those are removed, and one a
/// crash left behind (the file deleted, the process killed before its record
/// was) goes with the partition's next removal or the next boot's file check.
/// A failure is only logged: the files are what a removal is for, and the
/// next one drops the record.
pub(crate) async fn forget_unheld(
    metadata: &dyn MetadataStore,
    topic: &str,
    partition: i32,
    recorded: Vec<SegmentMetadata>,
    held: &[ArchivedSegment],
) -> usize {
    let held: HashSet<(i64, i64)> = held.iter().map(|s| (s.base_offset, s.last_offset)).collect();
    let gone: Vec<String> = recorded
        .into_iter()
        .filter(|r| !held.contains(&(r.start_offset, r.end_offset)))
        .map(|r| r.segment_id)
        .collect();
    if gone.is_empty() {
        return 0;
    }
    let n = gone.len();
    match metadata.delete_segments(topic, partition as u32, gone).await {
        Ok(()) => {
            debug!("archive: {}-{}: {} raw segment record(s) dropped, their files are gone", topic, partition, n);
            n
        }
        Err(e) => {
            warn!("archive: {}-{}: {} raw segment record(s) not dropped: {}", topic, partition, n, e);
            0
        }
    }
}

async fn archived_ranges(
    store: &dyn ObjectStore,
    segment_index: Option<&Arc<SegmentIndex>>,
    topic: &str,
    partition: i32,
) -> crate::object_store::errors::ObjectStoreResult<Vec<(i64, i64)>> {
    let mut ranges: Vec<(i64, i64)> = list_archived_segments(store, topic, partition)
        .await?
        .into_iter()
        .map(|s| (s.base_offset, s.last_offset))
        .collect();
    if let Some(index) = segment_index {
        if let Ok(segments) = index.get_segments_for_partition(topic, partition).await {
            ranges.extend(segments.iter().map(|s| (s.min_offset, s.max_offset)));
        }
        if let Ok(segments) = index.get_parquet_segments_for_partition(topic, partition).await {
            ranges.extend(segments.iter().map(|s| (s.min_offset, s.max_offset)));
        }
    }
    Ok(ranges)
}

/// Drop Tantivy and Parquet segments ending at or above `cut` from the index,
/// and their files. Returns how many index entries were removed.
async fn remove_indexed_from(
    store: &dyn ObjectStore,
    index: &Arc<SegmentIndex>,
    topic: &str,
    partition: i32,
    cut: i64,
) -> usize {
    let mut removed = 0usize;
    let mut paths: HashSet<String> = HashSet::new();

    if let Ok(segments) = index.get_segments_for_partition(topic, partition).await {
        for s in segments.into_iter().filter(|s| s.max_offset >= cut) {
            if matches!(index.remove_segment(topic, partition, &s.segment_id).await, Ok(true)) {
                removed += 1;
                paths.insert(s.object_store_path);
            }
        }
    }
    if let Ok(segments) = index.get_parquet_segments_for_partition(topic, partition).await {
        for s in segments.into_iter().filter(|s| s.max_offset >= cut) {
            if matches!(index.remove_parquet_segment(topic, partition, &s.segment_id).await, Ok(true)) {
                removed += 1;
                paths.insert(s.object_store_path);
            }
        }
    }

    remove_files(store, paths).await;
    removed
}

/// The files of removed index entries, from the store or local disk, with
/// their term filters.
async fn remove_files(store: &dyn ObjectStore, paths: HashSet<String>) {
    // The index entry is what makes a segment servable; the file is space.
    // Remove it from wherever it lives, and only warn if neither place had it.
    for path in paths.into_iter().filter(|p| !p.is_empty()) {
        let in_store = store.delete(&path).await.is_ok();
        let on_disk = std::path::Path::new(&path).is_absolute()
            && tokio::fs::remove_file(&path).await.is_ok();
        if !in_store && !on_disk {
            debug!("archive: no file removed for {} (already gone or elsewhere)", path);
        }
        // A Tantivy archive's term filter goes with it (absent for Parquet).
        let _ = store.delete(&crate::term_filter::term_filter_key(&path)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical_record::{CanonicalRecord, CanonicalRecordEntry, CompressionType, TimestampType};

    #[test]
    fn a_file_is_worth_rewriting_once_half_is_below_the_log_start() {
        // Offsets 100..=199: 100 records.
        assert!(!worth_rewriting_above(100, 199, 100)); // nothing below
        assert!(!worth_rewriting_above(100, 199, 149)); // 49 below
        assert!(worth_rewriting_above(100, 199, 150)); // 50 below
        assert!(worth_rewriting_above(100, 199, 199)); // one left
        assert!(!worth_rewriting_above(100, 199, 200)); // wholly below: retention's
        assert!(!worth_rewriting_above(100, 100, 100));
    }

    fn batches(n: i64) -> Vec<CanonicalRecord> {
        (0..n)
            .map(|b| CanonicalRecord {
                base_offset: b * 100,
                partition_leader_epoch: 0,
                producer_id: -1,
                producer_epoch: -1,
                base_sequence: -1,
                is_transactional: false,
                is_control: false,
                compression: CompressionType::None,
                timestamp_type: TimestampType::CreateTime,
                base_timestamp: 1_700_000_000_000,
                max_timestamp: 1_700_000_000_099,
                records: (b * 100..b * 100 + 100)
                    .map(|o| CanonicalRecordEntry {
                        offset: o,
                        timestamp: 1_700_000_000_000 + o,
                        key: None,
                        value: Some(format!("{{\"level\":\"INFO\",\"service\":\"svc-{}\",\"message\":\"request handled\"}}", o % 7).into_bytes()),
                        headers: vec![],
                        attributes: 0,
                    })
                    .collect(),
                compressed_records_wire_bytes: Some(vec![7u8; 300]),
                original_v1_wire_format: None,
                original_v2_wire_format: None,
            })
            .collect()
    }

    async fn local_store(dir: &std::path::Path) -> Arc<dyn ObjectStore> {
        use crate::object_store::{ObjectStoreConfig, ObjectStoreFactory, StorageBackend};
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            connection: Default::default(),
            performance: Default::default(),
            retry: Default::default(),
            auth: Default::default(),
            default_metadata: None,
            encryption: None,
        };
        Arc::from(ObjectStoreFactory::create(config).await.unwrap())
    }

    /// `n` records of JSON as a producer sends them: one v2 wire batch,
    /// decoded as the WAL's batches are.
    fn produced(base: i64, n: i64, compression: CompressionType) -> CanonicalRecord {
        let entries = (base..base + n)
            .map(|o| CanonicalRecordEntry {
                offset: o,
                timestamp: 1_700_000_000_000 + o,
                key: (o % 3 != 0).then(|| format!("key-{o}").into_bytes()),
                value: (o % 7 != 0).then(|| {
                    format!(r#"{{"n":{o},"level":"info","body":"request {o} answered in {} ms","trace":"{:032x}"}}"#, o % 900, o * 7919)
                        .into_bytes()
                }),
                headers: vec![crate::canonical_record::RecordHeader { key: "h".into(), value: Some(vec![o as u8]) }],
                attributes: 0,
            })
            .collect();
        let mut built = CanonicalRecord::from_entries(entries, compression, TimestampType::CreateTime).unwrap();
        built.partition_leader_epoch = 4;
        let wire = built.to_kafka_batch().unwrap();
        CanonicalRecord::from_kafka_batch(&wire).unwrap()
    }

    fn same(a: &[CanonicalRecord], b: &[CanonicalRecord]) -> bool {
        bincode::serialize(a).unwrap() == bincode::serialize(b).unwrap()
    }

    /// Every batch reads back from a raw segment as it went in, whatever the
    /// producer compressed it with: the records, the wire bytes a fetch
    /// returns, the transaction fields.
    #[test]
    fn a_batch_reads_back_from_a_raw_segment_as_it_went_in() {
        let codecs = [CompressionType::None, CompressionType::Gzip, CompressionType::Snappy, CompressionType::Lz4, CompressionType::Zstd];
        let mut written: Vec<CanonicalRecord> =
            codecs.iter().enumerate().map(|(i, c)| produced(i as i64 * 500, 500, *c)).collect();
        // A transactional batch and its commit marker.
        let mut entries = produced(2500, 20, CompressionType::Zstd);
        entries.is_transactional = true;
        entries.producer_id = 77;
        entries.producer_epoch = 3;
        entries.base_sequence = 40;
        entries.original_v2_wire_format = None;
        entries.compressed_records_wire_bytes = None;
        written.push(CanonicalRecord::from_kafka_batch(&entries.to_kafka_batch().unwrap()).unwrap());
        let mut marker = produced(2520, 1, CompressionType::None);
        marker.is_transactional = true;
        marker.is_control = true;
        marker.producer_id = 77;
        marker.producer_epoch = 3;
        marker.original_v2_wire_format = None;
        marker.compressed_records_wire_bytes = None;
        written.push(CanonicalRecord::from_kafka_batch(&marker.to_kafka_batch().unwrap()).unwrap());
        assert!(written[5].is_transactional && written[6].is_control && written[5].producer_id == 77);
        // Batches that are not stored by their wire bytes alone: one built in
        // memory, and one trimmed after it was decoded.
        written.extend(batches(1).into_iter().map(|mut b| {
            b.base_offset += 3000;
            b.records.iter_mut().for_each(|r| r.offset += 3000);
            b
        }));
        let mut trimmed = produced(4000, 50, CompressionType::Zstd);
        trimmed.records.retain(|r| r.offset >= 4020);
        written.push(trimmed);

        let read = decode_raw_segment(&encode_raw_segment(&written).unwrap()).unwrap();
        assert_eq!(read.len(), written.len());
        for (r, w) in read.iter().zip(&written) {
            assert!(same(std::slice::from_ref(r), std::slice::from_ref(w)), "batch at {} changed", w.base_offset);
        }
        assert_eq!(read[8].records.len(), 30, "a trimmed batch stays trimmed");
        assert_eq!(read[4].to_kafka_batch().unwrap(), written[4].to_kafka_batch().unwrap());
    }

    /// Records a producer compressed are stored once (#269): the segment is
    /// about the size of the wire batches, not twice that.
    #[test]
    fn a_compressed_batch_is_stored_once() {
        for codec in [CompressionType::Zstd, CompressionType::Gzip, CompressionType::Snappy, CompressionType::Lz4] {
            let written: Vec<CanonicalRecord> = (0..40).map(|b| produced(b * 500, 500, codec)).collect();
            let wire: usize = written.iter().map(|b| b.original_v2_wire_format.as_ref().unwrap().len()).sum();
            let segment = encode_raw_segment(&written).unwrap().len();
            assert!(segment < wire + wire / 5, "{codec:?}: {segment} bytes for {wire} bytes of batches");
            assert!(same(&decode_raw_segment(&encode_raw_segment(&written).unwrap()).unwrap(), &written));
        }
        // The chunk index still says which offsets each chunk holds.
        let written: Vec<CanonicalRecord> = (0..40).map(|b| produced(b * 500, 500, CompressionType::None)).collect();
        let segment = encode_raw_segment(&written).unwrap();
        let (index, _) = parse_chunked_head(&segment).unwrap().unwrap().unwrap();
        assert!(index.len() > 1, "several chunks");
        assert_eq!((index[0].base_offset, index.last().unwrap().last_offset), (0, 19_999));
        assert!(index.windows(2).all(|w| w[0].last_offset + 1 == w[1].base_offset));
    }

    /// A fetch reads the WalIndexer's segment as its batches in offset order,
    /// whatever order they were written in.
    #[tokio::test]
    async fn a_raw_segment_reads_back_in_offset_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let key = archived_segment_key("read-t", 0, 0, 299);
        let mut written = batches(3);
        written.reverse();
        store.put(&key, bytes::Bytes::from(encode_raw_segment(&written).unwrap())).await.unwrap();
        let seg = read_raw_segment(store.as_ref(), &key).await.unwrap();
        let read = seg.read_range(store.as_ref(), 0, i64::MAX, usize::MAX).await.unwrap();
        assert_eq!(read.iter().map(|c| c.base_offset).collect::<Vec<_>>(), vec![0, 100, 200]);
        assert_eq!(read[1].records[5].value.as_deref(), written[1].records[5].value.as_deref());
    }

    /// A partition's raw segments `ranges`, as the indexer leaves them: the
    /// file, then its record in the metadata.
    async fn archive_raw(store: &dyn ObjectStore, metadata: &dyn MetadataStore, topic: &str, partition: i32, ranges: &[(i64, i64)]) {
        for &(lo, hi) in ranges {
            let key = archived_segment_key(topic, partition, lo, hi);
            store.put(&key, bytes::Bytes::from_static(b"raw")).await.unwrap();
            metadata.persist_segment_metadata(record(topic, partition, lo, hi)).await.unwrap();
        }
    }

    fn record(topic: &str, partition: i32, lo: i64, hi: i64) -> SegmentMetadata {
        SegmentMetadata {
            segment_id: format!("p{}-{}-{}", partition, lo, hi),
            topic: topic.to_string(),
            partition: partition as u32,
            start_offset: lo,
            end_offset: hi,
            size: 3,
            record_count: hi - lo + 1,
            path: archived_segment_key(topic, partition, lo, hi),
            created_at: chrono::Utc::now(),
        }
    }

    async fn recorded(metadata: &dyn MetadataStore, topic: &str, partition: i32) -> Vec<(i64, i64)> {
        let mut ranges: Vec<(i64, i64)> = metadata
            .list_segments(topic, Some(partition as u32))
            .await
            .unwrap()
            .into_iter()
            .map(|s| (s.start_offset, s.end_offset))
            .collect();
        ranges.sort_unstable();
        ranges
    }

    async fn held(store: &dyn ObjectStore, topic: &str, partition: i32) -> Vec<(i64, i64)> {
        list_archived_segments(store, topic, partition).await.unwrap().iter().map(|s| (s.base_offset, s.last_offset)).collect()
    }

    /// Retention and DeleteRecords: the records of the raw segments removed
    /// go with the files, those of the segments kept and of another partition
    /// stay. Up to v2.23.10 the files went and every record stayed.
    #[tokio::test]
    async fn a_trim_drops_the_records_of_the_segments_it_removes() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let metadata = chronik_common::metadata::InMemoryMetadataStore::new();
        archive_raw(store.as_ref(), &metadata, "t", 0, &[(0, 9), (10, 19), (20, 29), (30, 39)]).await;
        archive_raw(store.as_ref(), &metadata, "t", 1, &[(0, 9)]).await;

        // 20 falls inside no segment; 25 inside 20-29, which stays whole.
        for start in [20, 25] {
            let removed = trim_archive_below(store.as_ref(), None, &metadata, "t", 0, start).await.unwrap();
            assert_eq!(removed, if start == 20 { 2 } else { 0 });
            assert_eq!(held(store.as_ref(), "t", 0).await, [(20, 29), (30, 39)]);
            assert_eq!(recorded(&metadata, "t", 0).await, [(20, 29), (30, 39)]);
        }
        assert_eq!(recorded(&metadata, "t", 1).await, [(0, 9)], "another partition's records stay");

        // A copy moved to other nodes: everything goes.
        trim_archive_below(store.as_ref(), None, &metadata, "t", 0, i64::MAX).await.unwrap();
        assert!(held(store.as_ref(), "t", 0).await.is_empty());
        assert!(recorded(&metadata, "t", 0).await.is_empty());
        assert_eq!(recorded(&metadata, "t", 1).await, [(0, 9)]);
    }

    /// A record whose file is already gone (left by a version that never
    /// dropped one, or by a crash between the two) goes with the next trim of
    /// its partition, whatever its id looks like and wherever its offsets lie.
    #[tokio::test]
    async fn a_trim_drops_records_left_without_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let metadata = chronik_common::metadata::InMemoryMetadataStore::new();
        archive_raw(store.as_ref(), &metadata, "t", 0, &[(20, 29), (30, 39)]).await;
        for (lo, hi) in [(0, 9), (10, 19), (40, 49)] {
            let mut left = record("t", 0, lo, hi);
            left.segment_id = format!("{}-{}", lo, hi);
            metadata.persist_segment_metadata(left).await.unwrap();
        }
        assert_eq!(recorded(&metadata, "t", 0).await.len(), 5);

        assert_eq!(trim_archive_below(store.as_ref(), None, &metadata, "t", 0, 20).await.unwrap(), 0, "no file to remove");
        assert_eq!(recorded(&metadata, "t", 0).await, [(20, 29), (30, 39)]);
    }

    /// A follower's truncation and a topic's deletion: the records at or
    /// above the cut go with their files, a straddling segment's too.
    #[tokio::test]
    async fn a_cut_drops_the_records_of_the_segments_it_removes() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let metadata = chronik_common::metadata::InMemoryMetadataStore::new();
        archive_raw(store.as_ref(), &metadata, "t", 0, &[(0, 9), (10, 19), (20, 29), (30, 39)]).await;
        archive_raw(store.as_ref(), &metadata, "t", 1, &[(0, 9), (10, 19)]).await;

        // 25 is inside 20-29: the cut settles at 20.
        let cut = truncate_archive(store.as_ref(), None, &metadata, "t", 0, 25).await.unwrap();
        assert_eq!((cut.cut, cut.archived_end, cut.removed), (20, Some(20), 2));
        assert_eq!(recorded(&metadata, "t", 0).await, [(0, 9), (10, 19)]);
        assert_eq!(recorded(&metadata, "t", 1).await, [(0, 9), (10, 19)]);

        // A deleted topic is cut at 0.
        let cut = truncate_archive(store.as_ref(), None, &metadata, "t", 1, 0).await.unwrap();
        assert_eq!((cut.archived_end, cut.removed), (None, 2));
        assert!(recorded(&metadata, "t", 1).await.is_empty());
        assert_eq!(recorded(&metadata, "t", 0).await, [(0, 9), (10, 19)]);
    }

    /// The indexer writes a file, then its record. Records read before the
    /// store was listed are judged against that listing, so the record of a
    /// segment archived while a removal runs (not in what it read, or in the
    /// listing if it is) is never taken for one whose file is gone.
    #[tokio::test]
    async fn only_records_read_before_the_listing_are_judged_by_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let metadata = chronik_common::metadata::InMemoryMetadataStore::new();
        archive_raw(store.as_ref(), &metadata, "t", 0, &[(0, 9)]).await;
        metadata.persist_segment_metadata(record("t", 0, 90, 99)).await.unwrap(); // no file

        let before = recorded_segments(&metadata, "t", 0).await;
        let listing = list_archived_segments(store.as_ref(), "t", 0).await.unwrap();
        // Archived after the listing.
        archive_raw(store.as_ref(), &metadata, "t", 0, &[(10, 19)]).await;

        assert_eq!(forget_unheld(&metadata, "t", 0, before, &listing).await, 1);
        assert_eq!(recorded(&metadata, "t", 0).await, [(0, 9), (10, 19)]);
    }

    fn archived(base: i64, last: i64, size: u64, written_ms: u64) -> ArchivedSegment {
        ArchivedSegment {
            base_offset: base,
            last_offset: last,
            object_key: archived_segment_key("t", 0, base, last),
            size_bytes: size,
            last_modified_ms: written_ms,
        }
    }

    #[test]
    fn retention_deletes_whole_old_segments_oldest_first_and_keeps_the_newest() {
        const DAY: u64 = 86_400_000;
        let now = 100 * DAY;
        // Written on days 1, 2, 3, 99 and 100.
        let segs = vec![
            archived(0, 99, 10, DAY),
            archived(100, 199, 10, 2 * DAY),
            archived(200, 299, 10, 3 * DAY),
            archived(300, 399, 10, 99 * DAY),
            archived(400, 499, 10, now),
        ];
        let week = Some(7 * DAY as i64);
        assert_eq!(retention_start(&segs, week, None, now), Some(300));
        // Nothing set (or -1): nothing goes.
        assert_eq!(retention_start(&segs, None, None, now), None);
        assert_eq!(retention_start(&segs, Some(-1), Some(-1), now), None);
        // Everything expired: the newest still stays.
        assert_eq!(retention_start(&segs, Some(0), None, now + DAY), Some(400));
        // The first segment kept stops the scan (Kafka: oldest first).
        let mut gap = segs.clone();
        gap[1].last_modified_ms = now;
        assert_eq!(retention_start(&gap, week, None, now), Some(100));
        // retention.bytes: keep at least 25 bytes -> drop the oldest two
        // (50 -> 30; dropping a third would leave 20 < 25).
        assert_eq!(retention_start(&segs, None, Some(25), now), Some(200));
        // Either limit deletes.
        assert_eq!(retention_start(&segs, week, Some(1_000), now), Some(300));
        // A single segment is never deleted.
        assert_eq!(retention_start(&segs[..1], Some(0), Some(0), now), None);
    }

    /// Written chunked and compressed, read back identical.
    #[test]
    fn raw_segments_round_trip() {
        let records = batches(20);
        let plain = bincode::serialize(&records).unwrap();
        let encoded = encode_raw_segment(&records).unwrap();
        assert!(encoded.starts_with(RAW_SEGMENT_CHUNKED_MAGIC));
        assert!(encoded.len() * 4 < plain.len(), "{} compressed vs {} plain", encoded.len(), plain.len());
        assert_eq!(bincode::serialize(&decode_raw_segment(&encoded).unwrap()).unwrap(), plain);
        assert!(decode_raw_segment(&plain).is_err(), "only chunked segments are read");
        // An empty segment, and garbage, behave.
        assert!(decode_raw_segment(&encode_raw_segment(&[]).unwrap()).unwrap().is_empty());
        assert!(decode_raw_segment(b"CHRNKC1\n\x40\x00\x00\x00short").is_err());
    }

    /// Batches big enough to span chunks: 600 batches of 100 records of ~2KB.
    fn big_batches() -> Vec<CanonicalRecord> {
        let mut out = batches(600);
        for b in &mut out {
            b.compressed_records_wire_bytes = Some((0..2048).map(|i| (i % 251) as u8).collect());
        }
        out
    }

    #[test]
    fn a_large_segment_is_written_in_chunks_that_decode_to_the_same_batches() {
        let records = big_batches();
        let encoded = encode_raw_segment(&records).unwrap();
        let Some(Ok((index, _))) = parse_chunked_head(&encoded).unwrap() else { panic!("no index") };
        assert!(index.len() >= 3, "{} chunks", index.len());
        assert_eq!(index.first().unwrap().base_offset, 0);
        assert_eq!(index.last().unwrap().last_offset, 59_999);
        assert!(index.windows(2).all(|w| w[0].last_offset < w[1].base_offset));
        assert_eq!(
            bincode::serialize(&decode_raw_segment(&encoded).unwrap()).unwrap(),
            bincode::serialize(&records).unwrap()
        );
        // A head too short for its index asks for the bytes it needs.
        assert!(matches!(parse_chunked_head(&encoded[..14]).unwrap(), Some(Err(n)) if n > 14));
    }

    /// A fetch from the middle of a chunked segment reads the chunk holding
    /// its offset and stops at its budget, batches in offset order.
    #[tokio::test]
    async fn a_fetch_reads_only_the_chunks_it_needs() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let key = archived_segment_key("chunk-t", 0, 0, 59_999);
        store.put(&key, bytes::Bytes::from(encode_raw_segment(&big_batches()).unwrap())).await.unwrap();
        let seg = read_raw_segment(store.as_ref(), &key).await.unwrap();
        let got = seg.read_range(store.as_ref(), 30_050, i64::MAX, 1).await.unwrap();
        assert_eq!(got.first().map(|c| c.base_offset), Some(30_000), "starts at the batch holding the offset");
        assert!(got.windows(2).all(|w| w[0].base_offset < w[1].base_offset));
        assert!(got.len() < 600, "read {} batches for a 1-byte budget", got.len());
        let all = seg.read_range(store.as_ref(), 0, i64::MAX, usize::MAX).await.unwrap();
        assert_eq!(all.len(), 600);
        assert!(seg.read_range(store.as_ref(), 70_000, i64::MAX, 1).await.unwrap().is_empty());
    }

    /// Batches stored out of offset order across chunks still come back in
    /// order: a chunk overlapping what was gathered is read too.
    #[tokio::test]
    async fn out_of_order_batches_across_chunks_come_back_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let mut records = big_batches();
        let late = records.remove(10); // batch 1000..1099 stored at the end
        records.push(late);
        let key = archived_segment_key("ooo-t", 0, 0, 59_999);
        store.put(&key, bytes::Bytes::from(encode_raw_segment(&records).unwrap())).await.unwrap();
        let seg = read_raw_segment(store.as_ref(), &key).await.unwrap();
        let got = seg.read_range(store.as_ref(), 900, i64::MAX, 1).await.unwrap();
        let bases: Vec<i64> = got.iter().take(3).map(|c| c.base_offset).collect();
        assert_eq!(bases, vec![900, 1000, 1100], "the late batch is found and ordered");
    }

    #[test]
    fn keys_round_trip_and_reject_anything_else() {
        let key = archived_segment_key("orders", 3, 100, 199);
        assert_eq!(key, "segments/orders/3/100-199.segment");
        assert_eq!(parse_archived_segment_key(&key), Some((100, 199)));
        assert_eq!(parse_archived_segment_key("segments/orders/3/100-199.json"), None);
        assert_eq!(parse_archived_segment_key("segments/orders/3/abc-199.segment"), None);
        assert_eq!(parse_archived_segment_key("segments/orders/3/200-100.segment"), None);
    }

    #[test]
    fn a_cut_between_segments_stays_where_it_was_asked() {
        assert_eq!(settle_cut(200, &[(0, 99), (100, 199), (200, 299)]), 200);
    }

    #[test]
    fn a_straddling_segment_pulls_the_cut_down_to_its_base() {
        assert_eq!(settle_cut(150, &[(0, 99), (100, 199), (200, 299)]), 100);
    }

    #[test]
    fn overlapping_segments_settle_at_the_lowest_base_they_chain_to() {
        // The indexer re-archives a growing tail: 0-72, 0-105, 107-139, 107-168.
        // A cut at 120 straddles 107-139 and 107-168 → 107; nothing straddles 107.
        assert_eq!(settle_cut(120, &[(0, 72), (0, 105), (107, 139), (107, 168)]), 107);
        // A cut at 50 straddles both 0-72 and 0-105 → 0.
        assert_eq!(settle_cut(50, &[(0, 72), (0, 105), (107, 139)]), 0);
        // Chains: cut 150 → 120 (120-160) → 90 (90-130) → stop.
        assert_eq!(settle_cut(150, &[(0, 89), (90, 130), (120, 160)]), 90);
    }

    #[test]
    fn nothing_archived_leaves_the_cut_alone() {
        assert_eq!(settle_cut(42, &[]), 42);
    }
}
