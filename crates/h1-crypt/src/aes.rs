//! FIPS 197 AES-128 / AES-256 and NIST SP 800-38A ECB / CBC modes.
//!
//! Uses compile-time generated S-boxes and T-tables computed directly from
//! GF(2^8) arithmetic modulo x^8 + x^4 + x^3 + x + 1 (0x11b).

use crate::Error;

const fn xtime(a: u8) -> u8 {
    let shifted = a << 1;
    if (a & 0x80) != 0 {
        shifted ^ 0x1b
    } else {
        shifted
    }
}

const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut acc = 0u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            acc ^= a;
        }
        a = xtime(a);
        b >>= 1;
        i += 1;
    }
    acc
}

/// Multiplicative inverse in GF(2^8) (a^254), with 0 mapped to 0.
const fn gf_inv(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    let a2 = gf_mul(a, a);
    let a4 = gf_mul(a2, a2);
    let a8 = gf_mul(a4, a4);
    let a16 = gf_mul(a8, a8);
    let a32 = gf_mul(a16, a16);
    let a64 = gf_mul(a32, a32);
    let a128 = gf_mul(a64, a64);
    let mut r = gf_mul(a2, a4);
    r = gf_mul(r, a8);
    r = gf_mul(r, a16);
    r = gf_mul(r, a32);
    r = gf_mul(r, a64);
    gf_mul(r, a128)
}

const fn make_sbox() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let inv = gf_inv(i as u8);
        table[i] = inv
            ^ inv.rotate_left(1)
            ^ inv.rotate_left(2)
            ^ inv.rotate_left(3)
            ^ inv.rotate_left(4)
            ^ 0x63;
        i += 1;
    }
    table
}

const fn make_inv_sbox(sbox: &[u8; 256]) -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        table[sbox[i] as usize] = i as u8;
        i += 1;
    }
    table
}

const fn make_te0(sbox: &[u8; 256]) -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let s = sbox[i];
        let s2 = xtime(s);
        let s3 = s2 ^ s;
        table[i] = ((s2 as u32) << 24) | ((s as u32) << 16) | ((s as u32) << 8) | (s3 as u32);
        i += 1;
    }
    table
}

const fn make_td0(inv_sbox: &[u8; 256]) -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let s = inv_sbox[i];
        let s0e = gf_mul(s, 0x0e);
        let s09 = gf_mul(s, 0x09);
        let s0d = gf_mul(s, 0x0d);
        let s0b = gf_mul(s, 0x0b);
        table[i] = ((s0e as u32) << 24)
            | ((s09 as u32) << 16)
            | ((s0d as u32) << 8)
            | (s0b as u32);
        i += 1;
    }
    table
}

const fn rotate_table(src: &[u32; 256], bits: u32) -> [u32; 256] {
    let mut dst = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        dst[i] = src[i].rotate_right(bits);
        i += 1;
    }
    dst
}

const SBOX: [u8; 256] = make_sbox();
const INV_SBOX: [u8; 256] = make_inv_sbox(&SBOX);

const TE0: [u32; 256] = make_te0(&SBOX);
const TE1: [u32; 256] = rotate_table(&TE0, 8);
const TE2: [u32; 256] = rotate_table(&TE0, 16);
const TE3: [u32; 256] = rotate_table(&TE0, 24);

const TD0: [u32; 256] = make_td0(&INV_SBOX);
const TD1: [u32; 256] = rotate_table(&TD0, 8);
const TD2: [u32; 256] = rotate_table(&TD0, 16);
const TD3: [u32; 256] = rotate_table(&TD0, 24);

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

#[inline]
fn sub_word(w: u32) -> u32 {
    ((SBOX[(w >> 24) as u8 as usize] as u32) << 24)
        | ((SBOX[(w >> 16) as u8 as usize] as u32) << 16)
        | ((SBOX[(w >> 8) as u8 as usize] as u32) << 8)
        | (SBOX[w as u8 as usize] as u32)
}

#[inline]
fn inv_mix_col(w: u32) -> u32 {
    TD0[SBOX[(w >> 24) as u8 as usize] as usize]
        ^ TD1[SBOX[(w >> 16) as u8 as usize] as usize]
        ^ TD2[SBOX[(w >> 8) as u8 as usize] as usize]
        ^ TD3[SBOX[w as u8 as usize] as usize]
}

#[derive(Clone, Copy)]
enum Rounds {
    Aes128,
    Aes256,
}

fn expand_enc_schedule(key: &[u8]) -> Result<([[u32; 4]; 15], Rounds), Error> {
    let (nk, nr, rounds) = match key.len() {
        16 => (4usize, 10usize, Rounds::Aes128),
        32 => (8usize, 14usize, Rounds::Aes256),
        n => return Err(Error::InvalidKeyLength(n)),
    };

    let mut w = [0u32; 60];
    for i in 0..nk {
        w[i] = u32::from_be_bytes([
            key[4 * i],
            key[4 * i + 1],
            key[4 * i + 2],
            key[4 * i + 3],
        ]);
    }

    let total_words = 4 * (nr + 1);
    for i in nk..total_words {
        let mut temp = w[i - 1];
        if i % nk == 0 {
            temp = sub_word(temp.rotate_left(8)) ^ ((RCON[i / nk - 1] as u32) << 24);
        } else if nk == 8 && (i & 7) == 4 {
            temp = sub_word(temp);
        }
        w[i] = w[i - nk] ^ temp;
    }

    let mut rk = [[0u32; 4]; 15];
    for (r, dst) in rk.iter_mut().enumerate().take(nr + 1) {
        *dst = [w[4 * r], w[4 * r + 1], w[4 * r + 2], w[4 * r + 3]];
    }

    Ok((rk, rounds))
}

/// Expanded AES encryption key schedule (AES-128 or AES-256).
#[derive(Clone)]
pub(crate) struct AesEncKey {
    rk: [[u32; 4]; 15],
    rounds: Rounds,
}

impl AesEncKey {
    pub(crate) fn new(key: &[u8]) -> Result<Self, Error> {
        let (rk, rounds) = expand_enc_schedule(key)?;
        Ok(Self { rk, rounds })
    }

    #[inline(always)]
    fn encrypt_words_const<const NR: usize>(
        rk: &[[u32; 4]; 15],
        mut s0: u32,
        mut s1: u32,
        mut s2: u32,
        mut s3: u32,
    ) -> [u32; 4] {
        s0 ^= rk[0][0];
        s1 ^= rk[0][1];
        s2 ^= rk[0][2];
        s3 ^= rk[0][3];

        for k in &rk[1..NR] {
            let t0 = TE0[(s0 >> 24) as u8 as usize]
                ^ TE1[(s1 >> 16) as u8 as usize]
                ^ TE2[(s2 >> 8) as u8 as usize]
                ^ TE3[s3 as u8 as usize]
                ^ k[0];
            let t1 = TE0[(s1 >> 24) as u8 as usize]
                ^ TE1[(s2 >> 16) as u8 as usize]
                ^ TE2[(s3 >> 8) as u8 as usize]
                ^ TE3[s0 as u8 as usize]
                ^ k[1];
            let t2 = TE0[(s2 >> 24) as u8 as usize]
                ^ TE1[(s3 >> 16) as u8 as usize]
                ^ TE2[(s0 >> 8) as u8 as usize]
                ^ TE3[s1 as u8 as usize]
                ^ k[2];
            let t3 = TE0[(s3 >> 24) as u8 as usize]
                ^ TE1[(s0 >> 16) as u8 as usize]
                ^ TE2[(s1 >> 8) as u8 as usize]
                ^ TE3[s2 as u8 as usize]
                ^ k[3];
            s0 = t0;
            s1 = t1;
            s2 = t2;
            s3 = t3;
        }

        let last = rk[NR];
        let out0 = (((SBOX[(s0 >> 24) as u8 as usize] as u32) << 24)
            | ((SBOX[(s1 >> 16) as u8 as usize] as u32) << 16)
            | ((SBOX[(s2 >> 8) as u8 as usize] as u32) << 8)
            | (SBOX[s3 as u8 as usize] as u32))
            ^ last[0];
        let out1 = (((SBOX[(s1 >> 24) as u8 as usize] as u32) << 24)
            | ((SBOX[(s2 >> 16) as u8 as usize] as u32) << 16)
            | ((SBOX[(s3 >> 8) as u8 as usize] as u32) << 8)
            | (SBOX[s0 as u8 as usize] as u32))
            ^ last[1];
        let out2 = (((SBOX[(s2 >> 24) as u8 as usize] as u32) << 24)
            | ((SBOX[(s3 >> 16) as u8 as usize] as u32) << 16)
            | ((SBOX[(s0 >> 8) as u8 as usize] as u32) << 8)
            | (SBOX[s1 as u8 as usize] as u32))
            ^ last[2];
        let out3 = (((SBOX[(s3 >> 24) as u8 as usize] as u32) << 24)
            | ((SBOX[(s0 >> 16) as u8 as usize] as u32) << 16)
            | ((SBOX[(s1 >> 8) as u8 as usize] as u32) << 8)
            | (SBOX[s2 as u8 as usize] as u32))
            ^ last[3];
        [out0, out1, out2, out3]
    }

    pub(crate) fn encrypt_block(&self, block: &mut [u8; 16]) {
        let [s0, s1, s2, s3] = load_words(block);
        let out = match self.rounds {
            Rounds::Aes128 => Self::encrypt_words_const::<10>(&self.rk, s0, s1, s2, s3),
            Rounds::Aes256 => Self::encrypt_words_const::<14>(&self.rk, s0, s1, s2, s3),
        };
        store_words(block, out);
    }

    fn cbc_encrypt_const<const NR: usize>(rk: &[[u32; 4]; 15], iv: &[u8; 16], data: &mut [u8]) {
        let [mut p0, mut p1, mut p2, mut p3] = load_words(iv);
        let (blocks, _) = data.as_chunks_mut::<16>();
        for blk in blocks {
            let [x0, x1, x2, x3] = load_words(blk);
            let out = Self::encrypt_words_const::<NR>(rk, x0 ^ p0, x1 ^ p1, x2 ^ p2, x3 ^ p3);
            store_words(blk, out);
            p0 = out[0];
            p1 = out[1];
            p2 = out[2];
            p3 = out[3];
        }
    }

    pub(crate) fn cbc_encrypt(&self, iv: &[u8; 16], data: &mut [u8]) {
        match self.rounds {
            Rounds::Aes128 => Self::cbc_encrypt_const::<10>(&self.rk, iv, data),
            Rounds::Aes256 => Self::cbc_encrypt_const::<14>(&self.rk, iv, data),
        }
    }
}

/// Expanded AES Equivalent Inverse Cipher decryption key schedule (AES-128 or AES-256).
#[derive(Clone)]
pub(crate) struct AesDecKey {
    drk: [[u32; 4]; 15],
    rounds: Rounds,
}

impl AesDecKey {
    pub(crate) fn new(key: &[u8]) -> Result<Self, Error> {
        let (rk, rounds) = expand_enc_schedule(key)?;
        let nr = match rounds {
            Rounds::Aes128 => 10,
            Rounds::Aes256 => 14,
        };
        let mut drk = [[0u32; 4]; 15];

        drk[0] = rk[nr];
        for r in 1..nr {
            let src = rk[nr - r];
            drk[r] = [
                inv_mix_col(src[0]),
                inv_mix_col(src[1]),
                inv_mix_col(src[2]),
                inv_mix_col(src[3]),
            ];
        }
        drk[nr] = rk[0];

        Ok(Self { drk, rounds })
    }

    #[inline(always)]
    fn decrypt_words_const<const NR: usize>(
        drk: &[[u32; 4]; 15],
        mut s0: u32,
        mut s1: u32,
        mut s2: u32,
        mut s3: u32,
    ) -> [u32; 4] {
        s0 ^= drk[0][0];
        s1 ^= drk[0][1];
        s2 ^= drk[0][2];
        s3 ^= drk[0][3];

        for k in &drk[1..NR] {
            let t0 = TD0[(s0 >> 24) as u8 as usize]
                ^ TD1[(s3 >> 16) as u8 as usize]
                ^ TD2[(s2 >> 8) as u8 as usize]
                ^ TD3[s1 as u8 as usize]
                ^ k[0];
            let t1 = TD0[(s1 >> 24) as u8 as usize]
                ^ TD1[(s0 >> 16) as u8 as usize]
                ^ TD2[(s3 >> 8) as u8 as usize]
                ^ TD3[s2 as u8 as usize]
                ^ k[1];
            let t2 = TD0[(s2 >> 24) as u8 as usize]
                ^ TD1[(s1 >> 16) as u8 as usize]
                ^ TD2[(s0 >> 8) as u8 as usize]
                ^ TD3[s3 as u8 as usize]
                ^ k[2];
            let t3 = TD0[(s3 >> 24) as u8 as usize]
                ^ TD1[(s2 >> 16) as u8 as usize]
                ^ TD2[(s1 >> 8) as u8 as usize]
                ^ TD3[s0 as u8 as usize]
                ^ k[3];
            s0 = t0;
            s1 = t1;
            s2 = t2;
            s3 = t3;
        }

        let last = drk[NR];
        let out0 = (((INV_SBOX[(s0 >> 24) as u8 as usize] as u32) << 24)
            | ((INV_SBOX[(s3 >> 16) as u8 as usize] as u32) << 16)
            | ((INV_SBOX[(s2 >> 8) as u8 as usize] as u32) << 8)
            | (INV_SBOX[s1 as u8 as usize] as u32))
            ^ last[0];
        let out1 = (((INV_SBOX[(s1 >> 24) as u8 as usize] as u32) << 24)
            | ((INV_SBOX[(s0 >> 16) as u8 as usize] as u32) << 16)
            | ((INV_SBOX[(s3 >> 8) as u8 as usize] as u32) << 8)
            | (INV_SBOX[s2 as u8 as usize] as u32))
            ^ last[1];
        let out2 = (((INV_SBOX[(s2 >> 24) as u8 as usize] as u32) << 24)
            | ((INV_SBOX[(s1 >> 16) as u8 as usize] as u32) << 16)
            | ((INV_SBOX[(s0 >> 8) as u8 as usize] as u32) << 8)
            | (INV_SBOX[s3 as u8 as usize] as u32))
            ^ last[2];
        let out3 = (((INV_SBOX[(s3 >> 24) as u8 as usize] as u32) << 24)
            | ((INV_SBOX[(s2 >> 16) as u8 as usize] as u32) << 16)
            | ((INV_SBOX[(s1 >> 8) as u8 as usize] as u32) << 8)
            | (INV_SBOX[s0 as u8 as usize] as u32))
            ^ last[3];
        [out0, out1, out2, out3]
    }

    pub(crate) fn decrypt_block(&self, block: &mut [u8; 16]) {
        let [s0, s1, s2, s3] = load_words(block);
        let out = match self.rounds {
            Rounds::Aes128 => Self::decrypt_words_const::<10>(&self.drk, s0, s1, s2, s3),
            Rounds::Aes256 => Self::decrypt_words_const::<14>(&self.drk, s0, s1, s2, s3),
        };
        store_words(block, out);
    }

    fn cbc_decrypt_const<const NR: usize>(drk: &[[u32; 4]; 15], iv: &[u8; 16], data: &mut [u8]) {
        let [mut p0, mut p1, mut p2, mut p3] = load_words(iv);
        let (blocks, _) = data.as_chunks_mut::<16>();
        for blk in blocks {
            let c = load_words(blk);
            let d = Self::decrypt_words_const::<NR>(drk, c[0], c[1], c[2], c[3]);
            store_words(blk, [d[0] ^ p0, d[1] ^ p1, d[2] ^ p2, d[3] ^ p3]);
            p0 = c[0];
            p1 = c[1];
            p2 = c[2];
            p3 = c[3];
        }
    }

    pub(crate) fn cbc_decrypt(&self, iv: &[u8; 16], data: &mut [u8]) {
        match self.rounds {
            Rounds::Aes128 => Self::cbc_decrypt_const::<10>(&self.drk, iv, data),
            Rounds::Aes256 => Self::cbc_decrypt_const::<14>(&self.drk, iv, data),
        }
    }
}

#[inline(always)]
fn load_words(block: &[u8; 16]) -> [u32; 4] {
    [
        u32::from_be_bytes([block[0], block[1], block[2], block[3]]),
        u32::from_be_bytes([block[4], block[5], block[6], block[7]]),
        u32::from_be_bytes([block[8], block[9], block[10], block[11]]),
        u32::from_be_bytes([block[12], block[13], block[14], block[15]]),
    ]
}

#[inline(always)]
fn store_words(block: &mut [u8; 16], words: [u32; 4]) {
    block[0..4].copy_from_slice(&words[0].to_be_bytes());
    block[4..8].copy_from_slice(&words[1].to_be_bytes());
    block[8..12].copy_from_slice(&words[2].to_be_bytes());
    block[12..16].copy_from_slice(&words[3].to_be_bytes());
}

/// AES-CBC decryption in place without padding removal.
///
/// `key` must be 16 (AES-128) or 32 (AES-256) bytes. If `data.len()` is not a
/// multiple of 16, it is rounded down to a multiple of 16 and any trailing
/// partial block is left untouched.
pub fn aes_cbc_decrypt(key: &[u8], iv: &[u8; 16], data: &mut [u8]) -> Result<(), Error> {
    let dec = AesDecKey::new(key)?;
    dec.cbc_decrypt(iv, data);
    Ok(())
}

/// AES-CBC encryption in place without padding addition.
///
/// `key` must be 16 (AES-128) or 32 (AES-256) bytes. If `data.len()` is not a
/// multiple of 16, it is rounded down to a multiple of 16 and any trailing
/// partial block is left untouched.
pub fn aes_cbc_encrypt(key: &[u8], iv: &[u8; 16], data: &mut [u8]) -> Result<(), Error> {
    let enc = AesEncKey::new(key)?;
    enc.cbc_encrypt(iv, data);
    Ok(())
}

/// Decrypts a single 16-byte block in place with AES-ECB (AES-128 or AES-256).
pub fn aes_ecb_decrypt_block(key: &[u8], block: &mut [u8; 16]) -> Result<(), Error> {
    let dec = AesDecKey::new(key)?;
    dec.decrypt_block(block);
    Ok(())
}

/// Encrypts a single 16-byte block in place with AES-ECB (AES-128 or AES-256).
pub fn aes_ecb_encrypt_block(key: &[u8], block: &mut [u8; 16]) -> Result<(), Error> {
    let enc = AesEncKey::new(key)?;
    enc.encrypt_block(block);
    Ok(())
}
