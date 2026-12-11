//! Tantivy-based segment storage for CanonicalRecord (Tantivy 0.24 API).

use crate::canonical_record::{CanonicalRecord, CanonicalRecordEntry, RecordHeader, CompressionType};
use crate::object_store::ObjectStore;
use crate::text_analysis;
use chronik_common::{Result, Error};
use tantivy::{
    doc, schema::*, Index, IndexWriter, IndexReader, query::RangeQuery, Term,
    DateTime as TantivyDateTime, TantivyDocument,
};
use serde::{Serialize, Deserialize};

use std::path::{Path, PathBuf};
use std::fs::{self, File};
use std::sync::Arc;
use bytes::Bytes;
use flate2::read::GzDecoder;

/// Tantivy schema fields for storing CanonicalRecord
#[derive(Debug, Clone)]
pub struct SchemaFields {
    pub offset: Field,
    pub timestamp: Field,
    pub key: Field,
    pub value: Field,
    pub headers_json: Field,
    pub attributes: Field,
    pub base_offset: Field,
    pub partition_leader_epoch: Field,
    pub producer_id: Field,
    pub producer_epoch: Field,
    pub base_sequence: Field,
    pub sequence: Field,
    pub is_transactional: Field,
    pub is_control: Field,
    pub compression: Field,
    pub timestamp_type: Field,
    /// Tokenized, searchable copy of the record value (UTF-8, lossy): what
    /// full-text `/_search` on `value` matches against. Indexed, not stored:
    /// the record is stored once, as the raw `_value` bytes that hits and
    /// offset reads return. Archives written up to v2.22.2 stored this copy
    /// too (10% of an archive).
    pub value_text: Field,
    /// Partition, INDEXED so a hit can be uniquely identified by
    /// `(partition, offset)` — offset alone collides across partitions.
    pub partition: Field,
    /// Field-level index of a JSON-object value (see [`crate::json_index`]).
    /// LAST in the schema on purpose: readers rebuild these field ids from
    /// code and apply them to archives written before it existed, so every
    /// earlier id must stay where it was. Not stored; rebuilt from `_value`
    /// whenever documents are copied out of the stored form.
    pub json: Field,
}

impl SchemaFields {
    pub fn build_schema() -> (Schema, Self) {
        let mut schema_builder = Schema::builder();

        let offset = schema_builder.add_i64_field("_offset", INDEXED | STORED | FAST);
        let timestamp = schema_builder.add_date_field("_ts", INDEXED | STORED | FAST);
        let key = schema_builder.add_bytes_field("_key", STORED);
        let value = schema_builder.add_bytes_field("_value", STORED);
        let headers_json = schema_builder.add_text_field("_headers", TEXT | STORED);
        let attributes = schema_builder.add_i64_field("_attributes", STORED);
        let base_offset = schema_builder.add_i64_field("_base_offset", STORED);
        let partition_leader_epoch = schema_builder.add_i64_field("_partition_leader_epoch", STORED);
        let producer_id = schema_builder.add_i64_field("_producer_id", STORED | FAST);
        let producer_epoch = schema_builder.add_i64_field("_producer_epoch", STORED);
        let base_sequence = schema_builder.add_i64_field("_base_sequence", STORED);
        let sequence = schema_builder.add_i64_field("_sequence", STORED);
        let is_transactional = schema_builder.add_bool_field("_is_transactional", STORED);
        let is_control = schema_builder.add_bool_field("_is_control", STORED);
        let compression = schema_builder.add_u64_field("_compression", STORED);
        let timestamp_type = schema_builder.add_u64_field("_timestamp_type", STORED);
        // Content-searchable value + indexed partition (see field docs).
        let value_text = schema_builder.add_text_field("value", TEXT);
        let partition = schema_builder.add_i64_field("partition", INDEXED | STORED | FAST);
        let json = schema_builder.add_json_field(
            crate::json_index::JSON_FIELD,
            crate::json_index::json_field_options(),
        );

        let schema = schema_builder.build();

        (schema, SchemaFields {
            offset, timestamp, key, value, headers_json, attributes,
            base_offset, partition_leader_epoch, producer_id, producer_epoch,
            base_sequence, sequence, is_transactional, is_control,
            compression, timestamp_type, value_text, partition, json,
        })
    }
}

/// Index a JSON-object record value into the segment's JSON field; anything
/// else (non-JSON, arrays, scalars) is left to the `value` text field.
/// Returns whether it was a JSON object.
fn add_json_document(doc: &mut TantivyDocument, json_field: Field, value: &[u8]) -> bool {
    match crate::json_index::json_object(value) {
        Some(object) => {
            doc.add_object(
                json_field,
                object.into_iter().map(|(k, v)| (k, v.into())).collect(),
            );
            true
        }
        None => false,
    }
}

/// Archives keep their records newest first: highest offset first (Tantivy
/// index sorting on `_offset`, descending; merges of such archives stay
/// sorted). Search ranks equal scores by timestamp second, then offset, newest
/// first, and Tantivy reads matches in document order: when an archive's
/// timestamps do not go back as offsets rise (broker timestamps never do,
/// producer timestamps rarely), its document order is that rank order, so a
/// search stops reading ties once its page is full and `match_all` reads only
/// its first records. Stored oldest first, every tie beat the ones before it,
/// and a 3.3M-record merged archive was read whole on every search (match_all
/// 27 ms, a common term 12 ms at 10M records).
///
/// Not `_ts`: a sort keeps records of one second in the order they were
/// added, oldest first, and a burst puts hundreds of thousands in one second.
///
/// Stored documents are compressed with zstd (level 3) in 64 KB blocks, not
/// Tantivy's default LZ4 in 16 KB blocks: log records repeat their keys and
/// most of their text, and a 1.37M-record archive of OTel logs went from 222
/// to 168 MB (256 KB blocks: 158 MB, for four times the bytes a hit
/// decompresses). Archives written before keep their LZ4 blocks and stay
/// readable; merges never mix the two (`archive_merge` merges one schema and
/// settings at a time).
pub fn archive_settings() -> tantivy::IndexSettings {
    tantivy::IndexSettings {
        sort_by_field: Some(tantivy::IndexSortByField { field: "_offset".to_string(), order: tantivy::Order::Desc }),
        docstore_compression: tantivy::store::Compressor::Zstd(tantivy::store::ZstdCompressor { compression_level: Some(3) }),
        docstore_blocksize: 64 * 1024,
        ..Default::default()
    }
}

/// Metadata for a Tantivy segment
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentMetadata {
    pub topic: String,
    pub partition: i32,
    pub base_offset: i64,
    pub last_offset: i64,
    pub record_count: usize,
    pub min_timestamp: i64,
    pub max_timestamp: i64,
    pub created_at: i64,
    pub compression: CompressionType,
    /// How the archive's term dictionaries are laid out. Absent in archives
    /// written before sstable dictionaries (see [`TermDictionary`]).
    #[serde(default)]
    pub term_dictionary: TermDictionary,
}

/// The format of an archive's term dictionaries.
///
/// Tantivy chooses it when it is built (the `quickwit` feature: sstable) and
/// records it nowhere, so a binary reading the other format finds no terms
/// and answers nothing, without an error. Archives say which they hold, and
/// one of another format is refused ([`TantivySegmentReader`] opens fail with
/// [`OUTDATED_TERM_DICTIONARY`]), kept out of searches and rebuilt from the
/// raw tier (`archive_health`).
///
/// sstable reads one block of a field's dictionary per term looked up; the
/// FST was read whole on a field's first use (34 MB of the JSON field per
/// 1B-record archive), which on S3 was fetched before the first posting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TermDictionary {
    /// Written up to v2.22.x (an archive without the field).
    #[default]
    Fst,
    Sstable,
}

/// The dictionary format this binary reads and writes.
pub const TERM_DICTIONARY: TermDictionary = TermDictionary::Sstable;

/// Start of the error an archive of another dictionary format is refused with.
pub const OUTDATED_TERM_DICTIONARY: &str = "archive written with another term dictionary format";

/// Whether `e` refused an archive written with another dictionary format.
pub fn is_outdated(e: &Error) -> bool {
    e.to_string().contains(OUTDATED_TERM_DICTIONARY)
}

/// Refuse an archive whose dictionaries this binary cannot read.
fn readable(metadata: &SegmentMetadata) -> Result<()> {
    if metadata.term_dictionary == TERM_DICTIONARY {
        return Ok(());
    }
    Err(Error::Storage(format!(
        "{OUTDATED_TERM_DICTIONARY} ({:?}; this version reads {:?}): it is rebuilt from the raw tier",
        metadata.term_dictionary, TERM_DICTIONARY
    )))
}

/// Indexing threads of an archive writer (see `with_index`).
const ARCHIVE_WRITER_THREADS: usize = 2;
/// Memory budget of an archive writer, shared by its threads.
const ARCHIVE_WRITER_HEAP_BYTES: usize = 256 * 1024 * 1024;
/// More live writers than this is logged: builds (at most 16 at once), merges
/// and reindexes together stay under it.
const LIVE_WRITERS_WARN: usize = 24;

/// Diagnostic: number of TantivySegmentWriter instances currently alive.
/// Each holds a live Tantivy IndexWriter (256 MB budget + 2 threads), so a
/// sustained high count means segment-indexing jobs are piling up while each
/// holds a writer — the memory profile that OOM-killed nodes at scale.
pub static LIVE_SEGMENT_WRITERS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// RAII guard for [`LIVE_SEGMENT_WRITERS`]. A member (not a Drop impl on the
/// struct itself) so `commit(self)` can still move fields out.
struct WriterCountGuard;
impl Drop for WriterCountGuard {
    fn drop(&mut self) {
        LIVE_SEGMENT_WRITERS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Writer for creating Tantivy segments.
///
/// `new` builds the archive's index on disk, in a temporary directory, and is
/// finished with `commit_and_serialize`, which packs that directory. Each
/// record is indexed once. (Up to v2.19.2 the index was built in RAM and then
/// every document was read back from its store and indexed a second time into
/// a disk index, which more than doubled the cost of archiving: a 10M-record
/// burst into one partition stayed partly unsearchable for minutes.)
///
/// `new_in_ram` keeps the index in memory and is finished with `commit`, which
/// hands back the `Index` for inspection.
pub struct TantivySegmentWriter {
    index: Index,
    writer: IndexWriter,
    schema_fields: SchemaFields,
    metadata: SegmentMetadata,
    /// Where the index is being built.
    build: Build,
    /// Index a JSON-object value as one text under `value` too (the topic's
    /// `searchable.value.index`); other values always are.
    value_text_for_json: bool,
    _count_guard: WriterCountGuard,
}

/// Where a writer builds its index.
enum Build {
    /// In this scratch directory (`index/` inside).
    Disk(tempfile::TempDir),
    /// In memory, holding its share of the build budget when it took one
    /// ([`crate::build_memory`]); only the finished tar reaches the disk.
    Ram {
        /// The index's directory, read raw (footers included) into the tar.
        raw: tantivy::directory::RamDirectory,
        reservation: Option<crate::build_memory::BuildReservation>,
    },
}

impl TantivySegmentWriter {
    /// A writer for an archive whose index is expected to take about
    /// `expected_bytes`: built in memory when the build budget has room for
    /// it ([`crate::build_memory`]; a build peaks at about twice its index),
    /// on disk otherwise. Finish with `commit_and_serialize`.
    pub fn for_archive(topic: String, partition: i32, base_offset: i64, expected_bytes: u64) -> Result<Self> {
        match crate::build_memory::reserve(expected_bytes.saturating_mul(2)) {
            Some(reservation) => {
                let mut writer = Self::new_in_ram(topic, partition, base_offset)?;
                if let Build::Ram { reservation: held, .. } = &mut writer.build {
                    *held = Some(reservation);
                }
                Ok(writer)
            }
            None => Self::new(topic, partition, base_offset),
        }
    }

    /// Whether the index is being built in memory.
    pub fn in_memory(&self) -> bool {
        matches!(self.build, Build::Ram { .. })
    }

    /// Whether a JSON-object value is also indexed as one text under `value`
    /// (`TopicConfig::is_value_text_indexed`; default on). Off, it is indexed
    /// by its fields only.
    pub fn set_value_text_for_json(&mut self, on: bool) {
        self.value_text_for_json = on;
    }

    /// A writer whose index is built on disk; finish with `commit_and_serialize`.
    pub fn new(topic: String, partition: i32, base_offset: i64) -> Result<Self> {
        Self::with_settings(topic, partition, base_offset, archive_settings())
    }

    /// [`Self::new`] with other index settings: tests write archives as
    /// earlier versions did (offset order) with it.
    pub(crate) fn with_settings(
        topic: String,
        partition: i32,
        base_offset: i64,
        settings: tantivy::IndexSettings,
    ) -> Result<Self> {
        let dir = crate::scratch::tempdir()
            .map_err(|e| Error::Internal(format!("Failed to create temp dir: {}", e)))?;
        let index_dir = dir.path().join("index");
        fs::create_dir_all(&index_dir)
            .map_err(|e| Error::Internal(format!("Failed to create index dir: {}", e)))?;
        let (schema, _) = SchemaFields::build_schema();
        let index = Index::builder()
            .schema(schema)
            .settings(settings)
            .create_in_dir(&index_dir)
            .map_err(|e| Error::Internal(format!("Failed to create disk index: {}", e)))?;
        Self::with_index(index, Build::Disk(dir), topic, partition, base_offset)
    }

    /// A writer whose index stays in memory; finish with `commit` (the index
    /// back) or `commit_and_serialize` (an archive).
    pub fn new_in_ram(topic: String, partition: i32, base_offset: i64) -> Result<Self> {
        let (schema, _) = SchemaFields::build_schema();
        let raw = tantivy::directory::RamDirectory::create();
        let index = Index::create(raw.clone(), schema, archive_settings())
            .map_err(|e| Error::Internal(format!("Failed to create RAM index: {}", e)))?;
        Self::with_index(index, Build::Ram { raw, reservation: None }, topic, partition, base_offset)
    }

    fn with_index(
        index: Index,
        build: Build,
        topic: String,
        partition: i32,
        base_offset: i64,
    ) -> Result<Self> {
        let (_, schema_fields) = SchemaFields::build_schema();
        text_analysis::register_analyzer(&index);
        // Two indexing threads sharing 256 MB. Archive builds run many at once
        // (one per sealed segment, `CHRONIK_ARCHIVE_BUILD_CONCURRENCY`), so a
        // build needs few threads; what it needs is a heap large enough that
        // each thread flushes a few large Tantivy segments instead of dozens of
        // small ones that the merge threads then rewrite again and again. With
        // three threads sharing 50 MB, merging took ~30% of indexing CPU; two
        // threads on 400 MB built a 1.1M-record segment in 11.6 s instead of
        // 17.7 s (median, 16 builds at once on 32 cores).
        let writer = index.writer_with_num_threads(ARCHIVE_WRITER_THREADS, ARCHIVE_WRITER_HEAP_BYTES)
            .map_err(|e| Error::Internal(format!("Failed to create Tantivy writer: {}", e)))?;
        let live = LIVE_SEGMENT_WRITERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if live > LIVE_WRITERS_WARN {
            tracing::warn!(live, "TantivySegmentWriter instances piling up (each = 256 MB writer budget + 2 indexing threads)");
        }

        let metadata = SegmentMetadata {
            topic, partition, base_offset,
            last_offset: base_offset - 1,
            record_count: 0,
            min_timestamp: i64::MAX,
            max_timestamp: i64::MIN,
            created_at: chrono::Utc::now().timestamp(),
            compression: CompressionType::None,
            term_dictionary: TERM_DICTIONARY,
        };

        Ok(Self { index, writer, schema_fields, metadata, build, value_text_for_json: true, _count_guard: WriterCountGuard })
    }

    pub fn write_batch(&mut self, canonical: &CanonicalRecord) -> Result<()> {
        for (record_index, record) in canonical.records.iter().enumerate() {
            let mut doc = TantivyDocument::new();

            doc.add_i64(self.schema_fields.offset, record.offset);

            let dt = TantivyDateTime::from_timestamp_millis(record.timestamp);
            doc.add_date(self.schema_fields.timestamp, dt);

            if let Some(ref k) = record.key {
                doc.add_bytes(self.schema_fields.key, k);
            }
            if let Some(ref v) = record.value {
                doc.add_bytes(self.schema_fields.value, v);
                // Indexed by its fields when it is a JSON object, and as one
                // text under `value` unless the topic turned that off for
                // JSON values.
                let json = add_json_document(&mut doc, self.schema_fields.json, v);
                if !json || self.value_text_for_json {
                    doc.add_text(self.schema_fields.value_text, String::from_utf8_lossy(v));
                }
            }

            doc.add_i64(self.schema_fields.partition, self.metadata.partition as i64);

            let headers_json = serde_json::to_string(&record.headers)
                .map_err(|e| Error::Internal(format!("Failed to serialize headers: {}", e)))?;
            doc.add_text(self.schema_fields.headers_json, headers_json);

            doc.add_i64(self.schema_fields.attributes, record.attributes as i64);
            doc.add_i64(self.schema_fields.base_offset, canonical.base_offset);
            doc.add_i64(self.schema_fields.partition_leader_epoch, canonical.partition_leader_epoch as i64);
            doc.add_i64(self.schema_fields.producer_id, canonical.producer_id);
            doc.add_i64(self.schema_fields.producer_epoch, canonical.producer_epoch as i64);
            doc.add_i64(self.schema_fields.base_sequence, canonical.base_sequence as i64);

            let sequence = canonical.base_sequence + record_index as i32;
            doc.add_i64(self.schema_fields.sequence, sequence as i64);

            doc.add_bool(self.schema_fields.is_transactional, canonical.is_transactional);
            doc.add_bool(self.schema_fields.is_control, canonical.is_control);
            doc.add_u64(self.schema_fields.compression, canonical.compression as u64);
            doc.add_u64(self.schema_fields.timestamp_type, canonical.timestamp_type as u64);

            self.writer.add_document(doc)
                .map_err(|e| Error::Internal(format!("Failed to add document: {}", e)))?;

            self.metadata.last_offset = record.offset;
            self.metadata.record_count += 1;
            self.metadata.min_timestamp = self.metadata.min_timestamp.min(record.timestamp);
            self.metadata.max_timestamp = self.metadata.max_timestamp.max(record.timestamp);
        }

        Ok(())
    }

    /// Commit an in-memory writer (`new_in_ram`) and hand back its index.
    pub fn commit(mut self) -> Result<(Index, SegmentMetadata)> {
        if matches!(self.build, Build::Disk(_)) {
            // The temporary directory goes with the writer, so the index
            // returned would point at deleted files.
            return Err(Error::Internal(
                "commit needs an in-memory writer (TantivySegmentWriter::new_in_ram); \
                 finish an on-disk writer with commit_and_serialize"
                    .into(),
            ));
        }
        self.writer.commit()
            .map_err(|e| Error::Internal(format!("Failed to commit: {}", e)))?;
        Ok((self.index, self.metadata))
    }

    /// Commit the index and pack it, with its metadata, into
    /// `<output_dir>/segment_<topic>_<partition>_<base>_<last>.tar`. An index
    /// built in memory reaches the disk only as that tar.
    pub fn commit_and_serialize(mut self, output_dir: &Path) -> Result<(PathBuf, SegmentMetadata)> {
        // Held until the tar is written (the reservation of an in-memory build).
        let build = std::mem::replace(&mut self.build, Build::Ram { raw: Default::default(), reservation: None });

        self.writer.commit()
            .map_err(|e| Error::Internal(format!("Failed to commit the index: {}", e)))?;

        // Join Tantivy's background merge threads before anything reads the
        // directory.
        //
        // Issue #57: `commit()` returning does NOT mean the index directory has
        // stopped changing. Tantivy merges on background threads, and when a
        // merge finishes it deletes the segment files it merged away (the
        // garbage collector then removes whatever else became unreferenced).
        // The tar below lists the directory and *then* opens each entry, so a
        // file deleted in between surfaced as a bare
        //   Failed to add index to tar: No such file or directory (os error 2)
        // failing the whole index upload — every run, for whichever topic's
        // segments were large enough to trigger a merge, while a smaller topic
        // on the identical binary indexed fine. That looked topic-specific and
        // was really size-specific.
        //
        // Consuming the writer joins those threads and drops the write lock, so
        // from here the directory is stable. This is the fix; the retry inside
        // `write_archive` is belt-and-braces, not the cure.
        self.writer.wait_merging_threads()
            .map_err(|e| Error::Internal(format!("Failed to join Tantivy merge threads: {}", e)))?;

        // The metadata we are about to ship says how many records this segment
        // holds. If the index does not hold that many, the segment would serve
        // confident partial answers forever.
        let indexed = archived_reader(&self.index)
            .map_err(|e| Error::Internal(format!("Failed to create reader: {}", e)))?
            .searcher()
            .num_docs() as usize;
        if indexed != self.metadata.record_count {
            return Err(Error::Internal(format!(
                "Tantivy index for {}:{} holds {} documents but the segment metadata says {} — \
                 refusing to publish an index that cannot answer for its own offset range",
                self.metadata.topic, self.metadata.partition, indexed, self.metadata.record_count
            )));
        }

        let metadata_json = serde_json::to_string_pretty(&self.metadata)
            .map_err(|e| Error::Internal(format!("Failed to serialize metadata: {}", e)))?;

        fs::create_dir_all(output_dir)
            .map_err(|e| Error::Internal(format!("Failed to create output dir: {}", e)))?;

        let segment_filename = format!("segment_{}_{}_{}_{}.tar",
            self.metadata.topic, self.metadata.partition, self.metadata.base_offset, self.metadata.last_offset);
        let output_path = output_dir.join(&segment_filename);

        // By reference: the scratch directory and the reservation stay until the
        // term filter below has been built from the index.
        match &build {
            Build::Disk(temp_dir) => {
                let metadata_path = temp_dir.path().join("metadata.json");
                fs::write(&metadata_path, metadata_json)
                    .map_err(|e| Error::Internal(format!("Failed to write metadata: {}", e)))?;
                Self::write_archive(&output_path, &temp_dir.path().join("index"), &metadata_path)?;
            }
            Build::Ram { raw, .. } => {
                Self::write_archive_from_index(&output_path, &self.index, raw, metadata_json.as_bytes())?;
            }
        }

        // The archive's term filter, beside it (`<archive>.terms`), so a search
        // can skip this archive without opening it. Optional: an archive
        // without one is simply always opened.
        match crate::term_filter::TermFilter::build(&self.index) {
            Ok(filter) => {
                let path = PathBuf::from(crate::term_filter::term_filter_key(&output_path.to_string_lossy()));
                if let Err(e) = fs::write(&path, filter.to_bytes()) {
                    tracing::warn!("could not write the term filter {}: {}", path.display(), e);
                }
            }
            Err(e) => tracing::warn!("could not build the term filter for {}: {}", output_path.display(), e),
        }

        Ok((output_path, self.metadata))
    }

    /// Pack a committed index whose directory is in memory, with its metadata,
    /// into `output_path`: the same archive [`Self::write_archive`] makes from
    /// a directory on disk (`index/<file>` entries and `metadata.json`), and
    /// the only bytes of the build that reach the disk.
    ///
    /// The files are the index's own: `meta.json`, `.managed.json` (Tantivy's
    /// checksum check covers only the files it lists) and every file it
    /// manages, which includes the segment files written here first
    /// ([`crate::segment_files`]). Writers must be finished (merge threads
    /// joined), so nothing changes under the listing.
    pub(crate) fn write_archive_from_index(
        output_path: &Path,
        index: &Index,
        raw: &tantivy::directory::RamDirectory,
        metadata_json: &[u8],
    ) -> Result<()> {
        if let Err(e) = crate::segment_files::write_for(index) {
            tracing::warn!("could not write the segment files for {}: {}", output_path.display(), e);
        }
        use tantivy::directory::Directory as _;
        let failed = |e: &dyn std::fmt::Display| Error::Internal(format!("Failed to archive the index into {}: {}", output_path.display(), e));
        let directory = index.directory();
        let mut files: Vec<PathBuf> = directory.list_managed_files().into_iter().collect();
        files.push(PathBuf::from("meta.json"));
        files.push(PathBuf::from(".managed.json"));
        files.sort();
        files.dedup();

        let mut tar = crate::remote_archive::ArchiveTar::new(std::io::BufWriter::new(
            File::create(output_path).map_err(|e| failed(&e))?,
        ));
        tar.dir("index/").map_err(|e| failed(&e))?;
        for file in &files {
            // Raw, footers included (the index directory hands files out
            // without them).
            let bytes = match raw.open_read(file) {
                Ok(slice) => slice.read_bytes().map_err(|e| failed(&e))?,
                // Listed as managed but already deleted (merged away).
                Err(tantivy::directory::error::OpenReadError::FileDoesNotExist(_)) => continue,
                Err(e) => return Err(failed(&e)),
            };
            let data = bytes.as_slice();
            tar.file(&format!("index/{}", file.display()), data.len() as u64, data)
                .map_err(|e| failed(&e))?;
        }
        tar.file("metadata.json", metadata_json.len() as u64, metadata_json)
            .map_err(|e| failed(&e))?;
        let hotcache = Self::hotcache(output_path, raw, tar.layout(), metadata_json);
        // Finish the trailer and sync, surfacing any error (see try_write_archive).
        let file = tar
            .finish(hotcache.as_ref())
            .map_err(|e| failed(&e))?
            .into_inner()
            .map_err(|e| failed(&e.into_error()))?;
        file.sync_all().map_err(|e| failed(&e))?;
        Ok(())
    }

    /// How many times the archive is rebuilt when a file vanishes under it.
    const TAR_ATTEMPTS: u32 = 3;

    /// Pack the committed index directory and its metadata into `output_path`.
    ///
    /// Retried when, and only when, the archive fails because a file was not
    /// found. Tar lists a directory and then opens each entry, so anything that
    /// removes a file in between fails the whole archive (see the merge-thread
    /// note in `commit_and_serialize`). Each attempt re-lists the directory, so
    /// a retry over a settled directory succeeds — the alternative is a segment
    /// that is never indexed, retried forever, which is what issue #57 reported.
    ///
    /// Any other error is returned immediately: retrying a full disk or a
    /// permission problem just burns I/O on the indexer's thread.
    pub(crate) fn write_archive(output_path: &Path, index_dir: &Path, metadata_path: &Path) -> Result<()> {
        // The segments' pattern term lists and column bounds, packed with the
        // index (crate::segment_files). Optional: an archive without them is
        // searched as before.
        if let Err(e) = crate::segment_files::write_for_index(index_dir) {
            tracing::warn!("could not write the segment files for {}: {}", index_dir.display(), e);
        }

        let mut last: Option<std::io::Error> = None;

        for attempt in 1..=Self::TAR_ATTEMPTS {
            match Self::try_write_archive(output_path, index_dir, metadata_path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tracing::warn!(
                        attempt,
                        max_attempts = Self::TAR_ATTEMPTS,
                        index_dir = %index_dir.display(),
                        error = %e,
                        "A file disappeared while archiving the Tantivy index — rebuilding the archive"
                    );
                    last = Some(e);
                }
                Err(e) => {
                    return Err(Error::Internal(format!(
                        "Failed to archive Tantivy index at {}: {}",
                        index_dir.display(),
                        e
                    )));
                }
            }
        }

        // Name the directory and its contents. The bare `No such file or
        // directory (os error 2)` this replaces gave the reader nothing to go
        // on: not which file, not which directory, not whether the index had
        // been written at all.
        Err(Error::Internal(format!(
            "Failed to archive Tantivy index at {} after {} attempts: {}. A file listed in \
             the index directory was gone by the time it was read. The directory now holds: \
             [{}]",
            index_dir.display(),
            Self::TAR_ATTEMPTS,
            last.map(|e| e.to_string())
                .unwrap_or_else(|| "no error recorded".to_string()),
            Self::describe_dir(index_dir),
        )))
    }

    /// One attempt at the archive. Returns the raw `io::Error` so the caller can
    /// tell a vanished file from a full disk.
    fn try_write_archive(
        output_path: &Path,
        index_dir: &Path,
        metadata_path: &Path,
    ) -> std::io::Result<()> {
        // A plain tar, not gzip: readers open it in place (`TarDirectory`)
        // instead of unpacking it. Tantivy's files are compressed already.
        use std::io::Read as _;
        let tar_file = std::io::BufWriter::new(File::create(output_path)?);
        let mut tar = crate::remote_archive::ArchiveTar::new(tar_file);

        tar.dir("index/")?;
        let mut names: Vec<std::ffi::OsString> = Vec::new();
        for entry in fs::read_dir(index_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                names.push(entry.file_name());
            }
        }
        names.sort();
        // Each file streamed at the length it had when opened: index files
        // are immutable once committed, and one that changed size would
        // otherwise corrupt the tar.
        let append = |tar: &mut crate::remote_archive::ArchiveTar<_>, name: &str, path: &Path| -> std::io::Result<()> {
            let file = File::open(path)?;
            let len = file.metadata()?.len();
            tar.file(name, len, file.take(len))
        };
        for name in &names {
            append(&mut tar, &format!("index/{}", name.to_string_lossy()), &index_dir.join(name))?;
        }
        append(&mut tar, "metadata.json", metadata_path)?;

        let metadata_json = fs::read(metadata_path)?;
        let hotcache = tantivy::directory::MmapDirectory::open(index_dir)
            .ok()
            .and_then(|dir| Self::hotcache(output_path, &dir, tar.layout(), &metadata_json));

        // Finish the tar trailer and flush, surfacing any error: letting the
        // writer drop flushes on a best-effort basis and swallows it, so a
        // truncated archive would only surface later, as a corrupt segment.
        let file = tar.finish(hotcache.as_ref())?.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;

        Ok(())
    }

    /// The archive's hotcache ([`crate::remote_archive`]), recorded by opening
    /// the index in `raw`. Optional: an archive without one is downloaded
    /// whole when it is searched on a remote store.
    fn hotcache(
        output_path: &Path,
        raw: &dyn tantivy::directory::Directory,
        layout: &[(String, u64, u64)],
        metadata_json: &[u8],
    ) -> Option<crate::remote_archive::Hotcache> {
        crate::remote_archive::Hotcache::build(raw, layout, metadata_json)
            .inspect_err(|e| tracing::warn!("could not record the hotcache of {}: {}", output_path.display(), e))
            .ok()
    }

    /// Directory contents for an error message, truncated so a wide index does
    /// not produce an unreadable log line.
    fn describe_dir(dir: &Path) -> String {
        match fs::read_dir(dir) {
            Err(e) => format!("unreadable: {}", e),
            Ok(entries) => {
                let mut names: Vec<String> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                let total = names.len();
                names.truncate(20);
                if total > names.len() {
                    format!("{}, … {} more", names.join(", "), total - names.len())
                } else if total == 0 {
                    "empty".to_string()
                } else {
                    names.join(", ")
                }
            }
        }
    }

    /// Commit, serialize, and upload to object store
    pub async fn commit_and_upload(
        self,
        object_store: Arc<dyn ObjectStore>,
        key_prefix: &str,
    ) -> Result<(String, SegmentMetadata)> {
        // v2.2.7: Move blocking I/O to dedicated threadpool to prevent blocking tokio workers
        // This fixes the 391ms disk I/O stall that was blocking all WAL writes
        let (tar_gz_path, metadata) = tokio::task::spawn_blocking(move || {
            // Set lower I/O priority for Tantivy (best-effort priority 4)
            // This prevents Tantivy commits from starving WAL fsyncs (which use priority 0)
            #[cfg(target_os = "linux")]
            {
                use libc::{syscall, SYS_ioprio_set};
                const IOPRIO_WHO_PROCESS: i32 = 1;  // Target current thread
                const IOPRIO_CLASS_SHIFT: i32 = 13;
                const IOPRIO_CLASS_BE: i32 = 2; // Best-effort
                const IOPRIO_LEVEL_LOW: i32 = 4; // Lower than WAL (which uses 0)
                let ioprio = (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | IOPRIO_LEVEL_LOW;
                // SAFETY: ioprio_set takes plain integers and touches no memory of ours.
                #[allow(unsafe_code)]
                unsafe { syscall(SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, ioprio) };
            }

            // Create temp directory for serialization
            let temp_dir = crate::scratch::tempdir()
                .map_err(|e| Error::Internal(format!("Failed to create temp dir: {}", e)))?;

            // Serialize to tar.gz (BLOCKING: 391ms fsync, but now won't block WAL)
            self.commit_and_serialize(temp_dir.path())
        })
        .await
        .map_err(|e| Error::Internal(format!("Task join error: {}", e)))??;

        // Read file into memory (also blocking I/O - move to threadpool)
        let tar_gz_path_clone = tar_gz_path.clone();
        let file_data = tokio::task::spawn_blocking(move || {
            fs::read(&tar_gz_path_clone)
                .map_err(|e| Error::Internal(format!("Failed to read tar.gz: {}", e)))
        })
        .await
        .map_err(|e| Error::Internal(format!("Task join error: {}", e)))??;

        // Generate object store key
        let object_key = format!("{}/segment_{}_{}_{}_{}.tar",
            key_prefix,
            metadata.topic,
            metadata.partition,
            metadata.base_offset,
            metadata.last_offset
        );

        // Upload to object store
        object_store.put(&object_key, Bytes::from(file_data))
            .await
            .map_err(|e| Error::Internal(format!("Failed to upload to object store: {}", e)))?;

        Ok((object_key, metadata))
    }
}

/// A reader for an archived segment, which never changes once written.
///
/// Tantivy's default reload policy watches the index directory for new
/// commits with a polling thread per index. An archive never gets one, and the
/// cold search path keeps hundreds of archives open at a time, so that would be
/// hundreds of threads polling directories for nothing.
fn archived_reader(index: &Index) -> tantivy::Result<IndexReader> {
    index
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
}

/// Reader for querying Tantivy segments
pub struct TantivySegmentReader {
    index: Index,
    reader: IndexReader,
    schema_fields: SchemaFields,
    metadata: SegmentMetadata,
    /// Read by range from a remote store (`open_remote`): searches warm the
    /// ranges a query needs first (`chronik_search::warmup`).
    remote: bool,
}

impl TantivySegmentReader {
    pub fn open(index_path: &Path, metadata: SegmentMetadata) -> Result<Self> {
        readable(&metadata)?;
        let (_schema, schema_fields) = SchemaFields::build_schema();
        let index = Index::open_in_dir(index_path)
            .map_err(|e| Error::Internal(format!("Failed to open index: {}", e)))?;
        text_analysis::register_analyzer(&index);
        let reader = archived_reader(&index)
            .map_err(|e| Error::Internal(format!("Failed to create reader: {}", e)))?;

        Ok(Self { index, reader, schema_fields, metadata, remote: false })
    }

    /// Borrow the underlying Tantivy index — used by the search layer to run
    /// full-text queries against a cold segment via the shared query builder.
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Check every index file of the archive against the checksum Tantivy
    /// wrote in its footer. A mismatch means the archive is damaged (disk,
    /// object store or transfer): searching it could return wrong hits or
    /// fail partway, so callers treat it as unreadable and rebuild it from
    /// the raw tier.
    pub fn verify(&self) -> Result<()> {
        let damaged = self
            .index
            .validate_checksum()
            .map_err(|e| Error::Internal(format!("checking the archive: {e}")))?;
        let mut files: Vec<String> = damaged.iter().map(|p| p.display().to_string()).collect();
        // Chronik's own segment files (crate::segment_files) are not Tantivy's,
        // so its check above passes them by; they carry its footer and checksum.
        let segments = self
            .index
            .searchable_segment_ids()
            .map_err(|e| Error::Internal(format!("checking the archive: {e}")))?;
        files.extend(crate::segment_files::verify(self.index.directory(), segments));
        if files.is_empty() {
            return Ok(());
        }
        files.sort();
        Err(Error::Storage(format!("archive files fail their checksum: {}", files.join(", "))))
    }

    /// A searcher over the segment, from the reader opened with it.
    pub fn searcher(&self) -> tantivy::Searcher {
        self.reader.searcher()
    }

    /// Whether the archive is read by range from a remote store.
    pub fn is_remote(&self) -> bool {
        self.remote
    }

    /// Segment metadata (topic, partition, offset range, record count).
    pub fn metadata(&self) -> &SegmentMetadata {
        &self.metadata
    }

    /// Deserialize a segment from a tar.gz file
    pub fn from_tar_gz(tar_gz_path: &Path) -> Result<Self> {
        // Create temp directory for extraction
        let temp_dir = crate::scratch::tempdir()
            .map_err(|e| Error::Internal(format!("Failed to create temp dir: {}", e)))?;

        // Open and decompress tar.gz
        let tar_file = File::open(tar_gz_path)
            .map_err(|e| Error::Internal(format!("Failed to open tar.gz: {}", e)))?;
        let dec = GzDecoder::new(tar_file);
        let mut archive = tar::Archive::new(dec);

        // Extract all files
        archive.unpack(temp_dir.path())
            .map_err(|e| Error::Internal(format!("Failed to unpack tar: {}", e)))?;

        // Read metadata
        let metadata_path = temp_dir.path().join("metadata.json");
        let metadata_content = fs::read_to_string(&metadata_path)
            .map_err(|e| Error::Internal(format!("Failed to read metadata: {}", e)))?;
        let metadata: SegmentMetadata = serde_json::from_str(&metadata_content)
            .map_err(|e| Error::Internal(format!("Failed to parse metadata: {}", e)))?;
        readable(&metadata)?;

        // Open index
        let index_path = temp_dir.path().join("index");
        let (_schema, schema_fields) = SchemaFields::build_schema();
        let index = Index::open_in_dir(&index_path)
            .map_err(|e| Error::Internal(format!("Failed to open index: {}", e)))?;
        text_analysis::register_analyzer(&index);
        let reader = archived_reader(&index)
            .map_err(|e| Error::Internal(format!("Failed to create reader: {}", e)))?;

        Ok(Self { index, reader, schema_fields, metadata, remote: false })
    }

    /// Deserialize a segment from tar.gz bytes (in-memory)
    /// This is more efficient than from_tar_gz() when data is already in memory
    pub fn from_tar_gz_bytes(tar_gz_bytes: &[u8]) -> Result<Self> {
        // Create temp directory for extraction
        let temp_dir = crate::scratch::tempdir()
            .map_err(|e| Error::Internal(format!("Failed to create temp dir: {}", e)))?;

        // Decompress tar.gz from memory
        let dec = GzDecoder::new(tar_gz_bytes);
        let mut archive = tar::Archive::new(dec);

        // Extract all files
        archive.unpack(temp_dir.path())
            .map_err(|e| Error::Internal(format!("Failed to unpack tar: {}", e)))?;

        // Read metadata
        let metadata_path = temp_dir.path().join("metadata.json");
        let metadata_content = fs::read_to_string(&metadata_path)
            .map_err(|e| Error::Internal(format!("Failed to read metadata: {}", e)))?;
        let metadata: SegmentMetadata = serde_json::from_str(&metadata_content)
            .map_err(|e| Error::Internal(format!("Failed to parse metadata: {}", e)))?;
        readable(&metadata)?;

        // Open index
        let index_path = temp_dir.path().join("index");
        let (_schema, schema_fields) = SchemaFields::build_schema();
        let index = Index::open_in_dir(&index_path)
            .map_err(|e| Error::Internal(format!("Failed to open index: {}", e)))?;
        text_analysis::register_analyzer(&index);
        let reader = archived_reader(&index)
            .map_err(|e| Error::Internal(format!("Failed to create reader: {}", e)))?;

        Ok(Self { index, reader, schema_fields, metadata, remote: false })
    }

    /// Open an archive written as a plain tar, in place: the index files are
    /// slices of `bytes` (a memory-mapped file or a downloaded object), with
    /// nothing unpacked.
    pub fn open_tar(bytes: tantivy::directory::OwnedBytes) -> Result<Self> {
        use crate::tar_directory::TarDirectory;
        let metadata_bytes = TarDirectory::read_entry(&bytes, "metadata.json")
            .map_err(|e| Error::Internal(format!("Failed to read archive: {}", e)))?
            .ok_or_else(|| Error::Internal("archive has no metadata.json".to_string()))?;
        let metadata: SegmentMetadata = serde_json::from_slice(metadata_bytes.as_slice())
            .map_err(|e| Error::Internal(format!("Failed to parse metadata: {}", e)))?;
        let directory = TarDirectory::open(bytes, "index")
            .map_err(|e| Error::Internal(format!("Failed to read archive: {}", e)))?;
        Self::open_directory(directory, metadata)
    }

    /// Open an archive on a remote store read by range: its files by tar
    /// name, from [`crate::remote_archive::open`].
    pub fn open_remote(
        files: &std::collections::HashMap<String, Arc<dyn tantivy::directory::FileHandle>>,
    ) -> Result<Self> {
        let metadata = files
            .get("metadata.json")
            .ok_or_else(|| Error::Internal("archive has no metadata.json".to_string()))?;
        let metadata_bytes = metadata
            .read_bytes(0..metadata.len())
            .map_err(|e| Error::Internal(format!("Failed to read archive: {}", e)))?;
        let metadata: SegmentMetadata = serde_json::from_slice(metadata_bytes.as_slice())
            .map_err(|e| Error::Internal(format!("Failed to parse metadata: {}", e)))?;
        let mut reader = Self::open_directory(crate::tar_directory::TarDirectory::from_handles(files, "index"), metadata)?;
        reader.remote = true;
        Ok(reader)
    }

    fn open_directory(directory: crate::tar_directory::TarDirectory, metadata: SegmentMetadata) -> Result<Self> {
        readable(&metadata)?;
        let index = Index::open(directory)
            .map_err(|e| Error::Internal(format!("Failed to open index: {}", e)))?;
        text_analysis::register_analyzer(&index);
        let reader = archived_reader(&index)
            .map_err(|e| Error::Internal(format!("Failed to create reader: {}", e)))?;
        let (_schema, schema_fields) = SchemaFields::build_schema();
        Ok(Self { index, reader, schema_fields, metadata, remote: false })
    }

    /// Open an archive from its downloaded bytes, whichever format it is in: a
    /// plain tar opens in place; a `.tar.gz` written by an earlier version is
    /// unpacked as before.
    pub fn from_archive_bytes(bytes: bytes::Bytes) -> Result<Self> {
        if crate::tar_directory::is_gzip(&bytes) {
            Self::from_tar_gz_bytes(&bytes)
        } else {
            Self::open_tar(crate::tar_directory::owned(bytes))
        }
    }

    /// Open a plain-tar archive on local disk in place (memory-mapped).
    /// `Ok(None)` for a `.tar.gz`, which has to be unpacked to be read.
    pub fn open_tar_file(path: &Path) -> Result<Option<Self>> {
        let bytes = crate::tar_directory::map_file(path)
            .map_err(|e| Error::Internal(format!("Failed to map {}: {}", path.display(), e)))?;
        if crate::tar_directory::is_gzip(bytes.as_slice()) {
            return Ok(None);
        }
        Self::open_tar(bytes).map(Some)
    }

    /// Open a local archive in either format: a plain tar in place, a
    /// `.tar.gz` by unpacking it.
    pub fn open_archive_file(path: &Path) -> Result<Self> {
        match Self::open_tar_file(path)? {
            Some(reader) => Ok(reader),
            None => Self::from_tar_gz(path),
        }
    }

    /// Download segment from object store and open
    pub async fn from_object_store(
        object_store: Arc<dyn ObjectStore>,
        object_key: &str,
    ) -> Result<Self> {
        // Download from object store
        let data = object_store.get(object_key)
            .await
            .map_err(|e| Error::Internal(format!("Failed to download from object store: {}", e)))?;

        // Either format: a plain tar is read from the downloaded bytes in
        // place, a .tar.gz (an earlier version's) is unpacked.
        Self::from_archive_bytes(data)
    }

    /// Download a segment from the object store and extract it into `dest_dir`
    /// (a caller-owned, PERSISTENT directory), then open it.
    ///
    /// Unlike [`from_object_store`], which extracts into a `TempDir` that is
    /// deleted the instant it returns — leaving the reader backed by unlinked
    /// files — the extracted index here lives for the reader's whole lifetime,
    /// and the directory doubles as a cross-query cache: if `dest_dir` already
    /// holds a fully-extracted index (marked by a `.ready` sentinel) the
    /// download and unpack are skipped. Cache key correctness is the caller's
    /// job — key `dest_dir` by the segment's object key, which is immutable for
    /// a given offset range (a growing topic produces new keys, so the cache
    /// never serves stale data for real appends).
    pub async fn from_object_store_cached(
        object_store: Arc<dyn ObjectStore>,
        object_key: &str,
        dest_dir: &Path,
    ) -> Result<Self> {
        let index_dir = dest_dir.join("index");
        let ready = dest_dir.join(".ready");

        if !ready.exists() {
            let data = object_store.get(object_key)
                .await
                .map_err(|e| Error::Internal(format!("Failed to download from object store: {}", e)))?;
            let dest = dest_dir.to_path_buf();
            // Extraction is blocking I/O — keep it off the async worker.
            tokio::task::spawn_blocking(move || -> Result<()> {
                let _ = fs::remove_dir_all(&dest);
                fs::create_dir_all(&dest)
                    .map_err(|e| Error::Internal(format!("Failed to create cache dir: {}", e)))?;
                let dec = GzDecoder::new(data.as_ref());
                let mut archive = tar::Archive::new(dec);
                archive.unpack(&dest)
                    .map_err(|e| Error::Internal(format!("Failed to unpack tar: {}", e)))?;
                fs::write(dest.join(".ready"), b"")
                    .map_err(|e| Error::Internal(format!("Failed to write ready marker: {}", e)))?;
                Ok(())
            })
            .await
            .map_err(|e| Error::Internal(format!("Extraction task join error: {}", e)))??;
        }

        let metadata_content = fs::read_to_string(dest_dir.join("metadata.json"))
            .map_err(|e| Error::Internal(format!("Failed to read cached metadata: {}", e)))?;
        let metadata: SegmentMetadata = serde_json::from_str(&metadata_content)
            .map_err(|e| Error::Internal(format!("Failed to parse cached metadata: {}", e)))?;
        Self::open(&index_dir, metadata)
    }

    pub fn query_by_offset_range(&self, start: i64, end: i64) -> Result<Vec<CanonicalRecordEntry>> {
        let searcher = self.reader.searcher();
        let start_term = Term::from_field_i64(self.schema_fields.offset, start);
        let end_term = Term::from_field_i64(self.schema_fields.offset, end);
        let query = RangeQuery::new(
            std::ops::Bound::Included(start_term),
            std::ops::Bound::Excluded(end_term),
        );

        // Collect every document in the range, not the top 10,000 of them.
        //
        // `TopDocs::with_limit(10_000).order_by_score()` silently capped this: a segment holding
        // more than 10,000 records in the requested range returned 10,000 and
        // reported no truncation, so a caller reading a range back got a short
        // answer indistinguishable from a complete one. These documents carry no
        // score to rank by, so there was never a meaningful "top" — the cap only
        // decided how much to drop. `DocSetCollector` returns the whole matching
        // set.
        let doc_addresses = searcher
            .search(&query, &tantivy::collector::DocSetCollector)
            .map_err(|e| Error::Internal(format!("Search failed: {}", e)))?;

        let mut records = Vec::with_capacity(doc_addresses.len());
        for doc_address in doc_addresses {
            let doc = searcher.doc(doc_address)
                .map_err(|e| Error::Internal(format!("Failed to retrieve doc: {}", e)))?;
            records.push(self.doc_to_record(&doc)?);
        }

        records.sort_by_key(|r| r.offset);
        Ok(records)
    }

    fn doc_to_record(&self, doc: &TantivyDocument) -> Result<CanonicalRecordEntry> {
        let offset = doc.get_first(self.schema_fields.offset)
            .and_then(|v| v.as_i64())
            .ok_or_else(|| Error::Internal("Missing offset".into()))?;

        let timestamp_dt = doc.get_first(self.schema_fields.timestamp)
            .and_then(|v| v.as_datetime())
            .ok_or_else(|| Error::Internal("Missing timestamp".into()))?;
        let timestamp = timestamp_dt.into_timestamp_millis();

        let key = doc.get_first(self.schema_fields.key)
            .and_then(|v| v.as_bytes())
            .map(|b| b.to_vec());

        let value = doc.get_first(self.schema_fields.value)
            .and_then(|v| v.as_bytes())
            .map(|b| b.to_vec());

        let headers_json = doc.get_first(self.schema_fields.headers_json)
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::Internal("Missing headers".into()))?;
        let headers: Vec<RecordHeader> = serde_json::from_str(headers_json)
            .map_err(|e| Error::Internal(format!("Failed to deserialize headers: {}", e)))?;

        let attributes = doc.get_first(self.schema_fields.attributes)
            .and_then(|v| v.as_i64())
            .ok_or_else(|| Error::Internal("Missing attributes".into()))? as i8;

        Ok(CanonicalRecordEntry { offset, timestamp, key, value, headers, attributes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical_record::TimestampType;

    /// An archive that does not say it holds sstable dictionaries (written up
    /// to v2.22.x with the FST) is refused, in every way an archive opens,
    /// instead of answering every query with nothing.
    #[test]
    fn an_archive_of_another_term_dictionary_format_is_refused() {
        let mut w = TantivySegmentWriter::new("t".into(), 0, 0).unwrap();
        w.write_batch(&create_test_canonical_record(0, 50)).unwrap();
        let out = tempfile::tempdir().unwrap();
        let (path, _) = w.commit_and_serialize(out.path()).unwrap();
        let unpacked = out.path().join("unpacked");
        tar::Archive::new(File::open(&path).unwrap()).unpack(&unpacked).unwrap();
        let meta_path = unpacked.join("metadata.json");
        let mut meta: serde_json::Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        assert_eq!(meta["term_dictionary"], "sstable", "new archives say so");

        meta.as_object_mut().unwrap().remove("term_dictionary");
        fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
        let old = out.path().join("old.tar");
        TantivySegmentWriter::write_archive(&old, &unpacked.join("index"), &meta_path).unwrap();

        let refused = |r: Result<TantivySegmentReader>| match r {
            Ok(_) => panic!("an archive without the field opened"),
            Err(e) => assert!(is_outdated(&e), "{e}"),
        };
        refused(TantivySegmentReader::open_archive_file(&old));
        refused(TantivySegmentReader::from_archive_bytes(Bytes::from(fs::read(&old).unwrap())));
        let metadata: SegmentMetadata = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        assert_eq!(metadata.term_dictionary, TermDictionary::Fst);
        refused(TantivySegmentReader::open(&unpacked.join("index"), metadata));
        assert!(TantivySegmentReader::open_archive_file(&path).is_ok(), "the archive as written opens");
    }

    /// A byte flipped inside an index file of an archive is caught by
    /// `verify`; the intact archive passes.
    #[test]
    fn verify_catches_a_damaged_archive() {
        let mut w = TantivySegmentWriter::new("t".into(), 0, 0).unwrap();
        w.write_batch(&create_test_canonical_record(0, 50)).unwrap();
        let out = tempfile::tempdir().unwrap();
        let (path, _) = w.commit_and_serialize(out.path()).unwrap();
        let data = std::fs::read(&path).unwrap();
        let open = |d: &[u8]| TantivySegmentReader::open_tar(crate::tar_directory::owned(bytes::Bytes::copy_from_slice(d))).unwrap();
        open(&data).verify().unwrap();

        // The data of the largest index file other than meta.json.
        let mut archive = tar::Archive::new(std::io::Cursor::new(data.clone()));
        let (pos, len) = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| {
                let p = e.path().unwrap().display().to_string();
                p.starts_with("index/") && !p.ends_with(".json") && !p.ends_with(".lock")
            })
            .map(|e| (e.raw_file_position() as usize, e.size() as usize))
            .max_by_key(|(_, len)| *len)
            .unwrap();
        assert!(len > 16);
        let mut damaged = data;
        damaged[pos + len / 2] ^= 0xff;
        let err = open(&damaged).verify().unwrap_err().to_string();
        assert!(err.contains("checksum"), "{err}");
    }

    #[test]
    fn verify_catches_a_damaged_pattern_term_list() {
        let mut w = TantivySegmentWriter::new("t".into(), 0, 0).unwrap();
        w.write_batch(&create_test_canonical_record(0, 50)).unwrap();
        let out = tempfile::tempdir().unwrap();
        let (path, _) = w.commit_and_serialize(out.path()).unwrap();
        let data = std::fs::read(&path).unwrap();
        let open = |d: &[u8]| TantivySegmentReader::open_tar(crate::tar_directory::owned(bytes::Bytes::copy_from_slice(d))).unwrap();
        open(&data).verify().unwrap();

        // The archive carries a list per segment, readable in place.
        let mut archive = tar::Archive::new(std::io::Cursor::new(data.clone()));
        let lists: Vec<(String, usize, usize)> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .map(|e| (e.path().unwrap().display().to_string(), e.raw_file_position() as usize, e.size() as usize))
            .filter(|(p, _, _)| p.ends_with(".patterns"))
            .collect();
        let reader = open(&data);
        let segments = reader.index().searchable_segment_ids().unwrap();
        assert_eq!(lists.len(), segments.len());
        for segment in &segments {
            assert!(crate::segment_files::read(reader.index().directory(), *segment, crate::pattern_terms::EXTENSION).is_some());
        }

        let (name, pos, len) = &lists[0];
        let mut damaged = data;
        damaged[pos + len / 2] ^= 0xff;
        let err = open(&damaged).verify().unwrap_err().to_string();
        assert!(err.contains("checksum") && err.contains(name.trim_start_matches("index/")), "{err}");
    }

    /// Each record is stored once (its raw bytes) and the store is zstd; the
    /// `value` text is indexed only. Up to v2.22.2 the text was stored too.
    #[test]
    fn an_archive_stores_each_record_once_in_zstd_blocks() {
        use tantivy::collector::TopDocs;
        use tantivy::query::QueryParser;

        let out = tempfile::tempdir().unwrap();
        let mut w = TantivySegmentWriter::new_in_ram("t".into(), 0, 0).unwrap();
        let mut batch = create_test_canonical_record(0, 50);
        for (i, r) in batch.records.iter_mut().enumerate() {
            r.value = Some(format!(r#"{{"n":{i},"Body":"payment refused for order {i}"}}"#).into_bytes());
        }
        w.write_batch(&batch).unwrap();
        let (path, _) = w.commit_and_serialize(&out.path().join("a")).unwrap();
        let reader = TantivySegmentReader::open_archive_file(&path).unwrap();
        let index = reader.index();
        let schema = index.schema();

        // The text copy is indexed and not stored; the raw bytes are the one
        // stored copy, and the store is zstd.
        let value = schema.get_field("value").unwrap();
        assert!(schema.get_field_entry(value).is_indexed());
        assert!(!schema.get_field_entry(value).is_stored(), "value text must not be stored a second time");
        assert!(matches!(index.settings().docstore_compression, tantivy::store::Compressor::Zstd(_)));
        assert_eq!(index.settings().docstore_blocksize, 64 * 1024);

        // Full text on `value` still finds a record, and its stored document
        // still gives back the record exactly.
        let searcher = archived_reader(index).unwrap().searcher();
        let query = QueryParser::for_index(index, vec![value]).parse_query("refused").unwrap();
        let hits = searcher.search(&query, &TopDocs::with_limit(100).order_by_score()).unwrap();
        assert_eq!(hits.len(), 50);
        let doc: TantivyDocument = searcher.doc(hits[0].1).unwrap();
        assert!(doc.get_first(value).is_none());
        let raw = doc.get_first(schema.get_field("_value").unwrap()).and_then(|v| v.as_bytes()).unwrap();
        let offset = doc.get_first(schema.get_field("_offset").unwrap()).and_then(|v| v.as_i64()).unwrap();
        assert_eq!(raw, format!(r#"{{"n":{offset},"Body":"payment refused for order {offset}"}}"#).as_bytes());
        assert_eq!(reader.query_by_offset_range(10, 12).unwrap().len(), 2);
    }

    /// `searchable.value.index=false`: a JSON-object value is indexed by its
    /// fields only, so `value` no longer finds it while its field does; a
    /// value that is not a JSON object is still indexed under `value`. On
    /// (the default), `value` finds both.
    #[test]
    fn json_values_skip_the_whole_text_index_when_the_topic_turns_it_off() {
        use tantivy::collector::Count;
        use tantivy::query::QueryParser;

        let out = tempfile::tempdir().unwrap();
        let build = |value_text: bool, name: &str| {
            let mut w = TantivySegmentWriter::new_in_ram("t".into(), 0, 0).unwrap();
            w.set_value_text_for_json(value_text);
            let mut batch = create_test_canonical_record(0, 10);
            for (i, r) in batch.records.iter_mut().enumerate() {
                r.value = Some(if i == 9 {
                    b"plain refused line".to_vec()
                } else {
                    format!(r#"{{"n":{i},"Body":"payment refused"}}"#).into_bytes()
                });
            }
            w.write_batch(&batch).unwrap();
            let (path, _) = w.commit_and_serialize(&out.path().join(name)).unwrap();
            TantivySegmentReader::open_archive_file(&path).unwrap()
        };
        let count = |reader: &TantivySegmentReader, query: &str| {
            let index = reader.index();
            let schema = index.schema();
            let fields = vec![schema.get_field("value").unwrap(), schema.get_field(crate::json_index::JSON_FIELD).unwrap()];
            let parsed = QueryParser::for_index(index, fields).parse_query(query).unwrap();
            archived_reader(index).unwrap().searcher().search(&parsed, &Count).unwrap()
        };

        let off = build(false, "off");
        assert_eq!(count(&off, "value:refused"), 1, "only the value that is not a JSON object");
        assert_eq!(count(&off, "_json.Body:refused"), 9);
        let on = build(true, "on");
        assert_eq!(count(&on, "value:refused"), 10);
        assert_eq!(count(&on, "_json.Body:refused"), 9);
    }

    /// An archive built in memory is the archive built on disk: the same
    /// files (by kind; segment names are random), the same answers, and its
    /// checksums are checked (`.managed.json` travels with it), so damage is
    /// caught as in a disk-built one.
    #[test]
    fn an_archive_built_in_memory_matches_one_built_on_disk() {
        let out = tempfile::tempdir().unwrap();
        let build = |mut w: TantivySegmentWriter, name: &str| {
            for base in (0..5_000).step_by(500) {
                w.write_batch(&create_test_canonical_record(base, 500)).unwrap();
            }
            let (path, meta) = w.commit_and_serialize(&out.path().join(name)).unwrap();
            assert_eq!(meta.record_count, 5_000);
            path
        };
        let in_memory = TantivySegmentWriter::new_in_ram("t".into(), 0, 0).unwrap();
        assert!(in_memory.in_memory());
        let ram = build(in_memory, "ram");
        let disk = build(TantivySegmentWriter::new("t".into(), 0, 0).unwrap(), "disk");

        let kinds = |path: &Path| {
            let mut kinds: Vec<String> = tar::Archive::new(File::open(path).unwrap())
                .entries()
                .unwrap()
                .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
                .filter(|p| !p.ends_with(".lock"))
                .map(|p| match p.rsplit_once('.') {
                    Some((stem, ext)) if stem.len() > 30 => format!("<segment>.{ext}"), // uuid-named
                    _ => p,
                })
                .collect();
            kinds.sort();
            kinds
        };
        assert_eq!(kinds(&ram), kinds(&disk));
        for archive in [&ram, &disk] {
            assert!(Path::new(&crate::term_filter::term_filter_key(&archive.to_string_lossy())).is_file(), "term filter beside {archive:?}");
        }
        assert!(kinds(&ram).iter().any(|k| k == "index/.managed.json"));
        assert!(kinds(&ram).iter().any(|k| k == "<segment>.patterns"));
        assert!(kinds(&ram).iter().any(|k| k == "<segment>.bounds"));

        let (r, d) = (TantivySegmentReader::open_archive_file(&ram).unwrap(), TantivySegmentReader::open_archive_file(&disk).unwrap());
        r.verify().unwrap();
        assert_eq!(r.metadata().record_count, d.metadata().record_count);
        assert_eq!(r.query_by_offset_range(0, 5_000).unwrap().len(), 5_000);
        assert_eq!(r.index().settings(), d.index().settings(), "newest first, as archives are");

        let data = std::fs::read(&ram).unwrap();
        let (pos, len) = tar::Archive::new(std::io::Cursor::new(data.clone()))
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.path().unwrap().to_string_lossy().ends_with(".store"))
            .map(|e| (e.raw_file_position() as usize, e.size() as usize))
            .next()
            .unwrap();
        let mut damaged = data;
        damaged[pos + len / 2] ^= 0xff;
        let reader = TantivySegmentReader::open_tar(crate::tar_directory::owned(bytes::Bytes::from(damaged))).unwrap();
        assert!(reader.verify().unwrap_err().to_string().contains("checksum"));
    }

    pub(super) fn create_test_canonical_record(base_offset: i64, num_records: usize) -> CanonicalRecord {
        let mut records = Vec::new();
        for i in 0..num_records {
            records.push(CanonicalRecordEntry {
                offset: base_offset + i as i64,
                timestamp: 1700000000000 + (i as i64 * 1000),
                key: Some(format!("key-{}", i).into_bytes()),
                value: Some(format!("value-{}", i).into_bytes()),
                headers: vec![
                    RecordHeader {
                        key: "header1".to_string(),
                        value: Some(format!("hval-{}", i).into_bytes()),
                    }
                ],
                attributes: 0,
            });
        }

        CanonicalRecord {
            base_offset,
            partition_leader_epoch: 0,
            producer_id: 1234,
            producer_epoch: 5,
            base_sequence: 100,
            is_transactional: false,
            is_control: false,
            compression: CompressionType::None,
            timestamp_type: TimestampType::CreateTime,
            base_timestamp: 1700000000000,
            max_timestamp: 1700000000000 + ((num_records - 1) as i64 * 1000),
            records,
            compressed_records_wire_bytes: None,
            original_v1_wire_format: None,
            original_v2_wire_format: None,
        }
    }

    #[test]
    fn test_write_single_batch() {
        let mut writer = TantivySegmentWriter::new("test-topic".to_string(), 0, 0).unwrap();
        let canonical = create_test_canonical_record(0, 10);

        writer.write_batch(&canonical).unwrap();

        assert_eq!(writer.metadata.record_count, 10);
        assert_eq!(writer.metadata.last_offset, 9);
        assert_eq!(writer.metadata.base_offset, 0);
    }

    #[test]
    fn test_write_multiple_batches() {
        let mut writer = TantivySegmentWriter::new("test-topic".to_string(), 0, 0).unwrap();

        let batch1 = create_test_canonical_record(0, 100);
        let batch2 = create_test_canonical_record(100, 100);
        let batch3 = create_test_canonical_record(200, 100);

        writer.write_batch(&batch1).unwrap();
        writer.write_batch(&batch2).unwrap();
        writer.write_batch(&batch3).unwrap();

        assert_eq!(writer.metadata.record_count, 300);
        assert_eq!(writer.metadata.last_offset, 299);
        assert_eq!(writer.metadata.base_offset, 0);
    }

    #[test]
    fn test_write_and_commit() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();
        let canonical = create_test_canonical_record(0, 50);

        writer.write_batch(&canonical).unwrap();
        let (index, metadata) = writer.commit().unwrap();

        assert_eq!(metadata.record_count, 50);
        assert_eq!(metadata.last_offset, 49);
        assert_eq!(metadata.topic, "test-topic");
        assert_eq!(metadata.partition, 0);

        // Verify index is valid
        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert!(searcher.num_docs() > 0);
    }

    #[test]
    fn test_metadata_tracking() {
        let mut writer = TantivySegmentWriter::new("test-topic".to_string(), 5, 1000).unwrap();

        assert_eq!(writer.metadata.topic, "test-topic");
        assert_eq!(writer.metadata.partition, 5);
        assert_eq!(writer.metadata.base_offset, 1000);
        assert_eq!(writer.metadata.last_offset, 999); // base_offset - 1
        assert_eq!(writer.metadata.record_count, 0);
        assert_eq!(writer.metadata.min_timestamp, i64::MAX);
        assert_eq!(writer.metadata.max_timestamp, i64::MIN);

        let canonical = create_test_canonical_record(1000, 10);
        writer.write_batch(&canonical).unwrap();

        assert_eq!(writer.metadata.last_offset, 1009);
        assert_eq!(writer.metadata.record_count, 10);
        assert_eq!(writer.metadata.min_timestamp, 1700000000000);
        assert_eq!(writer.metadata.max_timestamp, 1700000009000, "the newest record's time, not i64::MIN");
    }

    #[test]
    fn test_null_key_value_handling() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();

        let mut canonical = create_test_canonical_record(0, 1);
        canonical.records[0].key = None;
        canonical.records[0].value = None;

        writer.write_batch(&canonical).unwrap();
        let (index, metadata) = writer.commit().unwrap();

        assert_eq!(metadata.record_count, 1);

        // Verify document was stored
        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.num_docs(), 1);
    }

    #[test]
    fn test_empty_headers() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();

        let mut canonical = create_test_canonical_record(0, 1);
        canonical.records[0].headers = vec![];

        writer.write_batch(&canonical).unwrap();
        let (index, _metadata) = writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.num_docs(), 1);
    }

    #[test]
    fn test_large_batch_1000_records() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();
        let canonical = create_test_canonical_record(0, 1000);

        writer.write_batch(&canonical).unwrap();
        let (index, metadata) = writer.commit().unwrap();

        assert_eq!(metadata.record_count, 1000);
        assert_eq!(metadata.last_offset, 999);

        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.num_docs(), 1000);
    }

    #[test]
    fn test_transactional_batch() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();

        let mut canonical = create_test_canonical_record(0, 10);
        canonical.is_transactional = true;
        canonical.is_control = false;

        writer.write_batch(&canonical).unwrap();
        let (_index, metadata) = writer.commit().unwrap();

        assert_eq!(metadata.record_count, 10);
    }

    #[test]
    fn test_compression_types() {
        for compression in &[
            CompressionType::None,
            CompressionType::Gzip,
            CompressionType::Snappy,
            CompressionType::Lz4,
            CompressionType::Zstd,
        ] {
            let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();

            let mut canonical = create_test_canonical_record(0, 5);
            canonical.compression = *compression;

            writer.write_batch(&canonical).unwrap();
            let (_index, metadata) = writer.commit().unwrap();

            assert_eq!(metadata.record_count, 5);
        }
    }

    #[test]
    fn test_round_trip_write_and_query() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();
        let canonical = create_test_canonical_record(0, 100);

        writer.write_batch(&canonical).unwrap();
        let (index, metadata) = writer.commit().unwrap();

        // Create reader from in-memory index
        let reader = index.reader().unwrap();
        let (_schema, schema_fields) = SchemaFields::build_schema();
        let test_reader = TantivySegmentReader {
            index,
            reader,
            schema_fields,
            metadata,
            remote: false,
        };

        // Query for offset range 10-20
        let results = test_reader.query_by_offset_range(10, 20).unwrap();
        assert_eq!(results.len(), 10);

        // Verify offsets are correct and sorted
        for (i, record) in results.iter().enumerate() {
            assert_eq!(record.offset, 10 + i as i64);
            assert_eq!(record.key, Some(format!("key-{}", 10 + i).into_bytes()));
            assert_eq!(record.value, Some(format!("value-{}", 10 + i).into_bytes()));
        }
    }

    #[test]
    fn test_query_by_offset_range_boundaries() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();
        let canonical = create_test_canonical_record(100, 50);

        writer.write_batch(&canonical).unwrap();
        let (index, metadata) = writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let (_schema, schema_fields) = SchemaFields::build_schema();
        let test_reader = TantivySegmentReader {
            index,
            reader,
            schema_fields,
            metadata,
            remote: false,
        };

        // Test exact boundaries
        let results = test_reader.query_by_offset_range(100, 150).unwrap();
        assert_eq!(results.len(), 50);
        assert_eq!(results.first().unwrap().offset, 100);
        assert_eq!(results.last().unwrap().offset, 149);

        // Test partial range
        let results = test_reader.query_by_offset_range(110, 120).unwrap();
        assert_eq!(results.len(), 10);
        assert_eq!(results.first().unwrap().offset, 110);
        assert_eq!(results.last().unwrap().offset, 119);

        // Test out of range
        let results = test_reader.query_by_offset_range(200, 300).unwrap();
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_query_preserves_headers() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();
        let canonical = create_test_canonical_record(0, 5);

        writer.write_batch(&canonical).unwrap();
        let (index, metadata) = writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let (_schema, schema_fields) = SchemaFields::build_schema();
        let test_reader = TantivySegmentReader {
            index,
            reader,
            schema_fields,
            metadata,
            remote: false,
        };

        let results = test_reader.query_by_offset_range(0, 5).unwrap();
        assert_eq!(results.len(), 5);

        for (i, record) in results.iter().enumerate() {
            assert_eq!(record.headers.len(), 1);
            assert_eq!(record.headers[0].key, "header1");
            assert_eq!(record.headers[0].value, Some(format!("hval-{}", i).into_bytes()));
        }
    }

    #[test]
    fn test_query_null_key_value() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();

        let mut canonical = create_test_canonical_record(0, 5);
        canonical.records[2].key = None;
        canonical.records[2].value = None;

        writer.write_batch(&canonical).unwrap();
        let (index, metadata) = writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let (_schema, schema_fields) = SchemaFields::build_schema();
        let test_reader = TantivySegmentReader {
            index,
            reader,
            schema_fields,
            metadata,
            remote: false,
        };

        let results = test_reader.query_by_offset_range(0, 5).unwrap();
        assert_eq!(results.len(), 5);

        // Check record with null key/value
        assert!(results[2].key.is_none());
        assert!(results[2].value.is_none());

        // Check other records are intact
        assert!(results[0].key.is_some());
        assert!(results[0].value.is_some());
    }

    #[test]
    fn test_large_query_1000_records() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();
        let canonical = create_test_canonical_record(0, 1000);

        writer.write_batch(&canonical).unwrap();
        let (index, metadata) = writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let (_schema, schema_fields) = SchemaFields::build_schema();
        let test_reader = TantivySegmentReader {
            index,
            reader,
            schema_fields,
            metadata,
            remote: false,
        };

        // Query all records
        let results = test_reader.query_by_offset_range(0, 1000).unwrap();
        assert_eq!(results.len(), 1000);

        // Verify sorting
        for (i, r) in results.iter().enumerate() {
            assert_eq!(r.offset, i as i64);
        }

        // Query middle range
        let results = test_reader.query_by_offset_range(400, 600).unwrap();
        assert_eq!(results.len(), 200);
        assert_eq!(results.first().unwrap().offset, 400);
        assert_eq!(results.last().unwrap().offset, 599);
    }

    #[test]
    fn test_multiple_batches_query() {
        let mut writer = TantivySegmentWriter::new_in_ram("test-topic".to_string(), 0, 0).unwrap();

        let batch1 = create_test_canonical_record(0, 100);
        let batch2 = create_test_canonical_record(100, 100);
        let batch3 = create_test_canonical_record(200, 100);

        writer.write_batch(&batch1).unwrap();
        writer.write_batch(&batch2).unwrap();
        writer.write_batch(&batch3).unwrap();
        let (index, metadata) = writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let (_schema, schema_fields) = SchemaFields::build_schema();
        let test_reader = TantivySegmentReader {
            index,
            reader,
            schema_fields,
            metadata,
            remote: false,
        };

        // Query across batch boundaries
        let results = test_reader.query_by_offset_range(90, 110).unwrap();
        assert_eq!(results.len(), 20);
        assert_eq!(results.first().unwrap().offset, 90);
        assert_eq!(results.last().unwrap().offset, 109);

        // Query all batches
        let results = test_reader.query_by_offset_range(0, 300).unwrap();
        assert_eq!(results.len(), 300);
    }

    #[test]
    fn test_serialize_and_deserialize() {
        let temp_dir = tempfile::tempdir().unwrap();
        let output_dir = temp_dir.path().join("segments");

        let mut writer = TantivySegmentWriter::new("test-topic".to_string(), 0, 0).unwrap();
        let canonical = create_test_canonical_record(0, 50);

        writer.write_batch(&canonical).unwrap();
        let (tar_gz_path, _metadata) = writer.commit_and_serialize(&output_dir).unwrap();

        // Verify tar.gz file exists
        assert!(tar_gz_path.exists());
        assert!(tar_gz_path.to_str().unwrap().ends_with(".tar"));

        // Deserialize
        let reader = TantivySegmentReader::open_archive_file(&tar_gz_path).unwrap();

        // Verify metadata
        assert_eq!(reader.metadata.topic, "test-topic");
        assert_eq!(reader.metadata.partition, 0);
        assert_eq!(reader.metadata.record_count, 50);
        assert_eq!(reader.metadata.base_offset, 0);
        assert_eq!(reader.metadata.last_offset, 49);

        // Verify can query
        let results = reader.query_by_offset_range(10, 20).unwrap();
        assert_eq!(results.len(), 10);
        assert_eq!(results.first().unwrap().offset, 10);
    }

    /// The archive is built by copying STORED documents out of the writer's
    /// in-memory index. The JSON field is not stored, so a copy that only
    /// moved stored fields shipped archives in which field queries matched
    /// nothing; it has to be rebuilt from `_value` on the way through.
    #[test]
    fn json_values_stay_searchable_by_field_after_archiving() {
        use tantivy::collector::Count;
        use tantivy::query::TermQuery;
        use tantivy::schema::IndexRecordOption;

        let temp_dir = tempfile::tempdir().unwrap();
        let mut writer = TantivySegmentWriter::new("t".to_string(), 0, 0).unwrap();
        let mut canonical = create_test_canonical_record(0, 30);
        for (i, r) in canonical.records.iter_mut().enumerate() {
            let marker = if i == 7 { "quixoticbellwether" } else { "ordinary" };
            r.value = Some(format!(r#"{{"id":{},"marker":"{}"}}"#, i, marker).into_bytes());
        }
        // One non-JSON value: indexed as text only, must not break the copy.
        canonical.records[3].value = Some(b"quixoticbellwether as plain text".to_vec());
        writer.write_batch(&canonical).unwrap();
        let (tar_gz_path, _) = writer.commit_and_serialize(&temp_dir.path().join("out")).unwrap();

        let reader = TantivySegmentReader::open_archive_file(&tar_gz_path).unwrap();
        let index = reader.index();
        let json = index.schema().get_field(crate::json_index::JSON_FIELD).unwrap();

        // Archiving also wrote the term filter beside the archive, and it knows
        // the marker word under its JSON path — as the analyzed term the
        // archive's dictionary holds — and not a word that is absent.
        let filter_bytes = std::fs::read(crate::term_filter::term_filter_key(&tar_gz_path.to_string_lossy()))
            .expect("term filter written beside the archive");
        let filter = crate::term_filter::TermFilter::from_bytes(&filter_bytes).expect("intact filter");
        let analyzed = |word: &str| {
            let mut a = crate::text_analysis::build_analyzer();
            let mut s = a.token_stream(word);
            let mut out = String::new();
            while s.advance() {
                out = s.token().text.clone();
            }
            out
        };
        let mut term = tantivy::Term::from_field_json_path(json, "marker", true);
        term.append_type_and_str(&analyzed("quixoticbellwether"));
        assert!(filter.may_contain(json.field_id(), term.serialized_value_bytes()));
        let mut absent = tantivy::Term::from_field_json_path(json, "marker", true);
        absent.append_type_and_str(&analyzed("zzzneverwrittenzzz"));
        assert!(!filter.may_contain(json.field_id(), absent.serialized_value_bytes()));
        // from_tar_gz unpacks into a temp dir it has already removed; its own
        // open reader still works, a new one cannot take the lock.
        let searcher = reader.reader.searcher();
        let count = |path: &str, word: &str| {
            // Terms are analyzed at index time (lowercase, stop words, stem).
            let mut analyzer = crate::text_analysis::build_analyzer();
            let mut stream = analyzer.token_stream(word);
            let token = stream.next().expect("one token").text.clone();
            let mut term = tantivy::Term::from_field_json_path(json, path, true);
            term.append_type_and_str(&token);
            searcher
                .search(&TermQuery::new(term, IndexRecordOption::Basic), &Count)
                .unwrap()
        };
        assert_eq!(count("marker", "quixoticbellwether"), 1, "only record 7's marker holds it");
        assert_eq!(count("marker", "ordinary"), 28, "30 minus record 7 and the plain-text one");

        // Offset reads use field ids rebuilt from code: still correct.
        let rows = reader.query_by_offset_range(0, 30).unwrap();
        assert_eq!(rows.len(), 30);
        assert_eq!(rows[7].value.as_deref(), Some(br#"{"id":7,"marker":"quixoticbellwether"}"#.as_slice()));
    }

    #[test]
    fn test_serialize_large_segment() {
        let temp_dir = tempfile::tempdir().unwrap();
        let output_dir = temp_dir.path().join("segments");

        let mut writer = TantivySegmentWriter::new("large-topic".to_string(), 5, 1000).unwrap();
        let canonical = create_test_canonical_record(1000, 500);

        writer.write_batch(&canonical).unwrap();
        let (tar_gz_path, metadata) = writer.commit_and_serialize(&output_dir).unwrap();

        assert!(tar_gz_path.exists());
        assert_eq!(metadata.record_count, 500);

        // Verify file is compressed (should be smaller than raw data)
        let file_size = std::fs::metadata(&tar_gz_path).unwrap().len();
        assert!(file_size > 0);

        // Deserialize and query
        let reader = TantivySegmentReader::open_archive_file(&tar_gz_path).unwrap();
        let results = reader.query_by_offset_range(1000, 1500).unwrap();
        assert_eq!(results.len(), 500);
    }

    #[test]
    fn test_round_trip_preserves_all_data() {
        let temp_dir = tempfile::tempdir().unwrap();
        let output_dir = temp_dir.path().join("segments");

        let mut writer = TantivySegmentWriter::new("test-topic".to_string(), 0, 0).unwrap();
        let canonical = create_test_canonical_record(0, 20);

        writer.write_batch(&canonical).unwrap();
        let (tar_gz_path, _metadata) = writer.commit_and_serialize(&output_dir).unwrap();

        // Deserialize and verify all records
        let reader = TantivySegmentReader::open_archive_file(&tar_gz_path).unwrap();
        let results = reader.query_by_offset_range(0, 20).unwrap();

        assert_eq!(results.len(), 20);
        for (i, record) in results.iter().enumerate() {
            assert_eq!(record.offset, i as i64);
            assert_eq!(record.key, Some(format!("key-{}", i).into_bytes()));
            assert_eq!(record.value, Some(format!("value-{}", i).into_bytes()));
            assert_eq!(record.headers.len(), 1);
            assert_eq!(record.headers[0].key, "header1");
        }
    }
}

/// Issue #57: archiving the committed index raced Tantivy's background merge
/// threads, and when it lost, the only thing the operator saw was
/// `Failed to add index to tar: No such file or directory (os error 2)`.
#[cfg(test)]
mod archive_tests {
    use super::*;
    use flate2::Compression;

    fn metadata_file(dir: &Path) -> PathBuf {
        let path = dir.join("metadata.json");
        fs::write(&path, b"{}").unwrap();
        path
    }

    /// The failure an operator actually has to diagnose. A bare ENOENT names
    /// neither the file nor the directory nor whether an index was written at
    /// all, so it reads as "the image is missing tar" — which is where issue
    /// #57's analysis went. The message must say where it was looking and what
    /// it found there.
    #[test]
    fn a_failed_archive_names_the_directory_and_its_contents() {
        let temp = tempfile::tempdir().unwrap();
        let metadata_path = metadata_file(temp.path());
        let missing = temp.path().join("index-that-was-never-created");

        let err = TantivySegmentWriter::write_archive(
            &temp.path().join("out.tar.gz"),
            &missing,
            &metadata_path,
        )
        .expect_err("archiving a directory that does not exist must fail");

        let msg = err.to_string();
        assert!(
            msg.contains("index-that-was-never-created"),
            "the error must name the directory it could not archive: {msg}"
        );
        assert!(
            msg.contains("attempts"),
            "the error must say the archive was retried, not that it failed once: {msg}"
        );
        assert!(
            msg.contains("unreadable") || msg.contains("empty"),
            "the error must report what the directory held: {msg}"
        );
    }

    /// An empty-but-present index directory is a different fault from a missing
    /// one, and the message has to distinguish them — this is the shape a
    /// half-written index leaves behind.
    #[test]
    fn an_empty_index_directory_is_reported_as_empty() {
        let temp = tempfile::tempdir().unwrap();
        let empty = temp.path().join("index");
        fs::create_dir_all(&empty).unwrap();

        // `append_dir_all` over an existing empty directory succeeds, so this
        // asserts the diagnostic helper rather than the archive.
        assert_eq!(TantivySegmentWriter::describe_dir(&empty), "empty");
        assert!(TantivySegmentWriter::describe_dir(&temp.path().join("gone"))
            .starts_with("unreadable"));
    }

    /// The archive must be a complete, independently readable gzip stream. The
    /// previous code called `tar.finish()` and let the `GzEncoder` drop, which
    /// flushes best-effort and discards the error, so a truncated archive would
    /// have surfaced later as a corrupt cold segment rather than here.
    #[test]
    fn the_archive_is_a_complete_tar_holding_the_whole_index() {
        let temp = tempfile::tempdir().unwrap();
        let output_dir = temp.path().join("segments");

        let mut writer = TantivySegmentWriter::new("logs".to_string(), 3, 0).unwrap();
        writer
            .write_batch(&tests::create_test_canonical_record(0, 250))
            .unwrap();
        let (tar_gz_path, metadata) = writer.commit_and_serialize(&output_dir).unwrap();

        // A plain tar now (opened in place, not unpacked). List it whole: an
        // archive cut short by an unflushed writer fails here.
        let file = File::open(&tar_gz_path).unwrap();
        assert!(!crate::tar_directory::is_gzip(&std::fs::read(&tar_gz_path).unwrap()), "no longer gzip");
        let mut archive = tar::Archive::new(file);
        let entries: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();

        assert!(
            entries.iter().any(|p| p == "metadata.json"),
            "metadata.json must be in the archive, got {entries:?}"
        );
        assert!(
            entries.iter().any(|p| p.contains("meta.json")),
            "the Tantivy index's own meta.json must be in the archive, got {entries:?}"
        );

        // And the index must still open and answer from the archive, which is
        // what the cold read path does.
        let reader = TantivySegmentReader::open_archive_file(&tar_gz_path).unwrap();
        assert_eq!(reader.metadata().record_count, 250);
        assert_eq!(metadata.record_count, 250);
        assert_eq!(reader.query_by_offset_range(0, 250).unwrap().len(), 250);
    }

    /// Archives written by earlier versions are `.tar.gz`; they still open,
    /// from a file and from downloaded bytes (the fetch path), and a plain tar
    /// opens from bytes too.
    #[test]
    fn archives_of_either_format_open() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let mut writer = TantivySegmentWriter::new("logs".to_string(), 0, 0).unwrap();
        writer.write_batch(&tests::create_test_canonical_record(0, 40)).unwrap();
        let (tar_path, _) = writer.commit_and_serialize(&temp.path().join("out")).unwrap();
        let tar = std::fs::read(&tar_path).unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar).unwrap();
        let gz = gz.finish().unwrap();
        let gz_path = temp.path().join("old.tar.gz");
        std::fs::write(&gz_path, &gz).unwrap();

        for reader in [
            TantivySegmentReader::open_archive_file(&tar_path).unwrap(),
            TantivySegmentReader::open_archive_file(&gz_path).unwrap(),
            TantivySegmentReader::from_archive_bytes(bytes::Bytes::from(tar)).unwrap(),
            TantivySegmentReader::from_archive_bytes(bytes::Bytes::from(gz)).unwrap(),
        ] {
            assert_eq!(reader.query_by_offset_range(0, 40).unwrap().len(), 40);
        }
        assert!(TantivySegmentReader::open_tar_file(&gz_path).unwrap().is_none(), "gzip is not opened in place");
    }

    /// The same path driven through enough batches to make Tantivy flush more
    /// than one in-index segment, so `commit()` has real merge work pending when
    /// the archive starts. This is the production shape that failed: a topic
    /// whose segments were large enough to trigger a merge, while a smaller
    /// topic on the identical binary archived fine.
    #[test]
    fn an_index_with_merge_work_pending_still_archives() {
        let temp = tempfile::tempdir().unwrap();
        let output_dir = temp.path().join("segments");

        let mut writer = TantivySegmentWriter::new("logs".to_string(), 0, 0).unwrap();
        let per_batch = 2_000;
        let batches = 12;
        for b in 0..batches {
            writer
                .write_batch(&tests::create_test_canonical_record(
                    (b * per_batch) as i64,
                    per_batch,
                ))
                .unwrap();
        }

        let (tar_gz_path, metadata) = writer
            .commit_and_serialize(&output_dir)
            .expect("an index with pending merges must archive, not fail with ENOENT");

        assert_eq!(metadata.record_count, batches * per_batch);

        let reader = TantivySegmentReader::open_archive_file(&tar_gz_path).unwrap();
        assert_eq!(
            reader
                .query_by_offset_range(0, (batches * per_batch) as i64)
                .unwrap()
                .len(),
            batches * per_batch
        );
    }
}
