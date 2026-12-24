#![forbid(unsafe_code)]

//! Self-contained decryption for the PDF Standard Security Handler
//! (revisions 2, 3, 4, 5, and 6) and its underlying cryptographic primitives
//! (MD5, SHA-256/384/512, RC4, AES-128/256 CBC and ECB).

mod aes;
mod error;
mod md5;
mod pdf;
mod rc4;
mod sha2;

pub use aes::{aes_cbc_decrypt, aes_cbc_encrypt, aes_ecb_decrypt_block, aes_ecb_encrypt_block};
pub use error::Error;
pub use md5::md5;
pub use pdf::{Decryptor, EncryptParams, Method};
pub use rc4::rc4;
pub use sha2::{sha256, sha384, sha512};
