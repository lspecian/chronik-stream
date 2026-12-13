//! Test helper: real archives, written by the indexer's writer, packed and
//! opened in place as searches open them.

use chronik_storage::canonical_record::{CanonicalRecord, CanonicalRecordEntry, CompressionType, TimestampType};
use chronik_storage::TantivySegmentReader;

/// `segments` archives of `per` records each, record `o` (its offset) holding
/// the JSON value `value(o)` and the record timestamp `1_700_000_000_000 + o`.
pub(crate) fn archives(
    segments: i64,
    per: i64,
    value: impl Fn(i64) -> serde_json::Value,
) -> (tempfile::TempDir, Vec<TantivySegmentReader>) {
    let (dir, tars) = archive_files(segments, per, value);
    let readers = tars
        .iter()
        .map(|tar| {
            let reader = TantivySegmentReader::open_tar_file(tar).unwrap().unwrap();
            reader.verify().unwrap();
            reader
        })
        .collect();
    (dir, readers)
}

/// The archives of [`archives`], as tar files.
pub(crate) fn archive_files(
    segments: i64,
    per: i64,
    value: impl Fn(i64) -> serde_json::Value,
) -> (tempfile::TempDir, Vec<std::path::PathBuf>) {
    archive_files_stamped(segments, per, |o| 1_700_000_000_000 + o, false, value)
}

/// [`archives`] with record `o` stamped `stamp(o)` (epoch milliseconds), each
/// one Tantivy segment as merged and reindexed archives are.
pub(crate) fn archives_stamped(
    segments: i64,
    per: i64,
    stamp: impl Fn(i64) -> i64,
    value: impl Fn(i64) -> serde_json::Value,
) -> (tempfile::TempDir, Vec<TantivySegmentReader>) {
    let (dir, tars) = archive_files_stamped(segments, per, stamp, true, value);
    let readers = tars.iter().map(|tar| TantivySegmentReader::open_tar_file(tar).unwrap().unwrap()).collect();
    (dir, readers)
}

/// [`archive_files`] with record `o` stamped `stamp(o)`, built as one segment
/// when `single`.
pub(crate) fn archive_files_stamped(
    segments: i64,
    per: i64,
    stamp: impl Fn(i64) -> i64,
    single: bool,
    value: impl Fn(i64) -> serde_json::Value,
) -> (tempfile::TempDir, Vec<std::path::PathBuf>) {
    let dir = tempfile::tempdir().unwrap();
    let mut tars = Vec::new();
    for s in 0..segments {
        let base = s * per;
        let records = (base..base + per)
            .map(|o| CanonicalRecordEntry {
                offset: o,
                timestamp: stamp(o),
                key: None,
                value: Some(value(o).to_string().into_bytes()),
                headers: vec![],
                attributes: 0,
            })
            .collect();
        let batch = CanonicalRecord {
            base_offset: base,
            partition_leader_epoch: 0,
            producer_id: -1,
            producer_epoch: -1,
            base_sequence: -1,
            is_transactional: false,
            is_control: false,
            compression: CompressionType::None,
            timestamp_type: TimestampType::CreateTime,
            base_timestamp: stamp(base),
            max_timestamp: (base..base + per).map(&stamp).max().unwrap_or(0),
            records,
            compressed_records_wire_bytes: None,
            original_v1_wire_format: None,
            original_v2_wire_format: None,
        };
        let mut w = chronik_storage::TantivySegmentWriter::new("t".into(), 0, base).unwrap();
        w.set_single_segment(single);
        w.write_batch(&batch).unwrap();
        let out = dir.path().join(format!("out-{s}"));
        let (tar, _) = w.commit_and_serialize(&out).unwrap();
        tars.push(tar);
    }
    (dir, tars)
}
