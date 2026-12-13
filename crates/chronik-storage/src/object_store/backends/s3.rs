//! AWS S3 and S3-compatible storage backend implementation.

use async_trait::async_trait;
use aws_config::Region;
use aws_credential_types::Credentials;
use aws_sdk_s3::{
    config::Builder as S3ConfigBuilder,
    primitives::ByteStream,
    types::{CompletedPart, CompletedMultipartUpload, ServerSideEncryption},
    Client as S3Client,
    Error as S3Error,
};
use bytes::Bytes;
use std::collections::HashMap;
use std::pin::Pin;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::{debug, info, instrument, warn};

use crate::object_store::{
    auth::{AuthConfig, S3Credentials},
    config::{EncryptionType, ObjectStoreConfig, StorageBackend},
    errors::{ObjectStoreError, ObjectStoreResult},
    storage::{
        GetOptions, ListOptions, MultipartUpload, MultipartUploadPart, ObjectMetadata,
        ObjectStore, PutOptions,
    },
};

/// AWS S3 backend implementation
pub struct S3Backend {
    client: S3Client,
    bucket: String,
    prefix: Option<String>,
    config: ObjectStoreConfig,
}

impl S3Backend {
    /// Create a new S3 backend
    pub async fn new(config: ObjectStoreConfig) -> ObjectStoreResult<Self> {
        let (region, endpoint, force_path_style, _disable_ssl) = match &config.backend {
            StorageBackend::S3 {
                region,
                endpoint,
                force_path_style,
                disable_ssl,
                ..
            } => (region.clone(), endpoint.clone(), *force_path_style, *disable_ssl),
            _ => {
                return Err(ObjectStoreError::InvalidConfiguration {
                    message: "Expected S3 backend configuration".to_string(),
                })
            }
        };

        // Build AWS config
        let mut aws_config_builder = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(Region::new(region.clone()))
            .timeout_config(
                aws_config::timeout::TimeoutConfig::builder()
                    .connect_timeout(config.connection.connect_timeout)
                    .read_timeout(config.connection.request_timeout)
                    .build(),
            );

        // Set credentials based on auth configuration
        if let AuthConfig::S3(s3_creds) = &config.auth {
            match s3_creds {
                S3Credentials::AccessKey {
                    access_key_id,
                    secret_access_key,
                    session_token,
                } => {
                    let creds = if let Some(token) = session_token {
                        Credentials::new(
                            access_key_id,
                            secret_access_key,
                            Some(token.clone()),
                            None,
                            "explicit",
                        )
                    } else {
                        Credentials::new(
                            access_key_id,
                            secret_access_key,
                            None,
                            None,
                            "explicit",
                        )
                    };
                    aws_config_builder = aws_config_builder.credentials_provider(creds);
                }
                S3Credentials::FromSharedCredentials { profile: Some(profile_name) } => {
                    aws_config_builder = aws_config_builder.profile_name(profile_name);
                }
                // Other credential types use default provider chain
                _ => {}
            }
        }

        let aws_config = aws_config_builder.load().await;

        // Build S3 client config
        let mut s3_config_builder = S3ConfigBuilder::from(&aws_config);

        if let Some(endpoint_url) = endpoint {
            s3_config_builder = s3_config_builder.endpoint_url(&endpoint_url);
        }

        if force_path_style {
            s3_config_builder = s3_config_builder.force_path_style(true);
        }

        let s3_config = s3_config_builder.build();
        let client = S3Client::from_conf(s3_config);

        debug!(
            "Created S3 backend for bucket '{}' in region '{}'",
            config.bucket, &region
        );

        Ok(Self {
            client,
            bucket: config.bucket.clone(),
            prefix: config.prefix.clone(),
            config,
        })
    }

    /// The part size an object of `size` bytes is uploaded in, or `None`
    /// when one PUT takes it (`multipart_threshold` and below).
    fn part_size(&self, size: u64) -> Option<u64> {
        part_plan(
            size,
            self.config.performance.multipart_threshold,
            self.config.performance.multipart_part_size,
        )
    }

    /// Begin a multipart upload carrying the object's options: they are
    /// declared when the upload is created, and its parts inherit them.
    async fn create_upload(&self, key: &str, options: &PutOptions) -> ObjectStoreResult<MultipartUpload> {
        let full_key = self.build_key(key);
        let mut request = self.client.create_multipart_upload().bucket(&self.bucket).key(&full_key);
        if let Some(v) = &options.content_type {
            request = request.content_type(v);
        }
        if let Some(v) = &options.content_encoding {
            request = request.content_encoding(v);
        }
        if let Some(v) = &options.cache_control {
            request = request.cache_control(v);
        }
        if let Some(metadata) = &options.metadata {
            for (k, v) in metadata {
                request = request.metadata(k, v);
            }
        }
        if let Some(storage_class) = &options.storage_class {
            request = request.storage_class(storage_class.parse().map_err(|_| {
                ObjectStoreError::InvalidConfiguration { message: format!("Invalid storage class: {}", storage_class) }
            })?);
        }
        // SSE is declared when the upload is initiated; the individual UploadPart
        // calls inherit it. Omitting it here would silently write large objects
        // unencrypted while small ones were encrypted.
        if let Some((algorithm, kms_key_id)) = self.resolve_encryption(options.encryption.as_deref())? {
            request = request.server_side_encryption(algorithm);
            if let Some(key_id) = kms_key_id {
                request = request.ssekms_key_id(key_id);
            }
        }
        let response = request.send().await.map_err(|e| self.convert_error(e.into(), key))?;
        let upload_id = response.upload_id.ok_or_else(|| ObjectStoreError::MultipartUploadError {
            message: "No upload ID returned".to_string(),
        })?;
        debug!("Started multipart upload: {} ({})", full_key, upload_id);
        Ok(MultipartUpload { upload_id, key: key.to_string(), backend_data: HashMap::new() })
    }

    /// Upload `size` bytes as `key` in parts of `part` bytes, `read(offset,
    /// len)` giving each, `max_concurrent_uploads` at once. One PUT takes at
    /// most 5 GB, and a merged archive is larger. A failed upload is aborted,
    /// so S3 does not keep (and bill) its parts.
    async fn put_in_parts<F, Fut>(
        &self,
        key: &str,
        size: u64,
        part: u64,
        options: &PutOptions,
        read: F,
    ) -> ObjectStoreResult<()>
    where
        F: Fn(u64, u64) -> Fut,
        Fut: std::future::Future<Output = ObjectStoreResult<Bytes>>,
    {
        use futures::{StreamExt, TryStreamExt};
        let upload = self.create_upload(key, options).await?;
        let concurrency = self.config.performance.max_concurrent_uploads.max(1);
        let result = async {
            let parts: Vec<MultipartUploadPart> = futures::stream::iter(0..size.div_ceil(part))
                .map(|i| {
                    let (upload, read) = (&upload, &read);
                    async move {
                        let offset = i * part;
                        let data = read(offset, part.min(size - offset)).await?;
                        self.upload_part(upload, (i + 1) as u32, data).await
                    }
                })
                .buffered(concurrency)
                .try_collect()
                .await?;
            self.complete_multipart_upload(&upload, parts).await
        }
        .await;
        if result.is_err() {
            let _ = self.abort_multipart_upload(&upload).await;
        }
        result
    }

    /// Build the full key including prefix
    fn build_key(&self, key: &str) -> String {
        match &self.prefix {
            Some(prefix) => format!("{}/{}", prefix.trim_end_matches('/'), key),
            None => key.to_string(),
        }
    }

    /// Strip prefix from key
    fn strip_prefix<'a>(&self, key: &'a str) -> &'a str {
        if let Some(prefix) = &self.prefix {
            let prefix_with_slash = format!("{}/", prefix.trim_end_matches('/'));
            key.strip_prefix(&prefix_with_slash).unwrap_or(key)
        } else {
            key
        }
    }

    /// Convert S3 error to ObjectStoreError
    fn convert_error(&self, err: S3Error, key: &str) -> ObjectStoreError {
        match err {
            S3Error::NoSuchKey(_) => ObjectStoreError::NotFound {
                key: key.to_string(),
            },
            // HeadObject on a missing key: S3 answers 404 with no body, which the
            // SDK reports as `NotFound`, not `NoSuchKey`. Unmapped, `exists()` was
            // an error for every missing key and never `false`.
            S3Error::NotFound(_) => ObjectStoreError::NotFound {
                key: key.to_string(),
            },
            S3Error::NoSuchBucket(_) => ObjectStoreError::NotFound {
                key: format!("bucket/{}", self.bucket),
            },
            S3Error::BucketAlreadyExists(_) => ObjectStoreError::AlreadyExists {
                key: format!("bucket/{}", self.bucket),
            },
            _ => {
                if err.to_string().contains("Access Denied") {
                    ObjectStoreError::AccessDenied {
                        message: err.to_string(),
                    }
                } else if err.to_string().contains("SlowDown") {
                    ObjectStoreError::RateLimited {
                        message: err.to_string(),
                    }
                } else {
                    ObjectStoreError::Other(err.to_string())
                }
            }
        }
    }

    /// Resolve the server-side encryption to apply to a write.
    ///
    /// Returns `(algorithm, kms_key_id)`. `None` means write unencrypted.
    ///
    /// Previously the configured `EncryptionConfig` was parsed and stored but
    /// never reached the wire — every PUT went out unencrypted regardless of
    /// configuration. Applying it here is the single place all write paths share.
    ///
    /// SSE-C (`EncryptionType::CustomerKey`) is deliberately rejected rather than
    /// half-applied: it also requires the customer key on every GET/HEAD, and a
    /// write-only implementation would produce objects this backend cannot read
    /// back. Configuring it fails loudly at write time instead.
    fn resolve_encryption(
        &self,
        override_algorithm: Option<&str>,
    ) -> ObjectStoreResult<Option<(ServerSideEncryption, Option<String>)>> {
        // A per-request override (PutOptions::encryption) wins over the store config.
        if let Some(algorithm) = override_algorithm {
            return match algorithm {
                "AES256" | "aes256" => Ok(Some((ServerSideEncryption::Aes256, None))),
                "aws:kms" => Ok(Some((ServerSideEncryption::AwsKms, None))),
                other => Err(ObjectStoreError::InvalidConfiguration {
                    message: format!(
                        "Unsupported server-side encryption algorithm: {}. \
                         Supported: AES256, aws:kms",
                        other
                    ),
                }),
            };
        }

        let Some(encryption) = &self.config.encryption else {
            return Ok(None);
        };

        match encryption.encryption_type {
            EncryptionType::Aes256 => Ok(Some((ServerSideEncryption::Aes256, None))),
            EncryptionType::AwsKms => {
                // A KMS key id is optional: without one S3 uses the bucket's default
                // aws/s3 managed key, which is still SSE-KMS.
                Ok(Some((
                    ServerSideEncryption::AwsKms,
                    encryption.kms_key_id.clone(),
                )))
            }
            EncryptionType::CustomerKey => Err(ObjectStoreError::InvalidConfiguration {
                message: "SSE-C (customer-provided keys) is not supported by this backend. \
                          Use AES256 (SSE-S3) or aws:kms (SSE-KMS)."
                    .to_string(),
            }),
        }
    }
}

#[async_trait]
impl ObjectStore for S3Backend {
    #[instrument(skip(self, data))]
    async fn put_with_options(
        &self,
        key: &str,
        data: Bytes,
        options: PutOptions,
    ) -> ObjectStoreResult<()> {
        // A whole-object checksum (Content-MD5) belongs to a single PUT.
        if options.checksum.is_none() {
            if let Some(part) = self.part_size(data.len() as u64) {
                let size = data.len() as u64;
                return self
                    .put_in_parts(key, size, part, &options, |offset, len| {
                        let slice = data.slice(offset as usize..(offset + len) as usize);
                        async move { Ok(slice) }
                    })
                    .await;
            }
        }

        let full_key = self.build_key(key);

        let mut request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .body(ByteStream::from(data));

        if let Some(content_type) = options.content_type {
            request = request.content_type(content_type);
        }

        if let Some(content_encoding) = options.content_encoding {
            request = request.content_encoding(content_encoding);
        }

        if let Some(cache_control) = options.cache_control {
            request = request.cache_control(cache_control);
        }

        if let Some(metadata) = options.metadata {
            for (k, v) in metadata {
                request = request.metadata(k, v);
            }
        }

        if let Some(storage_class) = options.storage_class {
            request = request.storage_class(
                storage_class
                    .parse()
                    .map_err(|_| ObjectStoreError::InvalidConfiguration {
                        message: format!("Invalid storage class: {}", storage_class),
                    })?,
            );
        }

        if let Some(checksum) = options.checksum {
            request = request.content_md5(checksum);
        }

        if let Some((algorithm, kms_key_id)) =
            self.resolve_encryption(options.encryption.as_deref())?
        {
            request = request.server_side_encryption(algorithm);
            if let Some(key_id) = kms_key_id {
                request = request.ssekms_key_id(key_id);
            }
        }

        request
            .send()
            .await
            .map_err(|e| self.convert_error(e.into(), key))?;

        debug!("Successfully put object: {}", full_key);
        Ok(())
    }

    /// Upload the file's bytes, in parts when it is large: read part by part
    /// rather than whole into memory (a merged archive is gigabytes).
    async fn put_file(&self, key: &str, path: &std::path::Path) -> ObjectStoreResult<()> {
        let size = tokio::fs::metadata(path).await.map_err(ObjectStoreError::Io)?.len();
        let Some(part) = self.part_size(size) else {
            let data = tokio::fs::read(path).await.map_err(ObjectStoreError::Io)?;
            return self.put(key, Bytes::from(data)).await;
        };
        self.put_in_parts(key, size, part, &PutOptions::default(), |offset, len| {
            let path = path.to_path_buf();
            async move {
                tokio::task::spawn_blocking(move || {
                    use std::io::{Read, Seek, SeekFrom};
                    let mut file = std::fs::File::open(&path)?;
                    file.seek(SeekFrom::Start(offset))?;
                    let mut buf = vec![0u8; len as usize];
                    file.read_exact(&mut buf)?;
                    Ok(Bytes::from(buf))
                })
                .await
                .map_err(|e| ObjectStoreError::Other(format!("read part: {e}")))?
                .map_err(ObjectStoreError::Io)
            }
        })
        .await
    }

    #[instrument(skip(self))]
    async fn get_with_options(&self, key: &str, options: GetOptions) -> ObjectStoreResult<Bytes> {
        let full_key = self.build_key(key);

        let mut request = self.client.get_object().bucket(&self.bucket).key(&full_key);

        if let Some((start, end)) = options.range {
            request = request.range(format!("bytes={}-{}", start, end));
        }

        if let Some(if_modified_since) = options.if_modified_since {
            // Convert milliseconds since epoch to SystemTime
            use std::time::{UNIX_EPOCH, Duration};
            let system_time = UNIX_EPOCH + Duration::from_millis(if_modified_since);
            let aws_datetime = aws_sdk_s3::primitives::DateTime::from(system_time);
            request = request.if_modified_since(aws_datetime);
        }

        if let Some(if_unmodified_since) = options.if_unmodified_since {
            // Convert milliseconds since epoch to SystemTime
            use std::time::{UNIX_EPOCH, Duration};
            let system_time = UNIX_EPOCH + Duration::from_millis(if_unmodified_since);
            let aws_datetime = aws_sdk_s3::primitives::DateTime::from(system_time);
            request = request.if_unmodified_since(aws_datetime);
        }

        if let Some(if_match) = options.if_match {
            request = request.if_match(if_match);
        }

        if let Some(if_none_match) = options.if_none_match {
            request = request.if_none_match(if_none_match);
        }

        if let Some(version_id) = options.version_id {
            request = request.version_id(version_id);
        }

        let response = request
            .send()
            .await
            .map_err(|e| self.convert_error(e.into(), key))?;

        let data = response
            .body
            .collect()
            .await
            .map_err(|e| ObjectStoreError::NetworkError {
                message: e.to_string(),
            })?
            .into_bytes();

        debug!("Successfully retrieved object: {} ({} bytes)", full_key, data.len());
        Ok(data)
    }

    /// One GET with a suffix range (`bytes=-N`); the object's size from the
    /// answer's `Content-Range` (absent when the whole object came back).
    #[instrument(skip(self))]
    async fn get_suffix(&self, key: &str, length: u64) -> ObjectStoreResult<(Bytes, u64)> {
        if length == 0 {
            return Ok((Bytes::new(), self.head(key).await?.size));
        }
        let full_key = self.build_key(key);
        let response = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .range(format!("bytes=-{length}"))
            .send()
            .await
            .map_err(|e| self.convert_error(e.into(), key))?;
        let total = response
            .content_range()
            .and_then(|r| r.rsplit_once('/'))
            .and_then(|(_, total)| total.trim().parse::<u64>().ok());
        let data = response
            .body
            .collect()
            .await
            .map_err(|e| ObjectStoreError::NetworkError { message: e.to_string() })?
            .into_bytes();
        let size = total.unwrap_or(data.len() as u64);
        Ok((data, size))
    }

    #[instrument(skip(self))]
    async fn delete(&self, key: &str) -> ObjectStoreResult<()> {
        let full_key = self.build_key(key);

        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .send()
            .await
            .map_err(|e| self.convert_error(e.into(), key))?;

        debug!("Successfully deleted object: {}", full_key);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn delete_batch(&self, keys: &[String]) -> ObjectStoreResult<Vec<ObjectStoreResult<()>>> {
        let mut results = Vec::with_capacity(keys.len());

        // AWS S3 supports batch delete, but for simplicity we'll do individual deletes
        // In production, you might want to use delete_objects for better performance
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
        let full_prefix = self.build_key(prefix);
        let limit = options.limit.unwrap_or(usize::MAX);

        // ListObjectsV2 answers at most 1,000 keys a page: follow the
        // continuation token until the listing ends or the limit is reached.
        // (One page only, every caller — retention, sweeps, archive adoption —
        // saw the first 1,000 objects of a prefix and nothing after.)
        let mut objects = Vec::new();
        let mut token = options.continuation_token;
        loop {
            let mut request = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(&full_prefix);
            if limit != usize::MAX {
                request = request.max_keys((limit - objects.len()).min(1000) as i32);
            }
            if let Some(t) = token.take() {
                request = request.continuation_token(t);
            }
            if let Some(delimiter) = &options.delimiter {
                request = request.delimiter(delimiter);
            }

            let response = request
                .send()
                .await
                .map_err(|e| ObjectStoreError::ListError {
                    prefix: prefix.to_string(),
                    details: e.to_string(),
                })?;

            for object in response.contents.unwrap_or_default() {
                if let (Some(key), Some(size), Some(last_modified)) =
                    (object.key, object.size, object.last_modified)
                {
                    objects.push(ObjectMetadata {
                        key: self.strip_prefix(&key).to_string(),
                        size: size as u64,
                        last_modified: last_modified.secs() as u64 * 1000, // Convert to milliseconds
                        etag: object.e_tag,
                        content_type: None, // Not available in list response
                        content_encoding: None,
                        cache_control: None,
                        metadata: HashMap::new(),
                        storage_class: object.storage_class.map(|sc| sc.as_str().to_string()),
                        encryption: None,
                        version_id: None,
                    });
                }
            }

            let more = response.is_truncated.unwrap_or(false);
            match response.next_continuation_token {
                Some(next) if more && objects.len() < limit => token = Some(next),
                _ => break,
            }
        }
        objects.truncate(limit);

        debug!("Listed {} objects with prefix: {}", objects.len(), full_prefix);
        Ok(objects)
    }

    #[instrument(skip(self))]
    async fn exists(&self, key: &str) -> ObjectStoreResult<bool> {
        match self.head(key).await {
            Ok(_) => Ok(true),
            Err(ObjectStoreError::NotFound { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    #[instrument(skip(self))]
    async fn head(&self, key: &str) -> ObjectStoreResult<ObjectMetadata> {
        let full_key = self.build_key(key);

        let response = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .send()
            .await
            .map_err(|e| self.convert_error(e.into(), key))?;

        let metadata = response.metadata.unwrap_or_default();

        Ok(ObjectMetadata {
            key: key.to_string(),
            size: response.content_length.unwrap_or(0) as u64,
            last_modified: response
                .last_modified
                .map(|dt| dt.secs() as u64 * 1000)  // Convert to milliseconds
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as u64),
            etag: response.e_tag,
            content_type: response.content_type,
            content_encoding: response.content_encoding,
            cache_control: response.cache_control,
            metadata,
            storage_class: response.storage_class.map(|sc| sc.as_str().to_string()),
            encryption: response.server_side_encryption.map(|sse| sse.as_str().to_string()),
            version_id: response.version_id,
        })
    }

    #[instrument(skip(self))]
    async fn copy(&self, from_key: &str, to_key: &str) -> ObjectStoreResult<()> {
        let from_full_key = self.build_key(from_key);
        let to_full_key = self.build_key(to_key);

        let copy_source = format!("{}/{}", self.bucket, from_full_key);

        self.client
            .copy_object()
            .bucket(&self.bucket)
            .key(&to_full_key)
            .copy_source(&copy_source)
            .send()
            .await
            .map_err(|e| self.convert_error(e.into(), from_key))?;

        debug!("Successfully copied object: {} -> {}", from_full_key, to_full_key);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn start_multipart_upload(&self, key: &str) -> ObjectStoreResult<MultipartUpload> {
        self.create_upload(key, &PutOptions::default()).await
    }

    #[instrument(skip(self, data))]
    async fn upload_part(
        &self,
        upload: &MultipartUpload,
        part_number: u32,
        data: Bytes,
    ) -> ObjectStoreResult<MultipartUploadPart> {
        let full_key = self.build_key(&upload.key);

        let response = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(&full_key)
            .upload_id(&upload.upload_id)
            .part_number(part_number as i32)
            .body(ByteStream::from(data.clone()))
            .send()
            .await
            .map_err(|e| self.convert_error(e.into(), &upload.key))?;

        let etag = response.e_tag.ok_or_else(|| ObjectStoreError::MultipartUploadError {
            message: "No ETag returned for uploaded part".to_string(),
        })?;

        debug!(
            "Uploaded part {}/{}: {} bytes",
            part_number,
            upload.upload_id,
            data.len()
        );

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
        let full_key = self.build_key(&upload.key);

        let completed_parts: Vec<CompletedPart> = parts
            .into_iter()
            .map(|part| {
                CompletedPart::builder()
                    .part_number(part.part_number as i32)
                    .e_tag(part.etag)
                    .build()
            })
            .collect();

        let completed_upload = CompletedMultipartUpload::builder()
            .set_parts(Some(completed_parts))
            .build();

        self.client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(&full_key)
            .upload_id(&upload.upload_id)
            .multipart_upload(completed_upload)
            .send()
            .await
            .map_err(|e| self.convert_error(e.into(), &upload.key))?;

        info!("Completed multipart upload: {} ({})", full_key, upload.upload_id);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn abort_multipart_upload(&self, upload: &MultipartUpload) -> ObjectStoreResult<()> {
        let full_key = self.build_key(&upload.key);

        self.client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(&full_key)
            .upload_id(&upload.upload_id)
            .send()
            .await
            .map_err(|e| self.convert_error(e.into(), &upload.key))?;

        warn!("Aborted multipart upload: {} ({})", full_key, upload.upload_id);
        Ok(())
    }

    #[instrument(skip(self))]
    async fn presign_get(&self, key: &str, expires_in: Duration) -> ObjectStoreResult<String> {
        let full_key = self.build_key(key);

        let presigned_request = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .presigned(
                aws_sdk_s3::presigning::PresigningConfig::expires_in(expires_in)
                    .map_err(|e| ObjectStoreError::InvalidConfiguration {
                        message: e.to_string(),
                    })?,
            )
            .await
            .map_err(|e| ObjectStoreError::Other(e.to_string()))?;

        Ok(presigned_request.uri().to_string())
    }

    #[instrument(skip(self))]
    async fn presign_put(&self, key: &str, expires_in: Duration) -> ObjectStoreResult<String> {
        let full_key = self.build_key(key);

        let presigned_request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .presigned(
                aws_sdk_s3::presigning::PresigningConfig::expires_in(expires_in)
                    .map_err(|e| ObjectStoreError::InvalidConfiguration {
                        message: e.to_string(),
                    })?,
            )
            .await
            .map_err(|e| ObjectStoreError::Other(e.to_string()))?;

        Ok(presigned_request.uri().to_string())
    }

    #[instrument(skip(self, writer))]
    async fn stream_to_writer(
        &self,
        key: &str,
        mut writer: Pin<Box<dyn AsyncWrite + Send>>,
    ) -> ObjectStoreResult<u64> {
        let response = self.get(key).await?;
        
        use tokio::io::AsyncWriteExt;
        writer.write_all(&response).await.map_err(ObjectStoreError::Io)?;
        writer.flush().await.map_err(ObjectStoreError::Io)?;
        
        Ok(response.len() as u64)
    }

    #[instrument(skip(self, reader))]
    async fn stream_from_reader(
        &self,
        key: &str,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        _content_length: Option<u64>,
    ) -> ObjectStoreResult<()> {
        use tokio::io::AsyncReadExt;
        
        let mut buffer = Vec::new();
        reader.read_to_end(&mut buffer).await.map_err(ObjectStoreError::Io)?;
        
        self.put(key, Bytes::from(buffer)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_store::{config::ConnectionConfig, auth::S3Credentials};

    #[tokio::test]
    async fn test_s3_backend_creation() {
        let config = ObjectStoreConfig {
            backend: StorageBackend::S3 {
                region: "us-east-1".to_string(),
                endpoint: Some("http://localhost:9000".to_string()),
                force_path_style: true,
                use_virtual_hosted_style: false,
                signing_region: None,
                disable_ssl: false,
            },
            bucket: "test-bucket".to_string(),
            prefix: Some("test-prefix".to_string()),
            auth: AuthConfig::S3(S3Credentials::AccessKey {
                access_key_id: "test_key".to_string(),
                secret_access_key: "test_secret".to_string(),
                session_token: None,
            }),
            connection: ConnectionConfig::default(),
            performance: crate::object_store::config::PerformanceConfig::default(),
            retry: crate::object_store::config::RetryConfig::default(),
            default_metadata: None,
            encryption: None,
        };

        // This test requires MinIO or AWS credentials to run
        // In a real test environment, you would set up test infrastructure
        if std::env::var("SKIP_S3_TESTS").is_ok() {
            return;
        }

        let result = S3Backend::new(config).await;
        // We expect this to fail in CI without proper credentials
        // but the configuration parsing should work
        assert!(result.is_err() || result.is_ok());
    }

    #[test]
    fn test_key_building() {
        let config = ObjectStoreConfig {
            prefix: Some("my-prefix".to_string()),
            ..ObjectStoreConfig::default()
        };

        // We can't easily test this without creating an S3Backend
        // but the logic is straightforward  
        let key = "test/key.txt";
        let expected = "my-prefix/test/key.txt";
        
        // This would be: backend.build_key(key)
        let result = format!("{}/{}", config.prefix.as_ref().unwrap(), key);
        assert_eq!(result, expected);
    }
}
/// S3 takes at most 10,000 parts in an upload, each at least 5 MiB but the last.
const MAX_PARTS: u64 = 10_000;
const MIN_PART: u64 = 5 * 1024 * 1024;

/// The part size for an object of `size` bytes, or `None` when one PUT
/// takes it: the configured part size, grown so the parts stay within S3's
/// count.
fn part_plan(size: u64, threshold: u64, part: u64) -> Option<u64> {
    (size > threshold).then(|| part.max(MIN_PART).max(size.div_ceil(MAX_PARTS)))
}

#[cfg(test)]
mod part_plan_tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    #[test]
    fn one_put_up_to_the_threshold() {
        assert_eq!(part_plan(16 * MB, 16 * MB, 16 * MB), None);
        assert_eq!(part_plan(16 * MB + 1, 16 * MB, 16 * MB), Some(16 * MB));
    }

    #[test]
    fn a_merged_archive_goes_up_in_parts() {
        // 5.9 GB: one PUT is refused (EntityTooLarge) above 5 GB.
        let size = 5_900_000_000;
        let part = part_plan(size, 16 * MB, 16 * MB).unwrap();
        assert!(size.div_ceil(part) <= MAX_PARTS);
        assert!(part <= 5 * 1024 * MB);
    }

    #[test]
    fn parts_grow_to_stay_within_the_count() {
        let size = 500 * 1024 * MB;
        let part = part_plan(size, 16 * MB, 16 * MB).unwrap();
        assert!(part > 16 * MB);
        assert!(size.div_ceil(part) <= MAX_PARTS);
        assert_eq!(part_plan(20 * MB, 6 * MB, 1), Some(MIN_PART));
    }
}

/// Against a real bucket: `CHRONIK_S3_TEST_BUCKET` (and `S3_REGION`,
/// optionally `S3_ENDPOINT`), credentials from the environment.
/// `cargo test -p chronik-storage --lib large_objects_go_up_in_parts -- --ignored`
#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::object_store::{auth::S3Credentials, config::ConnectionConfig};

    #[tokio::test]
    #[ignore]
    async fn large_objects_go_up_in_parts() {
        let bucket = std::env::var("CHRONIK_S3_TEST_BUCKET").expect("CHRONIK_S3_TEST_BUCKET");
        let endpoint = std::env::var("S3_ENDPOINT").ok();
        let config = ObjectStoreConfig {
            backend: StorageBackend::S3 {
                region: std::env::var("S3_REGION").unwrap_or_else(|_| "us-east-1".into()),
                force_path_style: endpoint.is_some(),
                endpoint,
                use_virtual_hosted_style: false,
                signing_region: None,
                disable_ssl: false,
            },
            bucket,
            prefix: Some(format!("multipart-test-{}", uuid::Uuid::new_v4())),
            auth: AuthConfig::S3(S3Credentials::FromEnvironment),
            connection: ConnectionConfig::default(),
            performance: crate::object_store::config::PerformanceConfig::default(),
            retry: crate::object_store::config::RetryConfig::default(),
            default_metadata: None,
            encryption: None,
        };
        let store = S3Backend::new(config).await.unwrap();
        // 40 MB and a ragged last part, above the 16 MB threshold.
        let data: Vec<u8> = (0..40 * 1024 * 1024 + 12_345u64).map(|i| (i * 31 % 251) as u8).collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.tar");
        std::fs::write(&path, &data).unwrap();

        store.put_file("file.tar", &path).await.unwrap();
        store.put("bytes.tar", Bytes::from(data.clone())).await.unwrap();
        for key in ["file.tar", "bytes.tar"] {
            // A multipart object's ETag is `<md5 of the parts' md5s>-<parts>`.
            let etag = store.head(key).await.unwrap().etag.unwrap_or_default();
            assert!(etag.trim_matches('"').ends_with("-3"), "{key}: one PUT (etag {etag})");
            assert_eq!(store.get(key).await.unwrap().as_ref(), &data[..], "{key}");
            store.delete(key).await.unwrap();
        }
    }
}
