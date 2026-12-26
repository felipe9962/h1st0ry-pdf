//! Arithmetic of the sweep: positions on segments and the exact area to the right of them.

#[inline]
pub(super) fn x_at(p0: [f64; 2], p1: [f64; 2], y: f64) -> f64 {
    let dy = p1[1] - p0[1];
    if dy <= 0.0 {
        return p0[0];
    }
    p0[0] + (y - p0[1]) * (p1[0] - p0[0]) / dy
}

/// Smaller and larger of two numbers that are not NaN.
#[inline(always)]
pub(super) fn lesser(a: f64, b: f64) -> f64 {
    if a < b { a } else { b }
}

#[inline(always)]
pub(super) fn greater(a: f64, b: f64) -> f64 {
    if a > b { a } else { b }
}

/// The pixel of a coordinate in `0.0..=width`.
#[inline(always)]
pub(super) fn cell(x: f64) -> usize {
    debug_assert!(x > -1.0 && x < 4.0e9);
    // SAFETY: callers pass finite coordinates inside the box of a shape, whose width is an i32.
    unsafe { x.to_int_unchecked::<i64>() as usize }
}

/// Marks cells `a..=b`.
#[inline]
pub(super) fn mark(touched: &mut [u64], a: usize, b: usize) {
    if b - a < 8 {
        for i in a..=b {
            touched[i >> 6] |= 1u64 << (i & 63);
        }
        return;
    }
    let (wa, wb) = (a >> 6, b >> 6);
    let ma = !0u64 << (a & 63);
    let mb = !0u64 >> (63 - (b & 63));
    if wa == wb {
        touched[wa] |= ma & mb;
    } else {
        touched[wa] |= ma;
        touched[wa + 1..wb].fill(!0);
        touched[wb] |= mb;
    }
}

/// Accumulates the area to the right of a segment spanning `xa..xb` whose signed height is `d`.
/// Both ends lie between 0 and the width of the row, for which `acc` has two spare cells.
#[inline(always)]
pub(super) fn acc_piece(acc: &mut [f64], xa: f64, xb: f64, d: f64) {
    let (c0, c1) = (lesser(xa, xb), greater(xa, xb));
    let (i0, i1) = (cell(c0), cell(c1));
    if i0 == i1 {
        let r = d * (0.5 * (c0 + c1) - i0 as f64);
        acc[i0] += d - r;
        acc[i0 + 1] += r;
    } else {
        spread(acc, c0, c1, i0, i1, d);
    }
}

/// [`acc_piece`] for a segment that crosses pixel columns.
#[inline]
fn spread(acc: &mut [f64], c0: f64, c1: f64, i0: usize, i1: usize, d: f64) {
    spread_by(acc, c0, c1, i0, i1, d / (c1 - c0));
}

/// [`acc_piece`] for a segment that crosses pixel columns, from `c0` in cell `i0` to `c1` in cell
/// `i1`, by its signed height for every pixel it goes across.
#[inline]
pub(super) fn spread_by(acc: &mut [f64], c0: f64, c1: f64, i0: usize, i1: usize, dydx: f64) {
    let acc = &mut acc[i0..i1 + 2];
    let n = i1 - i0;
    let a = (i0 + 1) as f64 - c0;
    let h0 = a * dydx;
    acc[0] += h0 * a * 0.5;
    acc[1] += h0 * (1.0 - a * 0.5);
    if n > 1 {
        let half = dydx * 0.5;
        acc[1] += half;
        for v in &mut acc[2..n] {
            *v += dydx;
        }
        acc[n] += half;
    }
    let b = c1 - i1 as f64;
    let h1 = b * dydx;
    acc[n] += h1 * (1.0 - b * 0.5);
    acc[n + 1] += h1 * b * 0.5;
}

/// Like [`acc_piece`] for any coordinates: what lies left of 0 counts in the first pixel, what lies
/// right of `w` nowhere. Returns the first and last cells changed.
#[inline]
pub(super) fn acc_line(acc: &mut [f64], w: f64, xa: f64, xb: f64, sdy: f64) -> Option<(usize, usize)> {
    let (x0, x1) = (lesser(xa, xb), greater(xa, xb));
    if x1 <= 0.0 {
        acc[0] += sdy;
        return Some((0, 0));
    }
    if x0 >= w {
        return None;
    }
    let (mut c0, mut c1, mut d) = (x0, x1, sdy);
    if x0 < 0.0 {
        let t = -x0 / (x1 - x0);
        acc[0] += sdy * t;
        d -= sdy * t;
        c0 = 0.0;
    }
    if x1 > w {
        let t = (x1 - w) / (x1 - x0);
        d -= sdy * t;
        c1 = w;
    }
    acc_piece(acc, c0, c1, d);
    Some((cell(c0), cell(c1) + 1))
}
