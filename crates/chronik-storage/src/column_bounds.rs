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
//! in whole seconds (as milliseconds), booleans as 0 and 1. A float column
//! holding NaN is left out (NaN sorts above every number, so it has no useful
//! bound).
//!
//! Layout (little endian), followed by Tantivy's file footer:
//! ```text
//! "CKB1" | max doc u32 | columns u32
//! per column: name length u32 | name | column type code u8 | blocks u32
//!             | per block: lowest f64 | highest f64
//! ```

use chronik_common::Result;
use tantivy::columnar::{Column, ColumnType, DynamicColumn};
use tantivy::{DocId, SegmentReader};

/// The extension of a segment's column bounds file.
pub const EXTENSION: &str = "bounds";
/// Documents per block.
pub const BLOCK_SHIFT: u32 = 10;
const MAGIC: &[u8; 4] = b"CKB1";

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
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&max_doc.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // columns, filled in below
    let mut columns = 0u32;
    for name in &names {
        let handles = segment.fast_fields().dynamic_column_handles(name).unwrap_or_default();
        for handle in handles {
            let Some(blocks) = handle.open().ok().and_then(|c| block_extremes(&c, max_doc)) else { continue };
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.push(handle.column_type().to_code());
            out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
            for (lo, hi) in blocks {
                out.extend_from_slice(&lo.to_le_bytes());
                out.extend_from_slice(&hi.to_le_bytes());
            }
            columns += 1;
        }
    }
    out[8..12].copy_from_slice(&columns.to_le_bytes());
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
        DynamicColumn::DateTime(c) => each_value(c, max_doc, |d, v| put(d, (v.into_timestamp_secs() * 1000) as f64)),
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

/// A bounds file as read from an archive. Every offset is bounds-checked, so
/// a damaged file yields `None`, never a panic.
pub struct ColumnBounds<'a> {
    pub max_doc: u32,
    columns: u32,
    body: &'a [u8],
}

impl<'a> ColumnBounds<'a> {
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < 12 || &bytes[..4] != MAGIC {
            return None;
        }
        Some(Self {
            max_doc: u32::from_le_bytes(bytes[4..8].try_into().ok()?),
            columns: u32::from_le_bytes(bytes[8..12].try_into().ok()?),
            body: &bytes[12..],
        })
    }

    /// The per-block `(lowest, highest)` of column `name` of type `column_type`.
    pub fn get(&self, name: &str, column_type: ColumnType) -> Option<Vec<(f64, f64)>> {
        let mut pos = 0usize;
        let mut take = |n: usize| -> Option<&'a [u8]> {
            let end = pos.checked_add(n).filter(|&e| e <= self.body.len())?;
            let out = &self.body[pos..end];
            pos = end;
            Some(out)
        };
        for _ in 0..self.columns {
            let len = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
            let this = take(len)?;
            let code = take(1)?[0];
            let blocks = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
            let data = take(blocks.checked_mul(16)?)?;
            if this == name.as_bytes() && code == column_type.to_code() {
                return Some(
                    data.chunks_exact(16)
                        .map(|c| {
                            (f64::from_le_bytes(c[..8].try_into().unwrap()), f64::from_le_bytes(c[8..].try_into().unwrap()))
                        })
                        .collect(),
                );
            }
        }
        None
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
        let ts = sb.add_date_field("_ts", INDEXED | FAST);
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
        let bounds = ColumnBounds::parse(bytes.as_slice()).unwrap();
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
        assert_eq!(bounds.get("_json.Timestamp", ColumnType::I64).unwrap()[0].1, 1_700_000_000_000.0);
        // Strings, unknown columns and a wrong type are not there.
        assert!(bounds.get("_json.svc", ColumnType::Str).is_none());
        assert!(bounds.get("_json.missing", ColumnType::I64).is_none());
        assert!(bounds.get("_offset", ColumnType::F64).is_none());
        // A truncated file never panics.
        for cut in 0..bytes.len() {
            if let Some(b) = ColumnBounds::parse(&bytes.as_slice()[..cut]) {
                let _ = b.get("_json.lat.ms", ColumnType::F64);
            }
        }
    }
}
