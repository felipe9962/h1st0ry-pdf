//! Pixel kernels with hand-written vector versions for x86-64 (AVX2, chosen at run time) and
//! AArch64 (NEON), and a scalar version that gives the same bytes everywhere else.

/// One channel to 8 bits: rounds to nearest, saturates, and sends NaN to 0.
#[inline]
pub fn to8(v: f32) -> u8 {
    (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

fn rgb8_scalar(px: &[f32], out: &mut [u8]) {
    for (o, p) in out.chunks_exact_mut(3).zip(px.chunks_exact(4)) {
        let paper = 1.0 - p[3];
        o[0] = to8(p[0] + paper);
        o[1] = to8(p[1] + paper);
        o[2] = to8(p[2] + paper);
    }
}

/// Premultiplied RGBA in `f32` (four values a pixel) to 8-bit RGB (three bytes a pixel) over white
/// paper: what the fourth value leaves uncovered is the paper's. Converts as many pixels as both
/// slices hold.
pub fn rgba_to_rgb8(px: &[f32], out: &mut [u8]) {
    let n = (px.len() / 4).min(out.len() / 3);
    let (px, out) = (&px[..n * 4], &mut out[..n * 3]);
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 was just detected.
            unsafe { x86::rgb8_avx2(px, out) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline.
        unsafe { arm::rgb8_neon(px, out) };
        return;
    }
    #[allow(unreachable_code)]
    rgb8_scalar(px, out);
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    /// # Safety
    /// The CPU must support AVX2. `px.len() == n * 4` and `out.len() == n * 3`.
    #[target_feature(enable = "avx2")]
    pub unsafe fn rgb8_avx2(px: &[f32], out: &mut [u8]) {
        let n = out.len() / 3;
        let k = _mm256_set1_ps(255.0);
        let half = _mm256_set1_ps(0.5);
        let one = _mm256_set1_ps(1.0);
        let zero = _mm256_setzero_ps();
        // After the two packs the 32-bit groups of the eight pixels sit in this order.
        let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
        let rgb = _mm256_setr_epi8(
            0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, -1, -1, -1, -1, 0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, -1, -1, -1, -1,
        );
        let mut i = 0;
        // Each step stores 16 + 16 bytes of which 12 + 12 count: stop while that still fits.
        while i + 8 <= n && i * 3 + 28 <= out.len() {
            // SAFETY: `i + 8 <= n` keeps the 32 values read inside `px`, and the loop condition
            // keeps both 16-byte stores inside `out`.
            unsafe {
                let p = px.as_ptr().add(i * 4);
                let cv = |q: *const f32| {
                    let v = _mm256_loadu_ps(q);
                    // The alpha of each of the two pixels, four times over.
                    let v = _mm256_add_ps(v, _mm256_sub_ps(one, _mm256_shuffle_ps(v, v, 0xff)));
                    let v = _mm256_add_ps(_mm256_mul_ps(v, k), half);
                    // `max` with the constant second returns it for NaN.
                    _mm256_cvttps_epi32(_mm256_min_ps(_mm256_max_ps(v, zero), k))
                };
                let (a, b, c, d) = (cv(p), cv(p.add(8)), cv(p.add(16)), cv(p.add(24)));
                let ab = _mm256_packs_epi32(a, b);
                let cd = _mm256_packs_epi32(c, d);
                let bytes = _mm256_permutevar8x32_epi32(_mm256_packus_epi16(ab, cd), order);
                let packed = _mm256_shuffle_epi8(bytes, rgb);
                let o = out.as_mut_ptr().add(i * 3);
                _mm_storeu_si128(o as *mut __m128i, _mm256_castsi256_si128(packed));
                _mm_storeu_si128(o.add(12) as *mut __m128i, _mm256_extracti128_si256(packed, 1));
            }
            i += 8;
        }
        super::rgb8_scalar(&px[i * 4..], &mut out[i * 3..]);
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use std::arch::aarch64::*;

    /// # Safety
    /// `px.len() == n * 4` and `out.len() == n * 3`.
    #[target_feature(enable = "neon")]
    pub unsafe fn rgb8_neon(px: &[f32], out: &mut [u8]) {
        let n = out.len() / 3;
        const IDX: [u8; 16] = [0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, 255, 255, 255, 255];
        let mut i = 0;
        // Each step stores 16 bytes of which 12 count.
        while i + 4 <= n && i * 3 + 16 <= out.len() {
            // SAFETY: `i + 4 <= n` keeps the 16 values read inside `px`, and the loop condition
            // keeps the 16-byte store inside `out`.
            unsafe {
                let k = vdupq_n_f32(255.0);
                let half = vdupq_n_f32(0.5);
                let one = vdupq_n_f32(1.0);
                let zero = vdupq_n_f32(0.0);
                let idx = vld1q_u8(IDX.as_ptr());
                let p = px.as_ptr().add(i * 4);
                let cv = |q: *const f32| {
                    let v = vld1q_f32(q);
                    let v = vaddq_f32(v, vsubq_f32(one, vdupq_laneq_f32::<3>(v)));
                    let v = vaddq_f32(vmulq_f32(v, k), half);
                    // NaN goes through and converts to 0.
                    vmovn_u32(vcvtq_u32_f32(vminq_f32(vmaxq_f32(v, zero), k)))
                };
                let ab = vcombine_u16(cv(p), cv(p.add(4)));
                let cd = vcombine_u16(cv(p.add(8)), cv(p.add(12)));
                let bytes = vcombine_u8(vmovn_u16(ab), vmovn_u16(cd));
                vst1q_u8(out.as_mut_ptr().add(i * 3), vqtbl1q_u8(bytes, idx));
            }
            i += 4;
        }
        super::rgb8_scalar(&px[i * 4..], &mut out[i * 3..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb8_matches_scalar() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for n in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 33, 100, 713] {
            let mut px = vec![0.0f32; n * 4];
            for v in px.iter_mut() {
                let r = next();
                *v = match r % 23 {
                    0 => f32::NAN,
                    1 => f32::INFINITY,
                    2 => f32::NEG_INFINITY,
                    3 => -0.25,
                    4 => 1.75,
                    5 => 1.0,
                    6 => 0.0,
                    7 => (r >> 16) as f32 / 65536.0 % 256.0 / 255.0,
                    _ => (r >> 11) as f32 / (1u64 << 53) as f32,
                };
            }
            // Values that land exactly between two bytes.
            for (i, v) in px.iter_mut().enumerate().take(40) {
                if i % 5 == 0 {
                    *v = (i as f32 + 0.5) / 255.0;
                }
            }
            let mut a = vec![7u8; n * 3];
            let mut b = vec![9u8; n * 3];
            rgb8_scalar(&px, &mut a);
            rgba_to_rgb8(&px, &mut b);
            assert_eq!(a, b, "n = {n}");
        }
    }
}
