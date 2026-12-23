//! Local filesystem backend implementation.

use async_trait::async_trait;
use bytes::Bytes;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::{debug, instrument};

use crate::object_store::{
    config::{ObjectStoreConfig, StorageBackend},
    errors::{ObjectStoreError, ObjectStoreResult},
    storage::{
        GetOptions, ListOptions, MultipartUpload, MultipartUploadPart, ObjectMetadata,
        ObjectStore, PutOptions,
    },
};

/// Local filesystem backend implementation
pub struct LocalBackend {
    root_path: PathBuf,
    prefix: Option<String>,
}

impl LocalBackend {
    /// Create a new local backend
    pub async fn new(config: ObjectStoreConfig) -> ObjectStoreResult<Self> {
        let root_path = match &config.backend {
            StorageBackend::Local { path } => PathBuf::from(path),
            _ => {
                return Err(ObjectStoreError::InvalidConfiguration {
                    message: "Expected Local backend configuration".to_string(),
                })
            }
        };

        // Ensure root directory exists
        if !root_path.exists() {
            fs::create_dir_all(&root_path)
                .await
                .map_err(|e| ObjectStoreError::InvalidConfiguration {
                    message: format!("Failed to create root directory: {}", e),
                })?;
        }

        debug!("Created local backend at path: {:?}", root_path);

        Ok(Self {
            root_path,
            prefix: config.prefix,
        })
    }

    /// Build the full path including prefix
    fn build_path(&self, key: &str) -> PathBuf {
        let mut path = self.root_path.clone();
        
        if let Some(prefix) = &self.prefix {
            path = path.join(prefix);
        }
        
        // Split key by '/' and build path
        for component in key.split('/') {
            if !component.is_empty() {
                path = path.join(component);
            }
        }
        
        path
    }

    /// Convert filesystem path back to key
    fn path_to_key(&self, path: &Path) -> ObjectStoreResult<String> {
        let relative_path = path.strip_prefix(&self.root_path)
            .map_err(|_| ObjectStoreError::Other("Invalid path".to_string()))?;

        let key = if let Some(prefix) = &self.prefix {
            relative_path
                .strip_prefix(prefix)
                .map_err(|_| ObjectStoreError::Other("Invalid prefixed path".to_string()))?
                .to_string_lossy()
                .to_string()
        } else {
            relative_path.to_string_lossy().to_string()
        };

        // Convert backslashes to forward slashes for consistency
        Ok(key.replace('\\', "/"))
    }

    /// Run a write to `path`, creating its directory first. `delete` removes
    /// directories it leaves empty, so a concurrent delete can remove the
    /// directory between its creation and the write (NotFound): create it again
    /// and retry.
    async fn write_in_dir<T, F, Fut>(&self, path: &Path, write: F) -> ObjectStoreResult<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = std::io::Result<T>>,
    {
        let mut attempt = 0;
        loop {
            self.ensure_parent_dir(path).await?;
            match write().await {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && attempt < 3 => attempt += 1,
                Err(e) => return Err(ObjectStoreError::Other(format!("Failed to write {:?}: {}", path, e))),
                Ok(v) => return Ok(v),
            }
        }
    }

    /// Remove the directories above `path` that are now empty, up to the
    /// store root: object stores have no directories, and every deleted
    /// topic, partition and archive otherwise left its empty tree behind.
    async fn prune_empty_parents(&self, path: &Path) {
        let mut dir = path.parent();
        while let Some(d) = dir {
            if d == self.root_path || !d.starts_with(&self.root_path) {
                break;
            }
            // Fails (not empty, or gone) without touching anything else.
            if fs::remove_dir(d).await.is_err() {
                break;
            }
            dir = d.parent();
        }
    }

    /// Ensure parent directory exists
    async fn ensure_parent_dir(&self, path: &Path) -> ObjectStoreResult<()> {
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                let parent = parent.to_path_buf();
                tokio::task::spawn_blocking(move || chronik_common::durable::create_dir_all(&parent))
                    .await
                    .map_err(std::io::Error::other)
                    .and_then(|r| r)
                    .map_err(|e| ObjectStoreError::Other(format!("Failed to create directory: {}", e)))?;

            }
        }
        Ok(())
    }
    
    /// Recursively list files
    async fn list_recursive(
        &self,
        dir_path: &Path,
        prefix: &str,
        options: &ListOptions,
        objects: &mut Vec<ObjectMetadata>,
    ) -> ObjectStoreResult<()> {
        // A directory emptied and removed by a concurrent delete holds nothing.
        let mut entries = match fs::read_dir(dir_path).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(ObjectStoreError::Other(format!("Failed to read directory {:?}: {}", dir_path, e))),
        };

        while let Some(entry) = entries.next_entry()
            .await
            .map_err(|e| ObjectStoreError::Other(format!("Failed to read entry: {}", e)))?
        {
            let path = entry.path();
            
            // A write a crash cut short (`durable::write`).
            if path.extension().is_some_and(|e| e == "partial") {
                continue;
            }
            if path.is_file() {
                if let Ok(key) = self.path_to_key(&path) {
                    if key.starts_with(prefix) {
                        let metadata = match entry.metadata().await {
                            Ok(m) => m,
                            // Deleted since the directory was read.
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(e) => return Err(ObjectStoreError::Other(format!("Failed to get metadata: {}", e))),
                        };

                        let last_modified = metadata.modified()
                            .map(|t| chrono::DateTime::<chrono::Utc>::from(t).timestamp_millis() as u64)
                            .unwrap_or_else(|_| chrono::Utc::now().timestamp_millis() as u64);

                        objects.push(ObjectMetadata {
                            key,
                            size: metadata.len(),
                            last_modified,
                            etag: None,
                            content_type: None,
                            content_encoding: None,
                            cache_control: None,
                            metadata: HashMap::new(),
                            storage_class: None,
                            encryption: None,
                            version_id: None,
                        });

                        if let Some(limit) = options.limit {
                            if objects.len() >= limit {
                                return Ok(());
                            }
                        }
                    }
                }
            } else if path.is_dir() {
                // Recursively search subdirectories
                Box::pin(self.list_recursive(&path, prefix, options, objects)).await?;
                
                if let Some(limit) = options.limit {
                    if objects.len() >= limit {
                        return Ok(());
                    }
                }
            }
        }

        Ok(())
    }
}

#[async_trait]
impl ObjectStore for LocalBackend {
    fn local_path(&self, key: &str) -> Option<PathBuf> {
        Some(self.build_path(key))
    }

    #[instrument(skip(self, data))]
    async fn put_with_options(
        &self,
        key: &str,
        data: Bytes,
        _options: PutOptions,
    ) -> ObjectStoreResult<()> {
        let path = self.build_path(key);
        // On disk before this returns: the caller may delete the only other
        // copy (the WAL segment an archive was made from) on the strength of it.
        self.write_in_dir(&path, || chronik_common::durable::write_async(&path, data.clone())).await?;

        debug!("Successfully wrote {} bytes to: {:?}", data.len(), path);
        Ok(())
    }

    /// Rename the file into place: an archive built in the scratch directory
    /// (on the data disk by default) is not written a second time. From
    /// another filesystem it is copied beside its key and renamed, so the key
    /// never holds part of it.
    async fn put_file(&self, key: &str, src: &Path) -> ObjectStoreResult<()> {
        let path = self.build_path(key);
        let renamed = self
            .write_in_dir(&path, || async {
                let (from, to) = (src.to_path_buf(), path.clone());
                let moved = tokio::task::spawn_blocking(move || chronik_common::durable::rename(&from, &to)).await;
                match moved.map_err(std::io::Error::other)? {
                    Err(e) if e.raw_os_error() == Some(libc::EXDEV) => Ok(false),
                    r => r.map(|()| true),
                }
            })
            .await?;
        if !renamed {
            let partial = chronik_common::durable::partial_name(&path);
            self.write_in_dir(&partial, || async { fs::copy(src, &partial).await.map(|_| ()) }).await?;
            let (from, to) = (partial.clone(), path.clone());
            let moved = tokio::task::spawn_blocking(move || chronik_common::durable::rename(&from, &to)).await;
            if let Err(e) = moved.map_err(std::io::Error::other).and_then(|r| r) {

                let _ = fs::remove_file(&partial).await;
                return Err(ObjectStoreError::Other(format!("Failed to move {:?} into place: {}", partial, e)));
            }
        }
        debug!(?src, ?path, renamed, "put file");
        Ok(())
    }

    #[instrument(skip(self))]
    async fn get_with_options(&self, key: &str, options: GetOptions) -> ObjectStoreResult<Bytes> {
        let path = self.build_path(key);

        if !path.exists() {
            return Err(ObjectStoreError::NotFound {
                key: key.to_string(),
            });
        }

        let data = if let Some((start, end)) = options.range {
            // Read specific range
            let file = fs::File::open(&path)
                .await
                .map_err(|e| ObjectStoreError::Other(format!("Failed to open file: {}", e)))?;

            let mut reader = tokio::io::BufReader::new(file);
            
            // Seek to start position
            use tokio::io::{AsyncSeekExt, SeekFrom};
            reader.seek(SeekFrom::Start(start))
                .await
                .map_err(|e| ObjectStoreError::Other(format!("Failed to seek: {}", e)))?;

            // Read the range. One `read` returns at most what the file layer
            // hands over in one go (tokio: 2MB), so a larger range came back
            // silently short; read until it is full or the file ends.
            let length = (end - start + 1) as usize;
            let mut buffer = vec![0u8; length];
            let mut filled = 0;
            while filled < length {
                let n = reader.read(&mut buffer[filled..])
                    .await
                    .map_err(|e| ObjectStoreError::Other(format!("Failed to read range: {}", e)))?;
                if n == 0 {
                    break; // end of file: the range ran past it
                }
                filled += n;
            }
            buffer.truncate(filled);

            Bytes::from(buffer)
        } else {
            // Read entire file
            let data = fs::read(&path)
                .await
                .map_err(|e| ObjectStoreError::Other(format!("Failed to read file: {}", e)))?;
            Bytes::from(data)
        };

        debug!("Successfully read {} bytes from: {:?}", data.len(), path);
        Ok(data)
    }

    #[instrument(skip(self))]
    async fn delete(&self, key: &str) -> ObjectStoreResult<()> {
        let path = self.build_path(key);

        if !path.exists() {
            return Err(ObjectStoreError::NotFound {
                key: key.to_string(),
            });
        }

        fs::remove_file(&path)
            .await
            .map_err(|e| ObjectStoreError::Other(format!("Failed to delete file: {}", e)))?;
        self.prune_empty_parents(&path).await;

        debug!("Successfully deleted: {:?}", path);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn delete_batch(&self, keys: &[String]) -> ObjectStoreResult<Vec<ObjectStoreResult<()>>> {
        let mut results = Vec::with_capacity(keys.len());

        for key in keys {
            let result = self.delete(key).await;
            results.push(result);
        }

        Ok(results)
    }

    #[instrument(skip(self))]
    async fn list_with_options(
        &self,
        prefix: &str,
        options: ListOptions,
    ) -> ObjectStoreResult<Vec<ObjectMetadata>> {
        let mut objects = Vec::new();
        // A leading '/' names the same objects as without it — `build_path`
        // ignores empty components, so get/put/delete already treat
        // "/a/b" and "a/b" as one key — but listed keys never carry it, so
        // `starts_with` below matched nothing for a "/"-prefixed listing.
        // Clusters whose archive keys are absolute ("/data/tantivy_indexes/…")
        // listed no archive at all.
        let prefix = prefix.trim_start_matches('/');

        // Walk only the directory the prefix names. Every key under `prefix`
        // lives below the path of its directory part (up to the last '/'), so
        // nothing outside it can match. Walking from the root instead made each
        // listing cost every file in the store: per-partition archive lookups
        // on a 5,900-partition node took 0.3–2 s each, and ListOffsets for the
        // whole catalog never finished.
        let dir_part = match prefix.rfind('/') {
            Some(i) => &prefix[..i],
            None => "",
        };
        let start = self.build_path(dir_part);
        match fs::metadata(&start).await {
            Ok(meta) if meta.is_dir() => {}
            // Nothing stored under this prefix yet.
            Ok(_) => return Ok(objects),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(objects),
            Err(e) => {
                return Err(ObjectStoreError::Other(format!(
                    "Failed to read directory {:?}: {}",
                    start, e
                )))
            }
        }
        self.list_recursive(&start, prefix, &options, &mut objects).await?;

        debug!("Listed {} objects with prefix: {}", objects.len(), prefix);
        Ok(objects)
    }

    #[instrument(skip(self))]
    async fn exists(&self, key: &str) -> ObjectStoreResult<bool> {
        let path = self.build_path(key);
        Ok(path.exists() && path.is_file())
    }

    #[instrument(skip(self))]
    async fn head(&self, key: &str) -> ObjectStoreResult<ObjectMetadata> {
        let path = self.build_path(key);

        if !path.exists() {
            return Err(ObjectStoreError::NotFound {
                key: key.to_string(),
            });
        }

        let metadata = fs::metadata(&path)
            .await
            .map_err(|e| ObjectStoreError::Other(format!("Failed to get metadata: {}", e)))?;

        let last_modified = metadata.modified()
            .map(|t| chrono::DateTime::<chrono::Utc>::from(t).timestamp_millis() as u64)
            .unwrap_or_else(|_| chrono::Utc::now().timestamp_millis() as u64);

        Ok(ObjectMetadata {
            key: key.to_string(),
            size: metadata.len(),
            last_modified,
            etag: None,
            content_type: None,
            content_encoding: None,
            cache_control: None,
            metadata: HashMap::new(),
            storage_class: None,
            encryption: None,
            version_id: None,
        })
    }

    #[instrument(skip(self))]
    async fn copy(&self, from_key: &str, to_key: &str) -> ObjectStoreResult<()> {
        let from_path = self.build_path(from_key);
        let to_path = self.build_path(to_key);

        if !from_path.exists() {
            return Err(ObjectStoreError::NotFound {
                key: from_key.to_string(),
            });
        }

        self.write_in_dir(&to_path, || fs::copy(&from_path, &to_path)).await?;

        debug!("Successfully copied: {:?} -> {:?}", from_path, to_path);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn start_multipart_upload(&self, key: &str) -> ObjectStoreResult<MultipartUpload> {
        // For local storage, we'll simulate multipart uploads by creating a temporary directory
        let temp_dir = crate::scratch::root().join(format!("multipart_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp_dir)
            .await
            .map_err(|e| ObjectStoreError::MultipartUploadError {
                message: format!("Failed to create temp directory: {}", e),
            })?;

        let upload_id = temp_dir.to_string_lossy().to_string();

        debug!("Started multipart upload for key: {} ({})", key, upload_id);

        Ok(MultipartUpload {
            upload_id,
            key: key.to_string(),
            backend_data: HashMap::new(),
        })
    }

    #[instrument(skip(self, data))]
    async fn upload_part(
        &self,
        upload: &MultipartUpload,
        part_number: u32,
        data: Bytes,
    ) -> ObjectStoreResult<MultipartUploadPart> {
        let temp_dir = PathBuf::from(&upload.upload_id);
        let part_path = temp_dir.join(format!("part_{:05}", part_number));

        fs::write(&part_path, &data)
            .await
            .map_err(|e| ObjectStoreError::MultipartUploadError {
                message: format!("Failed to write part: {}", e),
            })?;

        // Generate a simple etag (not cryptographically secure, just for tracking)
        let etag = format!("{:x}", data.len());

        debug!("Uploaded part {} for upload {}: {} bytes", part_number, upload.upload_id, data.len());

        Ok(MultipartUploadPart {
            part_number,
            etag,
            size: data.len() as u64,
        })
    }

    #[instrument(skip(self))]
    async fn complete_multipart_upload(
        &self,
        upload: &MultipartUpload,
        parts: Vec<MultipartUploadPart>,
    ) -> ObjectStoreResult<()> {
        let temp_dir = PathBuf::from(&upload.upload_id);
        let final_path = self.build_path(&upload.key);

        // Combine all parts in order
        let mut final_data = Vec::new();
        for part in parts {
            let part_path = temp_dir.join(format!("part_{:05}", part.part_number));
            let part_data = fs::read(&part_path)
                .await
                .map_err(|e| ObjectStoreError::MultipartUploadError {
                    message: format!("Failed to read part {}: {}", part.part_number, e),
                })?;
            final_data.extend(part_data);
        }

        // Write combined data
        let final_data = Bytes::from(final_data);
        self.write_in_dir(&final_path, || chronik_common::durable::write_async(&final_path, final_data.clone())).await?;

        // Clean up temp directory
        let _ = fs::remove_dir_all(&temp_dir).await;

        debug!("Completed multipart upload for key: {} ({})", upload.key, upload.upload_id);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn abort_multipart_upload(&self, upload: &MultipartUpload) -> ObjectStoreResult<()> {
        let temp_dir = PathBuf::from(&upload.upload_id);
        
        // Clean up temp directory
        let _ = fs::remove_dir_all(&temp_dir).await;

        debug!("Aborted multipart upload for key: {} ({})", upload.key, upload.upload_id);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn presign_get(&self, _key: &str, _expires_in: Duration) -> ObjectStoreResult<String> {
        Err(ObjectStoreError::UnsupportedOperation {
            operation: "presign_get".to_string(),
            backend: "local".to_string(),
        })
    }

    #[instrument(skip(self))]
    async fn presign_put(&self, _key: &str, _expires_in: Duration) -> ObjectStoreResult<String> {
        Err(ObjectStoreError::UnsupportedOperation {
            operation: "presign_put".to_string(),
            backend: "local".to_string(),
        })
    }

    #[instrument(skip(self, writer))]
    async fn stream_to_writer(
        &self,
        key: &str,
        mut writer: Pin<Box<dyn AsyncWrite + Send>>,
    ) -> ObjectStoreResult<u64> {
        let path = self.build_path(key);

        if !path.exists() {
            return Err(ObjectStoreError::NotFound {
                key: key.to_string(),
            });
        }

        let mut file = fs::File::open(&path)
            .await
            .map_err(|e| ObjectStoreError::Other(format!("Failed to open file: {}", e)))?;

        let bytes_copied = tokio::io::copy(&mut file, &mut writer)
            .await
            .map_err(|e| ObjectStoreError::Other(format!("Failed to copy data: {}", e)))?;

        writer.flush().await.map_err(ObjectStoreError::Io)?;

        debug!("Streamed {} bytes from: {:?}", bytes_copied, path);
        Ok(bytes_copied)
    }

    #[instrument(skip(self, reader))]
    async fn stream_from_reader(
        &self,
        key: &str,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        _content_length: Option<u64>,
    ) -> ObjectStoreResult<()> {
        let path = self.build_path(key);
        
        let partial = chronik_common::durable::partial_name(&path);
        let mut file = self.write_in_dir(&partial, || fs::File::create(&partial)).await?;

        let bytes_copied = tokio::io::copy(&mut reader, &mut file)
            .await
            .map_err(|e| ObjectStoreError::Other(format!("Failed to copy data: {}", e)))?;

        file.flush().await.map_err(ObjectStoreError::Io)?;
        drop(file);
        let to = path.clone();
        tokio::task::spawn_blocking(move || chronik_common::durable::rename(&partial, &to))
            .await
            .map_err(std::io::Error::other)
            .and_then(|r| r)
            .map_err(ObjectStoreError::Io)?;

        debug!("Streamed {} bytes to: {:?}", bytes_copied, path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A range larger than one file read (tokio hands over at most 2MB per
    /// read) comes back whole, not silently short.
    #[tokio::test]
    async fn a_large_range_is_read_whole() {
        let temp_dir = TempDir::new().unwrap();
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: temp_dir.path().to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            ..ObjectStoreConfig::default()
        };
        let backend = LocalBackend::new(config).await.unwrap();
        let data: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        backend.put("big", Bytes::from(data.clone())).await.unwrap();
        let got = backend.get_range("big", 100, 4 * 1024 * 1024).await.unwrap();
        assert_eq!(got.len(), 4 * 1024 * 1024);
        assert_eq!(&got[..], &data[100..100 + 4 * 1024 * 1024]);
        // Past the end: what there is.
        assert_eq!(backend.get_range("big", data.len() as u64 - 10, 100).await.unwrap().len(), 10);
    }

    async fn backend_in(dir: &Path) -> LocalBackend {
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            ..ObjectStoreConfig::default()
        };
        LocalBackend::new(config).await.unwrap()
    }

    /// A file on the store's filesystem is renamed into place, not copied
    /// (the archive keeps its inode: no second write of it).
    #[tokio::test]
    async fn put_file_renames_on_the_same_filesystem() {
        use std::os::unix::fs::MetadataExt;
        let temp_dir = TempDir::new().unwrap();
        let backend = backend_in(&temp_dir.path().join("store")).await;
        let src = temp_dir.path().join("built.tar");
        std::fs::write(&src, b"archive bytes").unwrap();
        let inode = std::fs::metadata(&src).unwrap().ino();

        backend.put_file("idx/t/partition-0/segment-0-9.tar", &src).await.unwrap();

        assert!(!src.exists(), "moved, not copied");
        let placed = backend.local_path("idx/t/partition-0/segment-0-9.tar").unwrap();
        assert_eq!(std::fs::metadata(&placed).unwrap().ino(), inode);
        assert_eq!(&backend.get("idx/t/partition-0/segment-0-9.tar").await.unwrap()[..], b"archive bytes");
    }

    /// From another filesystem (tmpfs here) it is copied whole, and nothing
    /// partial is left beside the key.
    #[tokio::test]
    async fn put_file_copies_across_filesystems() {
        let Ok(shm) = tempfile::tempdir_in("/dev/shm") else { return };
        let temp_dir = TempDir::new().unwrap();
        let backend = backend_in(temp_dir.path()).await;
        let data: Vec<u8> = (0..3 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let src = shm.path().join("built.tar");
        std::fs::write(&src, &data).unwrap();

        backend.put_file("a/b.tar", &src).await.unwrap();

        assert_eq!(&backend.get("a/b.tar").await.unwrap()[..], &data[..]);
        let names: Vec<_> = std::fs::read_dir(temp_dir.path().join("a")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("b.tar")]);
    }

    #[tokio::test]
    async fn test_local_backend_basic_operations() {
        let temp_dir = TempDir::new().unwrap();
        
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local {
                path: temp_dir.path().to_string_lossy().to_string(),
            },
            bucket: "test".to_string(),
            prefix: None,
            ..ObjectStoreConfig::default()
        };

        let backend = LocalBackend::new(config).await.unwrap();

        // Test put and get
        let key = "test/file.txt";
        let data = Bytes::from("Hello, World!");
        
        backend.put_with_options(key, data.clone(), PutOptions::default()).await.unwrap();
        let retrieved = backend.get_with_options(key, GetOptions::default()).await.unwrap();
        assert_eq!(retrieved, data);

        // Test exists
        assert!(backend.exists(key).await.unwrap());
        assert!(!backend.exists("nonexistent").await.unwrap());

        // Test head
        let metadata = backend.head(key).await.unwrap();
        assert_eq!(metadata.size, data.len() as u64);

        // Test delete
        backend.delete(key).await.unwrap();
        assert!(!backend.exists(key).await.unwrap());
    }

    #[tokio::test]
    async fn test_local_backend_with_prefix() {
        let temp_dir = TempDir::new().unwrap();
        
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local {
                path: temp_dir.path().to_string_lossy().to_string(),
            },
            bucket: "test".to_string(),
            prefix: Some("prefix".to_string()),
            ..ObjectStoreConfig::default()
        };

        let backend = LocalBackend::new(config).await.unwrap();

        let key = "file.txt";
        let data = Bytes::from("Test data");
        
        backend.put_with_options(key, data.clone(), PutOptions::default()).await.unwrap();
        let retrieved = backend.get_with_options(key, GetOptions::default()).await.unwrap();
        assert_eq!(retrieved, data);

        // Check that the file was actually created in the prefixed path
        let expected_path = temp_dir.path().join("prefix").join("file.txt");
        assert!(expected_path.exists());
    }

    async fn listed(backend: &LocalBackend, prefix: &str) -> Vec<String> {
        let mut keys: Vec<String> = backend
            .list_with_options(prefix, ListOptions::default())
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.key)
            .collect();
        keys.sort();
        keys
    }

    async fn backend_with(temp_dir: &TempDir, store_prefix: Option<&str>) -> LocalBackend {
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local {
                path: temp_dir.path().to_string_lossy().to_string(),
            },
            bucket: "test".to_string(),
            prefix: store_prefix.map(str::to_string),
            ..ObjectStoreConfig::default()
        };
        let backend = LocalBackend::new(config).await.unwrap();
        for key in ["segments/t/0/0-9.segment", "segments/t/0/10-19.segment", "segments/t/1/0-4.segment",
            "segments/tx/0/0-1.segment", "segments/top.txt", "tantivy/t/0/meta.json", "root.txt"]
        {
            backend.put_with_options(key, Bytes::from("x"), PutOptions::default()).await.unwrap();
        }
        backend
    }

    /// Listing walks only the prefix's directory but returns exactly what a
    /// whole-store scan filtered by `starts_with` returned, including prefixes
    /// that end mid-name.
    #[tokio::test]
    async fn test_list_matches_prefix_semantics() {
        for store_prefix in [None, Some("chronik")] {
            let temp_dir = TempDir::new().unwrap();
            let backend = backend_with(&temp_dir, store_prefix).await;

            assert_eq!(listed(&backend, "segments/t/0/").await,
                vec!["segments/t/0/0-9.segment", "segments/t/0/10-19.segment"]);
            assert_eq!(listed(&backend, "segments/t/").await,
                vec!["segments/t/0/0-9.segment", "segments/t/0/10-19.segment", "segments/t/1/0-4.segment"]);
            // Ends mid-name: matches siblings sharing the stem.
            assert_eq!(listed(&backend, "segments/t").await,
                vec!["segments/t/0/0-9.segment", "segments/t/0/10-19.segment", "segments/t/1/0-4.segment",
                    "segments/top.txt", "segments/tx/0/0-1.segment"]);
            assert_eq!(listed(&backend, "segments/t/0/1").await, vec!["segments/t/0/10-19.segment"]);
            // A leading '/' names the same keys, as it does for get/put/delete
            // (thunderbird's archive keys are absolute: "/data/tantivy_indexes/…").
            assert_eq!(listed(&backend, "/segments/t/0/").await,
                vec!["segments/t/0/0-9.segment", "segments/t/0/10-19.segment"]);
            assert_eq!(listed(&backend, "ro").await, vec!["root.txt"]);
            assert_eq!(listed(&backend, "").await.len(), 7);
            // Nothing stored there: empty, not an error.
            assert!(listed(&backend, "segments/missing/0/").await.is_empty());
            assert!(listed(&backend, "nope/").await.is_empty());
            // A prefix naming a file's directory part that is itself a file.
            assert!(listed(&backend, "root.txt/x").await.is_empty());
        }
    }

    /// Directories outside the prefix are never opened.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_list_does_not_walk_outside_prefix() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir = TempDir::new().unwrap();
        let backend = backend_with(&temp_dir, None).await;
        let other = temp_dir.path().join("tantivy");
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = backend.list_with_options("segments/t/0/", ListOptions::default()).await;
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result.unwrap().len(), 2);
    }

    /// Deleting a directory's last object removes the directories it leaves
    /// empty, up to the store root; siblings stay, and a later write creates
    /// the path again.
    #[tokio::test]
    async fn deleting_the_last_object_removes_empty_directories() {
        for store_prefix in [None, Some("node-1")] {
            let temp_dir = TempDir::new().unwrap();
            let backend = backend_with(&temp_dir, store_prefix).await;
            let base = match store_prefix {
                Some(p) => temp_dir.path().join(p),
                None => temp_dir.path().to_path_buf(),
            };
            backend.delete("segments/t/1/0-4.segment").await.unwrap();
            assert!(!base.join("segments/t/1").exists(), "emptied partition directory removed");
            assert!(base.join("segments/t/0").exists(), "sibling with objects kept");
            backend.delete("segments/tx/0/0-1.segment").await.unwrap();
            assert!(!base.join("segments/tx").exists(), "whole emptied topic tree removed");
            assert!(base.join("segments").exists(), "parent still holding objects kept");
            assert!(temp_dir.path().exists(), "store root kept");

            backend.put_with_options("segments/tx/0/2-3.segment", Bytes::from("y"), PutOptions::default()).await.unwrap();
            assert_eq!(backend.get("segments/tx/0/2-3.segment").await.unwrap(), Bytes::from("y"));
            assert_eq!(backend.list_with_options("segments/t/1/", ListOptions::default()).await.unwrap().len(), 0);
        }
    }
}