//! Files that survive a power cut.
//!
//! Written data stays in the system's cache for up to half a minute, and a
//! file's name in its directory's. After a power cut a file that was merely
//! written is empty, short or absent, whatever was logged or deleted since on
//! the strength of it: up to v2.23.9 the archive's segments were written so
//! and their WAL deleted, and a power cut lost acknowledged records. Anything
//! that replaces the only other copy of some data goes through here.
//!
//! A file appears under its name whole or not at all: it is written beside
//! it, forced to disk, renamed, and the rename forced to disk too.
//!
//! These block; call them from a blocking thread ([`write_async`] does).

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Force a directory's entries (files created, renamed or removed in it) to
/// disk.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(if dir.as_os_str().is_empty() { Path::new(".") } else { dir })?.sync_all()
}

/// Create `dir` and what is missing above it, durably.
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_dir_all(parent)?;
    }
    match fs::create_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
        r => r?,
    }
    sync_dir(dir.parent().unwrap_or(Path::new("")))
}

/// Move a written file to its name, durably: its contents first, then the
/// name. Both on one filesystem.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    File::open(from)?.sync_all()?;
    fs::rename(from, to)?;
    sync_dir(to.parent().unwrap_or(Path::new("")))
}

/// A name beside `path` no other write is using.
pub fn partial_name(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.{}-{}.partial", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// Write `data` at `path`, durably, replacing what is there. The directory
/// must exist.
pub fn write(path: &Path, data: &[u8]) -> io::Result<()> {
    let partial = partial_name(path);
    let written = (|| {
        let mut file = File::create(&partial)?;
        file.write_all(data)?;
        drop(file);
        rename(&partial, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&partial);
    }
    written
}

/// [`create_dir_all`] and [`write`] on a blocking thread.
pub async fn write_async(path: &Path, data: bytes::Bytes) -> io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            create_dir_all(parent)?;
        }
        write(&path, &data)
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_replaces_the_file_whole_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a/b/c");
        create_dir_all(&deep).unwrap();
        create_dir_all(&deep).unwrap();
        let path = deep.join("f");
        write(&path, b"first, longer").unwrap();
        write(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(&deep).unwrap().count(), 1);
        assert_eq!(write(&dir.path().join("none/f"), b"x").unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_ne!(partial_name(&path), partial_name(&path));
    }
}
