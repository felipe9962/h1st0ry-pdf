#![forbid(unsafe_code)]

//! From-scratch CCITT fax decoder for PDF `/CCITTFaxDecode` (ISO 32000-1 §7.4.6),
//! implementing ITU-T T.4 (Group 3 1D and Group 3 2D) and ITU-T T.6 (Group 4).

mod bitstream;
mod decoder;
mod render;
mod tables;

use std::fmt;

pub use decoder::{Decoder, decode_all};

/// Decoding parameters corresponding to the PDF `/CCITTFaxDecode` filter dictionary
/// (ISO 32000-1 Table 11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Params {
    /// Encoding scheme:
    /// - `< 0`: pure two-dimensional (Group 4 / ITU-T T.6)
    /// - `0`: pure one-dimensional (Group 3 1D / ITU-T T.4)
    /// - `> 0`: mixed one- and two-dimensional (Group 3 2D / ITU-T T.4)
    pub k: i32,
    /// Width of the image in pixels (default `1728`).
    pub columns: u32,
    /// Height of the image in pixels (`0` = unknown, decode until EOFB/RTC or end of data).
    pub rows: u32,
    /// Polarity: `false` (default) means white = `1`, black = `0`; `true` means black = `1`, white = `0`.
    pub black_is_1: bool,
    /// Expect zero-padding bits before each encoded line so it starts on a byte boundary.
    pub encoded_byte_align: bool,
    /// Require end-of-line (EOL) bit patterns between scanlines.
    pub end_of_line: bool,
    /// Expect an end-of-block marker (EOFB for G4, RTC for G3).
    pub end_of_block: bool,
    /// Number of consecutive damaged rows tolerated before stopping decode.
    pub damaged_rows_before_error: u32,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            k: 0,
            columns: 1728,
            rows: 0,
            black_is_1: false,
            encoded_byte_align: false,
            end_of_line: false,
            end_of_block: true,
            damaged_rows_before_error: 0,
        }
    }
}

/// Error returned by the CCITT fax decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// `columns` was `0` or exceeded `max_columns`.
    InvalidColumns,
    /// Decoded output would exceed the caller's `max_bytes` limit.
    TooLarge,
    /// Output slice passed to [`Decoder::next_row`] was smaller than [`Decoder::row_bytes`].
    BufferTooSmall,
    /// Stream requested an unsupported extension mode (such as uncompressed mode).
    UnsupportedExtension,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidColumns => write!(f, "invalid CCITT columns (zero or exceeds limit)"),
            Error::TooLarge => write!(f, "decoded CCITT image exceeds max_bytes limit"),
            Error::BufferTooSmall => write!(f, "output row buffer is smaller than row_bytes"),
            Error::UnsupportedExtension => {
                write!(f, "unsupported CCITT extension mode (uncompressed mode)")
            }
        }
    }
}

impl std::error::Error for Error {}
