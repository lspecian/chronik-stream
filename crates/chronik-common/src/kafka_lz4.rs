//! LZ4 as Kafka carries it.
//!
//! Kafka compresses LZ4 record batches (and magic 0/1 message sets) in the LZ4
//! **frame** format (`04 22 4D 18` magic, frame descriptor, blocks, end mark),
//! as Java's `KafkaLZ4BlockOutputStream` and librdkafka write it. Up to
//! v2.22.2 Chronik read and wrote the size-prefixed **block** format instead,
//! so every LZ4 batch a real client produced was refused as corrupt.
//!
//! Magic 0 message sets carry a frame header checksum computed over the magic
//! bytes too (KAFKA-3160); Kafka ignores that checksum for magic 0, and so does
//! [`decompress`] when told the data is magic 0.
//!
//! Data that does not start with the frame magic is read as the block format
//! Chronik itself wrote before (a size prefix can never equal the magic: it
//! would announce a 1.2 GB batch).

use std::hash::Hasher;
use std::io::{Read, Write};

use lz4_flex::frame::{BlockMode, BlockSize, FrameDecoder, FrameEncoder, FrameInfo};

const FRAME_MAGIC: [u8; 4] = [0x04, 0x22, 0x4D, 0x18];
const FLG_CONTENT_SIZE: u8 = 0x08;
const FLG_DICTIONARY_ID: u8 = 0x01;

/// Decompress a Kafka LZ4 payload. `magic_v0`: the payload is the value of a
/// magic 0 message, whose frame header checksum is not checked.
pub fn decompress(data: &[u8], magic_v0: bool) -> Result<Vec<u8>, String> {
    if !data.starts_with(&FRAME_MAGIC) {
        return lz4_flex::decompress_size_prepended(data).map_err(|e| e.to_string());
    }
    let fixed;
    let input = if magic_v0 {
        fixed = with_correct_header_checksum(data)?;
        &fixed[..]
    } else {
        data
    };
    let mut out = Vec::with_capacity(data.len().saturating_mul(4));
    FrameDecoder::new(input)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Compress as Kafka does: one LZ4 frame, independent 64 KB blocks, no
/// checksums beyond the header's (what `KafkaLZ4BlockOutputStream` writes and
/// every Kafka client reads).
pub fn compress(data: &[u8]) -> Vec<u8> {
    let info = FrameInfo::new()
        .block_size(BlockSize::Max64KB)
        .block_mode(BlockMode::Independent);
    let mut encoder = FrameEncoder::with_frame_info(info, Vec::with_capacity(data.len() / 2 + 64));
    encoder
        .write_all(data)
        .expect("writing to a Vec cannot fail");
    encoder.finish().expect("writing to a Vec cannot fail")
}

/// The frame with its header checksum byte recomputed over the descriptor, as
/// the LZ4 frame format defines it (magic 0 writers included the magic bytes).
fn with_correct_header_checksum(data: &[u8]) -> Result<Vec<u8>, String> {
    let flg = *data.get(4).ok_or("LZ4 frame header truncated")?;
    let mut end = 6; // magic, FLG, BD
    if flg & FLG_CONTENT_SIZE != 0 {
        end += 8;
    }
    if flg & FLG_DICTIONARY_ID != 0 {
        end += 4;
    }
    if data.len() <= end {
        return Err("LZ4 frame header truncated".into());
    }
    let mut hasher = twox_hash::XxHash32::with_seed(0);
    hasher.write(&data[4..end]);
    let mut fixed = data.to_vec();
    fixed[end] = (hasher.finish() >> 8) as u8;
    Ok(fixed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        (0..200_000u32).flat_map(|i| (i % 251).to_le_bytes()).collect()
    }

    #[test]
    fn round_trips_through_frames() {
        let data = sample();
        let packed = compress(&data);
        assert!(packed.starts_with(&FRAME_MAGIC));
        assert!(packed.len() < data.len());
        assert_eq!(decompress(&packed, false).unwrap(), data);
    }

    #[test]
    fn reads_frames_other_writers_produce() {
        // Linked blocks, content checksum and content size: what librdkafka
        // and the lz4 command line may write.
        let data = sample();
        let info = FrameInfo::new()
            .block_mode(BlockMode::Linked)
            .content_checksum(true)
            .content_size(Some(data.len() as u64));
        let mut enc = FrameEncoder::with_frame_info(info, Vec::new());
        enc.write_all(&data).unwrap();
        let packed = enc.finish().unwrap();
        assert_eq!(decompress(&packed, false).unwrap(), data);
    }

    #[test]
    fn reads_the_block_format_chronik_wrote_before() {
        let data = sample();
        let packed = lz4_flex::compress_prepend_size(&data);
        assert_eq!(decompress(&packed, false).unwrap(), data);
    }

    #[test]
    fn magic_v0_ignores_the_kafka_3160_header_checksum() {
        let data = sample();
        let mut packed = compress(&data);
        // KAFKA-3160: magic 0 writers hashed the magic bytes too.
        let mut hasher = twox_hash::XxHash32::with_seed(0);
        hasher.write(&packed[0..6]);
        packed[6] = (hasher.finish() >> 8) as u8;
        assert!(decompress(&packed, false).is_err(), "checked for magic 1 and 2");
        assert_eq!(decompress(&packed, true).unwrap(), data);
    }

    #[test]
    fn corrupt_frames_are_refused() {
        let mut packed = compress(&sample());
        let n = packed.len();
        packed.truncate(n - 20);
        assert!(decompress(&packed, false).is_err());
    }
}
