//! Decompression that never trusts a length taken from the stream.

use crate::error::ParserError;

/// Snappy cannot expand its input by more than 64/3: the densest element is a
/// three-byte copy of 64 bytes. Anything declaring more is not Snappy data.
const MAX_SNAPPY_RATIO: usize = 64;
const MAX_DECOMPRESSED_BYTES: usize = 1 << 30;

/// Decompresses a raw Snappy block.
///
/// The block starts with its decompressed length, and `snap` allocates that
/// much before looking at anything else. A damaged demo can declare up to
/// 4 GiB there, so the length is checked against what `input` could possibly
/// expand to first.
pub fn decompress_snappy(input: &[u8]) -> Result<Vec<u8>, ParserError> {
    let declared = snap::raw::decompress_len(input)?;
    let possible = input
        .len()
        .saturating_mul(MAX_SNAPPY_RATIO)
        .min(MAX_DECOMPRESSED_BYTES);
    if declared > possible {
        return Err(ParserError::CorruptData(format!(
            "compressed block of {} bytes declares {declared} decompressed bytes",
            input.len()
        )));
    }
    Ok(snap::raw::Decoder::new().decompress_vec(input)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_blocks_round_trip() {
        for data in [vec![], vec![7; 3], vec![0; 1 << 20], (0..=255).collect()] {
            let packed = snap::raw::Encoder::new()
                .compress_vec(&data)
                .expect("compress");
            assert_eq!(decompress_snappy(&packed).expect("decompress"), data);
        }
    }

    #[test]
    fn an_impossible_declared_length_is_rejected_before_allocating() {
        // Varint 0xFFFFFFFF: "4 GiB follow", in a six-byte block.
        let lying = [0xFF, 0xFF, 0xFF, 0xFF, 0x0F, 0x00];
        assert!(matches!(
            decompress_snappy(&lying),
            Err(ParserError::CorruptData(_))
        ));
        assert!(decompress_snappy(&[0x05, 0xFF, 0xFF]).is_err());
    }
}
