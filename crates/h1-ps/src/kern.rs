//! Batch kernels: each one applies one operation, or a few fused ones, to a
//! row of lanes.
//!
//! A row is a buffer with room for a whole batch, 64-byte aligned, that holds
//! `f64`, `i32`, `i16` or one bit per lane depending on the register. Lanes
//! are processed in strips of eight or sixteen, so kernels also compute the
//! lanes between `lanes` and the next multiple of sixteen: harmless, since
//! no operation traps and the bits of those lanes are never looked at.
//!
//! Operands may be the destination: a strip is read whole before any of it
//! is written.

use crate::simd::{Isa, Plain};
use crate::{deg_cos, deg_sin};

/// Execution state shared by the kernels of a batch.
pub struct Cx {
    /// Register file: one pointer per register.
    pub ptr: *const *mut u8,
    /// Lanes in use.
    pub lanes: usize,
    /// Operations to skip, set by the control kernels.
    pub skip: usize,
    /// One bit per lane: the lane must go through the interpreter.
    pub bad: *mut u64,
}

pub type Kern = unsafe fn(&mut Cx, &Op);

#[derive(Clone, Copy)]
pub struct Op {
    pub f: Kern,
    /// Constants: two `f64`, two `i32` or eight `i16`.
    pub k: [u64; 2],
    /// Destination, operands and activity mask.
    pub d: u16,
    pub a: u16,
    pub b: u16,
    pub c: u16,
    pub m: u16,
}

impl Op {
    #[inline(always)]
    fn kf(&self, i: usize) -> f64 {
        f64::from_bits(self.k[i])
    }
    #[inline(always)]
    fn ki(&self, i: usize) -> i32 {
        self.k[i] as u32 as i32
    }
    #[inline(always)]
    fn kh(&self, i: usize) -> i16 {
        (self.k[i / 4] >> (16 * (i % 4))) as u16 as i16
    }
}

pub fn pack_h(v: [i16; 8]) -> [u64; 2] {
    let f = |s: &[i16]| s.iter().rev().fold(0u64, |a, x| a << 16 | *x as u16 as u64);
    [f(&v[..4]), f(&v[4..])]
}

impl Cx {
    #[inline(always)]
    unsafe fn p<T>(&self, r: u16) -> *mut T {
        // Registers are numbered below the size of the file by `lower`.
        unsafe { (*self.ptr.add(r as usize)).cast() }
    }
    #[inline(always)]
    fn words(&self) -> usize {
        self.lanes.div_ceil(64)
    }
}

pub trait Body {
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Machine {
    /// Portable code, whatever the compiler makes of it.
    Plain,
    #[cfg(target_arch = "x86_64")]
    Avx2,
    #[cfg(target_arch = "aarch64")]
    Neon,
}

impl Machine {
    pub fn best() -> Machine {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            return Machine::Avx2;
        }
        #[cfg(target_arch = "aarch64")]
        return Machine::Neon;
        #[cfg(not(target_arch = "aarch64"))]
        Machine::Plain
    }

    /// Every implementation that this machine can run.
    #[cfg(test)]
    pub fn all() -> Vec<Machine> {
        let mut v = vec![Machine::Plain];
        if Machine::best() != Machine::Plain {
            v.push(Machine::best());
        }
        v
    }
}

unsafe fn on_plain<K: Body>(cx: &mut Cx, op: &Op) {
    unsafe { K::run::<Plain>(cx, op) }
}
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn on_avx2<K: Body>(cx: &mut Cx, op: &Op) {
    unsafe { K::run::<crate::simd::Avx2>(cx, op) }
}
#[cfg(target_arch = "aarch64")]
unsafe fn on_neon<K: Body>(cx: &mut Cx, op: &Op) {
    unsafe { K::run::<crate::simd::Neon>(cx, op) }
}

fn pick<K: Body>(m: Machine) -> Kern {
    match m {
        Machine::Plain => on_plain::<K>,
        #[cfg(target_arch = "x86_64")]
        Machine::Avx2 => on_avx2::<K>,
        #[cfg(target_arch = "aarch64")]
        Machine::Neon => on_neon::<K>,
    }
}

/// Turns a run-time code into a constant.
macro_rules! by {
    ($v:expr, $t:ty, [$($n:literal)*], $N:ident => $body:expr) => {
        match $v {
            $($n => { const $N: $t = $n; $body })*
            _ => unreachable!(),
        }
    };
}
macro_rules! flag {
    ($v:expr, $N:ident => $body:expr) => {
        if $v { const $N: bool = true; $body } else { const $N: bool = false; $body }
    };
}

// ---- f64 ----

pub const ADD: u8 = 0;
pub const SUB: u8 = 1;
/// `b - a`.
pub const RSUB: u8 = 2;
pub const MUL: u8 = 3;
/// `a * |b|`.
pub const MULABS: u8 = 4;
/// `|a * b|`.
pub const ABSMUL: u8 = 5;
/// `|a - b|`.
pub const ABSSUB: u8 = 6;
pub const DIV: u8 = 7;
/// `b / a`.
pub const RDIV: u8 = 8;
/// Just `a`.
pub const FST: u8 = 9;

#[inline(always)]
unsafe fn ap<S: Isa>(o: u8, a: S::F, b: S::F) -> S::F {
    unsafe {
        match o {
            ADD => S::fadd(a, b),
            SUB => S::fsub(a, b),
            RSUB => S::fsub(b, a),
            MUL => S::fmul(a, b),
            MULABS => S::fmul(a, S::fabs(b)),
            ABSMUL => S::fabs(S::fmul(a, b)),
            ABSSUB => S::fabs(S::fsub(a, b)),
            DIV => S::fdiv(a, b),
            RDIV => S::fdiv(b, a),
            _ => a,
        }
    }
}

/// An operand that is a register or a constant.
#[inline(always)]
unsafe fn fop<S: Isa>(k: bool, p: *const f64, v: S::F, i: usize) -> S::F {
    if k { v } else { unsafe { S::fld(p.add(i)) } }
}

struct F2<const O: u8, const KB: bool>;
impl<const O: u8, const KB: bool> Body for F2<O, KB> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b) = (cx.p::<f64>(op.d), cx.p::<f64>(op.a), cx.p::<f64>(op.b));
            let k = S::fset(op.kf(0));
            for i in (0..cx.lanes).step_by(8) {
                S::fst(d.add(i), ap::<S>(O, S::fld(a.add(i)), fop::<S>(KB, b, k, i)));
            }
        }
    }
}
pub fn f2(m: Machine, o: u8, kb: bool) -> Kern {
    by!(o, u8, [0 1 2 3 4 5 6 7 8], O => flag!(kb, KB => pick::<F2<O, KB>>(m)))
}

struct F3<const O: u8, const P: u8, const KB: bool, const KC: bool>;
impl<const O: u8, const P: u8, const KB: bool, const KC: bool> Body for F3<O, P, KB, KC> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b, c) = (cx.p::<f64>(op.d), cx.p::<f64>(op.a), cx.p::<f64>(op.b), cx.p::<f64>(op.c));
            let (k, l) = (S::fset(op.kf(0)), S::fset(op.kf(1)));
            for i in (0..cx.lanes).step_by(8) {
                let t = ap::<S>(O, S::fld(a.add(i)), fop::<S>(KB, b, k, i));
                S::fst(d.add(i), ap::<S>(P, t, fop::<S>(KC, c, l, i)));
            }
        }
    }
}
/// `p(o(a, b), c)`; `o` up to `ABSSUB`, `p` up to `MUL`.
pub fn f3(m: Machine, o: u8, p: u8, kb: bool, kc: bool) -> Kern {
    by!(o, u8, [0 1 2 3 4 5 6], O => by!(p, u8, [0 1 2 3], P => flag!(kb, KB => flag!(kc, KC => pick::<F3<O, P, KB, KC>>(m)))))
}

pub const LT: u8 = 0;
pub const LE: u8 = 1;
pub const GT: u8 = 2;
pub const GE: u8 = 3;
pub const EQ: u8 = 4;

struct FCmp<const O: u8, const C: u8, const KB: bool, const KC: bool>;
impl<const O: u8, const C: u8, const KB: bool, const KC: bool> Body for FCmp<O, C, KB, KC> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b, c) = (cx.p::<u8>(op.d), cx.p::<f64>(op.a), cx.p::<f64>(op.b), cx.p::<f64>(op.c));
            let (k, l) = (S::fset(op.kf(0)), S::fset(op.kf(1)));
            for i in (0..cx.lanes).step_by(8) {
                let x = S::fld(a.add(i));
                let t = if O == FST { x } else { ap::<S>(O, x, fop::<S>(KB, b, k, i)) };
                let u = fop::<S>(KC, c, l, i);
                *d.add(i / 8) = match C {
                    LT => S::flt(t, u),
                    LE => S::fle(t, u),
                    GT => S::flt(u, t),
                    GE => S::fle(u, t),
                    _ => S::feq(t, u),
                };
            }
        }
    }
}
/// `o(a, b) ? c`, with `o` one of `ADD`, `SUB`, `MUL`, `FST`.
pub fn fcmp(m: Machine, o: u8, c: u8, kb: bool, kc: bool) -> Kern {
    by!(o, u8, [0 1 3 9], O => by!(c, u8, [0 1 2 3 4], C => flag!(kb, KB => flag!(kc, KC => pick::<FCmp<O, C, KB, KC>>(m)))))
}

pub const NEG: u8 = 0;
pub const ABS: u8 = 1;
pub const SQRT: u8 = 2;
pub const FLOOR: u8 = 3;
pub const CEIL: u8 = 4;
pub const TRUNC: u8 = 5;
pub const ROUND: u8 = 6;

struct F1<const O: u8>;
impl<const O: u8> Body for F1<O> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<f64>(op.d), cx.p::<f64>(op.a));
            for i in (0..cx.lanes).step_by(8) {
                let x = S::fld(a.add(i));
                S::fst(
                    d.add(i),
                    match O {
                        NEG => S::fneg(x),
                        ABS => S::fabs(x),
                        SQRT => S::fsqrt(x),
                        FLOOR => S::ffloor(x),
                        CEIL => S::fceil(x),
                        TRUNC => S::ftrunc(x),
                        _ => S::ffloor(S::fadd(x, S::fset(0.5))),
                    },
                );
            }
        }
    }
}
pub fn f1(m: Machine, o: u8) -> Kern {
    by!(o, u8, [0 1 2 3 4 5 6], O => pick::<F1<O>>(m))
}

/// `x % y` for integral `y`, `1 <= |y| < 2^31`, computed by strips. The
/// quotient is off by one at most; every product and difference is exact for
/// `|x| < 2^52` because the remainder is a multiple of the last bit of `x`
/// no larger than `x`.
#[inline(always)]
unsafe fn rem_strip<S: Isa>(x: S::F, y: f64) -> [f64; 8] {
    unsafe {
        let ay = y.abs();
        let (k, z) = (S::fset(ay), S::fset(0.0));
        let mut r = [0.0; 8];
        if S::flt(S::fabs(x), S::fset(4503599627370496.0)) == 0xff {
            let t = S::fsub(x, S::fmul(S::ftrunc(S::fdiv(x, k)), k));
            let neg = S::flt(x, z);
            let low = S::flt(t, z) & !neg;
            let high = S::flt(z, t) & neg;
            let t = S::fsel(low, S::fadd(t, k), t);
            S::fst(r.as_mut_ptr(), S::fsel(high, S::fsub(t, k), t));
        } else {
            S::fst(r.as_mut_ptr(), x);
            for v in &mut r {
                *v %= ay;
            }
        }
        r
    }
}

pub const SIN: u8 = 0;
pub const COS: u8 = 1;
pub const LN: u8 = 2;
pub const LOG: u8 = 3;

/// Library functions, one active lane at a time: the results are those of
/// the interpreter because the calls are the same.
struct Lib1<const O: u8>;
impl<const O: u8> Body for Lib1<O> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, m) = (cx.p::<f64>(op.d), cx.p::<f64>(op.a), cx.p::<u8>(op.m));
            for i in (0..cx.lanes).step_by(8) {
                let on = *m.add(i / 8);
                if on == 0 {
                    continue;
                }
                let x = S::fld(a.add(i));
                let mut v = if O <= COS {
                    rem_strip::<S>(x, 360.0)
                } else {
                    let mut v = [0.0; 8];
                    S::fst(v.as_mut_ptr(), x);
                    v
                };
                for (j, v) in v.iter_mut().enumerate().take(cx.lanes - i) {
                    if on >> j & 1 != 0 {
                        *v = match O {
                            SIN => deg_sin(*v),
                            COS => deg_cos(*v),
                            LN => v.ln(),
                            _ => v.log10(),
                        };
                    }
                }
                S::fst(d.add(i), S::fld(v.as_ptr()));
            }
        }
    }
}
pub fn lib1(m: Machine, o: u8) -> Kern {
    by!(o, u8, [0 1 2 3], O => pick::<Lib1<O>>(m))
}

/// Largest operand of [`trig`] in degrees, and its largest distance to what
/// `deg_sin` and `deg_cos` return. The distance has room for an error of
/// 10^-10 in the sine of the platform, which is good to 10^-15 or so.
pub const TRIG_MAX: f64 = 17592186044416.0;
pub const TRIG_ERR: f64 = 1e-9;

/// Approximate sine or cosine of every lane, to tell the points where the
/// exact one is not needed.
struct Trig<const COSINE: bool>;
impl<const COSINE: bool> Body for Trig<COSINE> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<f64>(op.d), cx.p::<f64>(op.a));
            let k = |x: f64| S::fset(x);
            for i in (0..cx.lanes).step_by(8) {
                let x = S::fld(a.add(i));
                // x = 180 q + r, with |r| < 90.02 however the quotient is
                // rounded; the product is exact and so is the difference
                // but for q = -1.
                let t = S::fmul(x, k(1.0 / 180.0));
                let q = S::ffloor(if COSINE { t } else { S::fadd(t, k(0.5)) });
                let r = S::fsub(x, S::fmul(q, k(180.0)));
                let r = if COSINE { S::fsub(k(90.0), r) } else { r };
                // 1 for an even q, -1 for an odd one.
                let half = S::fmul(q, k(0.5));
                let odd = S::fsub(half, S::ffloor(half));
                let sign = S::fsub(k(1.0), S::fmul(odd, k(4.0)));
                // Taylor's series; the first term left out is below 7e-10.
                let r = S::fmul(r, k(std::f64::consts::PI / 180.0));
                let z = S::fmul(r, r);
                let mut p = k(1.0 / 6227020800.0);
                for c in [-1.0 / 39916800.0, 1.0 / 362880.0, -1.0 / 5040.0, 1.0 / 120.0, -1.0 / 6.0, 1.0] {
                    p = S::fadd(S::fmul(p, z), k(c));
                }
                S::fst(d.add(i), S::fmul(S::fmul(p, r), sign));
            }
        }
    }
}
pub fn trig(m: Machine, cosine: bool) -> Kern {
    flag!(cosine, C => pick::<Trig<C>>(m))
}

/// Calls `f` for every active lane.
#[inline(always)]
unsafe fn active(cx: &Cx, op: &Op, mut f: impl FnMut(usize)) {
    unsafe {
        let m = cx.p::<u64>(op.m);
        for w in 0..cx.words() {
            let mut b = *m.add(w);
            while b != 0 {
                let i = w * 64 + b.trailing_zeros() as usize;
                if i >= cx.lanes {
                    break;
                }
                b &= b - 1;
                f(i);
            }
        }
    }
}

#[inline(always)]
unsafe fn flag_bad(cx: &Cx, i: usize) {
    unsafe { *cx.bad.add(i / 64) |= 1 << (i % 64) }
}

pub unsafe fn atan(cx: &mut Cx, op: &Op) {
    unsafe {
        let (d, a, b) = (cx.p::<f64>(op.d), cx.p::<f64>(op.a), cx.p::<f64>(op.b));
        active(cx, op, |i| {
            *d.add(i) = crate::deg_atan(*a.add(i), *b.add(i));
        });
    }
}
pub unsafe fn exp(cx: &mut Cx, op: &Op) {
    unsafe {
        let (d, a, b) = (cx.p::<f64>(op.d), cx.p::<f64>(op.a), cx.p::<f64>(op.b));
        active(cx, op, |i| *d.add(i) = (*a.add(i)).powf(*b.add(i)));
    }
}

/// `idiv` on reals; `k[0]` is non-zero when a quotient of 2^31 is ambiguous.
pub unsafe fn fdivi(cx: &mut Cx, op: &Op) {
    unsafe {
        let (d, a, b) = (cx.p::<i32>(op.d), cx.p::<f64>(op.a), cx.p::<f64>(op.b));
        // The destination may be one of the operands, with narrower lanes:
        // lane `i` is written below where lane `i + 1` is read.
        active(cx, op, |i| {
            let (x, y) = (*a.add(i), *b.add(i));
            let q = (x / y).trunc();
            if y == 0.0 || op.k[0] != 0 && q == 2147483648.0 {
                flag_bad(cx, i);
            }
            *d.add(i) = q as i32;
        });
    }
}
pub unsafe fn fremi(cx: &mut Cx, op: &Op) {
    unsafe {
        let (d, a, b) = (cx.p::<i32>(op.d), cx.p::<f64>(op.a), cx.p::<f64>(op.b));
        active(cx, op, |i| {
            let (x, y) = (*a.add(i), *b.add(i));
            if y == 0.0 {
                flag_bad(cx, i);
            }
            *d.add(i) = (x % y) as i32;
        });
    }
}

struct FRemK;
impl Body for FRemK {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<i32>(op.d), cx.p::<f64>(op.a));
            for i in (0..cx.lanes).step_by(8) {
                let r = rem_strip::<S>(S::fld(a.add(i)), op.kf(0));
                S::ist(d.add(i), S::f2i(S::fld(r.as_ptr())));
            }
        }
    }
}
/// `mod` of a real by a constant that satisfies [`rem_k_ok`].
pub fn fremk(m: Machine) -> Kern {
    pick::<FRemK>(m)
}
pub fn rem_k_ok(y: f64) -> bool {
    y.fract() == 0.0 && y.abs() >= 1.0 && y.abs() < 2147483648.0
}

struct FSel<const KA: bool, const KB: bool>;
impl<const KA: bool, const KB: bool> Body for FSel<KA, KB> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b, m) = (cx.p::<f64>(op.d), cx.p::<f64>(op.a), cx.p::<f64>(op.b), cx.p::<u8>(op.c));
            let (k, l) = (S::fset(op.kf(0)), S::fset(op.kf(1)));
            for i in (0..cx.lanes).step_by(8) {
                S::fst(d.add(i), S::fsel(*m.add(i / 8), fop::<S>(KA, a, k, i), fop::<S>(KB, b, l, i)));
            }
        }
    }
}
/// `c ? a : b`.
pub fn fsel(m: Machine, ka: bool, kb: bool) -> Kern {
    flag!(ka, KA => flag!(kb, KB => pick::<FSel<KA, KB>>(m)))
}

pub unsafe fn ffill(cx: &mut Cx, op: &Op) {
    unsafe { std::slice::from_raw_parts_mut(cx.p::<f64>(op.d), cx.lanes.next_multiple_of(16)).fill(op.kf(0)) }
}
pub unsafe fn ifill(cx: &mut Cx, op: &Op) {
    unsafe { std::slice::from_raw_parts_mut(cx.p::<i32>(op.d), cx.lanes.next_multiple_of(16)).fill(op.ki(0)) }
}
pub unsafe fn bfill(cx: &mut Cx, op: &Op) {
    unsafe { std::slice::from_raw_parts_mut(cx.p::<u64>(op.d), cx.words()).fill(op.k[0]) }
}
/// Copies `k[0]` bits per lane.
pub unsafe fn copy(cx: &mut Cx, op: &Op) {
    unsafe {
        let n = (cx.lanes * op.k[0] as usize).div_ceil(8);
        std::ptr::copy(cx.p::<u8>(op.a), cx.p::<u8>(op.d), n);
    }
}

/// Points whose result is `-0.0`.
pub unsafe fn chk_negz(cx: &mut Cx, op: &Op) {
    unsafe {
        let a = cx.p::<u64>(op.a);
        active(cx, op, |i| {
            if *a.add(i) == 1 << 63 {
                flag_bad(cx, i);
            }
        });
    }
}
/// Points whose operand is `+0.0`.
pub unsafe fn chk_posz(cx: &mut Cx, op: &Op) {
    unsafe {
        let a = cx.p::<u64>(op.a);
        active(cx, op, |i| {
            if *a.add(i) == 0 {
                flag_bad(cx, i);
            }
        });
    }
}
/// Every active point.
pub unsafe fn deopt(cx: &mut Cx, op: &Op) {
    unsafe {
        let m = cx.p::<u64>(op.m);
        for w in 0..cx.words() {
            *cx.bad.add(w) |= *m.add(w);
        }
    }
}
/// Skips `k[0]` operations when no lane is active.
pub unsafe fn skip_none(cx: &mut Cx, op: &Op) {
    unsafe {
        let m = cx.p::<u64>(op.m);
        let mut any = 0;
        for w in 0..cx.words() {
            any |= if w == cx.lanes / 64 { *m.add(w) & ((1 << (cx.lanes % 64)) - 1) } else { *m.add(w) };
        }
        if any == 0 {
            cx.skip = op.k[0] as usize;
        }
    }
}

// ---- bits ----

pub const BAND: u8 = 0;
pub const BOR: u8 = 1;
pub const BXOR: u8 = 2;
/// `a & !b`.
pub const BANDN: u8 = 3;
pub const BNOT: u8 = 4;
pub const BSEL: u8 = 5;

struct B3<const O: u8>;
impl<const O: u8> Body for B3<O> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b, c) = (cx.p::<u64>(op.d), cx.p::<u64>(op.a), cx.p::<u64>(op.b), cx.p::<u64>(op.c));
            for i in 0..cx.words() {
                let x = *a.add(i);
                *d.add(i) = match O {
                    BAND => x & *b.add(i),
                    BOR => x | *b.add(i),
                    BXOR => x ^ *b.add(i),
                    BANDN => x & !*b.add(i),
                    BNOT => !x,
                    _ => (x & *c.add(i)) | (*b.add(i) & !*c.add(i)),
                };
            }
        }
    }
}
pub fn b3(o: u8) -> Kern {
    by!(o, u8, [0 1 2 3 4 5], O => pick::<B3<O>>(Machine::Plain))
}

// ---- i32 ----

pub const IADD: u8 = 0;
pub const ISUB: u8 = 1;
pub const IMUL: u8 = 2;
pub const IAND: u8 = 3;
pub const IOR: u8 = 4;
pub const IXOR: u8 = 5;

#[inline(always)]
unsafe fn iap<S: Isa>(o: u8, a: S::I, b: S::I) -> S::I {
    unsafe {
        match o {
            IADD => S::iadd(a, b),
            ISUB => S::isub(a, b),
            IMUL => S::imul(a, b),
            IAND => S::iand(a, b),
            IOR => S::ior(a, b),
            _ => S::ixor(a, b),
        }
    }
}
#[inline(always)]
unsafe fn iop<S: Isa>(k: bool, p: *const i32, v: S::I, i: usize) -> S::I {
    if k { v } else { unsafe { S::ild(p.add(i)) } }
}

struct I2<const O: u8, const KB: bool, const CHK: bool>;
impl<const O: u8, const KB: bool, const CHK: bool> Body for I2<O, KB, CHK> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b, m) = (cx.p::<i32>(op.d), cx.p::<i32>(op.a), cx.p::<i32>(op.b), cx.p::<u8>(op.m));
            let bad = cx.bad.cast::<u8>();
            let k = S::iset(op.ki(0));
            for i in (0..cx.lanes).step_by(8) {
                let (x, y) = (S::ild(a.add(i)), iop::<S>(KB, b, k, i));
                let r = iap::<S>(O, x, y);
                S::ist(d.add(i), r);
                if CHK {
                    let v = match O {
                        IADD => S::ilt(S::iand(S::ixor(x, r), S::ixor(y, r)), S::iset(0)),
                        ISUB => S::ilt(S::iand(S::ixor(x, y), S::ixor(x, r)), S::iset(0)),
                        // Out of range products stay out of range when
                        // rounded, so they never equal the wrapped one.
                        _ => !S::feq(S::i2f(r), S::fmul(S::i2f(x), S::i2f(y))),
                    };
                    *bad.add(i / 8) |= v & *m.add(i / 8);
                }
            }
        }
    }
}
pub fn i2(m: Machine, o: u8, kb: bool, chk: bool) -> Kern {
    if chk {
        by!(o, u8, [0 1 2], O => flag!(kb, KB => pick::<I2<O, KB, true>>(m)))
    } else {
        by!(o, u8, [0 1 2 3 4 5], O => flag!(kb, KB => pick::<I2<O, KB, false>>(m)))
    }
}

struct IShl;
impl Body for IShl {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<i32>(op.d), cx.p::<i32>(op.a));
            for i in (0..cx.lanes).step_by(8) {
                S::ist(d.add(i), S::ishl(S::ild(a.add(i)), op.ki(0)));
            }
        }
    }
}
struct IShr;
impl Body for IShr {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<i32>(op.d), cx.p::<i32>(op.a));
            for i in (0..cx.lanes).step_by(8) {
                S::ist(d.add(i), S::ishr(S::ild(a.add(i)), op.ki(0)));
            }
        }
    }
}
struct IAbs;
impl Body for IAbs {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, m, bad) = (cx.p::<i32>(op.d), cx.p::<i32>(op.a), cx.p::<u8>(op.m), cx.bad.cast::<u8>());
            for i in (0..cx.lanes).step_by(8) {
                let r = S::iabs(S::ild(a.add(i)));
                S::ist(d.add(i), r);
                *bad.add(i / 8) |= S::ilt(r, S::iset(0)) & *m.add(i / 8);
            }
        }
    }
}
pub fn ishl(m: Machine) -> Kern {
    pick::<IShl>(m)
}
pub fn ishr(m: Machine) -> Kern {
    pick::<IShr>(m)
}
/// Also flags the points where the result does not fit.
pub fn iabs(m: Machine) -> Kern {
    pick::<IAbs>(m)
}

struct ICmp<const C: u8, const KB: bool>;
impl<const C: u8, const KB: bool> Body for ICmp<C, KB> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b) = (cx.p::<u8>(op.d), cx.p::<i32>(op.a), cx.p::<i32>(op.b));
            let k = S::iset(op.ki(0));
            for i in (0..cx.lanes).step_by(8) {
                let (x, y) = (S::ild(a.add(i)), iop::<S>(KB, b, k, i));
                *d.add(i / 8) = match C {
                    LT => S::ilt(x, y),
                    LE => !S::ilt(y, x),
                    GT => S::ilt(y, x),
                    GE => !S::ilt(x, y),
                    _ => S::ieq(x, y),
                };
            }
        }
    }
}
pub fn icmp(m: Machine, c: u8, kb: bool) -> Kern {
    by!(c, u8, [0 1 2 3 4], C => flag!(kb, KB => pick::<ICmp<C, KB>>(m)))
}

struct ISel<const KA: bool, const KB: bool>;
impl<const KA: bool, const KB: bool> Body for ISel<KA, KB> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b, m) = (cx.p::<i32>(op.d), cx.p::<i32>(op.a), cx.p::<i32>(op.b), cx.p::<u8>(op.c));
            let (k, l) = (S::iset(op.ki(0)), S::iset(op.ki(1)));
            for i in (0..cx.lanes).step_by(8) {
                S::ist(d.add(i), S::isel(*m.add(i / 8), iop::<S>(KA, a, k, i), iop::<S>(KB, b, l, i)));
            }
        }
    }
}
pub fn isel(m: Machine, ka: bool, kb: bool) -> Kern {
    flag!(ka, KA => flag!(kb, KB => pick::<ISel<KA, KB>>(m)))
}

struct I2F;
impl Body for I2F {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<f64>(op.d), cx.p::<i32>(op.a));
            for i in (0..cx.lanes).step_by(8) {
                S::fst(d.add(i), S::i2f(S::ild(a.add(i))));
            }
        }
    }
}
/// The destination must not be the operand.
pub fn i2f(m: Machine) -> Kern {
    pick::<I2F>(m)
}
struct F2I<const CHK: bool>;
impl<const CHK: bool> Body for F2I<CHK> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, m, bad) = (cx.p::<i32>(op.d), cx.p::<f64>(op.a), cx.p::<u8>(op.m), cx.bad.cast::<u8>());
            for i in (0..cx.lanes).step_by(8) {
                let r = S::f2i(S::fld(a.add(i)));
                S::ist(d.add(i), r);
                if CHK {
                    *bad.add(i / 8) |= S::ilt(r, S::iset(0)) & *m.add(i / 8);
                }
            }
        }
    }
}
/// With `chk`, flags the points with a negative result.
pub fn f2i(m: Machine, chk: bool) -> Kern {
    flag!(chk, C => pick::<F2I<C>>(m))
}

/// `|x| / d` for `|x| <= 2^31`: `(|x| * M) >> (31 + l)` with
/// `M = ceil(2^(31 + l) / d)`, `l = ceil(log2 d)`.
pub fn magic(d: u32) -> [u64; 2] {
    debug_assert!(d >= 2 && d <= 1 << 31);
    let l = 32 - (d - 1).leading_zeros();
    let m = (1u64 << (31 + l)).div_ceil(d as u64);
    [m | (l as u64 - 1) << 32, d as u64]
}

/// Quotient or remainder by a constant.
struct IDivK<const REM: bool, const POS: bool>;
impl<const REM: bool, const POS: bool> Body for IDivK<REM, POS> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<i32>(op.d), cx.p::<i32>(op.a));
            let (mg, sh, k) = (S::iset(op.k[0] as u32 as i32), (op.k[0] >> 32) as i32, S::iset(op.ki(1)));
            for i in (0..cx.lanes).step_by(8) {
                let x = S::ild(a.add(i));
                let ax = if POS { x } else { S::iabs(x) };
                let q = S::ishr(S::imulhu(ax, mg), sh);
                let r = if REM { S::isub(ax, S::imul(q, k)) } else { q };
                let s = S::isign(x);
                S::ist(d.add(i), if POS { r } else { S::isub(S::ixor(r, s), s) });
            }
        }
    }
}
/// `k` from [`magic`]; `pos` when no dividend is negative.
pub fn idivk(m: Machine, rem: bool, pos: bool) -> Kern {
    flag!(rem, R => flag!(pos, P => pick::<IDivK<R, P>>(m)))
}

pub unsafe fn idiv(cx: &mut Cx, op: &Op) {
    unsafe {
        let (d, a, b) = (cx.p::<i32>(op.d), cx.p::<i32>(op.a), cx.p::<i32>(op.b));
        active(cx, op, |i| match *b.add(i) {
            0 => flag_bad(cx, i),
            y => *d.add(i) = (*a.add(i)).wrapping_div(y),
        });
    }
}
pub unsafe fn irem(cx: &mut Cx, op: &Op) {
    unsafe {
        let (d, a, b) = (cx.p::<i32>(op.d), cx.p::<i32>(op.a), cx.p::<i32>(op.b));
        active(cx, op, |i| match *b.add(i) {
            0 => flag_bad(cx, i),
            y => *d.add(i) = (*a.add(i)).wrapping_rem(y),
        });
    }
}
pub unsafe fn ishift(cx: &mut Cx, op: &Op) {
    unsafe {
        let (d, a, b) = (cx.p::<i32>(op.d), cx.p::<i32>(op.a), cx.p::<i32>(op.b));
        active(cx, op, |i| *d.add(i) = crate::bitshift(*a.add(i), *b.add(i)));
    }
}

// ---- i16 ----

/// Low halves of integers.
struct I2H;
impl Body for I2H {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<i16>(op.d), cx.p::<i32>(op.a));
            for i in (0..cx.lanes).step_by(16) {
                S::hst(d.add(i), S::i2h(S::ild(a.add(i)), S::ild(a.add(i + 8))));
            }
        }
    }
}
pub fn i2h(m: Machine) -> Kern {
    pick::<I2H>(m)
}
struct H2I<const SIGNED: bool>;
impl<const SIGNED: bool> Body for H2I<SIGNED> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<i32>(op.d), cx.p::<i16>(op.a));
            for i in (0..cx.lanes).step_by(16) {
                let x = S::hld(a.add(i));
                let (l, h) = if SIGNED { S::h2is(x) } else { S::h2iu(x) };
                S::ist(d.add(i), l);
                S::ist(d.add(i + 8), h);
            }
        }
    }
}
/// The destination must not be the operand.
pub fn h2i(m: Machine, signed: bool) -> Kern {
    flag!(signed, G => pick::<H2I<G>>(m))
}

/// How a 16-bit kernel combines its third operand.
pub const X_NONE: u8 = 0;
pub const X_ADD: u8 = 1;
pub const X_SUB: u8 = 2;
/// `x - ...`.
pub const X_RSUB: u8 = 3;
pub const X_XOR: u8 = 4;
pub const X_AND: u8 = 5;
pub const X_OR: u8 = 6;

/// How it combines the first two.
pub const M_FST: u8 = 0;
pub const M_MUL: u8 = 1;
pub const M_MULK: u8 = 2;

#[inline(always)]
unsafe fn hx<S: Isa>(o: u8, t: S::H, x: *const i16, i: usize) -> S::H {
    unsafe {
        match o {
            X_NONE => t,
            X_ADD => S::hadd(t, S::hld(x.add(i))),
            X_SUB => S::hsub(t, S::hld(x.add(i))),
            X_RSUB => S::hsub(S::hld(x.add(i)), t),
            X_XOR => S::hxor(t, S::hld(x.add(i))),
            X_AND => S::hand(t, S::hld(x.add(i))),
            _ => S::hor(t, S::hld(x.add(i))),
        }
    }
}

/// `(((a * b) + k1) x c) & k2` modulo 2^16; `k0` is the factor of `M_MULK`.
struct HLow<const M: u8, const X: u8, const AND: bool>;
impl<const M: u8, const X: u8, const AND: bool> Body for HLow<M, X, AND> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b, c) = (cx.p::<i16>(op.d), cx.p::<i16>(op.a), cx.p::<i16>(op.b), cx.p::<i16>(op.c));
            let (k, add, and) = (S::hset(op.kh(0)), S::hset(op.kh(1)), S::hset(op.kh(2)));
            for i in (0..cx.lanes).step_by(16) {
                let x = S::hld(a.add(i));
                let t = match M {
                    M_FST => x,
                    M_MUL => S::hmul(x, S::hld(b.add(i))),
                    _ => S::hmul(x, k),
                };
                let t = hx::<S>(X, S::hadd(t, add), c, i);
                S::hst(d.add(i), if AND { S::hand(t, and) } else { t });
            }
        }
    }
}
pub fn hlow(m: Machine, mul: u8, x: u8, and: bool) -> Kern {
    by!(mul, u8, [0 1 2], M => by!(x, u8, [0 1 2 3 4 5 6], X => flag!(and, A => pick::<HLow<M, X, A>>(m))))
}

/// `reduce(mont(a, b) + k5 +- c)`: constants are `p`, `1/p`, `k`, `k/p`, the
/// reduction factor and the addend.
struct HMod<const M: u8, const X: u8, const RED: bool>;
impl<const M: u8, const X: u8, const RED: bool> Body for HMod<M, X, RED> {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a, b, c) = (cx.p::<i16>(op.d), cx.p::<i16>(op.a), cx.p::<i16>(op.b), cx.p::<i16>(op.c));
            let (p, pinv, k, kpinv) = (S::hset(op.kh(0)), S::hset(op.kh(1)), S::hset(op.kh(2)), S::hset(op.kh(3)));
            let (v, add) = (S::hset(op.kh(4)), S::hset(op.kh(5)));
            for i in (0..cx.lanes).step_by(16) {
                let x = S::hld(a.add(i));
                let t = match M {
                    M_FST => x,
                    M_MUL => S::hmont(x, S::hld(b.add(i)), pinv, p),
                    _ => S::hmontk(x, k, kpinv, p),
                };
                let t = hx::<S>(X, S::hadd(t, add), c, i);
                S::hst(d.add(i), if RED { S::hsub(t, S::hmul(S::hmulr(t, v), p)) } else { t });
            }
        }
    }
}
/// `x` is `X_NONE`, `X_ADD`, `X_SUB` or `X_RSUB`.
pub fn hmod(m: Machine, mul: u8, x: u8, red: bool) -> Kern {
    by!(mul, u8, [0 1 2], M => by!(x, u8, [0 1 2 3], X => flag!(red, R => pick::<HMod<M, X, R>>(m))))
}

/// Leaves the residue ring: `mont(a, k)`, then `p` added where negative.
/// Constants as in [`HMod`].
struct HOut;
impl Body for HOut {
    #[inline(always)]
    unsafe fn run<S: Isa>(cx: &mut Cx, op: &Op) {
        unsafe {
            let (d, a) = (cx.p::<i16>(op.d), cx.p::<i16>(op.a));
            let (p, k, kpinv) = (S::hset(op.kh(0)), S::hset(op.kh(2)), S::hset(op.kh(3)));
            for i in (0..cx.lanes).step_by(16) {
                let t = S::hmontk(S::hld(a.add(i)), k, kpinv, p);
                S::hst(d.add(i), S::hadd(t, S::hand(S::hsign(t), p)));
            }
        }
    }
}
pub fn hout(m: Machine) -> Kern {
    pick::<HOut>(m)
}


#[cfg(test)]
mod tests {
    use super::*;

    /// The estimates keep well within the distance that is relied upon, near
    /// the turning points and at both ends of the range too.
    #[test]
    fn trig_is_close() {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut worst = 0.0f64;
        for round in 0..4000 {
            let mut x: [f64; 16] = std::array::from_fn(|_| {
                let u = next();
                let scale = 2f64.powi((u >> 58) as i32 % 45);
                let v = (u << 6) as i64 as f64 / 2f64.powi(63) * scale;
                match round % 4 {
                    0 => v,
                    // Multiples of 90 degrees and their neighbours.
                    1 => (v / 90.0).round() * 90.0,
                    2 => f64::from_bits(((v / 90.0).round() * 90.0).to_bits() ^ 1),
                    _ => TRIG_MAX - v.abs() / 1e3,
                }
                .clamp(-TRIG_MAX, TRIG_MAX)
            });
            if round < 8 {
                x[..6].copy_from_slice(&[0.0, -0.0, TRIG_MAX, -TRIG_MAX, 5e-324, -1e-300]);
            }
            for m in Machine::all() {
                for cosine in [false, true] {
                    let mut y = [7.0f64; 16];
                    let ptr = [x.as_mut_ptr().cast::<u8>(), y.as_mut_ptr().cast()];
                    let mut cx = Cx { ptr: ptr.as_ptr(), lanes: 16, skip: 0, bad: std::ptr::null_mut() };
                    // Both rows hold the sixteen lanes; `trig` flags none.
                    unsafe { trig(m, cosine)(&mut cx, &Op { f: trig(m, cosine), k: [0; 2], d: 1, a: 0, b: 0, c: 0, m: 0 }) };
                    for (x, y) in x.iter().zip(y) {
                        let e = (y - if cosine { deg_cos(*x) } else { deg_sin(*x) }).abs();
                        assert!(e < 0.9 * TRIG_ERR, "{m:?} {cosine} {x:?}: {y:?}, off by {e:e}");
                        worst = worst.max(e);
                    }
                }
            }
        }
        println!("largest distance {worst:e}");
    }
}
