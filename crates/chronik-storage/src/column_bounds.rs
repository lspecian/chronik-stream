//! Column bounds: for each numeric column of an archived segment, the lowest
//! and highest value in every block of 1,024 documents.
//!
//! A sorted search keeps a page of hits and can stop once no later document
//! can beat the worst of them; deciding that needs, per block, a bound on the
//! sort key of every document from there on. Built at query time it costs a
//! pass over the whole column of every archive, which on a cold node is a read
//! of every column page from disk (a sorted search after a restart went from
//! 137 to 279 ms). Written with the archive, it is a few kilobytes per column.
//!
//! The columns covered are the schema's numeric fast fields and the number
//! paths of the JSON field (found in the term dictionary by
//! [`crate::pattern_terms::build`]), named as searches resolve them
//! (`_json.a.b`). A column a search names otherwise, or one this file does
//! not hold, is bounded by reading it as before.
//!
//! Values are as searches compare them: integers and floats as `f64`, dates
//! in milliseconds, booleans as 0 and 1. A float column
//! holding NaN is left out (NaN sorts above every number, so it has no useful
//! bound).
//!
//! Layout (little endian), followed by Tantivy's file footer:
//! ```text
//! "CKB3" | max doc u32 | columns u32 | directory bytes u32
//! directory, per column: name length u32 | name | column type code u8
//!                        | blocks u32 | data offset u64 (from the file's start)
//! data, per column: per block: lowest f64 | highest f64
//! ```
//!
//! A search needs one column's bounds: it reads the head and the directory,
//! then that column's data alone. A file of another version is not used:
//! `CKB2` bounded dates by the second, below the newest record of a block.

use chronik_common::Result;
use tantivy::columnar::{Column, ColumnType, DynamicColumn};
use tantivy::{DocId, HasLen, SegmentReader};

/// The extension of a segment's column bounds file.
pub const EXTENSION: &str = "bounds";
/// Documents per block.
pub const BLOCK_SHIFT: u32 = 10;
const MAGIC: &[u8; 4] = b"CKB3";
/// Magic, max doc, columns, directory bytes.
const HEAD: usize = 16;

/// The bounds file of one segment: its numeric schema fast fields and the
/// JSON number paths `json_paths` (term-dictionary paths, segments separated
/// by `\x01`).
pub fn build(segment: &SegmentReader, json_paths: &[Vec<u8>]) -> Result<Vec<u8>> {
    let schema = segment.schema();
    let mut names: Vec<String> = schema
        .fields()
        .filter(|(_, entry)| entry.is_fast() && !matches!(entry.field_type().value_type(), tantivy::schema::Type::Json))
        .map(|(_, entry)| entry.name().to_string())
        .collect();
    for path in json_paths {
        let Ok(path) = std::str::from_utf8(path) else { continue };
        names.push(format!("{}.{}", crate::json_index::JSON_FIELD, path.replace('\u{1}', ".")));
    }
    names.sort();
    names.dedup();

    let max_doc = segment.max_doc();
    let mut columns: Vec<(&str, ColumnType, Vec<(f64, f64)>)> = Vec::new();
    for name in &names {
        let handles = segment.fast_fields().dynamic_column_handles(name).unwrap_or_default();
        for handle in handles {
            let Some(blocks) = handle.open().ok().and_then(|c| block_extremes(&c, max_doc)) else { continue };
            columns.push((name, handle.column_type(), blocks));
        }
    }
    let directory: usize = columns.iter().map(|(name, _, _)| 4 + name.len() + 1 + 4 + 8).sum();
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&max_doc.to_le_bytes());
    out.extend_from_slice(&(columns.len() as u32).to_le_bytes());
    out.extend_from_slice(&(directory as u32).to_le_bytes());
    let mut data_at = (HEAD + directory) as u64;
    for (name, column_type, blocks) in &columns {
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(column_type.to_code());
        out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
        out.extend_from_slice(&data_at.to_le_bytes());
        data_at += blocks.len() as u64 * 16;
    }
    for (_, _, blocks) in &columns {
        for (lo, hi) in blocks {
            out.extend_from_slice(&lo.to_le_bytes());
            out.extend_from_slice(&hi.to_le_bytes());
        }
    }
    Ok(out)
}

/// Per block, the lowest and highest value of a numeric column, as searches
/// compare them; `None` for a column of another type or holding NaN. A block
/// with no value is `(+inf, -inf)`.
pub fn block_extremes(column: &DynamicColumn, max_doc: DocId) -> Option<Vec<(f64, f64)>> {
    let blocks = (max_doc as usize).div_ceil(1 << BLOCK_SHIFT);
    let mut out = vec![(f64::INFINITY, f64::NEG_INFINITY); blocks];
    let mut nan = false;
    let mut put = |doc: DocId, v: f64| {
        nan |= v.is_nan();
        let b = &mut out[(doc >> BLOCK_SHIFT) as usize];
        b.0 = b.0.min(v);
        b.1 = b.1.max(v);
    };
    match column {
        DynamicColumn::I64(c) => each_value(c, max_doc, |d, v| put(d, v as f64)),
        DynamicColumn::U64(c) => each_value(c, max_doc, |d, v| put(d, v as f64)),
        DynamicColumn::F64(c) => each_value(c, max_doc, &mut put),
        DynamicColumn::DateTime(c) => each_value(c, max_doc, |d, v| put(d, v.into_timestamp_millis() as f64)),
        DynamicColumn::Bool(c) => each_value(c, max_doc, |d, v| put(d, f64::from(u8::from(v)))),
        _ => return None,
    }
    (!nan).then_some(out)
}

/// Each document's value of a column, in document order; the first value of a
/// multi-valued one.
fn each_value<T>(c: &Column<T>, max_doc: DocId, mut f: impl FnMut(DocId, T))
where
    T: tantivy::columnar::MonotonicallyMappableToU64 + PartialOrd + Copy + Send + Sync + std::fmt::Debug + 'static,
{
    if c.get_cardinality() == tantivy::columnar::Cardinality::Full && max_doc > 0 {
        let mut buf = Vec::new();
        let mut start = 0;
        while start < max_doc {
            let n = (max_doc - start).min(4096);
            buf.clear();
            buf.resize(n as usize, c.values.get_val(start));
            c.values.get_range(start as u64, &mut buf);
            for (i, v) in buf.iter().enumerate() {
                f(start + i as DocId, *v);
            }
            start += n;
        }
    } else {
        for doc in 0..max_doc {
            if let Some(v) = c.first(doc) {
                f(doc, v);
            }
        }
    }
}

/// A bounds file as read from an archive: its head and directory, read when
/// opened; a column's data is read when asked for. Every offset is
/// bounds-checked, so a damaged file yields `None`, never a panic.
pub struct ColumnBounds {
    pub max_doc: u32,
    file: tantivy::directory::FileSlice,
    /// Per column: name, type code, blocks, data offset.
    columns: Vec<(Vec<u8>, u8, usize, u64)>,
}

impl ColumnBounds {
    /// Reads the head and the directory of `file` (a few hundred bytes).
    pub fn open(file: tantivy::directory::FileSlice) -> Option<Self> {
        let len = file.len();
        if len < HEAD {
            return None;
        }
        let head = file.read_bytes_slice(0..HEAD).ok()?;
        let head = head.as_slice();
        if &head[..4] != MAGIC {
            return None;
        }
        let u32_at = |b: &[u8], at: usize| -> Option<u32> { Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?)) };
        let max_doc = u32_at(head, 4)?;
        let count = u32_at(head, 8)? as usize;
        let directory_len = u32_at(head, 12)? as usize;
        let end = HEAD.checked_add(directory_len).filter(|&e| e <= len)?;
        let directory = file.read_bytes_slice(HEAD..end).ok()?;
        let mut rest = directory.as_slice();
        let mut take = |n: usize| -> Option<&[u8]> {
            let (out, tail) = (rest.get(..n)?, rest.get(n..)?);
            rest = tail;
            Some(out)
        };
        let mut columns = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            let name_len = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
            let name = take(name_len)?.to_vec();
            let code = take(1)?[0];
            let blocks = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
            let at = u64::from_le_bytes(take(8)?.try_into().ok()?);
            columns.push((name, code, blocks, at));
        }
        Some(Self { max_doc, file, columns })
    }

    /// The per-block `(lowest, highest)` of column `name` of type
    /// `column_type`, reading that column's data alone.
    pub fn get(&self, name: &str, column_type: ColumnType) -> Option<Vec<(f64, f64)>> {
        let (_, _, blocks, at) =
            self.columns.iter().find(|(n, code, _, _)| n == name.as_bytes() && *code == column_type.to_code())?;
        let start = usize::try_from(*at).ok()?;
        let end = blocks.checked_mul(16).and_then(|n| start.checked_add(n)).filter(|&e| e <= self.file.len())?;
        let data = self.file.read_bytes_slice(start..end).ok()?;
        Some(
            data.as_slice()
                .chunks_exact(16)
                .map(|c| (f64::from_le_bytes(c[..8].try_into().unwrap()), f64::from_le_bytes(c[8..].try_into().unwrap())))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::schema::{Schema, FAST, INDEXED};
    use tantivy::{Index, IndexWriter, TantivyDocument};

    #[test]
    fn bounds_hold_every_block_of_every_numeric_column() {
        let dir = tempfile::tempdir().unwrap();
        let mut sb = Schema::builder();
        let off = sb.add_i64_field("_offset", INDEXED | FAST);
        let ts = sb.add_date_field(
            "_ts",
            tantivy::schema::DateOptions::from(INDEXED | FAST).set_precision(tantivy::schema::DateTimePrecision::Milliseconds),
        );
        let json = sb.add_json_field(crate::json_index::JSON_FIELD, crate::json_index::json_field_options());
        let index = Index::create_in_dir(dir.path(), sb.build()).unwrap();
        let mut w: IndexWriter = index.writer_with_num_threads(1, 30_000_000).unwrap();
        let n = 5_000i64;
        for o in 0..n {
            let mut d = TantivyDocument::new();
            d.add_i64(off, o);
            d.add_date(ts, tantivy::DateTime::from_timestamp_millis(1_700_000_000_000 + o * 7));
            let mut obj = std::collections::BTreeMap::new();
            obj.insert("Timestamp".to_string(), tantivy::schema::OwnedValue::I64(1_700_000_000_000 - o * 3));
            if o % 2 == 0 {
                let mut inner = std::collections::BTreeMap::new();
                inner.insert("ms".to_string(), tantivy::schema::OwnedValue::F64(o as f64 / 4.0));
                obj.insert("lat".to_string(), tantivy::schema::OwnedValue::Object(inner.into_iter().collect()));
            }
            obj.insert("svc".to_string(), tantivy::schema::OwnedValue::Str("a".into()));
            d.add_object(json, obj);
            w.add_document(d).unwrap();
        }
        w.commit().unwrap();
        w.wait_merging_threads().unwrap();
        crate::segment_files::write_for_index(dir.path()).unwrap();

        let index = Index::open_in_dir(dir.path()).unwrap();
        let searcher = index.reader().unwrap().searcher();
        let seg = &searcher.segment_readers()[0];
        assert!(crate::segment_files::verify(index.directory(), [seg.segment_id()]).is_empty());
        let bytes = crate::segment_files::read(index.directory(), seg.segment_id(), EXTENSION).unwrap();
        let bounds = ColumnBounds::open(tantivy::directory::FileSlice::from(bytes.to_vec())).unwrap();
        assert_eq!(bounds.max_doc, seg.max_doc());
        let blocks = (n as usize).div_ceil(1024);
        // Each stored block equals the column read directly.
        for (name, ty) in [
            ("_offset", ColumnType::I64),
            ("_ts", ColumnType::DateTime),
            ("_json.Timestamp", ColumnType::I64),
            ("_json.lat.ms", ColumnType::F64),
        ] {
            let got = bounds.get(name, ty).unwrap_or_else(|| panic!("{name} missing"));
            assert_eq!(got.len(), blocks, "{name}");
            let handle = seg.fast_fields().dynamic_column_handles(name).unwrap().into_iter().find(|h| h.column_type() == ty).unwrap();
            assert_eq!(Some(got), block_extremes(&handle.open().unwrap(), seg.max_doc()), "{name}");
        }
        assert_eq!(bounds.get("_offset", ColumnType::I64).unwrap()[1], (1024.0, 2047.0));
        assert_eq!(bounds.get("_ts", ColumnType::DateTime).unwrap()[0], (1_700_000_000_000.0, 1_700_000_007_161.0));
        assert_eq!(bounds.get("_json.Timestamp", ColumnType::I64).unwrap()[0].1, 1_700_000_000_000.0);
        // Strings, unknown columns and a wrong type are not there.
        assert!(bounds.get("_json.svc", ColumnType::Str).is_none());
        assert!(bounds.get("_json.missing", ColumnType::I64).is_none());
        assert!(bounds.get("_offset", ColumnType::F64).is_none());
        // Opening reads the head and the directory; a column, its data alone.
        let (counted, read) = Counted::new(bytes.as_slice());
        let bounds = ColumnBounds::open(counted).unwrap();
        let opened = read.load(std::sync::atomic::Ordering::Relaxed);
        assert!(opened < 200, "opening read {opened} bytes");
        bounds.get("_json.Timestamp", ColumnType::I64).unwrap();
        assert_eq!(read.load(std::sync::atomic::Ordering::Relaxed) - opened, blocks * 16);
        assert!(bytes.len() > 4 * blocks * 16, "the file holds more than one column");
        // A truncated file never panics.
        for cut in 0..bytes.len() {
            if let Some(b) = ColumnBounds::open(tantivy::directory::FileSlice::from(bytes.as_slice()[..cut].to_vec())) {
                let _ = b.get("_json.lat.ms", ColumnType::F64);
            }
        }
    }

    /// A file in memory that counts the bytes read from it.
    #[derive(Debug)]
    struct Counted {
        bytes: Vec<u8>,
        read: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Counted {
        fn new(bytes: &[u8]) -> (tantivy::directory::FileSlice, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
            let read = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let handle = Self { bytes: bytes.to_vec(), read: read.clone() };
            (tantivy::directory::FileSlice::new(std::sync::Arc::new(handle)), read)
        }
    }

    impl tantivy::HasLen for Counted {
        fn len(&self) -> usize {
            self.bytes.len()
        }
    }

    impl tantivy::directory::FileHandle for Counted {
        fn read_bytes(&self, range: std::ops::Range<usize>) -> std::io::Result<tantivy::directory::OwnedBytes> {
            self.read.fetch_add(range.len(), std::sync::atomic::Ordering::Relaxed);
            Ok(tantivy::directory::OwnedBytes::new(self.bytes[range].to_vec()))
        }
    }
}
