//! WAL record format.
//!
//! A record is one batch of a partition: a 12-byte header (magic, version,
//! flags, length of what follows, CRC32), then the topic and partition, the
//! payload and the batch's offsets. Version 2 is the only one written or read;
//! a record of another version is refused as unsupported.

use crc32fast::Hasher;
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};

use crate::error::{Result, WalError};

/// Magic number for WAL records
const WAL_MAGIC: u16 = 0xCA7E;

/// The record format version.
const WAL_VERSION_V2: u8 = 2;

/// `flags` bit: `canonical_data` is one Kafka v2 RecordBatch exactly as Fetch
/// serves it (the broker's base offset and leader epoch already stamped),
/// instead of a bincode `CanonicalRecord`. That struct holds the batch three
/// times (decoded records, the compressed records section and the whole wire
/// batch), so the WAL wrote every record three times over. Readers decode a
/// flagged payload with `CanonicalRecord::from_kafka_batch`.
pub const WAL_FLAG_KAFKA_BATCH: u8 = 0x01;

/// The payload of a record and its `flags`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalPayload {
    pub flags: u8,
    pub data: Vec<u8>,
}

impl WalPayload {
    /// A Kafka v2 RecordBatch, as Fetch serves it.
    pub fn kafka_batch(data: Vec<u8>) -> Self {
        Self { flags: WAL_FLAG_KAFKA_BATCH, data }
    }
}

/// A bincode `CanonicalRecord` (or any opaque payload): no flags.
impl From<Vec<u8>> for WalPayload {
    fn from(data: Vec<u8>) -> Self {
        Self { flags: 0, data }
    }
}

/// One WAL record: a batch of a partition, with its offsets so a reader can
/// filter by offset without decoding the payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WalRecord {
    V2 {
        magic: u16,
        version: u8,
        flags: u8,
        length: u32,
        crc32: u32,
        topic: String,
        partition: i32,
        /// A bincode `CanonicalRecord`, or a Kafka batch ([`WAL_FLAG_KAFKA_BATCH`]).
        canonical_data: Vec<u8>,
        /// First offset in this batch
        base_offset: i64,
        /// Last offset in this batch
        last_offset: i64,
        /// Number of records in this batch
        record_count: i32,
    },
}

impl WalRecord {
    /// Create a record of a batch.
    pub fn new_v2(
        topic: String,
        partition: i32,
        payload: impl Into<WalPayload>,
        base_offset: i64,
        last_offset: i64,
        record_count: i32,
    ) -> Self {
        let WalPayload { flags, data: canonical_data } = payload.into();
        let mut record = WalRecord::V2 {
            magic: WAL_MAGIC,
            version: WAL_VERSION_V2,
            flags,
            length: 0,
            crc32: 0,
            topic,
            partition,
            canonical_data,
            base_offset,
            last_offset,
            record_count,
        };

        record.update_length_and_checksum();
        record
    }

    /// Update length and checksum fields
    fn update_length_and_checksum(&mut self) {
        // Set length FIRST so calculate_checksum hashes the correct length value
        let length = self.calculate_length();
        let WalRecord::V2 { length: l, .. } = self;
        *l = length;

        let crc32 = self.calculate_checksum();
        let WalRecord::V2 { crc32: c, .. } = self;
        *c = crc32;
    }

    /// Serialize record to bytes
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let WalRecord::V2 { magic, version, flags, length, crc32, topic, partition, canonical_data, base_offset, last_offset, record_count } = self;
        let mut buf = Vec::with_capacity(12 + *length as usize);

        // Write header
        buf.write_u16::<LittleEndian>(*magic)?;
        buf.write_u8(*version)?;
        buf.write_u8(*flags)?;
        buf.write_u32::<LittleEndian>(*length)?;
        buf.write_u32::<LittleEndian>(*crc32)?;

        // Write topic
        buf.write_u16::<LittleEndian>(topic.len() as u16)?;
        buf.extend_from_slice(topic.as_bytes());

        // Write partition
        buf.write_i32::<LittleEndian>(*partition)?;

        // Write canonical data
        buf.write_u32::<LittleEndian>(canonical_data.len() as u32)?;
        buf.extend_from_slice(canonical_data);

        // Write offset metadata
        buf.write_i64::<LittleEndian>(*base_offset)?;
        buf.write_i64::<LittleEndian>(*last_offset)?;
        buf.write_i32::<LittleEndian>(*record_count)?;

        Ok(buf)
    }

    /// Deserialize record from bytes
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let mut cursor = Cursor::new(data);

        let magic = cursor.read_u16::<LittleEndian>()?;
        if magic != WAL_MAGIC {
            return Err(WalError::InvalidFormat(format!(
                "Invalid magic number: 0x{:04X}",
                magic
            )));
        }

        let version = cursor.read_u8()?;
        if version != WAL_VERSION_V2 {
            return Err(WalError::InvalidFormat(format!(
                "Unsupported version: {}",
                version
            )));
        }

        let flags = cursor.read_u8()?;
        let length = cursor.read_u32::<LittleEndian>()?;
        let crc32 = cursor.read_u32::<LittleEndian>()?;

        // Read topic
        let topic_len = cursor.read_u16::<LittleEndian>()?;
        let mut topic_buf = vec![0u8; topic_len as usize];
        std::io::Read::read_exact(&mut cursor, &mut topic_buf)?;
        let topic = String::from_utf8(topic_buf)
            .map_err(|e| WalError::InvalidFormat(e.to_string()))?;

        // Read partition
        let partition = cursor.read_i32::<LittleEndian>()?;

        // Read canonical data
        let data_len = cursor.read_u32::<LittleEndian>()?;
        let mut canonical_data = vec![0u8; data_len as usize];
        std::io::Read::read_exact(&mut cursor, &mut canonical_data)?;

        // Read offset metadata
        let base_offset = cursor.read_i64::<LittleEndian>()?;
        let last_offset = cursor.read_i64::<LittleEndian>()?;
        let record_count = cursor.read_i32::<LittleEndian>()?;

        // The CRC is not checked on read: the payload carries Kafka's own
        // CRC-32C, and the length and offsets are bounded by the reader.
        Ok(WalRecord::V2 {
            magic,
            version,
            flags,
            length,
            crc32,
            topic,
            partition,
            canonical_data,
            base_offset,
            last_offset,
            record_count,
        })
    }

    /// Length of the record after its 12-byte header:
    /// topic_len(2) + topic + partition(4) + data_len(4) + data
    /// + base_offset(8) + last_offset(8) + record_count(4).
    pub fn calculate_length(&self) -> u32 {
        let WalRecord::V2 { topic, canonical_data, .. } = self;
        2 + topic.len() as u32 + 4 + 4 + canonical_data.len() as u32 + 8 + 8 + 4
    }

    /// Calculate CRC32 checksum
    pub fn calculate_checksum(&self) -> u32 {
        let WalRecord::V2 { magic, version, flags, length, topic, partition, canonical_data, base_offset, last_offset, record_count, .. } = self;
        let mut hasher = Hasher::new();
        hasher.update(&magic.to_le_bytes());
        hasher.update(&[*version, *flags]);
        hasher.update(&length.to_le_bytes());
        hasher.update(&(topic.len() as u16).to_le_bytes());
        hasher.update(topic.as_bytes());
        hasher.update(&partition.to_le_bytes());
        hasher.update(&(canonical_data.len() as u32).to_le_bytes());
        hasher.update(canonical_data);
        hasher.update(&base_offset.to_le_bytes());
        hasher.update(&last_offset.to_le_bytes());
        hasher.update(&record_count.to_le_bytes());
        hasher.finalize()
    }

    /// Length of the record after its 12-byte header.
    pub fn get_length(&self) -> u32 {
        let WalRecord::V2 { length, .. } = self;
        *length
    }

    /// Bytes the record takes on disk, header included.
    pub fn encoded_len(&self) -> usize {
        12 + self.get_length() as usize
    }

    /// Get CRC32
    pub fn get_crc32(&self) -> u32 {
        let WalRecord::V2 { crc32, .. } = self;
        *crc32
    }

    /// First offset this record carries.
    pub fn get_base_offset(&self) -> i64 {
        let WalRecord::V2 { base_offset, .. } = self;
        *base_offset
    }

    /// Last offset this record carries.
    pub fn get_last_offset(&self) -> i64 {
        let WalRecord::V2 { last_offset, .. } = self;
        *last_offset
    }

    /// How many Kafka messages this record carries.
    pub fn get_record_count(&self) -> i32 {
        let WalRecord::V2 { record_count, .. } = self;
        *record_count
    }

    /// Approximate heap cost of holding this record, for callers that cache
    /// records under a byte budget. The payload dominates; the fixed header is
    /// counted so that a run of tiny records still accrues a bound.
    pub fn heap_size(&self) -> usize {
        const HEADER: usize = 64;
        let WalRecord::V2 { topic, canonical_data, .. } = self;
        HEADER + topic.len() + canonical_data.len()
    }

    /// Whether the payload is a Kafka batch ([`WAL_FLAG_KAFKA_BATCH`]).
    pub fn is_kafka_batch(&self) -> bool {
        let WalRecord::V2 { flags, .. } = self;
        flags & WAL_FLAG_KAFKA_BATCH != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_back_as_written() {
        let canonical_data = b"serialized-canonical-record".to_vec();
        let record = WalRecord::new_v2(
            "test-topic".to_string(),
            5,
            canonical_data.clone(),
            100,  // base_offset
            110,  // last_offset
            11,   // record_count
        );

        let bytes = record.to_bytes().unwrap();
        assert_eq!(bytes.len(), record.encoded_len());

        let WalRecord::V2 { topic, partition, canonical_data: data, base_offset, last_offset, record_count, crc32, .. } =
            WalRecord::from_bytes(&bytes).unwrap();
        assert_eq!(topic, "test-topic");
        assert_eq!(partition, 5);
        assert_eq!(data, canonical_data);
        assert_eq!(base_offset, 100);
        assert_eq!(last_offset, 110);
        assert_eq!(record_count, 11);
        assert_eq!(crc32, record.get_crc32());
    }

    #[test]
    fn a_record_of_another_version_is_refused() {
        let mut bytes = WalRecord::new_v2("t".to_string(), 0, b"data".to_vec(), 0, 0, 1)
            .to_bytes()
            .unwrap();
        bytes[2] = 1;
        let err = WalRecord::from_bytes(&bytes).unwrap_err();
        assert!(err.to_string().contains("Unsupported version: 1"), "{err}");
    }

    #[test]
    fn a_record_with_another_magic_is_refused() {
        let mut bytes = WalRecord::new_v2("t".to_string(), 0, b"data".to_vec(), 0, 0, 1)
            .to_bytes()
            .unwrap();
        bytes[0] = 0;
        assert!(WalRecord::from_bytes(&bytes).is_err());
    }
}
