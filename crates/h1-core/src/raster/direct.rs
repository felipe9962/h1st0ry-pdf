//! The direct routes: a row whose chains can be shown not to cross is painted from left to right in
//! one pass, without cutting it into bands.

use super::area::{acc_line, acc_piece, cell, greater, lesser, x_at};
use super::sweep::{Ctx, Cut, FEW, Live, Scratch, slope};
use crate::cov::Cov;

/// Chains that cross by no more than this (in pixels) count as touching.
const TOUCH: f64 = 1e-9;

/// Fills `ws.order` with the cuts by mean x. True if that is the order they already have.
pub(super) fn sort_cuts(ws: &mut Scratch) -> bool {
    let (cuts, order) = (&ws.cuts[..], &mut ws.order);
    order.clear();
    order.extend(0..cuts.len() as u32);
    if cuts.is_sorted_by(|a, b| a.mean <= b.mean) {
        return true;
    }
    if cuts.len() <= FEW {
        for i in 1..order.len() {
            let k = order[i];
            let mean = cuts[k as usize].mean;
            let mut j = i;
            while j > 0 && cuts[order[j - 1] as usize].mean > mean {
                order[j] = order[j - 1];
                j -= 1;
            }
            order[j] = k;
        }
    } else {
        order.sort_by(|&a, &b| cuts[a as usize].mean.total_cmp(&cuts[b as usize].mean));
    }
    false
}

/// Paints one row from left to right.
struct Brush<'a> {
    out: &'a mut Cov,
    /// Changes of coverage from pixel to pixel; zero except for pixels `lo..=hi` and the one after.
    acc: &'a mut [f64],
    /// First pixel of the row and its width.
    x0: i32,
    w: usize,
    wf: f64,
    /// Pixels before this one are done; the coverage so far is `c`.
    x: usize,
    c: f64,
    /// Pixels whose changes are not painted yet; none if `lo > hi`.
    lo: usize,
    hi: usize,
}

impl<'a> Brush<'a> {
    #[inline(always)]
    fn new(cx: &Ctx, acc: &'a mut [f64], out: &'a mut Cov) -> Brush<'a> {
        let w = cx.clip.width() as usize;
        Brush { out, acc: &mut acc[..w + 3], x0: cx.clip.x0, w, wf: w as f64, x: 0, c: 0.0, lo: usize::MAX, hi: 0 }
    }

    /// Adds the area between a cut of [`Ctx::pts`] and the right edge, times `sign`. If the region
    /// to the left of the cut has the same coverage all along the row, `left` tells it. False if the
    /// cut reaches back into what is painted already.
    #[inline(always)]
    fn add(&mut self, pts: &[[f64; 2]], s: &Cut, sign: f64, left: Option<f64>) -> bool {
        let x0 = self.x0 as f64;
        let (lo, hi) = (s.lo - x0, s.hi - x0);
        if lo >= self.wf {
            return true;
        }
        let first = cell(greater(lo, 0.0));
        let last = cell(greater(lesser(hi, self.wf), 0.0));
        if self.lo <= self.hi && first <= self.hi {
            if first < self.x {
                return false;
            }
            self.lo = self.lo.min(first);
            self.hi = self.hi.max(last);
        } else {
            self.flush();
            if first < self.x {
                return false;
            }
            if let Some(c) = left {
                // Rounding errors do not travel along the row.
                self.c = c;
            }
            if first > self.x {
                self.out.push_const(self.x0 + self.x as i32, self.x0 + first as i32, self.c.clamp(0.0, 1.0) as f32);
                self.x = first;
            }
            (self.lo, self.hi) = (first, last);
        }
        let h = (s.b - s.t) * sign;
        if first == last && lo >= 0.0 && hi <= self.wf {
            let r = (s.mean - x0 - first as f64) * h;
            let a = &mut self.acc[first..first + 2];
            a[0] += h - r;
            a[1] += r;
        } else {
            self.add_wide(pts, s, sign, lo >= 0.0 && hi <= self.wf);
        }
        true
    }

    /// A cut that spans several columns or, unless `inside`, may leave the row.
    #[inline]
    fn add_wide(&mut self, pts: &[[f64; 2]], s: &Cut, sign: f64, inside: bool) {
        let x0 = self.x0 as f64;
        let mut line = |xa: f64, xb: f64, h: f64| {
            if inside {
                acc_piece(self.acc, xa - x0, xb - x0, h);
            } else {
                acc_line(self.acc, self.wf, xa - x0, xb - x0, h);
            }
        };
        let (mut x, mut y) = (s.xt, s.t);
        for q in s.inner(pts) {
            line(x, q[0], (q[1] - y) * sign);
            [x, y] = *q;
        }
        line(x, s.xb, (s.b - y) * sign);
    }

    /// Paints the pending pixels.
    #[inline(always)]
    fn flush(&mut self) {
        if self.lo > self.hi {
            return;
        }
        let end = (self.hi + 1).min(self.w);
        self.c = self.out.push_deltas(self.x0 + self.lo as i32, &mut self.acc[self.lo..end], self.c);
        // Beyond the last pixel at most two cells are left over.
        for d in &mut self.acc[end..=self.hi + 1] {
            self.c += std::mem::take(d);
        }
        self.x = self.hi + 1;
        (self.lo, self.hi) = (usize::MAX, 0);
    }

    /// Paints the rest of the row.
    #[inline(always)]
    fn finish(mut self) {
        self.flush();
        if self.x < self.w {
            self.out.push_const(self.x0 + self.x as i32, self.x0 + self.w as i32, self.c.clamp(0.0, 1.0) as f32);
        }
    }

    /// Leaves the row half painted but the accumulator clean.
    #[cold]
    fn abandon(self) {
        if self.lo <= self.hi {
            self.acc[self.lo..=self.hi + 1].fill(0.0);
        }
    }
}

/// Paints a row in which no chain starts or ends (at its bottom neither), taking the live chains for
/// ordered from left to right, and moves them on to the next row. Returns the height down to which
/// all of them are vertical lines, `-inf` if one is not, or `None` if two seem to cross; then the
/// row is left partly built and the live chains as they were.
pub(super) fn glide(cx: &Ctx, ws: &mut Scratch, y: f64) -> Option<f64> {
    let Scratch { acc, live, live_tmp, out, .. } = ws;
    let (pts, yn) = (cx.pts, y + 1.0);
    let right = cx.clip.x1 as f64;
    let mask = cx.mask();
    let mut brush = Brush::new(cx, acc, out);
    let mut wind = 0;
    let mut same = f64::INFINITY;
    // The last cut: none reaches further right than it does.
    let mut last: Option<Cut> = None;
    live_tmp.clear();
    live_tmp.reserve(live.len());
    for l in live.iter() {
        let mut l = *l;
        let (s, vertical) = l.cut(pts, y, yn);
        same = lesser(same, vertical);
        if let Some(a) = &last
            && s.lo < a.hi
        {
            // In order at both ends of the row, and reaching no less far either way. Two that
            // bend in the row may be so and cross twice in between: those are looked at all along.
            let ordered = a.xt <= s.xt + TOUCH && a.xb <= s.xb + TOUCH && a.lo <= s.lo + TOUCH && a.hi <= s.hi + TOUCH;
            if !(ordered && (a.straight() && s.straight() || apart(pts, a, &s))) {
                brush.abandon();
                return None;
            }
        }
        last = Some(s);
        live_tmp.push(l);
        let i0 = wind & mask != 0;
        wind += s.dir();
        let i1 = wind & mask != 0;
        if i0 != i1 && s.lo < right && !brush.add(pts, &s, if i1 { 1.0 } else { -1.0 }, Some(i0 as u8 as f64)) {
            brush.abandon();
            return None;
        }
    }
    brush.finish();
    std::mem::swap(live, live_tmp);
    Some(same)
}

/// Winding number to the left of the sweep as a function of height inside the row.
struct Winds {
    n: usize,
    /// `w[i]` holds from `y[i]` down to `y[i + 1]`.
    y: [f64; Winds::MAX + 1],
    w: [i32; Winds::MAX],
}

impl Winds {
    const MAX: usize = 14;

    fn new(y: f64) -> Winds {
        let mut s = Winds { n: 1, y: [0.0; Winds::MAX + 1], w: [0; Winds::MAX] };
        s.y[0] = y;
        s.y[1] = y + 1.0;
        s
    }

    /// Adds `d` between `t` and `b`. Returns the winding number there before, unless it was not
    /// the same all the way or there are too many steps.
    #[inline]
    fn add(&mut self, t: f64, b: f64, d: i32) -> Option<i32> {
        if self.n == 1 && t <= self.y[0] && b >= self.y[1] {
            self.w[0] += d;
            return Some(self.w[0] - d);
        }
        self.add_part(t, b, d)
    }

    fn add_part(&mut self, t: f64, b: f64, d: i32) -> Option<i32> {
        if self.n + 2 > Winds::MAX {
            return None;
        }
        let i = self.split(t);
        let j = self.split(b);
        let w = self.w[i];
        if self.w[i..j].iter().any(|&v| v != w) {
            return None;
        }
        self.w[i..j].fill(w + d);
        // Join equal neighbours again.
        let mut k = 0;
        for i in 1..self.n {
            if self.w[i] != self.w[k] {
                k += 1;
                self.w[k] = self.w[i];
                self.y[k] = self.y[i];
            }
        }
        self.y[k + 1] = self.y[self.n];
        self.n = k + 1;
        Some(w)
    }

    /// Makes `y` a boundary and returns the index of the step that starts there.
    fn split(&mut self, y: f64) -> usize {
        let i = self.y[..=self.n].iter().position(|&v| v >= y).unwrap_or(self.n);
        if self.y[i] != y && i > 0 {
            self.y.copy_within(i..=self.n, i + 1);
            self.w.copy_within(i - 1..self.n, i);
            self.y[i] = y;
            self.n += 1;
        }
        i
    }
}

/// x of a cut where it comes down to the height `y`, which is below its top.
fn x_above(pts: &[[f64; 2]], c: &Cut, y: f64) -> f64 {
    if c.straight() {
        return c.xt + (y - c.t) * c.slope;
    }
    let v = c.inner(pts);
    let k = v.partition_point(|p| p[1] < y);
    let p = if k == 0 { [c.xt, c.t] } else { v[k - 1] };
    let q = if k == v.len() { [c.xb, c.b] } else { v[k] };
    x_at(p, q, y)
}

/// x of a cut where it goes on down from the height `y`, which is above its bottom. That is not
/// where it comes down to that height if it runs level there.
fn x_below(pts: &[[f64; 2]], c: &Cut, y: f64) -> f64 {
    if c.straight() {
        return c.xt + (y - c.t) * c.slope;
    }
    let v = c.inner(pts);
    let k = v.partition_point(|p| p[1] <= y);
    let p = if k == 0 { [c.xt, c.t] } else { v[k - 1] };
    let q = if k == v.len() { [c.xb, c.b] } else { v[k] };
    x_at(p, q, y)
}

/// Whether `a` lies to the left of `c` wherever both exist.
fn apart(pts: &[[f64; 2]], a: &Cut, c: &Cut) -> bool {
    let (t, b) = (greater(a.t, c.t), lesser(a.b, c.b));
    let above = |y: f64| x_above(pts, a, y) <= x_above(pts, c, y) + TOUCH;
    let below = |y: f64| x_below(pts, a, y) <= x_below(pts, c, y) + TOUCH;
    // Both are straight between consecutive vertices of either, and at a vertex either may run
    // level: there it is looked at on both sides.
    below(t) && above(b) && [a, c].iter().all(|s| s.inner(pts).iter().all(|v| v[1] <= t || v[1] >= b || above(v[1]) && below(v[1])))
}

/// Paints the row from its cuts in one pass from left to right. That is exact when they do not
/// cross and the winding number to the left of each is the same all along it; returns false if
/// that cannot be shown, leaving a partly built row behind.
pub(super) fn direct(cx: &Ctx, ws: &mut Scratch, y: f64) -> bool {
    let Scratch { acc, cuts, order, out, .. } = ws;
    let cuts = &cuts[..];
    let mut brush = Brush::new(cx, acc, out);
    let mut winds = Winds::new(y);
    let xr = cx.clip.x1 as f64;
    // Right end of everything seen.
    let mut right = f64::NEG_INFINITY;
    let mut tests = 4 * cuts.len();
    for (n, &i) in order.iter().enumerate() {
        let s = &cuts[i as usize];
        let mut ok = true;
        if s.lo < right {
            // Compare with every earlier cut that is not clearly on the left.
            for &j in order[..n].iter().rev() {
                let a = &cuts[j as usize];
                if a.hi > s.lo && a.t < s.b && a.b > s.t && (tests == 0 || !apart(cx.pts, a, s)) {
                    ok = false;
                    break;
                }
                tests = tests.saturating_sub(1);
            }
        }
        right = greater(right, s.hi);
        let d = s.dir();
        let left = if ok { winds.add(s.t, s.b, d) } else { None };
        let Some(left) = left else {
            brush.abandon();
            return false;
        };
        let (i0, i1) = (cx.inside(left), cx.inside(left + d));
        if i0 != i1 && s.lo < xr && !brush.add(cx.pts, s, if i1 { 1.0 } else { -1.0 }, None) {
            brush.abandon();
            return false;
        }
    }
    brush.finish();
    true
}

impl Live {
    /// The part of the chain in the row `y..yn`, below which it must go on. Moves it on to the next
    /// row. Also returns the height down to which it is vertical if it is so here.
    #[inline(always)]
    fn cut(&mut self, pts: &[[f64; 2]], y: f64, yn: f64) -> (Cut, f64) {
        let xt = self.x;
        let p0 = self.at - 1;
        if self.q[1] > yn {
            let xb = self.p[0] + (yn - self.p[1]) * self.slope;
            self.x = xb;
            let s = Cut {
                t: y,
                b: yn,
                xt,
                xb,
                slope: self.slope,
                lo: lesser(xt, xb),
                hi: greater(xt, xb),
                mean: 0.5 * (xt + xb),
                p0,
                p1: self.at,
                id: self.id,
            };
            return (s, if xt == xb { self.q[1] } else { f64::NEG_INFINITY });
        }
        let (mut lo, mut hi, mut sum) = (xt, xt, 0.0);
        let mut v = [xt, y];
        let mut p;
        let (mut q, mut at) = (self.q, self.at as usize);
        let xb;
        loop {
            // The segment p..q ends in this row.
            sum += (v[0] + q[0]) * (q[1] - v[1]);
            lo = lesser(lo, q[0]);
            hi = greater(hi, q[0]);
            v = q;
            p = q;
            at += 1;
            q = pts[at];
            if p[1] == yn {
                // Horizontal stretches along the bottom of the row belong to neither row.
                xb = p[0];
                self.at = at as u32 - 1;
                while q[1] <= yn {
                    p = q;
                    at += 1;
                    q = pts[at];
                }
                self.slope = slope(p, q);
                self.x = p[0];
                break;
            }
            if q[1] > yn {
                self.at = at as u32;
                self.slope = slope(p, q);
                xb = p[0] + (yn - p[1]) * self.slope;
                self.x = xb;
                sum += (v[0] + xb) * (yn - v[1]);
                lo = lesser(lo, xb);
                hi = greater(hi, xb);
                break;
            }
        }
        let p1 = self.at;
        (self.p, self.q, self.at) = (p, q, at as u32);
        (Cut { t: y, b: yn, xt, xb, slope: 0.0, lo, hi, mean: 0.5 * sum, p0, p1, id: self.id }, f64::NEG_INFINITY)
    }
}
