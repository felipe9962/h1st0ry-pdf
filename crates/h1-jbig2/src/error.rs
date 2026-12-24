use std::fmt;

/// Reason why a JBIG2 stream could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The data ends before the structure being read.
    UnexpectedEof,
    /// The file header or a segment header is malformed.
    InvalidHeader(&'static str),
    /// A segment has impossible parameters or refers to segments it cannot use.
    InvalidSegment(&'static str),
    /// The coded data of a segment is corrupt.
    InvalidData(&'static str),
    /// Decoding would exceed the [`Limits`](crate::Limits) given by the caller.
    LimitExceeded(&'static str),
    /// The stream holds neither a page information segment nor a region to infer a page from.
    NoPage,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnexpectedEof => write!(f, "unexpected end of JBIG2 data"),
            Error::InvalidHeader(msg) => write!(f, "invalid JBIG2 header: {msg}"),
            Error::InvalidSegment(msg) => write!(f, "invalid JBIG2 segment: {msg}"),
            Error::InvalidData(msg) => write!(f, "invalid JBIG2 data: {msg}"),
            Error::LimitExceeded(msg) => write!(f, "JBIG2 decoder limit exceeded: {msg}"),
            Error::NoPage => write!(f, "no page in JBIG2 stream"),
        }
    }
}

impl std::error::Error for Error {}
