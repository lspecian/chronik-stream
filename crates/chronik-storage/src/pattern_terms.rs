//! Pattern term lists: the string terms of each archived segment's JSON field
//! as plain lists, so a pattern with no fixed start (`*tion`, `*nnec*`) can be
//! matched without walking the term dictionary.
//!
//! A pattern query matches indexed terms. With a fixed start the term
//! dictionary (an FST) is entered at that start and pruned as it goes, which
//! is cheap. A leading wildcard prunes nothing: every term at the path has to
//! be decoded from the FST, about 450 ns each. A path holding log bodies has a
//! million or more distinct terms per archive (identifiers and numbers mostly),
//! so `*tion` cost ~0.5 s per archive and a search over 47 archives ~3.7 s.
//! The same terms laid out one after another are scanned with the pattern's
//! automaton in a tenth of that, and a literal the pattern requires (`tion`,
//! `nnec`) is found with a substring search first, so only terms containing it
//! are run through the automaton at all.
//!
//! One file per segment, `<segment id>.patterns`, written into the index
//! directory before the archive is packed ([`write_for_index`]), so it travels
//! inside the archive and opens with it. Terms are kept in term-dictionary
//! order, grouped by path (one section per `path, end-of-path, string type`
//! prefix), so a term's ordinal in the dictionary is its section's first
//! ordinal plus its position: a match is looked up by ordinal, not by walking.
//! The list is checked against the segment it describes (term count, document
//! count) and, being written through Tantivy's directory, carries its file
//! footer and checksum, checked with the archive's own ([`verify`]); an archive
//! without one, or with one that does not fit, is searched by walking the
//! dictionary as before.
//!
//! Layout (little endian):
//! ```text
//! "CPT1" | dictionary terms u64 | max doc u32 | sections u32
//! per section: prefix length u32 | prefix | first ordinal u64 | terms u32
//!              | data length u32 | data | block offsets (u32 per 64 terms)
//! Tantivy file footer (version, crc32), added by its directory
//! ```
//! `data` is each term's text after the prefix, as a LEB128 length and the
//! bytes. Block `i` starts at term `64 * i`, so a substring hit is placed in
//! its term by scanning at most one block.

use std::path::Path;

use chronik_common::{Error, Result};
use std::io::Write as _;

use tantivy::directory::error::OpenReadError;
use tantivy::directory::{Directory as _, ManagedDirectory, OwnedBytes, TerminatingWrite as _};
use tantivy::index::SegmentId;
use tantivy::{Index, SegmentReader};

const MAGIC: &[u8; 4] = b"CPT1";
const HEADER_LEN: usize = 4 + 8 + 4 + 4;
/// Terms per block of the offset index.
pub const BLOCK: usize = 64;
/// The type code of a string value in a JSON term.
const STRING_TYPE: u8 = b's';
/// Ends the path in a JSON term.
const END_OF_PATH: u8 = 0;

/// The list's file name for a segment.
pub fn file_name(segment: SegmentId) -> String {
    format!("{}.patterns", segment.uuid_string())
}

/// Write a pattern term list for every segment of the index in `index_dir`
/// (an index with no JSON field gets none).
pub fn write_for_index(index_dir: &Path, json_field: &str) -> Result<()> {
    let index = Index::open_in_dir(index_dir).map_err(|e| Error::Internal(format!("open {}: {e}", index_dir.display())))?;
    let Ok(field) = index.schema().get_field(json_field) else { return Ok(()) };
    let reader = index
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .map_err(|e: tantivy::TantivyError| Error::Internal(format!("reader: {e}")))?;
    let searcher = reader.searcher();
    let directory = index.directory();
    for segment in searcher.segment_readers() {
        let bytes = build(segment, field)?;
        let name = file_name(segment.segment_id());
        let failed = |e: &dyn std::fmt::Display| Error::Internal(format!("write {name} in {}: {e}", index_dir.display()));
        // A retried pack of the same index writes the list again.
        let _ = directory.delete(Path::new(&name));
        let mut file = directory.open_write(Path::new(&name)).map_err(|e| failed(&e))?;
        file.write_all(&bytes).map_err(|e| failed(&e))?;
        file.terminate().map_err(|e| failed(&e))?;
    }
    Ok(())
}

/// The list of one segment's string terms in `field`.
pub fn build(segment: &SegmentReader, field: tantivy::schema::Field) -> Result<Vec<u8>> {
    let inverted = segment.inverted_index(field).map_err(|e| Error::Internal(format!("{e}")))?;
    let dict = inverted.terms();
    let mut out = Vec::with_capacity(HEADER_LEN);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(dict.num_terms() as u64).to_le_bytes());
    out.extend_from_slice(&segment.max_doc().to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // sections, filled in below

    let mut sections = 0u32;
    let mut current: Option<SectionBuilder> = None;
    let mut stream = dict.stream().map_err(|e| Error::Internal(format!("{e}")))?;
    let mut ord = 0u64;
    while stream.advance() {
        let key = stream.key();
        if let Some(prefix_len) = string_prefix_len(key) {
            let (prefix, text) = key.split_at(prefix_len);
            if current.as_ref().map_or(true, |s| s.prefix != prefix) {
                if let Some(done) = current.take() {
                    done.finish(&mut out);
                    sections += 1;
                }
                current = Some(SectionBuilder::new(prefix, ord));
            }
            current.as_mut().expect("section just opened").push(text);
        }
        ord += 1;
    }
    if let Some(done) = current.take() {
        done.finish(&mut out);
        sections += 1;
    }
    out[16..20].copy_from_slice(&sections.to_le_bytes());
    Ok(out)
}

/// Length of the `path, end-of-path, string type` prefix of a JSON string term.
fn string_prefix_len(key: &[u8]) -> Option<usize> {
    let end = key.iter().position(|&b| b == END_OF_PATH)?;
    (key.get(end + 1) == Some(&STRING_TYPE)).then_some(end + 2)
}

struct SectionBuilder {
    prefix: Vec<u8>,
    first_ord: u64,
    terms: u32,
    data: Vec<u8>,
    blocks: Vec<u32>,
}

impl SectionBuilder {
    fn new(prefix: &[u8], first_ord: u64) -> Self {
        Self { prefix: prefix.to_vec(), first_ord, terms: 0, data: Vec::new(), blocks: Vec::new() }
    }

    fn push(&mut self, text: &[u8]) {
        if self.terms as usize % BLOCK == 0 {
            self.blocks.push(self.data.len() as u32);
        }
        let mut len = text.len();
        loop {
            let byte = (len & 0x7f) as u8;
            len >>= 7;
            if len == 0 {
                self.data.push(byte);
                break;
            }
            self.data.push(byte | 0x80);
        }
        self.data.extend_from_slice(text);
        self.terms += 1;
    }

    fn finish(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.prefix.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.prefix);
        out.extend_from_slice(&self.first_ord.to_le_bytes());
        out.extend_from_slice(&self.terms.to_le_bytes());
        out.extend_from_slice(&(self.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.data);
        for b in self.blocks {
            out.extend_from_slice(&b.to_le_bytes());
        }
    }
}

/// The lists of these segments that fail their checksum, by file name. A
/// segment without a list has nothing to fail.
pub fn verify(directory: &ManagedDirectory, segments: impl IntoIterator<Item = SegmentId>) -> Vec<String> {
    let mut damaged = Vec::new();
    for segment in segments {
        let name = file_name(segment);
        match directory.validate_checksum(Path::new(&name)) {
            Ok(true) | Err(OpenReadError::FileDoesNotExist(_)) => {}
            Ok(false) | Err(_) => damaged.push(name),
        }
    }
    damaged
}

/// A segment's list, without its footer; `None` when it has none or it
/// cannot be read.
pub fn read(directory: &ManagedDirectory, segment: SegmentId) -> Option<OwnedBytes> {
    directory.open_read(Path::new(&file_name(segment))).ok()?.read_bytes().ok()
}

/// A list as read from an archive.
pub struct PatternTerms<'a> {
    pub dictionary_terms: u64,
    pub max_doc: u32,
    sections: u32,
    body: &'a [u8],
}

impl<'a> PatternTerms<'a> {
    /// Read a list's header. Every offset is bounds-checked when used, so a
    /// damaged list yields an error, never a panic.
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN || &bytes[..4] != MAGIC {
            return Err(Error::Storage("not a pattern term list".to_string()));
        }
        Ok(Self {
            dictionary_terms: u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
            max_doc: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            sections: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            body: &bytes[HEADER_LEN..],
        })
    }

    /// The section of the terms starting with `prefix`; `Ok(None)` when the
    /// segment has no string term at that path.
    pub fn section(&self, prefix: &[u8]) -> Result<Option<Section<'a>>> {
        let mut r = Cursor { buf: self.body, pos: 0 };
        for _ in 0..self.sections {
            let prefix_len = r.u32()? as usize;
            let this = r.take(prefix_len)?;
            let first_ord = r.u64()?;
            let terms = r.u32()?;
            let data_len = r.u32()? as usize;
            let data = r.take(data_len)?;
            let blocks = r.take((terms as usize).div_ceil(BLOCK) * 4)?;
            if this == prefix {
                return Ok(Some(Section { first_ord, terms, data, blocks }));
            }
        }
        Ok(None)
    }
}

/// The terms at one path: their texts after the path prefix, in ordinal order.
pub struct Section<'a> {
    pub first_ord: u64,
    pub terms: u32,
    data: &'a [u8],
    blocks: &'a [u8],
}

impl<'a> Section<'a> {
    /// Call `f(ordinal, text)` for every term, in order, until it returns false.
    pub fn for_each(&self, mut f: impl FnMut(u64, &'a [u8]) -> bool) -> Result<()> {
        let mut r = Cursor { buf: self.data, pos: 0 };
        for i in 0..self.terms as u64 {
            let len = r.varint()?;
            if !f(self.first_ord + i, r.take(len)?) {
                break;
            }
        }
        Ok(())
    }

    /// Call `f(ordinal, text)` for every term containing `needle`, in order.
    /// Terms without it are skipped by a substring search over the whole
    /// section; each hit is placed in its term through the block offsets.
    pub fn for_each_containing(&self, needle: &[u8], mut f: impl FnMut(u64, &'a [u8])) -> Result<()> {
        if needle.is_empty() {
            return self.for_each(|ord, text| {
                f(ord, text);
                true
            });
        }
        let finder = memchr::memmem::Finder::new(needle);
        let mut from = 0usize;
        while let Some(hit) = finder.find(&self.data[from..]).map(|h| from + h) {
            // The block holding the hit: the last whose first term starts at
            // or before it.
            let blocks = self.blocks.len() / 4;
            let block_start = |i: usize| -> usize {
                u32::from_le_bytes(self.blocks[i * 4..i * 4 + 4].try_into().unwrap()) as usize
            };
            let (mut lo, mut hi) = (0usize, blocks);
            while hi - lo > 1 {
                let mid = (lo + hi) / 2;
                if block_start(mid) <= hit {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            if blocks == 0 {
                break;
            }
            let mut r = Cursor { buf: self.data, pos: block_start(lo) };
            let mut ord = self.first_ord + (lo * BLOCK) as u64;
            let last_ord = self.first_ord + self.terms as u64;
            // Walk to the term whose text holds the hit; a hit inside a length
            // byte, or across two terms, is no term's and is passed over.
            let mut next = None;
            while ord < last_ord && r.pos <= hit {
                let len = r.varint()?;
                let start = r.pos;
                let text = r.take(len)?;
                if hit >= start && hit + needle.len() <= r.pos {
                    f(ord, text);
                    next = Some(r.pos);
                    break;
                }
                ord += 1;
            }
            // Resume after the term reported (one call per term), or just past
            // a hit that belonged to none.
            from = next.unwrap_or(hit + 1);
            if from >= self.data.len() {
                break;
            }
        }
        Ok(())
    }
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn damaged() -> Error {
        Error::Storage("pattern term list is truncated".to_string())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len()).ok_or_else(Self::damaged)?;
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn varint(&mut self) -> Result<usize> {
        let mut value = 0usize;
        for shift in (0..35).step_by(7) {
            let byte = *self.take(1)?.first().unwrap();
            value |= ((byte & 0x7f) as usize) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(Self::damaged())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::schema::{Schema, TEXT};
    use tantivy::{doc, IndexWriter, TantivyDocument, Term};

    fn json_index(bodies: &[&str]) -> (tempfile::TempDir, tantivy::schema::Field) {
        let dir = tempfile::tempdir().unwrap();
        let mut sb = Schema::builder();
        let text = sb.add_text_field("value", TEXT);
        let json = sb.add_json_field("_json", crate::json_index::json_field_options());
        let index = Index::create_in_dir(dir.path(), sb.build()).unwrap();
        crate::register_analyzer(&index);
        let mut w: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for (i, body) in bodies.iter().enumerate() {
            let mut d = TantivyDocument::default();
            let obj: std::collections::BTreeMap<String, tantivy::schema::OwnedValue> = [
                ("Body".to_string(), serde_json::Value::from(*body).into()),
                ("n".to_string(), serde_json::Value::from(i as i64).into()),
                ("svc".to_string(), serde_json::Value::from(if i % 2 == 0 { "front" } else { "back" }).into()),
            ]
            .into_iter()
            .collect();
            d.add_object(json, obj);
            w.add_document(d).unwrap();
        }
        w.add_document(doc!(text => "plain")).unwrap();
        w.commit().unwrap();
        w.wait_merging_threads().unwrap();
        (dir, json)
    }

    fn prefix(json: tantivy::schema::Field, path: &str) -> Vec<u8> {
        let mut t = Term::from_field_json_path(json, path, true);
        t.append_type_and_str("");
        t.serialized_value_bytes().to_vec()
    }

    /// Every string term of the dictionary at the path, with its ordinal.
    fn dictionary_terms(seg: &SegmentReader, json: tantivy::schema::Field, p: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let inv = seg.inverted_index(json).unwrap();
        let mut s = inv.terms().stream().unwrap();
        let (mut ord, mut out) = (0u64, Vec::new());
        while s.advance() {
            if s.key().starts_with(p) {
                out.push((ord, s.key()[p.len()..].to_vec()));
            }
            ord += 1;
        }
        out
    }

    #[test]
    fn lists_hold_each_path_with_dictionary_ordinals() {
        // More than one block of terms at Body.
        let words: Vec<String> = (0..500).map(|i| format!("w{i:04}x connection{}", i % 7)).collect();
        let bodies: Vec<&str> = words.iter().map(|s| s.as_str()).collect();
        let (dir, json) = json_index(&bodies);
        write_for_index(dir.path(), "_json").unwrap();
        let index = Index::open_in_dir(dir.path()).unwrap();
        let searcher = index.reader().unwrap().searcher();
        assert_eq!(searcher.segment_readers().len(), 1);
        let seg = &searcher.segment_readers()[0];
        assert!(verify(index.directory(), [seg.segment_id()]).is_empty());
        let bytes = read(index.directory(), seg.segment_id()).unwrap();
        let list = PatternTerms::parse(&bytes).unwrap();
        assert_eq!(list.dictionary_terms, seg.inverted_index(json).unwrap().terms().num_terms() as u64);
        assert_eq!(list.max_doc, seg.max_doc());

        for path in ["Body", "svc"] {
            let p = prefix(json, path);
            let want = dictionary_terms(seg, json, &p);
            assert!(!want.is_empty());
            let section = list.section(&p).unwrap().unwrap();
            let mut got = Vec::new();
            section.for_each(|ord, text| { got.push((ord, text.to_vec())); true }).unwrap();
            assert_eq!(got, want, "{path}");

            // Substring candidates: exactly the terms containing the needle,
            // once each, whichever block they fall in.
            for needle in [&b"nnect"[..], b"x", b"0", b"w04", b"front", b"zzz", b""] {
                let mut got = Vec::new();
                section.for_each_containing(needle, |ord, text| got.push((ord, text.to_vec()))).unwrap();
                let want: Vec<_> = want.iter().filter(|(_, t)| memchr::memmem::find(t, needle).is_some()).cloned().collect();
                assert_eq!(got, want, "{path} {:?}", String::from_utf8_lossy(needle));
            }
        }
        // A number path has no string section; an unknown path neither.
        assert!(list.section(&prefix(json, "n")).unwrap().is_none());
        assert!(list.section(&prefix(json, "missing")).unwrap().is_none());
    }

    #[test]
    fn a_damaged_list_is_refused_and_never_panics() {
        let (dir, _) = json_index(&["alpha beta", "gamma delta"]);
        write_for_index(dir.path(), "_json").unwrap();
        let segment = Index::open_in_dir(dir.path()).unwrap().searchable_segment_ids().unwrap()[0];
        let path = dir.path().join(file_name(segment));
        let file = std::fs::read(&path).unwrap();
        let verify_on_disk = || verify(Index::open_in_dir(dir.path()).unwrap().directory(), [segment]);
        assert!(verify_on_disk().is_empty());
        // Any damaged byte, the footer's included, fails the check.
        for i in 0..file.len() {
            let mut bad = file.clone();
            bad[i] ^= 0x5a;
            std::fs::write(&path, &bad).unwrap();
            assert_eq!(verify_on_disk(), vec![file_name(segment)], "flip at {i} passed the checksum");
        }
        std::fs::write(&path, &file).unwrap();
        assert!(verify_on_disk().is_empty());

        // Reading a damaged list (as a search would, if its checks had not
        // run) may fail but never panics.
        let body = read(Index::open_in_dir(dir.path()).unwrap().directory(), segment).unwrap();
        let body = body.as_slice();
        let read_all = |bytes: &[u8]| {
            if let Ok(list) = PatternTerms::parse(bytes) {
                for path in [&b"Body\0s"[..], b"svc\0s"] {
                    if let Ok(Some(s)) = list.section(path) {
                        let _ = s.for_each(|_, _| true);
                        let _ = s.for_each_containing(b"a", |_, _| {});
                    }
                }
            }
        };
        for i in 0..body.len() {
            for flip in [0x01u8, 0x5a, 0xff] {
                let mut bad = body.to_vec();
                bad[i] ^= flip;
                read_all(&bad);
            }
        }
        for n in 0..body.len() {
            read_all(&body[..n]);
        }
    }
}
