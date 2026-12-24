//! Shapes that need no sweep: axis-aligned rectangles and outlines of a few pixels.

use super::area::{acc_piece, greater, lesser};
use crate::cov::Cov;
use crate::geom::IRect;

/// Outlines with more vertices than this always go through the sweep.
pub(super) const MAX_POINTS: usize = 16;
/// Largest box, in pixels and per side, accumulated on the stack.
const MAX_PIXELS: usize = 64;
const MAX_SIDE: i32 = 16;
/// Room for [`MAX_PIXELS`] and the two spare cells of every row.
const CELLS: usize = MAX_PIXELS + 2 * MAX_SIDE as usize;
/// Compact stack buffer for tiny shapes (up to 3x2, 2x3, or 2x2 boxes = 128 B instead of 768 B).
const TINY_CELLS: usize = 16;

/// Reciprocals `1 / n` for `n <= MAX_POINTS` (avoids floating-point division in [`star`]).
const INV_N: [f64; MAX_POINTS + 1] = [
    0.0,
    1.0,
    1.0 / 2.0,
    1.0 / 3.0,
    1.0 / 4.0,
    1.0 / 5.0,
    1.0 / 6.0,
    1.0 / 7.0,
    1.0 / 8.0,
    1.0 / 9.0,
    1.0 / 10.0,
    1.0 / 11.0,
    1.0 / 12.0,
    1.0 / 13.0,
    1.0 / 14.0,
    1.0 / 15.0,
    1.0 / 16.0,
];

/// Whether a closed polygon is an axis-aligned rectangle.
#[inline(always)]
pub(super) fn is_rect(p: &[[f64; 2]]) -> bool {
    let &[a, b, c, d] = p else { return false };
    (a[0] == b[0] && b[1] == c[1] && c[0] == d[0] && d[1] == a[1]) || (a[1] == b[1] && b[0] == c[0] && c[1] == d[1] && d[0] == a[0])
}

/// Whether the polygon winds exactly once around `(cx, cy)` (the mean of its vertices, given as
/// sum `(sx, sy)`), seen from which every vertex comes in angular order: such an outline does not
/// cross itself, so its signed area is its coverage. Returns `(sign, abs_area)`.
#[inline]
pub(super) fn star(p: &[[f64; 2]], sx: f64, sy: f64) -> Option<(f64, f64)> {
    let n = p.len();
    let k = if n <= MAX_POINTS { INV_N[n] } else { 1.0 / n as f64 };
    let (cx, cy) = (sx * k, sy * k);
    let (mut left, mut right, mut turns) = (false, false, 0u32);
    let mut area2 = 0.0;
    let mut a = [p[n - 1][0] - cx, p[n - 1][1] - cy];
    for q in p {
        let b = [q[0] - cx, q[1] - cy];
        let cross = a[0] * b[1] - a[1] * b[0];
        area2 += cross;
        left |= cross < 0.0;
        right |= cross > 0.0;
        if cross == 0.0 && a != b {
            return None;
        }
        turns += ((a[1] < 0.0) != (b[1] < 0.0)) as u32;
        a = b;
    }
    if left == right || turns != 2 {
        return None;
    }
    Some((if left { 1.0 } else { -1.0 }, 0.5 * area2.abs()))
}

#[inline]
pub(super) fn fits(b: IRect) -> bool {
    let (w, h) = (b.x1 - b.x0, b.y1 - b.y0);
    w <= MAX_SIDE && h <= MAX_SIDE && w * h <= MAX_PIXELS as i32
}

/// Accumulates an outline accepted by [`star`] into `acc` (length >= `h * (w + 2)`).
#[inline]
fn accumulate(p: &[[f64; 2]], b: IRect, sign: f64, acc: &mut [f64]) {
    let (x0, y0) = (b.x0 as f64, b.y0 as f64);
    let last = p[p.len() - 1];
    let mut u = [last[0] - x0, last[1] - y0];
    if b.height() == 1 {
        // Every edge stays inside row 0: no row splitting and no slope divisions.
        for q in p {
            let v = [q[0] - x0, q[1] - y0];
            let dy = (v[1] - u[1]) * sign;
            if dy != 0.0 {
                acc_piece(acc, u[0], v[0], dy);
            }
            u = v;
        }
        return;
    }
    let stride = b.width() as usize + 2;
    for q in p {
        let v = [q[0] - x0, q[1] - y0];
        let (top, bot, s) = if u[1] < v[1] { (u, v, sign) } else { (v, u, -sign) };
        u = v;
        if top[1] == bot[1] {
            continue;
        }
        let mut row = top[1] as usize;
        let (mut x, mut y) = (top[0], top[1]);
        if bot[1] > (row + 1) as f64 {
            let slope = (bot[0] - top[0]) / (bot[1] - top[1]);
            while bot[1] > (row + 1) as f64 {
                let ny = (row + 1) as f64;
                let nx = top[0] + (ny - top[1]) * slope;
                acc_piece(&mut acc[row * stride..(row + 1) * stride], x, nx, (ny - y) * s);
                (x, y) = (nx, ny);
                row += 1;
            }
        }
        acc_piece(&mut acc[row * stride..(row + 1) * stride], x, bot[0], (bot[1] - y) * s);
    }
}

#[inline]
fn emit_acc_cov(acc: &[f64], b: IRect) -> Cov {
    let w = b.width() as usize;
    let h = b.height() as usize;
    let mut out = Cov::with_capacity(b.y0, h, 2 * h, w * h);
    for row in acc[..h * (w + 2)].chunks_exact(w + 2) {
        let mut c = 0.0;
        for (col, &d) in row[..w].iter().enumerate() {
            c += d;
            out.push_value(b.x0 + col as i32, c.clamp(0.0, 1.0) as f32);
        }
        out.end_row();
    }
    out
}

/// Coverage mask of a single pixel `(x, y)` with value `v`.
#[inline]
pub(super) fn pixel_cov(x: i32, y: i32, v: f32) -> Cov {
    let mut out = Cov::new(y);
    out.push_value(x, v);
    out.end_row();
    out
}

/// Exact branchless pixel-coverage computation for a star polygon inside a 2x2 box (`[0,2]x[0,2]`).
#[inline]
fn star_2x2(p: &[[f64; 2]], b: IRect, sign: f64, area: f64) -> [f32; 4] {
    let (x0, y0) = (b.x0 as f64, b.y0 as f64);
    let last = p[p.len() - 1];
    let (mut ux, mut uy) = (last[0] - x0, last[1] - y0);
    let (mut tot0, mut c0_tot, mut c00) = (0.0, 0.0, 0.0);
    for q in p {
        let (vx, vy) = (q[0] - x0, q[1] - y0);
        // Crossing points with y=1 and x=1; clamping turns ±inf/NaN (horizontal/vertical edges,
        // where the crossing point is multiplied by 0) into finite numbers with zero branches.
        let xm = greater(lesser(ux + (1.0 - uy) * (vx - ux) / (vy - uy), 2.0), 0.0);
        let ym = greater(lesser(uy + (1.0 - ux) * (vy - uy) / (vx - ux), 2.0), 0.0);

        let dy0 = lesser(vy, 1.0) - lesser(uy, 1.0);
        let xa0 = if uy > 1.0 { xm } else { ux };
        let xb0 = if vy > 1.0 { xm } else { vx };
        tot0 -= 0.5 * dy0 * (xa0 + xb0);

        // Clip edge to x <= 1.0 for column 0.
        let px = lesser(ux, 1.0);
        let py = if ux > 1.0 { ym } else { uy };
        let qx = lesser(vx, 1.0);
        let qy = if vx > 1.0 { ym } else { vy };
        c0_tot += (qy - py) * (1.0 - 0.5 * (px + qx));

        let xm0 = lesser(xm, 1.0);
        let pdy0 = lesser(qy, 1.0) - lesser(py, 1.0);
        let px0 = if py > 1.0 { xm0 } else { px };
        let qx0 = if qy > 1.0 { xm0 } else { qx };
        c00 += pdy0 * (1.0 - 0.5 * (px0 + qx0));

        ux = vx;
        uy = vy;
    }
    let clamp01 = |v: f64| greater(lesser(v, 1.0), 0.0) as f32;
    let v00 = c00 * sign;
    let v01 = (tot0 - c00) * sign;
    let v10 = (c0_tot - c00) * sign;
    let v11 = area - (tot0 + c0_tot - c00) * sign;
    [clamp01(v00), clamp01(v01), clamp01(v10), clamp01(v11)]
}

/// Exact branchless pixel-coverage computation for a star polygon inside a 2x1 box (`[0,2]x[0,1]`).
#[inline]
fn star_2x1(p: &[[f64; 2]], b: IRect, sign: f64, area: f64) -> [f32; 2] {
    let (x0, y0) = (b.x0 as f64, b.y0 as f64);
    let last = p[p.len() - 1];
    let (mut ux, mut uy) = (last[0] - x0, last[1] - y0);
    let mut c0 = 0.0;
    for q in p {
        let (vx, vy) = (q[0] - x0, q[1] - y0);
        let ym = greater(lesser(uy + (1.0 - ux) * (vy - uy) / (vx - ux), 1.0), 0.0);
        let px = lesser(ux, 1.0);
        let py = if ux > 1.0 { ym } else { uy };
        let qx = lesser(vx, 1.0);
        let qy = if vx > 1.0 { ym } else { vy };
        c0 += (qy - py) * (1.0 - 0.5 * (px + qx));
        ux = vx;
        uy = vy;
    }
    let clamp01 = |v: f64| greater(lesser(v, 1.0), 0.0) as f32;
    let v0 = c0 * sign;
    [clamp01(v0), clamp01(area - v0)]
}

/// Exact branchless pixel-coverage computation for a star polygon inside a 1x2 box (`[0,1]x[0,2]`).
#[inline]
fn star_1x2(p: &[[f64; 2]], b: IRect, sign: f64, area: f64) -> [f32; 2] {
    let (x0, y0) = (b.x0 as f64, b.y0 as f64);
    let last = p[p.len() - 1];
    let (mut ux, mut uy) = (last[0] - x0, last[1] - y0);
    let mut tot0 = 0.0;
    for q in p {
        let (vx, vy) = (q[0] - x0, q[1] - y0);
        let xm = greater(lesser(ux + (1.0 - uy) * (vx - ux) / (vy - uy), 1.0), 0.0);
        let dy0 = lesser(vy, 1.0) - lesser(uy, 1.0);
        let xa0 = if uy > 1.0 { xm } else { ux };
        let xb0 = if vy > 1.0 { xm } else { vx };
        tot0 -= 0.5 * dy0 * (xa0 + xb0);
        ux = vx;
        uy = vy;
    }
    let clamp01 = |v: f64| greater(lesser(v, 1.0), 0.0) as f32;
    let v0 = tot0 * sign;
    [clamp01(v0), clamp01(area - v0)]
}

/// Rasterises an outline accepted by [`star`] whose pixel box is `b` directly into a [`Cov`].
#[inline]
pub(super) fn star_cov(p: &[[f64; 2]], b: IRect, sign: f64, area: f64) -> Cov {
    debug_assert!(fits(b));
    let (w, h) = (b.width(), b.height());
    match (w, h) {
        (2, 2) => {
            let v = star_2x2(p, b, sign, area);
            let mut out = Cov::new(b.y0);
            out.push_value(b.x0, v[0]);
            out.push_value(b.x0 + 1, v[1]);
            out.end_row();
            out.push_value(b.x0, v[2]);
            out.push_value(b.x0 + 1, v[3]);
            out.end_row();
            out
        }
        (2, 1) => {
            let v = star_2x1(p, b, sign, area);
            let mut out = Cov::new(b.y0);
            out.push_value(b.x0, v[0]);
            out.push_value(b.x0 + 1, v[1]);
            out.end_row();
            out
        }
        (1, 2) => {
            let v = star_1x2(p, b, sign, area);
            let mut out = Cov::new(b.y0);
            out.push_value(b.x0, v[0]);
            out.end_row();
            out.push_value(b.x0, v[1]);
            out.end_row();
            out
        }
        _ => {
            let used = h as usize * (w as usize + 2);
            if used <= TINY_CELLS {
                let mut acc = [0.0; TINY_CELLS];
                accumulate(p, b, sign, &mut acc[..used]);
                emit_acc_cov(&acc[..used], b)
            } else {
                let mut acc = [0.0; CELLS];
                accumulate(p, b, sign, &mut acc[..used]);
                emit_acc_cov(&acc[..used], b)
            }
        }
    }
}

/// Computes per-pixel coverage values of an outline accepted by [`star`] into `out`.
#[inline]
pub(super) fn star_values(p: &[[f64; 2]], b: IRect, sign: f64, area: f64, out: &mut [f32]) {
    debug_assert!(fits(b));
    let (w, h) = (b.width(), b.height());
    match (w, h) {
        (2, 2) => out[..4].copy_from_slice(&star_2x2(p, b, sign, area)),
        (2, 1) => out[..2].copy_from_slice(&star_2x1(p, b, sign, area)),
        (1, 2) => out[..2].copy_from_slice(&star_1x2(p, b, sign, area)),
        _ => {
            let (w, h) = (w as usize, h as usize);
            let used = h * (w + 2);
            let mut write = |acc: &[f64]| {
                let mut i = 0;
                for row in acc.chunks_exact(w + 2) {
                    let mut c = 0.0;
                    for &d in &row[..w] {
                        c += d;
                        out[i] = c.clamp(0.0, 1.0) as f32;
                        i += 1;
                    }
                }
            };
            if used <= TINY_CELLS {
                let mut acc = [0.0; TINY_CELLS];
                accumulate(p, b, sign, &mut acc[..used]);
                write(&acc[..used]);
            } else {
                let mut acc = [0.0; CELLS];
                accumulate(p, b, sign, &mut acc[..used]);
                write(&acc[..used]);
            }
        }
    }
}

/// Rows of `w` values each as a mask with its first pixel at `x0`, `y0`.
#[inline]
pub(super) fn cells_cov(vals: &[f32], w: usize, x0: i32, y0: i32) -> Cov {
    let h = vals.len() / w;
    let mut out = Cov::with_capacity(y0, h, 2 * h, vals.len());
    for row in vals.chunks_exact(w) {
        out.push_values(x0, row);
        out.end_row();
    }
    out
}

/// Rows `y0..y1` of the rectangle `r`, clipped to the pixels of `b`.
#[inline]
pub(super) fn rect_cov(r: &[f64; 4], b: IRect, y0: i32, y1: i32) -> Cov {
    let h = (y1 - y0).max(0) as usize;
    let (rx0, rx1) = (r[0].max(b.x0 as f64), r[2].min(b.x1 as f64));
    // Partial columns at both ends (the same one when the rectangle is that thin).
    let lo = rx0 as i32 - (rx0 < rx0 as i32 as f64) as i32;
    let hi = rx1 as i32 - (rx1 < rx1 as i32 as f64) as i32;
    let (first, last) = if lo == hi { (rx1 - rx0, 0.0) } else { ((lo + 1) as f64 - rx0, rx1 - hi as f64) };
    let runs_cap = if h <= 5 {
        0
    } else {
        let per = (first > 0.0) as usize + (hi > lo + 1) as usize + (last > 0.0) as usize;
        h * per
    };
    let mut out = Cov::with_capacity(y0, h, runs_cap, 0);
    let mut y = y0;
    while y < y1 {
        let dy = (r[3].min((y + 1) as f64) - r[1].max(y as f64)).clamp(0.0, 1.0);
        if lo < b.x1 {
            out.push_value(lo, (first * dy) as f32);
            out.push_const(lo + 1, hi, dy as f32);
            if last > 0.0 {
                out.push_value(hi, (last * dy) as f32);
            }
        }
        out.end_row();
        y += 1;
        if dy == 1.0 {
            // All the rows down to the one with the bottom edge are the same.
            let lim = r[3].min(y1 as f64);
            let fl = lim as i32 - (lim < lim as i32 as f64) as i32;
            let same = (fl - y).max(0);
            out.repeat_row(same);
            y += same;
        }
    }
    out
}
