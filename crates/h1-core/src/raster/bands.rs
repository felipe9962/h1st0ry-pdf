//! The general route: a row whose chains may do anything is cut into horizontal bands, and in each
//! of them the chains are sorted by x and swept. Extreme-density regions use a tiled subpixel
//! winding buffer paired with an exact signed-area control variate.

use super::area::{acc_line, cell, greater, lesser, mark, x_at};
use super::sweep::{Ctx, REACH, Scratch};
use crate::cov::EPS;

/// A row of more than [`FEW_STRIPS`] chains that start or end at more heights than this is sampled
/// on uniform bands instead of being cut at each of them.
pub(super) const MAX_HEIGHTS: usize = 32;
/// A row of no more chains than this is cut at every height.
pub(super) const FEW_STRIPS: usize = 64;

/// Bands of a sampled row of so many chains: the work of a row stays within bounds.
fn dense_bands(strips: usize) -> u32 {
    match strips {
        0..=512 => 32,
        513..=2048 => 16,
        _ => 8,
    }
}
/// Max row width for the dense subpixel winding buffer.
pub(super) const SSAA_MAX_W: usize = 4096;
/// Active-chain threshold above which a crossing region switches from exact-x sorting (`O(N log N)`)
/// to the tiled subpixel winding buffer with exact signed-area control variate.
pub(super) const SSAA_MIN_CHAINS: usize = 5120;
/// A group that has gathered more chains than this that start or end inside the row takes the rest
/// of the row.
const INNER_MOST: u32 = 64;
/// Total chain count above which dense shapes switch directly to the tiled subpixel winding buffer.
pub(super) const SSAA_HUGE_SHAPE: usize = 65536;
/// Rows processed per dense chunk (keeps fixed-point active edges and tile buffers in L2 cache).
pub(super) const SSAA_CHUNK_ROWS: usize = 16;
/// Sample lines to a pixel row in [`ssaa_chunk`], from the fewest to the most: even counts, and
/// none a multiple of five (see [`phases`]).
pub(super) const LINES: [usize; 6] = [14, 16, 24, 32, 48, 64];
const MOST_LINES: usize = 64;
/// Chains through a pixel that one sample line is for.
const CHAINS_A_LINE: f64 = 5.0;
/// Steps along chains, to a pixel row, past which lines are spared.
const LINE_STEPS: f64 = (1u64 << 25) as f64;

/// Sample lines to a pixel row for rows `width` wide whose pixels have each `crowd` chains running
/// through them. What a row covers is exact along a line and guessed between two, and between two
/// it turns wherever chains start, end or cross: the more chains, the more turns, and the more
/// lines it takes to follow them. The work grows with the lines, so the most crowded rows of all
/// get fewer again.
pub(super) fn lines_for(crowd: f64, width: usize) -> usize {
    let want = crowd / CHAINS_A_LINE;
    let most = LINE_STEPS / (crowd * width as f64).max(1.0);
    let mut k = LINES.iter().position(|&n| n as f64 >= want).unwrap_or(LINES.len() - 1);
    while k > 0 && LINES[k] as f64 > most {
        k -= 1;
    }
    LINES[k]
}

/// A chain that takes part in the current row.
#[derive(Clone, Copy)]
pub(super) struct Strip {
    /// Where the chain starts and ends if it does so inside the row; beyond the row otherwise.
    pub top: f64,
    pub bot: f64,
    /// Its points in [`Scratch::verts`], from the last one at or above the row to the first one at
    /// or below it.
    pub v0: u32,
    pub v1: u32,
    /// Position of the chain times two, plus one for a chain that runs upwards.
    pub id: u32,
}

/// The heights inside a row at which chains start or end, in order, while they are few.
pub(super) struct Heights {
    n: usize,
    most: usize,
    y: [f64; 2 * FEW_STRIPS],
}

impl Heights {
    /// For a row of so many chains.
    pub(super) fn new(strips: usize) -> Heights {
        let most = if strips <= FEW_STRIPS { 2 * FEW_STRIPS } else { MAX_HEIGHTS };
        Heights { n: 0, most, y: [0.0; 2 * FEW_STRIPS] }
    }

    /// Starts again, for so many chains.
    fn restart(&mut self, strips: usize) {
        self.n = 0;
        self.most = if strips <= FEW_STRIPS { 2 * FEW_STRIPS } else { MAX_HEIGHTS };
    }

    /// Takes a chain end, if it lies inside the row `y..yn`. False once there are too many.
    #[inline]
    pub(super) fn add(&mut self, e: f64, y: f64, yn: f64) -> bool {
        if !(e > y && e < yn) {
            return true;
        }
        let i = self.y[..self.n].partition_point(|&v| v < e);
        if i < self.n && self.y[i] == e {
            return true;
        }
        if self.n == self.most {
            return false;
        }
        self.y.copy_within(i..self.n, i + 1);
        self.y[i] = e;
        self.n += 1;
        true
    }
}

/// A partial-chunk straight edge in fixed point for [`ssaa_chunk`].
#[derive(Clone, Copy, Default)]
struct SsaaShort {
    xq: u32,
    dxq: i32,
    /// Exclusive end sub-row inside the chunk (`1..=MOST_LINES * SSAA_CHUNK_ROWS`).
    end_sub: u16,
    dir: i8,
}

/// Reusable buffers for [`ssaa_chunk`].
#[derive(Default)]
pub(super) struct DenseScratch {
    tile_dn: Vec<Vec<(u32, i32)>>,
    tile_up: Vec<Vec<(u32, i32)>>,
    tile_short: Vec<Vec<(u16, SsaaShort)>>,
    tile_hits: Vec<Vec<(u16, u32, i8)>>,
    enter: Vec<SsaaShort>,
    counts: Vec<u32>,
    active: Vec<SsaaShort>,
    hit_counts: Vec<u32>,
    hit_sorted: Vec<(u32, i8)>,
    overflow: Vec<(u32, i32)>,
    overflow1: Vec<(u32, i32)>,
    /// Chunk-spanning edges for fast row-by-row exact signed-area accumulation.
    /// Split by horizontal span per row (`v`: < 1, `m`: 1..2, `h`: >= 2) to eliminate
    /// inner-loop divisions and branch mispredictions.
    area_dn_v: Vec<(f64, f64, f64)>,
    area_up_v: Vec<(f64, f64, f64)>,
    area_m: Vec<(f64, f64, f64)>,
    area_h: Vec<(f64, f64, f64)>,
    short_area: Vec<Vec<(f64, f64, f64, f64)>>,
    buf8: Vec<i8>,
    buf32: Vec<i32>,
    acc1: Vec<f64>,
    acc2: Vec<f64>,
    area: Vec<f64>,
    cov: Vec<f32>,
}

/// Where the part of a chain between the heights `ya` and `yb` lies from left to right. `v` holds
/// its points from the last one at or above `ya` on.
#[inline]
fn extent(v: &[[f64; 2]], ya: f64, yb: f64) -> [f64; 2] {
    let x = if v[0][1] < ya { x_at(v[0], v[1], ya) } else { v[0][0] };
    let (mut lo, mut hi) = (x, x);
    for w in v.windows(2) {
        let (p, q) = (w[0], w[1]);
        let x = if q[1] > yb { x_at(p, q, yb) } else { q[0] };
        lo = lesser(lo, x);
        hi = greater(hi, x);
        if q[1] >= yb {
            break;
        }
    }
    [lo, hi]
}

/// Counts that the winding number changes by `d` from the height `h` on. Changes that undo each
/// other leave nothing behind.
#[inline]
fn step(steps: &mut Vec<(f64, i32)>, h: f64, d: i32) {
    match steps.iter().position(|s| s.0 == h) {
        Some(i) => {
            steps[i].1 += d;
            if steps[i].1 == 0 {
                steps.swap_remove(i);
            }
        }
        None => steps.push((h, d)),
    }
}

/// Paints the row from [`Scratch::strips`], which holds the chains in their original order.
///
/// The chains are taken in groups, from left to right by where each starts: one ends where
/// everything so far lies to the left of all the rest and, at every height of the row, leaves the
/// winding number as it found it. What such a group covers is then its own business, and so is
/// how it has to be cut. A group is cut at the
/// heights where one of its chains starts or ends, and where chains cross inside one of those
/// bands they are swept again in each half of it, a few times; groups of many chains with ends
/// at very many heights are sampled on uniform bands. A caller that asks for bands gets them, for
/// the whole row.
pub(super) fn bands(cx: &Ctx, ws: &mut Scratch, y: f64) {
    let yn = y + 1.0;
    let n = ws.strips.len();
    let mut heights = Heights::new(n);
    if cx.bands != 0 {
        std::mem::swap(&mut ws.strips, &mut ws.part);
        uniform(cx, ws, y, 0, n, cx.bands);
        std::mem::swap(&mut ws.strips, &mut ws.part);
    } else {
        let (cx0, wf) = (cx.clip.x0 as f64, cx.clip.width() as f64);
        let Scratch { strips, verts, part, isles, spans, lows, group_of, bounds, steps, keys_tmp, .. } = ws;
        // From left to right, by where each starts.
        isles.clear();
        spans.clear();
        for (i, s) in strips.iter().enumerate() {
            let span = extent(&verts[s.v0 as usize..s.v1 as usize], y, yn);
            let k = (((span[0] - cx0).clamp(-1.0, wf + 1.0) + 1.0) * cx.scale) as u64;
            isles.push(k << 32 | i as u64);
            spans.push(span);
        }
        sort_keys(isles, keys_tmp);
        lows.clear();
        lows.resize(n, 0.0);
        let mut low = f64::INFINITY;
        for (k, l) in isles.iter().zip(lows.iter_mut()).rev() {
            low = lesser(low, spans[*k as u32 as usize][0]);
            *l = low;
        }
        group_of.clear();
        group_of.resize(n, 0);
        bounds.clear();
        steps.clear();
        // Of the group being gathered: its chains, how many of them start or end inside the row
        // and what those that come from above it add to the winding number. And how far right
        // everything so far reaches, and where the chain before this one starts.
        let (mut size, mut inner, mut above) = (0u32, 0u32, 0i32);
        let mut reach = f64::NEG_INFINITY;
        let mut last = u64::MAX;
        for (&k, &low) in isles.iter().zip(lows.iter()) {
            let i = k as u32 as usize;
            // Chains that start at the same place stay together: the order they came in must not
            // show.
            let fresh = k >> 32 != last;
            last = k >> 32;
            if fresh && size > 0 && reach <= low && above == 0 && steps.is_empty() && inner <= INNER_MOST {
                bounds.push(size);
                size = 0;
                inner = 0;
            }
            let s = &strips[i];
            group_of[i] = bounds.len() as u32;
            size += 1;
            reach = greater(reach, spans[i][1]);
            if inner <= INNER_MOST {
                let d = 1 - 2 * (s.id & 1) as i32;
                if s.top > y {
                    step(steps, s.top, d);
                } else {
                    above += d;
                }
                if s.bot < yn {
                    step(steps, s.bot, -d);
                }
                inner += (s.top > y || s.bot < yn) as u32;
            }
        }
        bounds.push(size);
        if bounds.len() == 1 {
            std::mem::swap(&mut ws.strips, &mut ws.part);
            group(cx, ws, &mut heights, y, 0, n);
            std::mem::swap(&mut ws.strips, &mut ws.part);
        } else {
            // Every group together, its chains in the order they came in.
            let mut at = 0;
            for b in bounds.iter_mut() {
                at += std::mem::replace(b, at);
            }
            part.clear();
            part.resize(n, strips[0]);
            for (s, &g) in strips.iter().zip(group_of.iter()) {
                let to = &mut bounds[g as usize];
                part[*to as usize] = *s;
                *to += 1;
            }
            let mut a = 0;
            for g in 0..ws.bounds.len() {
                let b = ws.bounds[g] as usize;
                group(cx, ws, &mut heights, y, a, b);
                a = b;
            }
        }
    }
    // Turn the accumulated row into runs.
    let w = cx.clip.width() as usize;
    let x0 = cx.clip.x0;
    let mut c = 0.0f64;
    let mut x = 0usize;
    for (wi, bits) in ws.touched.iter_mut().enumerate() {
        let mut bits = std::mem::take(bits);
        while bits != 0 {
            let i = wi * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if i > x && x < w {
                ws.out.push_const(x0 + x as i32, x0 + i.min(w) as i32, c.clamp(0.0, 1.0) as f32);
            }
            c += std::mem::take(&mut ws.acc[i]);
            if i < w {
                ws.out.push_value(x0 + i as i32, c.clamp(0.0, 1.0) as f32);
            }
            x = i + 1;
        }
    }
    if x < w {
        ws.out.push_const(x0 + x as i32, x0 + w as i32, c.clamp(0.0, 1.0) as f32);
    }
}

/// Accumulates the exact signed area to the right of a segment spanning `xa..xb` (clip-relative)
/// with signed height `sdy` in O(1) time via first and second difference arrays `acc1` and `acc2`.
/// When `inv_dx` is non-zero it equals `1.0 / (xb - xa).abs()` (avoids division for multi-row edges).
#[inline(always)]
fn acc_line_o1(acc1: &mut [f64], acc2: &mut [f64], w: f64, xa: f64, xb: f64, sdy: f64, inv_dx: f64) {
    let (x0, x1) = (lesser(xa, xb), greater(xa, xb));
    if x1 <= 0.0 {
        acc1[0] += sdy;
        return;
    }
    if x0 >= w {
        return;
    }
    let (mut c0, mut c1, mut d) = (x0, x1, sdy);
    let mut clipped = false;
    if x0 < 0.0 {
        let t = -x0 / (x1 - x0);
        acc1[0] += sdy * t;
        d -= sdy * t;
        c0 = 0.0;
        clipped = true;
    }
    if x1 > w {
        let t = (x1 - w) / (x1 - x0);
        d -= sdy * t;
        c1 = w;
        clipped = true;
    }
    let (i0, i1) = (cell(c0), cell(c1));
    if i0 == i1 {
        let r = d * (0.5 * (c0 + c1) - i0 as f64);
        acc1[i0] += d - r;
        acc1[i0 + 1] += r;
    } else {
        let n = i1 - i0;
        let dydx = if !clipped && inv_dx != 0.0 { d * inv_dx } else { d / (c1 - c0) };
        let a = (i0 + 1) as f64 - c0;
        let h0 = a * dydx;
        acc1[i0] += h0 * a * 0.5;
        acc1[i0 + 1] += h0 * (1.0 - a * 0.5);
        if n > 1 {
            let half = dydx * 0.5;
            acc1[i0 + 1] += half;
            acc2[i0 + 2] += dydx;
            acc2[i1] -= dydx;
            acc1[i1] += half;
        }
        let b = c1 - i1 as f64;
        let h1 = b * dydx;
        acc1[i1] += h1 * (1.0 - b * 0.5);
        acc1[i1 + 1] += h1 * b * 0.5;
    }
}

/// Combines sampled NonZero statistics (`u_sum`, `w_sum`, `w2_sum` scaled by `FULL`) with the
/// exact pixel winding integral `area` via the minimum-variance control variate.
#[inline(always)]
fn combine_nz(u_sum: u32, w_sum: i64, w2_sum: f64, area: f64, full: u32, inv_full: f64) -> f32 {
    if u_sum == 0 {
        let a = area.abs();
        return if a <= 1e-6 {
            0.0
        } else if a <= 1.0 {
            a as f32
        } else {
            0.0
        };
    }
    if u_sum == full {
        let full_i64 = full as i64;
        if w_sum == full_i64 && w2_sum == full as f64 {
            if area >= 0.0 && area < 1.0 - 1e-6 {
                return area as f32;
            }
        } else if w_sum == -full_i64 && w2_sum == full as f64 {
            if area <= 0.0 && area > -1.0 + 1e-6 {
                return (-area) as f32;
            }
        }
        return 1.0;
    }
    let us = u_sum as f64 * inv_full;
    let ws = w_sum as f64 * inv_full;
    let w2s = w2_sum * inv_full;
    let var = w2s - ws * ws;
    if var > 1e-12 * w2s.max(1.0) {
        let cov = (1.0 - us) * ws;
        let beta = (cov / var).clamp(-1.0, 1.0);
        return (us - beta * (ws - area)).clamp(0.0, 1.0) as f32;
    }
    us as f32
}

/// Where in a sub-column each of `n` sample lines of a row rounds its crossings, in fixed point and
/// as a fraction: all different, and far apart from one line to the next, so that what the rounding
/// adds on one line it takes away on another. `n` is a power of two or shares no factor with five.
fn phases(n: usize, q_bits: u32) -> ([u32; MOST_LINES], [f64; MOST_LINES]) {
    let mut pq = [0u32; MOST_LINES];
    let mut pf = [0.0f64; MOST_LINES];
    let q_scale = (1u64 << q_bits) as f64;
    let bits = n.trailing_zeros();
    for i in 0..n {
        let perm = if n.is_power_of_two() { ((i as u32).reverse_bits() >> (32 - bits)) as usize } else { (i * 5 + 3) % n };
        let f = (2 * perm + 1) as f64 / (2 * n) as f64;
        pf[i] = f;
        pq[i] = (f * q_scale) as u32;
    }
    (pq, pf)
}

#[inline(always)]
fn fast_round_i64(x: f64) -> i64 {
    if x >= 0.0 { (x + 0.5) as i64 } else { (x - 0.5) as i64 }
}

#[cold]
#[inline(never)]
fn push_overflow(ovf: &mut Vec<(u32, i32)>, idx: u32, delta: i32) {
    ovf.push((idx, delta));
}

/// Fast inner area accumulation for chunk-spanning edges over `blk` (`1..=4`) consecutive rows
/// whose row-start and row-end coordinates are guaranteed inside `[0, w)`. Advances each edge's
/// `x` by `blk * sl`.
#[inline]
fn acc_spanning_area_blk(
    acc1: &mut [f64],
    acc2: &mut [f64],
    stride: usize,
    blk: usize,
    dn_v: &mut [(f64, f64, f64)],
    up_v: &mut [(f64, f64, f64)],
    edges_m: &mut [(f64, f64, f64)],
    edges_h: &mut [(f64, f64, f64)],
) {
    for e in dn_v.iter_mut() {
        let mut xa = e.0;
        let sl = e.1;
        let dydx = e.2;
        for dr in 0..blk {
            let base = dr * stride;
            let xb = xa + sl;
            let (c0, c1) = (lesser(xa, xb), greater(xa, xb));
            let (i0, i1) = (cell(c0), cell(c1));
            if i0 == i1 {
                let r = 0.5 * (c0 + c1) - i0 as f64;
                acc1[base + i0] += 1.0 - r;
                acc1[base + i0 + 1] += r;
            } else {
                let a = (i0 + 1) as f64 - c0;
                let h0 = a * dydx;
                let b = c1 - i1 as f64;
                let h1 = b * dydx;
                acc1[base + i0] += h0 * a * 0.5;
                acc1[base + i0 + 1] += h0 * (1.0 - a * 0.5) + h1 * (1.0 - b * 0.5);
                acc1[base + i0 + 2] += h1 * b * 0.5;
            }
            xa = xb;
        }
        e.0 = xa;
    }
    for e in up_v.iter_mut() {
        let mut xa = e.0;
        let sl = e.1;
        let dydx = e.2;
        for dr in 0..blk {
            let base = dr * stride;
            let xb = xa + sl;
            let (c0, c1) = (lesser(xa, xb), greater(xa, xb));
            let (i0, i1) = (cell(c0), cell(c1));
            if i0 == i1 {
                let r = -(0.5 * (c0 + c1) - i0 as f64);
                acc1[base + i0] += -1.0 - r;
                acc1[base + i0 + 1] += r;
            } else {
                let a = (i0 + 1) as f64 - c0;
                let h0 = a * dydx;
                let b = c1 - i1 as f64;
                let h1 = b * dydx;
                acc1[base + i0] += h0 * a * 0.5;
                acc1[base + i0 + 1] += h0 * (1.0 - a * 0.5) + h1 * (1.0 - b * 0.5);
                acc1[base + i0 + 2] += h1 * b * 0.5;
            }
            xa = xb;
        }
        e.0 = xa;
    }
    for e in edges_m.iter_mut() {
        let mut xa = e.0;
        let sl = e.1;
        let dydx = e.2;
        for dr in 0..blk {
            let base = dr * stride;
            let xb = xa + sl;
            let (c0, c1) = (lesser(xa, xb), greater(xa, xb));
            let (i0, i1) = (cell(c0), cell(c1));
            let a = (i0 + 1) as f64 - c0;
            let h0 = a * dydx;
            let b = c1 - i1 as f64;
            let h1 = b * dydx;
            acc1[base + i0] += h0 * a * 0.5;
            acc1[base + i0 + 1] += h0 * (1.0 - a * 0.5);
            if i1 > i0 + 1 {
                let half = dydx * 0.5;
                acc1[base + i0 + 1] += half;
                acc1[base + i1] += half;
            }
            acc1[base + i1] += h1 * (1.0 - b * 0.5);
            acc1[base + i1 + 1] += h1 * b * 0.5;
            xa = xb;
        }
        e.0 = xa;
    }
    for e in edges_h.iter_mut() {
        let mut xa = e.0;
        let sl = e.1;
        let dydx = e.2;
        let half = dydx * 0.5;
        for dr in 0..blk {
            let base = dr * stride;
            let xb = xa + sl;
            let (c0, c1) = (lesser(xa, xb), greater(xa, xb));
            let (i0, i1) = (cell(c0), cell(c1));
            let a = (i0 + 1) as f64 - c0;
            let h0 = a * dydx;
            let b = c1 - i1 as f64;
            let h1 = b * dydx;
            acc1[base + i0] += h0 * a * 0.5;
            acc1[base + i0 + 1] += h0 * (1.0 - a * 0.5) + half;
            acc2[base + i0 + 2] += dydx;
            acc2[base + i1] -= dydx;
            acc1[base + i1] += half + h1 * (1.0 - b * 0.5);
            acc1[base + i1 + 1] += h1 * b * 0.5;
            xa = xb;
        }
        e.0 = xa;
    }
}

/// Rasterises a chunk of `y0..y1` (`y1 - y0 <= SSAA_CHUNK_ROWS`) directly from `cx.chains` into
/// `ws.out` using horizontally tiled subpixel winding buffers paired with exact signed-area
/// accumulation as a control variate for the NonZero rule. `sy`, one of [`LINES`], is how many
/// lines sample each pixel row (see [`lines_for`]).
pub(super) fn ssaa_chunk(cx: &Ctx, ws: &mut Scratch, y0: i32, y1: i32, sy: usize) {
    const SX: usize = 256;
    const TILE_SHIFT: usize = 8;
    const TILE_W: usize = 1 << TILE_SHIFT; // 256 px -> 256 * 256 * 1 B = 64 KB (fits in L2)
    const Q_BITS: u32 = 15; // (256 * 256) << 15 = 2^31; with phase < 2^15 fits in u32
    const Q_ONE: i64 = 1 << Q_BITS;
    const MAX_SUB: usize = MOST_LINES * SSAA_CHUNK_ROWS;
    const SX_F: f64 = SX as f64;
    const Q_PX: f64 = (Q_ONE as f64) * SX_F;
    debug_assert!(LINES.contains(&sy));
    let full = (sy * SX) as u16;
    let inv_full = 1.0 / full as f64;
    let sub_h = 1.0 / sy as f64;
    let (phase, row_phase) = phases(sy, Q_BITS);

    if y1 <= y0 || cx.clip.width() <= 0 {
        return;
    }
    let rows = (y1 - y0) as usize;
    let n_sub = rows * sy;
    debug_assert!(rows > 0 && n_sub <= MAX_SUB);
    // The phase of every sample line of the chunk.
    let mut phase_f = [0.0f64; MAX_SUB];
    for (s, f) in phase_f[..n_sub].iter_mut().enumerate() {
        *f = row_phase[s % sy];
    }

    let w = cx.clip.width() as usize;
    let wf = w as f64;
    let n_tiles = w.div_ceil(TILE_W);
    let stride = w + 3;
    let cx0 = cx.clip.x0 as f64;
    let y0f = y0 as f64;
    let y1f = y1 as f64;
    let even_odd = cx.even_odd;
    let pts = cx.pts;
    let chains = cx.chains;
    let safe_u64_w2 = chains.len() < (1 << 24);
    let safe_i32_sw = chains.len() < (1 << 20);

    let Scratch { dense, out, .. } = ws;
    if dense.tile_dn.len() < n_tiles {
        dense.tile_dn.resize_with(n_tiles, Vec::new);
        dense.tile_up.resize_with(n_tiles, Vec::new);
        dense.tile_short.resize_with(n_tiles, Vec::new);
        dense.tile_hits.resize_with(n_tiles, Vec::new);
    }
    for t in 0..n_tiles {
        dense.tile_dn[t].clear();
        dense.tile_up[t].clear();
        dense.tile_short[t].clear();
        dense.tile_hits[t].clear();
    }
    if !even_odd {
        dense.area_dn_v.clear();
        dense.area_up_v.clear();
        dense.area_m.clear();
        dense.area_h.clear();
        if dense.short_area.len() < rows {
            dense.short_area.resize_with(rows, Vec::new);
        }
        for v in &mut dense.short_area[..rows] {
            v.clear();
        }
        if dense.acc1.len() < 4 * stride {
            dense.acc1.resize(4 * stride, 0.0);
            dense.acc2.resize(4 * stride, 0.0);
        }
        dense.area.resize(rows * w, 0.0);
    }
    dense.cov.resize(rows * w, 0.0);

    let mut left_all = 0i32;
    let mut left_diff = [0i32; MAX_SUB + 1];
    let mut area_left_all = 0.0f64;
    let mut any_edge = false;

    let push_tile_seg = |dense: &mut DenseScratch, t: usize, s0: usize, s1: usize, lx0: f64, step_x: f64, dir: i8| {
        let tw = (w - t * TILE_W).min(TILE_W);
        let tsw = tw * SX;
        let tsw_hi = (tsw as i64) << Q_BITS;
        let len = s1 - s0;
        if len == 1 {
            let xf = (lx0 * SX_F + phase_f[s0]).clamp(0.0, tsw as f64);
            dense.tile_hits[t].push((s0 as u16, xf as u32, dir));
            return;
        }
        let xf0 = lx0 * Q_PX;
        let dxf = step_x * Q_PX;
        if dxf > -(1 << 28) as f64 && dxf < (1 << 28) as f64 && xf0 >= -1.0 && xf0 < tsw_hi as f64 + 1.0 {
            let x0_q = fast_round_i64(xf0);
            let dx_q = fast_round_i64(dxf);
            let x_end_q = x0_q + dx_q * (len - 1) as i64;
            if (x0_q | x_end_q) >= 0 && x0_q < tsw_hi && x_end_q < tsw_hi {
                if s0 == 0 && s1 == n_sub {
                    if dir > 0 {
                        dense.tile_dn[t].push((x0_q as u32, dx_q as i32));
                    } else {
                        dense.tile_up[t].push((x0_q as u32, dx_q as i32));
                    }
                } else {
                    dense.tile_short[t].push((
                        s0 as u16,
                        SsaaShort { xq: x0_q as u32, dxq: dx_q as i32, end_sub: s1 as u16, dir },
                    ));
                }
                return;
            }
        }
        for s in s0..s1 {
            let xm = lx0 + (s - s0) as f64 * step_x;
            let xf = (xm * SX_F + phase_f[s]).clamp(0.0, tsw as f64);
            dense.tile_hits[t].push((s as u16, xf as u32, dir));
        }
    };

    let mut add_seg = |p: [f64; 2], q: [f64; 2], dir: i8| {
        let dy = q[1] - p[1];
        if q[1] <= y0f || p[1] >= y1f || dy <= 0.0 {
            return;
        }
        let sl = {
            let s = (q[0] - p[0]) / dy;
            if s.abs() < f64::INFINITY { s } else { 0.0 }
        };
        let dir_f = dir as f64;
        let spans_chunk = p[1] <= y0f && q[1] >= y1f;

        if spans_chunk {
            let xa_all = (p[0] + (y0f - p[1]) * sl) - cx0;
            let xb_all = (p[0] + (y1f - p[1]) * sl) - cx0;
            if !xa_all.is_finite() || !xb_all.is_finite() {
                return;
            }
            if xa_all <= 0.0 && xb_all <= 0.0 {
                if !even_odd {
                    area_left_all += dir_f;
                }
                left_all += dir as i32;
                return;
            }
            if xa_all >= wf && xb_all >= wf {
                return;
            }
            any_edge = true;
            let asl = sl.abs();
            let inv_asl = if asl > 0.0 { 1.0 / asl } else { 0.0 };
            if !even_odd {
                if xa_all >= 0.0 && xa_all < wf && xb_all >= 0.0 && xb_all < wf {
                    let dydx = dir_f * inv_asl;
                    if asl < 1.0 {
                        if dir > 0 {
                            dense.area_dn_v.push((xa_all, sl, dydx));
                        } else {
                            dense.area_up_v.push((xa_all, sl, dydx));
                        }
                    } else if asl < 2.0 {
                        dense.area_m.push((xa_all, sl, dydx));
                    } else {
                        dense.area_h.push((xa_all, sl, dydx));
                    }
                } else {
                    let mut cur_x = xa_all;
                    for r in 0..rows {
                        let next_x = if r + 1 == rows { xb_all } else { cur_x + sl };
                        dense.short_area[r].push((cur_x, next_x, dir_f, inv_asl));
                        cur_x = next_x;
                    }
                }
            }
            let step_x = sl * sub_h;
            let xm0 = xa_all + 0.5 * step_x;
            let xm1 = xb_all - 0.5 * step_x;
            let (x_lo, x_hi) = (lesser(xm0, xm1), greater(xm0, xm1));
            if x_lo >= 0.0 && x_hi < wf {
                let t0 = (x_lo as usize) >> TILE_SHIFT;
                let t1 = (x_hi as usize) >> TILE_SHIFT;
                if t0 == t1 {
                    push_tile_seg(dense, t0, 0, n_sub, xm0 - (t0 * TILE_W) as f64, step_x, dir);
                    return;
                }
            }
            let n_sub_f = n_sub as f64;
            let inv_step = inv_asl * sy as f64;
            if step_x > 0.0 {
                let mut s_cur = 0usize;
                if xm0 <= 0.0 {
                    let k = ((-xm0) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                    let mut s_in = k.min(n_sub);
                    while s_in > 0 && xm0 + (s_in - 1) as f64 * step_x > 0.0 {
                        s_in -= 1;
                    }
                    while s_in < n_sub && xm0 + s_in as f64 * step_x <= 0.0 {
                        s_in += 1;
                    }
                    if s_in > 0 {
                        left_diff[0] += dir as i32;
                        left_diff[s_in] -= dir as i32;
                    }
                    s_cur = s_in;
                }
                let mut s_end = n_sub;
                if xm1 >= wf {
                    let k = ((wf - xm0) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                    s_end = k.clamp(s_cur, n_sub);
                    while s_end > s_cur && xm0 + (s_end - 1) as f64 * step_x >= wf {
                        s_end -= 1;
                    }
                    while s_end < n_sub && xm0 + s_end as f64 * step_x < wf {
                        s_end += 1;
                    }
                }
                while s_cur < s_end {
                    let x_cur = xm0 + s_cur as f64 * step_x;
                    let t = ((x_cur as usize) >> TILE_SHIFT).min(n_tiles - 1);
                    let tile_hi = ((t + 1) * TILE_W) as f64;
                    let k = ((tile_hi - x_cur) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                    let mut s_next = (s_cur + k).min(s_end);
                    while s_next > s_cur + 1 && xm0 + (s_next - 1) as f64 * step_x >= tile_hi {
                        s_next -= 1;
                    }
                    while s_next < s_end && xm0 + s_next as f64 * step_x < tile_hi {
                        s_next += 1;
                    }
                    push_tile_seg(dense, t, s_cur, s_next, x_cur - (t * TILE_W) as f64, step_x, dir);
                    s_cur = s_next;
                }
            } else if step_x < 0.0 {
                let mut s_cur = 0usize;
                if xm0 >= wf {
                    let k = ((xm0 - wf) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                    s_cur = k.min(n_sub);
                    while s_cur > 0 && xm0 + (s_cur - 1) as f64 * step_x < wf {
                        s_cur -= 1;
                    }
                    while s_cur < n_sub && xm0 + s_cur as f64 * step_x >= wf {
                        s_cur += 1;
                    }
                }
                let mut s_end = n_sub;
                if xm1 <= 0.0 {
                    let k = (xm0 * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                    s_end = k.clamp(s_cur, n_sub);
                    while s_end > s_cur && xm0 + (s_end - 1) as f64 * step_x <= 0.0 {
                        s_end -= 1;
                    }
                    while s_end < n_sub && xm0 + s_end as f64 * step_x > 0.0 {
                        s_end += 1;
                    }
                    if s_end < n_sub {
                        left_diff[s_end] += dir as i32;
                        left_diff[n_sub] -= dir as i32;
                    }
                }
                while s_cur < s_end {
                    let x_cur = xm0 + s_cur as f64 * step_x;
                    let t = ((x_cur as usize) >> TILE_SHIFT).min(n_tiles - 1);
                    let tile_lo = (t * TILE_W) as f64;
                    let k = ((x_cur - tile_lo) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                    let mut s_next = (s_cur + k).min(s_end);
                    while s_next > s_cur + 1 && xm0 + (s_next - 1) as f64 * step_x < tile_lo {
                        s_next -= 1;
                    }
                    while s_next < s_end && xm0 + s_next as f64 * step_x >= tile_lo {
                        s_next += 1;
                    }
                    push_tile_seg(dense, t, s_cur, s_next, x_cur - tile_lo, step_x, dir);
                    s_cur = s_next;
                }
            }
            return;
        }

        // Partial-chunk segment: record exact signed area and sub-row tile pieces.
        if !even_odd {
            let ya = greater(p[1], y0f);
            let yb = lesser(q[1], y1f);
            let xa_all = (if p[1] < y0f { p[0] + (y0f - p[1]) * sl } else { p[0] }) - cx0;
            let xb_all = (if q[1] > y1f { p[0] + (y1f - p[1]) * sl } else { q[0] }) - cx0;
            if xa_all.is_finite() && xb_all.is_finite() {
                if xa_all <= 0.0 && xb_all <= 0.0 {
                    any_edge = true;
                    let r0 = ((ya - y0f) as usize).min(rows - 1);
                    let rb = yb - y0f;
                    let rbi = rb as usize;
                    let r1 = (rbi + (rb > rbi as f64) as usize).clamp(r0 + 1, rows);
                    for r in r0..r1 {
                        let ry0 = greater(ya, y0f + r as f64);
                        let ry1 = lesser(yb, y0f + (r + 1) as f64);
                        dense.short_area[r].push((-1.0, -1.0, (ry1 - ry0) * dir_f, 0.0));
                    }
                } else if !(xa_all >= wf && xb_all >= wf) {
                    any_edge = true;
                    let r0 = ((ya - y0f) as usize).min(rows - 1);
                    let rb = yb - y0f;
                    let rbi = rb as usize;
                    let r1 = (rbi + (rb > rbi as f64) as usize).clamp(r0 + 1, rows);
                    if r0 + 1 == r1 {
                        dense.short_area[r0].push((xa_all, xb_all, (yb - ya) * dir_f, 0.0));
                    } else {
                        let asl = sl.abs();
                        let inv_asl = if asl > 0.0 { 1.0 / asl } else { 0.0 };
                        let mut cur_x = xa_all;
                        let mut cur_y = ya;
                        for r in r0..r1 {
                            let next_y = if r + 1 == r1 { yb } else { y0f + (r + 1) as f64 };
                            let next_x = if r + 1 == r1 { xb_all } else { cur_x + (next_y - cur_y) * sl };
                            let dy_r = next_y - cur_y;
                            let inv_dx = if dy_r == 1.0 { inv_asl } else { 0.0 };
                            dense.short_area[r].push((cur_x, next_x, dy_r * dir_f, inv_dx));
                            cur_x = next_x;
                            cur_y = next_y;
                        }
                    }
                }
            }
        }

        let mut s0 = if p[1] <= y0f {
            0usize
        } else {
            (((p[1] - y0f) * sy as f64 + 0.5) as usize).min(n_sub)
        };
        if s0 < n_sub && y0f + (s0 as f64 + 0.5) * sub_h <= p[1] {
            s0 += 1;
        }
        let mut s1 = if q[1] >= y1f {
            n_sub
        } else {
            (((q[1] - y0f) * sy as f64 + 0.5) as usize).min(n_sub)
        };
        if s1 > s0 && y0f + ((s1 - 1) as f64 + 0.5) * sub_h >= q[1] {
            s1 -= 1;
        }
        if s0 >= s1 {
            return;
        }
        let ym0 = y0f + (s0 as f64 + 0.5) * sub_h;
        let xm0 = (p[0] + (ym0 - p[1]) * sl) - cx0;
        let step_x = sl * sub_h;
        if !xm0.is_finite() || !step_x.is_finite() {
            return;
        }
        if s1 - s0 == 1 {
            if xm0 <= 0.0 {
                left_diff[s0] += dir as i32;
                left_diff[s0 + 1] -= dir as i32;
            } else if xm0 < wf {
                any_edge = true;
                let t = ((xm0 as usize) >> TILE_SHIFT).min(n_tiles - 1);
                push_tile_seg(dense, t, s0, s1, xm0 - (t * TILE_W) as f64, step_x, dir);
            }
            return;
        }
        let xm1 = xm0 + step_x * (s1 - 1 - s0) as f64;
        if !xm1.is_finite() {
            return;
        }
        if xm0 <= 0.0 && xm1 <= 0.0 {
            if s0 == 0 && s1 == n_sub {
                left_all += dir as i32;
            } else {
                left_diff[s0] += dir as i32;
                left_diff[s1] -= dir as i32;
            }
            return;
        }
        if xm0 >= wf && xm1 >= wf {
            return;
        }
        any_edge = true;
        let (x_lo, x_hi) = (lesser(xm0, xm1), greater(xm0, xm1));
        if x_lo >= 0.0 && x_hi < wf {
            let t0 = (x_lo as usize) >> TILE_SHIFT;
            let t1 = (x_hi as usize) >> TILE_SHIFT;
            if t0 == t1 {
                push_tile_seg(dense, t0, s0, s1, xm0 - (t0 * TILE_W) as f64, step_x, dir);
                return;
            }
        }
        let n_sub_f = n_sub as f64;
        if step_x > 0.0 {
            let inv_step = 1.0 / step_x;
            let mut s_cur = s0;
            if xm0 <= 0.0 {
                let k = ((-xm0) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                let mut s_in = (s0 + k).min(s1);
                while s_in > s0 && xm0 + (s_in - 1 - s0) as f64 * step_x > 0.0 {
                    s_in -= 1;
                }
                while s_in < s1 && xm0 + (s_in - s0) as f64 * step_x <= 0.0 {
                    s_in += 1;
                }
                if s_in > s0 {
                    left_diff[s0] += dir as i32;
                    left_diff[s_in] -= dir as i32;
                }
                s_cur = s_in;
            }
            let mut s_end = s1;
            if xm1 >= wf {
                let k = ((wf - xm0) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                s_end = (s0 + k).clamp(s_cur, s1);
                while s_end > s_cur && xm0 + (s_end - 1 - s0) as f64 * step_x >= wf {
                    s_end -= 1;
                }
                while s_end < s1 && xm0 + (s_end - s0) as f64 * step_x < wf {
                    s_end += 1;
                }
            }
            while s_cur < s_end {
                let x_cur = xm0 + (s_cur - s0) as f64 * step_x;
                let t = ((x_cur as usize) >> TILE_SHIFT).min(n_tiles - 1);
                let tile_hi = ((t + 1) * TILE_W) as f64;
                let k = ((tile_hi - x_cur) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                let mut s_next = (s_cur + k).min(s_end);
                while s_next > s_cur + 1 && xm0 + (s_next - 1 - s0) as f64 * step_x >= tile_hi {
                    s_next -= 1;
                }
                while s_next < s_end && xm0 + (s_next - s0) as f64 * step_x < tile_hi {
                    s_next += 1;
                }
                push_tile_seg(dense, t, s_cur, s_next, x_cur - (t * TILE_W) as f64, step_x, dir);
                s_cur = s_next;
            }
        } else if step_x < 0.0 {
            let inv_step = -1.0 / step_x;
            let mut s_cur = s0;
            if xm0 >= wf {
                let k = ((xm0 - wf) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                s_cur = (s0 + k).min(s1);
                while s_cur > s0 && xm0 + (s_cur - 1 - s0) as f64 * step_x < wf {
                    s_cur -= 1;
                }
                while s_cur < s1 && xm0 + (s_cur - s0) as f64 * step_x >= wf {
                    s_cur += 1;
                }
            }
            let mut s_end = s1;
            if xm1 <= 0.0 {
                let k = (xm0 * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                s_end = (s0 + k).clamp(s_cur, s1);
                while s_end > s_cur && xm0 + (s_end - 1 - s0) as f64 * step_x <= 0.0 {
                    s_end -= 1;
                }
                while s_end < s1 && xm0 + (s_end - s0) as f64 * step_x > 0.0 {
                    s_end += 1;
                }
                if s_end < s1 {
                    left_diff[s_end] += dir as i32;
                    left_diff[s1] -= dir as i32;
                }
            }
            while s_cur < s_end {
                let x_cur = xm0 + (s_cur - s0) as f64 * step_x;
                let t = ((x_cur as usize) >> TILE_SHIFT).min(n_tiles - 1);
                let tile_lo = (t * TILE_W) as f64;
                let k = ((x_cur - tile_lo) * inv_step).clamp(0.0, n_sub_f) as usize + 1;
                let mut s_next = (s_cur + k).min(s_end);
                while s_next > s_cur + 1 && xm0 + (s_next - 1 - s0) as f64 * step_x < tile_lo {
                    s_next -= 1;
                }
                while s_next < s_end && xm0 + (s_next - s0) as f64 * step_x >= tile_lo {
                    s_next += 1;
                }
                push_tile_seg(dense, t, s_cur, s_next, x_cur - tile_lo, step_x, dir);
                s_cur = s_next;
            }
        }
    };

    let mut add_chain = |c: &super::sweep::Chain| {
        let dir = if c.up { -1i8 } else { 1i8 };
        let start = c.start as usize;
        let end = c.end as usize;
        if end == start + 1 {
            add_seg(pts[start], pts[end], dir);
            return;
        }
        let mut i = start;
        if c.top < y0f {
            i += pts[start + 1..end].partition_point(|p| p[1] <= y0f);
        }
        while i < end {
            let p = pts[i];
            if p[1] >= y1f {
                break;
            }
            add_seg(p, pts[i + 1], dir);
            i += 1;
        }
    };

    let next = chains.partition_point(|c| c.top < y0f);
    for (bi, block) in chains[..next].chunks(REACH).enumerate() {
        if cx.reach.get(bi).is_none_or(|&r| r > y0f) {
            for c in block {
                if c.bot > y0f {
                    add_chain(c);
                }
            }
        }
    }
    for c in &chains[next..] {
        if c.top >= y1f {
            break;
        }
        add_chain(c);
    }

    let mut carry_wind = [0i32; MAX_SUB];
    let mut run_left = left_all;
    let mut any_left_var = false;
    for s in 0..n_sub {
        run_left += left_diff[s];
        carry_wind[s] = run_left;
        any_left_var |= run_left != left_all;
    }

    if !any_edge && !any_left_var {
        if cx.inside(left_all) {
            out.push_solid(cx.clip.x0, cx.clip.x1);
            out.end_row();
            out.repeat_row((rows - 1) as i32);
        } else {
            out.skip_rows(rows as i32);
        }
        return;
    }

    // Compute exact signed area in 4-row blocks (keeps acc buffers in L2 with 4x fewer edge passes).
    if !even_odd {
        let mut r0 = 0usize;
        while r0 < rows {
            let blk = (rows - r0).min(4);
            let acc1 = &mut dense.acc1[..blk * stride];
            let acc2 = &mut dense.acc2[..blk * stride];
            acc1.fill(0.0);
            acc2.fill(0.0);
            for dr in 0..blk {
                let a1 = &mut acc1[dr * stride..(dr + 1) * stride];
                let a2 = &mut acc2[dr * stride..(dr + 1) * stride];
                for &(xa, xb, sdy, inv_dx) in &dense.short_area[r0 + dr] {
                    acc_line_o1(a1, a2, wf, xa, xb, sdy, inv_dx);
                }
            }
            acc_spanning_area_blk(
                acc1,
                acc2,
                stride,
                blk,
                &mut dense.area_dn_v,
                &mut dense.area_up_v,
                &mut dense.area_m,
                &mut dense.area_h,
            );
            for dr in 0..blk {
                let a1 = &acc1[dr * stride..(dr + 1) * stride];
                let a2 = &acc2[dr * stride..(dr + 1) * stride];
                let dst = &mut dense.area[(r0 + dr) * w..(r0 + dr + 1) * w];
                let mut slope_acc = 0.0f64;
                let mut area = area_left_all;
                for x in 0..w {
                    slope_acc += a2[x];
                    area += a1[x] + slope_acc;
                    dst[x] = area;
                }
            }
            r0 += blk;
        }
    }

    let mut px_cov = [0u16; TILE_W];
    let mut px_w = [0i64; TILE_W];
    let mut px_w2 = [0.0f64; TILE_W];

    // Sweep tiles left to right, carrying sub-row winding across tile boundaries.
    for t in 0..n_tiles {
        let tx0 = t * TILE_W;
        let tw = (w - tx0).min(TILE_W);
        let tsw = tw * SX;

        if dense.tile_dn[t].is_empty()
            && dense.tile_up[t].is_empty()
            && dense.tile_short[t].is_empty()
            && dense.tile_hits[t].is_empty()
        {
            for r in 0..rows {
                let mut u_cnt = 0u16;
                let mut w_sum = 0i64;
                let mut w2_sum = 0.0f64;
                for sb in 0..sy {
                    let wind = carry_wind[r * sy + sb];
                    if even_odd {
                        if (wind & 1) != 0 {
                            u_cnt += SX as u16;
                        }
                    } else if wind != 0 {
                        u_cnt += SX as u16;
                        w_sum += wind as i64 * SX as i64;
                        let wf_v = wind as f64;
                        w2_sum += wf_v * wf_v * SX as f64;
                    }
                }
                let dst = &mut dense.cov[r * w + tx0..r * w + tx0 + tw];
                if even_odd {
                    dst.fill((u_cnt as f64 * inv_full) as f32);
                } else {
                    let a_row = &dense.area[r * w + tx0..r * w + tx0 + tw];
                    for lx in 0..tw {
                        dst[lx] = combine_nz(u_cnt as u32, w_sum, w2_sum, a_row[lx], full as u32, inv_full);
                    }
                }
            }
            continue;
        }

        dense.counts.clear();
        dense.counts.resize(n_sub, 0);
        for &(s0, _) in &dense.tile_short[t] {
            dense.counts[s0 as usize] += 1;
        }
        let mut tot_short = 0u32;
        for cnt in &mut dense.counts[..n_sub] {
            let v = *cnt;
            *cnt = tot_short;
            tot_short += v;
        }
        dense.enter.resize(tot_short as usize, SsaaShort::default());
        for &(s0, e) in &dense.tile_short[t] {
            let pos = dense.counts[s0 as usize] as usize;
            dense.enter[pos] = e;
            dense.counts[s0 as usize] = (pos + 1) as u32;
        }

        dense.hit_counts.clear();
        dense.hit_counts.resize(n_sub, 0);
        for &(s, _, _) in &dense.tile_hits[t] {
            dense.hit_counts[s as usize] += 1;
        }
        let mut tot_hits = 0u32;
        for cnt in &mut dense.hit_counts[..n_sub] {
            let v = *cnt;
            *cnt = tot_hits;
            tot_hits += v;
        }
        dense.hit_sorted.resize(tot_hits as usize, (0, 0));
        for &(s, idx, dir) in &dense.tile_hits[t] {
            let pos = dense.hit_counts[s as usize] as usize;
            dense.hit_sorted[pos] = (idx, dir);
            dense.hit_counts[s as usize] = (pos + 1) as u32;
        }

        let bstride = tsw + 1;
        if dense.buf8.len() < 2 * bstride {
            dense.buf8.resize(2 * bstride, 0);
        }

        dense.active.clear();
        let mut enter_start = 0usize;
        let mut hit_start = 0usize;
        let dn = &mut dense.tile_dn[t];
        let up = &mut dense.tile_up[t];

        for r in 0..rows {
            px_cov[..tw].fill(0);
            if !even_odd {
                px_w[..tw].fill(0);
                px_w2[..tw].fill(0.0);
            }
            for pair in 0..(sy / 2) {
                let sb0 = pair * 2;
                let sb1 = sb0 + 1;
                let s0 = r * sy + sb0;
                let s1 = s0 + 1;
                let enter_end0 = dense.counts[s0] as usize;
                if enter_end0 > enter_start {
                    dense.active.extend_from_slice(&dense.enter[enter_start..enter_end0]);
                    enter_start = enter_end0;
                }
                let enter_end1 = dense.counts[s1] as usize;
                let enter1 = &dense.enter[enter_start..enter_end1];
                enter_start = enter_end1;

                let hit_end0 = dense.hit_counts[s0] as usize;
                let hits0 = &dense.hit_sorted[hit_start..hit_end0];
                let hit_end1 = dense.hit_counts[s1] as usize;
                let hits1 = &dense.hit_sorted[hit_end0..hit_end1];
                hit_start = hit_end1;

                let p0 = phase[sb0];
                let p1 = phase[sb1];
                let s0_next = (s0 + 1) as u16;
                let s1_next = (s1 + 1) as u16;
                dense.overflow.clear();
                dense.overflow1.clear();
                let (buf0, buf1) = dense.buf8[..2 * bstride].split_at_mut(bstride);
                buf0.fill(0);
                buf1.fill(0);
                assert!(tsw <= TILE_W * SX && buf0.len() > tsw && buf1.len() > tsw);
                // SAFETY: Every `xq` in `dn`/`up`/`active`/`enter1` satisfies `0 <= xq < (tsw << Q_BITS)`
                // on every sub-row where it is read (verified linearly at entry and exit in
                // `push_tile_seg`), and `p0, p1 < (1 << Q_BITS)` with `tsw <= 2^16` and `Q_BITS = 15`.
                // Hence `xq + p < 2^31 + 2^15 < u32::MAX` (no wraparound) and
                // `(xq + p) >> Q_BITS <= tsw < buf0.len() == buf1.len()`. Every `idx` in
                // `hits0`/`hits1` was clamped to `0..=tsw`.
                unsafe {
                    for st in dn.iter_mut() {
                        let x0 = st.0;
                        let dx = st.1 as u32;
                        let x1 = x0.wrapping_add(dx);
                        st.0 = x1.wrapping_add(dx);
                        let idx0 = (x0.wrapping_add(p0) >> Q_BITS) as usize;
                        let slot0 = buf0.get_unchecked_mut(idx0);
                        let (nv0, ovf0) = (*slot0).overflowing_add(1);
                        *slot0 = nv0;
                        if ovf0 {
                            push_overflow(&mut dense.overflow, idx0 as u32, 256);
                        }
                        let idx1 = (x1.wrapping_add(p1) >> Q_BITS) as usize;
                        let slot1 = buf1.get_unchecked_mut(idx1);
                        let (nv1, ovf1) = (*slot1).overflowing_add(1);
                        *slot1 = nv1;
                        if ovf1 {
                            push_overflow(&mut dense.overflow1, idx1 as u32, 256);
                        }
                    }
                    for st in up.iter_mut() {
                        let x0 = st.0;
                        let dx = st.1 as u32;
                        let x1 = x0.wrapping_add(dx);
                        st.0 = x1.wrapping_add(dx);
                        let idx0 = (x0.wrapping_add(p0) >> Q_BITS) as usize;
                        let slot0 = buf0.get_unchecked_mut(idx0);
                        let (nv0, ovf0) = (*slot0).overflowing_sub(1);
                        *slot0 = nv0;
                        if ovf0 {
                            push_overflow(&mut dense.overflow, idx0 as u32, -256);
                        }
                        let idx1 = (x1.wrapping_add(p1) >> Q_BITS) as usize;
                        let slot1 = buf1.get_unchecked_mut(idx1);
                        let (nv1, ovf1) = (*slot1).overflowing_sub(1);
                        *slot1 = nv1;
                        if ovf1 {
                            push_overflow(&mut dense.overflow1, idx1 as u32, -256);
                        }
                    }
                    let mut i = 0;
                    while i < dense.active.len() {
                        let e = &mut dense.active[i];
                        let idx0 = (e.xq.wrapping_add(p0) >> Q_BITS) as usize;
                        let d = e.dir;
                        let slot0 = buf0.get_unchecked_mut(idx0);
                        let (nv0, ovf0) = (*slot0).overflowing_add(d);
                        *slot0 = nv0;
                        if ovf0 {
                            push_overflow(&mut dense.overflow, idx0 as u32, (d as i32) << 8);
                        }
                        if e.end_sub <= s0_next {
                            dense.active.swap_remove(i);
                        } else {
                            let x1 = e.xq.wrapping_add(e.dxq as u32);
                            let idx1 = (x1.wrapping_add(p1) >> Q_BITS) as usize;
                            let slot1 = buf1.get_unchecked_mut(idx1);
                            let (nv1, ovf1) = (*slot1).overflowing_add(d);
                            *slot1 = nv1;
                            if ovf1 {
                                push_overflow(&mut dense.overflow1, idx1 as u32, (d as i32) << 8);
                            }
                            if e.end_sub <= s1_next {
                                dense.active.swap_remove(i);
                            } else {
                                e.xq = x1.wrapping_add(e.dxq as u32);
                                i += 1;
                            }
                        }
                    }
                    for &e in enter1 {
                        let idx1 = (e.xq.wrapping_add(p1) >> Q_BITS) as usize;
                        let d = e.dir;
                        let slot1 = buf1.get_unchecked_mut(idx1);
                        let (nv1, ovf1) = (*slot1).overflowing_add(d);
                        *slot1 = nv1;
                        if ovf1 {
                            push_overflow(&mut dense.overflow1, idx1 as u32, (d as i32) << 8);
                        }
                        if e.end_sub > s1_next {
                            let mut ne = e;
                            ne.xq = ne.xq.wrapping_add(ne.dxq as u32);
                            dense.active.push(ne);
                        }
                    }
                    for &(idx, dir) in hits0 {
                        let slot = buf0.get_unchecked_mut(idx as usize);
                        let (nv, ovf) = (*slot).overflowing_add(dir);
                        *slot = nv;
                        if ovf {
                            push_overflow(&mut dense.overflow, idx, (dir as i32) << 8);
                        }
                    }
                    for &(idx, dir) in hits1 {
                        let slot = buf1.get_unchecked_mut(idx as usize);
                        let (nv, ovf) = (*slot).overflowing_add(dir);
                        *slot = nv;
                        if ovf {
                            push_overflow(&mut dense.overflow1, idx, (dir as i32) << 8);
                        }
                    }
                }
                for (s, buf, ovf) in [(s0, &*buf0, &dense.overflow), (s1, &*buf1, &dense.overflow1)] {
                    if ovf.is_empty() {
                        let end_w = accum_subrow_i8::<SX>(
                            &buf[..tsw],
                            carry_wind[s],
                            &mut px_cov[..tw],
                            &mut px_w[..tw],
                            &mut px_w2[..tw],
                            even_odd,
                            safe_u64_w2,
                            safe_i32_sw,
                        );
                        carry_wind[s] = end_w + buf[tsw] as i32;
                    } else {
                        if dense.buf32.len() < bstride {
                            dense.buf32.resize(bstride, 0);
                        }
                        let buf32 = &mut dense.buf32[..bstride];
                        for i in 0..bstride {
                            buf32[i] = buf[i] as i32;
                        }
                        for &(idx, delta) in ovf {
                            buf32[idx as usize] += delta;
                        }
                        let end_w = accum_subrow_i32::<SX>(
                            &buf32[..tsw],
                            carry_wind[s],
                            &mut px_cov[..tw],
                            &mut px_w[..tw],
                            &mut px_w2[..tw],
                            even_odd,
                            safe_u64_w2,
                            safe_i32_sw,
                        );
                        carry_wind[s] = end_w + buf32[tsw];
                    }
                }
            }

            let dst = &mut dense.cov[r * w + tx0..r * w + tx0 + tw];
            if even_odd {
                for lx in 0..tw {
                    dst[lx] = (px_cov[lx] as f64 * inv_full) as f32;
                }
            } else {
                let a_row = &dense.area[r * w + tx0..r * w + tx0 + tw];
                for lx in 0..tw {
                    dst[lx] = combine_nz(px_cov[lx] as u32, px_w[lx], px_w2[lx], a_row[lx], full as u32, inv_full);
                }
            }
        }
    }

    let x0 = cx.clip.x0;
    for r in 0..rows {
        let row = &dense.cov[r * w..(r + 1) * w];
        let mut x = 0usize;
        while x < w {
            let v = row[x];
            if v <= EPS {
                x += 1;
                while x < w && row[x] <= EPS {
                    x += 1;
                }
            } else if v >= 1.0 - EPS {
                let s = x;
                x += 1;
                while x < w && row[x] >= 1.0 - EPS {
                    x += 1;
                }
                out.push_solid(x0 + s as i32, x0 + x as i32);
            } else {
                out.push_px(x0 + x as i32, v);
                x += 1;
            }
        }
        out.end_row();
    }
}

#[inline]
pub(super) fn accum_subrow_i8<const SX: usize>(
    buf: &[i8],
    wind: i32,
    px_cov: &mut [u16],
    px_w: &mut [i64],
    px_w2: &mut [f64],
    even_odd: bool,
    safe_u64_w2: bool,
    safe_i32_sw: bool,
) -> i32 {
    #[cfg(target_arch = "x86_64")]
    if SX % 32 == 0 && (even_odd || safe_u64_w2) && std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just detected and slice lengths match `px_cov.len() * SX`.
        return unsafe {
            accum_subrow_i8_avx2::<SX>(buf, wind, px_cov, px_w, px_w2, even_odd, safe_i32_sw)
        };
    }
    let _ = safe_i32_sw;
    accum_subrow_i8_scalar::<SX>(buf, wind, px_cov, px_w, px_w2, even_odd, safe_u64_w2)
}

#[inline]
pub(super) fn accum_subrow_i32<const SX: usize>(
    buf: &[i32],
    wind: i32,
    px_cov: &mut [u16],
    px_w: &mut [i64],
    px_w2: &mut [f64],
    even_odd: bool,
    safe_u64_w2: bool,
    safe_i32_sw: bool,
) -> i32 {
    #[cfg(target_arch = "x86_64")]
    if SX % 8 == 0 && (even_odd || safe_u64_w2) && std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just detected and slice lengths match `px_cov.len() * SX`.
        return unsafe {
            accum_subrow_i32_avx2::<SX>(buf, wind, px_cov, px_w, px_w2, even_odd, safe_i32_sw)
        };
    }
    let _ = safe_i32_sw;
    accum_subrow_i32_scalar::<SX>(buf, wind, px_cov, px_w, px_w2, even_odd, safe_u64_w2)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn hsum_epi32(v: std::arch::x86_64::__m256i) -> i32 {
    use std::arch::x86_64::*;
    let hi = _mm256_extracti128_si256::<1>(v);
    let lo = _mm256_castsi256_si128(v);
    let s4 = _mm_add_epi32(lo, hi);
    let s2 = _mm_add_epi32(s4, _mm_srli_si128::<8>(s4));
    let s1 = _mm_add_epi32(s2, _mm_srli_si128::<4>(s2));
    _mm_cvtsi128_si32(s1)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn hsum_epi64(v: std::arch::x86_64::__m256i) -> i64 {
    use std::arch::x86_64::*;
    let hi = _mm256_extracti128_si256::<1>(v);
    let lo = _mm256_castsi256_si128(v);
    let s2 = _mm_add_epi64(lo, hi);
    let s1 = _mm_add_epi64(s2, _mm_srli_si128::<8>(s2));
    _mm_cvtsi128_si64(s1)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn accum_subrow_i8_avx2<const SX: usize>(
    buf: &[i8],
    wind: i32,
    px_cov: &mut [u16],
    px_w: &mut [i64],
    px_w2: &mut [f64],
    even_odd: bool,
    safe_i32_sw: bool,
) -> i32 {
    use std::arch::x86_64::*;
    let w = px_cov.len();
    assert!(buf.len() >= w * SX);
    let zero = _mm256_setzero_si256();
    let ones = _mm256_set1_epi32(1);
    let mut wind_vec = _mm256_set1_epi32(wind);
    let n32 = SX / 32;

    macro_rules! step8_eo {
        ($d:expr, $cnt_vec:expr) => {{
            let s1 = _mm256_add_epi32($d, _mm256_slli_si256::<4>($d));
            let s2 = _mm256_add_epi32(s1, _mm256_slli_si256::<8>(s1));
            let c = _mm256_permute2x128_si256::<0x08>(_mm256_shuffle_epi32::<0xFF>(s2), zero);
            let wv = _mm256_add_epi32(_mm256_add_epi32(s2, c), wind_vec);
            let whi = _mm256_shuffle_epi32::<0xFF>(wv);
            wind_vec = _mm256_permute2x128_si256::<0x11>(whi, whi);
            $cnt_vec = _mm256_add_epi32($cnt_vec, _mm256_and_si256(wv, ones));
        }};
    }

    if even_odd {
        for px in 0..w {
            let base = unsafe { buf.as_ptr().add(px * SX) };
            let mut any = zero;
            for v in 0..n32 {
                any = _mm256_or_si256(any, unsafe { _mm256_loadu_si256(base.add(v * 32) as *const __m256i) });
            }
            if _mm256_testz_si256(any, any) != 0 {
                let cur = _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec));
                if (cur & 1) != 0 {
                    px_cov[px] += SX as u16;
                }
            } else {
                let mut cnt_vec = zero;
                for v in 0..n32 {
                    let raw = unsafe { _mm256_loadu_si256(base.add(v * 32) as *const __m256i) };
                    let lo128 = _mm256_castsi256_si128(raw);
                    let hi128 = _mm256_extracti128_si256::<1>(raw);
                    step8_eo!(_mm256_cvtepi8_epi32(lo128), cnt_vec);
                    step8_eo!(_mm256_cvtepi8_epi32(_mm_srli_si128::<8>(lo128)), cnt_vec);
                    step8_eo!(_mm256_cvtepi8_epi32(hi128), cnt_vec);
                    step8_eo!(_mm256_cvtepi8_epi32(_mm_srli_si128::<8>(hi128)), cnt_vec);
                }
                px_cov[px] += unsafe { hsum_epi32(cnt_vec) } as u16;
            }
        }
        return _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec));
    }

    assert!(px_w.len() >= w && px_w2.len() >= w);
    if safe_i32_sw {
        for px in 0..w {
            let base = unsafe { buf.as_ptr().add(px * SX) };
            let mut any = zero;
            for v in 0..n32 {
                any = _mm256_or_si256(any, unsafe { _mm256_loadu_si256(base.add(v * 32) as *const __m256i) });
            }
            if _mm256_testz_si256(any, any) != 0 {
                let cur = _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec));
                if cur != 0 {
                    px_cov[px] += SX as u16;
                    px_w[px] += cur as i64 * SX as i64;
                    let wf = cur as f64;
                    px_w2[px] += wf * wf * SX as f64;
                }
            } else {
                let mut zcnt_vec = zero;
                let mut sw_vec = zero;
                let mut sw2_vec = zero;
                for v in 0..n32 {
                    let raw = unsafe { _mm256_loadu_si256(base.add(v * 32) as *const __m256i) };
                    let lo128 = _mm256_castsi256_si128(raw);
                    let hi128 = _mm256_extracti128_si256::<1>(raw);
                    for d in [
                        _mm256_cvtepi8_epi32(lo128),
                        _mm256_cvtepi8_epi32(_mm_srli_si128::<8>(lo128)),
                        _mm256_cvtepi8_epi32(hi128),
                        _mm256_cvtepi8_epi32(_mm_srli_si128::<8>(hi128)),
                    ] {
                        let s1 = _mm256_add_epi32(d, _mm256_slli_si256::<4>(d));
                        let s2 = _mm256_add_epi32(s1, _mm256_slli_si256::<8>(s1));
                        let c = _mm256_permute2x128_si256::<0x08>(_mm256_shuffle_epi32::<0xFF>(s2), zero);
                        let wv = _mm256_add_epi32(_mm256_add_epi32(s2, c), wind_vec);
                        let whi = _mm256_shuffle_epi32::<0xFF>(wv);
                        wind_vec = _mm256_permute2x128_si256::<0x11>(whi, whi);
                        zcnt_vec = _mm256_sub_epi32(zcnt_vec, _mm256_cmpeq_epi32(wv, zero));
                        sw_vec = _mm256_add_epi32(sw_vec, wv);
                        let w_odd = _mm256_srli_epi64::<32>(wv);
                        sw2_vec = _mm256_add_epi64(sw2_vec, _mm256_mul_epi32(wv, wv));
                        sw2_vec = _mm256_add_epi64(sw2_vec, _mm256_mul_epi32(w_odd, w_odd));
                    }
                }
                px_cov[px] += (SX as i32 - unsafe { hsum_epi32(zcnt_vec) }) as u16;
                px_w[px] += unsafe { hsum_epi32(sw_vec) } as i64;
                px_w2[px] += (unsafe { hsum_epi64(sw2_vec) } as u64) as f64;
            }
        }
    } else {
        for px in 0..w {
            let base = unsafe { buf.as_ptr().add(px * SX) };
            let mut any = zero;
            for v in 0..n32 {
                any = _mm256_or_si256(any, unsafe { _mm256_loadu_si256(base.add(v * 32) as *const __m256i) });
            }
            if _mm256_testz_si256(any, any) != 0 {
                let cur = _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec));
                if cur != 0 {
                    px_cov[px] += SX as u16;
                    px_w[px] += cur as i64 * SX as i64;
                    let wf = cur as f64;
                    px_w2[px] += wf * wf * SX as f64;
                }
            } else {
                let mut zcnt_vec = zero;
                let mut sw_lo = zero;
                let mut sw_hi = zero;
                let mut sw2_vec = zero;
                for v in 0..n32 {
                    let raw = unsafe { _mm256_loadu_si256(base.add(v * 32) as *const __m256i) };
                    let lo128 = _mm256_castsi256_si128(raw);
                    let hi128 = _mm256_extracti128_si256::<1>(raw);
                    for d in [
                        _mm256_cvtepi8_epi32(lo128),
                        _mm256_cvtepi8_epi32(_mm_srli_si128::<8>(lo128)),
                        _mm256_cvtepi8_epi32(hi128),
                        _mm256_cvtepi8_epi32(_mm_srli_si128::<8>(hi128)),
                    ] {
                        let s1 = _mm256_add_epi32(d, _mm256_slli_si256::<4>(d));
                        let s2 = _mm256_add_epi32(s1, _mm256_slli_si256::<8>(s1));
                        let c = _mm256_permute2x128_si256::<0x08>(_mm256_shuffle_epi32::<0xFF>(s2), zero);
                        let wv = _mm256_add_epi32(_mm256_add_epi32(s2, c), wind_vec);
                        let whi = _mm256_shuffle_epi32::<0xFF>(wv);
                        wind_vec = _mm256_permute2x128_si256::<0x11>(whi, whi);
                        zcnt_vec = _mm256_sub_epi32(zcnt_vec, _mm256_cmpeq_epi32(wv, zero));
                        sw_lo = _mm256_add_epi64(sw_lo, _mm256_cvtepi32_epi64(_mm256_castsi256_si128(wv)));
                        sw_hi = _mm256_add_epi64(sw_hi, _mm256_cvtepi32_epi64(_mm256_extracti128_si256::<1>(wv)));
                        let w_odd = _mm256_srli_epi64::<32>(wv);
                        sw2_vec = _mm256_add_epi64(sw2_vec, _mm256_mul_epi32(wv, wv));
                        sw2_vec = _mm256_add_epi64(sw2_vec, _mm256_mul_epi32(w_odd, w_odd));
                    }
                }
                px_cov[px] += (SX as i32 - unsafe { hsum_epi32(zcnt_vec) }) as u16;
                px_w[px] += unsafe { hsum_epi64(_mm256_add_epi64(sw_lo, sw_hi)) };
                px_w2[px] += (unsafe { hsum_epi64(sw2_vec) } as u64) as f64;
            }
        }
    }
    _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn accum_subrow_i32_avx2<const SX: usize>(
    buf: &[i32],
    wind: i32,
    px_cov: &mut [u16],
    px_w: &mut [i64],
    px_w2: &mut [f64],
    even_odd: bool,
    safe_i32_sw: bool,
) -> i32 {
    use std::arch::x86_64::*;
    let w = px_cov.len();
    assert!(buf.len() >= w * SX);
    let zero = _mm256_setzero_si256();
    let ones = _mm256_set1_epi32(1);
    let mut wind_vec = _mm256_set1_epi32(wind);
    let n8 = SX / 8;

    if even_odd {
        for px in 0..w {
            let base = unsafe { buf.as_ptr().add(px * SX) };
            let mut any = zero;
            for v in 0..n8 {
                any = _mm256_or_si256(any, unsafe { _mm256_loadu_si256(base.add(v * 8) as *const __m256i) });
            }
            if _mm256_testz_si256(any, any) != 0 {
                let cur = _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec));
                if (cur & 1) != 0 {
                    px_cov[px] += SX as u16;
                }
            } else {
                let mut cnt_vec = zero;
                for v in 0..n8 {
                    let d = unsafe { _mm256_loadu_si256(base.add(v * 8) as *const __m256i) };
                    let s1 = _mm256_add_epi32(d, _mm256_slli_si256::<4>(d));
                    let s2 = _mm256_add_epi32(s1, _mm256_slli_si256::<8>(s1));
                    let c = _mm256_permute2x128_si256::<0x08>(_mm256_shuffle_epi32::<0xFF>(s2), zero);
                    let wv = _mm256_add_epi32(_mm256_add_epi32(s2, c), wind_vec);
                    let whi = _mm256_shuffle_epi32::<0xFF>(wv);
                    wind_vec = _mm256_permute2x128_si256::<0x11>(whi, whi);
                    cnt_vec = _mm256_add_epi32(cnt_vec, _mm256_and_si256(wv, ones));
                }
                px_cov[px] += unsafe { hsum_epi32(cnt_vec) } as u16;
            }
        }
        return _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec));
    }

    assert!(px_w.len() >= w && px_w2.len() >= w);
    if safe_i32_sw {
        for px in 0..w {
            let base = unsafe { buf.as_ptr().add(px * SX) };
            let mut any = zero;
            for v in 0..n8 {
                any = _mm256_or_si256(any, unsafe { _mm256_loadu_si256(base.add(v * 8) as *const __m256i) });
            }
            if _mm256_testz_si256(any, any) != 0 {
                let cur = _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec));
                if cur != 0 {
                    px_cov[px] += SX as u16;
                    px_w[px] += cur as i64 * SX as i64;
                    let wf = cur as f64;
                    px_w2[px] += wf * wf * SX as f64;
                }
            } else {
                let mut zcnt_vec = zero;
                let mut sw_vec = zero;
                let mut sw2_vec = zero;
                for v in 0..n8 {
                    let d = unsafe { _mm256_loadu_si256(base.add(v * 8) as *const __m256i) };
                    let s1 = _mm256_add_epi32(d, _mm256_slli_si256::<4>(d));
                    let s2 = _mm256_add_epi32(s1, _mm256_slli_si256::<8>(s1));
                    let c = _mm256_permute2x128_si256::<0x08>(_mm256_shuffle_epi32::<0xFF>(s2), zero);
                    let wv = _mm256_add_epi32(_mm256_add_epi32(s2, c), wind_vec);
                    let whi = _mm256_shuffle_epi32::<0xFF>(wv);
                    wind_vec = _mm256_permute2x128_si256::<0x11>(whi, whi);
                    zcnt_vec = _mm256_sub_epi32(zcnt_vec, _mm256_cmpeq_epi32(wv, zero));
                    sw_vec = _mm256_add_epi32(sw_vec, wv);
                    let w_odd = _mm256_srli_epi64::<32>(wv);
                    sw2_vec = _mm256_add_epi64(sw2_vec, _mm256_mul_epi32(wv, wv));
                    sw2_vec = _mm256_add_epi64(sw2_vec, _mm256_mul_epi32(w_odd, w_odd));
                }
                px_cov[px] += (SX as i32 - unsafe { hsum_epi32(zcnt_vec) }) as u16;
                px_w[px] += unsafe { hsum_epi32(sw_vec) } as i64;
                px_w2[px] += (unsafe { hsum_epi64(sw2_vec) } as u64) as f64;
            }
        }
    } else {
        for px in 0..w {
            let base = unsafe { buf.as_ptr().add(px * SX) };
            let mut any = zero;
            for v in 0..n8 {
                any = _mm256_or_si256(any, unsafe { _mm256_loadu_si256(base.add(v * 8) as *const __m256i) });
            }
            if _mm256_testz_si256(any, any) != 0 {
                let cur = _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec));
                if cur != 0 {
                    px_cov[px] += SX as u16;
                    px_w[px] += cur as i64 * SX as i64;
                    let wf = cur as f64;
                    px_w2[px] += wf * wf * SX as f64;
                }
            } else {
                let mut zcnt_vec = zero;
                let mut sw_lo = zero;
                let mut sw_hi = zero;
                let mut sw2_vec = zero;
                for v in 0..n8 {
                    let d = unsafe { _mm256_loadu_si256(base.add(v * 8) as *const __m256i) };
                    let s1 = _mm256_add_epi32(d, _mm256_slli_si256::<4>(d));
                    let s2 = _mm256_add_epi32(s1, _mm256_slli_si256::<8>(s1));
                    let c = _mm256_permute2x128_si256::<0x08>(_mm256_shuffle_epi32::<0xFF>(s2), zero);
                    let wv = _mm256_add_epi32(_mm256_add_epi32(s2, c), wind_vec);
                    let whi = _mm256_shuffle_epi32::<0xFF>(wv);
                    wind_vec = _mm256_permute2x128_si256::<0x11>(whi, whi);
                    zcnt_vec = _mm256_sub_epi32(zcnt_vec, _mm256_cmpeq_epi32(wv, zero));
                    sw_lo = _mm256_add_epi64(sw_lo, _mm256_cvtepi32_epi64(_mm256_castsi256_si128(wv)));
                    sw_hi = _mm256_add_epi64(sw_hi, _mm256_cvtepi32_epi64(_mm256_extracti128_si256::<1>(wv)));
                    let w_odd = _mm256_srli_epi64::<32>(wv);
                    sw2_vec = _mm256_add_epi64(sw2_vec, _mm256_mul_epi32(wv, wv));
                    sw2_vec = _mm256_add_epi64(sw2_vec, _mm256_mul_epi32(w_odd, w_odd));
                }
                px_cov[px] += (SX as i32 - unsafe { hsum_epi32(zcnt_vec) }) as u16;
                px_w[px] += unsafe { hsum_epi64(_mm256_add_epi64(sw_lo, sw_hi)) };
                px_w2[px] += (unsafe { hsum_epi64(sw2_vec) } as u64) as f64;
            }
        }
    }
    _mm_cvtsi128_si32(_mm256_castsi256_si128(wind_vec))
}

#[inline]
pub(super) fn accum_subrow_i8_scalar<const SX: usize>(
    buf: &[i8],
    mut wind: i32,
    px_cov: &mut [u16],
    px_w: &mut [i64],
    px_w2: &mut [f64],
    even_odd: bool,
    safe_u64_w2: bool,
) -> i32 {
    if even_odd {
        for (px, chunk) in buf.chunks_exact(SX).enumerate() {
            let mut any = 0i8;
            for &d in chunk {
                any |= d;
            }
            if any == 0 {
                if (wind & 1) != 0 {
                    px_cov[px] += SX as u16;
                }
            } else {
                let mut cnt = 0u16;
                for &d in chunk {
                    wind += d as i32;
                    cnt += (wind & 1) as u16;
                }
                px_cov[px] += cnt;
            }
        }
    } else if safe_u64_w2 {
        for (px, chunk) in buf.chunks_exact(SX).enumerate() {
            let mut any = 0i8;
            for &d in chunk {
                any |= d;
            }
            if any == 0 {
                if wind != 0 {
                    px_cov[px] += SX as u16;
                    px_w[px] += wind as i64 * SX as i64;
                    let wf = wind as f64;
                    px_w2[px] += wf * wf * SX as f64;
                }
            } else {
                let mut cnt = 0u16;
                let mut sw = 0i64;
                let mut sw2 = 0u64;
                for &d in chunk {
                    wind += d as i32;
                    cnt += (wind != 0) as u16;
                    let w64 = wind as i64;
                    sw += w64;
                    sw2 += (w64 * w64) as u64;
                }
                px_cov[px] += cnt;
                px_w[px] += sw;
                px_w2[px] += sw2 as f64;
            }
        }
    } else {
        for (px, chunk) in buf.chunks_exact(SX).enumerate() {
            let mut any = 0i8;
            for &d in chunk {
                any |= d;
            }
            if any == 0 {
                if wind != 0 {
                    px_cov[px] += SX as u16;
                    px_w[px] += wind as i64 * SX as i64;
                    let wf = wind as f64;
                    px_w2[px] += wf * wf * SX as f64;
                }
            } else {
                let mut cnt = 0u16;
                let mut sw = 0i64;
                let mut sw2 = 0.0f64;
                for &d in chunk {
                    wind += d as i32;
                    cnt += (wind != 0) as u16;
                    sw += wind as i64;
                    let wf = wind as f64;
                    sw2 += wf * wf;
                }
                px_cov[px] += cnt;
                px_w[px] += sw;
                px_w2[px] += sw2;
            }
        }
    }
    wind
}

#[inline]
pub(super) fn accum_subrow_i32_scalar<const SX: usize>(
    buf: &[i32],
    mut wind: i32,
    px_cov: &mut [u16],
    px_w: &mut [i64],
    px_w2: &mut [f64],
    even_odd: bool,
    safe_u64_w2: bool,
) -> i32 {
    if even_odd {
        for (px, chunk) in buf.chunks_exact(SX).enumerate() {
            let mut any = 0i32;
            for &d in chunk {
                any |= d;
            }
            if any == 0 {
                if (wind & 1) != 0 {
                    px_cov[px] += SX as u16;
                }
            } else {
                let mut cnt = 0u16;
                for &d in chunk {
                    wind += d;
                    cnt += (wind & 1) as u16;
                }
                px_cov[px] += cnt;
            }
        }
    } else if safe_u64_w2 {
        for (px, chunk) in buf.chunks_exact(SX).enumerate() {
            let mut any = 0i32;
            for &d in chunk {
                any |= d;
            }
            if any == 0 {
                if wind != 0 {
                    px_cov[px] += SX as u16;
                    px_w[px] += wind as i64 * SX as i64;
                    let wf = wind as f64;
                    px_w2[px] += wf * wf * SX as f64;
                }
            } else {
                let mut cnt = 0u16;
                let mut sw = 0i64;
                let mut sw2 = 0u64;
                for &d in chunk {
                    wind += d;
                    cnt += (wind != 0) as u16;
                    let w64 = wind as i64;
                    sw += w64;
                    sw2 += (w64 * w64) as u64;
                }
                px_cov[px] += cnt;
                px_w[px] += sw;
                px_w2[px] += sw2 as f64;
            }
        }
    } else {
        for (px, chunk) in buf.chunks_exact(SX).enumerate() {
            let mut any = 0i32;
            for &d in chunk {
                any |= d;
            }
            if any == 0 {
                if wind != 0 {
                    px_cov[px] += SX as u16;
                    px_w[px] += wind as i64 * SX as i64;
                    let wf = wind as f64;
                    px_w2[px] += wf * wf * SX as f64;
                }
            } else {
                let mut cnt = 0u16;
                let mut sw = 0i64;
                let mut sw2 = 0.0f64;
                for &d in chunk {
                    wind += d;
                    cnt += (wind != 0) as u16;
                    sw += wind as i64;
                    let wf = wind as f64;
                    sw2 += wf * wf;
                }
                px_cov[px] += cnt;
                px_w[px] += sw;
                px_w2[px] += sw2;
            }
        }
    }
    wind
}

/// Paints the chains `a..b` of [`Scratch::part`], on which nothing else in the row bears.
fn group(cx: &Ctx, ws: &mut Scratch, heights: &mut Heights, y: f64, a: usize, b: usize) {
    let yn = y + 1.0;
    heights.restart(b - a);
    if !ws.part[a..b].iter().all(|s| heights.add(s.top, y, yn) && heights.add(s.bot, y, yn)) {
        uniform(cx, ws, y, a, b, dense_bands(b - a));
        return;
    }
    // How often chains that cross inside a band may be swept again in its halves.
    let levels = match b - a {
        0..=64 => 3,
        65..=4096 => 2,
        4097..=65536 => 1,
        _ => 0,
    };
    // Between two of these heights the set of chains is constant and the sweep is exact (as
    // long as they do not cross).
    let mut ya = y;
    for &e in &heights.y[..heights.n] {
        if e - ya > 1e-9 {
            band(cx, ws, a, b, ya, e, levels, false);
            ya = e;
        }
    }
    if yn > ya {
        band(cx, ws, a, b, ya, yn, levels, false);
    }
}

/// Samples the chains `a..b` of [`Scratch::part`] on `nb` bands of the same height.
fn uniform(cx: &Ctx, ws: &mut Scratch, y: f64, a: usize, b: usize, nb: u32) {
    let h = 1.0 / nb as f64;
    for sb in 0..nb {
        let ya = y + sb as f64 * h;
        let yb = if sb + 1 == nb { y + 1.0 } else { y + (sb + 1) as f64 * h };
        band(cx, ws, a, b, ya, yb, 0, true);
    }
}

/// Sort key of the chain `i` of `strips` in the band `ya..yb`: its mean x there, then its position
/// and its direction. With `check`, where it is at both ends of the band is noted too.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn key_of(cx: &Ctx, strips: &mut [Strip], verts: &[[f64; 2]], xt: &mut [f64], xb: &mut [f64], i: usize, ya: f64, yb: f64, check: bool) -> u64 {
    let cx0 = cx.clip.x0 as f64;
    let wf = cx.clip.width() as f64;
    let s = &mut strips[i];
    while s.v0 + 2 < s.v1 && verts[s.v0 as usize + 1][1] <= ya {
        s.v0 += 1;
    }
    let v = &verts[s.v0 as usize..s.v1 as usize];
    let (first, last) = (v[0], v[v.len() - 1]);
    let (t, b) = (greater(ya, s.top), lesser(yb, s.bot));
    let mut j = 0;
    let x = if v[1][1] >= b {
        x_at(first, v[1], 0.5 * (t + b))
    } else {
        let mut sum = 0.0;
        let mut xa = if first[1] < t { x_at(first, v[1], t) } else { first[0] };
        let mut y = t;
        loop {
            let (p0, p1) = (v[j], v[j + 1]);
            if p1[1] >= b {
                sum += (xa + x_at(p0, p1, b)) * (b - y);
                break;
            }
            sum += (xa + p1[0]) * (p1[1] - y);
            xa = p1[0];
            y = p1[1];
            if j + 2 >= v.len() {
                break;
            }
            j += 1;
        }
        if b > t { 0.5 * sum / (b - t) } else { xa }
    } - cx0;
    let k = ((x.clamp(-1.0, wf + 1.0) + 1.0) * cx.scale) as u64;
    if check {
        let at_t = if s.top >= ya { first[0] } else { x_at(first, v[1], ya) };
        let at_b = if s.bot <= yb {
            last[0]
        } else {
            while j + 2 < v.len() && v[j + 1][1] < yb {
                j += 1;
            }
            x_at(v[j], v[j + 1], yb)
        };
        xt[i] = (at_t - cx0).clamp(-1.0, wf + 1.0);
        xb[i] = (at_b - cx0).clamp(-1.0, wf + 1.0);
    }
    (k << 32) | (i as u64) << 1 | (s.id & 1) as u64
}

/// Adds the area to the right of a chain inside the band `ya..yb`, times `sign`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn lay(acc: &mut [f64], touched: &mut [u64], v: &[[f64; 2]], s: &Strip, cx0: f64, wf: f64, ya: f64, yb: f64, sign: f64, renorm: bool) {
    let mut line = |xa: f64, xb: f64, d: f64| {
        if let Some((a, b)) = acc_line(acc, wf, xa, xb, d) {
            mark(touched, a, b);
        }
    };
    if renorm {
        if s.top > ya {
            let x = v[0][0] - cx0;
            line(x, x, (s.top - ya) * sign);
        }
        if s.bot < yb {
            let x = v[v.len() - 1][0] - cx0;
            line(x, x, (yb - s.bot) * sign);
        }
    }
    for p in v.windows(2) {
        let (p0, p1) = (p[0], p[1]);
        if p0[1] >= yb {
            break;
        }
        if p1[1] > p0[1] && p1[1] > ya {
            let (mut x0, mut y0, mut x1, mut y1) = (p0[0], p0[1], p1[0], p1[1]);
            if y0 < ya {
                x0 = x_at(p0, p1, ya);
                y0 = ya;
            }
            if y1 > yb {
                x1 = x_at(p0, p1, yb);
                y1 = yb;
            }
            line(x0 - cx0, x1 - cx0, (y1 - y0) * sign);
        }
    }
}

/// Whether, taken in the order of `keys`, some chain lies to the left of one before it at an end
/// of the band: they cross.
#[inline]
fn tangled(keys: &[u64], xt: &[f64], xb: &[f64], eps: f64) -> bool {
    let (mut pt, mut pb) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for &k in keys {
        let i = (k as u32 >> 1) as usize;
        let (t, b) = (xt[i], xb[i]);
        if t < pt - eps || b < pb - eps {
            return true;
        }
        pt = greater(pt, t);
        pb = greater(pb, b);
    }
    false
}

/// Sweeps the chains `a..b` of [`Scratch::part`] in the band `ya..yb`.
#[allow(clippy::too_many_arguments)]
fn band(cx: &Ctx, ws: &mut Scratch, a: usize, b: usize, ya: f64, yb: f64, levels: u32, renorm: bool) {
    let ym = 0.5 * (ya + yb);
    let check = levels > 0 && yb - ya > 1e-6;
    let Scratch { keys, part, verts, xt, xb, .. } = ws;
    let strips = &mut part[a..b];
    if check && xt.len() < strips.len() {
        xt.resize(strips.len(), 0.0);
        xb.resize(strips.len(), 0.0);
    }
    keys.clear();
    for i in 0..strips.len() {
        if strips[i].top < ym && strips[i].bot > ym {
            keys.push(key_of(cx, strips, verts, xt, xb, i, ya, yb, check));
        }
    }
    sweep(cx, ws, a, b, 0, ya, yb, levels, renorm, 0);
}

/// Sweeps, in the band `ya..yb`, the chains whose keys are `ws.keys[from..]`, to the left of which
/// the winding number is `wind`. They are sorted by their mean x there and the winding number is
/// tracked from left to right; the chains at which the fill rule flips bound the filled region and
/// the area to their right is accumulated analytically.
#[allow(clippy::too_many_arguments)]
fn sweep(cx: &Ctx, ws: &mut Scratch, a: usize, b: usize, from: usize, ya: f64, yb: f64, levels: u32, renorm: bool, mut wind: i32) {
    if from == 0 {
        sort_keys(&mut ws.keys, &mut ws.keys_tmp);
    } else {
        sort_some(&mut ws.keys[from..]);
    }
    if levels > 0 && yb - ya > 1e-6 && tangled(&ws.keys[from..], &ws.xt, &ws.xb, 2.0 / cx.scale) {
        return knots(cx, ws, a, b, from, ya, yb, levels, renorm, wind);
    }
    let (cx0, wf) = (cx.clip.x0 as f64, cx.clip.width() as f64);
    let Scratch { keys, part, verts, acc, touched, .. } = ws;
    let strips = &part[a..b];
    for &k in keys[from..].iter() {
        let d = 1 - 2 * (k & 1) as i32;
        let (i0, i1) = (cx.inside(wind), cx.inside(wind + d));
        wind += d;
        if i0 == i1 {
            continue;
        }
        let s = &strips[(k as u32 >> 1) as usize];
        lay(acc, touched, &verts[s.v0 as usize..s.v1 as usize], s, cx0, wf, ya, yb, if i1 { 1.0 } else { -1.0 }, renorm);
    }
}

/// The top bit of a sort key, which the keys themselves leave free: set on the first chain of a lot.
const LOT: u64 = 1 << 63;

/// [`sweep`] for sorted chains some of which cross. They are taken in lots: one ends where
/// everything so far lies, all along the band, to the left of all the rest. A lot whose chains
/// cross is swept again in each half of the band; the others are swept as they are.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn knots(cx: &Ctx, ws: &mut Scratch, a: usize, b: usize, from: usize, ya: f64, yb: f64, levels: u32, renorm: bool, mut wind: i32) {
    let (cx0, wf) = (cx.clip.x0 as f64, cx.clip.width() as f64);
    let eps = 2.0 / cx.scale;
    let end = ws.keys.len();
    {
        let Scratch { keys, part, verts, hull, lows, .. } = ws;
        let strips = &part[a..b];
        if hull.len() < strips.len() {
            hull.resize(strips.len(), [0.0; 2]);
        }
        lows.clear();
        lows.resize(end - from, 0.0);
        let mut low = f64::INFINITY;
        for (k, l) in keys[from..].iter().zip(lows.iter_mut()).rev() {
            let i = (*k as u32 >> 1) as usize;
            let s = &strips[i];
            hull[i] = extent(&verts[s.v0 as usize..s.v1 as usize], greater(ya, s.top), yb);
            low = lesser(low, hull[i][0]);
            *l = low;
        }
        let mut reach = f64::NEG_INFINITY;
        let mut last = u64::MAX;
        for (k, &low) in keys[from..].iter_mut().zip(lows.iter()) {
            // Chains at the same place in the order stay together.
            let x = *k >> 32;
            if x != last && reach <= low {
                *k |= LOT;
            }
            last = x;
            reach = greater(reach, hull[(*k as u32 >> 1) as usize][1]);
        }
    }
    let ym = 0.5 * (ya + yb);
    let mut p = from;
    while p < end {
        let mut q = p + 1;
        while q < end && ws.keys[q] & LOT == 0 {
            q += 1;
        }
        if q > p + 1 && tangled(&ws.keys[p..q], &ws.xt, &ws.xb, eps) && idle(cx, &ws.keys[p..q], wind) {
            // However these cross, nothing starts or ends at any of them.
            for j in p..q {
                wind += 1 - 2 * (ws.keys[j] & 1) as i32;
            }
        } else if q > p + 1 && tangled(&ws.keys[p..q], &ws.xt, &ws.xb, eps) {
            for (ta, tb) in [(ya, ym), (ym, yb)] {
                let tm = 0.5 * (ta + tb);
                let check = levels > 1 && tb - ta > 1e-6;
                let Scratch { keys, part, verts, xt, xb, .. } = ws;
                let strips = &mut part[a..b];
                for j in p..q {
                    let i = (keys[j] as u32 >> 1) as usize;
                    if strips[i].top < tm && strips[i].bot > tm {
                        let key = key_of(cx, strips, verts, xt, xb, i, ta, tb, check);
                        keys.push(key);
                    }
                }
                sweep(cx, ws, a, b, end, ta, tb, levels - 1, renorm, wind);
                ws.keys.truncate(end);
            }
            for j in p..q {
                wind += 1 - 2 * (ws.keys[j] & 1) as i32;
            }
        } else {
            let Scratch { keys, part, verts, acc, touched, .. } = ws;
            let strips = &part[a..b];
            for &k in keys[p..q].iter() {
                let d = 1 - 2 * (k & 1) as i32;
                let (i0, i1) = (cx.inside(wind), cx.inside(wind + d));
                wind += d;
                if i0 != i1 {
                    let s = &strips[(k as u32 >> 1) as usize];
                    lay(acc, touched, &verts[s.v0 as usize..s.v1 as usize], s, cx0, wf, ya, yb, if i1 { 1.0 } else { -1.0 }, renorm);
                }
            }
        }
        p = q;
    }
}

/// Whether the chains of `keys`, to the left of which the winding number is `wind`, bound nothing
/// in whatever order they come: every winding number that some of them can add up to is on the
/// same side of the fill rule.
#[inline]
fn idle(cx: &Ctx, keys: &[u64], wind: i32) -> bool {
    let up = keys.iter().filter(|&&k| k & 1 == 1).count() as i32;
    let down = keys.len() as i32 - up;
    let first = cx.inside(wind - up);
    (wind - up + 1..=wind + down).all(|w| cx.inside(w) == first)
}

/// Sorts the keys of a few chains.
fn sort_some(keys: &mut [u64]) {
    if keys.len() > 24 {
        return keys.sort_unstable();
    }
    for i in 1..keys.len() {
        let k = keys[i];
        let mut j = i;
        while j > 0 && keys[j - 1] > k {
            keys[j] = keys[j - 1];
            j -= 1;
        }
        keys[j] = k;
    }
}

/// Sorts packed keys: insertion sort for short lists, pattern-defeating
/// quicksort for medium ones and a radix sort on the x part for long ones.
pub(super) fn sort_keys(keys: &mut Vec<u64>, tmp: &mut Vec<u64>) {
    let n = keys.len();
    if n <= 24 {
        for i in 1..n {
            let k = keys[i];
            let mut j = i;
            while j > 0 && keys[j - 1] > k {
                keys[j] = keys[j - 1];
                j -= 1;
            }
            keys[j] = k;
        }
        return;
    }
    if n < 2048 {
        keys.sort_unstable();
        return;
    }
    let mut hist = [[0u32; 2048]; 3];
    for &k in keys.iter() {
        let v = (k >> 32) as usize;
        hist[0][v & 2047] += 1;
        hist[1][(v >> 11) & 2047] += 1;
        hist[2][(v >> 22) & 2047] += 1;
    }
    tmp.clear();
    tmp.resize(n, 0);
    let mut src_is_keys = true;
    for pass in 0..3 {
        let h = &mut hist[pass];
        if h.iter().any(|&c| c as usize == n) {
            continue;
        }
        let mut sum = 0u32;
        for c in h.iter_mut() {
            let v = *c;
            *c = sum;
            sum += v;
        }
        let sh = 32 + 11 * pass as u32;
        let (src, dst): (&[u64], &mut [u64]) = if src_is_keys { (&keys[..], &mut tmp[..]) } else { (&tmp[..], &mut keys[..]) };
        for &k in src {
            let d = ((k >> sh) & 2047) as usize;
            dst[h[d] as usize] = k;
            h[d] += 1;
        }
        src_is_keys = !src_is_keys;
    }
    if !src_is_keys {
        std::mem::swap(keys, tmp);
    }
}
