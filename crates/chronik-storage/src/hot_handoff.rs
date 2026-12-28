//! Archives merged from the hot index's segments instead of indexed again from
//! the WAL (docs/design/ARCHIVE_FROM_HOT_INDEX.md).
//!
//! The hot index writes the archive's schema and settings, so when a WAL
//! segment is sealed the archive for its range is a merge of the hot index's
//! segments holding that range, the other offsets left out: no text is analyzed
//! a second time (a 300K-record archive of SearchBench logs: 0.9 CPU-s instead
//! of 6.2).
//!
//! The hot index keeps writing, merging and trimming meanwhile. Tantivy's merge
//! reopens segment files by name, and the hot writer's own merges delete files,
//! so the hand-off does not merge from the hot index itself: it takes a
//! [`IndexSnapshot`], every file of the committed segments as a shared reference
//! to its bytes (a file opened from a `RamDirectory` stays readable after it is
//! deleted there), and merges from that. No lock is held during the merge.
//!
//! An archive is built from the hot index only when it holds exactly the WAL
//! segment's records ([`archive_range`]); anything else (a follower, which has
//! no hot index for the partition; a hot index that skipped records at its cap;
//! a late record) builds from the WAL as before.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chronik_common::{Error, Result};
use tantivy::directory::{Directory, FileHandle, OwnedBytes, RamDirectory};
use tantivy::fastfield::{write_alive_bitset, AliveBitSet};
use tantivy::index::SegmentReader;
use tantivy::{BitSet, Index};

use crate::canonical_record::CanonicalRecord;
use crate::tantivy_segment::{archive_settings, SegmentMetadata, TantivySegmentWriter};
use crate::tar_directory::TarDirectory;

/// Times a snapshot is retried when the index changed while it was taken.
const SNAPSHOT_ATTEMPTS: usize = 8;

/// The committed segments of an index, readable while its writer goes on.
#[derive(Clone)]
pub struct IndexSnapshot {
    directory: TarDirectory,
}

impl IndexSnapshot {
    /// Snapshot `index`'s committed segments: an index in memory over `raw`
    /// (its `RamDirectory`, whose files keep the footers the snapshot's index
    /// checks; Tantivy's managed directory strips them on open), whose
    /// writer may be committing and merging meanwhile.
    ///
    /// The segment list is read, then a reference to each of its files; a
    /// merge that ends in between removes segments from the list and deletes
    /// their files, so the list is read again and the snapshot retaken unless
    /// it still names the same segments with the same deletes.
    pub fn take(index: &Index, raw: &RamDirectory) -> Result<Self> {
        let key = |meta: &tantivy::IndexMeta| {
            meta.segments
                .iter()
                .map(|s| (s.id(), s.delete_opstamp()))
                .collect::<Vec<_>>()
        };
        for _ in 0..SNAPSHOT_ATTEMPTS {
            let meta = index.load_metas().map_err(tantivy_error)?;
            let mut handles: HashMap<String, Arc<dyn FileHandle>> = HashMap::new();
            // Candidates that do not exist (a component a segment lacks) are
            // simply absent; a deleted file shows as a changed segment list.
            for path in meta.list_segment_files() {
                if let Ok(handle) = raw.get_file_handle(&path) {
                    handles.insert(format!("index/{}", path.display()), handle);
                }
            }
            let again = index.load_metas().map_err(tantivy_error)?;
            if key(&again) != key(&meta) {
                continue;
            }
            let meta_json = serde_json::to_vec(&meta)
                .map_err(|e| Error::Internal(format!("snapshot meta: {e}")))?;
            handles.insert("index/meta.json".into(), Arc::new(OwnedBytes::new(meta_json)));
            return Ok(Self { directory: TarDirectory::from_handles(&handles, "index") });
        }
        Err(Error::Internal(format!(
            "the index changed during {SNAPSHOT_ATTEMPTS} snapshot attempts in a row"
        )))
    }

    /// The snapshot as an index (read-only).
    pub fn open(&self) -> Result<Index> {
        Index::open(self.directory.clone()).map_err(tantivy_error)
    }
}

/// Where the WAL indexer takes hot index snapshots from: the hot text index,
/// which lives in a crate above this one.
#[async_trait::async_trait]
pub trait HotArchiveSource: Send + Sync + 'static {
    /// A snapshot of `(topic, partition)`'s hot index; `None` when it holds
    /// none or the snapshot fails.
    async fn snapshot(&self, topic: &str, partition: i32) -> Option<IndexSnapshot>;
    /// An archive of a sealed segment was built: from a snapshot
    /// (`from_hot`), or from the WAL after the snapshot was taken.
    fn built(&self, from_hot: bool);
}

/// The archive metadata a writer would record for `records` (one sealed
/// segment's, in offset order), and every record's offset.
pub fn range_of(topic: &str, partition: i32, records: &[CanonicalRecord]) -> (SegmentMetadata, Vec<i64>) {
    let base_offset = records.first().map_or(0, |r| r.base_offset);
    let mut metadata = SegmentMetadata {
        topic: topic.to_string(),
        partition,
        base_offset,
        last_offset: base_offset - 1,
        record_count: 0,
        min_timestamp: i64::MAX,
        max_timestamp: i64::MIN,
        created_at: chrono::Utc::now().timestamp(),
        compression: crate::canonical_record::CompressionType::None,
    };
    let mut offsets = Vec::with_capacity(records.iter().map(|r| r.records.len()).sum());
    for record in records.iter().flat_map(|batch| &batch.records) {
        offsets.push(record.offset);
        metadata.last_offset = record.offset;
        metadata.record_count += 1;
        metadata.min_timestamp = metadata.min_timestamp.min(record.timestamp);
        metadata.max_timestamp = metadata.max_timestamp.max(record.timestamp);
    }
    (metadata, offsets)
}

/// What [`archive_range`] made of a range.
#[derive(Debug)]
pub enum Handoff {
    /// The archive, packed in the output directory.
    Built(PathBuf),
    /// The snapshot does not hold exactly the range's records; build from the
    /// WAL.
    Incomplete(String),
}

/// Merge the documents of `snapshot` whose offsets are the WAL segment's
/// (`offsets`, ascending, from `metadata.base_offset` to
/// `metadata.last_offset`) into one archive in `output_dir`, packed as an
/// archive build packs it. [`Handoff::Incomplete`] unless the snapshot holds
/// every one of those offsets and no other offset of the range, once; or
/// when the build memory budget has no room for the merged index.
pub fn archive_range(
    snapshot: &IndexSnapshot,
    offsets: &[i64],
    metadata: &SegmentMetadata,
    output_dir: &Path,
) -> Result<Handoff> {
    let (base, last) = (metadata.base_offset, metadata.last_offset);
    if offsets.is_empty() || offsets.len() != metadata.record_count || last < base {
        return Ok(Handoff::Incomplete("no records".into()));
    }
    let span = u32::try_from(last - base + 1)
        .map_err(|_| Error::Internal(format!("offset range {base}..={last} too wide")))?;
    let mut wanted = BitSet::with_max_value(span);
    for &o in offsets {
        if o < base || o > last {
            return Ok(Handoff::Incomplete(format!("offset {o} outside {base}..={last}")));
        }
        wanted.insert((o - base) as u32);
    }

    let index = snapshot.open()?;
    let mut seen = BitSet::with_max_value(span);
    let mut segments = Vec::new();
    let mut alive = Vec::new();
    let mut bytes = 0u64;
    for segment in index.searchable_segments().map_err(tantivy_error)? {
        let reader = SegmentReader::open(&segment).map_err(tantivy_error)?;
        let column = reader.fast_fields().i64("_offset").map_err(tantivy_error)?;
        if reader.num_docs() == 0 || column.max_value() < base || column.min_value() > last {
            continue;
        }
        let mut keep = BitSet::with_max_value(reader.max_doc());
        let mut kept = 0u64;
        for doc in 0..reader.max_doc() {
            if reader.alive_bitset().is_some_and(|a| a.is_deleted(doc)) {
                continue;
            }
            let Some(o) = column.first(doc) else { continue };
            if o < base || o > last {
                continue;
            }
            let at = (o - base) as u32;
            if !wanted.contains(at) {
                return Ok(Handoff::Incomplete(format!("offset {o} is not in the WAL segment")));
            }
            if !seen.insert(at) {
                return Ok(Handoff::Incomplete(format!("offset {o} indexed twice")));
            }
            keep.insert(doc);
            kept += 1;
        }
        if kept == 0 {
            continue;
        }
        let mut encoded = Vec::new();
        write_alive_bitset(&keep, &mut encoded)
            .map_err(|e| Error::Internal(format!("alive bitset: {e}")))?;
        bytes += segment_bytes(&reader) * kept / reader.max_doc().max(1) as u64;
        segments.push(segment);
        alive.push(Some(AliveBitSet::open(OwnedBytes::new(encoded))));
    }
    if seen.len() != offsets.len() {
        return Ok(Handoff::Incomplete(format!(
            "the hot index holds {} of the segment's {} records",
            seen.len(),
            offsets.len()
        )));
    }

    // The merged index is held in memory until it is packed, as an in-memory
    // archive build's is; without room, the WAL build decides where to build.
    let Some(reservation) = crate::build_memory::reserve(bytes.saturating_mul(2)) else {
        return Ok(Handoff::Incomplete("no room in the archive build memory".into()));
    };
    let raw = RamDirectory::create();
    let merged = tantivy::indexer::merge_filtered_segments(&segments, archive_settings(), alive, raw.clone())
        .map_err(tantivy_error)?;
    crate::text_analysis::register_analyzer(&merged);
    let path = TantivySegmentWriter::pack_ram_index(&merged, raw, Some(reservation), metadata, output_dir)?;
    Ok(Handoff::Built(path))
}

/// Bytes of a segment's files.
fn segment_bytes(reader: &SegmentReader) -> u64 {
    reader.space_usage().map(|u| u.total().get_bytes()).unwrap_or(0)
}

fn tantivy_error(e: tantivy::TantivyError) -> Error {
    Error::Internal(format!("tantivy: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical_record::{
        CanonicalRecord, CanonicalRecordEntry, CompressionType, RecordHeader, TimestampType,
    };
    use crate::tantivy_segment::{archive_document, SchemaFields, TantivySegmentReader};
    use tantivy::collector::Count;
    use tantivy::query::TermQuery;
    use tantivy::schema::IndexRecordOption;
    use tantivy::{IndexWriter, Term};

    const PARTITION: i32 = 3;

    /// Batches of 50 records, offsets `0..n`, JSON values with words that
    /// repeat across records.
    fn batches(n: i64) -> Vec<CanonicalRecord> {
        let words = ["error", "timeout", "charge", "cart", "frontend"];
        (0..n)
            .step_by(50)
            .map(|base| {
                let records: Vec<CanonicalRecordEntry> = (base..(base + 50).min(n))
                    .map(|o| CanonicalRecordEntry {
                        offset: o,
                        timestamp: 1_700_000_000_000 + o * 7,
                        key: (o % 3 == 0).then(|| format!("k{o}").into_bytes()),
                        value: Some(
                            format!(
                                r#"{{"Body":"{} {} {o}","ServiceName":"svc{}","SeverityNumber":{}}}"#,
                                words[(o % 5) as usize],
                                words[(o % 3) as usize],
                                o % 4,
                                o % 9
                            )
                            .into_bytes(),
                        ),
                        headers: vec![RecordHeader { key: "h".into(), value: Some(format!("{o}").into_bytes()) }],
                        attributes: 0,
                    })
                    .collect();
                CanonicalRecord {
                    base_offset: base,
                    partition_leader_epoch: 2,
                    producer_id: 77,
                    producer_epoch: 1,
                    base_sequence: base as i32,
                    is_transactional: false,
                    is_control: false,
                    compression: CompressionType::None,
                    timestamp_type: TimestampType::CreateTime,
                    base_timestamp: records[0].timestamp,
                    max_timestamp: records.last().unwrap().timestamp,
                    records,
                    compressed_records_wire_bytes: None,
                    original_v1_wire_format: None,
                    original_v2_wire_format: None,
                }
            })
            .collect()
    }

    /// An index shaped as the hot index keeps it: archive schema and settings,
    /// one small writer, a commit every `commit_every` records, small segments
    /// merged as the hot index merges them.
    fn hot_index(batches: &[CanonicalRecord], commit_every: usize) -> (Index, RamDirectory, IndexWriter) {
        let (schema, fields) = SchemaFields::build_schema();
        let raw = RamDirectory::create();
        let index = Index::create(raw.clone(), schema, archive_settings()).unwrap();
        crate::text_analysis::register_analyzer(&index);
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        let mut policy = tantivy::indexer::LogMergePolicy::default();
        policy.set_max_docs_before_merge(300);
        writer.set_merge_policy(Box::new(policy));
        let mut since = 0;
        for c in batches {
            for i in 0..c.records.len() {
                writer.add_document(archive_document(&fields, c, i, PARTITION, true).unwrap()).unwrap();
                since += 1;
                if since >= commit_every {
                    writer.commit().unwrap();
                    since = 0;
                }
            }
        }
        writer.commit().unwrap();
        (index, raw, writer)
    }

    /// The WAL build of `[base, last]` and its metadata.
    fn wal_archive(batches: &[CanonicalRecord], base: i64, last: i64, out: &Path) -> (PathBuf, SegmentMetadata) {
        let mut w = TantivySegmentWriter::new_in_ram("t".into(), PARTITION, base).unwrap();
        // As the hot index here (`archive_document(.., true)`): with the `value` text.
        w.set_value_text_for_json(true);
        for c in batches {
            let mut c = c.clone();
            c.records.retain(|r| r.offset >= base && r.offset <= last);
            if !c.records.is_empty() {
                // Sequence numbers follow the record's place in its batch.
                c.base_sequence += (c.records[0].offset - c.base_offset) as i32;
                c.base_offset = c.records[0].offset;
                w.write_batch(&c).unwrap();
            }
        }
        w.commit_and_serialize(out).unwrap()
    }

    fn offsets(base: i64, last: i64) -> Vec<i64> {
        (base..=last).collect()
    }

    /// Records, doc order and term counts of an archive, for comparison.
    fn contents(path: &Path, base: i64, last: i64) -> (String, Vec<i64>, Vec<usize>) {
        let r = TantivySegmentReader::open_tar_file(path).unwrap();
        let records = format!("{:?}", r.query_by_offset_range(base, last).unwrap());
        let s = r.searcher();
        let mut order = Vec::new();
        for sr in s.segment_readers() {
            let col = sr.fast_fields().i64("_offset").unwrap();
            order.extend((0..sr.max_doc()).filter_map(|d| col.first(d)));
        }
        let (_, f) = SchemaFields::build_schema();
        let mut counts = Vec::new();
        for (path, word) in [("Body", "error"), ("Body", "timeout"), ("ServiceName", "svc2")] {
            let mut t = Term::from_field_json_path(f.json, path, false);
            t.append_type_and_str(word);
            counts.push(s.search(&TermQuery::new(t, IndexRecordOption::Basic), &Count).unwrap());
        }
        counts.push(s.search(&TermQuery::new(Term::from_field_text(f.value_text, "charg"), IndexRecordOption::Basic), &Count).unwrap());
        (records, order, counts)
    }

    /// A range starting and ending inside hot segments, out of an index that
    /// also trimmed its oldest records: the merged archive holds what the WAL
    /// build holds, newest first, in one segment.
    #[test]
    fn a_hot_range_merges_into_the_archive_the_wal_builds() {
        let b = batches(2_000);
        let (index, raw, mut writer) = hot_index(&b, 170);
        // The hot index trims archived records by deleting them.
        writer.delete_query(Box::new(tantivy::query::RangeQuery::new(
            std::ops::Bound::Unbounded,
            std::ops::Bound::Excluded(Term::from_field_i64(SchemaFields::build_schema().1.offset, 100)),
        ))).unwrap();
        writer.commit().unwrap();
        let (base, last) = (333, 1_444);
        let out = tempfile::tempdir().unwrap();
        let (wal_path, metadata) = wal_archive(&b, base, last, &out.path().join("wal"));

        let snapshot = IndexSnapshot::take(&index, &raw).unwrap();
        assert!(index.searchable_segments().unwrap().len() > 2, "the range spans several hot segments");
        let Handoff::Built(hot_path) = archive_range(&snapshot, &offsets(base, last), &metadata, &out.path().join("hot")).unwrap() else {
            panic!("the hot index holds the whole range")
        };

        let (wal_records, wal_order, wal_counts) = contents(&wal_path, base, last);
        let (hot_records, hot_order, hot_counts) = contents(&hot_path, base, last);
        assert_eq!(hot_records, wal_records, "stored records");
        assert_eq!(hot_counts, wal_counts, "term counts");
        let mut expected: Vec<i64> = (base..=last).collect();
        expected.reverse();
        assert_eq!(hot_order, expected, "one segment, newest first");
        assert_eq!(wal_order.len(), hot_order.len());
        assert_eq!(TantivySegmentReader::open_tar_file(&hot_path).unwrap().searcher().segment_readers().len(), 1);
        assert!(std::path::Path::new(&crate::term_filter::term_filter_key(&hot_path.to_string_lossy())).exists());
        assert_eq!(token_totals(&hot_path), token_totals(&wal_path), "token totals (BM25 field lengths)");
    }

    /// Records long enough that their field lengths are stored rounded: the
    /// merged archive still counts the tokens the WAL build counts.
    #[test]
    fn a_hot_range_counts_the_tokens_of_long_records() {
        let mut b = batches(1_200);
        for c in &mut b {
            for r in &mut c.records {
                let words: Vec<String> =
                    (0..(40 + r.offset % 97)).map(|i| format!("w{}", (r.offset * 31 + i) % 500)).collect();
                r.value = Some(
                    format!(r#"{{"Body":"{}","ServiceName":"svc{}"}}"#, words.join(" "), r.offset % 4).into_bytes(),
                );
            }
        }
        let (index, raw, _writer) = hot_index(&b, 170);
        let (base, last) = (250, 1_049);
        let out = tempfile::tempdir().unwrap();
        let (wal_path, metadata) = wal_archive(&b, base, last, &out.path().join("wal"));
        let snapshot = IndexSnapshot::take(&index, &raw).unwrap();
        let Handoff::Built(hot_path) =
            archive_range(&snapshot, &offsets(base, last), &metadata, &out.path().join("hot")).unwrap()
        else {
            panic!("the hot index holds the whole range")
        };
        assert_eq!(token_totals(&hot_path), token_totals(&wal_path), "token totals (BM25 field lengths)");
    }

    /// Each indexed field's token total, which BM25 divides by the document
    /// count for the average field length.
    fn token_totals(path: &Path) -> Vec<(String, u64)> {
        let r = TantivySegmentReader::open_tar_file(path).unwrap();
        let s = r.searcher();
        let schema = s.schema();
        let mut totals = Vec::new();
        for (field, entry) in schema.fields() {
            if !entry.is_indexed() {
                continue;
            }
            let n: u64 = s.segment_readers().iter().map(|sr| sr.inverted_index(field).unwrap().total_num_tokens()).sum();
            totals.push((entry.name().to_string(), n));
        }
        totals
    }

    /// The hot writer goes on (commits, merges everything, collects the
    /// merged-away files) after the snapshot: the snapshot still merges.
    #[test]
    fn a_snapshot_outlives_the_hot_writers_merges() {
        let b = batches(1_000);
        let (index, raw, mut writer) = hot_index(&b, 90);
        let snapshot = IndexSnapshot::take(&index, &raw).unwrap();
        let old_files = index.load_metas().unwrap().list_segment_files();
        let ids = index.searchable_segment_ids().unwrap();
        writer.merge(&ids).wait().unwrap();
        writer.garbage_collect_files().wait().unwrap();
        assert_eq!(index.searchable_segment_ids().unwrap().len(), 1, "the snapshot's segments are gone");
        assert!(
            old_files.iter().all(|p| !raw.exists(p).unwrap()),
            "the merged-away segments' files are deleted from the hot index's directory"
        );

        let out = tempfile::tempdir().unwrap();
        let (_, metadata) = wal_archive(&b, 0, 999, &out.path().join("wal"));
        let built = archive_range(&snapshot, &offsets(0, 999), &metadata, &out.path().join("hot")).unwrap();
        assert!(matches!(built, Handoff::Built(_)), "{built:?}");
    }

    /// Only exactly the WAL segment's records: a record the hot index lacks,
    /// one the WAL segment lacks, or no hot index at all, and the WAL builds.
    #[test]
    fn anything_but_the_exact_records_leaves_it_to_the_wal() {
        let b = batches(600);
        let out = tempfile::tempdir().unwrap();
        let (_, metadata) = wal_archive(&b, 100, 499, &out.path().join("wal"));

        // The hot index lost a record (skipped at its cap, say).
        let mut gap = b.clone();
        gap[5].records.retain(|r| r.offset != 260);
        let (index, raw, _w) = hot_index(&gap, 100);
        let got = archive_range(&IndexSnapshot::take(&index, &raw).unwrap(), &offsets(100, 499), &metadata, out.path()).unwrap();
        assert!(matches!(got, Handoff::Incomplete(_)), "{got:?}");

        // The WAL segment lacks an offset the hot index holds.
        let (index, raw, _w) = hot_index(&b, 100);
        let mut fewer = offsets(100, 499);
        fewer.retain(|&o| o != 300);
        let mut short = metadata.clone();
        short.record_count -= 1;
        let got = archive_range(&IndexSnapshot::take(&index, &raw).unwrap(), &fewer, &short, out.path()).unwrap();
        assert!(matches!(got, Handoff::Incomplete(_)), "{got:?}");

        // A record indexed twice (re-added after a restart, say).
        let mut twice = b.clone();
        twice.push(b[4].clone());
        let (index, raw, _w) = hot_index(&twice, 100);
        let got = archive_range(&IndexSnapshot::take(&index, &raw).unwrap(), &offsets(100, 499), &metadata, out.path()).unwrap();
        assert!(matches!(got, Handoff::Incomplete(_)), "{got:?}");

        // Nothing of the range (a follower's empty hot index).
        let (index, raw, _w) = hot_index(&b[..2], 100);
        let got = archive_range(&IndexSnapshot::take(&index, &raw).unwrap(), &offsets(100, 499), &metadata, out.path()).unwrap();
        assert!(matches!(got, Handoff::Incomplete(_)), "{got:?}");
    }
}
