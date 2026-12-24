//! A self-contained decoder for JBIG2 bi-level images (ITU-T T.88, ISO/IEC 14492), as embedded in PDF
//! files with the `/JBIG2Decode` filter.
//!
//! It is safe to use on untrusted data: [`decode`] never panics, and [`Limits`] bound the memory and
//! the time it takes.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod arith;
mod bitmap;
mod bits;
mod budget;
mod decoder;
mod error;
mod generic;
mod halftone;
mod huffman;
mod mmr;
mod refinement;
mod segment;
#[cfg(test)]
mod stream_tests;
mod symbol_dict;
#[cfg(test)]
mod test_support;
mod text_region;

pub use bitmap::Bitmap;
pub use budget::Limits;
pub use decoder::decode;
pub use error::Error;
