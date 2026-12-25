//! Numbers as nearly all are written, read with no branches on how many digits they have, so that
//! several in a row are read at once.
//!
//! Vector versions for x86-64 (AVX2, for code that has found out that it is there) and AArch64
//! (NEON), and a scalar one. Each says what `code::number` says, or nothing at all.

#[cfg(any(test, not(target_arch = "aarch64")))]
use h1_core::lexer::is_regular;

pub static POW10: [f64; 20] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19,
];

pub static POW10_INT: [u64; 9] = [1, 10, 100, 1_000, 10_000, 100_000, 1_000_000, 10_000_000, 100_000_000];

/// The number written at the start of `h`: at most a minus sign, up to seven digits, and up to seven
/// more after a dot.
#[cfg(any(test, not(target_arch = "aarch64")))]
#[inline(always)]
pub fn plain(h: &[u8; 32]) -> Option<f64> {
    // SAFETY: every load starts below 1 + 8 + 1 + 8 bytes from the start.
    let at = |i: usize| unsafe { u64::from_le(h.as_ptr().add(i).cast::<u64>().read_unaligned()) };
    let neg = (h[0] == b'-') as usize;
    let (a, ka) = eight(at(neg));
    let j = neg + ka;
    let w = at(j);
    let dot = (w as u8 == b'.') as usize;
    let (b, kb) = eight(w >> 8);
    let (b, kb) = (b & (dot as u64).wrapping_neg(), kb & dot.wrapping_neg());
    let end = j + dot + kb;
    if ka == 8 || ka + kb == 0 || is_regular(h[end & 31]) {
        return None;
    }
    let v = (a * POW10_INT[kb & 7] + b) as i64 as f64 / POW10[kb & 7];
    Some(f64::from_bits(v.to_bits() | (neg as u64) << 63))
}

/// The digits that eight characters begin with (the first one in the low byte of `w`): the number
/// they write, unless all eight are digits, and how many there are.
#[cfg(any(test, not(target_arch = "aarch64")))]
#[inline(always)]
fn eight(w: u64) -> (u64, usize) {
    let x = w ^ 0x3030_3030_3030_3030;
    // The high bit of each byte that is no digit; right up to the first of them, which is what counts.
    let other = (x.wrapping_add(0x7676_7676_7676_7676) | x) & 0x8080_8080_8080_8080;
    let k = (other.trailing_zeros() / 8) as usize;
    // Zeros before the digits, then pairs, fours and all eight.
    let v = x.wrapping_shl(56u32.wrapping_sub(8 * k as u32)) << 8;
    let v = v.wrapping_mul(2561) >> 8;
    let v = (v & 0x00FF_00FF_00FF_00FF).wrapping_mul(6_553_601) >> 16;
    let v = (v & 0x0000_FFFF_0000_FFFF).wrapping_mul(42_949_672_960_001) >> 32;
    (v, k)
}

/// By the digits before the dot, four bits, and those after it plus one, or zero if there is no dot:
/// where each of the sixteen characters of a number comes from when they are moved to the end of a
/// vector, without the dot.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
static MOVES: [[u8; 16]; 256] = {
    let mut t = [[0x80; 16]; 256];
    let mut i = 0;
    while i < 256 {
        let (a, dot) = (i >> 4, i & 15);
        let b = if dot > 0 { dot - 1 } else { 0 };
        let mut k = 0;
        while k < 16 && k < a + b {
            // The one that is `k` from the end.
            t[i][15 - k] = if k < b { a + b - k } else { a + b - 1 - k } as u8;
            k += 1;
        }
        i += 1;
    }
    t
};

/// What a number is divided by, by the last four bits of the same; from 16 on, that of one with a
/// sign.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
static SCALE: [f64; 32] = {
    let mut t = [1.0; 32];
    t[16] = -1.0;
    let mut i = 1;
    while i < 16 {
        t[i] = POW10[i - 1];
        t[16 + i] = -POW10[i - 1];
        i += 1;
    }
    t
};

/// The number written at the start of `h`: at most a minus sign, and up to fifteen characters. The
/// digits are moved to the end of a vector, over the dot, and there joined in pairs, fours and eights.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2,bmi1")]
pub fn vector(h: &[u8; 32]) -> Option<f64> {
    use std::arch::x86_64::*;
    let neg = (h[0] == b'-') as usize;
    // SAFETY: sixteen bytes from the first or the second of 32.
    let v = unsafe { _mm_loadu_si128(h.as_ptr().add(neg).cast()) };
    let x = _mm_sub_epi8(v, _mm_set1_epi8(b'0' as i8));
    let digits = _mm_cmpeq_epi8(_mm_min_epu8(x, _mm_set1_epi8(9)), x);
    // A bit for each character that is no digit, and for those past the vector.
    let other = !(_mm_movemask_epi8(digits) as u32);
    let ka = _tzcnt_u32(other);
    let next = _tzcnt_u32(_blsr_u32(other));
    // SAFETY: tables with an entry for every index, and places of `h` up to the 17th.
    unsafe {
        let end = if *h.get_unchecked(neg + ka as usize) == b'.' { next } else { ka };
        if end > 15 || is_regular(*h.get_unchecked(neg + end as usize)) {
            return None;
        }
        let i = (ka << 4) + end - ka;
        // No digits, or none before a dot and none after it.
        if i < 2 {
            return None;
        }
        let d = _mm_shuffle_epi8(x, _mm_loadu_si128(MOVES.as_ptr().add(i as usize).cast()));
        let d = _mm_maddubs_epi16(d, _mm_set1_epi16(0x010A));
        let d = _mm_madd_epi16(d, _mm_set1_epi32(0x0001_0064));
        let d = _mm_madd_epi16(_mm_packus_epi32(d, d), _mm_set1_epi32(0x0001_2710));
        let d = _mm_cvtsi128_si64(d) as u64;
        let n = (d & 0xffff_ffff) * 100_000_000 + (d >> 32);
        Some(n as i64 as f64 / *SCALE.get_unchecked(neg << 4 | (i & 15) as usize))
    }
}

/// What the reader for AArch64 keeps at hand between one number and the next: where its tables are,
/// and what it multiplies and compares with. They are given to it as values it knows nothing of, so
/// that they are kept in registers while numbers are read and not made again for each one.
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
pub struct Hand {
    moves: *const [u8; 16],
    scale: *const f64,
    zero: std::arch::aarch64::uint8x16_t,
    nine: std::arch::aarch64::uint8x16_t,
    tens: std::arch::aarch64::uint8x16_t,
    hundreds: std::arch::aarch64::uint16x8_t,
    myriads: std::arch::aarch64::uint32x4_t,
    eights: f64,
}

/// The bit that says a token ends before a character, in the table of them given to `vector_at`.
pub const ENDS: u8 = 0x80;

#[cfg(target_arch = "aarch64")]
impl Hand {
    #[inline(always)]
    pub fn new() -> Hand {
        use std::arch::aarch64::*;
        use std::hint::black_box;
        const TENS: [u8; 16] = [10, 1, 10, 1, 10, 1, 10, 1, 10, 1, 10, 1, 10, 1, 10, 1];
        const HUNDREDS: [u16; 8] = [100, 1, 100, 1, 100, 1, 100, 1];
        const MYRIADS: [u32; 4] = [10_000, 1, 10_000, 1];
        // SAFETY: NEON is part of the AArch64 baseline; constants of the size of what they are loaded
        // into.
        unsafe {
            Hand {
                moves: black_box(MOVES.as_ptr()),
                scale: black_box(SCALE.as_ptr()),
                zero: black_box(vdupq_n_u8(0u8.wrapping_sub(b'0'))),
                nine: black_box(vdupq_n_u8(9)),
                tens: black_box(vld1q_u8(TENS.as_ptr())),
                hundreds: black_box(vld1q_u16(HUNDREDS.as_ptr())),
                myriads: black_box(vld1q_u32(MYRIADS.as_ptr())),
                eights: black_box(1e8),
            }
        }
    }
}

/// See the one for x86-64.
#[cfg(all(test, target_arch = "aarch64"))]
pub fn vector(h: &[u8; 32]) -> Option<f64> {
    static REGULAR: [u8; 256] = {
        let mut t = [0; 256];
        let mut c = 0;
        while c < 256 {
            if matches!(c as u8, 0 | 9 | 10 | 12 | 13 | 32 | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%') {
                t[c] = ENDS;
            }
            c += 1;
        }
        t
    };
    // SAFETY: 32 bytes can be read from `h`.
    unsafe { vector_at(h.as_ptr(), (h[0] == b'-') as usize, &Hand::new(), REGULAR.as_ptr()) }
}

/// The number written at `h`, after a minus sign if `neg` is one and not zero: up to fifteen digits,
/// with a dot before, after or among them. See the one for x86-64, which says the same for all that
/// both read; this one also reads fifteen digits and a dot after them.
///
/// # Safety
/// Eighteen bytes can be read from `h`, and `ends` is a table by character, with the bit [`ENDS`]
/// for each one that is not a regular character.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub unsafe fn vector_at(h: *const u8, neg: usize, k: &Hand, ends: *const u8) -> Option<f64> {
    use std::arch::aarch64::*;
    // SAFETY: NEON is part of the AArch64 baseline; sixteen bytes from the first or the second of
    // those that can be read, and the one after them; tables with an entry for every index.
    unsafe {
        let h = h.add(neg);
        let x = vaddq_u8(vld1q_u8(h), k.zero);
        // A bit for each character that is no digit, and one for the last, as if it were none: no
        // number goes on to it.
        let other = vcgtq_u8(x, k.nine);
        let other = vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(other))));
        let other = other & 0x1111_1111_1111_1111 | 1 << 60;
        let ka = (other.trailing_zeros() / 4) as usize;
        let next = ((other & other.wrapping_sub(1)).trailing_zeros() / 4) as usize;
        let end = if *h.add(ka) == b'.' { next } else { ka };
        // The last, if it was a digit, is a regular character.
        if *ends.add(*h.add(end) as usize) & ENDS == 0 {
            return None;
        }
        let i = (ka << 4) + end - ka;
        // No digits, or none before a dot and none after it.
        if i < 2 {
            return None;
        }
        let d = vqtbl1q_u8(x, vld1q_u8(k.moves.add(i).cast()));
        let d = vpaddlq_u8(vmulq_u8(d, k.tens));
        let d = vpaddlq_u16(vmulq_u16(d, k.hundreds));
        let d = vcvtq_f64_u64(vpaddlq_u32(vmulq_u32(d, k.myriads)));
        // Fifteen digits at most: every step is exact.
        let n = vgetq_lane_f64::<0>(d).mul_add(k.eights, vgetq_lane_f64::<1>(d));
        Some(n / *k.scale.add(neg << 4 | i & 15))
    }
}

/// How many of the first characters of `h` a string holds as they are written, up to 32: all that come
/// before a parenthesis, a backslash or a carriage return.
#[cfg(any(test, not(target_arch = "aarch64")))]
#[inline(always)]
pub fn plain_text_slow(h: &[u8; 32]) -> usize {
    h.iter().position(|c| matches!(c, b'(' | b')' | b'\\' | b'\r')).unwrap_or(32)
}

/// See [`plain_text_slow`].
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2,bmi1")]
pub fn plain_text(h: &[u8; 32]) -> usize {
    use std::arch::x86_64::*;
    // SAFETY: the 32 bytes.
    let v = unsafe { _mm256_loadu_si256(h.as_ptr().cast()) };
    // Both parentheses are the same but for the last bit.
    let round = _mm256_cmpeq_epi8(_mm256_or_si256(v, _mm256_set1_epi8(1)), _mm256_set1_epi8(b')' as i8));
    let back = _mm256_cmpeq_epi8(v, _mm256_set1_epi8(b'\\' as i8));
    let cr = _mm256_cmpeq_epi8(v, _mm256_set1_epi8(b'\r' as i8));
    _mm256_movemask_epi8(_mm256_or_si256(round, _mm256_or_si256(back, cr))).trailing_zeros() as usize
}

/// See [`plain_text_slow`].
#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub fn plain_text(h: &[u8; 32]) -> usize {
    use std::arch::aarch64::*;
    // SAFETY: NEON is part of the AArch64 baseline; the two halves of the 32 bytes.
    unsafe {
        let half = |at: usize| {
            let v = vld1q_u8(h.as_ptr().add(at));
            // Both parentheses are the same but for the last bit.
            let round = vceqq_u8(vorrq_u8(v, vdupq_n_u8(1)), vdupq_n_u8(b')'));
            let other = vorrq_u8(vceqq_u8(v, vdupq_n_u8(b'\\')), vceqq_u8(v, vdupq_n_u8(b'\r')));
            let m = vshrn_n_u16::<4>(vreinterpretq_u16_u8(vorrq_u8(round, other)));
            vget_lane_u64::<0>(vreinterpret_u64_u8(m)).trailing_zeros() as usize / 4
        };
        let n = half(0);
        if n < 16 { n } else { 16 + half(16) }
    }
}
