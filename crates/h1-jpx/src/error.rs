use std::fmt;

/// Errors returned by JPEG 2000 header inspection or decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Input is too short or truncated before the main header could be read.
    UnexpectedEof,
    /// Input is neither a valid JP2 container nor a JPEG 2000 codestream.
    InvalidFormat(&'static str),
    /// Malformed JP2 box structure or invalid box contents.
    InvalidBox(&'static str),
    /// Malformed codestream marker segment or unsupported parameter value.
    InvalidMarker(&'static str),
    /// Missing required marker segment (such as SIZ, COD, or QCD).
    MissingMarker(&'static str),
    /// Image dimensions, tile count, or required memory exceed configured `Limits`.
    LimitExceeded(&'static str),
    /// Unsupported JPEG 2000 feature or invalid configuration.
    Unsupported(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnexpectedEof => write!(f, "unexpected end of JPEG 2000 data"),
            Error::InvalidFormat(msg) => write!(f, "invalid JPEG 2000 format: {msg}"),
            Error::InvalidBox(msg) => write!(f, "invalid JP2 box: {msg}"),
            Error::InvalidMarker(msg) => write!(f, "invalid codestream marker: {msg}"),
            Error::MissingMarker(msg) => write!(f, "missing required codestream marker: {msg}"),
            Error::LimitExceeded(msg) => write!(f, "decoder limit exceeded: {msg}"),
            Error::Unsupported(msg) => write!(f, "unsupported JPEG 2000 feature: {msg}"),
        }
    }
}

impl std::error::Error for Error {}
