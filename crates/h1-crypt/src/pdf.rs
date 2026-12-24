//! PDF Standard Security Handler decryption (ISO 32000-1 §7.6, ISO 32000-2 §7.6,
//! Adobe Supplement ExtensionLevel 3).

use core::fmt;

use crate::Error;
use crate::aes::{AesDecKey, AesEncKey, aes_cbc_decrypt, aes_ecb_decrypt_block};
use crate::md5::{Md5, md5};
use crate::rc4::rc4;
use crate::sha2::{Sha256, sha256, sha384, sha512};

/// Standard 32-byte password padding string (ISO 32000-1 §7.6.3.3, Algorithm 2).
const PASSWORD_PADDING: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41,
    0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08,
    0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80,
    0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

/// Crypt filter method used to decrypt a PDF string or stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// No encryption (`/Identity` or `/None`).
    Identity,
    /// RC4 (`/V2`, V1/V2 default, or V4 RC4 crypt filter).
    Rc4,
    /// 128-bit AES-CBC with per-object MD5 key derivation (`/AESV2`, V4).
    AesV2,
    /// 256-bit AES-CBC using the file encryption key directly (`/AESV3`, V5).
    AesV3,
}

/// Parameters extracted by the caller from the PDF `/Encrypt` dictionary and trailer.
#[derive(Debug, Clone)]
pub struct EncryptParams<'a> {
    /// `/V` algorithm version (1, 2, 4, or 5).
    pub v: i32,
    /// `/R` Standard Security Handler revision (2, 3, 4, 5, or 6).
    pub r: i32,
    /// `/Length` (default 40). For V4 crypt filters `/CF` `/Length` may be in bytes
    /// rather than bits; positive values `< 40` are interpreted as bytes.
    pub length_bits: i32,
    /// `/O` entry bytes (32 bytes for R2–R4; ≥ 48 bytes for R5–R6).
    pub o: &'a [u8],
    /// `/U` entry bytes (32 bytes for R2–R4; ≥ 48 bytes for R5–R6).
    pub u: &'a [u8],
    /// `/OE` entry bytes (32 bytes for R5–R6; empty when absent).
    pub oe: &'a [u8],
    /// `/UE` entry bytes (32 bytes for R5–R6; empty when absent).
    pub ue: &'a [u8],
    /// `/Perms` entry bytes (16 bytes for R5–R6; empty when absent).
    pub perms: &'a [u8],
    /// `/P` permissions bitfield (signed 32-bit integer).
    pub p: i32,
    /// `/EncryptMetadata` (defaults to `true` when absent).
    pub encrypt_metadata: bool,
    /// First element of the trailer `/ID` array (may be empty).
    pub file_id: &'a [u8],
    /// Stream decryption method (from `/StmF` via `/CF` for V4/V5; `Rc4` for V1/V2).
    pub stream_method: Method,
    /// String decryption method (from `/StrF` via `/CF` for V4/V5; `Rc4` for V1/V2).
    pub string_method: Method,
}

/// Authenticated PDF decryptor holding the derived file encryption key and methods.
#[derive(Clone)]
pub struct Decryptor {
    file_key: Vec<u8>,
    aes256_dec: Option<AesDecKey>,
    revision: i32,
    is_owner: bool,
    encrypt_metadata: bool,
    perms_verified: Option<bool>,
    stream_method: Method,
    string_method: Method,
}

impl fmt::Debug for Decryptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decryptor")
            .field("key_len", &self.file_key.len())
            .field("revision", &self.revision)
            .field("is_owner", &self.is_owner)
            .field("encrypt_metadata", &self.encrypt_metadata)
            .field("perms_verified", &self.perms_verified)
            .field("stream_method", &self.stream_method)
            .field("string_method", &self.string_method)
            .finish()
    }
}

impl Decryptor {
    /// Authenticates `password` against `params` (trying the user password first,
    /// then the owner password) and derives the file encryption key.
    ///
    /// Most encrypted PDFs open with `b""`. Returns [`Error::WrongPassword`]
    /// when neither password matches.
    pub fn new(params: &EncryptParams<'_>, password: &[u8]) -> Result<Decryptor, Error> {
        match (params.v, params.r) {
            (1 | 2 | 4, 2..=4) => Self::new_r2_to_r4(params, password),
            (5, 5 | 6) => Self::new_r5_to_r6(params, password),
            _ => Err(Error::UnsupportedRevision {
                v: params.v,
                r: params.r,
            }),
        }
    }

    fn new_r2_to_r4(params: &EncryptParams<'_>, password: &[u8]) -> Result<Decryptor, Error> {
        if params.o.is_empty() || params.u.is_empty() {
            return Err(Error::InvalidParameters("missing O or U entry"));
        }

        let o_entry = pad_or_truncate_32(params.o);
        let u_entry = pad_or_truncate_32(params.u);
        let key_len = if params.r == 2 {
            5
        } else {
            normalize_key_len_r3_r4(params.length_bits)
        };

        if let Some(file_key) = check_user_r2_r4(
            password,
            &o_entry,
            &u_entry,
            params.p,
            params.file_id,
            params.r,
            key_len,
            params.encrypt_metadata,
        ) {
            return Ok(Decryptor {
                file_key,
                aes256_dec: None,
                revision: params.r,
                is_owner: false,
                encrypt_metadata: params.encrypt_metadata,
                perms_verified: None,
                stream_method: params.stream_method,
                string_method: params.string_method,
            });
        }

        if let Some(file_key) = check_owner_r2_r4(
            password,
            &o_entry,
            &u_entry,
            params.p,
            params.file_id,
            params.r,
            key_len,
            params.encrypt_metadata,
        ) {
            return Ok(Decryptor {
                file_key,
                aes256_dec: None,
                revision: params.r,
                is_owner: true,
                encrypt_metadata: params.encrypt_metadata,
                perms_verified: None,
                stream_method: params.stream_method,
                string_method: params.string_method,
            });
        }

        Err(Error::WrongPassword)
    }

    fn new_r5_to_r6(params: &EncryptParams<'_>, password: &[u8]) -> Result<Decryptor, Error> {
        let pw = &password[..password.len().min(127)];
        let can_try_user = params.u.len() >= 48 && params.ue.len() >= 32;
        let can_try_owner =
            params.u.len() >= 48 && params.o.len() >= 48 && params.oe.len() >= 32;

        if !can_try_user && !can_try_owner {
            return Err(Error::InvalidParameters(
                "U/UE and O/OE entries too short for R5/R6",
            ));
        }

        let u48 = &params.u[..48];
        let mut found: Option<(Vec<u8>, bool)> = None;

        if can_try_user {
            let val_hash = hash_r5_r6(params.r, pw, &u48[32..40], &[]);
            if ct_eq(&val_hash, &u48[..32]) {
                let ik = hash_r5_r6(params.r, pw, &u48[40..48], &[]);
                let mut file_key = params.ue[..32].to_vec();
                let _ = aes_cbc_decrypt(&ik, &[0u8; 16], &mut file_key);
                found = Some((file_key, false));
            }
        }

        if found.is_none() && can_try_owner {
            let o48 = &params.o[..48];
            let val_hash = hash_r5_r6(params.r, pw, &o48[32..40], u48);
            if ct_eq(&val_hash, &o48[..32]) {
                let ik = hash_r5_r6(params.r, pw, &o48[40..48], u48);
                let mut file_key = params.oe[..32].to_vec();
                let _ = aes_cbc_decrypt(&ik, &[0u8; 16], &mut file_key);
                found = Some((file_key, true));
            }
        }

        let Some((file_key, is_owner)) = found else {
            return Err(Error::WrongPassword);
        };

        let perms_verified = verify_perms(&file_key, params.perms, params.p, params.encrypt_metadata);
        let aes256_dec = AesDecKey::new(&file_key).ok();

        Ok(Decryptor {
            file_key,
            aes256_dec,
            revision: params.r,
            is_owner,
            encrypt_metadata: params.encrypt_metadata,
            perms_verified,
            stream_method: params.stream_method,
            string_method: params.string_method,
        })
    }

    /// Returns the default decryption method for streams (`/StmF`).
    pub fn stream_method(&self) -> Method {
        self.stream_method
    }

    /// Returns the default decryption method for strings (`/StrF`).
    pub fn string_method(&self) -> Method {
        self.string_method
    }

    /// Returns the security handler revision (`2..=6`).
    pub fn revision(&self) -> i32 {
        self.revision
    }

    /// Returns `true` if authenticated via the owner password path.
    pub fn is_owner(&self) -> bool {
        self.is_owner
    }

    /// Returns whether document metadata is marked as encrypted (`/EncryptMetadata`).
    pub fn encrypt_metadata(&self) -> bool {
        self.encrypt_metadata
    }

    /// For R5/R6, returns `Some(true)` if `/Perms` was present and matched `/P`,
    /// `/EncryptMetadata`, and the `"adb"` marker; `Some(false)` if `/Perms` was
    /// present but mismatched or malformed; `None` if `/Perms` was absent or R ≤ 4.
    pub fn perms_verified(&self) -> Option<bool> {
        self.perms_verified
    }

    /// Returns the derived file encryption key bytes.
    pub fn file_key(&self) -> &[u8] {
        &self.file_key
    }

    /// Decrypts a string belonging to indirect object `(num, generation)`.
    pub fn decrypt_string(&self, num: u32, generation: u16, data: &[u8]) -> Vec<u8> {
        self.decrypt_with(self.string_method, num, generation, data)
    }

    /// Decrypts a whole stream's raw bytes (before stream filters).
    ///
    /// For AES methods, the first 16 bytes are the IV and PKCS#7 padding is
    /// stripped leniently.
    pub fn decrypt_stream(&self, num: u32, generation: u16, data: &[u8]) -> Vec<u8> {
        self.decrypt_with(self.stream_method, num, generation, data)
    }

    /// Decrypts `data` for indirect object `(num, generation)` with an explicit [`Method`].
    pub fn decrypt_with(&self, method: Method, num: u32, generation: u16, data: &[u8]) -> Vec<u8> {
        if data.is_empty() {
            return Vec::new();
        }

        match method {
            Method::Identity => data.to_vec(),
            Method::Rc4 => {
                let (obj_key, obj_key_len) = derive_object_key(&self.file_key, num, generation, false);
                let mut out = data.to_vec();
                rc4(&obj_key[..obj_key_len], &mut out);
                out
            }
            Method::AesV2 => {
                if data.len() < 32 {
                    return Vec::new();
                }
                let (obj_key, obj_key_len) = derive_object_key(&self.file_key, num, generation, true);
                let mut aes_key = [0u8; 16];
                aes_key[..obj_key_len].copy_from_slice(&obj_key[..obj_key_len]);
                let Ok(dec) = AesDecKey::new(&aes_key) else {
                    return Vec::new();
                };
                decrypt_aes_payload(&dec, data)
            }
            Method::AesV3 => {
                if data.len() < 32 {
                    return Vec::new();
                }
                if let Some(ref dec) = self.aes256_dec {
                    decrypt_aes_payload(dec, data)
                } else {
                    let mut aes_key = [0u8; 32];
                    let take = self.file_key.len().min(32);
                    aes_key[..take].copy_from_slice(&self.file_key[..take]);
                    let Ok(dec) = AesDecKey::new(&aes_key) else {
                        return Vec::new();
                    };
                    decrypt_aes_payload(&dec, data)
                }
            }
        }
    }
}

/// Normalizes `/Length` for R3/R4 into a valid key size in bytes (`5..=16`, i.e., `40..=128` bits).
///
/// Positive values `< 40` are treated as bytes (as used by V4 `/CF` `/Length`);
/// values `>= 40` are treated as bits and rounded down to whole bytes.
fn normalize_key_len_r3_r4(length_bits: i32) -> usize {
    if length_bits <= 0 {
        return 5;
    }
    let bytes = if length_bits < 40 {
        length_bits
    } else {
        length_bits / 8
    };
    bytes.clamp(5, 16) as usize
}

fn pad_or_truncate_32(src: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let n = src.len().min(32);
    out[..n].copy_from_slice(&src[..n]);
    out
}

fn pad_password(password: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let n = password.len().min(32);
    out[..n].copy_from_slice(&password[..n]);
    if n < 32 {
        out[n..32].copy_from_slice(&PASSWORD_PADDING[..32 - n]);
    }
    out
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Algorithm 2 (ISO 32000-1 §7.6.3.3): Computing a file encryption key for R2–R4.
fn algorithm_2(
    password: &[u8],
    o_entry: &[u8; 32],
    p: i32,
    file_id: &[u8],
    r: i32,
    key_len: usize,
    encrypt_metadata: bool,
) -> Vec<u8> {
    let padded = pad_password(password);
    let mut h = Md5::new();
    h.update(&padded);
    h.update(o_entry);
    h.update(&p.to_le_bytes());
    h.update(file_id);
    if r >= 4 && !encrypt_metadata {
        h.update(&[0xFF, 0xFF, 0xFF, 0xFF]);
    }
    let mut digest = h.finalize();

    if r >= 3 {
        for _ in 0..50 {
            digest = md5(&digest[..key_len]);
        }
    }

    digest[..key_len].to_vec()
}

/// Algorithms 4, 5, 6 (ISO 32000-1 §7.6.3.4): Authenticating the user password (R2–R4).
#[allow(clippy::too_many_arguments)]
fn check_user_r2_r4(
    password: &[u8],
    o_entry: &[u8; 32],
    u_entry: &[u8; 32],
    p: i32,
    file_id: &[u8],
    r: i32,
    key_len: usize,
    encrypt_metadata: bool,
) -> Option<Vec<u8>> {
    let key = algorithm_2(password, o_entry, p, file_id, r, key_len, encrypt_metadata);

    if r == 2 {
        let mut computed_u = PASSWORD_PADDING;
        rc4(&key, &mut computed_u);
        if ct_eq(&computed_u, u_entry) {
            return Some(key);
        }
    } else {
        let mut h = Md5::new();
        h.update(&PASSWORD_PADDING);
        h.update(file_id);
        let mut hash = h.finalize();

        rc4(&key, &mut hash);
        let mut temp_key = [0u8; 16];
        for i in 1u8..=19u8 {
            for (dst, &k) in temp_key[..key_len].iter_mut().zip(key.iter()) {
                *dst = k ^ i;
            }
            rc4(&temp_key[..key_len], &mut hash);
        }

        if ct_eq(&hash, &u_entry[..16]) {
            return Some(key);
        }
    }

    None
}

/// Algorithm 7 (ISO 32000-1 §7.6.3.4): Authenticating the owner password (R2–R4).
#[allow(clippy::too_many_arguments)]
fn check_owner_r2_r4(
    owner_password: &[u8],
    o_entry: &[u8; 32],
    u_entry: &[u8; 32],
    p: i32,
    file_id: &[u8],
    r: i32,
    key_len: usize,
    encrypt_metadata: bool,
) -> Option<Vec<u8>> {
    let padded = pad_password(owner_password);
    let mut digest = md5(&padded);
    if r >= 3 {
        // Algorithm 3 step c: 50 MD5 passes over all 16 bytes of the digest.
        for _ in 0..50 {
            digest = md5(&digest);
        }
    }
    let owner_key = &digest[..key_len];

    let mut recovered_user_pw = *o_entry;
    if r == 2 {
        rc4(owner_key, &mut recovered_user_pw);
    } else {
        let mut temp_key = [0u8; 16];
        for i in (0u8..=19u8).rev() {
            for (dst, &k) in temp_key[..key_len].iter_mut().zip(owner_key.iter()) {
                *dst = k ^ i;
            }
            rc4(&temp_key[..key_len], &mut recovered_user_pw);
        }
    }

    check_user_r2_r4(
        &recovered_user_pw,
        o_entry,
        u_entry,
        p,
        file_id,
        r,
        key_len,
        encrypt_metadata,
    )
}

/// Password/salt hash for R5 (plain SHA-256) and R6 (ISO 32000-2 Algorithm 2.B).
fn hash_r5_r6(r: i32, password: &[u8], salt: &[u8], u_data: &[u8]) -> [u8; 32] {
    if r == 5 {
        let mut h = Sha256::new();
        h.update(password);
        h.update(salt);
        h.update(u_data);
        h.finalize()
    } else {
        algorithm_2b(password, salt, u_data)
    }
}

/// Algorithm 2.B (ISO 32000-2 §7.6.4.3.4): Hardened hash for revision 6.
fn algorithm_2b(password: &[u8], salt: &[u8], u_data: &[u8]) -> [u8; 32] {
    let mut init = Sha256::new();
    init.update(password);
    init.update(salt);
    init.update(u_data);
    let first = init.finalize();

    let mut k_buf = [0u8; 64];
    k_buf[..32].copy_from_slice(&first);
    let mut k_len: usize = 32;

    let max_unit = password.len() + 64 + u_data.len();
    let mut e_buf = Vec::with_capacity(max_unit * 64);

    let mut round: u32 = 0;
    loop {
        e_buf.clear();
        let unit_len = password.len() + k_len + u_data.len();
        e_buf.reserve(unit_len * 64);
        for _ in 0..64 {
            e_buf.extend_from_slice(password);
            e_buf.extend_from_slice(&k_buf[..k_len]);
            e_buf.extend_from_slice(u_data);
        }

        let iv: [u8; 16] = k_buf[16..32].try_into().unwrap();
        let enc = AesEncKey::new(&k_buf[0..16]).expect("16-byte AES-128 key");
        enc.cbc_encrypt(&iv, &mut e_buf);

        let first16: [u8; 16] = e_buf[0..16].try_into().unwrap();
        let rem = u128::from_be_bytes(first16) % 3;

        match rem {
            0 => {
                let h = sha256(&e_buf);
                k_buf[..32].copy_from_slice(&h);
                k_len = 32;
            }
            1 => {
                let h = sha384(&e_buf);
                k_buf[..48].copy_from_slice(&h);
                k_len = 48;
            }
            _ => {
                let h = sha512(&e_buf);
                k_buf[..64].copy_from_slice(&h);
                k_len = 64;
            }
        }

        round += 1;
        let last_byte = *e_buf.last().unwrap() as u32;
        if round >= 64 && last_byte <= round - 32 {
            break;
        }
    }

    let mut out = [0u8; 32];
    out.copy_from_slice(&k_buf[..32]);
    out
}

/// Verifies the encrypted `/Perms` entry (ISO 32000-2 Algorithm 2.A step b).
fn verify_perms(file_key: &[u8], perms: &[u8], p: i32, encrypt_metadata: bool) -> Option<bool> {
    if perms.is_empty() {
        return None;
    }
    if perms.len() < 16 {
        return Some(false);
    }
    let mut block: [u8; 16] = perms[..16].try_into().unwrap();
    if aes_ecb_decrypt_block(file_key, &mut block).is_err() {
        return Some(false);
    }
    let dec_p = i32::from_le_bytes([block[0], block[1], block[2], block[3]]);
    let expected_meta = if encrypt_metadata { b'T' } else { b'F' };
    let valid = &block[9..12] == b"adb" && dec_p == p && block[8] == expected_meta;
    Some(valid)
}

/// Algorithm 1 (ISO 32000-1 §7.6.2): Per-object key derivation for RC4 and AESV2.
fn derive_object_key(file_key: &[u8], num: u32, generation: u16, is_aes: bool) -> ([u8; 16], usize) {
    let mut h = Md5::new();
    h.update(file_key);
    h.update(&[num as u8, (num >> 8) as u8, (num >> 16) as u8]);
    h.update(&[generation as u8, (generation >> 8) as u8]);
    if is_aes {
        h.update(b"sAlT");
    }
    let digest = h.finalize();
    let len = file_key.len().saturating_add(5).min(16);
    (digest, len)
}

fn decrypt_aes_payload(dec: &AesDecKey, data: &[u8]) -> Vec<u8> {
    let iv: [u8; 16] = data[0..16].try_into().unwrap();
    let ct = &data[16..];
    let whole_len = ct.len() & !15;
    if whole_len == 0 {
        return Vec::new();
    }
    let mut out = ct[..whole_len].to_vec();
    dec.cbc_decrypt(&iv, &mut out);
    strip_pkcs7_lenient(&mut out);
    out
}

fn strip_pkcs7_lenient(buf: &mut Vec<u8>) {
    let Some(&last) = buf.last() else {
        return;
    };
    let pad = last as usize;
    if (1..=16).contains(&pad)
        && pad <= buf.len()
        && buf[buf.len() - pad..].iter().all(|&b| b == last)
    {
        buf.truncate(buf.len() - pad);
    }
}
