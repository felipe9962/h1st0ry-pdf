#![forbid(unsafe_code)]

//! CFF (Adobe Technical Note #5176 / Type 2 CharStrings #5177) and PostScript Type 1
//! font parser and glyph outline extractor.

pub mod cff;
mod named;
pub mod tables;
pub mod type1;
mod type1_cs;
mod type2;

use std::fmt;

pub use crate::cff::{CffFont, Held};
pub use crate::tables::standard_encoding_name;
pub use crate::type1::Type1Font;

/// Consumer for glyph outline path commands in glyph space (before `FontMatrix`), y-up.
///
/// Every contour is explicitly closed with [`OutlineSink::close`].
pub trait OutlineSink {
    fn move_to(&mut self, x: f32, y: f32);
    fn line_to(&mut self, x: f32, y: f32);
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32);
    fn close(&mut self);
}

/// Metrics reported by charstring execution, in glyph space units.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GlyphMetrics {
    /// Horizontal advance width in glyph space units, when stated by the font/charstring.
    pub advance_width: Option<f32>,
}

/// Error returned when parsing or outlining a CFF or Type 1 font.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    UnexpectedEof,
    InvalidHeader,
    InvalidFormat(&'static str),
    InvalidIndex,
    InvalidDict,
    InvalidCharString,
    InvalidGlyphId,
    GlyphNotFound,
    UnsupportedFeature(&'static str),
    LimitExceeded(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnexpectedEof => write!(f, "unexpected end of font data"),
            Error::InvalidHeader => write!(f, "invalid font header"),
            Error::InvalidFormat(msg) => write!(f, "invalid font format: {msg}"),
            Error::InvalidIndex => write!(f, "invalid CFF INDEX structure"),
            Error::InvalidDict => write!(f, "invalid CFF DICT data"),
            Error::InvalidCharString => write!(f, "invalid charstring"),
            Error::InvalidGlyphId => write!(f, "glyph id out of range"),
            Error::GlyphNotFound => write!(f, "glyph not found"),
            Error::UnsupportedFeature(msg) => write!(f, "unsupported font feature: {msg}"),
            Error::LimitExceeded(msg) => write!(f, "safety limit exceeded: {msg}"),
        }
    }
}

impl std::error::Error for Error {}
