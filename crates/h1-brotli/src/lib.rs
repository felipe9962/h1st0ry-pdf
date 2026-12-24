#![forbid(unsafe_code)]

//! From-scratch Brotli decoder (RFC 7932) for PDF `/BrotliDecode`.

mod bitreader;
mod decoder;
mod huffman;
mod tables;

/// What came out of a Brotli stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    /// The bytes decoded, up to the first error or to `max`.
    pub bytes: Vec<u8>,
    /// Whether the stream ended cleanly (its last meta-block was read whole and nothing was cut by `max`).
    pub complete: bool,
}

/// Decodes a Brotli stream (RFC 7932). Never panics; stops at `max` bytes of output.
pub fn decode(data: &[u8], max: usize) -> Decoded {
    decoder::decode_stream(data, &[], max)
}

/// The same, with `prefix` standing before the output: backward distances may reach into it
/// (a raw LZ77 dictionary, as `brotli -D FILE` uses). `prefix` is not part of the bytes returned.
pub fn decode_with_prefix(data: &[u8], prefix: &[u8], max: usize) -> Decoded {
    decoder::decode_stream(data, prefix, max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{DICT, DOFFSET, LUT0, LUT1, LUT2, NDBITS, TRANSFORMS};

    /// RFC 7932 Appendix C CRC-32 check value.
    fn crc32(v: &[u8]) -> u32 {
        const POLY: u32 = 0xedb8_8320;
        let mut crc = 0xffff_ffffu32;
        for &b in v {
            let mut c = (crc ^ b as u32) & 0xff;
            for _ in 0..8 {
                c = if c & 1 != 0 { POLY ^ (c >> 1) } else { c >> 1 };
            }
            crc = c ^ (crc >> 8);
        }
        crc ^ 0xffff_ffff
    }

    #[test]
    fn rfc_dictionary_crc32() {
        assert_eq!(DICT.len(), 122_784);
        assert_eq!(DOFFSET[24] + 24 * (1usize << NDBITS[24]), DICT.len());
        assert_eq!(crc32(DICT), 0x5136_cb04);
    }

    #[test]
    fn rfc_context_lut_crc32() {
        assert_eq!(crc32(&LUT0), 0x8e91_efb7);
        assert_eq!(crc32(&LUT1), 0xd01a_32f4);
        assert_eq!(crc32(&LUT2), 0x0dd7_a0d6);
    }

    #[test]
    fn rfc_transforms_crc32() {
        let mut buf = Vec::with_capacity(648);
        for t in &TRANSFORMS {
            buf.extend_from_slice(t.prefix);
            buf.push(0);
            buf.push(t.op as u8);
            buf.extend_from_slice(t.suffix);
            buf.push(0);
        }
        assert_eq!(buf.len(), 648);
        assert_eq!(crc32(&buf), 0x3d96_5f81);
    }

    #[test]
    fn trivial_empty_stream() {
        // RFC 7932 §11.1: single byte 0x06 encodes the empty stream.
        let d = decode(&[6], 1024);
        assert!(d.complete);
        assert!(d.bytes.is_empty());

        let d0 = decode(&[6], 0);
        assert!(d0.complete);
        assert!(d0.bytes.is_empty());
    }

    #[test]
    fn empty_input_fails_cleanly() {
        let d = decode(&[], 1024);
        assert!(!d.complete);
        assert!(d.bytes.is_empty());
    }

    #[test]
    fn rejects_large_window_header() {
        // RFC 7932 §9.1: 7-bit WBITS pattern 0010001 (0x11) is invalid.
        let d = decode(&[0b0010_001 | 0x80, 0x03], 1024);
        assert!(!d.complete);
        assert!(d.bytes.is_empty());
    }
}
