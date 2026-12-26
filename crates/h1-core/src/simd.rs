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

/// Whether a pixel has nothing at all on it: every bit of it at zero.
#[inline(always)]
#[allow(dead_code)]
fn bare(d: &[f32; 4]) -> bool {
    (d[0].to_bits() | d[1].to_bits() | d[2].to_bits() | d[3].to_bits()) == 0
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

fn pairs3_scalar(row: &[u8], at: &[u32], w: &[[f64; 2]], out: &mut [f64]) {
    for ((&at, w), o) in at.iter().zip(w).zip(out.as_chunks_mut::<3>().0) {
        let p = &row[at as usize..at as usize + 6];
        for c in 0..3 {
            o[c] = w[0] * p[c] as f64 + w[1] * p[3 + c] as f64;
        }
    }
}

/// What two samples of three bytes each, one after the other in `row`, come to for each cell, each
/// with its weight: value `c` of cell `i` is `w[i][0] * row[at[i] + c] + w[i][1] * row[at[i] + 3 + c]`,
/// multiplied and added as written. As many cells as `at`, `w` and `out` all hold; `out` may have room
/// for one value more, which is then left with anything.
///
/// # Panics
/// If a cell begins less than six bytes before the end of `row`.
pub fn pairs3(row: &[u8], at: &[u32], w: &[[f64; 2]], out: &mut [f64]) {
    let n = at.len().min(w.len()).min(out.len() / 3);
    let (at, w) = (&at[..n], &w[..n]);
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 was just detected.
            unsafe { x86::pairs3_avx2(row, at, w, out) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline.
        unsafe { arm::pairs3_neon(row, at, w, out) };
        return;
    }
    #[allow(unreachable_code)]
    pairs3_scalar(row, at, w, out);
}

/// A pixel that lets nothing through, from what its samples add up to: each colour is
/// `lo + k * sum`, kept between nothing and one.
#[inline(always)]
fn shade_px(s: [f64; 3], lo: &[f64; 3], k: &[f64; 3]) -> [f32; 4] {
    let c = |i: usize| (lo[i] + k[i] * s[i]).clamp(0.0, 1.0) as f32;
    [c(0), c(1), c(2), 1.0]
}

fn shade3_scalar(a: &[f64], b: Option<&[f64]>, w: [f64; 2], lo: &[f64; 3], k: &[f64; 3], out: &mut [f32]) {
    let px = out.as_chunks_mut::<4>().0.iter_mut().zip(a.as_chunks::<3>().0);
    match b {
        None => px.for_each(|(o, a)| *o = shade_px(a.map(|v| w[0] * v), lo, k)),
        Some(b) => px
            .zip(b.as_chunks::<3>().0)
            .for_each(|((o, a), b)| *o = shade_px(std::array::from_fn(|c| w[0] * a[c] + w[1] * b[c]), lo, k)),
    }
}

/// Pixels that let nothing through, four values each, from three sums each: those of `a` times
/// `w[0]`, plus those of `b` times `w[1]` if there is a `b`; each colour is then `lo + k * sum`, kept
/// between nothing and one, and the fourth value is one. As many pixels as all of them hold; `a` and
/// `b` may have one value more than three for each pixel, which counts for nothing.
pub fn shade3(a: &[f64], b: Option<&[f64]>, w: [f64; 2], lo: &[f64; 3], k: &[f64; 3], out: &mut [f32]) {
    let n = (out.len() / 4).min(a.len() / 3).min(b.map_or(usize::MAX, |b| b.len() / 3));
    let out = &mut out[..n * 4];
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 was just detected.
            unsafe { x86::shade3_avx2(a, b, w, lo, k, out) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline.
        unsafe { arm::shade3_neon(a, b, w, lo, k, out) };
        return;
    }
    #[allow(unreachable_code)]
    shade3_scalar(a, b, w, lo, k, out);
}

fn shade1_scalar(a: &[f64], b: Option<&[f64]>, w: [f64; 2], lo: &[f64; 3], k: &[f64; 3], out: &mut [f32]) {
    let px = out.as_chunks_mut::<4>().0.iter_mut().zip(a);
    match b {
        None => px.for_each(|(o, a)| *o = shade_px([w[0] * a; 3], lo, k)),
        Some(b) => px.zip(b).for_each(|((o, a), b)| *o = shade_px([w[0] * a + w[1] * b; 3], lo, k)),
    }
}

/// [`shade3`] for pixels with one sum each, the same for their three colours.
pub fn shade1(a: &[f64], b: Option<&[f64]>, w: [f64; 2], lo: &[f64; 3], k: &[f64; 3], out: &mut [f32]) {
    let n = (out.len() / 4).min(a.len()).min(b.map_or(usize::MAX, |b| b.len()));
    let out = &mut out[..n * 4];
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 was just detected.
            unsafe { x86::shade1_avx2(a, b, w, lo, k, out) };
            return;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the AArch64 baseline.
        unsafe { arm::shade1_neon(a, b, w, lo, k, out) };
        return;
    }
    #[allow(unreachable_code)]
    shade1_scalar(a, b, w, lo, k, out);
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
        // A colour that lets nothing through, over nothing at all, is the pixel: `lay` would add to
        // each of its values a zero and no more, which is what is added to them here.
        let whole = alpha == 1.0;
        let alpha = _mm_set1_ps(alpha);
        let px = dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0);
        match cov {
            None => {
                for (d, q) in px {
                    let alone = whole && q[3] == 1.0 && super::bare(d);
                    // SAFETY: four values are read where there are four.
                    let q = unsafe { _mm_loadu_ps(q.as_ptr()) };
                    if alone {
                        // SAFETY: four values are written where there are four.
                        unsafe { _mm_storeu_ps(d.as_mut_ptr(), _mm_add_ps(q, _mm_setzero_ps())) };
                    } else {
                        lay(d, q, _mm_mul_ps(_mm_shuffle_ps(q, q, 0xff), alpha));
                    }
                }
            }
            Some(cov) => {
                for ((d, q), c) in px.zip(cov) {
                    let alone = whole && q[3] == 1.0 && *c == 1.0 && super::bare(d);
                    // SAFETY: four values are read where there are four.
                    let q = unsafe { _mm_loadu_ps(q.as_ptr()) };
                    if alone {
                        // SAFETY: four values are written where there are four.
                        unsafe { _mm_storeu_ps(d.as_mut_ptr(), _mm_add_ps(q, _mm_setzero_ps())) };
                    } else {
                        lay(d, q, _mm_mul_ps(_mm_mul_ps(_mm_shuffle_ps(q, q, 0xff), alpha), _mm_set1_ps(*c)));
                    }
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

    /// # Safety
    /// The CPU must support AVX2. `at` and `w` are as long as each other, and `out` has three values
    /// for each of them.
    #[target_feature(enable = "avx2")]
    pub unsafe fn pairs3_avx2(row: &[u8], at: &[u32], w: &[[f64; 2]], out: &mut [f64]) {
        for (i, (&a, w)) in at.iter().zip(w).enumerate() {
            let a = a as usize;
            // Eight bytes are read of which six count, and four values stored of which three do.
            if a + 8 > row.len() || i * 3 + 4 > out.len() {
                super::pairs3_scalar(row, &at[i..i + 1], std::slice::from_ref(w), &mut out[i * 3..]);
                continue;
            }
            // SAFETY: the eight bytes read are inside `row` and the four values stored inside `out`,
            // as just checked.
            unsafe {
                let v = _mm_loadl_epi64(row.as_ptr().add(a) as *const __m128i);
                let p0 = _mm256_cvtepi32_pd(_mm_cvtepu8_epi32(v));
                let p1 = _mm256_cvtepi32_pd(_mm_cvtepu8_epi32(_mm_srli_epi64(v, 24)));
                let h = _mm256_add_pd(_mm256_mul_pd(_mm256_set1_pd(w[0]), p0), _mm256_mul_pd(_mm256_set1_pd(w[1]), p1));
                _mm256_storeu_pd(out.as_mut_ptr().add(i * 3), h);
            }
        }
    }

    /// The colours of a pixel from its sums, three of them in the lower lanes, and one in the fourth.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn shade(s: __m256d, lo: __m256d, k: __m256d) -> __m128 {
        let one = _mm256_set1_pd(1.0);
        let v = _mm256_add_pd(lo, _mm256_mul_pd(k, s));
        // Each gives its second operand unless the first is beyond it: what is not a number stays
        // so, and a zero keeps its sign, as with the scalar one.
        let v = _mm256_min_pd(one, _mm256_max_pd(_mm256_setzero_pd(), v));
        _mm256_cvtpd_ps(_mm256_blend_pd(v, one, 0b1000))
    }

    /// # Safety
    /// The CPU must support AVX2. `a`, and `b` if there, have three values for each pixel of `out`.
    #[target_feature(enable = "avx2")]
    pub unsafe fn shade3_avx2(a: &[f64], b: Option<&[f64]>, w: [f64; 2], lo: &[f64; 3], k: &[f64; 3], out: &mut [f32]) {
        let n = out.len() / 4;
        let (w0, w1) = (_mm256_set1_pd(w[0]), _mm256_set1_pd(w[1]));
        let (lo4, k4) = (_mm256_setr_pd(lo[0], lo[1], lo[2], 1.0), _mm256_setr_pd(k[0], k[1], k[2], 0.0));
        // Four values are read for each pixel, of which three count: those that have them.
        let least = a.len().min(b.map_or(usize::MAX, |b| b.len()));
        let whole = if least >= 4 { ((least - 4) / 3 + 1).min(n) } else { 0 };
        match b {
            None => {
                for i in 0..whole {
                    // SAFETY: `3 * i + 4 <= a.len()` and `4 * i + 4 <= out.len()`.
                    unsafe {
                        let s = _mm256_mul_pd(w0, _mm256_loadu_pd(a.as_ptr().add(3 * i)));
                        _mm_storeu_ps(out.as_mut_ptr().add(4 * i), shade(s, lo4, k4));
                    }
                }
            }
            Some(b) => {
                for i in 0..whole {
                    // SAFETY: `3 * i + 4` is within `a` and `b`, and `4 * i + 4 <= out.len()`.
                    unsafe {
                        let s = _mm256_mul_pd(w0, _mm256_loadu_pd(a.as_ptr().add(3 * i)));
                        let s = _mm256_add_pd(s, _mm256_mul_pd(w1, _mm256_loadu_pd(b.as_ptr().add(3 * i))));
                        _mm_storeu_ps(out.as_mut_ptr().add(4 * i), shade(s, lo4, k4));
                    }
                }
            }
        }
        super::shade3_scalar(&a[whole * 3..], b.map(|b| &b[whole * 3..]), w, lo, k, &mut out[whole * 4..]);
    }

    /// # Safety
    /// The CPU must support AVX2. `a`, and `b` if there, have a value for each pixel of `out`.
    #[target_feature(enable = "avx2")]
    pub unsafe fn shade1_avx2(a: &[f64], b: Option<&[f64]>, w: [f64; 2], lo: &[f64; 3], k: &[f64; 3], out: &mut [f32]) {
        let (lo4, k4) = (_mm256_setr_pd(lo[0], lo[1], lo[2], 1.0), _mm256_setr_pd(k[0], k[1], k[2], 0.0));
        let px = out.as_chunks_mut::<4>().0.iter_mut().zip(a);
        match b {
            None => {
                for (o, a) in px {
                    // SAFETY: four values are written where there are four.
                    unsafe { _mm_storeu_ps(o.as_mut_ptr(), shade(_mm256_set1_pd(w[0] * a), lo4, k4)) };
                }
            }
            Some(b) => {
                for ((o, a), b) in px.zip(b) {
                    // SAFETY: four values are written where there are four.
                    unsafe { _mm_storeu_ps(o.as_mut_ptr(), shade(_mm256_set1_pd(w[0] * a + w[1] * b), lo4, k4)) };
                }
            }
        }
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
        // A colour that lets nothing through, over nothing at all, is the pixel: `lay` would add to
        // each of its values a zero and no more, which is what is added to them here.
        let whole = alpha == 1.0;
        let alpha = vdupq_n_f32(alpha);
        let px = dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0);
        match cov {
            None => {
                for (d, q) in px {
                    let alone = whole && q[3] == 1.0 && super::bare(d);
                    // SAFETY: four values are read where there are four.
                    let q = unsafe { vld1q_f32(q.as_ptr()) };
                    if alone {
                        // SAFETY: four values are written where there are four.
                        unsafe { vst1q_f32(d.as_mut_ptr(), vaddq_f32(q, vdupq_n_f32(0.0))) };
                    } else {
                        lay(d, q, vmulq_f32(vdupq_laneq_f32::<3>(q), alpha));
                    }
                }
            }
            Some(cov) => {
                for ((d, q), c) in px.zip(cov) {
                    let alone = whole && q[3] == 1.0 && *c == 1.0 && super::bare(d);
                    // SAFETY: four values are read where there are four.
                    let q = unsafe { vld1q_f32(q.as_ptr()) };
                    if alone {
                        // SAFETY: four values are written where there are four.
                        unsafe { vst1q_f32(d.as_mut_ptr(), vaddq_f32(q, vdupq_n_f32(0.0))) };
                    } else {
                        lay(d, q, vmulq_f32(vmulq_f32(vdupq_laneq_f32::<3>(q), alpha), vdupq_n_f32(*c)));
                    }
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

    /// # Safety
    /// `at` and `w` are as long as each other, and `out` has three values for each of them.
    #[target_feature(enable = "neon")]
    pub unsafe fn pairs3_neon(row: &[u8], at: &[u32], w: &[[f64; 2]], out: &mut [f64]) {
        for (i, (&a, w)) in at.iter().zip(w).enumerate() {
            let a = a as usize;
            // Eight bytes are read of which six count, and four values stored of which three do.
            if a + 8 > row.len() || i * 3 + 4 > out.len() {
                super::pairs3_scalar(row, &at[i..i + 1], std::slice::from_ref(w), &mut out[i * 3..]);
                continue;
            }
            // SAFETY: the eight bytes read are inside `row` and the four values stored inside `out`,
            // as just checked.
            unsafe {
                let v = vld1_u8(row.as_ptr().add(a));
                // The second sample begins three bytes on: the first byte is the lowest of the eight.
                let next = vreinterpret_u8_u64(vshr_n_u64::<24>(vreinterpret_u64_u8(v)));
                let wide = |v: uint8x8_t| {
                    let v = vmovl_u16(vget_low_u16(vmovl_u8(v)));
                    (vcvtq_f64_u64(vmovl_u32(vget_low_u32(v))), vcvtq_f64_u64(vmovl_u32(vget_high_u32(v))))
                };
                let ((p0, p1), (q0, q1)) = (wide(v), wide(next));
                let (w0, w1) = (vdupq_n_f64(w[0]), vdupq_n_f64(w[1]));
                let o = out.as_mut_ptr().add(i * 3);
                vst1q_f64(o, vaddq_f64(vmulq_f64(w0, p0), vmulq_f64(w1, q0)));
                vst1q_f64(o.add(2), vaddq_f64(vmulq_f64(w0, p1), vmulq_f64(w1, q1)));
            }
        }
    }

    /// `lo` and `k` for the three colours of a pixel, two lanes and two; the fourth of them gives one.
    #[inline]
    #[target_feature(enable = "neon")]
    fn terms(lo: &[f64; 3], k: &[f64; 3]) -> [float64x2_t; 4] {
        let t = [lo[0], lo[1], lo[2], 1.0, k[0], k[1], k[2], 0.0];
        // SAFETY: two values are read each time from an array of eight, none past its end.
        unsafe { [vld1q_f64(t.as_ptr()), vld1q_f64(t.as_ptr().add(2)), vld1q_f64(t.as_ptr().add(4)), vld1q_f64(t.as_ptr().add(6))] }
    }

    /// The colours of a pixel from its sums, two lanes and two, with one in the fourth.
    #[inline]
    #[target_feature(enable = "neon")]
    fn shade(s0: float64x2_t, s1: float64x2_t, t: &[float64x2_t; 4]) -> float32x4_t {
        let (zero, one) = (vdupq_n_f64(0.0), vdupq_n_f64(1.0));
        // What is not a number stays so, and a zero keeps its sign, as with the scalar one.
        let fit = |v: float64x2_t| {
            let v = vbslq_f64(vcltq_f64(v, zero), zero, v);
            vbslq_f64(vcgtq_f64(v, one), one, v)
        };
        let v0 = fit(vaddq_f64(t[0], vmulq_f64(t[2], s0)));
        let v1 = fit(vaddq_f64(t[1], vmulq_f64(t[3], s1)));
        vsetq_lane_f32::<3>(1.0, vcombine_f32(vcvt_f32_f64(v0), vcvt_f32_f64(v1)))
    }

    /// # Safety
    /// `a`, and `b` if there, have three values for each pixel of `out`.
    #[target_feature(enable = "neon")]
    pub unsafe fn shade3_neon(a: &[f64], b: Option<&[f64]>, w: [f64; 2], lo: &[f64; 3], k: &[f64; 3], out: &mut [f32]) {
        let n = out.len() / 4;
        let (w0, w1) = (vdupq_n_f64(w[0]), vdupq_n_f64(w[1]));
        let t = terms(lo, k);
        // Four values are read for each pixel, of which three count: those that have them.
        let least = a.len().min(b.map_or(usize::MAX, |b| b.len()));
        let whole = if least >= 4 { ((least - 4) / 3 + 1).min(n) } else { 0 };
        match b {
            None => {
                for i in 0..whole {
                    // SAFETY: `3 * i + 4 <= a.len()` and `4 * i + 4 <= out.len()`.
                    unsafe {
                        let p = a.as_ptr().add(3 * i);
                        let px = shade(vmulq_f64(w0, vld1q_f64(p)), vmulq_f64(w0, vld1q_f64(p.add(2))), &t);
                        vst1q_f32(out.as_mut_ptr().add(4 * i), px);
                    }
                }
            }
            Some(b) => {
                for i in 0..whole {
                    // SAFETY: `3 * i + 4` is within `a` and `b`, and `4 * i + 4 <= out.len()`.
                    unsafe {
                        let (p, q) = (a.as_ptr().add(3 * i), b.as_ptr().add(3 * i));
                        let s0 = vaddq_f64(vmulq_f64(w0, vld1q_f64(p)), vmulq_f64(w1, vld1q_f64(q)));
                        let s1 = vaddq_f64(vmulq_f64(w0, vld1q_f64(p.add(2))), vmulq_f64(w1, vld1q_f64(q.add(2))));
                        vst1q_f32(out.as_mut_ptr().add(4 * i), shade(s0, s1, &t));
                    }
                }
            }
        }
        super::shade3_scalar(&a[whole * 3..], b.map(|b| &b[whole * 3..]), w, lo, k, &mut out[whole * 4..]);
    }

    /// # Safety
    /// `a`, and `b` if there, have a value for each pixel of `out`.
    #[target_feature(enable = "neon")]
    pub unsafe fn shade1_neon(a: &[f64], b: Option<&[f64]>, w: [f64; 2], lo: &[f64; 3], k: &[f64; 3], out: &mut [f32]) {
        let t = terms(lo, k);
        let px = out.as_chunks_mut::<4>().0.iter_mut().zip(a);
        match b {
            None => {
                for (o, a) in px {
                    let s = vdupq_n_f64(w[0] * a);
                    // SAFETY: four values are written where there are four.
                    unsafe { vst1q_f32(o.as_mut_ptr(), shade(s, s, &t)) };
                }
            }
            Some(b) => {
                for ((o, a), b) in px.zip(b) {
                    let s = vdupq_n_f64(w[0] * a + w[1] * b);
                    // SAFETY: four values are written where there are four.
                    unsafe { vst1q_f32(o.as_mut_ptr(), shade(s, s, &t)) };
                }
            }
        }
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

    /// Over pixels with nothing on them, and next to them some with next to nothing, colours that
    /// let nothing through and others that do.
    #[test]
    fn over_nothing_matches_scalar() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        for n in [1usize, 2, 3, 4, 5, 8, 17, 100, 2713] {
            for alpha in [1.0f32, 0.999_999_94, 0.5] {
                let pick = values(n * 4, &mut seed);
                let mut under = values(n * 4, &mut seed);
                let mut src = values(n * 4, &mut seed);
                let mut cov = values(n, &mut seed);
                for i in 0..n {
                    let r = pick[i * 4].to_bits();
                    // Most have nothing under them; a few a zero with the other sign, or a speck.
                    match r % 8 {
                        0 => {}
                        1 => under[i * 4..i * 4 + 4].copy_from_slice(&[0.0, -0.0, 0.0, 0.0]),
                        2 => under[i * 4..i * 4 + 4].copy_from_slice(&[0.0, 0.0, 0.0, f32::MIN_POSITIVE]),
                        _ => under[i * 4..i * 4 + 4].fill(0.0),
                    }
                    if r / 8 % 4 != 0 {
                        src[i * 4 + 3] = 1.0;
                    }
                    if r / 32 % 4 != 0 {
                        cov[i] = 1.0;
                    }
                }
                for cov in [None, Some(&cov[..])] {
                    let (mut a, mut b) = (under.clone(), under.clone());
                    over_scalar(&mut a, &src, alpha, cov);
                    over(&mut b, &src, alpha, cov);
                    assert!(same(&a, &b), "n = {n}, alpha = {alpha}, cov = {}", cov.is_some());
                }
            }
        }
        // A zero with the other sign comes out as the long way leaves it.
        let mut px = [0.0f32; 4];
        over(&mut px, &[-0.0, 0.25, 1.0, 1.0], 1.0, None);
        assert_eq!(px.map(f32::to_bits), [0.0f32, 0.25, 1.0, 1.0].map(f32::to_bits));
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

    /// Numbers of every kind, from a seed.
    fn doubles(n: usize, seed: &mut u64) -> Vec<f64> {
        let mut next = move || {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            *seed
        };
        (0..n)
            .map(|_| {
                let r = next();
                match r % 31 {
                    0 => f64::NAN,
                    1 => f64::INFINITY,
                    2 => f64::NEG_INFINITY,
                    3 => -0.25,
                    4 => 1.75,
                    5 => 1.0,
                    6 | 7 => 0.0,
                    8 => -0.0,
                    9 => 1e300,
                    10 => -1e-300,
                    11 => (r >> 16) as f64 / 65536.0 % 256.0,
                    12 => (r >> 16) as f64 / 65536.0 % 256.0 / 255.0,
                    _ => (r >> 11) as f64 / (1u64 << 53) as f64,
                }
            })
            .collect()
    }

    fn same64(a: &[f64], b: &[f64]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits() || x.is_nan() && y.is_nan())
    }

    #[test]
    fn pairs3_matches_scalar() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for n in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 16, 17, 33, 100, 2713] {
            for len in [6usize, 7, 8, 9, 11, 12, 30, 301] {
                let row: Vec<u8> = doubles(len, &mut seed).iter().map(|v| v.to_bits() as u8).collect();
                // Cells anywhere, the last ones right at the end of the row.
                let at: Vec<u32> = (0..n).map(|i| if i % 3 == 2 { len - 6 } else { doubles(1, &mut seed)[0].to_bits() as usize % (len - 5) } as u32).collect();
                let w: Vec<[f64; 2]> = doubles(2 * n, &mut seed).as_chunks::<2>().0.to_vec();
                for room in [0, 1] {
                    let (mut a, mut b) = (vec![7.0f64; n * 3 + room], vec![7.0f64; n * 3 + room]);
                    pairs3_scalar(&row, &at, &w, &mut a);
                    pairs3(&row, &at, &w, &mut b);
                    assert!(same64(&a[..n * 3], &b[..n * 3]), "n = {n}, len = {len}, room = {room}");
                }
            }
        }
        // As many cells as all of them hold, and no value past the last.
        let mut out = [7.0f64; 7];
        pairs3(&[1, 2, 3, 10, 20, 30, 0, 0], &[0, 0, 0], &[[1.0, 0.5], [0.0, 2.0]], &mut out);
        assert_eq!(out[..6], [6.0, 12.0, 18.0, 20.0, 40.0, 60.0]);
    }

    #[test]
    fn shade_matches_scalar() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for n in [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 16, 17, 33, 100, 2713] {
            for case in 0..6 {
                let room = case % 2;
                let (a, b) = (doubles(n * 3 + room, &mut seed), doubles(n * 3 + room, &mut seed));
                let t = doubles(8, &mut seed);
                // Now and then terms like those of an image: colours from nothing to one.
                let (w, lo, k) = match case {
                    0 | 1 => ([0.75, 0.25], [0.0, 0.0, 0.0], [1.0 / 255.0; 3]),
                    2 => ([1.0, 0.5], [1.0, 0.5, -0.0], [-1.0 / 255.0, 0.001, -0.0]),
                    _ => ([t[0], t[1]], [t[2], t[3], t[4]], [t[5], t[6], t[7]]),
                };
                for b in [None, Some(&b[..])] {
                    let (mut p, mut q) = (vec![7.0f32; n * 4], vec![9.0f32; n * 4]);
                    shade3_scalar(&a, b, w, &lo, &k, &mut p);
                    shade3(&a, b, w, &lo, &k, &mut q);
                    assert!(same(&p, &q), "three: n = {n}, case = {case}, two = {}", b.is_some());
                    let (mut p, mut q) = (vec![7.0f32; n * 4], vec![9.0f32; n * 4]);
                    shade1_scalar(&a, b, w, &lo, &k, &mut p);
                    shade1(&a, b, w, &lo, &k, &mut q);
                    assert!(same(&p, &q), "one: n = {n}, case = {case}, two = {}", b.is_some());
                }
            }
        }
        let mut px = [7.0f32; 9];
        shade3(&[256.0, 512.0, 0.0, 64.0, 64.0, 1024.0, 9.0], Some(&[0.0, 0.0, 256.0, 0.0, 64.0, 0.0, 9.0]), [0.5, 1.0], &[0.0, 0.25, 0.0], &[1.0 / 256.0; 3], &mut px);
        assert_eq!(px, [0.5, 1.0, 1.0, 1.0, 0.125, 0.625, 1.0, 1.0, 7.0]);
        let mut px = [7.0f32; 8];
        shade1(&[128.0, 64.0], None, [0.5, 0.0], &[0.0, 0.25, 0.5], &[1.0 / 256.0, 1.0 / 256.0, -1.0 / 256.0], &mut px);
        assert_eq!(px, [0.25, 0.5, 0.25, 1.0, 0.125, 0.375, 0.375, 1.0]);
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
