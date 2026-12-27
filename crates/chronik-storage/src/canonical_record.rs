//! Canonical internal record format for Chronik Stream.
//!
//! This module defines the internal representation of Kafka records that:
//! 1. Preserves ALL fields from Kafka RecordBatch format v2
//! 2. Enables deterministic encoding back to Kafka wire format
//! 3. Guarantees CRC matching through precise round-trip conversion
//!
//! ## Design Principles
//!
//! - **Field Preservation:** Every Kafka field is stored exactly (no lossy transformations)
//! - **Deterministic Encoding:** `to_kafka_batch()` always produces identical bytes
//! - **Round-Trip Guarantee:** `decode(encode(x)) == x`
//!
//! ## Architecture
//!
//! ```text
//! Kafka Wire Format (from producer)
//!       ↓ from_kafka_batch()
//! CanonicalRecord (internal storage)
//!       ↓ to_kafka_batch()
//! Kafka Wire Format (to consumer, CRC matches!)
//! ```

use bytes::{Buf, BufMut, Bytes, BytesMut};
use chronik_common::{Error, Result};
// CRITICAL: Kafka uses CRC-32C (Castagnoli), not CRC-32 (IEEE)!
// Using wrong CRC causes kafka-python CRC validation failures
use crc32c::crc32c as calculate_crc32c;
use serde::{Deserialize, Serialize};
use std::io::{Cursor, Read};

/// Magic byte for RecordBatch format v2 (KIP-98)
const MAGIC_V2: i8 = 2;

/// Compression types supported by Kafka
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompressionType {
    None = 0,
    Gzip = 1,
    Snappy = 2,
    Lz4 = 3,
    Zstd = 4,
}

impl CompressionType {
    pub fn from_attributes(attributes: u16) -> Self {
        match attributes & 0x07 {
            0 => CompressionType::None,
            1 => CompressionType::Gzip,
            2 => CompressionType::Snappy,
            3 => CompressionType::Lz4,
            4 => CompressionType::Zstd,
            _ => CompressionType::None,
        }
    }

    pub fn to_attributes(self) -> u16 {
        self as u16
    }
}

/// Timestamp type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimestampType {
    CreateTime = 0,
    LogAppendTime = 1,
}

impl TimestampType {
    pub fn from_attributes(attributes: u16) -> Self {
        if (attributes & 0x08) != 0 {
            TimestampType::LogAppendTime
        } else {
            TimestampType::CreateTime
        }
    }

    pub fn to_attributes(self) -> u16 {
        match self {
            TimestampType::CreateTime => 0,
            TimestampType::LogAppendTime => 0x08,
        }
    }
}

/// Canonical internal record format that preserves all Kafka RecordBatch fields.
///
/// This is the single source of truth for record storage in Chronik Stream.
/// It can be deterministically encoded back to Kafka wire format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalRecord {
    // === Batch-level fields ===
    /// Base offset of this batch (first record's offset)
    pub base_offset: i64,

    /// Partition leader epoch
    pub partition_leader_epoch: i32,

    /// Producer ID (for idempotent/transactional producers)
    pub producer_id: i64,

    /// Producer epoch
    pub producer_epoch: i16,

    /// Base sequence number (for idempotent producers)
    pub base_sequence: i32,

    /// Whether this batch is transactional
    pub is_transactional: bool,

    /// Whether this is a control batch
    pub is_control: bool,

    /// Compression type used for this batch
    pub compression: CompressionType,

    /// Timestamp type (CreateTime vs LogAppendTime)
    pub timestamp_type: TimestampType,

    /// Base timestamp (for timestamp delta calculation)
    pub base_timestamp: i64,

    /// Maximum timestamp in this batch
    pub max_timestamp: i64,

    // === Record-level data ===
    /// Individual records in this batch
    pub records: Vec<CanonicalRecordEntry>,

    // === CRITICAL: Preserve original compressed bytes for byte-perfect round-trip ===
    /// Original compressed records section from wire format.
    ///
    /// **WHY THIS EXISTS:**
    /// Compression (especially gzip) is NON-DETERMINISTIC - compressing the same data
    /// twice produces DIFFERENT bytes (timestamps, OS flags, compression level variations).
    /// Java Kafka clients validate CRC, which is calculated over the ENTIRE batch including
    /// compressed bytes. If we decompress → re-compress, CRC changes and clients reject the batch.
    ///
    /// **SOLUTION:**
    /// When decoding from wire format (`from_kafka_batch()`), we preserve the ORIGINAL
    /// compressed bytes. When encoding back (`to_kafka_batch()`), we use these bytes
    /// INSTEAD of re-compressing, guaranteeing byte-perfect round-trip and CRC match.
    ///
    /// **WHEN IT'S NONE:**
    /// - Batches created from Tantivy segments (`from_entries()`)
    /// - Batches we synthesize ourselves (test fixtures, etc.)
    ///
    /// In these cases, `to_kafka_batch()` will compress normally.
    ///
    /// **SERIALIZATION:**
    /// This field IS included in bincode serialization (WAL V2), so the original bytes
    /// are preserved across WAL recovery.
    #[serde(with = "serde_bytes")]
    pub compressed_records_wire_bytes: Option<Vec<u8>>,

    // === v1 FORMAT PRESERVATION (Session 22 Fix) ===
    /// Original v1 MessageSet wire format (if source was v1).
    ///
    /// **WHY THIS EXISTS:**
    /// kafka-python sends v1 MessageSet format. Previously, we converted v1→v2 on ingress,
    /// which required re-encoding and broke CRC validation. Now we preserve the ENTIRE
    /// original v1 batch and return it unchanged to consumers.
    ///
    /// **WHEN IT'S SOME:**
    /// - Producer sent v1 MessageSet format
    /// - Contains the complete original v1 batch including offset, size, CRC, magic byte, etc.
    ///
    /// **WHEN IT'S NONE:**
    /// - Producer sent v2 RecordBatch format (use original_v2_wire_format instead)
    /// - Batch created internally (encode as v2)
    ///
    /// **USAGE:**
    /// In `to_kafka_batch()`, if this is Some, return these bytes unchanged (preserves CRC).
    /// Otherwise, check original_v2_wire_format or encode as v2 RecordBatch.
    #[serde(with = "serde_bytes")]
    pub original_v1_wire_format: Option<Vec<u8>>,

    // === v2 FORMAT PRESERVATION (Session 25 Fix - Java Client CRC) ===
    /// Original v2 RecordBatch wire format (if source was v2).
    ///
    /// **WHY THIS EXISTS:**
    /// Java Kafka clients validate CRC over the ENTIRE RecordBatch (header + compressed payload).
    /// When we reconstruct batches using to_kafka_batch(), even with preserved compressed_records_wire_bytes,
    /// the CRC recalculation can differ due to header field variations. To guarantee byte-perfect
    /// CRC preservation, we must store the FULL original v2 wire bytes.
    ///
    /// **WHEN IT'S SOME:**
    /// - Producer sent v2 RecordBatch format
    /// - Contains the complete original v2 batch (61-byte header + compressed payload)
    ///
    /// **WHEN IT'S NONE:**
    /// - Producer sent v1 MessageSet format (use original_v1_wire_format instead)
    /// - Batch created internally (encode as v2)
    ///
    /// **USAGE:**
    /// In `to_kafka_batch()`, check this FIRST. If Some, return these bytes unchanged (preserves CRC).
    /// Otherwise, encode as v2 RecordBatch.
    #[serde(with = "serde_bytes")]
    pub original_v2_wire_format: Option<Vec<u8>>,
}

/// Individual record entry within a CanonicalRecord batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalRecordEntry {
    /// Absolute offset of this record
    pub offset: i64,

    /// Absolute timestamp of this record
    pub timestamp: i64,

    /// Record key (optional)
    #[serde(with = "serde_bytes")]
    pub key: Option<Vec<u8>>,

    /// Record value (optional, but usually present)
    #[serde(with = "serde_bytes")]
    pub value: Option<Vec<u8>>,

    /// Record headers (key-value pairs)
    pub headers: Vec<RecordHeader>,

    /// Record-level attributes (usually 0)
    pub attributes: i8,
}

/// Record header (key-value pair)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordHeader {
    /// Header key
    pub key: String,

    /// Header value (optional)
    #[serde(with = "serde_bytes")]
    pub value: Option<Vec<u8>>,
}

impl CanonicalRecord {
    /// Get the minimum offset in this batch (same as base_offset)
    pub fn min_offset(&self) -> i64 {
        self.base_offset
    }

    /// Get the maximum offset in this batch (last record's offset)
    pub fn last_offset(&self) -> i64 {
        self.records.last()
            .map(|r| r.offset)
            .unwrap_or(self.base_offset)
    }

    /// Get the minimum timestamp in this batch (base_timestamp)
    pub fn min_timestamp(&self) -> i64 {
        self.base_timestamp
    }

    /// Reconstruct a CanonicalRecord from individual CanonicalRecordEntries.
    ///
    /// This is used when reading from Tantivy segments, which store individual
    /// entries rather than full batches. The batch-level metadata is reconstructed
    /// from the entries and provided defaults.
    ///
    /// # Arguments
    ///
    /// * `entries` - Individual record entries (must not be empty)
    /// * `compression` - Compression type for the batch (default: None)
    /// * `timestamp_type` - Timestamp type (default: CreateTime)
    ///
    /// # Returns
    ///
    /// A CanonicalRecord that can be encoded to Kafka wire format.
    ///
    /// # Errors
    ///
    /// Returns an error if entries is empty.
    pub fn from_entries(
        entries: Vec<CanonicalRecordEntry>,
        compression: CompressionType,
        timestamp_type: TimestampType,
    ) -> Result<Self> {
        if entries.is_empty() {
            return Err(Error::Internal(
                "Cannot create CanonicalRecord from empty entries".into(),
            ));
        }

        // Calculate batch-level metadata from entries
        let base_offset = entries[0].offset;
        let mut min_timestamp = i64::MAX;
        let mut max_timestamp = i64::MIN;

        for entry in &entries {
            min_timestamp = min_timestamp.min(entry.timestamp);
            max_timestamp = max_timestamp.max(entry.timestamp);
        }

        // Use defaults for batch-level fields not stored in individual entries
        // These values are typical for non-transactional, non-idempotent producers
        Ok(CanonicalRecord {
            base_offset,
            partition_leader_epoch: -1, // Unknown when reconstructing
            producer_id: -1,            // Not transactional
            producer_epoch: -1,
            base_sequence: -1,
            is_transactional: false,
            is_control: false,
            compression,
            timestamp_type,
            base_timestamp: min_timestamp,
            max_timestamp,
            records: entries,
            compressed_records_wire_bytes: None, // Created from entries, no original bytes
            original_v1_wire_format: None, // Created from entries, not from wire format
            original_v2_wire_format: None, // Created from entries, not from wire format
        })
    }

    /// Decode a Kafka RecordBatch from wire format to CanonicalRecord.
    ///
    /// This handles ALL Kafka formats: v0 (legacy), v1 (legacy with timestamps), v2 (modern).
    /// Legacy formats are automatically converted to v2 internally.
    ///
    /// # Arguments
    ///
    /// * `wire_bytes` - Raw Kafka RecordBatch in wire format (any version)
    ///
    /// # Returns
    ///
    /// A `CanonicalRecord` that can be deterministically re-encoded.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Wire format is malformed
    /// - Compression is not supported
    /// - CRC validation fails
    pub fn from_kafka_batch(wire_bytes: &[u8]) -> Result<Self> {
        // Use KafkaRecordBatch::decode() which handles v0, v1, v2 formats
        use crate::kafka_records::KafkaRecordBatch;

        // CRITICAL (Session 22 Fix): Detect v1 format BEFORE decoding
        // If v1, we need to preserve the ENTIRE original wire format (not just compressed records)
        let is_v1_format = if wire_bytes.len() >= 17 {
            // v1 MessageSet format: offset(8) + size(4) + CRC(4) + magic(1)
            // Check magic byte at position 16 (0-indexed: 8+4+4 = 16)
            let magic = wire_bytes[16] as i8;
            magic == 1 || magic == 0  // v0 or v1
        } else {
            false
        };

        let (kafka_batch, bytes_consumed) = KafkaRecordBatch::decode(wire_bytes)?;

        // Convert to CanonicalRecord
        let mut canonical = Self::from_kafka_record_batch(kafka_batch)?;

        // CRITICAL (Session 25 Fix - Java Client CRC): Preserve FULL original wire bytes
        // For v1: preserve entire MessageSet (already had this)
        // For v2: preserve entire RecordBatch (NEW - fixes Java client CRC validation)
        if is_v1_format {
            tracing::trace!("V1→DETECTED: Preserving {} bytes of original v1 MessageSet wire format", bytes_consumed);
            canonical.original_v1_wire_format = Some(wire_bytes[..bytes_consumed].to_vec());
        } else {
            // v2 RecordBatch - preserve FULL batch (header + compressed payload)
            tracing::trace!("V2→DETECTED: Preserving {} bytes of original v2 RecordBatch wire format", bytes_consumed);
            canonical.original_v2_wire_format = Some(wire_bytes[..bytes_consumed].to_vec());
        }

        Ok(canonical)
    }

    /// What the WAL stores for this batch: the v2 wire batch alone when there
    /// is one ([`chronik_wal::WAL_FLAG_KAFKA_BATCH`]), a bincode
    /// `CanonicalRecord` otherwise. v0/v1 MessageSets keep the bincode form:
    /// Fetch rewrites their inner offsets, so their stored bytes are not what
    /// is served. Batches built in memory have no wire bytes.
    pub fn to_wal_payload(&self) -> Result<chronik_wal::WalPayload> {
        match &self.original_v2_wire_format {
            Some(wire) => Ok(chronik_wal::WalPayload::kafka_batch(wire.clone())),
            None => bincode::serialize(self)
                .map(chronik_wal::WalPayload::from)
                .map_err(|e| Error::Serialization(format!("CanonicalRecord: {e}"))),
        }
    }

    /// Read a V2 WAL payload written by [`Self::to_wal_payload`] or by any
    /// earlier release (bincode, `flags` 0).
    pub fn from_wal_payload(flags: u8, data: &[u8]) -> Result<Self> {
        if flags & chronik_wal::WAL_FLAG_KAFKA_BATCH != 0 {
            Self::from_kafka_batch(data)
        } else {
            bincode::deserialize(data)
                .map_err(|e| Error::Serialization(format!("CanonicalRecord: {e}")))
        }
    }

    /// The partition leader epoch of a V2 WAL payload. A Kafka batch carries it
    /// at bytes 12..16 of its header, so it is read without decoding the batch.
    pub fn wal_payload_leader_epoch(flags: u8, data: &[u8]) -> Result<i32> {
        if flags & chronik_wal::WAL_FLAG_KAFKA_BATCH != 0 {
            data.get(12..16)
                .map(|b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                .ok_or_else(|| Error::Serialization(format!("Kafka batch of {} bytes", data.len())))
        } else {
            Self::from_wal_payload(flags, data).map(|c| c.partition_leader_epoch)
        }
    }

    /// The SQL hot buffer's decoder of WAL payloads (see
    /// [`chronik_columnar::WalBatchDecoder`]).
    pub fn hot_buffer_decoder() -> chronik_columnar::WalBatchDecoder {
        std::sync::Arc::new(|flags, data, row| Ok(Self::visit_rows(flags, data, row)?))
    }

    /// Hand each record of a WAL payload to `row`, in the payload's own bytes
    /// where it is a v2 batch, as nearly all are. [`Self::from_wal_payload`]
    /// copies a batch several times over: decoding the hot buffer's records
    /// with it was a third of a busy broker's CPU.
    fn visit_rows(flags: u8, data: &[u8], row: &mut dyn FnMut(chronik_columnar::WalRow<'_>)) -> Result<()> {
        const HEADER: usize = 61;
        let v2 = flags & chronik_wal::WAL_FLAG_KAFKA_BATCH != 0 && data.len() >= HEADER && data[16] == MAGIC_V2 as u8;
        if !v2 {
            let batch = Self::from_wal_payload(flags, data)?;
            for e in &batch.records {
                row(chronik_columnar::WalRow {
                    offset: e.offset,
                    timestamp_ms: e.timestamp,
                    timestamp_type: batch.timestamp_type as i8,
                    key: e.key.as_deref(),
                    value: e.value.as_deref(),
                });
            }
            return Ok(());
        }
        let field = |at: usize| -> i64 { i64::from_be_bytes(data[at..at + 8].try_into().unwrap_or_default()) };
        let (base_offset, base_timestamp) = (field(0), field(27));
        let attributes = u16::from_be_bytes([data[21], data[22]]);
        let length = i32::from_be_bytes([data[8], data[9], data[10], data[11]]);
        let count = i32::from_be_bytes([data[57], data[58], data[59], data[60]]);
        let end = usize::try_from(length).ok().map(|l| l + 12).filter(|e| (HEADER..=data.len()).contains(e));
        let stored = &data[HEADER..end.ok_or_else(|| Error::Protocol("record batch shorter than its length".into()))?];
        let compression = crate::kafka_records::CompressionType::from_attributes(attributes);
        let plain = match compression {
            crate::kafka_records::CompressionType::None => std::borrow::Cow::Borrowed(stored),
            _ => std::borrow::Cow::Owned(crate::kafka_records::decompress_payload(compression, stored.to_vec(), false)?),
        };
        let timestamp_type = TimestampType::from_attributes(attributes) as i8;
        let mut cursor = Cursor::new(plain.as_ref());
        let mut read = 0;
        while (count < 0 || read < count) && (cursor.position() as usize) < plain.len() {
            let size = read_varint(&mut cursor)?;
            let start = cursor.position() as usize;
            let next = usize::try_from(size)
                .ok()
                .and_then(|s| start.checked_add(s))
                .filter(|&n| n <= plain.len())
                .ok_or_else(|| Error::Protocol("record runs past its batch".into()))?;
            cursor.set_position(start as u64 + 1); // attributes: none defined
            let timestamp_delta = read_varlong(&mut cursor)?;
            let offset_delta = read_varint(&mut cursor)?;
            let mut bytes = || -> Result<Option<&[u8]>> {
                let Ok(len) = usize::try_from(read_varint(&mut cursor)?) else { return Ok(None) };
                let from = cursor.position() as usize;
                let taken = plain
                    .get(from..from.saturating_add(len))
                    .ok_or_else(|| Error::Protocol("record field runs past its batch".into()))?;
                cursor.set_position((from + len) as u64);
                Ok(Some(taken))
            };
            let key = bytes()?;
            let value = bytes()?;
            row(chronik_columnar::WalRow {
                offset: base_offset + i64::from(offset_delta),
                timestamp_ms: base_timestamp + timestamp_delta,
                timestamp_type,
                key,
                value,
            });
            cursor.set_position(next as u64); // past the headers
            read += 1;
        }
        Ok(())
    }

    /// Convert KafkaRecordBatch to CanonicalRecord (internal helper).
    ///
    /// This is used by from_kafka_batch() after KafkaRecordBatch::decode() has
    /// handled format detection and conversion.
    ///
    /// CRITICAL: This method also preserves the original compressed records bytes
    /// to enable byte-perfect round-trip encoding.
    fn from_kafka_record_batch(batch: crate::kafka_records::KafkaRecordBatch) -> Result<Self> {
        // Extract batch-level fields from header
        let base_offset = batch.header.base_offset;
        let partition_leader_epoch = batch.header.partition_leader_epoch;
        let producer_id = batch.header.producer_id;
        let producer_epoch = batch.header.producer_epoch;
        let base_sequence = batch.header.base_sequence;

        // Extract flags from attributes
        let is_transactional = (batch.header.attributes & 0x10) != 0;
        let is_control = (batch.header.attributes & 0x20) != 0;
        let compression = CompressionType::from_attributes(batch.header.attributes);
        let timestamp_type = TimestampType::from_attributes(batch.header.attributes);

        let base_timestamp = batch.header.base_timestamp;
        let max_timestamp = batch.header.max_timestamp;

        // CRITICAL: Preserve original records bytes for ALL batches (compressed or not)
        // CRC validation covers the records section regardless of compression
        // This is stored in KafkaRecordBatch.compressed_records_data after decoding
        tracing::trace!("CANONICAL_RECORD→DEBUG: batch.compressed_records_data is_some={}, len={}",
                  batch.compressed_records_data.is_some(),
                  batch.compressed_records_data.as_ref().map(|b| b.len()).unwrap_or(0));

        let compressed_records_wire_bytes = batch.compressed_records_data.map(|bytes| bytes.to_vec());

        tracing::trace!("CANONICAL_RECORD→DEBUG: After .map(), compressed_records_wire_bytes is_some={}, len={}",
                  compressed_records_wire_bytes.is_some(),
                  compressed_records_wire_bytes.as_ref().map(|b| b.len()).unwrap_or(0));

        // Convert records
        let mut entries = Vec::with_capacity(batch.records.len());
        for record in batch.records {
            entries.push(CanonicalRecordEntry {
                offset: base_offset + record.offset_delta as i64,
                timestamp: base_timestamp + record.timestamp_delta,
                key: record.key.map(|b| b.to_vec()),
                value: record.value.map(|b| b.to_vec()),
                headers: record.headers.iter().map(|h| RecordHeader {
                    key: h.key.clone(),
                    value: h.value.as_ref().map(|v| v.to_vec()),
                }).collect(),
                attributes: record.attributes,
            });
        }

        Ok(CanonicalRecord {
            base_offset,
            partition_leader_epoch,
            producer_id,
            producer_epoch,
            base_sequence,
            is_transactional,
            is_control,
            compression,
            timestamp_type,
            base_timestamp,
            max_timestamp,
            records: entries,
            compressed_records_wire_bytes,
            original_v1_wire_format: None,  // Set later in from_kafka_batch() if v1 detected
            original_v2_wire_format: None,  // Set later in from_kafka_batch() if v2 detected
        })
    }

    /// OLD IMPLEMENTATION PRESERVED BELOW FOR REFERENCE (v1.3.36)
    /// This is the direct v2-only parsing that we replaced with the more flexible approach above.
    #[allow(dead_code)]
    fn from_kafka_batch_v2_only(wire_bytes: &[u8]) -> Result<Self> {
        if wire_bytes.len() < 61 {
            return Err(Error::Protocol(
                "RecordBatch too small (minimum 61 bytes)".into(),
            ));
        }

        let mut cursor = Cursor::new(wire_bytes);

        // Parse batch header (61 bytes total)
        let base_offset = cursor.get_i64();
        let batch_length = cursor.get_i32();
        let partition_leader_epoch = cursor.get_i32();
        let magic = cursor.get_i8();

        if magic != MAGIC_V2 {
            return Err(Error::Protocol(format!(
                "Unsupported magic byte: {} (expected {})",
                magic, MAGIC_V2
            )));
        }

        let crc = cursor.get_u32_le(); // CRC is little-endian
        let attributes = cursor.get_u16();
        let _last_offset_delta = cursor.get_i32();
        let base_timestamp = cursor.get_i64();
        let max_timestamp = cursor.get_i64();
        let producer_id = cursor.get_i64();
        let producer_epoch = cursor.get_i16();
        let base_sequence = cursor.get_i32();
        let records_count = cursor.get_i32();

        // Verify CRC (optional but recommended)
        // CRC is calculated over everything from partition_leader_epoch onwards
        let crc_start = 12; // After base_offset (8) + batch_length (4)
        let crc_data_end = 12 + batch_length as usize;
        if crc_data_end > wire_bytes.len() {
            return Err(Error::Protocol("Batch length exceeds available data".into()));
        }
        let crc_data = &wire_bytes[crc_start..crc_data_end];

        // Compute expected CRC (zero out CRC field first)
        let mut crc_check_data = crc_data.to_vec();
        // CRC field is at offset 4-7 (after partition_leader_epoch and magic)
        crc_check_data[4..8].copy_from_slice(&[0, 0, 0, 0]);
        let computed_crc = calculate_crc32(&crc_check_data);

        if crc != computed_crc {
            tracing::warn!(
                "CRC mismatch: expected {}, got {} (will proceed but data may be corrupt)",
                crc,
                computed_crc
            );
        }

        // Extract attribute flags
        let compression = CompressionType::from_attributes(attributes);
        let timestamp_type = TimestampType::from_attributes(attributes);
        let is_transactional = (attributes & 0x10) != 0;
        let is_control = (attributes & 0x20) != 0;

        // Read records section
        let records_start = cursor.position() as usize;
        let records_end = crc_data_end;
        let records_data = &wire_bytes[records_start..records_end];

        // Decompress if needed
        let uncompressed_records = decompress_records(records_data, compression)?;

        // Parse individual records
        let records = parse_records(
            &uncompressed_records,
            base_offset,
            base_timestamp,
            records_count as usize,
        )?;

        Ok(CanonicalRecord {
            base_offset,
            partition_leader_epoch,
            producer_id,
            producer_epoch,
            base_sequence,
            is_transactional,
            is_control,
            compression,
            timestamp_type,
            base_timestamp,
            max_timestamp,
            records,
            compressed_records_wire_bytes: None, // Old implementation, doesn't preserve
            original_v1_wire_format: None, // Old implementation path
            original_v2_wire_format: None, // Old implementation path
        })
    }

    /// Encode this CanonicalRecord back to Kafka wire format.
    ///
    /// This is deterministic: calling this method multiple times on the same
    /// CanonicalRecord will produce identical bytes (including CRC).
    ///
    /// # Returns
    ///
    /// Raw Kafka RecordBatch bytes ready to send to Kafka clients.
    ///
    /// # Errors
    ///
    /// Returns an error if encoding fails (compression error, etc.)
    pub fn to_kafka_batch(&self) -> Result<Bytes> {
        // CRITICAL (Session 25 Fix - Java Client CRC): If we have original v2 wire format, return it!
        // v2 RecordBatch CRC is calculated over the ENTIRE batch (header + compressed payload).
        // We MUST return the original bytes to guarantee CRC matches what Java clients expect.
        if let Some(ref v2_bytes) = self.original_v2_wire_format {
            return Ok(Bytes::from(v2_bytes.clone()));
        }

        // CRITICAL (Session 23 Fix): If we have original v1 wire format, update offsets and return!
        // v1 MessageSet format: offset (8 bytes) + size (4) + CRC (4) + magic (1) + ...
        // The CRC covers bytes STARTING FROM magic byte (position 17), NOT the offset field!
        // So we can update the offset field without invalidating the CRC.
        if let Some(ref v1_bytes) = self.original_v1_wire_format {
            let updated_v1 = self.update_v1_messageset_offsets(v1_bytes)?;
            tracing::trace!("V1→PRESERVED: Returning v1 MessageSet with updated offsets ({} bytes, {} records)",
                updated_v1.len(), self.records.len());
            return Ok(Bytes::from(updated_v1));
        }

        let mut buf = BytesMut::new();

        // Write base offset and reserve space for batch length
        buf.put_i64(self.base_offset);
        let batch_length_pos = buf.len();
        buf.put_i32(0); // Placeholder for batch length

        // Start of CRC calculation region
        let crc_start = buf.len();

        // Write header fields
        buf.put_i32(self.partition_leader_epoch);
        buf.put_i8(MAGIC_V2);

        // Reserve space for CRC
        let crc_pos = buf.len();
        buf.put_u32_le(0); // Placeholder for CRC (little-endian)

        // Write attributes
        let mut attributes = self.compression.to_attributes();
        attributes |= self.timestamp_type.to_attributes();
        if self.is_transactional {
            attributes |= 0x10;
        }
        if self.is_control {
            attributes |= 0x20;
        }
        buf.put_u16(attributes);

        // Write last_offset_delta: the last record's offset from the base.
        // It was the record count less one, which is that only when offsets
        // have no gaps; a batch rebuilt from archived records can have them
        // (aborted records are not archived), and a consumer takes the next
        // fetch offset from it.
        let last_offset_delta = match self.records.last() {
            Some(last) => (last.offset - self.base_offset) as i32,
            None => 0,
        };
        buf.put_i32(last_offset_delta);

        // Write timestamps
        buf.put_i64(self.base_timestamp);
        buf.put_i64(self.max_timestamp);

        // Write producer info
        buf.put_i64(self.producer_id);
        buf.put_i16(self.producer_epoch);
        buf.put_i32(self.base_sequence);

        // Write record count
        buf.put_i32(self.records.len() as i32);

        // CRITICAL: Use preserved compressed bytes if available, otherwise encode+compress
        // This ensures byte-perfect round-trip and CRC validation for Java clients
        if let Some(ref original_compressed) = self.compressed_records_wire_bytes {
            // Use ORIGINAL compressed bytes from producer (byte-perfect!)
            buf.extend_from_slice(original_compressed);
        } else {
            // No original bytes (batch created from entries or new batch)
            // Encode and compress normally
            let records_data = encode_records(&self.records, self.base_offset, self.base_timestamp)?;
            let compressed_records = compress_records(&records_data, self.compression)?;
            buf.extend_from_slice(&compressed_records);
        }

        // Calculate and write batch length
        let batch_length = (buf.len() - batch_length_pos - 4) as i32;
        buf[batch_length_pos..batch_length_pos + 4].copy_from_slice(&batch_length.to_be_bytes());

        // Calculate and write CRC (CRITICAL for matching original)
        // Zero out CRC field first
        buf[crc_pos..crc_pos + 4].copy_from_slice(&[0, 0, 0, 0]);

        // Kafka's CRC-32C covers from ATTRIBUTES (immediately after the CRC field,
        // offset 21 = crc_pos + 4) to the end — NOT from partition_leader_epoch.
        // The old `crc_start` (offset 12) was self-consistent with this crate's
        // non-validating decoder but non-spec, so any batch reconstructed here (a
        // transactional data batch or a control marker whose original wire bytes
        // weren't preserved) was rejected as corrupt by real Kafka clients. This is
        // the twin of the fix in KafkaRecordBatch::encode(); the two must agree.
        let _ = crc_start; // superseded by the spec-correct range below
        let crc_data = &buf[crc_pos + 4..];
        let crc = calculate_crc32(crc_data);

        // Write CRC as little-endian (Kafka protocol requirement)
        buf[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_be_bytes());

        Ok(buf.freeze())
    }

    /// Update batch header fields WITHOUT decompressing/recompressing records.
    ///
    /// This is CRITICAL for Java Kafka client CRC validation. When we assign new offsets,
    /// we must NOT re-compress the records section, as compression is non-deterministic
    /// and will produce different bytes even with identical input, breaking CRC validation.
    ///
    /// This method:
    /// 1. Parses ONLY the header to extract current base_offset and metadata
    /// 2. Updates base_offset to the new assigned value
    /// 3. Recalculates last_offset_delta and max_timestamp if needed
    /// 4. Keeps the compressed records section BYTE-IDENTICAL to the original
    /// 5. Recalculates CRC over (updated header + original compressed records)
    ///
    /// # Arguments
    ///
    /// * `wire_bytes` - Original Kafka RecordBatch wire format bytes
    /// * `new_base_offset` - The new base offset to assign
    ///
    /// # Returns
    ///
    /// Updated RecordBatch bytes with correct CRC for the new offset
    ///
    /// # Errors
    ///
    /// Returns an error if wire format is malformed
    pub fn update_header_preserve_records(
        wire_bytes: &[u8],
        new_base_offset: i64,
    ) -> Result<Bytes> {
        if wire_bytes.len() < 61 {
            return Err(Error::Protocol(
                "RecordBatch too small (minimum 61 bytes)".into(),
            ));
        }

        let mut cursor = Cursor::new(wire_bytes);

        // Parse header
        let _original_base_offset = cursor.get_i64();
        let batch_length = cursor.get_i32();
        let partition_leader_epoch = cursor.get_i32();
        let magic = cursor.get_i8();

        if magic != MAGIC_V2 {
            return Err(Error::Protocol(format!(
                "Unsupported magic byte: {} (expected {})",
                magic, MAGIC_V2
            )));
        }

        let _original_crc = cursor.get_u32_le();
        let attributes = cursor.get_u16();
        let last_offset_delta = cursor.get_i32();
        let base_timestamp = cursor.get_i64();
        let max_timestamp = cursor.get_i64();
        let producer_id = cursor.get_i64();
        let producer_epoch = cursor.get_i16();
        let base_sequence = cursor.get_i32();
        let records_count = cursor.get_i32();

        // Extract the original compressed records section (unchanged)
        let records_start = cursor.position() as usize;
        let records_end = 12 + batch_length as usize; // After base_offset (8) + batch_length (4)
        if records_end > wire_bytes.len() {
            return Err(Error::Protocol("Batch length exceeds available data".into()));
        }
        let original_records = &wire_bytes[records_start..records_end];

        // Build new header with updated base_offset
        let mut buf = BytesMut::new();

        // Write base offset (UPDATED)
        buf.put_i64(new_base_offset);

        // Write batch length (same as original)
        buf.put_i32(batch_length);

        // Start of CRC calculation region
        let crc_start = buf.len();

        // Write header fields
        buf.put_i32(partition_leader_epoch);
        buf.put_i8(magic);

        // Reserve space for CRC
        let crc_pos = buf.len();
        buf.put_u32_le(0); // Placeholder

        // Write attributes (unchanged)
        buf.put_u16(attributes);

        // Write last_offset_delta (unchanged - still relative to base_offset)
        buf.put_i32(last_offset_delta);

        // Write timestamps (unchanged)
        buf.put_i64(base_timestamp);
        buf.put_i64(max_timestamp);

        // Write producer info (unchanged)
        buf.put_i64(producer_id);
        buf.put_i16(producer_epoch);
        buf.put_i32(base_sequence);

        // Write record count (unchanged)
        buf.put_i32(records_count);

        // Append ORIGINAL compressed records (BYTE-IDENTICAL to input)
        buf.extend_from_slice(original_records);

        // Calculate and write CRC
        // Zero out CRC field first
        buf[crc_pos..crc_pos + 4].copy_from_slice(&[0, 0, 0, 0]);

        // CRC is calculated over everything from partition_leader_epoch to end
        let crc_data = &buf[crc_start..];
        let crc = calculate_crc32(crc_data);

        // Write CRC as little-endian
        buf[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_le_bytes());

        Ok(buf.freeze())
    }

    /// Recalculate all record offsets based on base_offset (for v1 MessageSets after offset assignment).
    ///
    /// CRITICAL (Session 24 Fix): When v1 MessageSets are decoded, if only the first message's offset
    /// was updated in the wire bytes (produce_handler.rs:1157), the subsequent messages still have
    /// their original offsets (1, 2, 3, ...). This causes offset_delta calculations to be wrong
    /// (offset - base_offset = 1 - 100 = -99), resulting in incorrect final offsets.
    ///
    /// This method fixes the record offsets to be sequential starting from base_offset.
    ///
    /// Example:
    /// - Before: base_offset=100, records=[100, 1, 2, 3, ..., 99] (WRONG!)
    /// - After: base_offset=100, records=[100, 101, 102, 103, ..., 199] (CORRECT!)
    pub fn recalculate_record_offsets(&mut self) {
        for (i, record) in self.records.iter_mut().enumerate() {
            record.offset = self.base_offset + i as i64;
        }
    }

    /// Update offsets in v1 MessageSet format without breaking CRC.
    ///
    /// CRITICAL (Session 23 Fix): In v1 MessageSet, each message has:
    /// - offset (8 bytes) - NOT covered by CRC!
    /// - size (4 bytes) - NOT covered by CRC!
    /// - CRC (4 bytes) - CRC itself
    /// - magic (1 byte) - CRC starts HERE (byte 17)
    /// - ...rest of message...
    ///
    /// So we can update the offset field (first 8 bytes) of each message
    /// without invalidating the CRC. This is how Apache Kafka does it!
    ///
    /// # Arguments
    ///
    /// * `v1_bytes` - Original v1 MessageSet wire bytes
    ///
    /// # Returns
    ///
    /// Updated v1 MessageSet with offsets matching self.records[].offset values
    fn update_v1_messageset_offsets(&self, v1_bytes: &[u8]) -> Result<Vec<u8>> {
        

        let mut updated = v1_bytes.to_vec();
        let mut cursor_pos = 0;
        let mut record_index = 0;

        // Iterate through v1 MessageSet and update each message's offset field
        while cursor_pos + 17 < updated.len() && record_index < self.records.len() {
            // v1 Message structure:
            // offset (8 bytes, big-endian)
            // size (4 bytes, big-endian)
            // CRC (4 bytes)
            // magic (1 byte)
            // ...

            // Read message size to know where next message starts
            let size_bytes = &updated[cursor_pos + 8..cursor_pos + 12];
            let message_size = i32::from_be_bytes([
                size_bytes[0],
                size_bytes[1],
                size_bytes[2],
                size_bytes[3],
            ]);

            if message_size <= 0 || message_size > 10_000_000 {
                // Invalid message size, stop
                break;
            }

            // Check if magic byte is 0x01 (v1) or 0x00 (v0)
            let magic_offset = cursor_pos + 16;
            if magic_offset >= updated.len() {
                break;
            }

            let magic = updated[magic_offset];
            if magic != 0x01 && magic != 0x00 {
                // Not a valid v1/v0 message, stop
                break;
            }

            // Update offset field (first 8 bytes of message)
            // CRITICAL: This does NOT affect CRC because CRC starts at byte 17 (magic byte)!
            let new_offset = self.records[record_index].offset;
            let offset_bytes = new_offset.to_be_bytes();
            updated[cursor_pos..cursor_pos + 8].copy_from_slice(&offset_bytes);

            tracing::trace!("V1→OFFSET_UPDATE: Message {} at pos {} updated to offset {}",
                record_index, cursor_pos, new_offset);

            // Move to next message: current position + 12 (offset + size fields) + message_size
            cursor_pos += 12 + message_size as usize;
            record_index += 1;
        }

        if record_index != self.records.len() {
            tracing::trace!("V1→WARNING: Expected {} records but updated {} offsets",
                self.records.len(), record_index);
        }

        Ok(updated)
    }

    /// Estimate the size of this record in bytes (for buffer management)
    pub fn estimated_size(&self) -> usize {
        let mut size = 61; // Header size
        for record in &self.records {
            size += 10; // Record overhead (length, attributes, deltas)
            size += record.key.as_ref().map(|k| k.len()).unwrap_or(0);
            size += record.value.as_ref().map(|v| v.len()).unwrap_or(0);
            size += record
                .headers
                .iter()
                .map(|h| h.key.len() + h.value.as_ref().map(|v| v.len()).unwrap_or(0))
                .sum::<usize>();
        }
        size
    }
}

/// Calculate CRC-32C (Castagnoli) checksum as used by Kafka.
///
/// Uses the crc32fast library which implements the Castagnoli polynomial (0x1EDC6F41).
/// Calculate CRC-32C (Castagnoli) checksum for Kafka RecordBatch.
/// CRITICAL: Kafka uses CRC-32C, not CRC-32 (IEEE)!
fn calculate_crc32(data: &[u8]) -> u32 {
    calculate_crc32c(data)
}

/// Decompress record data (the codec shared with `kafka_records`).
fn decompress_records(data: &[u8], compression: CompressionType) -> Result<Vec<u8>> {
    crate::kafka_records::decompress_payload(wire_codec(compression), data.to_vec(), false)
}

/// Compress record data as Kafka clients read it.
fn compress_records(data: &[u8], compression: CompressionType) -> Result<Vec<u8>> {
    crate::kafka_records::compress_payload(wire_codec(compression), data.to_vec())
}

fn wire_codec(compression: CompressionType) -> crate::kafka_records::CompressionType {
    crate::kafka_records::CompressionType::from_id(compression as u8)
}

/// Parse individual records from uncompressed record data.
fn parse_records(
    data: &[u8],
    base_offset: i64,
    base_timestamp: i64,
    expected_count: usize,
) -> Result<Vec<CanonicalRecordEntry>> {
    let mut records = Vec::with_capacity(expected_count);
    let mut cursor = Cursor::new(data);

    while cursor.position() < data.len() as u64 {
        // Varint length
        let length = read_varint(&mut cursor)?;
        if length < 0 {
            break; // End of records
        }

        // Read record fields
        let attributes = cursor.get_i8();
        let timestamp_delta = read_varlong(&mut cursor)?;
        let offset_delta = read_varint(&mut cursor)?;

        // Key
        let key_length = read_varint(&mut cursor)?;
        let key = if key_length >= 0 {
            let mut key_bytes = vec![0u8; key_length as usize];
            cursor
                .read_exact(&mut key_bytes)
                .map_err(|e| Error::Protocol(format!("Failed to read key: {}", e)))?;
            Some(key_bytes)
        } else {
            None
        };

        // Value
        let value_length = read_varint(&mut cursor)?;
        let value = if value_length >= 0 {
            let mut value_bytes = vec![0u8; value_length as usize];
            cursor
                .read_exact(&mut value_bytes)
                .map_err(|e| Error::Protocol(format!("Failed to read value: {}", e)))?;
            Some(value_bytes)
        } else {
            None
        };

        // Headers
        let header_count = read_varint(&mut cursor)?;
        let mut headers = Vec::with_capacity(header_count as usize);
        for _ in 0..header_count {
            let key_length = read_varint(&mut cursor)?;
            let mut key_bytes = vec![0u8; key_length as usize];
            cursor
                .read_exact(&mut key_bytes)
                .map_err(|e| Error::Protocol(format!("Failed to read header key: {}", e)))?;
            let key = String::from_utf8(key_bytes)
                .map_err(|e| Error::Protocol(format!("Invalid header key UTF-8: {}", e)))?;

            let value_length = read_varint(&mut cursor)?;
            let value = if value_length >= 0 {
                let mut value_bytes = vec![0u8; value_length as usize];
                cursor.read_exact(&mut value_bytes).map_err(|e| {
                    Error::Protocol(format!("Failed to read header value: {}", e))
                })?;
                Some(value_bytes)
            } else {
                None
            };

            headers.push(RecordHeader { key, value });
        }

        // Calculate absolute offset and timestamp
        let offset = base_offset + offset_delta as i64;
        let timestamp = base_timestamp + timestamp_delta;

        records.push(CanonicalRecordEntry {
            offset,
            timestamp,
            key,
            value,
            headers,
            attributes,
        });
    }

    Ok(records)
}

/// Encode records back to wire format.
fn encode_records(
    records: &[CanonicalRecordEntry],
    base_offset: i64,
    base_timestamp: i64,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();

    for record in records {
        // Calculate deltas
        let offset_delta = (record.offset - base_offset) as i32;
        let timestamp_delta = record.timestamp - base_timestamp;

        // CRITICAL FIX: Build record in separate buffer first, then write length + data
        // This avoids the splice() bug where variable-length varint encoding could
        // shift bytes and corrupt the CRC.
        let mut record_buf = Vec::new();

        // Attributes
        record_buf.push(record.attributes as u8);

        // Timestamp delta
        write_varlong(&mut record_buf, timestamp_delta);

        // Offset delta
        write_varint(&mut record_buf, offset_delta);

        // Key
        if let Some(ref key) = record.key {
            write_varint(&mut record_buf, key.len() as i32);
            record_buf.extend_from_slice(key);
        } else {
            write_varint(&mut record_buf, -1);
        }

        // Value
        if let Some(ref value) = record.value {
            write_varint(&mut record_buf, value.len() as i32);
            record_buf.extend_from_slice(value);
        } else {
            write_varint(&mut record_buf, -1);
        }

        // Headers
        write_varint(&mut record_buf, record.headers.len() as i32);
        for header in &record.headers {
            write_varint(&mut record_buf, header.key.len() as i32);
            record_buf.extend_from_slice(header.key.as_bytes());

            if let Some(ref value) = header.value {
                write_varint(&mut record_buf, value.len() as i32);
                record_buf.extend_from_slice(value);
            } else {
                write_varint(&mut record_buf, -1);
            }
        }

        // Write record length and data to main buffer
        write_varint(&mut buf, record_buf.len() as i32);
        buf.extend_from_slice(&record_buf);
    }

    Ok(buf)
}

/// Read a variable-length integer (varint) from the cursor.
fn read_varint(cursor: &mut Cursor<&[u8]>) -> Result<i32> {
    let mut value: i32 = 0;
    let mut shift = 0;

    loop {
        if !cursor.has_remaining() {
            return Err(Error::Protocol("Unexpected end of varint".into()));
        }

        let byte = cursor.get_u8();
        value |= ((byte & 0x7F) as i32) << shift;

        if (byte & 0x80) == 0 {
            break;
        }

        shift += 7;
        if shift > 28 {
            return Err(Error::Protocol("Varint too large".into()));
        }
    }

    // ZigZag decode
    Ok((value >> 1) ^ -(value & 1))
}

/// Read a variable-length long (varlong) from the cursor.
fn read_varlong(cursor: &mut Cursor<&[u8]>) -> Result<i64> {
    let mut value: i64 = 0;
    let mut shift = 0;

    loop {
        if !cursor.has_remaining() {
            return Err(Error::Protocol("Unexpected end of varlong".into()));
        }

        let byte = cursor.get_u8();
        value |= ((byte & 0x7F) as i64) << shift;

        if (byte & 0x80) == 0 {
            break;
        }

        shift += 7;
        if shift > 63 {
            return Err(Error::Protocol("Varlong too large".into()));
        }
    }

    // ZigZag decode
    Ok((value >> 1) ^ -(value & 1))
}

/// Write a variable-length integer (varint) to the buffer.
fn write_varint(buf: &mut Vec<u8>, value: i32) {
    // ZigZag encode
    let mut n = ((value << 1) ^ (value >> 31)) as u32;

    while n >= 0x80 {
        buf.push((n as u8) | 0x80);
        n >>= 7;
    }
    buf.push(n as u8);
}

/// Write a variable-length long (varlong) to the buffer.
fn write_varlong(buf: &mut Vec<u8>, value: i64) {
    // ZigZag encode
    let mut n = ((value << 1) ^ (value >> 63)) as u64;

    while n >= 0x80 {
        buf.push((n as u8) | 0x80);
        n >>= 7;
    }
    buf.push(n as u8);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A batch whose offsets have a gap (records left out, as aborted ones
    /// are in archives) says its last record's offset: a consumer takes its
    /// next fetch offset from it. It said the record count less one.
    #[test]
    fn a_batch_with_an_offset_gap_ends_at_its_last_record() {
        let entry = |offset: i64| CanonicalRecordEntry {
            offset,
            timestamp: 1_700_000_000_000,
            key: None,
            value: Some(b"v".to_vec()),
            headers: vec![],
            attributes: 0,
        };
        let batch = CanonicalRecord::from_entries(vec![entry(10), entry(11), entry(15)], CompressionType::None, TimestampType::CreateTime).unwrap();
        let wire = batch.to_kafka_batch().unwrap();
        // last_offset_delta: after base offset (8), length (4), leader epoch (4), magic (1), crc (4), attributes (2).
        let delta = i32::from_be_bytes(wire[23..27].try_into().unwrap());
        assert_eq!(delta, 5);
        let back = CanonicalRecord::from_kafka_batch(&wire).unwrap();
        assert_eq!(back.records.iter().map(|r| r.offset).collect::<Vec<_>>(), vec![10, 11, 15]);
    }

    #[test]
    fn test_varint_roundtrip() {
        let test_values = vec![0, 1, -1, 127, -127, 12345, -12345];

        for value in test_values {
            let mut buf = Vec::new();
            write_varint(&mut buf, value);

            let mut cursor = Cursor::new(&buf[..]);
            let decoded = read_varint(&mut cursor).unwrap();

            assert_eq!(value, decoded, "Varint roundtrip failed for {}", value);
        }
    }

    #[test]
    fn test_varlong_roundtrip() {
        let test_values = vec![0, 1, -1, 127, -127, 123456789, -123456789];

        for value in test_values {
            let mut buf = Vec::new();
            write_varlong(&mut buf, value);

            let mut cursor = Cursor::new(&buf[..]);
            let decoded = read_varlong(&mut cursor).unwrap();

            assert_eq!(value, decoded, "Varlong roundtrip failed for {}", value);
        }
    }

    /// (key, value, headers)
    type TestRecord = (Option<Vec<u8>>, Option<Vec<u8>>, Vec<(String, Vec<u8>)>);

    /// Helper to create a simple uncompressed Kafka RecordBatch v2
    fn create_test_kafka_batch(
        base_offset: i64,
        partition_leader_epoch: i32,
        records: Vec<TestRecord>,
    ) -> Bytes {
        let mut buf = BytesMut::new();

        // Header placeholder
        let header_start = buf.len();
        buf.put_i64(base_offset);
        buf.put_i32(0); // batch_length placeholder
        buf.put_i32(partition_leader_epoch);
        buf.put_i8(MAGIC_V2);
        let crc_pos = buf.len();
        buf.put_u32_le(0); // CRC placeholder

        // Attributes: no compression
        buf.put_i16(0);
        buf.put_i32((records.len() - 1) as i32); // last_offset_delta
        buf.put_i64(1_000_000); // base_timestamp (1 second in millis)
        buf.put_i64(1_000_000 + (records.len() as i64 - 1) * 1000); // max_timestamp
        buf.put_i64(-1); // producer_id
        buf.put_i16(-1); // producer_epoch
        buf.put_i32(-1); // base_sequence
        buf.put_i32(records.len() as i32); // records_count

        // Encode records
        for (i, (key, value, headers)) in records.iter().enumerate() {
            let mut record_content = Vec::new();

            // Attributes
            record_content.push(0);

            // Timestamp delta
            write_varlong(&mut record_content, i as i64 * 1000);

            // Offset delta
            write_varint(&mut record_content, i as i32);

            // Key
            if let Some(k) = key {
                write_varint(&mut record_content, k.len() as i32);
                record_content.extend_from_slice(k);
            } else {
                write_varint(&mut record_content, -1);
            }

            // Value
            if let Some(v) = value {
                write_varint(&mut record_content, v.len() as i32);
                record_content.extend_from_slice(v);
            } else {
                write_varint(&mut record_content, -1);
            }

            // Headers
            write_varint(&mut record_content, headers.len() as i32);
            for (hkey, hval) in headers {
                write_varint(&mut record_content, hkey.len() as i32);
                record_content.extend_from_slice(hkey.as_bytes());
                write_varint(&mut record_content, hval.len() as i32);
                record_content.extend_from_slice(hval);
            }

            // Write length as varint, then content
            let mut length_buf = Vec::new();
            write_varint(&mut length_buf, record_content.len() as i32);
            buf.extend_from_slice(&length_buf);
            buf.extend_from_slice(&record_content);
        }

        // Calculate batch_length (from partition_leader_epoch to end)
        let batch_length = (buf.len() - header_start - 12) as i32;
        buf[header_start + 8..header_start + 12].copy_from_slice(&batch_length.to_be_bytes());

        // Calculate CRC (from attributes to end)
        let crc_start = crc_pos + 4;
        let crc_data = &buf[crc_start..];
        let crc = calculate_crc32(crc_data);
        buf[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_le_bytes());

        buf.freeze()
    }

    #[test]
    fn test_round_trip_uncompressed_single_record() {
        // Create a simple batch with one record
        let original_batch = create_test_kafka_batch(
            100,
            0,
            vec![(
                Some(b"key1".to_vec()),
                Some(b"value1".to_vec()),
                vec![],
            )],
        );

        // Decode to canonical
        let canonical = CanonicalRecord::from_kafka_batch(&original_batch)
            .expect("Failed to decode");

        // Verify decoded fields
        assert_eq!(canonical.base_offset, 100);
        assert_eq!(canonical.records.len(), 1);
        assert_eq!(canonical.records[0].key, Some(b"key1".to_vec()));
        assert_eq!(canonical.records[0].value, Some(b"value1".to_vec()));

        // Encode back to Kafka format
        let encoded_batch = canonical.to_kafka_batch()
            .expect("Failed to encode");

        // Decode again
        let canonical2 = CanonicalRecord::from_kafka_batch(&encoded_batch)
            .expect("Failed to decode re-encoded batch");

        // Verify round-trip
        assert_eq!(canonical.base_offset, canonical2.base_offset);
        assert_eq!(canonical.records.len(), canonical2.records.len());
        assert_eq!(canonical.records[0].key, canonical2.records[0].key);
        assert_eq!(canonical.records[0].value, canonical2.records[0].value);
    }

    #[test]
    fn test_round_trip_multiple_records() {
        // Create batch with multiple records
        let original_batch = create_test_kafka_batch(
            200,
            1,
            vec![
                (Some(b"key1".to_vec()), Some(b"value1".to_vec()), vec![]),
                (Some(b"key2".to_vec()), Some(b"value2".to_vec()), vec![]),
                (Some(b"key3".to_vec()), Some(b"value3".to_vec()), vec![]),
            ],
        );

        // Decode
        let canonical = CanonicalRecord::from_kafka_batch(&original_batch)
            .expect("Failed to decode");

        assert_eq!(canonical.base_offset, 200);
        assert_eq!(canonical.records.len(), 3);

        // Encode back
        let encoded_batch = canonical.to_kafka_batch()
            .expect("Failed to encode");

        // Decode again
        let canonical2 = CanonicalRecord::from_kafka_batch(&encoded_batch)
            .expect("Failed to decode re-encoded batch");

        // Verify all records
        assert_eq!(canonical2.records.len(), 3);
        for i in 0..3 {
            assert_eq!(
                canonical.records[i].key,
                canonical2.records[i].key,
                "Record {} key mismatch", i
            );
            assert_eq!(
                canonical.records[i].value,
                canonical2.records[i].value,
                "Record {} value mismatch", i
            );
        }
    }

    #[test]
    fn test_round_trip_with_headers() {
        // Create batch with headers
        let original_batch = create_test_kafka_batch(
            300,
            2,
            vec![(
                Some(b"key1".to_vec()),
                Some(b"value1".to_vec()),
                vec![
                    ("header1".to_string(), b"hval1".to_vec()),
                    ("header2".to_string(), b"hval2".to_vec()),
                ],
            )],
        );

        // Decode
        let canonical = CanonicalRecord::from_kafka_batch(&original_batch)
            .expect("Failed to decode");

        assert_eq!(canonical.records[0].headers.len(), 2);
        assert_eq!(canonical.records[0].headers[0].key, "header1");
        assert_eq!(canonical.records[0].headers[0].value, Some(b"hval1".to_vec()));

        // Encode and decode again
        let encoded_batch = canonical.to_kafka_batch()
            .expect("Failed to encode");
        let canonical2 = CanonicalRecord::from_kafka_batch(&encoded_batch)
            .expect("Failed to decode re-encoded batch");

        // Verify headers preserved
        assert_eq!(canonical2.records[0].headers.len(), 2);
        assert_eq!(canonical2.records[0].headers[0].key, "header1");
        assert_eq!(canonical2.records[0].headers[0].value, Some(b"hval1".to_vec()));
    }

    #[test]
    fn test_round_trip_null_key_value() {
        // Create batch with null key and value
        let original_batch = create_test_kafka_batch(
            400,
            0,
            vec![
                (None, Some(b"value1".to_vec()), vec![]),
                (Some(b"key2".to_vec()), None, vec![]),
                (None, None, vec![]),
            ],
        );

        // Decode
        let canonical = CanonicalRecord::from_kafka_batch(&original_batch)
            .expect("Failed to decode");

        assert_eq!(canonical.records[0].key, None);
        assert_eq!(canonical.records[0].value, Some(b"value1".to_vec()));

        assert_eq!(canonical.records[1].key, Some(b"key2".to_vec()));
        assert_eq!(canonical.records[1].value, None);

        assert_eq!(canonical.records[2].key, None);
        assert_eq!(canonical.records[2].value, None);

        // Round trip
        let encoded_batch = canonical.to_kafka_batch()
            .expect("Failed to encode");
        let canonical2 = CanonicalRecord::from_kafka_batch(&encoded_batch)
            .expect("Failed to decode re-encoded batch");

        assert_eq!(canonical2.records[0].key, None);
        assert_eq!(canonical2.records[1].value, None);
        assert_eq!(canonical2.records[2].key, None);
        assert_eq!(canonical2.records[2].value, None);
    }

    #[test]
    fn test_deterministic_encoding() {
        // Create batch
        let original_batch = create_test_kafka_batch(
            500,
            0,
            vec![
                (Some(b"key1".to_vec()), Some(b"value1".to_vec()), vec![]),
                (Some(b"key2".to_vec()), Some(b"value2".to_vec()), vec![]),
            ],
        );

        // Decode
        let canonical = CanonicalRecord::from_kafka_batch(&original_batch)
            .expect("Failed to decode");

        // Encode multiple times
        let encoded1 = canonical.to_kafka_batch().expect("Failed to encode 1");
        let encoded2 = canonical.to_kafka_batch().expect("Failed to encode 2");
        let encoded3 = canonical.to_kafka_batch().expect("Failed to encode 3");

        // CRITICAL: All encodings must be IDENTICAL
        assert_eq!(encoded1, encoded2, "Encoding 1 and 2 differ");
        assert_eq!(encoded2, encoded3, "Encoding 2 and 3 differ");
        assert_eq!(encoded1, encoded3, "Encoding 1 and 3 differ");
    }

    #[test]
    fn test_crc_validation() {
        // Create batch
        let original_batch = create_test_kafka_batch(
            600,
            0,
            vec![(Some(b"test".to_vec()), Some(b"data".to_vec()), vec![])],
        );

        // Extract original CRC
        let original_crc = {
            let mut cursor = Cursor::new(&original_batch[..]);
            cursor.set_position(21); // CRC position
            cursor.get_u32_le()
        };

        // Decode and re-encode
        let canonical = CanonicalRecord::from_kafka_batch(&original_batch)
            .expect("Failed to decode");
        let encoded_batch = canonical.to_kafka_batch()
            .expect("Failed to encode");

        // Extract re-encoded CRC
        let encoded_crc = {
            let mut cursor = Cursor::new(&encoded_batch[..]);
            cursor.set_position(21); // CRC position
            cursor.get_u32_le()
        };

        // CRITICAL: CRCs must match (this is the whole point!)
        assert_eq!(
            original_crc, encoded_crc,
            "CRC mismatch: original={:#010x}, encoded={:#010x}",
            original_crc, encoded_crc
        );
    }

    #[test]
    fn test_transactional_batch() {
        // Manually create a transactional batch
        let mut buf = BytesMut::new();
        buf.put_i64(700); // base_offset
        buf.put_i32(0); // batch_length placeholder
        buf.put_i32(3); // partition_leader_epoch
        buf.put_i8(MAGIC_V2);
        let crc_pos = buf.len();
        buf.put_u32_le(0); // CRC placeholder

        // Attributes: bit 4 = transactional
        buf.put_i16(0x0010);
        buf.put_i32(0); // last_offset_delta
        buf.put_i64(2_000_000); // base_timestamp
        buf.put_i64(2_000_000); // max_timestamp
        buf.put_i64(12345); // producer_id
        buf.put_i16(0); // producer_epoch
        buf.put_i32(0); // base_sequence
        buf.put_i32(1); // records_count

        // Simple record
        let mut record_content = vec![
            0, // attributes
            0, // timestamp_delta (varint 0)
            0, // offset_delta (varint 0)
            4, // key length (varint 2)
        ];
        record_content.extend_from_slice(b"k1");
        record_content.push(4); // value length (varint 2)
        record_content.extend_from_slice(b"v1");
        record_content.push(0); // headers count (varint 0)

        let mut length_buf = Vec::new();
        write_varint(&mut length_buf, record_content.len() as i32);
        buf.extend_from_slice(&length_buf);
        buf.extend_from_slice(&record_content);

        // Fix batch_length and CRC
        let batch_length = (buf.len() - 12) as i32;
        buf[8..12].copy_from_slice(&batch_length.to_be_bytes());
        let crc = calculate_crc32(&buf[crc_pos + 4..]);
        buf[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_le_bytes());

        let original_batch = buf.freeze();

        // Decode
        let canonical = CanonicalRecord::from_kafka_batch(&original_batch)
            .expect("Failed to decode transactional batch");

        assert!(canonical.is_transactional);
        assert_eq!(canonical.producer_id, 12345);
        assert_eq!(canonical.producer_epoch, 0);
        assert_eq!(canonical.base_sequence, 0);

        // Round trip
        let encoded_batch = canonical.to_kafka_batch()
            .expect("Failed to encode transactional batch");
        let canonical2 = CanonicalRecord::from_kafka_batch(&encoded_batch)
            .expect("Failed to decode re-encoded transactional batch");

        assert!(canonical2.is_transactional);
        assert_eq!(canonical2.producer_id, 12345);
    }
}

#[cfg(test)]
mod wal_payload_tests {
    use super::*;
    use crate::kafka_records::{CompressionType as WireCompression, KafkaRecordBatch};
    use chronik_wal::WAL_FLAG_KAFKA_BATCH;

    /// A v2 batch as the produce path stores it: offsets and epoch stamped.
    fn wire_batch(base: i64, n: i64, compression: WireCompression, epoch: i32, txn: bool) -> Vec<u8> {
        let mut batch = KafkaRecordBatch::new(base, 1_700_000_000_000, if txn { 7 } else { -1 }, 0, 0, compression, txn);
        batch.header.partition_leader_epoch = epoch;
        for i in 0..n {
            let value = format!("{{\"n\":{i},\"pad\":\"{}\"}}", "x".repeat(200));
            batch.add_record(Some(Bytes::from(format!("k{i}"))), Some(Bytes::from(value)), vec![], 1_700_000_000_000 + i);
        }
        batch.encode().unwrap().to_vec()
    }

    #[test]
    fn a_v2_batch_is_stored_once_and_served_byte_for_byte() {
        for compression in [WireCompression::None, WireCompression::Zstd, WireCompression::Gzip] {
            let wire = wire_batch(1000, 50, compression, 9, false);
            let produced = CanonicalRecord::from_kafka_batch(&wire).unwrap();

            let payload = produced.to_wal_payload().unwrap();
            assert_eq!(payload.flags, WAL_FLAG_KAFKA_BATCH);
            assert_eq!(payload.data, wire, "{compression:?}: the payload is the batch itself");

            let legacy = bincode::serialize(&produced).unwrap();
            assert!(
                payload.data.len() * 2 < legacy.len(),
                "{compression:?}: {} bytes stored instead of {}",
                payload.data.len(),
                legacy.len()
            );

            let read = CanonicalRecord::from_wal_payload(payload.flags, &payload.data).unwrap();
            assert_eq!(read.base_offset, 1000);
            assert_eq!(read.last_offset(), 1049);
            assert_eq!(read.records.len(), 50);
            for (a, b) in read.records.iter().zip(&produced.records) {
                assert_eq!((a.offset, a.timestamp, &a.key, &a.value), (b.offset, b.timestamp, &b.key, &b.value));
            }
            assert_eq!(read.to_kafka_batch().unwrap().as_ref(), wire.as_slice(), "{compression:?}: Fetch serves the stored bytes");
            assert_eq!(CanonicalRecord::wal_payload_leader_epoch(payload.flags, &payload.data).unwrap(), 9);
        }
    }

    /// Every WAL written before the flag holds bincode records with flags 0.
    #[test]
    fn records_written_before_the_flag_still_read() {
        let produced = CanonicalRecord::from_kafka_batch(&wire_batch(5, 3, WireCompression::Lz4, 2, false)).unwrap();
        let old = bincode::serialize(&produced).unwrap();
        let read = CanonicalRecord::from_wal_payload(0, &old).unwrap();
        assert_eq!(read.records.len(), 3);
        assert_eq!(read.to_kafka_batch().unwrap(), produced.to_kafka_batch().unwrap());
        assert_eq!(CanonicalRecord::wal_payload_leader_epoch(0, &old).unwrap(), 2);
    }

    /// v0/v1 MessageSets and batches built in memory have no v2 wire bytes.
    #[test]
    fn batches_without_v2_wire_bytes_keep_the_bincode_payload() {
        let mut built = CanonicalRecord::from_kafka_batch(&wire_batch(0, 2, WireCompression::None, 0, false)).unwrap();
        built.original_v2_wire_format = None;
        let payload = built.to_wal_payload().unwrap();
        assert_eq!(payload.flags, 0);
        let read = CanonicalRecord::from_wal_payload(payload.flags, &payload.data).unwrap();
        assert_eq!(read.records.len(), 2);
    }

    /// The boot-time transaction index skips batches by attribute byte 22.
    #[test]
    fn transactional_bit_is_at_byte_22() {
        assert_eq!(wire_batch(0, 1, WireCompression::None, 0, true)[22] & 0x30, 0x10);
        assert_eq!(wire_batch(0, 1, WireCompression::Snappy, 0, false)[22] & 0x30, 0);
    }

    /// The hot buffer's decoder, which reads a v2 batch in place, agrees with
    /// the full one: every codec, keys, tombstones and headers, and the
    /// bincode payload.
    #[test]
    fn hot_buffer_decoder_agrees_with_the_full_one() {
        type Row = (i64, i64, i8, Option<Vec<u8>>, Option<Vec<u8>>);
        let decode = CanonicalRecord::hot_buffer_decoder();
        let rows = |flags: u8, data: &[u8]| -> anyhow::Result<Vec<Row>> {
            let mut out = Vec::new();
            decode(flags, data, &mut |r| {
                out.push((r.offset, r.timestamp_ms, r.timestamp_type, r.key.map(<[u8]>::to_vec), r.value.map(<[u8]>::to_vec)))
            })?;
            Ok(out)
        };
        for codec in [WireCompression::None, WireCompression::Gzip, WireCompression::Snappy, WireCompression::Lz4, WireCompression::Zstd] {
            let mut batch = KafkaRecordBatch::new(10, 1_700_000_000_000, -1, 0, 0, codec, false);
            let header = crate::kafka_records::RecordHeader { key: "h".into(), value: Some(Bytes::from_static(b"1")) };
            let value = Bytes::from("v".repeat(300));
            batch.add_record(Some(Bytes::from_static(b"k")), Some(value.clone()), vec![header.clone(), header.clone()], 1_700_000_000_000);
            batch.add_record(None, Some(value), vec![], 1_700_000_000_005);
            batch.add_record(Some(Bytes::from_static(b"gone")), None, vec![header], 1_700_000_000_003);
            batch.add_record(None, Some(Bytes::new()), vec![], 1_700_000_100_000);
            let full = CanonicalRecord::from_kafka_batch(&batch.encode().unwrap()).unwrap();
            let want: Vec<Row> = full
                .records
                .iter()
                .map(|e| (e.offset, e.timestamp, full.timestamp_type as i8, e.key.clone(), e.value.clone()))
                .collect();
            assert_eq!(want.len(), 4);
            // A record without a value is not one with an empty value.
            assert_eq!((want[2].4.as_deref(), want[3].4.as_deref()), (None, Some(b"".as_slice())));
            let payload = full.to_wal_payload().unwrap();
            assert_eq!(rows(payload.flags, &payload.data).unwrap(), want, "{codec:?}");
            assert_eq!(rows(0, &bincode::serialize(&full).unwrap()).unwrap(), want, "bincode, {codec:?}");
            // Cut or damaged: an error or fewer rows, never a panic.
            for cut in 0..payload.data.len() {
                let _ = rows(payload.flags, &payload.data[..cut]);
                let mut damaged = payload.data.to_vec();
                damaged[cut] ^= 0xFF;
                let _ = rows(payload.flags, &damaged);
            }
        }
    }

}
