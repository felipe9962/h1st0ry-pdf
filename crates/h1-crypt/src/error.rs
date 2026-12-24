use core::fmt;

/// Errors returned by cryptographic primitives and PDF security handler setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Neither the user password nor the owner password matched the document.
    WrongPassword,
    /// AES key length was neither 16 (AES-128) nor 32 (AES-256) bytes.
    InvalidKeyLength(usize),
    /// The `(V, R)` security handler version/revision pair is not supported.
    UnsupportedRevision { v: i32, r: i32 },
    /// Required encryption dictionary entries were missing or malformed.
    InvalidParameters(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::WrongPassword => f.write_str("incorrect PDF password"),
            Error::InvalidKeyLength(n) => {
                write!(f, "invalid AES key length {n} bytes (expected 16 or 32)")
            }
            Error::UnsupportedRevision { v, r } => {
                write!(f, "unsupported PDF security handler V={v}, R={r}")
            }
            Error::InvalidParameters(msg) => {
                write!(f, "invalid PDF encryption parameters: {msg}")
            }
        }
    }
}

impl std::error::Error for Error {}
