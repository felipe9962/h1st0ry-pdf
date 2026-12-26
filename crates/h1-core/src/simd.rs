//! Pixel kernels with hand-written vector versions for x86-64 (SSE2, or AVX2 chosen at run time) and
//! AArch64 (NEON), and a scalar version that gives the same values everywhere else.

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

/// The straight colour `q` over the premultiplied pixel `d` with opacity `a`: where there is none of it,
/// the pixel is left as it is.
#[inline(always)]
fn over_px(d: &mut [f32; 4], q: &[f32; 4], a: f32) {
    if a <= 0.0 {
        return;
    }
    let (k, under) = (1.0 - a, d[3]);
    d[0] = d[0] * k + q[0] * a;
    d[1] = d[1] * k + q[1] * a;
    d[2] = d[2] * k + q[2] * a;
    d[3] = under + a - under * a;
}

fn over_scalar(dst: &mut [f32], src: &[f32], alpha: f32, cov: Option<&[f32]>) {
    let px = dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0);
    match cov {
        None => px.for_each(|(d, q)| over_px(d, q, q[3] * alpha)),
        Some(cov) => px.zip(cov).for_each(|((d, q), c)| over_px(d, q, q[3] * alpha * c)),
    }
}

/// Lays straight RGBA (`src`, four values a pixel) over premultiplied RGBA (`dst`), each pixel with its
/// own opacity times `alpha` and times its share of `cov`, if there is one: as many pixels as all of
/// them hold. The values are those of doing it one pixel and one channel at a time, in that order.
pub fn over(dst: &mut [f32], src: &[f32], alpha: f32, cov: Option<&[f32]>) {
    let n = (dst.len() / 4).min(src.len() / 4).min(cov.map_or(usize::MAX, |c| c.len()));
    let (dst, src, cov) = (&mut dst[..n * 4], &src[..n * 4], cov.map(|c| &c[..n]));
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        unsafe { x86::over_sse2(dst, src, alpha, cov) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline.
        unsafe { arm::over_neon(dst, src, alpha, cov) };
        return;
    }
    #[allow(unreachable_code)]
    over_scalar(dst, src, alpha, cov);
}

/// Opacities under this are none at all, for a colour that was multiplied by them.
const NO_OPACITY: f32 = 1e-6;

/// A premultiplied pixel to its straight colour, with no channel above one.
#[inline(always)]
fn straight_px(p: &mut [f32; 4]) {
    let a = p[3];
    *p = if a > NO_OPACITY {
        let k = 1.0 / a;
        [(p[0] * k).min(1.0), (p[1] * k).min(1.0), (p[2] * k).min(1.0), a.min(1.0)]
    } else {
        [0.0; 4]
    };
}

fn straight_scalar(px: &mut [f32]) {
    px.as_chunks_mut::<4>().0.iter_mut().for_each(straight_px);
}

/// Premultiplied RGBA to straight RGBA, in place: each colour divided by its opacity, and nothing at
/// all where there is next to none.
pub fn unpremultiply(px: &mut [f32]) {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        unsafe { x86::straight_sse2(px) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline.
        unsafe { arm::straight_neon(px) };
        return;
    }
    #[allow(unreachable_code)]
    straight_scalar(px);
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    /// The fourth value of a pixel, and none of the others.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn fourth() -> __m128 {
        _mm_castsi128_ps(_mm_setr_epi32(0, 0, 0, -1))
    }

    /// The colour `q` over the pixel `d`, with its opacity in all four lanes of `a`.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn lay(d: &mut [f32; 4], q: __m128, a: __m128) {
        // SAFETY: four values are read where there are four.
        let under = unsafe { _mm_loadu_ps(d.as_ptr()) };
        let colour = _mm_add_ps(_mm_mul_ps(under, _mm_sub_ps(_mm_set1_ps(1.0), a)), _mm_mul_ps(q, a));
        let opacity = _mm_sub_ps(_mm_add_ps(under, a), _mm_mul_ps(under, a));
        let to = _mm_or_ps(_mm_andnot_ps(fourth(), colour), _mm_and_ps(fourth(), opacity));
        let none = _mm_cmple_ps(a, _mm_setzero_ps());
        // SAFETY: four values are written where there are four.
        unsafe { _mm_storeu_ps(d.as_mut_ptr(), _mm_or_ps(_mm_and_ps(none, under), _mm_andnot_ps(none, to))) };
    }

    /// # Safety
    /// None beyond SSE2, which every x86-64 has.
    #[target_feature(enable = "sse2")]
    pub unsafe fn over_sse2(dst: &mut [f32], src: &[f32], alpha: f32, cov: Option<&[f32]>) {
        let alpha = _mm_set1_ps(alpha);
        let px = dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0);
        match cov {
            None => {
                for (d, q) in px {
                    // SAFETY: four values are read where there are four.
                    let q = unsafe { _mm_loadu_ps(q.as_ptr()) };
                    lay(d, q, _mm_mul_ps(_mm_shuffle_ps(q, q, 0xff), alpha));
                }
            }
            Some(cov) => {
                for ((d, q), c) in px.zip(cov) {
                    // SAFETY: four values are read where there are four.
                    let q = unsafe { _mm_loadu_ps(q.as_ptr()) };
                    lay(d, q, _mm_mul_ps(_mm_mul_ps(_mm_shuffle_ps(q, q, 0xff), alpha), _mm_set1_ps(*c)));
                }
            }
        }
    }

    /// # Safety
    /// None beyond SSE2, which every x86-64 has.
    #[target_feature(enable = "sse2")]
    pub unsafe fn straight_sse2(px: &mut [f32]) {
        let (one, least) = (_mm_set1_ps(1.0), _mm_set1_ps(super::NO_OPACITY));
        for p in px.as_chunks_mut::<4>().0 {
            // SAFETY: four values are read where there are four.
            let v = unsafe { _mm_loadu_ps(p.as_ptr()) };
            // `min` with the constant second returns it for NaN, as the scalar one does.
            let to = if p[3] == 1.0 {
                // Divided by one, it is what it was.
                _mm_min_ps(v, one)
            } else {
                let a = _mm_shuffle_ps(v, v, 0xff);
                let colour = _mm_min_ps(_mm_mul_ps(v, _mm_div_ps(one, a)), one);
                let to = _mm_or_ps(_mm_andnot_ps(fourth(), colour), _mm_and_ps(fourth(), _mm_min_ps(a, one)));
                _mm_and_ps(_mm_cmpgt_ps(a, least), to)
            };
            // SAFETY: four values are written where there are four.
            unsafe { _mm_storeu_ps(p.as_mut_ptr(), to) };
        }
    }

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

    /// The fourth value of a pixel, and none of the others.
    const FOURTH: [u32; 4] = [0, 0, 0, u32::MAX];

    #[inline]
    #[target_feature(enable = "neon")]
    fn fourth() -> uint32x4_t {
        // SAFETY: four values are read from an array of four.
        unsafe { vld1q_u32(FOURTH.as_ptr()) }
    }

    /// The colour `q` over the pixel `d`, with its opacity in all four lanes of `a`.
    #[inline]
    #[target_feature(enable = "neon")]
    fn lay(d: &mut [f32; 4], q: float32x4_t, a: float32x4_t) {
        // SAFETY: four values are read where there are four.
        let under = unsafe { vld1q_f32(d.as_ptr()) };
        let colour = vaddq_f32(vmulq_f32(under, vsubq_f32(vdupq_n_f32(1.0), a)), vmulq_f32(q, a));
        let opacity = vsubq_f32(vaddq_f32(under, a), vmulq_f32(under, a));
        let to = vbslq_f32(fourth(), opacity, colour);
        // SAFETY: four values are written where there are four.
        unsafe { vst1q_f32(d.as_mut_ptr(), vbslq_f32(vclezq_f32(a), under, to)) };
    }

    /// # Safety
    /// None beyond NEON, which every AArch64 has.
    #[target_feature(enable = "neon")]
    pub unsafe fn over_neon(dst: &mut [f32], src: &[f32], alpha: f32, cov: Option<&[f32]>) {
        let alpha = vdupq_n_f32(alpha);
        let px = dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0);
        match cov {
            None => {
                for (d, q) in px {
                    // SAFETY: four values are read where there are four.
                    let q = unsafe { vld1q_f32(q.as_ptr()) };
                    lay(d, q, vmulq_f32(vdupq_laneq_f32::<3>(q), alpha));
                }
            }
            Some(cov) => {
                for ((d, q), c) in px.zip(cov) {
                    // SAFETY: four values are read where there are four.
                    let q = unsafe { vld1q_f32(q.as_ptr()) };
                    lay(d, q, vmulq_f32(vmulq_f32(vdupq_laneq_f32::<3>(q), alpha), vdupq_n_f32(*c)));
                }
            }
        }
    }

    /// # Safety
    /// None beyond NEON, which every AArch64 has.
    #[target_feature(enable = "neon")]
    pub unsafe fn straight_neon(px: &mut [f32]) {
        let (one, least) = (vdupq_n_f32(1.0), vdupq_n_f32(super::NO_OPACITY));
        for p in px.as_chunks_mut::<4>().0 {
            // SAFETY: four values are read where there are four.
            let v = unsafe { vld1q_f32(p.as_ptr()) };
            // This `min` returns the number when the other is NaN, as the scalar one does.
            let to = if p[3] == 1.0 {
                // Divided by one, it is what it was.
                vminnmq_f32(v, one)
            } else {
                let a = vdupq_laneq_f32::<3>(v);
                let colour = vminnmq_f32(vmulq_f32(v, vdivq_f32(one, a)), one);
                let to = vbslq_f32(fourth(), vminnmq_f32(a, one), colour);
                vreinterpretq_f32_u32(vandq_u32(vcgtq_f32(a, least), vreinterpretq_u32_f32(to)))
            };
            // SAFETY: four values are written where there are four.
            unsafe { vst1q_f32(p.as_mut_ptr(), to) };
        }
    }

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

    /// Values of every kind, from a seed.
    fn values(n: usize, seed: &mut u64) -> Vec<f32> {
        let mut next = move || {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            *seed
        };
        (0..n)
            .map(|_| {
                let r = next();
                match r % 29 {
                    0 => f32::NAN,
                    1 => f32::INFINITY,
                    2 => f32::NEG_INFINITY,
                    3 => -0.25,
                    4 => 1.75,
                    5 | 6 | 7 => 1.0,
                    8 | 9 => 0.0,
                    10 => -0.0,
                    11 => 1e-6,
                    12 => 1.5e-6,
                    13 => f32::MIN_POSITIVE,
                    14 => (r >> 16) as f32 / 65536.0 % 256.0 / 255.0,
                    _ => (r >> 11) as f32 / (1u64 << 53) as f32,
                }
            })
            .collect()
    }

    /// The same values, bit for bit: any NaN is as good as another.
    fn same(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits() || x.is_nan() && y.is_nan())
    }

    #[test]
    fn over_matches_scalar() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for n in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 16, 17, 33, 100, 2713] {
            for alpha in [1.0f32, 0.5, 0.0, 0.999_999_94, 1e-3, -1.0, 2.0, f32::NAN] {
                let (under, src, cov) = (values(n * 4, &mut seed), values(n * 4, &mut seed), values(n, &mut seed));
                for cov in [None, Some(&cov[..])] {
                    let (mut a, mut b) = (under.clone(), under.clone());
                    over_scalar(&mut a, &src, alpha, cov);
                    over(&mut b, &src, alpha, cov);
                    assert!(same(&a, &b), "n = {n}, alpha = {alpha}, cov = {}", cov.is_some());
                }
            }
        }
    }

    #[test]
    fn over_goes_no_further_than_the_shortest() {
        let src = [0.25f32, 0.5, 0.75, 1.0].repeat(5);
        let mut dst = vec![0.0f32; 4 * 4 + 3];
        over(&mut dst, &src, 1.0, Some(&[1.0, 1.0, 0.0]));
        assert_eq!(dst[..8], src[..8]);
        assert!(dst[8..].iter().all(|v| *v == 0.0));
    }

    #[test]
    fn unpremultiply_matches_scalar() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for n in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 16, 17, 33, 100, 2713] {
            let px = values(n * 4 + n % 4, &mut seed);
            let (mut a, mut b) = (px.clone(), px);
            straight_scalar(&mut a);
            unpremultiply(&mut b);
            assert!(same(&a, &b), "n = {n}");
        }
        let mut px = [0.25f32, 0.5, 0.125, 0.5, 0.3, 0.2, 0.1, 1.0, 0.5, 0.5, 0.5, 5e-7, 2.0, 0.5, 0.25, 1.0];
        unpremultiply(&mut px);
        assert_eq!(px, [0.5, 1.0, 0.25, 0.5, 0.3, 0.2, 0.1, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.5, 0.25, 1.0]);
    }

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
