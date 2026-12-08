//! Where temporary build files go.
//!
//! Archives are built, merged, reindexed and unpacked in temporary
//! directories. Those went to the system temporary directory (`/tmp`), which is
//! usually not the disk the data lives on: on a host whose data directory is on
//! NVMe and whose root is a spinning disk, every archive build wrote its
//! Tantivy segments, merges and tar to the spinning disk, and indexing ran at
//! ~15K records/s per build with the CPUs mostly idle in iowait. In a container
//! `/tmp` is the overlay filesystem, which is no better and often small.
//!
//! The server points this at `{data_dir}/tmp` (or `CHRONIK_SCRATCH_DIR`) at
//! boot, emptied first: nothing in it outlives the process. Until then (tools,
//! tests) the system temporary directory is used.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// The scratch directory for a node whose data directory is `data_dir`,
/// unless `CHRONIK_SCRATCH_DIR` names one.
pub fn dir_for(data_dir: &Path) -> PathBuf {
    match std::env::var("CHRONIK_SCRATCH_DIR") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir.trim()),
        _ => data_dir.join("tmp"),
    }
}

/// Use `root` for temporary files from now on. Empties it first: what a
/// previous process left there (a build cut short by a crash) is garbage.
/// Only the first call takes effect.
pub fn init(root: PathBuf) -> std::io::Result<()> {
    if let Some(current) = ROOT.get() {
        // Never empty it again: builds may be running in it.
        tracing::debug!(dir = %current.display(), "scratch directory already set; keeping it");
        return Ok(());
    }
    prepare(&root)?;
    if ROOT.set(root.clone()).is_ok() {
        tracing::info!(dir = %root.display(), "Temporary build files go to the scratch directory");
    }
    Ok(())
}

/// Create `root` empty.
fn prepare(root: &Path) -> std::io::Result<()> {
    if root.exists() {
        std::fs::remove_dir_all(root)?;
    }
    std::fs::create_dir_all(root)
}

/// The directory temporary files are created in.
pub fn root() -> PathBuf {
    ROOT.get().cloned().unwrap_or_else(std::env::temp_dir)
}

/// A new temporary directory in the scratch directory, removed on drop.
pub fn tempdir() -> std::io::Result<tempfile::TempDir> {
    match ROOT.get() {
        Some(root) => tempfile::tempdir_in(root),
        None => tempfile::tempdir(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_for_defaults_under_the_data_dir() {
        if std::env::var("CHRONIK_SCRATCH_DIR").is_err() {
            assert_eq!(dir_for(Path::new("/data")), PathBuf::from("/data/tmp"));
        }
    }

    #[test]
    fn prepare_empties_the_directory() {
        // `init` sets a process-wide root, which would send every other test
        // in this binary into a directory this test deletes: test `prepare`.
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("scratch");
        std::fs::create_dir_all(root.join("build-1")).unwrap();
        std::fs::write(root.join("build-1/seg"), b"x").unwrap();
        prepare(&root).unwrap();
        assert!(root.is_dir());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        prepare(&base.path().join("new")).unwrap();
        assert!(base.path().join("new").is_dir());
    }
}
