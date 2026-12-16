//! Files Chronik adds to an archived segment beside Tantivy's own, so a
//! search can skip work the index alone cannot: pattern term lists
//! ([`crate::pattern_terms`]) and column bounds ([`crate::column_bounds`]).
//!
//! Each is `<segment id>.<extension>`, written into the index directory before
//! the archive is packed, so it travels inside the archive and opens with it.
//! They are written through Tantivy's directory, which gives them its file
//! footer and checksum; Tantivy's own check covers only segment files, so
//! [`verify`] checks these. All are optional: a search over an archive
//! without one (written before it existed, or the hot index) does the work
//! the file would have spared.

use std::io::Write as _;
use std::path::Path;

use chronik_common::{Error, Result};
use tantivy::directory::error::OpenReadError;
use tantivy::directory::{Directory as _, FileSlice, ManagedDirectory, OwnedBytes, TerminatingWrite as _};
use tantivy::index::SegmentId;
use tantivy::Index;

/// Every extension written, for [`verify`].
pub(crate) const EXTENSIONS: [&str; 2] = [crate::pattern_terms::EXTENSION, crate::column_bounds::EXTENSION];

/// The file of `segment` with this extension.
pub fn file_name(segment: SegmentId, extension: &str) -> String {
    format!("{}.{extension}", segment.uuid_string())
}

/// Write every segment's files into the index in `index_dir`.
pub fn write_for_index(index_dir: &Path) -> Result<()> {
    let index = Index::open_in_dir(index_dir).map_err(|e| Error::Internal(format!("open {}: {e}", index_dir.display())))?;
    write_for(&index)
}

/// Write every segment's files into `index`, whose directory may be in
/// memory (an archive built in RAM).
pub fn write_for(index: &Index) -> Result<()> {
    let json = index.schema().get_field(crate::json_index::JSON_FIELD).ok();
    let reader = index
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .map_err(|e: tantivy::TantivyError| Error::Internal(format!("reader: {e}")))?;
    let searcher = reader.searcher();
    let directory = index.directory();
    for segment in searcher.segment_readers() {
        let id = segment.segment_id();
        let mut number_paths = Vec::new();
        if let Some(json) = json {
            let (bytes, paths) = crate::pattern_terms::build(segment, json)?;
            write(directory, &file_name(id, crate::pattern_terms::EXTENSION), &bytes)?;
            number_paths = paths;
        }
        let bytes = crate::column_bounds::build(segment, &number_paths)?;
        write(directory, &file_name(id, crate::column_bounds::EXTENSION), &bytes)?;
    }
    Ok(())
}

fn write(directory: &ManagedDirectory, name: &str, bytes: &[u8]) -> Result<()> {
    let failed = |e: &dyn std::fmt::Display| Error::Internal(format!("write {name}: {e}"));
    // A retried pack of the same index writes the file again.
    let _ = directory.delete(Path::new(name));
    let mut file = directory.open_write(Path::new(name)).map_err(|e| failed(&e))?;
    file.write_all(bytes).map_err(|e| failed(&e))?;
    file.terminate().map_err(|e| failed(&e))
}

/// A segment's file, without its footer; `None` when it has none or it
/// cannot be read.
pub fn read(directory: &ManagedDirectory, segment: SegmentId, extension: &str) -> Option<OwnedBytes> {
    open(directory, segment, extension)?.read_bytes().ok()
}

/// A segment's file, without its footer, to read by range; `None` when it
/// has none or it cannot be opened.
pub fn open(directory: &ManagedDirectory, segment: SegmentId, extension: &str) -> Option<FileSlice> {
    directory.open_read(Path::new(&file_name(segment, extension))).ok()
}

/// Whether the segment is an archive's: archives are packed with these files
/// ([`write_for`]), the hot index's segments never have them. Caches keyed by
/// segment id keep archives' only, as a hot partition replaces its segments at
/// every commit and the cache would hold their memory after they are gone.
pub fn is_archived(directory: &ManagedDirectory, segment: SegmentId) -> bool {
    directory
        .exists(Path::new(&file_name(segment, crate::column_bounds::EXTENSION)))
        .unwrap_or(false)
}

/// The files of these segments that fail their checksum, by name. A segment
/// without one has nothing to fail.
pub fn verify(directory: &ManagedDirectory, segments: impl IntoIterator<Item = SegmentId>) -> Vec<String> {
    let mut damaged = Vec::new();
    for segment in segments {
        for extension in EXTENSIONS {
            let name = file_name(segment, extension);
            match directory.validate_checksum(Path::new(&name)) {
                Ok(true) | Err(OpenReadError::FileDoesNotExist(_)) => {}
                Ok(false) | Err(_) => damaged.push(name),
            }
        }
    }
    damaged
}
