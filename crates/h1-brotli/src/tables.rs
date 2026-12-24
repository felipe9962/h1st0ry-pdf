//! Static tables from RFC 7932: insert/copy lengths, block counts, distance short codes,
//! literal context lookup tables, static dictionary metadata, and word transforms.

/// Static dictionary bytes from RFC 7932 Appendix A (122,784 bytes, CRC-32 `0x5136cb04`).
pub const DICT: &[u8; 122_784] = include_bytes!("dictionary.bin");

/// Bit-depth of static dictionary word count for each length `0..=24` (RFC 7932 Appendix A).
pub const NDBITS: [u8; 25] = [
    0, 0, 0, 0, 10, 10, 11, 11, 10, 10, 10, 10, 10, 9, 9, 8, 7, 7, 8, 7, 7, 6, 6, 5, 5,
];

/// Starting byte offset in [`DICT`] for words of each length `0..=24` (RFC 7932 §8).
pub const DOFFSET: [usize; 25] = {
    let mut off = [0usize; 25];
    let mut len = 4usize;
    while len < 24 {
        off[len + 1] = off[len] + len * (1usize << NDBITS[len]);
        len += 1;
    }
    off
};

/// Base values for the 24 insert length codes (RFC 7932 §5).
const INSERT_BASE: [u32; 24] = [
    0, 1, 2, 3, 4, 5, 6, 8, 10, 14, 18, 26, 34, 50, 66, 98, 130, 194, 322, 578, 1090, 2114, 6210,
    22594,
];

/// Extra bit counts for the 24 insert length codes (RFC 7932 §5).
const INSERT_EXTRA: [u8; 24] = [
    0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 12, 14, 24,
];

/// Base values for the 24 copy length codes (RFC 7932 §5).
const COPY_BASE: [u32; 24] = [
    2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 14, 18, 22, 30, 38, 54, 70, 102, 134, 198, 326, 582, 1094,
    2118,
];

/// Extra bit counts for the 24 copy length codes (RFC 7932 §5).
const COPY_EXTRA: [u8; 24] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 24,
];

/// Decoded parameters for one insert-and-copy symbol `0..704`.
#[derive(Clone, Copy)]
pub struct IacEntry {
    pub insert_base: u32,
    pub copy_base: u32,
    pub insert_extra: u8,
    pub copy_extra: u8,
}

/// Lookup table mapping each of the 704 insert-and-copy symbols to its base lengths and extra bits.
/// Symbols `0..128` also imply distance code 0 (reuse last distance).
pub const IAC_TABLE: [IacEntry; 704] = {
    const CELL_INSERT: [usize; 11] = [0, 0, 0, 0, 8, 8, 0, 16, 8, 16, 16];
    const CELL_COPY: [usize; 11] = [0, 8, 0, 8, 0, 8, 16, 0, 16, 8, 16];
    let mut table = [IacEntry {
        insert_base: 0,
        copy_base: 0,
        insert_extra: 0,
        copy_extra: 0,
    }; 704];
    let mut sym = 0usize;
    while sym < 704 {
        let cell = sym >> 6;
        let ic = CELL_INSERT[cell] + ((sym >> 3) & 7);
        let cc = CELL_COPY[cell] + (sym & 7);
        table[sym] = IacEntry {
            insert_base: INSERT_BASE[ic],
            copy_base: COPY_BASE[cc],
            insert_extra: INSERT_EXTRA[ic],
            copy_extra: COPY_EXTRA[cc],
        };
        sym += 1;
    }
    table
};

/// Base block counts for the 26 block-count codes (RFC 7932 §6).
pub const BLOCK_COUNT_BASE: [u32; 26] = [
    1, 5, 9, 13, 17, 25, 33, 41, 49, 65, 81, 97, 113, 145, 177, 209, 241, 305, 369, 497, 753,
    1265, 2289, 4337, 8433, 16625,
];

/// Extra bit counts for the 26 block-count codes (RFC 7932 §6).
pub const BLOCK_COUNT_EXTRA: [u8; 26] = [
    2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 7, 8, 9, 10, 11, 12, 13, 24,
];

/// Ring-buffer offset (`+3` = last, `+2` = 2nd-to-last, `+1` = 3rd-to-last, `+0` = 4th-to-last)
/// for the 16 special distance codes (RFC 7932 §4).
pub const DIST_SHORT_IDX: [usize; 16] = [3, 2, 1, 0, 3, 3, 3, 3, 3, 3, 2, 2, 2, 2, 2, 2];

/// Signed delta added to the ring-buffer distance for the 16 special distance codes (RFC 7932 §4).
pub const DIST_SHORT_DELTA: [i32; 16] = [0, 0, 0, 0, -1, 1, -2, 2, -3, 3, -1, 1, -2, 2, -3, 3];

/// Context lookup table `Lut0` from RFC 7932 §7.1 (CRC-32 `0x8e91efb7`).
pub const LUT0: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 0, 0, 4, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    8, 12, 16, 12, 12, 20, 12, 16, 24, 28, 12, 12, 32, 12, 36, 12,
    44, 44, 44, 44, 44, 44, 44, 44, 44, 44, 32, 32, 24, 40, 28, 12,
    12, 48, 52, 52, 52, 48, 52, 52, 52, 48, 52, 52, 52, 52, 52, 48,
    52, 52, 52, 52, 52, 48, 52, 52, 52, 52, 52, 24, 12, 28, 12, 12,
    12, 56, 60, 60, 60, 56, 60, 60, 60, 56, 60, 60, 60, 60, 60, 56,
    60, 60, 60, 60, 60, 56, 60, 60, 60, 60, 60, 24, 12, 28, 12, 0,
    0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1,
    0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1,
    0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1,
    0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1,
    2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3,
    2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3,
    2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3,
    2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3,
];

/// Context lookup table `Lut1` from RFC 7932 §7.1 (CRC-32 `0xd01a32f4`).
pub const LUT1: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1,
    1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1,
    1, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3,
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 1, 1, 1, 1, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
];

/// Context lookup table `Lut2` from RFC 7932 §7.1 (CRC-32 `0x0dd7a0d6`).
pub const LUT2: [u8; 256] = [
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3,
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3,
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3,
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3,
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
    6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 7,
];

/// Branchless context ID lookup pair `[lut_p1, lut_p2]` for each context mode:
/// `0 = LSB6`, `1 = MSB6`, `2 = UTF8`, `3 = Signed`.
/// For any mode, `cid = CONTEXT_LUT[mode][0][p1] | CONTEXT_LUT[mode][1][p2]`.
pub const CONTEXT_LUT: [[[u8; 256]; 2]; 4] = {
    let mut t = [[[0u8; 256]; 2]; 4];
    let mut i = 0usize;
    while i < 256 {
        // Mode 0: LSB6
        t[0][0][i] = (i as u8) & 0x3f;
        t[0][1][i] = 0;
        // Mode 1: MSB6
        t[1][0][i] = (i as u8) >> 2;
        t[1][1][i] = 0;
        // Mode 2: UTF8
        t[2][0][i] = LUT0[i];
        t[2][1][i] = LUT1[i];
        // Mode 3: Signed
        t[3][0][i] = LUT2[i] << 3;
        t[3][1][i] = LUT2[i];
        i += 1;
    }
    t
};

/// Elementary static-dictionary word transform (RFC 7932 §8 & Appendix B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TransformOp {
    Identity = 0,
    FermentFirst = 1,
    FermentAll = 2,
    OmitFirst1 = 3,
    OmitFirst2 = 4,
    OmitFirst3 = 5,
    OmitFirst4 = 6,
    OmitFirst5 = 7,
    OmitFirst6 = 8,
    OmitFirst7 = 9,
    #[allow(dead_code)]
    OmitFirst8 = 10,
    OmitFirst9 = 11,
    OmitLast1 = 12,
    OmitLast2 = 13,
    OmitLast3 = 14,
    OmitLast4 = 15,
    OmitLast5 = 16,
    OmitLast6 = 17,
    OmitLast7 = 18,
    OmitLast8 = 19,
    OmitLast9 = 20,
}

/// One of the 121 word transforms in RFC 7932 Appendix B.
#[derive(Clone, Copy)]
pub struct Transform {
    pub prefix: &'static [u8],
    pub op: TransformOp,
    pub suffix: &'static [u8],
}

macro_rules! tr {
    ($p:expr, $op:ident, $s:expr) => {
        Transform {
            prefix: $p,
            op: TransformOp::$op,
            suffix: $s,
        }
    };
}

/// All 121 static dictionary word transformations (RFC 7932 Appendix B, CRC-32 `0x3d965f81`).
pub const TRANSFORMS: [Transform; 121] = [
    tr!(b"", Identity, b""),
    tr!(b"", Identity, b" "),
    tr!(b" ", Identity, b" "),
    tr!(b"", OmitFirst1, b""),
    tr!(b"", FermentFirst, b" "),
    tr!(b"", Identity, b" the "),
    tr!(b" ", Identity, b""),
    tr!(b"s ", Identity, b" "),
    tr!(b"", Identity, b" of "),
    tr!(b"", FermentFirst, b""),
    tr!(b"", Identity, b" and "),
    tr!(b"", OmitFirst2, b""),
    tr!(b"", OmitLast1, b""),
    tr!(b", ", Identity, b" "),
    tr!(b"", Identity, b", "),
    tr!(b" ", FermentFirst, b" "),
    tr!(b"", Identity, b" in "),
    tr!(b"", Identity, b" to "),
    tr!(b"e ", Identity, b" "),
    tr!(b"", Identity, b"\""),
    tr!(b"", Identity, b"."),
    tr!(b"", Identity, b"\">"),
    tr!(b"", Identity, b"\n"),
    tr!(b"", OmitLast3, b""),
    tr!(b"", Identity, b"]"),
    tr!(b"", Identity, b" for "),
    tr!(b"", OmitFirst3, b""),
    tr!(b"", OmitLast2, b""),
    tr!(b"", Identity, b" a "),
    tr!(b"", Identity, b" that "),
    tr!(b" ", FermentFirst, b""),
    tr!(b"", Identity, b". "),
    tr!(b".", Identity, b""),
    tr!(b" ", Identity, b", "),
    tr!(b"", OmitFirst4, b""),
    tr!(b"", Identity, b" with "),
    tr!(b"", Identity, b"'"),
    tr!(b"", Identity, b" from "),
    tr!(b"", Identity, b" by "),
    tr!(b"", OmitFirst5, b""),
    tr!(b"", OmitFirst6, b""),
    tr!(b" the ", Identity, b""),
    tr!(b"", OmitLast4, b""),
    tr!(b"", Identity, b". The "),
    tr!(b"", FermentAll, b""),
    tr!(b"", Identity, b" on "),
    tr!(b"", Identity, b" as "),
    tr!(b"", Identity, b" is "),
    tr!(b"", OmitLast7, b""),
    tr!(b"", OmitLast1, b"ing "),
    tr!(b"", Identity, b"\n\t"),
    tr!(b"", Identity, b":"),
    tr!(b" ", Identity, b". "),
    tr!(b"", Identity, b"ed "),
    tr!(b"", OmitFirst9, b""),
    tr!(b"", OmitFirst7, b""),
    tr!(b"", OmitLast6, b""),
    tr!(b"", Identity, b"("),
    tr!(b"", FermentFirst, b", "),
    tr!(b"", OmitLast8, b""),
    tr!(b"", Identity, b" at "),
    tr!(b"", Identity, b"ly "),
    tr!(b" the ", Identity, b" of "),
    tr!(b"", OmitLast5, b""),
    tr!(b"", OmitLast9, b""),
    tr!(b" ", FermentFirst, b", "),
    tr!(b"", FermentFirst, b"\""),
    tr!(b".", Identity, b"("),
    tr!(b"", FermentAll, b" "),
    tr!(b"", FermentFirst, b"\">"),
    tr!(b"", Identity, b"=\""),
    tr!(b" ", Identity, b"."),
    tr!(b".com/", Identity, b""),
    tr!(b" the ", Identity, b" of the "),
    tr!(b"", FermentFirst, b"'"),
    tr!(b"", Identity, b". This "),
    tr!(b"", Identity, b","),
    tr!(b".", Identity, b" "),
    tr!(b"", FermentFirst, b"("),
    tr!(b"", FermentFirst, b"."),
    tr!(b"", Identity, b" not "),
    tr!(b" ", Identity, b"=\""),
    tr!(b"", Identity, b"er "),
    tr!(b" ", FermentAll, b" "),
    tr!(b"", Identity, b"al "),
    tr!(b" ", FermentAll, b""),
    tr!(b"", Identity, b"='"),
    tr!(b"", FermentAll, b"\""),
    tr!(b"", FermentFirst, b". "),
    tr!(b" ", Identity, b"("),
    tr!(b"", Identity, b"ful "),
    tr!(b" ", FermentFirst, b". "),
    tr!(b"", Identity, b"ive "),
    tr!(b"", Identity, b"less "),
    tr!(b"", FermentAll, b"'"),
    tr!(b"", Identity, b"est "),
    tr!(b" ", FermentFirst, b"."),
    tr!(b"", FermentAll, b"\">"),
    tr!(b" ", Identity, b"='"),
    tr!(b"", FermentFirst, b","),
    tr!(b"", Identity, b"ize "),
    tr!(b"", FermentAll, b"."),
    tr!(b"\xc2\xa0", Identity, b""),
    tr!(b" ", Identity, b","),
    tr!(b"", FermentFirst, b"=\""),
    tr!(b"", FermentAll, b"=\""),
    tr!(b"", Identity, b"ous "),
    tr!(b"", FermentAll, b", "),
    tr!(b"", FermentFirst, b"='"),
    tr!(b" ", FermentFirst, b","),
    tr!(b" ", FermentAll, b"=\""),
    tr!(b" ", FermentAll, b", "),
    tr!(b"", FermentAll, b","),
    tr!(b"", FermentAll, b"("),
    tr!(b"", FermentAll, b". "),
    tr!(b" ", FermentAll, b"."),
    tr!(b"", FermentAll, b"='"),
    tr!(b" ", FermentAll, b". "),
    tr!(b" ", FermentFirst, b"=\""),
    tr!(b" ", FermentAll, b"='"),
    tr!(b" ", FermentFirst, b"='"),
];

#[inline]
fn ferment_at(word: &mut [u8], pos: usize) -> usize {
    let b = word[pos];
    if b < 192 {
        if (97..=122).contains(&b) {
            word[pos] = b ^ 32;
        }
        1
    } else if b < 224 {
        if pos + 1 < word.len() {
            word[pos + 1] ^= 32;
        }
        2
    } else {
        if pos + 2 < word.len() {
            word[pos + 2] ^= 5;
        }
        3
    }
}

/// Applies static dictionary transform `transform_id` (`0..=120`) to `base_word` (len `4..=24`),
/// writing the result into `out` (which must have length `>= 38`) and returning its byte length (`0..=37`).
#[inline]
pub fn apply_transform(base_word: &[u8], transform_id: usize, out: &mut [u8]) -> usize {
    debug_assert!(out.len() >= 38);
    let t = &TRANSFORMS[transform_id];
    let mut pos = 0usize;

    if !t.prefix.is_empty() {
        out[..t.prefix.len()].copy_from_slice(t.prefix);
        pos += t.prefix.len();
    }

    let op = t.op as u8;
    let body = match op {
        0..=2 => base_word,
        3..=11 => {
            let skip = (op as usize - 2).min(base_word.len());
            &base_word[skip..]
        }
        _ => {
            let keep = base_word.len().saturating_sub(op as usize - 11);
            &base_word[..keep]
        }
    };

    if !body.is_empty() {
        let dst = &mut out[pos..pos + body.len()];
        dst.copy_from_slice(body);
        if op == TransformOp::FermentFirst as u8 {
            ferment_at(dst, 0);
        } else if op == TransformOp::FermentAll as u8 {
            let mut i = 0;
            while i < dst.len() {
                i += ferment_at(dst, i);
            }
        }
        pos += body.len();
    }

    if !t.suffix.is_empty() {
        out[pos..pos + t.suffix.len()].copy_from_slice(t.suffix);
        pos += t.suffix.len();
    }

    pos
}
