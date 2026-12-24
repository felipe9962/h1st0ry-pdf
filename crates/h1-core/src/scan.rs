//! Where the tokens of a content stream begin, 64 bytes at a time.
//!
//! Vector versions for x86-64 (AVX2, chosen at run time) and AArch64 (NEON), and a scalar one that
//! finds the same everywhere else.

use crate::lexer::{is_delim, is_regular};

/// Appends to `out` where each token of `d` begins, plus `base`: at every delimiter, and at every
/// regular character that does not follow another one. `inside` says whether the character before
/// `d` was a regular one.
pub fn token_starts(d: &[u8], mut inside: bool, base: u32, out: &mut Vec<u32>) {
    let whole = d.len() & !63;
    // Room for one in every byte, and for what is written past the last one of a block.
    out.reserve(d.len() + 64);
    #[cfg(target_arch = "x86_64")]
    let fast = std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("bmi1") && std::is_x86_feature_detected!("popcnt");
    #[cfg(target_arch = "x86_64")]
    if fast {
        // SAFETY: the features were just detected, and there is room for all.
        inside = unsafe { x86::run(&d[..whole], inside, base, out) };
    }
    #[cfg(target_arch = "aarch64")]
    let fast = true;
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline, and there is room for all.
        inside = unsafe { arm::run(&d[..whole], inside, base, out) };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let fast = false;
    let from = if fast { whole } else { 0 };
    slow(&d[from..], inside, base + from as u32, out);
}

fn slow(d: &[u8], mut inside: bool, base: u32, out: &mut Vec<u32>) {
    for (i, &c) in d.iter().enumerate() {
        let regular = is_regular(c);
        if regular && !inside || is_delim(c) {
            out.push(base + i as u32);
        }
        inside = regular;
    }
}

/// Classes of characters by their two halves: a character is of those whose bit is in the entries of
/// both. The first two bits are white space; the next three, delimiters.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod halves {
    pub const LOW: [u8; 16] = [3, 0, 0, 0, 0, 4, 0, 0, 4, 5, 1, 16, 9, 17, 8, 4];
    pub const HIGH: [u8; 16] = [1, 0, 6, 8, 0, 16, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0];
    pub const DELIMS: u8 = 0x1c;
}

/// Writes at `out` the places of the bits of `m`, plus `base`, and up to seven more values past them.
///
/// # Safety
/// `out` must have room for the bits of `m` rounded up to eights.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
unsafe fn places(mut m: u64, base: u32, mut out: *mut u32) -> usize {
    let n = m.count_ones() as usize;
    let mut left = n as isize;
    while left > 0 {
        for i in 0..8 {
            // SAFETY: as this function requires.
            unsafe { *out.add(i) = base.wrapping_add(m.trailing_zeros()) };
            m &= m.wrapping_sub(1);
        }
        // SAFETY: still within the room, or one past it.
        out = unsafe { out.add(8) };
        left -= 8;
    }
    n
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::halves::{DELIMS, HIGH, LOW};
    use std::arch::x86_64::*;

    /// # Safety
    /// The CPU must support these features; `d` comes in blocks of 64 bytes, and `out` has room for
    /// `d.len() + 64` values more.
    #[target_feature(enable = "avx2,bmi1,popcnt")]
    pub unsafe fn run(d: &[u8], inside: bool, base: u32, out: &mut Vec<u32>) -> bool {
        // SAFETY: the tables are 16 bytes; every load stays in a block of 64 bytes; `places` writes no
        // more than one value for each byte so far, rounded up to eights.
        unsafe {
            let low = _mm256_broadcastsi128_si256(_mm_loadu_si128(LOW.as_ptr() as *const __m128i));
            let high = _mm256_broadcastsi128_si256(_mm_loadu_si128(HIGH.as_ptr() as *const __m128i));
            let (half, delims, zero) = (_mm256_set1_epi8(15), _mm256_set1_epi8(DELIMS as i8), _mm256_setzero_si256());
            let (mut n, to) = (out.len(), out.as_mut_ptr());
            let mut before = inside as u64;
            for (i, b) in d.chunks_exact(64).enumerate() {
                let class = |at: usize| {
                    let c = _mm256_loadu_si256(b.as_ptr().add(at) as *const __m256i);
                    // A character from 128 on finds nothing in the first table.
                    let v = _mm256_and_si256(_mm256_shuffle_epi8(low, c), _mm256_shuffle_epi8(high, _mm256_and_si256(_mm256_srli_epi16::<4>(c), half)));
                    let regular = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, zero)) as u32;
                    let other = _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(v, delims), zero)) as u32;
                    (regular as u64, !other as u64)
                };
                let ((r0, d0), (r1, d1)) = (class(0), class(32));
                let regular = r0 | r1 << 32;
                let delim = d0 | d1 << 32;
                let starts = regular & !(regular << 1 | before) | delim;
                before = regular >> 63;
                n += super::places(starts, base.wrapping_add(i as u32 * 64), to.add(n));
            }
            out.set_len(n);
            before != 0
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::halves::{DELIMS, HIGH, LOW};
    use std::arch::aarch64::*;

    /// # Safety
    /// `d` comes in blocks of 64 bytes, and `out` has room for `d.len() + 64` values more.
    #[target_feature(enable = "neon")]
    pub unsafe fn run(d: &[u8], inside: bool, base: u32, out: &mut Vec<u32>) -> bool {
        const BITS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
        // SAFETY: the tables are 16 bytes; every load stays in a block of 64 bytes; `places` writes no
        // more than one value for each byte so far, rounded up to eights.
        unsafe {
            let (low, high, bits) = (vld1q_u8(LOW.as_ptr()), vld1q_u8(HIGH.as_ptr()), vld1q_u8(BITS.as_ptr()));
            let (half, delims) = (vdupq_n_u8(15), vdupq_n_u8(DELIMS));
            // One bit for each byte, all ones or all zeros, of four vectors.
            let mask = |v: [uint8x16_t; 4]| {
                let (a, b) = (vpaddq_u8(vandq_u8(v[0], bits), vandq_u8(v[1], bits)), vpaddq_u8(vandq_u8(v[2], bits), vandq_u8(v[3], bits)));
                let ab = vpaddq_u8(a, b);
                vgetq_lane_u64::<0>(vreinterpretq_u64_u8(vpaddq_u8(ab, ab)))
            };
            let (mut n, to) = (out.len(), out.as_mut_ptr());
            let mut before = inside as u64;
            for (i, b) in d.chunks_exact(64).enumerate() {
                let v = [0, 16, 32, 48].map(|at| {
                    let c = vld1q_u8(b.as_ptr().add(at));
                    vandq_u8(vqtbl1q_u8(low, vandq_u8(c, half)), vqtbl1q_u8(high, vshrq_n_u8::<4>(c)))
                });
                let regular = mask(v.map(|v| vceqzq_u8(v)));
                let delim = mask(v.map(|v| vtstq_u8(v, delims)));
                let starts = regular & !(regular << 1 | before) | delim;
                before = regular >> 63;
                n += super::places(starts, base.wrapping_add(i as u32 * 64), to.add(n));
            }
            out.set_len(n);
            before != 0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_as_one_by_one() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // Every character on both sides of every other, and texts of many lengths.
        let mut texts: Vec<Vec<u8>> = vec![(0..=255u8).flat_map(|a| (0..=255u8).flat_map(move |b| [a, b])).collect()];
        for n in [0usize, 1, 5, 63, 64, 65, 127, 128, 500, 4096, 5000] {
            let some = b"  \n\r\t\x000123456789.-abcTjBTET()<>[]{}/%\x80\xff";
            texts.push((0..n).map(|_| some[next() as usize % some.len()]).collect());
            texts.push((0..n).map(|_| next() as u8).collect());
            texts.push(vec![b'/'; n]);
        }
        for t in &texts {
            for inside in [false, true] {
                let (mut a, mut b) = (vec![7u32], vec![7u32]);
                token_starts(t, inside, 1000, &mut a);
                slow(t, inside, 1000, &mut b);
                assert_eq!(a, b);
            }
        }
    }
}
