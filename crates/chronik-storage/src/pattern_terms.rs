//! Pattern term lists: the string terms of each archived segment's JSON field
//! as plain lists with a trigram index, so a pattern with no fixed start
//! (`*tion`, `*nnec*`) can be matched without walking the term dictionary.
//!
//! A pattern query matches indexed terms. With a fixed start the term
//! dictionary is entered at that start and pruned as it goes, which is cheap.
//! A leading wildcard prunes nothing: every term at the path has to be
//! decoded, about 450 ns each. A path holding log bodies has a million or more
//! distinct terms per archive (identifiers and numbers mostly), so `*tion`
//! cost ~0.5 s per archive. The same terms laid out one after another are
//! scanned in a tenth of that, a literal the pattern requires (`tion`, `nnec`)
//! being found with a substring search first, so only terms containing it are
//! run through the pattern's automaton.
//!
//! A scan still reads every term: 319 MB at `Body` in an archive of 62M log
//! records (18.75M terms), the whole of it fetched from a remote store for
//! each query. So each path's terms are also indexed by their trigrams: the
//! terms (by position in the section) holding each 3-byte sequence. A literal
//! of three bytes or more is looked up by its trigrams, the lists intersected,
//! and only the candidates' blocks of terms read and checked (`nnec`: 16
//! candidates of 18.75M, a few KB of postings and 4 blocks of terms instead
//! of 319 MB). Trigrams are indexed rarest first until their postings add up
//! to the section's term count (at least [`MIN_GRAM_POSTINGS`]): in that
//! archive 12,950 distinct trigrams, the rarest 8,764 in 0.2 MB, the common
//! ones (4,096 of them are hex digits, each in ~60K identifiers) left out. A
//! literal whose trigrams are all left out, or shorter than three bytes, is
//! matched by a scan.
//!
//! One file per segment, `<segment id>.patterns`, written into the index
//! directory before the archive is packed (`crate::segment_files`), so it
//! travels inside the archive and opens with it. Terms are kept in
//! term-dictionary order, grouped by path (one section per `path,
//! end-of-path, string type` prefix), so a term's ordinal in the dictionary is
//! its section's first ordinal plus its position. The list is checked against
//! the segment it describes (term count, document count) and, being written
//! through Tantivy's directory, carries its file footer and checksum, checked
//! with the archive's own (`segment_files::verify`); an archive without one,
//! or with one that does not fit, is searched by walking the dictionary.
//!
//! Layout (little endian), the directory first so that opening a list reads
//! only it (recorded in the archive's hotcache, `crate::remote_archive`):
//! ```text
//! "CPT2" | dictionary terms u64 | max doc u32 | sections u32 | directory length u32
//! directory, per section: prefix length u32 | prefix | first ordinal u64 | terms u32
//!     | data offset u64 | data length u32 | blocks offset u64
//!     | grams offset u64 | grams u32 | postings offset u64 | postings length u32
//! per section: data | blocks (u32 per 64 terms) | grams | postings
//! Tantivy file footer (version, crc32), added by its directory
//! ```
//! `data` is each term's text after the prefix, as a LEB128 length and the
//! bytes; block `i` starts at term `64 * i`. `grams` holds every trigram the
//! section's terms contain, sorted, as `gram u32 | postings offset u32 |
//! postings length u32` (offset within the section's postings; length
//! `u32::MAX` for a trigram left out of the index); its postings are the
//! positions of the terms holding it, ascending, as LEB128 deltas. Offsets are
//! from the start of the file.

use std::collections::HashMap;

use chronik_common::{Error, Result};
use tantivy::directory::{FileSlice, OwnedBytes};
use tantivy::{HasLen as _, SegmentReader};

/// The extension of a segment's pattern term list (`crate::segment_files`).
pub const EXTENSION: &str = "patterns";

const MAGIC: &[u8; 4] = b"CPT2";
const HEADER_LEN: usize = 4 + 8 + 4 + 4 + 4;
/// A directory entry without its prefix.
const ENTRY_LEN: usize = 4 + 8 + 4 + 8 + 4 + 8 + 8 + 4 + 8 + 4;
/// Terms per block.
pub const BLOCK: usize = 64;
/// A trigram's entry in a section's table.
const GRAM_LEN: usize = 12;
/// The postings length of a trigram left out of the index.
const UNINDEXED: u32 = u32::MAX;
/// Trigram postings a section may hold, at least: small sections index every
/// trigram.
pub const MIN_GRAM_POSTINGS: u64 = 4096;
/// The candidates' blocks are read one by one while they are at most this
/// share of the section's blocks (1 in 8); past it the whole section is read.
const SPARSE_BLOCKS: usize = 8;
/// The type code of a string value in a JSON term.
const STRING_TYPE: u8 = b's';
/// Ends the path in a JSON term.
const END_OF_PATH: u8 = 0;

/// The list of one segment's string terms in `field`, and the paths of the
/// field holding numbers (for [`crate::column_bounds`], found on the same walk
/// of the dictionary).
pub fn build(segment: &SegmentReader, field: tantivy::schema::Field) -> Result<(Vec<u8>, Vec<Vec<u8>>)> {
    build_with(segment, field, MIN_GRAM_POSTINGS)
}

fn build_with(segment: &SegmentReader, field: tantivy::schema::Field, min_gram_postings: u64) -> Result<(Vec<u8>, Vec<Vec<u8>>)> {
    let inverted = segment.inverted_index(field).map_err(|e| Error::Internal(format!("{e}")))?;
    let dict = inverted.terms();
    let mut sections: Vec<BuiltSection> = Vec::new();
    let mut current: Option<SectionBuilder> = None;
    let mut stream = dict.stream().map_err(|e| Error::Internal(format!("{e}")))?;
    let mut ord = 0u64;
    let mut number_paths: Vec<Vec<u8>> = Vec::new();
    while stream.advance() {
        let key = stream.key();
        if let Some(path) = number_path(key) {
            if number_paths.last().map(Vec::as_slice) != Some(path) {
                number_paths.push(path.to_vec());
            }
        }
        if let Some(prefix_len) = string_prefix_len(key) {
            let (prefix, text) = key.split_at(prefix_len);
            if current.as_ref().map_or(true, |s| s.prefix != prefix) {
                if let Some(done) = current.take() {
                    sections.push(done.finish(min_gram_postings)?);
                }
                current = Some(SectionBuilder::new(prefix, ord));
            }
            current.as_mut().expect("section just opened").push(text);
        }
        ord += 1;
    }
    if let Some(done) = current.take() {
        sections.push(done.finish(min_gram_postings)?);
    }
    number_paths.sort();
    number_paths.dedup();

    let directory_len: usize = sections.iter().map(|s| ENTRY_LEN + s.prefix.len()).sum();
    let body_len: usize = sections.iter().map(|s| s.data.len() + s.blocks.len() + s.grams.len() + s.postings.len()).sum();
    let mut out = Vec::with_capacity(HEADER_LEN + directory_len + body_len);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(dict.num_terms() as u64).to_le_bytes());
    out.extend_from_slice(&segment.max_doc().to_le_bytes());
    out.extend_from_slice(&(sections.len() as u32).to_le_bytes());
    out.extend_from_slice(&(directory_len as u32).to_le_bytes());
    let mut at = (HEADER_LEN + directory_len) as u64;
    for s in &sections {
        out.extend_from_slice(&(s.prefix.len() as u32).to_le_bytes());
        out.extend_from_slice(&s.prefix);
        out.extend_from_slice(&s.first_ord.to_le_bytes());
        out.extend_from_slice(&s.terms.to_le_bytes());
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&(s.data.len() as u32).to_le_bytes());
        at += s.data.len() as u64;
        out.extend_from_slice(&at.to_le_bytes());
        at += s.blocks.len() as u64;
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&((s.grams.len() / GRAM_LEN) as u32).to_le_bytes());
        at += s.grams.len() as u64;
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&(s.postings.len() as u32).to_le_bytes());
        at += s.postings.len() as u64;
    }
    for s in sections {
        out.extend_from_slice(&s.data);
        out.extend_from_slice(&s.blocks);
        out.extend_from_slice(&s.grams);
        out.extend_from_slice(&s.postings);
    }
    Ok((out, number_paths))
}

/// The path of a JSON term holding a number, date or boolean (type codes of
/// Tantivy's JSON terms).
fn number_path(key: &[u8]) -> Option<&[u8]> {
    let end = key.iter().position(|&b| b == END_OF_PATH)?;
    matches!(key.get(end + 1), Some(b'i' | b'u' | b'f' | b'd' | b'o')).then(|| &key[..end])
}

/// Length of the `path, end-of-path, string type` prefix of a JSON string term.
fn string_prefix_len(key: &[u8]) -> Option<usize> {
    let end = key.iter().position(|&b| b == END_OF_PATH)?;
    (key.get(end + 1) == Some(&STRING_TYPE)).then_some(end + 2)
}

/// The distinct trigrams of `text`, sorted, into `out`.
fn trigrams(text: &[u8], out: &mut Vec<u32>) {
    out.clear();
    out.extend(text.windows(3).map(|w| u32::from_be_bytes([0, w[0], w[1], w[2]])));
    out.sort_unstable();
    out.dedup();
}

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

struct SectionBuilder {
    prefix: Vec<u8>,
    first_ord: u64,
    terms: u32,
    data: Vec<u8>,
    blocks: Vec<u8>,
}

struct BuiltSection {
    prefix: Vec<u8>,
    first_ord: u64,
    terms: u32,
    data: Vec<u8>,
    blocks: Vec<u8>,
    grams: Vec<u8>,
    postings: Vec<u8>,
}

impl SectionBuilder {
    fn new(prefix: &[u8], first_ord: u64) -> Self {
        Self { prefix: prefix.to_vec(), first_ord, terms: 0, data: Vec::new(), blocks: Vec::new() }
    }

    fn push(&mut self, text: &[u8]) {
        if self.terms as usize % BLOCK == 0 {
            self.blocks.extend_from_slice(&(self.data.len() as u32).to_le_bytes());
        }
        push_varint(&mut self.data, text.len() as u64);
        self.data.extend_from_slice(text);
        self.terms += 1;
    }

    /// The section with its trigram index: counted first, so only the
    /// postings of the trigrams indexed are ever held.
    fn finish(self, min_gram_postings: u64) -> Result<BuiltSection> {
        if u32::try_from(self.data.len()).is_err() {
            return Err(Error::Internal(format!("pattern term list section of {} bytes", self.data.len())));
        }
        let section = Section { data: &self.data, terms: self.terms };
        let mut grams = Vec::new();
        let mut counts: HashMap<u32, u32> = HashMap::new();
        section.for_each(|_, text| {
            trigrams(text, &mut grams);
            for g in &grams {
                *counts.entry(*g).or_default() += 1;
            }
            true
        })?;
        // Rarest first, until the postings reach the budget.
        let mut by_count: Vec<(u32, u32)> = counts.iter().map(|(g, c)| (*c, *g)).collect();
        by_count.sort_unstable();
        let budget = (self.terms as u64).max(min_gram_postings);
        let mut spent = 0u64;
        let mut positions: HashMap<u32, Vec<u32>> = HashMap::new();
        for (count, gram) in by_count {
            if spent + count as u64 > budget {
                break;
            }
            spent += count as u64;
            positions.insert(gram, Vec::with_capacity(count as usize));
        }
        section.for_each(|position, text| {
            trigrams(text, &mut grams);
            for g in &grams {
                if let Some(p) = positions.get_mut(g) {
                    p.push(position as u32);
                }
            }
            true
        })?;
        let mut keys: Vec<u32> = counts.into_keys().collect();
        keys.sort_unstable();
        let mut table = Vec::with_capacity(keys.len() * GRAM_LEN);
        let mut postings = Vec::new();
        for gram in keys {
            table.extend_from_slice(&gram.to_le_bytes());
            match positions.get(&gram) {
                Some(list) => {
                    let start = postings.len();
                    let mut previous = 0u32;
                    for &p in list {
                        push_varint(&mut postings, (p - previous) as u64);
                        previous = p;
                    }
                    table.extend_from_slice(&(start as u32).to_le_bytes());
                    table.extend_from_slice(&((postings.len() - start) as u32).to_le_bytes());
                }
                None => {
                    table.extend_from_slice(&0u32.to_le_bytes());
                    table.extend_from_slice(&UNINDEXED.to_le_bytes());
                }
            }
        }
        if u32::try_from(postings.len()).is_err() {
            return Err(Error::Internal(format!("pattern term list postings of {} bytes", postings.len())));
        }
        Ok(BuiltSection {
            prefix: self.prefix,
            first_ord: self.first_ord,
            terms: self.terms,
            data: self.data,
            blocks: self.blocks,
            grams: table,
            postings,
        })
    }
}

/// A list as read from an archive: its directory, the rest read on demand.
pub struct PatternList {
    file: FileSlice,
    pub dictionary_terms: u64,
    pub max_doc: u32,
    sections: Vec<SectionInfo>,
}

/// Where one path's terms are in a list.
#[derive(Clone, Debug)]
pub struct SectionInfo {
    prefix: Vec<u8>,
    pub first_ord: u64,
    pub terms: u32,
    data: (u64, u32),
    blocks: u64,
    grams: (u64, u32),
    postings: (u64, u32),
}

impl SectionInfo {
    fn block_count(&self) -> usize {
        (self.terms as usize).div_ceil(BLOCK)
    }
}

fn damaged() -> Error {
    Error::Storage("pattern term list is damaged".to_string())
}

fn io(e: std::io::Error) -> Error {
    Error::Storage(format!("reading pattern term list: {e}"))
}

impl PatternList {
    /// Read a list's header and directory (two reads, held by the archive's
    /// hotcache). Every range is checked against the file here, so a damaged
    /// list yields an error, never a panic.
    pub fn open(file: FileSlice) -> Result<Self> {
        let len = file.len() as u64;
        if len < HEADER_LEN as u64 {
            return Err(damaged());
        }
        let head = file.read_bytes_slice(0..HEADER_LEN).map_err(io)?;
        let mut r = Cursor { buf: head.as_slice(), pos: 0 };
        if r.take(4)? != MAGIC {
            return Err(Error::Storage("not a pattern term list".to_string()));
        }
        let dictionary_terms = r.u64()?;
        let max_doc = r.u32()?;
        let count = r.u32()?;
        let directory_len = r.u32()? as u64;
        if HEADER_LEN as u64 + directory_len > len {
            return Err(damaged());
        }
        let directory = file.read_bytes_slice(HEADER_LEN..HEADER_LEN + directory_len as usize).map_err(io)?;
        let mut r = Cursor { buf: directory.as_slice(), pos: 0 };
        let mut sections = Vec::new();
        for _ in 0..count {
            let prefix_len = r.u32()? as usize;
            let prefix = r.take(prefix_len)?.to_vec();
            let s = SectionInfo {
                prefix,
                first_ord: r.u64()?,
                terms: r.u32()?,
                data: (r.u64()?, r.u32()?),
                blocks: r.u64()?,
                grams: (r.u64()?, r.u32()?),
                postings: (r.u64()?, r.u32()?),
            };
            let fits = |at: u64, n: u64| at.checked_add(n).is_some_and(|end| end <= len);
            let blocks_len = s.block_count() as u64 * 4;
            if !fits(s.data.0, s.data.1 as u64)
                || !fits(s.blocks, blocks_len)
                || !fits(s.grams.0, s.grams.1 as u64 * GRAM_LEN as u64)
                || !fits(s.postings.0, s.postings.1 as u64)
            {
                return Err(damaged());
            }
            sections.push(s);
        }
        Ok(Self { file, dictionary_terms, max_doc, sections })
    }

    /// The prefix (path, end of path, string type) of every string path the
    /// segment holds.
    pub fn prefixes(&self) -> impl Iterator<Item = &[u8]> {
        self.sections.iter().map(|s| s.prefix.as_slice())
    }

    /// The section of the terms starting with `prefix`; `None` when the
    /// segment has no string term at that path.
    pub fn section(&self, prefix: &[u8]) -> Option<&SectionInfo> {
        self.sections.iter().find(|s| s.prefix == prefix)
    }

    async fn read(&self, at: u64, len: u64) -> Result<OwnedBytes> {
        let end = at.checked_add(len).filter(|e| *e <= self.file.len() as u64).ok_or_else(damaged)?;
        let range = at as usize..end as usize;
        match self.file.read_bytes_slice_async(range.clone()).await {
            // A file read by range from a remote store reads asynchronously;
            // local files (mapped) and in-memory ones only synchronously.
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => self.file.read_bytes_slice(range).map_err(io),
            read => read.map_err(io),
        }
    }

    /// Every term of the section, with its ordinal, in order.
    pub async fn terms(&self, s: &SectionInfo) -> Result<Vec<(u64, Vec<u8>)>> {
        let data = self.read(s.data.0, s.data.1 as u64).await?;
        let mut out = Vec::with_capacity(s.terms as usize);
        Section { data: data.as_slice(), terms: s.terms }.for_each(|position, text| {
            out.push((s.first_ord + position, text.to_vec()));
            true
        })?;
        Ok(out)
    }

    /// The terms of the section containing `needle` that `keep` accepts, in
    /// order. Found through the trigram index when `needle` has an indexed
    /// trigram; else by scanning the whole section, or not at all when
    /// `scan` is false (`Ok(None)`).
    pub async fn matching(
        &self,
        s: &SectionInfo,
        needle: &[u8],
        scan: bool,
        mut keep: impl FnMut(&[u8]) -> bool,
    ) -> Result<Option<Vec<Vec<u8>>>> {
        let finder = memchr::memmem::Finder::new(needle);
        let mut out = Vec::new();
        let mut offer = |text: &[u8]| {
            if finder.find(text).is_some() && keep(text) {
                out.push(text.to_vec());
            }
        };
        let Some(candidates) = self.candidates(s, needle).await? else {
            if !scan {
                return Ok(None);
            }
            let data = self.read(s.data.0, s.data.1 as u64).await?;
            Section { data: data.as_slice(), terms: s.terms }.for_each(|_, text| {
                offer(text);
                true
            })?;
            return Ok(Some(out));
        };
        let mut blocks: Vec<usize> = candidates.iter().map(|p| *p as usize / BLOCK).collect();
        blocks.dedup();
        let mut wanted = candidates.iter().peekable();
        if blocks.len() * SPARSE_BLOCKS > s.block_count() {
            let data = self.read(s.data.0, s.data.1 as u64).await?;
            Section { data: data.as_slice(), terms: s.terms }.for_each(|position, text| {
                if wanted.next_if(|p| **p as u64 == position).is_some() {
                    offer(text);
                }
                wanted.peek().is_some()
            })?;
            return Ok(Some(out));
        }
        // Each block's bounds (its offset and the next block's), then its terms.
        let bounds = futures::future::try_join_all(blocks.iter().map(|&b| async move {
            let last = b + 1 == s.block_count();
            let raw = self.read(s.blocks + b as u64 * 4, if last { 4 } else { 8 }).await?;
            let raw = raw.as_slice();
            let start = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as u64;
            let end = if last { s.data.1 as u64 } else { u32::from_le_bytes(raw[4..8].try_into().unwrap()) as u64 };
            if start > end || end > s.data.1 as u64 {
                return Err(damaged());
            }
            Ok::<_, Error>((start, end))
        }))
        .await?;
        let texts = futures::future::try_join_all(bounds.iter().map(|&(start, end)| self.read(s.data.0 + start, end - start))).await?;
        for (&b, bytes) in blocks.iter().zip(&texts) {
            let first = (b * BLOCK) as u64;
            let in_block = (s.terms as u64 - first).min(BLOCK as u64);
            let end = first + in_block;
            Section { data: bytes.as_slice(), terms: in_block as u32 }.for_each(|i, text| {
                if wanted.next_if(|p| **p as u64 == first + i).is_some() {
                    offer(text);
                }
                wanted.peek().is_some_and(|p| (**p as u64) < end)
            })?;
            // A candidate the block's terms did not reach is passed over.
            while wanted.next_if(|p| (**p as u64) < end).is_some() {}
        }
        Ok(Some(out))
    }

    /// The positions of the terms holding every indexed trigram of `needle`,
    /// ascending; `None` when it has none (shorter than three bytes, or all
    /// its trigrams too common to be indexed).
    async fn candidates(&self, s: &SectionInfo, needle: &[u8]) -> Result<Option<Vec<u32>>> {
        if needle.len() < 3 || s.grams.1 == 0 {
            return Ok(None);
        }
        let table = self.read(s.grams.0, s.grams.1 as u64 * GRAM_LEN as u64).await?;
        let table = table.as_slice();
        let entry = |i: usize| {
            let e = &table[i * GRAM_LEN..(i + 1) * GRAM_LEN];
            let word = |k: usize| u32::from_le_bytes(e[k..k + 4].try_into().unwrap());
            (word(0), word(4), word(8))
        };
        let mut grams = Vec::new();
        trigrams(needle, &mut grams);
        let mut lists = Vec::new();
        for gram in grams {
            let (mut lo, mut hi) = (0usize, s.grams.1 as usize);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if entry(mid).0 < gram {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            match (lo < s.grams.1 as usize).then(|| entry(lo)) {
                Some((g, offset, len)) if g == gram => {
                    if len != UNINDEXED {
                        if offset as u64 + len as u64 > s.postings.1 as u64 {
                            return Err(damaged());
                        }
                        lists.push((offset, len));
                    }
                }
                // No term holds it, so none holds the needle.
                _ => return Ok(Some(Vec::new())),
            }
        }
        if lists.is_empty() {
            return Ok(None);
        }
        lists.sort_by_key(|(_, len)| *len);
        let read = futures::future::try_join_all(lists.iter().map(|&(offset, len)| self.read(s.postings.0 + offset as u64, len as u64))).await?;
        let mut result: Option<Vec<u32>> = None;
        for bytes in read {
            let mut r = Cursor { buf: bytes.as_slice(), pos: 0 };
            let mut list = Vec::new();
            let mut position = 0u64;
            while r.pos < r.buf.len() {
                let delta = r.varint()? as u64;
                position += delta;
                // Ascending: every delta after the first is at least one.
                if position >= s.terms as u64 || (delta == 0 && !list.is_empty()) {
                    return Err(damaged());
                }
                list.push(position as u32);
            }
            result = Some(match result {
                None => list,
                Some(mut so_far) => {
                    so_far.retain(|p| list.binary_search(p).is_ok());
                    so_far
                }
            });
            if result.as_ref().is_some_and(Vec::is_empty) {
                break;
            }
        }
        Ok(result)
    }
}

/// A run of a section's terms: each a LEB128 length and its text.
struct Section<'a> {
    data: &'a [u8],
    terms: u32,
}

impl<'a> Section<'a> {
    /// Call `f(position, text)` for every term, in order, until it returns false.
    fn for_each(&self, mut f: impl FnMut(u64, &'a [u8]) -> bool) -> Result<()> {
        let mut r = Cursor { buf: self.data, pos: 0 };
        for i in 0..self.terms as u64 {
            let len = r.varint()?;
            if !f(i, r.take(len)?) {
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
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len()).ok_or_else(damaged)?;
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
        Err(damaged())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tantivy::schema::{Schema, TEXT};
    use tantivy::{doc, Index, IndexWriter, TantivyDocument, Term};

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

    /// Bodies with many blocks of terms at `Body`: rare words, and
    /// identifiers sharing common trigrams.
    fn bodies() -> Vec<String> {
        (0..3000).map(|i| format!("w{i:04}x connection{} id{:05}", i % 7, (i * 37) % 100_000)).collect()
    }

    #[test]
    fn lists_hold_each_path_and_find_terms_by_trigram() {
        let words = bodies();
        let bodies: Vec<&str> = words.iter().map(|s| s.as_str()).collect();
        let (dir, json) = json_index(&bodies);
        let index = Index::open_in_dir(dir.path()).unwrap();
        let searcher = index.reader().unwrap().searcher();
        assert_eq!(searcher.segment_readers().len(), 1);
        let seg = &searcher.segment_readers()[0];
        // Every trigram indexed, the default budget, and one so small the
        // common trigrams are left out.
        for budget in [u64::MAX, MIN_GRAM_POSTINGS, 0] {
            let (bytes, _) = build_with(seg, json, budget).unwrap();
            let list = PatternList::open(FileSlice::from(bytes)).unwrap();
            assert_eq!(list.dictionary_terms, seg.inverted_index(json).unwrap().terms().num_terms() as u64);
            assert_eq!(list.max_doc, seg.max_doc());
            for path in ["Body", "svc"] {
                let p = prefix(json, path);
                let want = dictionary_terms(seg, json, &p);
                assert!(!want.is_empty());
                let section = list.section(&p).unwrap();
                assert_eq!(block_on(list.terms(section)).unwrap(), want, "{path}");

                // Exactly the terms containing the needle that `keep` takes,
                // however they are found.
                for needle in [&b"nnect"[..], b"x", b"0", b"w04", b"w0412", b"d0", b"id012", b"front", b"zzz", b"qqq", b""] {
                    let keep = |t: &[u8]| !t.ends_with(b"3");
                    let expected: Vec<Vec<u8>> =
                        want.iter().map(|(_, t)| t.clone()).filter(|t| memchr::memmem::find(t, needle).is_some() && keep(t)).collect();
                    let shown = String::from_utf8_lossy(needle);
                    let got = block_on(list.matching(section, needle, true, keep)).unwrap().unwrap();
                    assert_eq!(got, expected, "{path} {shown:?} budget {budget}");
                    let indexed = block_on(list.candidates(section, needle)).unwrap();
                    if needle.len() < 3 {
                        assert!(indexed.is_none());
                    }
                    if budget == u64::MAX && needle.len() >= 3 {
                        assert!(indexed.is_some(), "{path} {shown:?}");
                    }
                    match indexed {
                        // Without a scan the index answers alone.
                        Some(_) => assert_eq!(block_on(list.matching(section, needle, false, keep)).unwrap().unwrap(), expected),
                        None => assert!(block_on(list.matching(section, needle, false, keep)).unwrap().is_none()),
                    }
                }
            }
            // A number path has no string section; an unknown path neither.
            assert!(list.section(&prefix(json, "n")).is_none());
            assert!(list.section(&prefix(json, "missing")).is_none());
        }
        // The small budget leaves the common trigrams (digits) out, keeps rare ones.
        let (bytes, _) = build_with(seg, json, 0).unwrap();
        let list = PatternList::open(FileSlice::from(bytes)).unwrap();
        let body = list.section(&prefix(json, "Body")).unwrap();
        assert!(block_on(list.candidates(body, b"000")).unwrap().is_none());
        assert!(block_on(list.candidates(body, b"nnect")).unwrap().is_some());
    }

    /// A file counting the bytes read from it.
    #[derive(Clone, Debug)]
    struct Counting {
        bytes: Arc<Vec<u8>>,
        read: Arc<AtomicU64>,
    }

    impl tantivy::HasLen for Counting {
        fn len(&self) -> usize {
            self.bytes.len()
        }
    }

    #[async_trait::async_trait]
    impl tantivy::directory::FileHandle for Counting {
        fn read_bytes(&self, range: std::ops::Range<usize>) -> std::io::Result<OwnedBytes> {
            self.read.fetch_add(range.len() as u64, Ordering::Relaxed);
            Ok(OwnedBytes::new(self.bytes[range].to_vec()))
        }
    }

    #[test]
    fn a_rare_needle_reads_its_blocks_not_the_section() {
        let words = bodies();
        let bodies: Vec<&str> = words.iter().map(|s| s.as_str()).collect();
        let (dir, json) = json_index(&bodies);
        let index = Index::open_in_dir(dir.path()).unwrap();
        let searcher = index.reader().unwrap().searcher();
        let seg = &searcher.segment_readers()[0];
        let (bytes, _) = build(seg, json).unwrap();
        let file = Counting { bytes: Arc::new(bytes), read: Arc::default() };
        let list = PatternList::open(FileSlice::new(Arc::new(file.clone()))).unwrap();
        let section = list.section(&prefix(json, "Body")).unwrap().clone();
        let before = file.read.load(Ordering::Relaxed);
        let got = block_on(list.matching(&section, b"w0412", true, |_| true)).unwrap().unwrap();
        assert_eq!(got, vec![b"w0412x".to_vec()]);
        let read = file.read.load(Ordering::Relaxed) - before;
        // The trigram table, a few postings and one block of terms: not the terms.
        let table = section.grams.1 as u64 * GRAM_LEN as u64;
        assert!(read < table + section.data.1 as u64 / 8, "read {read}: table {table}, terms {}", section.data.1);
    }

    #[test]
    fn a_damaged_list_is_refused_and_never_panics() {
        let (dir, _) = json_index(&["alpha beta connection", "gamma delta connections"]);
        crate::segment_files::write_for_index(dir.path()).unwrap();
        let segment = Index::open_in_dir(dir.path()).unwrap().searchable_segment_ids().unwrap()[0];
        let path = dir.path().join(crate::segment_files::file_name(segment, EXTENSION));
        let file = std::fs::read(&path).unwrap();
        let verify_on_disk = || crate::segment_files::verify(Index::open_in_dir(dir.path()).unwrap().directory(), [segment]);
        assert!(verify_on_disk().is_empty());
        // Any damaged byte, the footer's included, fails the check.
        for i in 0..file.len() {
            let mut bad = file.clone();
            bad[i] ^= 0x5a;
            std::fs::write(&path, &bad).unwrap();
            assert_eq!(verify_on_disk(), vec![crate::segment_files::file_name(segment, EXTENSION)], "flip at {i} passed the checksum");
        }
        std::fs::write(&path, &file).unwrap();
        assert!(verify_on_disk().is_empty());

        // Reading a damaged list (as a search would, if its checks had not
        // run) may fail but never panics.
        let body = crate::segment_files::read(Index::open_in_dir(dir.path()).unwrap().directory(), segment, EXTENSION).unwrap();
        let body = body.as_slice();
        let read_all = |bytes: &[u8]| {
            if let Ok(list) = PatternList::open(FileSlice::from(bytes.to_vec())) {
                for path in [&b"Body\0s"[..], b"svc\0s"] {
                    if let Some(s) = list.section(path) {
                        let _ = block_on(list.terms(s));
                        for needle in [&b"a"[..], b"nnect", b"alph"] {
                            let _ = block_on(list.matching(s, needle, true, |_| true));
                        }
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
