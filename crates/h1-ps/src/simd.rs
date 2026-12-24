//! The handful of vector operations the kernels need, over three
//! implementations: AVX2, NEON and plain arrays.
//!
//! A strip is eight `f64` or `i32`, or sixteen `i16`. Comparisons give one
//! bit per lane. Every operation rounds exactly like the scalar one; there
//! is no fused multiply-add anywhere.
//!
//! The methods are `unsafe` because they take raw pointers and because the
//! AVX2 ones may only run after `is_x86_feature_detected!("avx2")`.
#![allow(unused_unsafe, clippy::missing_safety_doc)]

pub trait Isa: Copy + 'static {
    type F: Copy;
    type I: Copy;
    type H: Copy;

    unsafe fn fld(p: *const f64) -> Self::F;
    unsafe fn fst(p: *mut f64, v: Self::F);
    unsafe fn fset(v: f64) -> Self::F;
    unsafe fn fadd(a: Self::F, b: Self::F) -> Self::F;
    unsafe fn fsub(a: Self::F, b: Self::F) -> Self::F;
    unsafe fn fmul(a: Self::F, b: Self::F) -> Self::F;
    unsafe fn fdiv(a: Self::F, b: Self::F) -> Self::F;
    unsafe fn fsqrt(a: Self::F) -> Self::F;
    unsafe fn fabs(a: Self::F) -> Self::F;
    unsafe fn fneg(a: Self::F) -> Self::F;
    unsafe fn ffloor(a: Self::F) -> Self::F;
    unsafe fn fceil(a: Self::F) -> Self::F;
    unsafe fn ftrunc(a: Self::F) -> Self::F;
    unsafe fn flt(a: Self::F, b: Self::F) -> u8;
    unsafe fn fle(a: Self::F, b: Self::F) -> u8;
    unsafe fn feq(a: Self::F, b: Self::F) -> u8;
    unsafe fn fsel(m: u8, a: Self::F, b: Self::F) -> Self::F;

    unsafe fn ild(p: *const i32) -> Self::I;
    unsafe fn ist(p: *mut i32, v: Self::I);
    unsafe fn iset(v: i32) -> Self::I;
    unsafe fn iadd(a: Self::I, b: Self::I) -> Self::I;
    unsafe fn isub(a: Self::I, b: Self::I) -> Self::I;
    unsafe fn imul(a: Self::I, b: Self::I) -> Self::I;
    unsafe fn iand(a: Self::I, b: Self::I) -> Self::I;
    unsafe fn ior(a: Self::I, b: Self::I) -> Self::I;
    unsafe fn ixor(a: Self::I, b: Self::I) -> Self::I;
    /// Shifts by `0..=31`.
    unsafe fn ishl(a: Self::I, k: i32) -> Self::I;
    unsafe fn ishr(a: Self::I, k: i32) -> Self::I;
    unsafe fn iabs(a: Self::I) -> Self::I;
    /// All ones where negative.
    unsafe fn isign(a: Self::I) -> Self::I;
    unsafe fn ilt(a: Self::I, b: Self::I) -> u8;
    unsafe fn ieq(a: Self::I, b: Self::I) -> u8;
    unsafe fn isel(m: u8, a: Self::I, b: Self::I) -> Self::I;
    /// High half of the unsigned 64-bit product.
    unsafe fn imulhu(a: Self::I, b: Self::I) -> Self::I;
    unsafe fn i2f(a: Self::I) -> Self::F;
    /// `as i32`: truncates, saturates, NaN gives 0.
    unsafe fn f2i(a: Self::F) -> Self::I;

    unsafe fn hld(p: *const i16) -> Self::H;
    unsafe fn hst(p: *mut i16, v: Self::H);
    unsafe fn hset(v: i16) -> Self::H;
    unsafe fn hadd(a: Self::H, b: Self::H) -> Self::H;
    unsafe fn hsub(a: Self::H, b: Self::H) -> Self::H;
    unsafe fn hmul(a: Self::H, b: Self::H) -> Self::H;
    unsafe fn hand(a: Self::H, b: Self::H) -> Self::H;
    unsafe fn hor(a: Self::H, b: Self::H) -> Self::H;
    unsafe fn hxor(a: Self::H, b: Self::H) -> Self::H;
    /// All ones where negative.
    unsafe fn hsign(a: Self::H) -> Self::H;
    /// `(a * b + 2^14) >> 15`.
    unsafe fn hmulr(a: Self::H, b: Self::H) -> Self::H;
    /// Montgomery product: `(a * b - m * p) / 2^16` with
    /// `m = a * b * pinv mod 2^16` as a signed number, `p * pinv = 1`.
    unsafe fn hmont(a: Self::H, b: Self::H, pinv: Self::H, p: Self::H) -> Self::H;
    /// The same with `kpinv = k * pinv mod 2^16` known beforehand.
    unsafe fn hmontk(a: Self::H, k: Self::H, kpinv: Self::H, p: Self::H) -> Self::H;
    /// Low 16 bits of sixteen `i32`.
    unsafe fn i2h(a: Self::I, b: Self::I) -> Self::H;
    /// Zero and sign extension.
    unsafe fn h2iu(a: Self::H) -> (Self::I, Self::I);
    unsafe fn h2is(a: Self::H) -> (Self::I, Self::I);
}

/// Plain Rust, for every target.
#[derive(Clone, Copy)]
pub struct Plain;

macro_rules! each {
    ($n:literal, $i:ident => $e:expr) => {
        std::array::from_fn::<_, $n, _>(
            #[inline(always)]
            |$i| $e,
        )
    };
}

#[inline(always)]
fn bits8(f: impl Fn(usize) -> bool) -> u8 {
    let mut m = 0;
    for i in 0..8 {
        m |= (f(i) as u8) << i;
    }
    m
}

impl Isa for Plain {
    type F = [f64; 8];
    type I = [i32; 8];
    type H = [i16; 16];

    #[inline(always)]
    unsafe fn fld(p: *const f64) -> Self::F {
        unsafe { p.cast::<Self::F>().read() }
    }
    #[inline(always)]
    unsafe fn fst(p: *mut f64, v: Self::F) {
        unsafe { p.cast::<Self::F>().write(v) }
    }
    #[inline(always)]
    unsafe fn fset(v: f64) -> Self::F {
        [v; 8]
    }
    #[inline(always)]
    unsafe fn fadd(a: Self::F, b: Self::F) -> Self::F {
        each!(8, i => a[i] + b[i])
    }
    #[inline(always)]
    unsafe fn fsub(a: Self::F, b: Self::F) -> Self::F {
        each!(8, i => a[i] - b[i])
    }
    #[inline(always)]
    unsafe fn fmul(a: Self::F, b: Self::F) -> Self::F {
        each!(8, i => a[i] * b[i])
    }
    #[inline(always)]
    unsafe fn fdiv(a: Self::F, b: Self::F) -> Self::F {
        each!(8, i => a[i] / b[i])
    }
    #[inline(always)]
    unsafe fn fsqrt(a: Self::F) -> Self::F {
        each!(8, i => a[i].sqrt())
    }
    #[inline(always)]
    unsafe fn fabs(a: Self::F) -> Self::F {
        each!(8, i => a[i].abs())
    }
    #[inline(always)]
    unsafe fn fneg(a: Self::F) -> Self::F {
        each!(8, i => -a[i])
    }
    #[inline(always)]
    unsafe fn ffloor(a: Self::F) -> Self::F {
        each!(8, i => a[i].floor())
    }
    #[inline(always)]
    unsafe fn fceil(a: Self::F) -> Self::F {
        each!(8, i => a[i].ceil())
    }
    #[inline(always)]
    unsafe fn ftrunc(a: Self::F) -> Self::F {
        each!(8, i => a[i].trunc())
    }
    #[inline(always)]
    unsafe fn flt(a: Self::F, b: Self::F) -> u8 {
        bits8(|i| a[i] < b[i])
    }
    #[inline(always)]
    unsafe fn fle(a: Self::F, b: Self::F) -> u8 {
        bits8(|i| a[i] <= b[i])
    }
    #[inline(always)]
    unsafe fn feq(a: Self::F, b: Self::F) -> u8 {
        bits8(|i| a[i] == b[i])
    }
    #[inline(always)]
    unsafe fn fsel(m: u8, a: Self::F, b: Self::F) -> Self::F {
        each!(8, i => if m >> i & 1 != 0 { a[i] } else { b[i] })
    }

    #[inline(always)]
    unsafe fn ild(p: *const i32) -> Self::I {
        unsafe { p.cast::<Self::I>().read() }
    }
    #[inline(always)]
    unsafe fn ist(p: *mut i32, v: Self::I) {
        unsafe { p.cast::<Self::I>().write(v) }
    }
    #[inline(always)]
    unsafe fn iset(v: i32) -> Self::I {
        [v; 8]
    }
    #[inline(always)]
    unsafe fn iadd(a: Self::I, b: Self::I) -> Self::I {
        each!(8, i => a[i].wrapping_add(b[i]))
    }
    #[inline(always)]
    unsafe fn isub(a: Self::I, b: Self::I) -> Self::I {
        each!(8, i => a[i].wrapping_sub(b[i]))
    }
    #[inline(always)]
    unsafe fn imul(a: Self::I, b: Self::I) -> Self::I {
        each!(8, i => a[i].wrapping_mul(b[i]))
    }
    #[inline(always)]
    unsafe fn iand(a: Self::I, b: Self::I) -> Self::I {
        each!(8, i => a[i] & b[i])
    }
    #[inline(always)]
    unsafe fn ior(a: Self::I, b: Self::I) -> Self::I {
        each!(8, i => a[i] | b[i])
    }
    #[inline(always)]
    unsafe fn ixor(a: Self::I, b: Self::I) -> Self::I {
        each!(8, i => a[i] ^ b[i])
    }
    #[inline(always)]
    unsafe fn ishl(a: Self::I, k: i32) -> Self::I {
        each!(8, i => a[i].wrapping_shl(k as u32))
    }
    #[inline(always)]
    unsafe fn ishr(a: Self::I, k: i32) -> Self::I {
        each!(8, i => (a[i] as u32).wrapping_shr(k as u32) as i32)
    }
    #[inline(always)]
    unsafe fn iabs(a: Self::I) -> Self::I {
        each!(8, i => a[i].wrapping_abs())
    }
    #[inline(always)]
    unsafe fn isign(a: Self::I) -> Self::I {
        each!(8, i => a[i] >> 31)
    }
    #[inline(always)]
    unsafe fn ilt(a: Self::I, b: Self::I) -> u8 {
        bits8(|i| a[i] < b[i])
    }
    #[inline(always)]
    unsafe fn ieq(a: Self::I, b: Self::I) -> u8 {
        bits8(|i| a[i] == b[i])
    }
    #[inline(always)]
    unsafe fn isel(m: u8, a: Self::I, b: Self::I) -> Self::I {
        each!(8, i => if m >> i & 1 != 0 { a[i] } else { b[i] })
    }
    #[inline(always)]
    unsafe fn imulhu(a: Self::I, b: Self::I) -> Self::I {
        each!(8, i => ((a[i] as u32 as u64 * b[i] as u32 as u64) >> 32) as i32)
    }
    #[inline(always)]
    unsafe fn i2f(a: Self::I) -> Self::F {
        each!(8, i => a[i] as f64)
    }
    #[inline(always)]
    unsafe fn f2i(a: Self::F) -> Self::I {
        each!(8, i => a[i] as i32)
    }

    #[inline(always)]
    unsafe fn hld(p: *const i16) -> Self::H {
        unsafe { p.cast::<Self::H>().read() }
    }
    #[inline(always)]
    unsafe fn hst(p: *mut i16, v: Self::H) {
        unsafe { p.cast::<Self::H>().write(v) }
    }
    #[inline(always)]
    unsafe fn hset(v: i16) -> Self::H {
        [v; 16]
    }
    #[inline(always)]
    unsafe fn hadd(a: Self::H, b: Self::H) -> Self::H {
        each!(16, i => a[i].wrapping_add(b[i]))
    }
    #[inline(always)]
    unsafe fn hsub(a: Self::H, b: Self::H) -> Self::H {
        each!(16, i => a[i].wrapping_sub(b[i]))
    }
    #[inline(always)]
    unsafe fn hmul(a: Self::H, b: Self::H) -> Self::H {
        each!(16, i => a[i].wrapping_mul(b[i]))
    }
    #[inline(always)]
    unsafe fn hand(a: Self::H, b: Self::H) -> Self::H {
        each!(16, i => a[i] & b[i])
    }
    #[inline(always)]
    unsafe fn hor(a: Self::H, b: Self::H) -> Self::H {
        each!(16, i => a[i] | b[i])
    }
    #[inline(always)]
    unsafe fn hxor(a: Self::H, b: Self::H) -> Self::H {
        each!(16, i => a[i] ^ b[i])
    }
    #[inline(always)]
    unsafe fn hsign(a: Self::H) -> Self::H {
        each!(16, i => a[i] >> 15)
    }
    #[inline(always)]
    unsafe fn hmulr(a: Self::H, b: Self::H) -> Self::H {
        each!(16, i => ((a[i] as i32 * b[i] as i32 + (1 << 14)) >> 15) as i16)
    }
    #[inline(always)]
    unsafe fn hmont(a: Self::H, b: Self::H, pinv: Self::H, p: Self::H) -> Self::H {
        each!(16, i => {
            let t = a[i] as i32 * b[i] as i32;
            let m = (t as i16).wrapping_mul(pinv[i]);
            ((t >> 16) as i16).wrapping_sub(((m as i32 * p[i] as i32) >> 16) as i16)
        })
    }
    #[inline(always)]
    unsafe fn hmontk(a: Self::H, k: Self::H, kpinv: Self::H, p: Self::H) -> Self::H {
        each!(16, i => {
            let m = a[i].wrapping_mul(kpinv[i]);
            (((a[i] as i32 * k[i] as i32) >> 16) as i16).wrapping_sub(((m as i32 * p[i] as i32) >> 16) as i16)
        })
    }
    #[inline(always)]
    unsafe fn i2h(a: Self::I, b: Self::I) -> Self::H {
        each!(16, i => if i < 8 { a[i] as i16 } else { b[i - 8] as i16 })
    }
    #[inline(always)]
    unsafe fn h2iu(a: Self::H) -> (Self::I, Self::I) {
        (each!(8, i => a[i] as u16 as i32), each!(8, i => a[i + 8] as u16 as i32))
    }
    #[inline(always)]
    unsafe fn h2is(a: Self::H) -> (Self::I, Self::I) {
        (each!(8, i => a[i] as i32), each!(8, i => a[i + 8] as i32))
    }
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
pub struct Avx2;

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::{Avx2, Isa};
    use std::arch::x86_64::*;

    #[inline(always)]
    unsafe fn bits64(m: u8) -> [__m256d; 2] {
        unsafe {
            let v = _mm256_set1_epi64x(m as i64);
            let (l, h) = (_mm256_setr_epi64x(1, 2, 4, 8), _mm256_setr_epi64x(16, 32, 64, 128));
            [
                _mm256_castsi256_pd(_mm256_cmpeq_epi64(_mm256_and_si256(v, l), l)),
                _mm256_castsi256_pd(_mm256_cmpeq_epi64(_mm256_and_si256(v, h), h)),
            ]
        }
    }

    macro_rules! two {
        ($i:ident => $e:expr) => {{
            let lo = {
                let $i = 0;
                unsafe { $e }
            };
            let hi = {
                let $i = 1;
                unsafe { $e }
            };
            [lo, hi]
        }};
    }
    macro_rules! cmp {
        ($a:ident, $b:ident, $p:ident) => {
            unsafe {
                let l = _mm256_movemask_pd(_mm256_cmp_pd::<$p>($a[0], $b[0]));
                let h = _mm256_movemask_pd(_mm256_cmp_pd::<$p>($a[1], $b[1]));
                (l | h << 4) as u8
            }
        };
    }

    impl Isa for Avx2 {
        type F = [__m256d; 2];
        type I = __m256i;
        type H = __m256i;

        #[inline(always)]
        unsafe fn fld(p: *const f64) -> Self::F {
            two!(i => _mm256_loadu_pd(p.add(4 * i)))
        }
        #[inline(always)]
        unsafe fn fst(p: *mut f64, v: Self::F) {
            unsafe {
                _mm256_storeu_pd(p, v[0]);
                _mm256_storeu_pd(p.add(4), v[1]);
            }
        }
        #[inline(always)]
        unsafe fn fset(v: f64) -> Self::F {
            unsafe { [_mm256_set1_pd(v); 2] }
        }
        #[inline(always)]
        unsafe fn fadd(a: Self::F, b: Self::F) -> Self::F {
            two!(i => _mm256_add_pd(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn fsub(a: Self::F, b: Self::F) -> Self::F {
            two!(i => _mm256_sub_pd(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn fmul(a: Self::F, b: Self::F) -> Self::F {
            two!(i => _mm256_mul_pd(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn fdiv(a: Self::F, b: Self::F) -> Self::F {
            two!(i => _mm256_div_pd(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn fsqrt(a: Self::F) -> Self::F {
            two!(i => _mm256_sqrt_pd(a[i]))
        }
        #[inline(always)]
        unsafe fn fabs(a: Self::F) -> Self::F {
            two!(i => _mm256_andnot_pd(_mm256_set1_pd(-0.0), a[i]))
        }
        #[inline(always)]
        unsafe fn fneg(a: Self::F) -> Self::F {
            two!(i => _mm256_xor_pd(_mm256_set1_pd(-0.0), a[i]))
        }
        #[inline(always)]
        unsafe fn ffloor(a: Self::F) -> Self::F {
            two!(i => _mm256_floor_pd(a[i]))
        }
        #[inline(always)]
        unsafe fn fceil(a: Self::F) -> Self::F {
            two!(i => _mm256_ceil_pd(a[i]))
        }
        #[inline(always)]
        unsafe fn ftrunc(a: Self::F) -> Self::F {
            two!(i => _mm256_round_pd::<{ _MM_FROUND_TO_ZERO | _MM_FROUND_NO_EXC }>(a[i]))
        }
        #[inline(always)]
        unsafe fn flt(a: Self::F, b: Self::F) -> u8 {
            cmp!(a, b, _CMP_LT_OQ)
        }
        #[inline(always)]
        unsafe fn fle(a: Self::F, b: Self::F) -> u8 {
            cmp!(a, b, _CMP_LE_OQ)
        }
        #[inline(always)]
        unsafe fn feq(a: Self::F, b: Self::F) -> u8 {
            cmp!(a, b, _CMP_EQ_OQ)
        }
        #[inline(always)]
        unsafe fn fsel(m: u8, a: Self::F, b: Self::F) -> Self::F {
            unsafe {
                let m = bits64(m);
                [_mm256_blendv_pd(b[0], a[0], m[0]), _mm256_blendv_pd(b[1], a[1], m[1])]
            }
        }

        #[inline(always)]
        unsafe fn ild(p: *const i32) -> Self::I {
            unsafe { _mm256_loadu_si256(p.cast()) }
        }
        #[inline(always)]
        unsafe fn ist(p: *mut i32, v: Self::I) {
            unsafe { _mm256_storeu_si256(p.cast(), v) }
        }
        #[inline(always)]
        unsafe fn iset(v: i32) -> Self::I {
            unsafe { _mm256_set1_epi32(v) }
        }
        #[inline(always)]
        unsafe fn iadd(a: Self::I, b: Self::I) -> Self::I {
            unsafe { _mm256_add_epi32(a, b) }
        }
        #[inline(always)]
        unsafe fn isub(a: Self::I, b: Self::I) -> Self::I {
            unsafe { _mm256_sub_epi32(a, b) }
        }
        #[inline(always)]
        unsafe fn imul(a: Self::I, b: Self::I) -> Self::I {
            unsafe { _mm256_mullo_epi32(a, b) }
        }
        #[inline(always)]
        unsafe fn iand(a: Self::I, b: Self::I) -> Self::I {
            unsafe { _mm256_and_si256(a, b) }
        }
        #[inline(always)]
        unsafe fn ior(a: Self::I, b: Self::I) -> Self::I {
            unsafe { _mm256_or_si256(a, b) }
        }
        #[inline(always)]
        unsafe fn ixor(a: Self::I, b: Self::I) -> Self::I {
            unsafe { _mm256_xor_si256(a, b) }
        }
        #[inline(always)]
        unsafe fn ishl(a: Self::I, k: i32) -> Self::I {
            unsafe { _mm256_sll_epi32(a, _mm_cvtsi32_si128(k)) }
        }
        #[inline(always)]
        unsafe fn ishr(a: Self::I, k: i32) -> Self::I {
            unsafe { _mm256_srl_epi32(a, _mm_cvtsi32_si128(k)) }
        }
        #[inline(always)]
        unsafe fn iabs(a: Self::I) -> Self::I {
            unsafe { _mm256_abs_epi32(a) }
        }
        #[inline(always)]
        unsafe fn isign(a: Self::I) -> Self::I {
            unsafe { _mm256_srai_epi32::<31>(a) }
        }
        #[inline(always)]
        unsafe fn ilt(a: Self::I, b: Self::I) -> u8 {
            unsafe { _mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpgt_epi32(b, a))) as u8 }
        }
        #[inline(always)]
        unsafe fn ieq(a: Self::I, b: Self::I) -> u8 {
            unsafe { _mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpeq_epi32(a, b))) as u8 }
        }
        #[inline(always)]
        unsafe fn isel(m: u8, a: Self::I, b: Self::I) -> Self::I {
            unsafe {
                let w = _mm256_setr_epi32(1, 2, 4, 8, 16, 32, 64, 128);
                let m = _mm256_cmpeq_epi32(_mm256_and_si256(_mm256_set1_epi32(m as i32), w), w);
                _mm256_blendv_epi8(b, a, m)
            }
        }
        #[inline(always)]
        unsafe fn imulhu(a: Self::I, b: Self::I) -> Self::I {
            unsafe {
                let e = _mm256_mul_epu32(a, b);
                let o = _mm256_mul_epu32(_mm256_srli_epi64::<32>(a), _mm256_srli_epi64::<32>(b));
                _mm256_blend_epi32::<0b1010_1010>(_mm256_srli_epi64::<32>(e), o)
            }
        }
        #[inline(always)]
        unsafe fn i2f(a: Self::I) -> Self::F {
            unsafe { [_mm256_cvtepi32_pd(_mm256_castsi256_si128(a)), _mm256_cvtepi32_pd(_mm256_extracti128_si256::<1>(a))] }
        }
        #[inline(always)]
        unsafe fn f2i(a: Self::F) -> Self::I {
            let [l, h] = two!(i => {
                // NaN to zero, then clamp: every value left converts exactly.
                let x = _mm256_and_pd(a[i], _mm256_cmp_pd::<_CMP_ORD_Q>(a[i], a[i]));
                let x = _mm256_max_pd(x, _mm256_set1_pd(i32::MIN as f64));
                _mm256_cvttpd_epi32(_mm256_min_pd(x, _mm256_set1_pd(i32::MAX as f64)))
            });
            unsafe { _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(l), h) }
        }

        #[inline(always)]
        unsafe fn hld(p: *const i16) -> Self::H {
            unsafe { _mm256_loadu_si256(p.cast()) }
        }
        #[inline(always)]
        unsafe fn hst(p: *mut i16, v: Self::H) {
            unsafe { _mm256_storeu_si256(p.cast(), v) }
        }
        #[inline(always)]
        unsafe fn hset(v: i16) -> Self::H {
            unsafe { _mm256_set1_epi16(v) }
        }
        #[inline(always)]
        unsafe fn hadd(a: Self::H, b: Self::H) -> Self::H {
            unsafe { _mm256_add_epi16(a, b) }
        }
        #[inline(always)]
        unsafe fn hsub(a: Self::H, b: Self::H) -> Self::H {
            unsafe { _mm256_sub_epi16(a, b) }
        }
        #[inline(always)]
        unsafe fn hmul(a: Self::H, b: Self::H) -> Self::H {
            unsafe { _mm256_mullo_epi16(a, b) }
        }
        #[inline(always)]
        unsafe fn hand(a: Self::H, b: Self::H) -> Self::H {
            unsafe { _mm256_and_si256(a, b) }
        }
        #[inline(always)]
        unsafe fn hor(a: Self::H, b: Self::H) -> Self::H {
            unsafe { _mm256_or_si256(a, b) }
        }
        #[inline(always)]
        unsafe fn hxor(a: Self::H, b: Self::H) -> Self::H {
            unsafe { _mm256_xor_si256(a, b) }
        }
        #[inline(always)]
        unsafe fn hsign(a: Self::H) -> Self::H {
            unsafe { _mm256_srai_epi16::<15>(a) }
        }
        #[inline(always)]
        unsafe fn hmulr(a: Self::H, b: Self::H) -> Self::H {
            unsafe { _mm256_mulhrs_epi16(a, b) }
        }
        #[inline(always)]
        unsafe fn hmont(a: Self::H, b: Self::H, pinv: Self::H, p: Self::H) -> Self::H {
            unsafe {
                let m = _mm256_mullo_epi16(_mm256_mullo_epi16(a, b), pinv);
                _mm256_sub_epi16(_mm256_mulhi_epi16(a, b), _mm256_mulhi_epi16(m, p))
            }
        }
        #[inline(always)]
        unsafe fn hmontk(a: Self::H, k: Self::H, kpinv: Self::H, p: Self::H) -> Self::H {
            unsafe {
                let m = _mm256_mullo_epi16(a, kpinv);
                _mm256_sub_epi16(_mm256_mulhi_epi16(a, k), _mm256_mulhi_epi16(m, p))
            }
        }
        #[inline(always)]
        unsafe fn i2h(a: Self::I, b: Self::I) -> Self::H {
            unsafe {
                let m = _mm256_set1_epi32(0xffff);
                let p = _mm256_packus_epi32(_mm256_and_si256(a, m), _mm256_and_si256(b, m));
                _mm256_permute4x64_epi64::<0b11_01_10_00>(p)
            }
        }
        #[inline(always)]
        unsafe fn h2iu(a: Self::H) -> (Self::I, Self::I) {
            unsafe { (_mm256_cvtepu16_epi32(_mm256_castsi256_si128(a)), _mm256_cvtepu16_epi32(_mm256_extracti128_si256::<1>(a))) }
        }
        #[inline(always)]
        unsafe fn h2is(a: Self::H) -> (Self::I, Self::I) {
            unsafe { (_mm256_cvtepi16_epi32(_mm256_castsi256_si128(a)), _mm256_cvtepi16_epi32(_mm256_extracti128_si256::<1>(a))) }
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
pub struct Neon;

#[cfg(target_arch = "aarch64")]
mod neon {
    use super::{Isa, Neon};
    use std::arch::aarch64::*;

    const WEIGHTS: [u8; 8] = [1, 2, 4, 8, 16, 32, 64, 128];

    macro_rules! four {
        ($i:ident => $e:expr) => {
            std::array::from_fn::<_, 4, _>(
                #[inline(always)]
                |$i| unsafe { $e },
            )
        };
    }
    macro_rules! two {
        ($i:ident => $e:expr) => {
            std::array::from_fn::<_, 2, _>(
                #[inline(always)]
                |$i| unsafe { $e },
            )
        };
    }

    #[inline(always)]
    unsafe fn pack64(m: [uint64x2_t; 4]) -> u8 {
        unsafe {
            let a = vuzp1q_u32(vreinterpretq_u32_u64(m[0]), vreinterpretq_u32_u64(m[1]));
            let b = vuzp1q_u32(vreinterpretq_u32_u64(m[2]), vreinterpretq_u32_u64(m[3]));
            pack32([a, b])
        }
    }
    #[inline(always)]
    unsafe fn pack32(m: [uint32x4_t; 2]) -> u8 {
        unsafe {
            let h = vuzp1q_u16(vreinterpretq_u16_u32(m[0]), vreinterpretq_u16_u32(m[1]));
            vaddv_u8(vand_u8(vmovn_u16(h), vld1_u8(WEIGHTS.as_ptr())))
        }
    }
    #[inline(always)]
    unsafe fn wide32(m: u8) -> [int32x4_t; 2] {
        unsafe {
            let b = vtst_u8(vdup_n_u8(m), vld1_u8(WEIGHTS.as_ptr()));
            let h = vmovl_s8(vreinterpret_s8_u8(b));
            [vmovl_s16(vget_low_s16(h)), vmovl_high_s16(h)]
        }
    }

    impl Isa for Neon {
        type F = [float64x2_t; 4];
        type I = [int32x4_t; 2];
        type H = [int16x8_t; 2];

        #[inline(always)]
        unsafe fn fld(p: *const f64) -> Self::F {
            four!(i => vld1q_f64(p.add(2 * i)))
        }
        #[inline(always)]
        unsafe fn fst(p: *mut f64, v: Self::F) {
            unsafe {
                vst1q_f64(p, v[0]);
                vst1q_f64(p.add(2), v[1]);
                vst1q_f64(p.add(4), v[2]);
                vst1q_f64(p.add(6), v[3]);
            }
        }
        #[inline(always)]
        unsafe fn fset(v: f64) -> Self::F {
            unsafe { [vdupq_n_f64(v); 4] }
        }
        #[inline(always)]
        unsafe fn fadd(a: Self::F, b: Self::F) -> Self::F {
            four!(i => vaddq_f64(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn fsub(a: Self::F, b: Self::F) -> Self::F {
            four!(i => vsubq_f64(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn fmul(a: Self::F, b: Self::F) -> Self::F {
            four!(i => vmulq_f64(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn fdiv(a: Self::F, b: Self::F) -> Self::F {
            four!(i => vdivq_f64(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn fsqrt(a: Self::F) -> Self::F {
            four!(i => vsqrtq_f64(a[i]))
        }
        #[inline(always)]
        unsafe fn fabs(a: Self::F) -> Self::F {
            four!(i => vabsq_f64(a[i]))
        }
        #[inline(always)]
        unsafe fn fneg(a: Self::F) -> Self::F {
            four!(i => vnegq_f64(a[i]))
        }
        #[inline(always)]
        unsafe fn ffloor(a: Self::F) -> Self::F {
            four!(i => vrndmq_f64(a[i]))
        }
        #[inline(always)]
        unsafe fn fceil(a: Self::F) -> Self::F {
            four!(i => vrndpq_f64(a[i]))
        }
        #[inline(always)]
        unsafe fn ftrunc(a: Self::F) -> Self::F {
            four!(i => vrndq_f64(a[i]))
        }
        #[inline(always)]
        unsafe fn flt(a: Self::F, b: Self::F) -> u8 {
            unsafe { pack64(four!(i => vcltq_f64(a[i], b[i]))) }
        }
        #[inline(always)]
        unsafe fn fle(a: Self::F, b: Self::F) -> u8 {
            unsafe { pack64(four!(i => vcleq_f64(a[i], b[i]))) }
        }
        #[inline(always)]
        unsafe fn feq(a: Self::F, b: Self::F) -> u8 {
            unsafe { pack64(four!(i => vceqq_f64(a[i], b[i]))) }
        }
        #[inline(always)]
        unsafe fn fsel(m: u8, a: Self::F, b: Self::F) -> Self::F {
            unsafe {
                let w = wide32(m);
                let q = [
                    vmovl_s32(vget_low_s32(w[0])),
                    vmovl_high_s32(w[0]),
                    vmovl_s32(vget_low_s32(w[1])),
                    vmovl_high_s32(w[1]),
                ];
                four!(i => vbslq_f64(vreinterpretq_u64_s64(q[i]), a[i], b[i]))
            }
        }

        #[inline(always)]
        unsafe fn ild(p: *const i32) -> Self::I {
            two!(i => vld1q_s32(p.add(4 * i)))
        }
        #[inline(always)]
        unsafe fn ist(p: *mut i32, v: Self::I) {
            unsafe {
                vst1q_s32(p, v[0]);
                vst1q_s32(p.add(4), v[1]);
            }
        }
        #[inline(always)]
        unsafe fn iset(v: i32) -> Self::I {
            unsafe { [vdupq_n_s32(v); 2] }
        }
        #[inline(always)]
        unsafe fn iadd(a: Self::I, b: Self::I) -> Self::I {
            two!(i => vaddq_s32(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn isub(a: Self::I, b: Self::I) -> Self::I {
            two!(i => vsubq_s32(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn imul(a: Self::I, b: Self::I) -> Self::I {
            two!(i => vmulq_s32(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn iand(a: Self::I, b: Self::I) -> Self::I {
            two!(i => vandq_s32(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn ior(a: Self::I, b: Self::I) -> Self::I {
            two!(i => vorrq_s32(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn ixor(a: Self::I, b: Self::I) -> Self::I {
            two!(i => veorq_s32(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn ishl(a: Self::I, k: i32) -> Self::I {
            two!(i => vshlq_s32(a[i], vdupq_n_s32(k)))
        }
        #[inline(always)]
        unsafe fn ishr(a: Self::I, k: i32) -> Self::I {
            two!(i => vreinterpretq_s32_u32(vshlq_u32(vreinterpretq_u32_s32(a[i]), vdupq_n_s32(-k))))
        }
        #[inline(always)]
        unsafe fn iabs(a: Self::I) -> Self::I {
            two!(i => vabsq_s32(a[i]))
        }
        #[inline(always)]
        unsafe fn isign(a: Self::I) -> Self::I {
            two!(i => vshrq_n_s32::<31>(a[i]))
        }
        #[inline(always)]
        unsafe fn ilt(a: Self::I, b: Self::I) -> u8 {
            unsafe { pack32(two!(i => vcltq_s32(a[i], b[i]))) }
        }
        #[inline(always)]
        unsafe fn ieq(a: Self::I, b: Self::I) -> u8 {
            unsafe { pack32(two!(i => vceqq_s32(a[i], b[i]))) }
        }
        #[inline(always)]
        unsafe fn isel(m: u8, a: Self::I, b: Self::I) -> Self::I {
            unsafe {
                let w = wide32(m);
                two!(i => vbslq_s32(vreinterpretq_u32_s32(w[i]), a[i], b[i]))
            }
        }
        #[inline(always)]
        unsafe fn imulhu(a: Self::I, b: Self::I) -> Self::I {
            two!(i => {
                let (x, y) = (vreinterpretq_u32_s32(a[i]), vreinterpretq_u32_s32(b[i]));
                let l = vmull_u32(vget_low_u32(x), vget_low_u32(y));
                let h = vmull_high_u32(x, y);
                vreinterpretq_s32_u32(vuzp2q_u32(vreinterpretq_u32_u64(l), vreinterpretq_u32_u64(h)))
            })
        }
        #[inline(always)]
        unsafe fn i2f(a: Self::I) -> Self::F {
            unsafe {
                [
                    vcvtq_f64_s64(vmovl_s32(vget_low_s32(a[0]))),
                    vcvtq_f64_s64(vmovl_high_s32(a[0])),
                    vcvtq_f64_s64(vmovl_s32(vget_low_s32(a[1]))),
                    vcvtq_f64_s64(vmovl_high_s32(a[1])),
                ]
            }
        }
        #[inline(always)]
        unsafe fn f2i(a: Self::F) -> Self::I {
            // Both conversions saturate; NaN gives 0.
            two!(i => vqmovn_high_s64(vqmovn_s64(vcvtq_s64_f64(a[2 * i])), vcvtq_s64_f64(a[2 * i + 1])))
        }

        #[inline(always)]
        unsafe fn hld(p: *const i16) -> Self::H {
            two!(i => vld1q_s16(p.add(8 * i)))
        }
        #[inline(always)]
        unsafe fn hst(p: *mut i16, v: Self::H) {
            unsafe {
                vst1q_s16(p, v[0]);
                vst1q_s16(p.add(8), v[1]);
            }
        }
        #[inline(always)]
        unsafe fn hset(v: i16) -> Self::H {
            unsafe { [vdupq_n_s16(v); 2] }
        }
        #[inline(always)]
        unsafe fn hadd(a: Self::H, b: Self::H) -> Self::H {
            two!(i => vaddq_s16(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn hsub(a: Self::H, b: Self::H) -> Self::H {
            two!(i => vsubq_s16(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn hmul(a: Self::H, b: Self::H) -> Self::H {
            two!(i => vmulq_s16(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn hand(a: Self::H, b: Self::H) -> Self::H {
            two!(i => vandq_s16(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn hor(a: Self::H, b: Self::H) -> Self::H {
            two!(i => vorrq_s16(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn hxor(a: Self::H, b: Self::H) -> Self::H {
            two!(i => veorq_s16(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn hsign(a: Self::H) -> Self::H {
            two!(i => vshrq_n_s16::<15>(a[i]))
        }
        #[inline(always)]
        unsafe fn hmulr(a: Self::H, b: Self::H) -> Self::H {
            two!(i => vqrdmulhq_s16(a[i], b[i]))
        }
        #[inline(always)]
        unsafe fn hmont(a: Self::H, b: Self::H, pinv: Self::H, p: Self::H) -> Self::H {
            // The doubled products have equal low halves, so the halved
            // difference of the high halves is exact.
            two!(i => {
                let m = vmulq_s16(vmulq_s16(a[i], b[i]), pinv[i]);
                vhsubq_s16(vqdmulhq_s16(a[i], b[i]), vqdmulhq_s16(m, p[i]))
            })
        }
        #[inline(always)]
        unsafe fn hmontk(a: Self::H, k: Self::H, kpinv: Self::H, p: Self::H) -> Self::H {
            two!(i => {
                let m = vmulq_s16(a[i], kpinv[i]);
                vhsubq_s16(vqdmulhq_s16(a[i], k[i]), vqdmulhq_s16(m, p[i]))
            })
        }
        #[inline(always)]
        unsafe fn i2h(a: Self::I, b: Self::I) -> Self::H {
            unsafe {
                let f = |x: [int32x4_t; 2]| vuzp1q_s16(vreinterpretq_s16_s32(x[0]), vreinterpretq_s16_s32(x[1]));
                [f(a), f(b)]
            }
        }
        #[inline(always)]
        unsafe fn h2iu(a: Self::H) -> (Self::I, Self::I) {
            unsafe {
                let f = |x: int16x8_t| {
                    let u = vreinterpretq_u16_s16(x);
                    [vreinterpretq_s32_u32(vmovl_u16(vget_low_u16(u))), vreinterpretq_s32_u32(vmovl_high_u16(u))]
                };
                (f(a[0]), f(a[1]))
            }
        }
        #[inline(always)]
        unsafe fn h2is(a: Self::H) -> (Self::I, Self::I) {
            unsafe {
                let f = |x: int16x8_t| [vmovl_s16(vget_low_s16(x)), vmovl_high_s16(x)];
                (f(a[0]), f(a[1]))
            }
        }
    }
}
