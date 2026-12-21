//! Searching archives on a remote object store by byte range.
//!
//! An archive on S3 (or GCS, Azure) used to be downloaded whole into the
//! search cache before a search could open it: a gigabyte for a query that
//! needs a few hundred kilobytes of it, and a cache that could not hold a
//! large topic's archives, so cold searches read most of the topic. Now a
//! search reads only the byte ranges Tantivy asks for.
//!
//! Each archive ends with a **hotcache** (its last tar entry): where every
//! file sits in the tar, and the bytes Tantivy reads whenever it opens the
//! index (file footers, composite-file tables, the store's skip index, the
//! fast-field directory, small files whole). Opening an archive is one ranged
//! read of the archive's tail; every other read is a ranged read of what the
//! query touches, through a block cache ([`RangeCache`]). The hotcache is
//! recorded when the archive is written, by opening the finished index
//! through a directory that notes what it reads ([`RecordingDirectory`]), as
//! Quickwit builds its split hotcache.
//!
//! Archives written before the hotcache are downloaded whole, as before.

use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    Directory, DirectoryLock, FileHandle, Lock, OwnedBytes, WatchCallback, WatchHandle, WritePtr,
};
use tantivy::HasLen;

/// Name of the hotcache's tar entry.
pub const HOTCACHE_ENTRY: &str = "hotcache";
/// Ends the hotcache, after its length.
const MAGIC: &[u8; 8] = b"CHRHOT01";
/// Format version, after the leading magic.
const VERSION: u32 = 1;
/// A read larger than this is left out of the hotcache (fetched when a query
/// needs it): a term dictionary's FST can be tens of megabytes, and a
/// hotcache is read whole by every open.
const MAX_SLICE: usize = 256 * 1024;
/// Recorded reads closer than this are stored as one slice.
const COALESCE_GAP: usize = 4 * 1024;

// ---------------------------------------------------------------------------
// Recording what an open reads
// ---------------------------------------------------------------------------

/// A directory that passes reads through to `inner` and notes each file range
/// read, so the hotcache can hold what opening the index reads.
#[derive(Clone, Debug)]
pub struct RecordingDirectory {
    inner: Arc<dyn Directory>,
    reads: Arc<Mutex<HashMap<PathBuf, Vec<Range<usize>>>>>,
}

impl RecordingDirectory {
    pub fn new(inner: Box<dyn Directory>) -> Self {
        Self { inner: Arc::from(inner), reads: Arc::default() }
    }

    /// The ranges read so far, per file, sorted and merged (ranges closer than
    /// [`COALESCE_GAP`] become one).
    pub fn ranges(&self) -> HashMap<PathBuf, Vec<Range<usize>>> {
        let reads = self.reads.lock().unwrap();
        reads.iter().map(|(path, ranges)| (path.clone(), coalesce(ranges.clone(), COALESCE_GAP))).collect()
    }
}

fn coalesce(mut ranges: Vec<Range<usize>>, gap: usize) -> Vec<Range<usize>> {
    ranges.sort_by_key(|r| (r.start, r.end));
    let mut out: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for r in ranges.into_iter().filter(|r| r.start < r.end) {
        match out.last_mut() {
            Some(last) if r.start <= last.end.saturating_add(gap) => last.end = last.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

#[derive(Debug)]
struct RecordingHandle {
    path: PathBuf,
    inner: Arc<dyn FileHandle>,
    reads: Arc<Mutex<HashMap<PathBuf, Vec<Range<usize>>>>>,
}

impl HasLen for RecordingHandle {
    fn len(&self) -> usize {
        self.inner.len()
    }
}

impl FileHandle for RecordingHandle {
    fn read_bytes(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        self.reads.lock().unwrap().entry(self.path.clone()).or_default().push(range.clone());
        self.inner.read_bytes(range)
    }
}

impl Directory for RecordingDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let inner = self.inner.get_file_handle(path)?;
        Ok(Arc::new(RecordingHandle { path: path.to_path_buf(), inner, reads: self.reads.clone() }))
    }
    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.inner.delete(path)
    }
    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.inner.exists(path)
    }
    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        self.inner.open_write(path)
    }
    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        let data = self.inner.atomic_read(path)?;
        self.reads.lock().unwrap().entry(path.to_path_buf()).or_default().push(0..data.len());
        Ok(data)
    }
    fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.inner.atomic_write(path, data)
    }
    fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }
    fn sync_directory(&self) -> io::Result<()> {
        self.inner.sync_directory()
    }
    fn watch(&self, cb: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(cb)
    }
}


// ---------------------------------------------------------------------------
// The hotcache
// ---------------------------------------------------------------------------

/// One file of an archive: where its bytes sit in the tar and the slices of
/// it the hotcache holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotFile {
    /// Its tar entry name (`index/<file>`, `metadata.json`).
    pub name: String,
    /// Offset of its data in the archive.
    pub start: u64,
    pub len: u64,
    /// `(offset in the file, bytes)`, sorted, not overlapping.
    pub slices: Vec<(u64, Vec<u8>)>,
}

/// Where every file of an archive is, and what opening its index reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Hotcache {
    pub files: Vec<HotFile>,
}

/// What the end of an archive says about its hotcache.
#[derive(Debug)]
pub enum Located {
    Found(Hotcache),
    /// The hotcache is longer than the tail read: read this many bytes from
    /// the end of the archive.
    NeedTail(u64),
    /// No hotcache: an archive written before them (or not a plain tar).
    Absent,
}

impl Hotcache {
    /// `MAGIC VERSION files…` followed by the length of all that and `MAGIC`
    /// again, so a reader finds it from the end of the archive.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(self.files.len() as u32).to_le_bytes());
        for f in &self.files {
            out.extend_from_slice(&(f.name.len() as u32).to_le_bytes());
            out.extend_from_slice(f.name.as_bytes());
            out.extend_from_slice(&f.start.to_le_bytes());
            out.extend_from_slice(&f.len.to_le_bytes());
            out.extend_from_slice(&(f.slices.len() as u32).to_le_bytes());
            for (offset, bytes) in &f.slices {
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(bytes);
            }
        }
        let body_len = out.len() as u64;
        out.extend_from_slice(&body_len.to_le_bytes());
        out.extend_from_slice(MAGIC);
        out
    }

    fn decode_body(body: &[u8]) -> io::Result<Self> {
        let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("hotcache: {what}"));
        let mut r = Reader { data: body, at: 0 };
        if r.take(8).ok_or_else(|| bad("short"))? != MAGIC {
            return Err(bad("magic"));
        }
        let version = r.u32().ok_or_else(|| bad("short"))?;
        if version != VERSION {
            return Err(bad(&format!("version {version}")));
        }
        let n = r.u32().ok_or_else(|| bad("short"))? as usize;
        let mut files = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            let name_len = r.u32().ok_or_else(|| bad("short"))? as usize;
            let name = String::from_utf8(r.take(name_len).ok_or_else(|| bad("short"))?.to_vec())
                .map_err(|_| bad("name"))?;
            let start = r.u64().ok_or_else(|| bad("short"))?;
            let len = r.u64().ok_or_else(|| bad("short"))?;
            let slices_n = r.u32().ok_or_else(|| bad("short"))? as usize;
            let mut slices = Vec::with_capacity(slices_n.min(4096));
            for _ in 0..slices_n {
                let offset = r.u64().ok_or_else(|| bad("short"))?;
                let slice_len = r.u32().ok_or_else(|| bad("short"))? as usize;
                let bytes = r.take(slice_len).ok_or_else(|| bad("short"))?.to_vec();
                if offset + bytes.len() as u64 > len {
                    return Err(bad("slice past its file"));
                }
                slices.push((offset, bytes));
            }
            files.push(HotFile { name, start, len, slices });
        }
        Ok(Hotcache { files })
    }

    /// Find the hotcache in `tail`, the last bytes of an archive (tar end
    /// blocks included).
    pub fn locate(tail: &[u8]) -> io::Result<Located> {
        let Some(last) = tail.iter().rposition(|&b| b != 0) else {
            return Ok(Located::Absent);
        };
        let end = last + 1;
        if end < 16 || &tail[end - 8..end] != MAGIC {
            return Ok(Located::Absent);
        }
        let body_len = u64::from_le_bytes(tail[end - 16..end - 8].try_into().unwrap());
        let zeros = (tail.len() - end) as u64;
        let Some(start) = (end as u64 - 16).checked_sub(body_len) else {
            return Ok(Located::NeedTail(zeros + 16 + body_len));
        };
        Self::decode_body(&tail[start as usize..end - 16]).map(Located::Found)
    }

    /// Record what opening the index in `raw` reads, and hold those bytes of
    /// the archive's files, laid out at `layout` (`(tar name, data offset,
    /// length)`). `raw` hands out files whole, footers included, as they are
    /// in the tar. `metadata_json` is the archive's `metadata.json`.
    pub fn build(raw: &dyn Directory, layout: &[(String, u64, u64)], metadata_json: &[u8]) -> io::Result<Self> {
        let rec = RecordingDirectory::new(raw.box_clone());
        warm(&rec).map_err(|e| io::Error::other(format!("opening the index to record its hotcache: {e}")))?;
        let ranges = rec.ranges();
        let mut files = Vec::with_capacity(layout.len());
        for (name, start, len) in layout {
            let mut slices = Vec::new();
            if name == "metadata.json" {
                slices.push((0, metadata_json.to_vec()));
            } else if let Some(file) = name.strip_prefix("index/") {
                let path = Path::new(file);
                let wanted: Vec<Range<usize>> = if (*len as usize) <= SMALL_FILE {
                    std::iter::once(0..*len as usize).collect()
                } else {
                    ranges.get(path).map(|r| r.iter().filter(|r| r.len() <= MAX_SLICE).cloned().collect()).unwrap_or_default()
                };
                if !wanted.is_empty() {
                    let handle = raw.get_file_handle(path).map_err(io::Error::other)?;
                    for r in wanted {
                        let end = r.end.min(handle.len());
                        if r.start < end {
                            slices.push((r.start as u64, handle.read_bytes(r.start..end)?.as_slice().to_vec()));
                        }
                    }
                }
            }
            files.push(HotFile { name: name.clone(), start: *start, len: *len, slices });
        }
        Ok(Hotcache { files })
    }
}

/// A file this small goes into the hotcache whole.
const SMALL_FILE: usize = 16 * 1024;

/// Open the index as an archive is opened for a search, and each field's term
/// dictionary, through `dir`.
fn warm(dir: &RecordingDirectory) -> tantivy::Result<()> {
    let index = tantivy::Index::open(dir.clone())?;
    crate::text_analysis::register_analyzer(&index);
    let reader: tantivy::IndexReader = index.reader_builder().reload_policy(tantivy::ReloadPolicy::Manual).try_into()?;
    let searcher = reader.searcher();
    for segment in searcher.segment_readers() {
        // Chronik's own files of the segment (pattern lists, column bounds):
        // opening one reads its footer, a wait per file per query otherwise.
        for extension in crate::segment_files::EXTENSIONS {
            let name = crate::segment_files::file_name(segment.segment_id(), extension);
            let _ = index.directory().open_read(Path::new(&name));
        }
        // A pattern list's header and directory, which every pattern query
        // on it reads first.
        if let Some(file) = crate::segment_files::open(index.directory(), segment.segment_id(), crate::pattern_terms::EXTENSION) {
            let _ = crate::pattern_terms::PatternList::open(file);
        }
        // The bounds file's head and column directory, which every search
        // that reads a column's bounds reads first.
        if let Some(file) = crate::segment_files::open(index.directory(), segment.segment_id(), crate::column_bounds::EXTENSION) {
            let _ = crate::column_bounds::ColumnBounds::open(file);
        }
        for (field, entry) in index.schema().fields() {
            if entry.is_indexed() {
                segment.inverted_index(field)?;
            }
        }
    }
    Ok(())
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.data.get(self.at..end)?;
        self.at = end;
        Some(s)
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
}

// ---------------------------------------------------------------------------
// Writing an archive with its layout
// ---------------------------------------------------------------------------

/// A writer that counts what passed through it, so each tar entry's data
/// offset is known.
pub struct Counting<W> {
    inner: W,
    written: u64,
}

impl<W: io::Write> io::Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A tar archive that records where each file's data lands, and ends with the
/// hotcache.
pub struct ArchiveTar<W: io::Write> {
    tar: tar::Builder<Counting<W>>,
    layout: Vec<(String, u64, u64)>,
    mtime: u64,
}

impl<W: io::Write> ArchiveTar<W> {
    pub fn new(w: W) -> Self {
        let mtime = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self { tar: tar::Builder::new(Counting { inner: w, written: 0 }), layout: Vec::new(), mtime }
    }

    fn header(&self, size: u64, kind: tar::EntryType, mode: u32) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        h.set_size(size);
        h.set_entry_type(kind);
        h.set_mode(mode);
        h.set_mtime(self.mtime);
        h
    }

    pub fn dir(&mut self, name: &str) -> io::Result<()> {
        let mut h = self.header(0, tar::EntryType::Directory, 0o755);
        self.tar.append_data(&mut h, name, io::empty())
    }

    /// Append a file of `len` bytes read from `data`.
    pub fn file(&mut self, name: &str, len: u64, data: impl io::Read) -> io::Result<()> {
        let mut h = self.header(len, tar::EntryType::Regular, 0o644);
        self.tar.append_data(&mut h, name, data)?;
        // The data ends padded to a 512-byte block, after its header(s).
        let end = self.tar.get_ref().written;
        self.layout.push((name.to_string(), end - len.div_ceil(512) * 512, len));
        Ok(())
    }

    /// Where every file appended so far sits: `(name, data offset, length)`.
    pub fn layout(&self) -> &[(String, u64, u64)] {
        &self.layout
    }

    /// Append the hotcache and the tar's end; the writer back.
    pub fn finish(mut self, hotcache: Option<&Hotcache>) -> io::Result<W> {
        if let Some(h) = hotcache {
            let bytes = h.encode();
            let mut header = self.header(bytes.len() as u64, tar::EntryType::Regular, 0o644);
            self.tar.append_data(&mut header, HOTCACHE_ENTRY, bytes.as_slice())?;
        }
        Ok(self.tar.into_inner()?.inner)
    }
}

// ---------------------------------------------------------------------------
// Reading an archive by range
// ---------------------------------------------------------------------------

/// Reads fetch whole blocks of this size, kept in the [`RangeCache`].
const BLOCK: u64 = 64 * 1024;
/// A run of missing blocks is fetched in requests of at most this many bytes,
/// at once.
const PART: u64 = 8 * 1024 * 1024;
/// First guess at the tail holding the hotcache.
const TAIL_GUESS: u64 = 256 * 1024;

static REMOTE_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static REMOTE_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Ranged reads made from remote archives since boot, and their bytes.
pub fn remote_read_stats() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (REMOTE_READS.load(Relaxed), REMOTE_BYTES.load(Relaxed))
}

/// The kinds of archive files remote bytes are counted against: Tantivy's
/// segment files by extension, then ours, then `other` (headers, padding,
/// anything else).
pub const READ_KINDS: [&str; 10] = ["idx", "pos", "term", "store", "fast", "fieldnorm", "patterns", "bounds", "json", "other"];

static REMOTE_BYTES_BY_KIND: [std::sync::atomic::AtomicU64; READ_KINDS.len()] =
    [const { std::sync::atomic::AtomicU64::new(0) }; READ_KINDS.len()];

fn kind_of(name: &str) -> usize {
    let ext = name.rsplit('.').next().unwrap_or("");
    READ_KINDS[..READ_KINDS.len() - 1].iter().position(|k| *k == ext).unwrap_or(READ_KINDS.len() - 1)
}

/// Bytes of ranged reads since boot, by the kind of file they fell in.
pub fn remote_read_bytes_by_kind() -> Vec<(&'static str, u64)> {
    READ_KINDS.iter().zip(&REMOTE_BYTES_BY_KIND).map(|(k, n)| (*k, n.load(std::sync::atomic::Ordering::Relaxed))).collect()
}

fn count_read(bytes: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    REMOTE_READS.fetch_add(1, Relaxed);
    REMOTE_BYTES.fetch_add(bytes as u64, Relaxed);
}

/// The runtime ranged reads run on. Tantivy reads synchronously, from
/// whatever thread searches; the read is handed to this runtime and the
/// searching thread waits for it, so it never blocks the runtime it was
/// called from (a current-thread runtime would deadlock waiting on itself).
fn io_runtime() -> &'static tokio::runtime::Runtime {
    static IO: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    IO.get_or_init(|| {
        let threads = std::env::var("CHRONIK_SEARCH_REMOTE_IO_THREADS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|n: &usize| *n > 0)
            .unwrap_or(4);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .thread_name("chronik-range-io")
            .enable_all()
            .build()
            .expect("range-read runtime")
    })
}

/// Run `f` on the range-read runtime and wait for it here.
fn wait<F>(f: F) -> io::Result<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let task = io_runtime().spawn(f);
    let join = || futures::executor::block_on(task);
    let out = match tokio::runtime::Handle::try_current() {
        // On a worker of a multi-threaded runtime: let it hand its other
        // tasks to another worker while this one waits.
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(join),
        _ => join(),
    };
    out.map_err(|e| io::Error::other(format!("range read task: {e}")))
}

thread_local! {
    static WAITED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Synchronous reads of remote archives that fetched (waited for a GET) on
/// this thread: what warm-ups exist to avoid.
pub fn reads_waited_on_this_thread() -> u64 {
    WAITED.with(|n| n.get())
}

/// Wait here for `f`, async reads of remote archives (warm-ups run from
/// synchronous search code). Not from inside another executor: a synchronous
/// read in `f` would nest one.
pub fn block_on_reads<F: std::future::Future>(f: F) -> F::Output {
    let run = || futures::executor::block_on(f);
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(run),
        _ => run(),
    }
}

/// Blocks of remote archives read recently, within a byte budget
/// (`CHRONIK_SEARCH_REMOTE_CACHE_BYTES`, default 1GB; 0 keeps none). Least
/// recently used go first, except blocks a warm-up has pinned for the query
/// it warmed ([`RangeCache::reserve`]).
pub struct RangeCache {
    budget: u64,
    state: Mutex<CacheState>,
    /// Blocks an async read is fetching, so another wanting one waits for
    /// that fetch instead of making its own: a page of hits read at once
    /// often has several documents in one block. The sender, held by the
    /// fetching read ([`Claim`]), closes when its fetch ends either way.
    pending: Mutex<HashMap<(u64, u64), tokio::sync::watch::Receiver<()>>>,
    /// Blocks warm-ups may hold pinned at once, three quarters of the budget.
    pin_permits: Arc<tokio::sync::Semaphore>,
    pin_limit: usize,
}

#[derive(Default)]
struct CacheState {
    blocks: HashMap<(u64, u64), (bytes::Bytes, u64)>,
    bytes: u64,
    clock: u64,
    /// Pinned blocks and how many [`Pins`] hold each; eviction skips them.
    /// A block may be pinned before it is fetched.
    pinned: HashMap<(u64, u64), u32>,
}

impl RangeCache {
    pub fn new(budget: u64) -> Self {
        let pin_limit = (budget / BLOCK / 4 * 3) as usize;
        Self {
            budget,
            state: Mutex::default(),
            pending: Mutex::default(),
            pin_permits: Arc::new(tokio::sync::Semaphore::new(pin_limit)),
            pin_limit,
        }
    }

    /// Room to pin what a warm-up of `bytes` in `ranges` reads, waiting while
    /// other warmed queries hold it: run the warm-up under [`Pins::scope`] and
    /// keep the pins until the query it warmed is done. Warm-ups of archives
    /// searched at once evicted each other's blocks before their queries read
    /// them (16 archives of 62M records, a date histogram: 9,252 GETs and a
    /// timeout instead of 268 GETs and 1.3 s). `None`, warming unpinned, when
    /// it is larger than the pin budget.
    pub async fn reserve(&self, bytes: u64, ranges: usize) -> Option<Arc<Pins>> {
        // A range not starting on a block boundary covers one more.
        let blocks = usize::try_from(bytes.div_ceil(BLOCK)).ok()?.checked_add(ranges)?;
        if blocks == 0 || blocks > self.pin_limit {
            return None;
        }
        let permit = self.pin_permits.clone().acquire_many_owned(u32::try_from(blocks).ok()?).await.ok()?;
        Some(Arc::new(Pins { keys: Mutex::default(), _permit: permit }))
    }

    fn pin(&self, keys: impl Iterator<Item = (u64, u64)>) {
        let mut s = self.state.lock().unwrap();
        for key in keys {
            *s.pinned.entry(key).or_insert(0) += 1;
        }
    }

    fn unpin(&self, keys: &[(u64, u64)]) {
        let mut s = self.state.lock().unwrap();
        for key in keys {
            if let std::collections::hash_map::Entry::Occupied(mut e) = s.pinned.entry(*key) {
                *e.get_mut() -= 1;
                if *e.get() == 0 {
                    e.remove();
                }
            }
        }
    }

    /// The node's cache, sized from `CHRONIK_SEARCH_REMOTE_CACHE_BYTES`.
    pub fn shared() -> Arc<Self> {
        static SHARED: std::sync::OnceLock<Arc<RangeCache>> = std::sync::OnceLock::new();
        SHARED
            .get_or_init(|| {
                let budget = std::env::var("CHRONIK_SEARCH_REMOTE_CACHE_BYTES")
                    .ok()
                    .and_then(|v| chronik_common::env::parse_bytes(&v))
                    .unwrap_or(1 << 30);
                Arc::new(RangeCache::new(budget))
            })
            .clone()
    }

    fn get(&self, key: (u64, u64)) -> Option<bytes::Bytes> {
        let mut s = self.state.lock().unwrap();
        s.clock += 1;
        let now = s.clock;
        s.blocks.get_mut(&key).map(|(b, used)| {
            *used = now;
            b.clone()
        })
    }

    fn put(&self, key: (u64, u64), block: bytes::Bytes) {
        if self.budget == 0 || block.len() as u64 > self.budget {
            return;
        }
        let mut s = self.state.lock().unwrap();
        s.clock += 1;
        let now = s.clock;
        let len = block.len() as u64;
        if let Some((old, _)) = s.blocks.insert(key, (block, now)) {
            s.bytes -= old.len() as u64;
        }
        s.bytes += len;
        if s.bytes > self.budget {
            // Down to 90% at once, so eviction is not a scan per insert.
            let mut by_age: Vec<((u64, u64), u64)> = s.blocks.iter().map(|(k, (_, used))| (*k, *used)).collect();
            by_age.sort_by_key(|(_, used)| *used);
            let target = self.budget / 10 * 9;
            for (k, _) in by_age {
                if s.bytes <= target {
                    break;
                }
                if s.pinned.contains_key(&k) {
                    continue;
                }
                if let Some((b, _)) = s.blocks.remove(&k) {
                    s.bytes -= b.len() as u64;
                }
            }
        }
    }

    /// Of the blocks `keys`, claim those no read is fetching (returned, with
    /// the claim releasing them) and return the fetches to wait for of the
    /// others. A claimed block is cached by its fetch; a waited one is read
    /// from the cache once its fetch ends (and fetched again if it is absent,
    /// its fetch having failed or the cache evicted it).
    fn claim(self: &Arc<Self>, keys: &[(u64, u64)]) -> (Claim, Vec<tokio::sync::watch::Receiver<()>>) {
        let (tx, rx) = tokio::sync::watch::channel(());
        let mut pending = self.pending.lock().unwrap();
        let mut claimed = Vec::new();
        let mut waits: Vec<tokio::sync::watch::Receiver<()>> = Vec::new();
        for key in keys {
            match pending.get(key) {
                Some(other) => {
                    if !waits.iter().any(|w| w.same_channel(other)) {
                        waits.push(other.clone());
                    }
                }
                None => {
                    pending.insert(*key, rx.clone());
                    claimed.push(*key);
                }
            }
        }
        (Claim { cache: self.clone(), keys: claimed, _done: tx }, waits)
    }

    /// (blocks held, bytes held)
    pub fn stats(&self) -> (usize, u64) {
        let s = self.state.lock().unwrap();
        (s.blocks.len(), s.bytes)
    }
}

/// Blocks one async read is fetching ([`RangeCache::claim`]). Dropped when
/// its fetch ends, filled or failed: the blocks are released and the reads
/// waiting on them wake (their receivers see the sender close).
struct Claim {
    cache: Arc<RangeCache>,
    keys: Vec<(u64, u64)>,
    _done: tokio::sync::watch::Sender<()>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut pending = self.cache.pending.lock().unwrap();
        for key in &self.keys {
            pending.remove(key);
        }
    }
}

tokio::task_local! {
    static PINS: Arc<Pins>;
}

/// Blocks a warm-up read, pinned in their caches until dropped, with the room
/// reserved for them ([`RangeCache::reserve`]).
pub struct Pins {
    keys: Mutex<Vec<(Arc<RangeCache>, Vec<(u64, u64)>)>>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Pins {
    /// Run `fut`, pinning every block an async read of a remote archive
    /// (`FileHandle::read_bytes_async`) covers in it, cached or fetched.
    pub async fn scope<F: std::future::Future>(pins: Option<Arc<Pins>>, fut: F) -> F::Output {
        match pins {
            Some(pins) => PINS.scope(pins, fut).await,
            None => fut.await,
        }
    }

    /// Pin `keys` in `cache` for the scope's [`Pins`], if any.
    fn add(cache: &Arc<RangeCache>, keys: Vec<(u64, u64)>) {
        let _ = PINS.try_with(|pins| {
            cache.pin(keys.iter().copied());
            let mut held = pins.keys.lock().unwrap();
            match held.iter_mut().find(|(c, _)| Arc::ptr_eq(c, cache)) {
                Some((_, k)) => k.extend(keys),
                None => held.push((cache.clone(), keys)),
            }
        });
    }
}

impl Drop for Pins {
    fn drop(&mut self) {
        for (cache, keys) in self.keys.get_mut().unwrap().drain(..) {
            cache.unpin(&keys);
        }
    }
}

/// An archive on a remote store, read by range.
pub struct RemoteArchive {
    store: Arc<dyn crate::object_store::ObjectStore>,
    key: String,
    size: u64,
    id: u64,
    cache: Arc<RangeCache>,
    /// Ranged GETs made for this archive.
    requests: std::sync::atomic::AtomicU64,
    /// Its files as (start, end, kind in [`READ_KINDS`]), by start: what fetched
    /// bytes are counted against.
    layout: std::sync::OnceLock<Vec<(u64, u64, usize)>>,
}

impl std::fmt::Debug for RemoteArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteArchive").field("key", &self.key).field("size", &self.size).finish()
    }
}

/// A read of an archive range: the blocks it covers, those the cache held,
/// and the runs of missing ones to fetch.
struct Plan {
    start: u64,
    end: u64,
    first: u64,
    blocks: Vec<Option<bytes::Bytes>>,
    /// (first block, block count), each at most [`PART`].
    requests: Vec<(u64, u64)>,
}

type Fetched = Vec<Result<(u64, bytes::Bytes), crate::object_store::ObjectStoreError>>;

impl RemoteArchive {
    /// The bytes `range` of the archive, waiting here for whatever is not cached.
    fn read(&self, range: Range<u64>) -> io::Result<bytes::Bytes> {
        let mut plan = self.plan(range);
        if !plan.requests.is_empty() {
            WAITED.with(|n| n.set(n.get() + 1));
            let fetched = wait(self.fetch(std::mem::take(&mut plan.requests)))?;
            self.fill(&mut plan, fetched)?;
        }
        self.assemble(plan)
    }

    /// The bytes `range` of the archive, fetching what is not cached without
    /// blocking a thread: warm-ups read the ranges a query will need this
    /// way, all at once, before the query reads them synchronously.
    ///
    /// A block another async read is fetching is not fetched twice: this one
    /// waits for that fetch and takes the block from the cache.
    async fn read_async(&self, range: Range<u64>) -> io::Result<bytes::Bytes> {
        // Pinned before the cache is looked at, so a block found cached is
        // not evicted before the query reads it.
        let end = range.end.min(self.size);
        if range.start < end {
            Pins::add(&self.cache, (range.start / BLOCK..=(end - 1) / BLOCK).map(|b| (self.id, b)).collect());
        }
        let mut plan = self.plan(range);
        if plan.requests.is_empty() {
            return self.assemble(plan);
        }
        let missing: Vec<(u64, u64)> =
            (0..plan.blocks.len()).filter(|i| plan.blocks[*i].is_none()).map(|i| (self.id, plan.first + i as u64)).collect();
        let (claim, waits) = self.cache.claim(&missing);
        let claimed: std::collections::HashSet<u64> = claim.keys.iter().map(|(_, b)| *b).collect();
        let requests = runs(plan.first, &plan.blocks, |b| claimed.contains(&b));
        if !requests.is_empty() {
            self.fetch_into(&mut plan, requests).await?;
        }
        drop(claim);
        for mut other in waits {
            let _ = other.changed().await; // its sender closes when that fetch ends
        }
        for (i, block) in plan.blocks.iter_mut().enumerate() {
            if block.is_none() {
                *block = self.cache.get((self.id, plan.first + i as u64));
            }
        }
        // Absent still: that fetch failed, or the cache dropped the block.
        let rest = runs(plan.first, &plan.blocks, |_| true);
        if !rest.is_empty() {
            self.fetch_into(&mut plan, rest).await?;
        }
        self.assemble(plan)
    }

    /// Fetch `requests` on the range-read runtime, without blocking a thread.
    async fn fetch_into(&self, plan: &mut Plan, requests: Vec<(u64, u64)>) -> io::Result<()> {
        let fetched = io_runtime()
            .spawn(self.fetch(requests))
            .await
            .map_err(|e| io::Error::other(format!("range read task: {e}")))?;
        self.fill(plan, fetched)
    }

    fn plan(&self, range: Range<u64>) -> Plan {
        let end = range.end.min(self.size);
        if range.start >= end {
            return Plan { start: range.start, end: range.start, first: 0, blocks: Vec::new(), requests: Vec::new() };
        }
        let first = range.start / BLOCK;
        let last = (end - 1) / BLOCK;
        let blocks: Vec<Option<bytes::Bytes>> = (first..=last).map(|b| self.cache.get((self.id, b))).collect();
        let requests = runs(first, &blocks, |_| true);
        Plan { start: range.start, end, first, blocks, requests }
    }

    /// Fetch the runs of blocks `requests` names, at once.
    fn fetch(&self, requests: Vec<(u64, u64)>) -> impl std::future::Future<Output = Fetched> + Send + 'static {
        self.requests.fetch_add(requests.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let (store, key, size) = (self.store.clone(), self.key.clone(), self.size);
        async move {
            let reads = requests.into_iter().map(|(b, n)| {
                let (store, key) = (store.clone(), key.clone());
                async move {
                    let offset = b * BLOCK;
                    let len = (n * BLOCK).min(size - offset);
                    let bytes = store.get_range(&key, offset, len).await?;
                    Ok((b, bytes))
                }
            });
            futures::future::join_all(reads).await
        }
    }

    /// Cache the fetched blocks and put them in the plan.
    fn fill(&self, plan: &mut Plan, fetched: Fetched) -> io::Result<()> {
        for result in fetched {
            let (b, bytes) = result.map_err(|e| io::Error::other(format!("reading {}: {e}", self.key)))?;
            count_read(bytes.len());
            self.attribute(b * BLOCK, bytes.len() as u64);
            let mut at = 0usize;
            let mut block = b;
            while at < bytes.len() {
                let piece = bytes.slice(at..(at + BLOCK as usize).min(bytes.len()));
                at += piece.len();
                self.cache.put((self.id, block), piece.clone());
                plan.blocks[(block - plan.first) as usize] = Some(piece);
                block += 1;
            }
        }
        Ok(())
    }

    /// Count the fetched archive bytes `start..start + len` against the kinds
    /// of the files they lie in (tar headers and padding go to `other`).
    fn attribute(&self, start: u64, len: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let end = start + len;
        let mut counted = 0;
        if let Some(layout) = self.layout.get() {
            let first = layout.partition_point(|(_, e, _)| *e <= start);
            for (s, e, kind) in layout[first..].iter().take_while(|(s, _, _)| *s < end) {
                let n = (*e).min(end) - (*s).max(start);
                REMOTE_BYTES_BY_KIND[*kind].fetch_add(n, Relaxed);
                counted += n;
            }
        }
        REMOTE_BYTES_BY_KIND[READ_KINDS.len() - 1].fetch_add(len - counted, Relaxed);
    }

    fn assemble(&self, mut plan: Plan) -> io::Result<bytes::Bytes> {
        if plan.start >= plan.end {
            return Ok(bytes::Bytes::new());
        }
        let offset_in_first = (plan.start - plan.first * BLOCK) as usize;
        let want = (plan.end - plan.start) as usize;
        if plan.blocks.len() == 1 {
            let b = plan.blocks.pop().flatten().ok_or_else(|| short(&self.key))?;
            return b.get(offset_in_first..offset_in_first + want).map(|_| b.slice(offset_in_first..offset_in_first + want)).ok_or_else(|| short(&self.key));
        }
        let mut out = Vec::with_capacity(want);
        for (n, b) in plan.blocks.into_iter().enumerate() {
            let b = b.ok_or_else(|| short(&self.key))?;
            let from = if n == 0 { offset_in_first } else { 0 };
            let take = (b.len() - from.min(b.len())).min(want - out.len());
            out.extend_from_slice(b.get(from..from + take).ok_or_else(|| short(&self.key))?);
        }
        if out.len() != want {
            return Err(short(&self.key));
        }
        Ok(bytes::Bytes::from(out))
    }
}

/// Runs of the missing blocks of `blocks` (the first being block `first`)
/// that `include` accepts, as (first block, count), each at most [`PART`].
fn runs(first: u64, blocks: &[Option<bytes::Bytes>], include: impl Fn(u64) -> bool) -> Vec<(u64, u64)> {
    let wanted = |i: usize| blocks[i].is_none() && include(first + i as u64);
    let mut requests = Vec::new();
    let mut i = 0;
    while i < blocks.len() {
        if !wanted(i) {
            i += 1;
            continue;
        }
        let start = i;
        while i < blocks.len() && wanted(i) && ((i - start + 1) as u64) * BLOCK <= PART {
            i += 1;
        }
        requests.push((first + start as u64, (i - start) as u64));
    }
    requests
}

fn short(key: &str) -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, format!("{key}: ranged read came back short"))
}

/// A file inside a remote archive: hotcache slices answered from memory,
/// everything else read by range.
pub struct RemoteFile {
    archive: Arc<RemoteArchive>,
    start: u64,
    len: usize,
    hot: Vec<(usize, OwnedBytes)>,
}

impl std::fmt::Debug for RemoteFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteFile").field("archive", &self.archive.key).field("start", &self.start).field("len", &self.len).finish()
    }
}

impl HasLen for RemoteFile {
    fn len(&self) -> usize {
        self.len
    }
}

impl RemoteFile {
    /// `Ok(Some)` when the range is empty or a hot slice holds it.
    fn held_in_memory(&self, range: &Range<usize>) -> io::Result<Option<OwnedBytes>> {
        if range.start >= range.end {
            return Ok(Some(OwnedBytes::empty()));
        }
        if range.end > self.len {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("read {range:?} past a {}-byte file", self.len)));
        }
        // The last hot slice starting at or before the range.
        let i = self.hot.partition_point(|(offset, _)| *offset <= range.start);
        if i > 0 {
            let (offset, bytes) = &self.hot[i - 1];
            if range.end <= offset + bytes.len() {
                return Ok(Some(bytes.slice(range.start - offset..range.end - offset)));
            }
        }
        Ok(None)
    }

    fn in_archive(&self, range: &Range<usize>) -> Range<u64> {
        self.start + range.start as u64..self.start + range.end as u64
    }

    fn checked(&self, range: &Range<usize>, bytes: bytes::Bytes) -> io::Result<OwnedBytes> {
        if bytes.len() != range.len() {
            return Err(short(&self.archive.key));
        }
        Ok(crate::tar_directory::owned(bytes))
    }
}

#[async_trait::async_trait]
impl FileHandle for RemoteFile {
    fn read_bytes(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        if let Some(bytes) = self.held_in_memory(&range)? {
            return Ok(bytes);
        }
        let bytes = self.archive.read(self.in_archive(&range))?;
        self.checked(&range, bytes)
    }

    async fn read_bytes_async(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        if let Some(bytes) = self.held_in_memory(&range)? {
            return Ok(bytes);
        }
        let bytes = self.archive.read_async(self.in_archive(&range)).await?;
        self.checked(&range, bytes)
    }

    /// Columns of a remote archive fetch the rows read, not the whole column
    /// (Tantivy fork: a ranked search read every segment's timestamp and
    /// offset columns whole).
    fn reads_by_range(&self) -> bool {
        true
    }
}

/// Open the archive at `key` for ranged reads: its files by tar name, or
/// `None` when it has no hotcache. One read of its tail, two when the
/// hotcache is larger than [`TAIL_GUESS`].
pub async fn open(
    store: Arc<dyn crate::object_store::ObjectStore>,
    key: &str,
    cache: Arc<RangeCache>,
) -> io::Result<Option<HashMap<String, Arc<dyn FileHandle>>>> {
    let err = |e: crate::object_store::ObjectStoreError| io::Error::other(format!("{key}: {e}"));
    let mut want = TAIL_GUESS;
    let mut size;
    let hotcache = loop {
        let (tail, total) = store.get_suffix(key, want).await.map_err(err)?;
        size = total;
        count_read(tail.len());
        match Hotcache::locate(&tail)? {
            Located::Found(h) => break h,
            Located::Absent => return Ok(None),
            Located::NeedTail(n) if n > want && n <= size => want = n,
            Located::NeedTail(_) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{key}: hotcache length out of range")))
            }
        }
    };
    let id = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (key, size).hash(&mut h);
        h.finish()
    };
    let archive = Arc::new(RemoteArchive { store, key: key.to_string(), size, id, cache, requests: Default::default(), layout: Default::default() });
    let mut files: HashMap<String, Arc<dyn FileHandle>> = HashMap::new();
    let mut layout = Vec::new();
    for f in hotcache.files {
        if f.start + f.len > size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{key}: {} lies past the archive", f.name)));
        }
        let hot = f.slices.into_iter().map(|(offset, bytes)| (offset as usize, OwnedBytes::new(bytes))).collect();
        layout.push((f.start, f.start + f.len, kind_of(&f.name)));
        files.insert(f.name, Arc::new(RemoteFile { archive: archive.clone(), start: f.start, len: f.len as usize, hot }));
    }
    layout.sort_unstable();
    let _ = archive.layout.set(layout);
    Ok(Some(files))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::canonical_record::{CanonicalRecord, CanonicalRecordEntry, CompressionType, TimestampType};
    use crate::object_store::{ObjectStore, ObjectStoreConfig, ObjectStoreFactory, StorageBackend};
    use crate::tantivy_segment::{TantivySegmentReader, TantivySegmentWriter};

    /// Held by every test reading remotely: some assert on the node-wide read
    /// counters, which the others would add to.
    static TOTAL_READS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn local_store(dir: &Path) -> Arc<dyn ObjectStore> {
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

    /// `n` records of JSON values, enough for files that span many blocks.
    fn batch(n: i64) -> CanonicalRecord {
        let records = (0..n)
            .map(|i| CanonicalRecordEntry {
                offset: i,
                timestamp: 1_700_000_000_000 + i * 1000,
                key: None,
                value: Some(
                    format!(r#"{{"service":"svc-{}","level":"{}","body":"request {i} took {} ms on host-{}"}}"#, i % 7, ["INFO", "WARN", "ERROR"][i as usize % 3], i * 37 % 1000, i % 13)
                        .into_bytes(),
                ),
                headers: vec![],
                attributes: 0,
            })
            .collect();
        CanonicalRecord {
            base_offset: 0,
            partition_leader_epoch: 0,
            producer_id: -1,
            producer_epoch: -1,
            base_sequence: -1,
            is_transactional: false,
            is_control: false,
            compression: CompressionType::None,
            timestamp_type: TimestampType::CreateTime,
            base_timestamp: 1_700_000_000_000,
            max_timestamp: 1_700_000_000_000 + n * 1000,
            records,
            compressed_records_wire_bytes: None,
            original_v1_wire_format: None,
            original_v2_wire_format: None,
        }
    }

    /// Every file of the archive at `path`, read through a remote open of
    /// `key`, is byte for byte what the tar holds: whole, and in slices that
    /// cross block boundaries, with and without a cache.
    async fn assert_ranged_reads_match(store: Arc<dyn ObjectStore>, key: &str, path: &Path) {
        let mapped = crate::tar_directory::map_file(path).unwrap();
        let tar = crate::tar_directory::TarDirectory::open(mapped, "index").unwrap();
        for budget in [0, 1 << 20, 1 << 30] {
            let files = open(store.clone(), key, Arc::new(RangeCache::new(budget))).await.unwrap().expect("a hotcache");
            assert!(files.contains_key("metadata.json"));
            let mut checked = 0;
            for (name, remote) in &files {
                let Some(file) = name.strip_prefix("index/") else { continue };
                let local = tar.get_file_handle(Path::new(file)).unwrap();
                assert_eq!(remote.len(), local.len(), "{name}");
                let len = local.len();
                let mut ranges = vec![0..len, 0..len.min(1), len.saturating_sub(17)..len];
                for (a, b) in [(1000, 70_000), (65_530, 65_542), (100_000, 300_000), (3, 3)] {
                    if b <= len {
                        ranges.push(a..b);
                    }
                }
                for r in ranges {
                    let (remote, local) = (remote.read_bytes(r.clone()), local.read_bytes(r.clone()));
                    assert_eq!(remote.unwrap().as_slice(), local.unwrap().as_slice(), "{name} {r:?} (cache {budget})");
                }
                checked += 1;
            }
            assert!(checked >= 8, "{checked} index files");
        }
    }

    /// An archive built in memory (the indexer's usual path) and one built on
    /// disk (`write_archive`, merges and large builds) both carry a hotcache,
    /// read by range exactly as the tar holds them, and search the same.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn archives_are_read_by_range_exactly_as_the_tar_holds_them() {
        let _alone = TOTAL_READS.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(&dir.path().join("store")).await;

        let mut w = TantivySegmentWriter::new("t".into(), 0, 0).unwrap();
        w.write_batch(&batch(3000)).unwrap();
        let (ram_tar, _) = w.commit_and_serialize(&dir.path().join("out")).unwrap();

        // The same index packed from a directory on disk.
        let unpacked = dir.path().join("unpacked");
        tar::Archive::new(std::fs::File::open(&ram_tar).unwrap()).unpack(&unpacked).unwrap();
        let disk_tar = dir.path().join("disk.tar");
        TantivySegmentWriter::write_archive(&disk_tar, &unpacked.join("index"), &unpacked.join("metadata.json")).unwrap();

        for (key, path) in [("a/ram.tar", &ram_tar), ("a/disk.tar", &disk_tar)] {
            store.put(key, bytes::Bytes::from(std::fs::read(path).unwrap())).await.unwrap();
            assert_ranged_reads_match(store.clone(), key, path).await;

            // A cache that keeps every block, so each is fetched once: with
            // none, a read waiting on another's fetch of the same block fetches
            // it again, and how often depends on timing (a loaded CI runner
            // read 589,824 bytes of a 409,088-byte archive).
            let files = open(store.clone(), key, Arc::new(RangeCache::new(64 << 20))).await.unwrap().unwrap();
            let (reads_before, bytes_before) = remote_read_stats();
            let (remote, local) = tokio::task::spawn_blocking({
                let path = path.to_path_buf();
                move || {
                    let remote = TantivySegmentReader::open_remote(&files).unwrap();
                    let local = TantivySegmentReader::open_tar_file(&path).unwrap();
                    let q = |r: &TantivySegmentReader| {
                        r.query_by_offset_range(1200, 1250).unwrap().into_iter().map(|e| (e.offset, e.value)).collect::<Vec<_>>()
                    };
                    assert_eq!(remote.searcher().num_docs(), 3000);
                    (q(&remote), q(&local))
                }
            })
            .await
            .unwrap();
            assert_eq!(remote.len(), 50, "offsets 1200..1250");
            assert_eq!(remote, local, "{key}");
            // Opening and that query read a small part of the archive.
            let read = remote_read_stats().1 - bytes_before;
            let size = std::fs::metadata(path).unwrap().len();
            assert!(remote_read_stats().0 > reads_before, "some ranged reads");
            assert!(read < size, "{read} bytes read of a {size}-byte archive");
        }
    }

    /// Looking a term up reads a block of the term dictionary, not the
    /// field's whole dictionary. With the FST dictionary (up to this version)
    /// a field's part of the `.term` file was read whole on first use: 34 MB
    /// per 1B-record archive for the JSON field, fetched from S3 before the
    /// first posting. Here the JSON field is a sixth of the file (FST: 73 KB of
    /// 451 KB read); sstable reads under 1%.
    #[test]
    fn a_term_lookup_reads_a_small_part_of_the_term_dictionary() {
        let _alone = TOTAL_READS.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let mut w = TantivySegmentWriter::new("t".into(), 0, 0).unwrap();
        w.write_batch(&batch(30_000)).unwrap();
        let (tar_path, _) = w.commit_and_serialize(&dir.path().join("out")).unwrap();

        let open_tar =
            || crate::tar_directory::TarDirectory::open(crate::tar_directory::map_file(&tar_path).unwrap(), "index").unwrap();
        let rec = RecordingDirectory::new(Box::new(open_tar()));
        let index = tantivy::Index::open(rec.clone()).unwrap();
        let reader: tantivy::IndexReader =
            index.reader_builder().reload_policy(tantivy::ReloadPolicy::Manual).try_into().unwrap();
        let searcher = reader.searcher();
        let json = index.schema().get_field(crate::json_index::JSON_FIELD).unwrap();
        let seg = &searcher.segment_readers()[0];
        let term_bytes_read = || -> usize {
            rec.ranges()
                .into_iter()
                .filter(|(p, _)| p.extension().is_some_and(|e| e == "term"))
                .flat_map(|(_, rs)| rs.into_iter().map(|r| r.len()))
                .sum()
        };
        let before = term_bytes_read();

        let inv = seg.inverted_index(json).unwrap();
        let mut term = tantivy::Term::from_field_json_path(json, "body", false);
        term.append_type_and_str("request");
        assert!(inv.get_term_info(&term).unwrap().is_some(), "'request' is indexed");

        let read = term_bytes_read() - before;
        let dict = open_tar()
            .get_file_handle(Path::new(&format!("{}.term", seg.segment_id().uuid_string())))
            .unwrap()
            .len();
        eprintln!("{} terms; read {read} of a {dict}-byte term dictionary", inv.terms().num_terms());
        assert!(inv.terms().num_terms() > 10_000, "enough terms for a dictionary of many blocks");
        assert!(read * 20 < dict, "read {read} bytes of a {dict}-byte term dictionary");
    }

    /// Reads of one block at once fetch it once: the documents of a page of
    /// hits, read together, are often neighbours in one block, and each read
    /// fetched it for itself. A read waiting on another's fetch still gets
    /// its bytes, and one whose block that fetch did not cache fetches it.
    /// Fetched bytes are counted against the kind of file they lie in.
    #[tokio::test]
    async fn fetched_bytes_are_counted_by_file_kind() {
        let _alone = TOTAL_READS.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(&dir.path().join("store")).await;
        let mut w = TantivySegmentWriter::new("t".into(), 0, 0).unwrap();
        w.write_batch(&batch(3000)).unwrap();
        let (tar, _) = w.commit_and_serialize(&dir.path().join("out")).unwrap();
        store.put("k.tar", bytes::Bytes::from(std::fs::read(&tar).unwrap())).await.unwrap();
        let files = open(store, "k.tar", Arc::new(RangeCache::new(1 << 30))).await.unwrap().expect("a hotcache");
        let (name, file) = files.iter().filter(|(n, _)| n.ends_with(".store")).max_by_key(|(_, f)| f.len()).unwrap();
        let store_kind = READ_KINDS.iter().position(|k| *k == "store").unwrap();
        let before = remote_read_bytes_by_kind()[store_kind].1;
        let len = file.len();
        let file = file.clone();
        tokio::task::spawn_blocking(move || file.read_bytes(0..len).unwrap()).await.unwrap();
        let counted = remote_read_bytes_by_kind()[store_kind].1 - before;
        // Whole blocks are fetched: at least the file, at most a block either side.
        assert!(counted >= len as u64 && counted <= len as u64 + 2 * BLOCK, "{name}: {counted} of {len}");
    }

    /// Opening a column of a remote archive and reading a few rows fetches a
    /// few blocks of it, not the whole column.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_column_read_by_range_fetches_the_rows_read() {
        let _alone = TOTAL_READS.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(&dir.path().join("store")).await;
        let n = 400_000i64;
        let mut b = batch(n);
        for (i, r) in b.records.iter_mut().enumerate() {
            // Seconds scattered over ~30 years: a column of ~30 bits a row.
            r.timestamp = 1_700_000_000_000 + ((i as u64).wrapping_mul(2_654_435_761) % 1_000_000_007) as i64 * 1000;
        }
        let mut w = TantivySegmentWriter::new("t".into(), 0, 0).unwrap();
        w.write_batch(&b).unwrap();
        let (tar, _) = w.commit_and_serialize(&dir.path().join("out")).unwrap();
        store.put("k.tar", bytes::Bytes::from(std::fs::read(&tar).unwrap())).await.unwrap();
        let files = open(store, "k.tar", Arc::new(RangeCache::new(1 << 30))).await.unwrap().expect("a hotcache");
        let fast = READ_KINDS.iter().position(|k| *k == "fast").unwrap();
        let (fetched, column) = tokio::task::spawn_blocking(move || {
            let reader = TantivySegmentReader::open_remote(&files).unwrap();
            let searcher = reader.searcher();
            let segment = searcher.segment_reader(0);
            let fast_fields = segment.fast_fields();
            let column_bytes = fast_fields.dynamic_column_handles("_ts").unwrap()[0].num_bytes().get_bytes();
            let before = remote_read_bytes_by_kind()[fast].1;
            let ts = fast_fields.date("_ts").unwrap();
            let rows = segment.max_doc();
            for row in [0, rows / 2, rows - 1] {
                assert!(ts.first(row).is_some());
            }
            (remote_read_bytes_by_kind()[fast].1 - before, column_bytes)
        })
        .await
        .unwrap();
        assert!(column > 10 * BLOCK, "a column of {column} bytes");
        assert!(fetched <= 5 * BLOCK, "fetched {fetched} of a {column}-byte column");
    }

    /// The head and column directory of a segment's bounds file are in the
    /// hotcache: opening the bounds of a remote archive fetches nothing, and
    /// only the column read fetches. Without them every search reading bounds
    /// waited for one more GET per archive before the one of its column.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opening_the_bounds_of_a_remote_archive_fetches_nothing() {
        let _alone = TOTAL_READS.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(&dir.path().join("store")).await;
        let mut w = TantivySegmentWriter::new("t".into(), 0, 0).unwrap();
        // One segment, so its bounds file is the one the test sizes.
        w.set_single_segment(true);
        w.write_batch(&batch(700_000)).unwrap();
        let (tar, _) = w.commit_and_serialize(&dir.path().join("out")).unwrap();
        store.put("k.tar", bytes::Bytes::from(std::fs::read(&tar).unwrap())).await.unwrap();
        let files = open(store, "k.tar", Arc::new(RangeCache::new(1 << 30))).await.unwrap().expect("a hotcache");
        let file = files.iter().find(|(n, _)| n.ends_with(".bounds")).map(|(_, f)| f.clone()).expect("a bounds file");
        assert!(file.len() > SMALL_FILE, "a bounds file of {} bytes is not in the hotcache whole", file.len());
        let (opened, read) = tokio::task::spawn_blocking(move || {
            let before = remote_read_stats().0;
            let bounds = crate::column_bounds::ColumnBounds::open(tantivy::directory::FileSlice::new(file)).expect("bounds open");
            let opened = remote_read_stats().0 - before;
            assert!(bounds.get("_offset", tantivy::columnar::ColumnType::I64).is_some());
            (opened, remote_read_stats().0 - before - opened)
        })
        .await
        .unwrap();
        assert_eq!(opened, 0, "opening the bounds fetched");
        assert!(read > 0, "the column's bounds are fetched");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn warmed_blocks_stay_cached_until_their_pins_drop() {
        let _alone = TOTAL_READS.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(&dir.path().join("store")).await;
        let bytes: Vec<u8> = (0..64 * BLOCK).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        store.put("a.tar", bytes::Bytes::from(bytes.clone())).await.unwrap();
        // 16 blocks, of which 12 may be pinned.
        let cache = Arc::new(RangeCache::new(16 * BLOCK));
        let archive = RemoteArchive {
            store: store.clone(),
            key: "a.tar".into(),
            size: bytes.len() as u64,
            id: 7,
            cache: cache.clone(),
            requests: Default::default(),
            layout: Default::default(),
        };
        let cached = |b: u64| cache.get((7, b)).is_some();

        assert!(cache.reserve(12 * BLOCK, 1).await.is_none(), "13 blocks are more than may be pinned");
        let pins = cache.reserve(4 * BLOCK, 1).await.expect("room for 5 blocks");
        let warmed = Pins::scope(Some(pins.clone()), archive.read_async(100..4 * BLOCK)).await.unwrap();
        assert_eq!(&warmed[..], &bytes[100..4 * BLOCK as usize]);

        // Other reads, three times the cache, unpinned.
        for b in (10..58).step_by(4) {
            archive.read_async(b * BLOCK..(b + 4) * BLOCK).await.unwrap();
        }
        assert!((0..4).all(cached), "a warmed block was evicted before its query read it");
        let requests = archive.requests.load(std::sync::atomic::Ordering::Relaxed);
        archive.read_async(100..4 * BLOCK).await.unwrap();
        assert_eq!(archive.requests.load(std::sync::atomic::Ordering::Relaxed), requests, "a warmed block was fetched again");

        // A warm-up waits for room while others hold it.
        let waiting = cache.reserve(8 * BLOCK, 1);
        tokio::pin!(waiting);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), &mut waiting).await.is_err(), "9 blocks with 5 pinned");
        drop(pins);
        assert!(waiting.await.is_some());

        // Unpinned, they are evicted like any other.
        for b in (10..58).step_by(4) {
            archive.read_async(b * BLOCK..(b + 4) * BLOCK).await.unwrap();
        }
        assert!(!(0..4).any(cached), "unpinned blocks stayed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_reads_of_a_block_fetch_it_once() {
        let _alone = TOTAL_READS.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(&dir.path().join("store")).await;
        let mut w = TantivySegmentWriter::new("t".into(), 0, 0).unwrap();
        w.write_batch(&batch(3000)).unwrap();
        let (tar, _) = w.commit_and_serialize(&dir.path().join("out")).unwrap();
        let bytes = std::fs::read(&tar).unwrap();
        store.put("a.tar", bytes::Bytes::from(bytes.clone())).await.unwrap();
        let archive = |cache| RemoteArchive {
            store: store.clone(),
            key: "a.tar".into(),
            size: bytes.len() as u64,
            id: 7,
            cache,
            requests: Default::default(),
            layout: Default::default(),
        };
        let range = 70_000u64..90_000; // one block, the second
        let want = &bytes[70_000..90_000];

        let shared = archive(Arc::new(RangeCache::new(1 << 30)));
        let reads = futures::future::join_all((0..8).map(|_| shared.read_async(range.clone()))).await;
        for r in reads {
            assert_eq!(r.unwrap().as_ref(), want);
        }
        assert_eq!(shared.requests.load(std::sync::atomic::Ordering::Relaxed), 1, "eight reads, one GET");

        // With no cache the waiting reads find nothing cached and fetch it
        // themselves: right bytes, just not shared.
        let uncached = archive(Arc::new(RangeCache::new(0)));
        let reads = futures::future::join_all((0..3).map(|_| uncached.read_async(range.clone()))).await;
        for r in reads {
            assert_eq!(r.unwrap().as_ref(), want);
        }
    }

    #[tokio::test]
    async fn an_archive_without_a_hotcache_is_not_opened_by_range() {
        let _alone = TOTAL_READS.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        // A plain tar as written before hotcaches: no trailer.
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(2);
        h.set_cksum();
        b.append_data(&mut h, "metadata.json", &b"{}"[..]).unwrap();
        store.put("old.tar", bytes::Bytes::from(b.into_inner().unwrap())).await.unwrap();
        assert!(open(store, "old.tar", Arc::new(RangeCache::new(0))).await.unwrap().is_none());
    }

    #[test]
    fn a_hotcache_is_found_from_the_end_of_its_archive() {
        let h = Hotcache {
            files: vec![HotFile { name: "index/a".into(), start: 512, len: 10, slices: vec![(2, vec![1, 2, 3])] }],
        };
        let mut archive = vec![9u8; 700];
        archive.extend(h.encode());
        archive.extend(vec![0u8; 300 + 1024]); // tar padding and end blocks
        match Hotcache::locate(&archive).unwrap() {
            Located::Found(found) => assert_eq!(found, h),
            other => panic!("{other:?}"),
        }
        // A tail too short for it says how much to read.
        let tail = &archive[archive.len() - 1400..];
        match Hotcache::locate(tail).unwrap() {
            Located::NeedTail(n) => {
                assert!(n as usize <= archive.len() && n > 1400);
                assert!(matches!(Hotcache::locate(&archive[archive.len() - n as usize..]).unwrap(), Located::Found(_)));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(Hotcache::locate(&[0u8; 2048]).unwrap(), Located::Absent));
    }

    #[test]
    fn coalesces_close_ranges() {
        assert_eq!(coalesce(vec![10..20, 0..5, 18..30, 5000..5010], 100), vec![0..30, 5000..5010]);
        assert_eq!(coalesce(vec![0..0, 3..4], 0), vec![3..4]);
    }

    /// What opening a real archive reads, per file, with and without each
    /// field's term dictionary: `CHRONIK_TEST_ARCHIVE=<path to .tar>`.
    #[test]
    #[ignore]
    fn measure_open_reads_of_a_real_archive() {
        let path = std::env::var("CHRONIK_TEST_ARCHIVE").expect("CHRONIK_TEST_ARCHIVE");
        let bytes = crate::tar_directory::map_file(Path::new(&path)).unwrap();
        let tar = crate::tar_directory::TarDirectory::open(bytes, "index").unwrap();
        let rec = RecordingDirectory::new(Box::new(tar));
        let index = tantivy::Index::open(rec.clone()).unwrap();
        let reader: tantivy::IndexReader =
            index.reader_builder().reload_policy(tantivy::ReloadPolicy::Manual).try_into().unwrap();
        let searcher = reader.searcher();
        let report = |what: &str| {
            let mut total = 0usize;
            let mut big = 0usize;
            let mut lines = Vec::new();
            for (p, ranges) in rec.ranges() {
                let n: usize = ranges.iter().map(|r| r.len()).sum();
                let b: usize = ranges.iter().filter(|r| r.len() > MAX_SLICE).map(|r| r.len()).sum();
                total += n;
                big += b;
                lines.push(format!("  {:?}: {} ranges, {} bytes ({} in ranges > MAX_SLICE)", p, ranges.len(), n, b));
            }
            lines.sort();
            eprintln!("{what}: {total} bytes, {big} in big ranges\n{}", lines.join("\n"));
        };
        report("open");
        for seg in searcher.segment_readers() {
            for (field, entry) in index.schema().fields() {
                if entry.is_indexed() {
                    let before: usize = rec.reads.lock().unwrap().values().flatten().map(|r| r.len()).sum();
                    let inv = seg.inverted_index(field).unwrap();
                    let after: usize = rec.reads.lock().unwrap().values().flatten().map(|r| r.len()).sum();
                    eprintln!("field {} terms={} read={}", entry.name(), inv.terms().num_terms(), after - before);
                }
            }
        }
        report("open + every term dictionary");
    }
}
