//! Stroking: turns a path, a line style and a matrix into filled outlines.
//!
//! The pen is a circle in user space, so the outline is built there and then
//! mapped to device space; non-uniform matrices give the elliptical pen for
//! free. A line is the union of one quad per segment, one wedge per join and
//! one polygon per cap. All of them share one orientation, so the edges
//! between neighbours cancel out and what is left is a single outline (two
//! for a closed line) that winds the same number of times around every
//! point. It is filled with the non-zero rule, which the rasteriser resolves
//! as a true union.

use std::cell::Cell;

use crate::cov::{Cov, Span};
use crate::geom::{IRect, Matrix, Point, Rect};
use crate::path::{Path, TOLERANCE, Verb};
use crate::raster::{FillRule, Raster};
use crate::sys::give_up;

#[cfg(test)]
mod reference;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Join {
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Debug)]
pub struct StrokeStyle {
    pub width: f64,
    pub cap: Cap,
    pub join: Join,
    pub miter_limit: f64,
    /// Shared so that saving the graphics state never copies it.
    pub dash: std::sync::Arc<[f64]>,
    pub dash_phase: f64,
    /// The shortest period of the dash pattern, in device pixels, that is drawn dash by dash: a
    /// finer one is drawn as the tone it averages to. Never less than [`FINEST_DASHES`], which is
    /// what it is unless the page has more dashes than can all be drawn.
    pub finest: f64,
}

impl Default for StrokeStyle {
    fn default() -> StrokeStyle {
        StrokeStyle { width: 1.0, cap: Cap::Butt, join: Join::Miter, miter_limit: 10.0, dash: std::sync::Arc::from([]), dash_phase: 0.0, finest: FINEST_DASHES }
    }
}

impl StrokeStyle {
    /// The length of the dash pattern before it begins again, in user space.
    pub fn dash_period(&self) -> f64 {
        let once: f64 = self.dash.iter().sum();
        if self.dash.len() % 2 == 1 { 2.0 * once } else { once }
    }

    /// How far apart the dashes of the pattern come on average, in user space: its period shared
    /// out among the dashes it has.
    pub fn dash_pitch(&self) -> f64 {
        let dashes = if self.dash.len() % 2 == 1 { self.dash.len() } else { self.dash.len() / 2 };
        self.dash_period() / dashes.max(1) as f64
    }
}

/// Dash patterns whose period is below this many device pixels are not
/// drawn dash by dash: the stroke is drawn solid and its coverage is scaled
/// by the inked fraction of the pattern, which is what such a line averages
/// to in every pixel.
pub const FINEST_DASHES: f64 = 1.0 / 32.0;

/// Gaps between round caps are filled in when that moves the edge of the line by less than this
/// many device pixels.
const SCALLOP: f64 = 1.0 / 256.0;

/// Round joins that reach no further than this many device pixels beyond their chord are drawn as
/// a point.
const FLAT_JOIN: f64 = 1.0 / 1024.0;

/// Most dashes that are made at once. A path that takes more is stroked in parts of the page (see
/// [`stroke_parts`]); those of one pixel that still take more have the gaps after them filled in.
const MOST_DASHES: usize = 1 << 20;

/// Lines or dashes made between one look at the clock and the next (see [`give_up`]).
const ASK_LINES: u32 = 256;

#[derive(Default)]
struct Poly {
    pts: Vec<Point>,
    /// `smooth[i]`: vertex `i` lies inside a flattened curve.
    smooth: Vec<bool>,
    closed: bool,
    /// Direction used for caps when all points coincide.
    tangent: Point,
}

impl Poly {
    fn at(p: Point, tangent: Point) -> Poly {
        Poly { pts: vec![p], smooth: vec![false], closed: false, tangent }
    }

    /// Starts again as a line from `p`.
    fn restart(&mut self, p: Point, tangent: Point) {
        self.pts.clear();
        self.smooth.clear();
        self.push(p, false);
        self.closed = false;
        self.tangent = tangent;
    }

    fn push(&mut self, p: Point, smooth: bool) {
        self.pts.push(p);
        self.smooth.push(smooth);
    }
}

struct Ctx<'a> {
    r: &'a mut Raster,
    m: Matrix,
    hw: f64,
    /// Device pixels per user unit, where the pen is largest.
    scale: f64,
    cap: Cap,
    join: Join,
    miter_limit: f64,
    /// Arc step angle for the pen radius.
    step: f64,
    /// Corners of the visible area, if the pen is wide enough to cover it in one go.
    view: Option<[Point; 4]>,
    /// One piece of the line covers the whole visible area: nothing else matters.
    covered: bool,
    /// Points without repetitions, their smooth flags, and the direction and length of the
    /// segment after each.
    pts: Vec<Point>,
    smooth: Vec<bool>,
    dirs: Vec<(Point, f64)>,
    /// The outline on each side of the line, both in its direction.
    left: Vec<Point>,
    right: Vec<Point>,
    dev: Vec<[f64; 2]>,
}

#[inline]
fn sub(a: Point, b: Point) -> Point {
    Point::new(a.x - b.x, a.y - b.y)
}

#[inline]
fn add(a: Point, b: Point) -> Point {
    Point::new(a.x + b.x, a.y + b.y)
}

#[inline]
fn mul(a: Point, s: f64) -> Point {
    Point::new(a.x * s, a.y * s)
}

#[inline]
fn left(d: Point) -> Point {
    Point::new(-d.y, d.x)
}

/// Where `p` is seen from `a` looking along `d`: how far ahead and how far to the left.
#[inline]
fn place(p: Point, a: Point, d: Point) -> (f64, f64) {
    let v = sub(p, a);
    (v.x * d.x + v.y * d.y, d.x * v.y - d.y * v.x)
}

/// Pushes the interior points of an arc around `c` starting at offset `u0` and sweeping `sweep`
/// radians, in steps of at most `step`. The interior points sit slightly outside the circle so that
/// the polygon has the area of the sector (chords alone would lose a constant fraction of small
/// dots).
fn arc(out: &mut Vec<Point>, step: f64, c: Point, u0: Point, sweep: f64, min_steps: usize) {
    let n = ((sweep.abs() / step).ceil() as usize).max(min_steps).max(1);
    if n < 2 {
        return;
    }
    let th = sweep.abs() / n as f64;
    let ratio = th / th.sin();
    let k = if n == 2 { ratio } else { (-1.0 + (1.0 + (n - 2) as f64 * n as f64 * ratio).sqrt()) / (n - 2) as f64 };
    for i in 1..n {
        let a = sweep * i as f64 / n as f64;
        let (s, co) = a.sin_cos();
        out.push(Point::new(c.x + k * (u0.x * co - u0.y * s), c.y + k * (u0.x * s + u0.y * co)));
    }
}

impl Ctx<'_> {
    /// Paints a contour. All of them must run the same way around.
    fn emit<'p>(&mut self, pts: impl Iterator<Item = &'p Point>) {
        self.dev.clear();
        let m = self.m;
        self.dev.extend(pts.map(|q| {
            let d = m.apply(q.x, q.y);
            [d.x, d.y]
        }));
        self.r.polygon(&self.dev);
    }

    /// Both sides of the outline at vertex `v`, between the directions `d0` and `d1` of segments at
    /// least `len` long. The inner side passes through the vertex itself if `pivot` is set.
    fn corner(&mut self, v: Point, d0: Point, d1: Point, len: f64, smooth: bool, pivot: bool) {
        let cross = d0.x * d1.y - d0.y * d1.x;
        let dot = d0.x * d1.x + d0.y * d1.y;
        if cross.abs() < 1e-12 && dot > 0.0 {
            let n = mul(left(d1), self.hw);
            self.left.push(add(v, n));
            self.right.push(sub(v, n));
            return;
        }
        // The outer side is the one the line turns away from.
        let (sigma, outer, inner) =
            if cross > 0.0 { (-1.0, &mut self.right, &mut self.left) } else { (1.0, &mut self.left, &mut self.right) };
        let o0 = mul(left(d0), sigma * self.hw);
        let o1 = mul(left(d1), sigma * self.hw);
        // From the vertex to where the edges of both segments meet, on either side.
        let k = 1.0 / (1.0 + dot);
        let tip = mul(add(o0, o1), k);
        // The segments overlap on the inner side. If each of them covers the whole overlap, the
        // outline may turn where their edges meet: it winds once less around the overlap, which is
        // still inside. Otherwise what sticks out of the shorter one counts as well.
        if !pivot && dot > -0.99 && self.hw * cross.abs() * k.max(1.0) <= len {
            inner.push(sub(v, tip));
        } else {
            inner.extend([sub(v, o0), v, sub(v, o1)]);
        }
        let kind = if smooth { Join::Round } else { self.join };
        match kind {
            Join::Round => {
                if dot > 0.0 && self.hw * self.scale * ((2.0 * k).sqrt() - 1.0) <= FLAT_JOIN {
                    outer.push(add(v, tip));
                    return;
                }
                outer.push(add(v, o0));
                // Around the front of the first segment, also when the line turns right back.
                arc(outer, self.step, v, o0, -sigma * cross.abs().atan2(dot), 1);
                outer.push(add(v, o1));
            }
            Join::Miter if 1.0 + dot > 1e-9 && self.miter_limit * self.miter_limit * (1.0 + dot) >= 2.0 => {
                outer.push(add(v, tip));
            }
            Join::Miter | Join::Bevel => outer.extend([add(v, o0), add(v, o1)]),
        }
    }

    /// Pushes onto `out` the cap around `p` that joins the side at `p + n` to the one at `p - n`.
    fn cap(out: &mut Vec<Point>, cap: Cap, step: f64, p: Point, n: Point) {
        out.push(add(p, n));
        match cap {
            Cap::Butt => {}
            Cap::Square => {
                let on = Point::new(n.y, -n.x);
                out.extend([add(add(p, n), on), add(sub(p, n), on)]);
            }
            Cap::Round => arc(out, step, p, n, -std::f64::consts::PI, 4),
        }
        out.push(sub(p, n));
    }

    fn dot(&mut self, p: Point, tangent: Point) {
        self.left.clear();
        match self.cap {
            Cap::Butt => return,
            Cap::Square => {
                // A subpath of no length has no direction to square its caps along: it leaves
                // nothing (ISO 32000-1, 8.5.3.2). A dash of no length has that of its line.
                if tangent.x == 0.0 && tangent.y == 0.0 {
                    return;
                }
                let d = mul(tangent, self.hw);
                let n = left(d);
                self.left.extend([add(add(p, n), d), add(sub(p, n), d), sub(sub(p, n), d), sub(add(p, n), d)]);
            }
            Cap::Round => {
                // A regular polygon with the area of the disc.
                let n = ((std::f64::consts::TAU / self.step).ceil() as usize).max(8);
                let th = std::f64::consts::TAU / n as f64;
                let k = self.hw * (th / th.sin()).sqrt();
                for i in 0..n {
                    let (s, co) = (th * i as f64).sin_cos();
                    self.left.push(Point::new(p.x + k * co, p.y - k * s));
                }
            }
        }
        let c = std::mem::take(&mut self.left);
        self.emit(c.iter().rev());
        self.left = c;
    }

    /// Whether a segment covers the whole visible area, with these caps.
    fn covers(&self, view: &[Point; 4], a: Point, (d, len): (Point, f64), caps: Cap) -> bool {
        view.iter().all(|&p| {
            let (along, beside) = place(p, a, d);
            let off = along - along.clamp(0.0, len);
            match caps {
                Cap::Butt => off == 0.0 && beside.abs() <= self.hw,
                Cap::Square => off.abs() <= self.hw && beside.abs() <= self.hw,
                Cap::Round => off.hypot(beside) <= self.hw,
            }
        })
    }

    fn polyline(&mut self, poly: &Poly) {
        if self.covered {
            return;
        }
        // Drop repeated points, keeping the smooth flags of the survivors.
        self.pts.clear();
        self.smooth.clear();
        for (i, &p) in poly.pts.iter().enumerate() {
            if self.pts.last().is_some_and(|q| q.x == p.x && q.y == p.y) {
                continue;
            }
            self.pts.push(p);
            self.smooth.push(poly.smooth.get(i).copied().unwrap_or(false));
        }
        let mut closed = poly.closed;
        if closed && self.pts.len() > 1 && self.pts.first().map(|p| (p.x, p.y)) == self.pts.last().map(|p| (p.x, p.y)) {
            self.pts.pop();
            self.smooth.pop();
        }
        let n = self.pts.len();
        if n < 2 {
            if let Some(&p) = self.pts.first() {
                self.dot(p, poly.tangent);
            }
            return;
        }
        let mut caps = [self.cap; 2];
        if n == 2 && closed {
            // A line that goes back to where it began has a join at each end and no cap: a round one goes
            // around the end, and the others leave it as it is cut.
            caps = [0, 1].map(|i| if self.join == Join::Round || self.smooth[i] { Cap::Round } else { Cap::Butt });
            closed = false;
        }
        let segs = if closed { n } else { n - 1 };
        self.dirs.clear();
        for i in 0..segs {
            let d = sub(self.pts[if i + 1 == n { 0 } else { i + 1 }], self.pts[i]);
            let l = d.x.hypot(d.y);
            self.dirs.push((Point::new(d.x / l, d.y / l), l));
        }
        if let Some(view) = &self.view {
            self.covered = self.dirs.iter().zip(&self.pts).any(|(&d, &a)| self.covers(view, a, d, if n == 2 && caps[0] == caps[1] { caps[0] } else { Cap::Butt }));
            if self.covered {
                return;
            }
        }
        self.left.clear();
        self.right.clear();
        let hw = self.hw;
        if closed {
            // One vertex keeps the overlap of its segments, so that however many overlaps lie on
            // a point there is one segment more than turns taken from it.
            let ((d0, l0), (d1, l1)) = (self.dirs[n - 1], self.dirs[0]);
            self.corner(self.pts[0], d0, d1, l0.min(l1), self.smooth[0], true);
        } else {
            Self::cap(&mut self.left, caps[0], self.step, self.pts[0], mul(left(self.dirs[0].0), -hw));
        }
        for i in 1..segs {
            let ((d0, l0), (d1, l1)) = (self.dirs[i - 1], self.dirs[i]);
            self.corner(self.pts[i], d0, d1, l0.min(l1), self.smooth[i], false);
        }
        let (mut l, mut r) = (std::mem::take(&mut self.left), std::mem::take(&mut self.right));
        if closed {
            self.emit(l.iter().rev());
            self.emit(r.iter());
        } else {
            Self::cap(&mut l, caps[1], self.step, self.pts[n - 1], mul(left(self.dirs[segs - 1].0), hw));
            self.emit(r.iter().chain(l.iter().rev()));
        }
        l.clear();
        r.clear();
        (self.left, self.right) = (l, r);
    }
}

/// Flattens `path` (user space) into polylines; curves are subdivided
/// according to their size on the device. If only the shape matters and not the length (`chords`),
/// curves far outside `guard` become a straight line.
fn flatten(path: &Path, m: &Matrix, hw_dev: f64, guard: &Rect, chords: bool, out: &mut Vec<Poly>) {
    let mut cur: Option<Poly> = None;
    let mut i = 0;
    let finish = |cur: &mut Option<Poly>, out: &mut Vec<Poly>| {
        if let Some(p) = cur.take() {
            if p.pts.len() > 1 || p.closed {
                out.push(p);
            }
        }
    };
    let new_poly = |p: Point| Poly::at(p, Point::default());
    let far = |pts: &[Point]| -> bool {
        let mut b = Rect::EMPTY;
        for p in pts {
            let d = m.apply(p.x, p.y);
            b.add_point(d.x, d.y);
        }
        !b.expand(hw_dev + 2.0).intersects(guard)
    };
    for v in &path.verbs {
        match v {
            Verb::Move => {
                finish(&mut cur, out);
                cur = Some(new_poly(path.pts[i]));
                i += 1;
            }
            Verb::Line => {
                if let Some(p) = cur.as_mut() {
                    p.pts.push(path.pts[i]);
                    p.smooth.push(false);
                }
                i += 1;
            }
            Verb::Quad | Verb::Cubic => {
                let k = if *v == Verb::Quad { 2 } else { 3 };
                if let Some(p) = cur.as_mut() {
                    let p0 = *p.pts.last().unwrap();
                    let c = &path.pts[i..i + k];
                    let dv = |q: Point| m.apply(q.x, q.y);
                    let (dd, coef) = if k == 2 {
                        let (a, b, e) = (dv(p0), dv(c[0]), dv(c[1]));
                        ((a.x - 2.0 * b.x + e.x).hypot(a.y - 2.0 * b.y + e.y), 0.25)
                    } else {
                        let (a, b, e, f) = (dv(p0), dv(c[0]), dv(c[1]), dv(c[2]));
                        let d1 = (a.x - 2.0 * b.x + e.x).hypot(a.y - 2.0 * b.y + e.y);
                        let d2 = (b.x - 2.0 * e.x + f.x).hypot(b.y - 2.0 * e.y + f.y);
                        (d1.max(d2), 0.75)
                    };
                    let mut all = vec![p0];
                    all.extend_from_slice(c);
                    let n = if !dd.is_finite() || chords && far(&all) {
                        1
                    } else {
                        (coef * dd / (TOLERANCE * 0.5)).sqrt().ceil().clamp(1.0, 4096.0) as usize
                    };
                    for s in 1..=n {
                        let t = s as f64 / n as f64;
                        let u = 1.0 - t;
                        let q = if k == 2 {
                            Point::new(
                                u * u * p0.x + 2.0 * u * t * c[0].x + t * t * c[1].x,
                                u * u * p0.y + 2.0 * u * t * c[0].y + t * t * c[1].y,
                            )
                        } else {
                            let (a, b, e, f) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                            Point::new(
                                a * p0.x + b * c[0].x + e * c[1].x + f * c[2].x,
                                a * p0.y + b * c[0].y + e * c[1].y + f * c[2].y,
                            )
                        };
                        let q = if s == n { c[k - 1] } else { q };
                        p.pts.push(q);
                        p.smooth.push(s < n);
                    }
                }
                i += k;
            }
            Verb::Close => {
                if let Some(mut p) = cur.take() {
                    p.closed = true;
                    let start = p.pts[0];
                    out.push(p);
                    cur = Some(new_poly(start));
                }
            }
        }
    }
    finish(&mut cur, out);
}

/// Leaves one of each of the lines that are the same: a stroke is all that its lines cover between
/// them, and a line drawn again covers nothing new, with dashes or without (the pattern starts
/// again with every line).
fn distinct(polys: &mut Vec<Poly>) {
    use std::collections::HashMap;
    use std::hash::{DefaultHasher, Hash, Hasher};
    if polys.len() < 2 {
        return;
    }
    let bits = |p: &Point| (p.x.to_bits(), p.y.to_bits());
    let alike = |a: &Poly, b: &Poly| {
        a.closed == b.closed
            && a.pts.len() == b.pts.len()
            && bits(&a.tangent) == bits(&b.tangent)
            && a.smooth == b.smooth
            && a.pts.iter().zip(&b.pts).all(|(p, q)| bits(p) == bits(q))
    };
    let mut firsts: HashMap<u64, Vec<u32>> = HashMap::with_capacity(polys.len());
    let mut kept: Vec<Poly> = Vec::with_capacity(polys.len());
    for p in polys.drain(..) {
        let mut h = DefaultHasher::new();
        (p.closed, p.pts.len()).hash(&mut h);
        for q in &p.pts {
            bits(q).hash(&mut h);
        }
        let same = firsts.entry(h.finish()).or_default();
        if same.iter().any(|&i| alike(&kept[i as usize], &p)) {
            continue;
        }
        same.push(kept.len() as u32);
        kept.push(p);
    }
    *polys = kept;
}

/// A dash pattern and the pen it is drawn with, in user space.
struct Dashes<'a> {
    /// Lengths of dashes and gaps in turn, an even number of them.
    pattern: &'a [f64],
    /// Where each of them ends.
    ends: Vec<f64>,
    phase: f64,
    /// Longest gap that the caps of the dashes on both sides of it fill in.
    closes: f64,
    /// The caps fill in every gap.
    solid: bool,
    /// After this many dashes the gaps are filled in.
    most: usize,
    /// Corners of the visible area, half the width of the pen and its cap, and what to add to
    /// every distance to be on the safe side.
    view: [Point; 4],
    hw: f64,
    cap: Cap,
    margin: f64,
    /// Device space and the visible area in it, grown by the pen.
    m: &'a Matrix,
    guard: Rect,
}

/// A place in a dash pattern.
#[derive(Clone, Copy)]
struct Spot {
    /// Distance from the start of the pattern, without taking whole periods away.
    pos: f64,
    /// Element of the pattern (dashes are even) and the length left in it.
    idx: usize,
    left: f64,
}

impl Dashes<'_> {
    fn locate(&self, pos: f64) -> Spot {
        let n = self.ends.len();
        let period = self.ends[n - 1];
        let p = pos.rem_euclid(period);
        // Places this close to the end of an element are at its end.
        let eps = (1e-9 * period + 1e-14 * pos.abs()).min(1e-6 * period);
        let i = self.ends.partition_point(|&e| e <= p + eps);
        // Of the elements that begin there the first dash counts, which may have no length.
        let zero = |i: usize| i > 0 && self.pattern[i - 1] == 0.0 && (self.ends[i - 1] - p).abs() <= eps;
        let mut j = i;
        while zero(j) {
            j -= 1;
        }
        let j = if j < i { j + j % 2 } else { i };
        if j < i {
            Spot { pos: p, idx: j, left: 0.0 }
        } else if i == n {
            Spot { pos: p, idx: 0, left: self.pattern[0] }
        } else {
            Spot { pos: p, idx: i, left: (self.ends[i] - p).min(self.pattern[i]) }
        }
    }

    /// Moves `at` on by `d` inside its element.
    fn within(at: Spot, d: f64) -> Spot {
        Spot { pos: at.pos + d, idx: at.idx, left: at.left - d }
    }

    /// The start of the element after the one of `at`.
    fn next(&self, at: Spot) -> Spot {
        let idx = (at.idx + 1) % self.pattern.len();
        Spot { pos: at.pos + at.left, idx, left: self.pattern[idx] }
    }

    /// From inside a dash, how far the ink goes on along a segment that has `room` left, the place
    /// there, and whether it ends there. Gaps that the caps fill in do not end it, except next to
    /// the vertices that a dash runs through (`through` for the one behind): the cap that is nearest
    /// to a vertex may stick out beyond it.
    fn ink(&self, at: Spot, room: f64, through: bool, solid: bool) -> (f64, Spot, bool) {
        if at.left > room {
            return (room, Dashes::within(at, room), false);
        }
        let mut gap = self.next(at);
        if through {
            return (at.left, gap, true);
        }
        if solid {
            // Straight to the last gap that begins on the segment.
            let last = self.locate(at.pos + room);
            let into = self.pattern[last.idx] - last.left;
            let (idx, d) = if last.idx % 2 == 1 {
                (last.idx, room - into)
            } else {
                let idx = if last.idx == 0 { self.pattern.len() - 1 } else { last.idx - 1 };
                (idx, room - into - self.pattern[idx])
            };
            let d = d.max(at.left);
            return (d, Spot { pos: at.pos + d, idx, left: self.pattern[idx] }, true);
        }
        loop {
            let d = gap.pos - at.pos;
            let dash = self.next(gap);
            if gap.left > self.closes || dash.pos + dash.left > at.pos + room {
                return (d, gap, true);
            }
            gap = self.next(dash);
        }
    }

    /// Whether the segment from `a` to `b` comes near the visible area.
    fn near(&self, a: Point, b: Point) -> bool {
        let (da, db) = (self.m.apply(a.x, a.y), self.m.apply(b.x, b.y));
        let (mut t0, mut t1) = (0.0f64, 1.0f64);
        let g = &self.guard;
        for (p, d, lo, hi) in [(da.x, db.x - da.x, g.x0, g.x1), (da.y, db.y - da.y, g.y0, g.y1)] {
            if d.abs() < 1e-300 {
                if p < lo || p > hi {
                    return false;
                }
            } else {
                let (u0, u1) = ((lo - p) / d, (hi - p) / d);
                t0 = t0.max(u0.min(u1));
                t1 = t1.min(u0.max(u1));
            }
        }
        t0 < t1
    }

    /// The part of the line from `a` in direction `d` whose dashes may show.
    fn seen(&self, a: Point, d: Point) -> (f64, f64) {
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
        for &p in &self.view {
            let (along, beside) = place(p, a, d);
            (lo, hi) = (lo.min(along), hi.max(along));
            (low, high) = (low.min(beside), high.max(beside));
        }
        // How far to the side of the line the visible area begins.
        let off = low.max(-high).max(0.0);
        let hw = self.hw + self.margin;
        if off > hw {
            return (f64::INFINITY, f64::NEG_INFINITY);
        }
        let reach = match self.cap {
            Cap::Butt => 0.0,
            Cap::Square => hw,
            Cap::Round => (hw * hw - off * off).sqrt(),
        };
        (lo - reach - self.margin, hi + reach + self.margin)
    }

    /// No fewer dashes than [`Dashes::split`] makes of a polyline, and the rows of pixels they
    /// cross between them all where there are `rows` to cross, both told from the lengths of its
    /// segments without visiting a dash.
    fn toll(&self, poly: &Poly, rows: f64) -> (f64, f64) {
        let n = poly.pts.len();
        let segs = if poly.closed { n } else { n.saturating_sub(1) };
        let period = self.ends[self.ends.len() - 1];
        let pairs = (self.pattern.len() / 2) as f64;
        let longest = self.pattern.iter().step_by(2).fold(0.0f64, |a, &d| a.max(d));
        // The rows the pen takes whatever way the line goes, and what its caps add along it.
        let pen = 2.0 * self.hw * self.m.b.hypot(self.m.d);
        let caps = if self.cap == Cap::Butt { 0.0 } else { 2.0 * self.hw };
        let (mut each, mut crossed, mut long, mut runs) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        let mut on = false;
        for s in 0..segs {
            let a = poly.pts[s];
            let b = poly.pts[if s + 1 == n { 0 } else { s + 1 }];
            let len = (b.x - a.x).hypot(b.y - a.y);
            if !(len > 0.0) {
                continue;
            }
            if !self.near(a, b) {
                on = false;
                continue;
            }
            runs += (!std::mem::replace(&mut on, true)) as u8 as f64;
            let tan = Point::new((b.x - a.x) / len, (b.y - a.y) / len);
            let (lo, hi) = self.seen(a, tan);
            // Those that begin or end where they may show, the one the segment begins in and the
            // one it ends in.
            let shown = (hi.min(len) - lo.max(0.0)).max(0.0);
            let here = (shown / period + 1.0) * pairs + 2.0;
            let down = self.m.apply_vec(tan.x, tan.y).y.abs();
            each += here;
            crossed += here * (down * (longest + caps) + pen + 1.0).min(rows);
            long += len;
        }
        // Nor more than end along all of it, one more for each stretch that comes near, and the
        // last one.
        let whole = (long / period + 1.0) * pairs + runs + 2.0;
        if whole < each {
            crossed *= whole / each;
            each = whole;
        }
        (each, crossed)
    }

    /// Splits a polyline into dashes, each given to `out`, and counts them in `made`. Parts of the
    /// line whose dashes cannot show are skipped without visiting each dash. Stops when `out` says
    /// so.
    fn split(&self, poly: &Poly, made: &mut usize, out: &mut impl FnMut(&Poly) -> bool) {
        let n = poly.pts.len();
        let segs = if poly.closed { n } else { n - 1 };
        let mut spot = self.locate(self.phase);
        // The first dash of a closed path that starts inside one waits for the last one, which may
        // go on into it.
        let mut first: Option<Poly> = None;
        let waits = Cell::new(poly.closed && spot.idx % 2 == 0);
        let more = Cell::new(true);
        let mut finish = |cur: &mut Poly| {
            *made += 1;
            if waits.take() {
                first = Some(std::mem::take(cur));
            } else {
                more.set(out(cur));
            }
            *made >= self.most
        };
        let mut solid = self.solid;
        let mut cur = Poly::default();
        let mut on = false;
        for s in 0..segs {
            let a = poly.pts[s];
            let e = if s + 1 == n { 0 } else { s + 1 };
            let b = poly.pts[e];
            let len = (b.x - a.x).hypot(b.y - a.y);
            if !(len > 0.0) {
                continue;
            }
            if !self.near(a, b) {
                // Whole segment hidden: just advance the pattern.
                if std::mem::take(&mut on) {
                    solid |= finish(&mut cur);
                }
                waits.set(false);
                spot = self.locate(spot.pos + len);
                continue;
            }
            let tan = Point::new((b.x - a.x) / len, (b.y - a.y) / len);
            let along = |base: Point, at: f64| Point::new(base.x + tan.x * at, base.y + tan.y * at);
            // Points closer than this are one: what sets them apart is rounding, which would turn
            // the pen anywhere.
            let same_at = |p: Point| 1e-12 * (p.x.abs() + p.y.abs() + 1.0);
            // A matrix that squeezes this direction alone may leave far more dashes than can be told apart.
            let period = self.ends[self.ends.len() - 1];
            let dv = self.m.apply_vec(tan.x * period, tan.y * period);
            let seg_solid = dv.x.hypot(dv.y) < FINEST_DASHES / 8.0;
            let (mut lo, mut hi) = self.seen(a, tan);
            let mut base = a;
            let mut rem = len;
            let mut at = 0.0f64;
            // Where the last point of the dash is on this segment.
            let mut from = 0.0f64;
            let mut through = on || waits.get();
            if spot.idx % 2 == 0 && !on {
                cur.restart(a, tan);
                on = true;
            }
            loop {
                if on {
                    let (d, to, ends) = self.ink(spot, rem - at, through, solid || seg_solid);
                    through = false;
                    let next_at = at + d;
                    if ends && d > 0.0 && next_at == at {
                        spot = self.locate(spot.pos + (rem - at));
                        break;
                    }
                    (at, spot) = (next_at, to);
                    if !ends {
                        break;
                    }
                    let p = along(base, at);
                    if at - from > same_at(p) {
                        cur.push(p, false);
                    }
                    solid |= finish(&mut cur);
                    on = false;
                    if !more.get() {
                        return;
                    }
                }
                // At the start of a gap or inside it. Dashes out of sight are skipped, except the
                // one that holds the end of the segment, whose join may show.
                if spot.left >= rem - at {
                    spot = Dashes::within(spot, rem - at);
                    break;
                }
                if at + spot.left >= hi || lo >= rem {
                    spot = self.locate(spot.pos + (rem - at));
                    if spot.idx % 2 == 0 && spot.left < self.pattern[spot.idx] {
                        from = (rem - (self.pattern[spot.idx] - spot.left)).max(at);
                        cur.restart(along(base, from), tan);
                        on = true;
                    }
                    break;
                }
                if at + spot.left < lo {
                    spot = self.locate(spot.pos + (lo - at));
                    // Rebase to where the visible part starts so `at` keeps precision on very long segments.
                    base = along(base, lo);
                    rem -= lo;
                    hi -= lo;
                    lo = 0.0;
                    at = 0.0;
                    from = 0.0;
                } else {
                    if spot.left > 0.0 && at + spot.left == at {
                        spot = self.locate(spot.pos + (rem - at));
                        break;
                    }
                    at += spot.left;
                    spot = self.next(spot);
                }
                if spot.idx % 2 == 0 {
                    from = at;
                    cur.restart(along(base, from), tan);
                    on = true;
                }
            }
            if on && (rem - from > same_at(b) || cur.pts.len() > 1) {
                cur.push(b, poly.smooth.get(e).copied().unwrap_or(false));
            } else if on {
                cur.restart(b, tan);
            }
        }
        match first {
            Some(f) if on => {
                cur.pts.extend_from_slice(&f.pts);
                cur.smooth.extend_from_slice(&f.smooth);
                out(&cur);
            }
            f => {
                if let Some(f) = f {
                    out(&f);
                }
                if on {
                    out(&cur);
                }
            }
        }
    }
}

/// Adds the outline of the stroked `path` to `r`. Returns the factor by
/// which the resulting coverage must be scaled (1 except for dash patterns
/// too fine to be drawn dash by dash, see [`StrokeStyle::finest`]).
pub fn stroke_into(path: &Path, style: &StrokeStyle, m: &Matrix, r: &mut Raster) -> f64 {
    let clip = r.clip();
    let lines = lines_of(path, style, m, clip);
    stroke_lines(&lines, style, m, clip, Want::Each(r), MOST_DASHES).tint
}

/// Whether stroking `path` within `clip` takes more dashes than are made at once: [`stroke_parts`]
/// strokes it then.
pub fn dashes_many(path: &Path, style: &StrokeStyle, m: &Matrix, clip: IRect) -> bool {
    if style.dash.is_empty() || clip.is_empty() {
        return false;
    }
    // No more of them than fit along the whole path, a bound that costs nothing.
    let period: f64 = style.dash.iter().sum();
    let long: f64 = path.pts.windows(2).map(|w| (w[1].x - w[0].x).hypot(w[1].y - w[0].y)).sum();
    let most = (long / period + path.pts.len() as f64) * style.dash.len() as f64;
    if most < MOST_DASHES as f64 {
        return false;
    }
    let lines = lines_of(path, style, m, clip);
    many(&lines, style, m, clip, MOST_DASHES)
}

/// Whether the dashes of `lines` within `clip` are `most` or more. What is told of them without
/// making them is never less than what is made: only more than that needs counting.
fn many(lines: &[Poly], style: &StrokeStyle, m: &Matrix, clip: IRect, most: usize) -> bool {
    stroke_lines(lines, style, m, clip, Want::Toll, most).dashes >= most as f64 && stroke_lines(lines, style, m, clip, Want::Count, most).made >= most
}

/// No fewer rows of pixels than the dashes of the stroked `path` cross between them all within
/// `clip`, told from the lengths of its lines without making a dash: what drawing them one by one
/// takes. The points of mitred corners are the corners' and not the dashes'. Nothing if they are
/// not drawn so.
pub fn dash_rows(path: &Path, style: &StrokeStyle, m: &Matrix, clip: IRect) -> f64 {
    if style.dash.is_empty() || clip.is_empty() {
        return 0.0;
    }
    let lines = lines_of(path, style, m, clip);
    stroke_lines(&lines, style, m, clip, Want::Toll, MOST_DASHES).rows
}

/// The coverage within `clip` of the stroked `path`, drawn part by part of `clip` so that none takes
/// more dashes than are made at once: what each part holds is the same as if it were drawn whole.
pub fn stroke_parts(path: &Path, style: &StrokeStyle, m: &Matrix, r: &mut Raster, clip: IRect) -> Cov {
    let lines = lines_of(path, style, m, clip);
    let mut out = Cov::new(clip.y0);
    stroke_part(&lines, style, m, r, clip, MOST_DASHES, &mut out);
    out.trim();
    out
}

/// Appends to `out`, which ends above `clip`, the coverage of the stroked `lines` within it, made
/// with fewer than `most` dashes at once.
fn stroke_part(lines: &[Poly], style: &StrokeStyle, m: &Matrix, r: &mut Raster, clip: IRect, most: usize, out: &mut Cov) {
    fn join(out: &mut Cov, part: &Cov) {
        if !part.is_empty() {
            out.skip_rows(part.y0 - out.y1());
            out.append(part);
        }
    }
    // Out of time, the parts that are left stay bare.
    if clip.is_empty() || give_up() {
        return;
    }
    let (wide, high) = (clip.width(), clip.height());
    if wide <= 1 && high <= 1 || !many(lines, style, m, clip, most) {
        r.begin(clip);
        stroke_lines(lines, style, m, clip, Want::Each(r), most);
        join(out, &r.finish(FillRule::NonZero));
    } else if high >= wide {
        let mid = clip.y0 + high / 2;
        stroke_part(lines, style, m, r, IRect { y1: mid, ..clip }, most, out);
        stroke_part(lines, style, m, r, IRect { y0: mid, ..clip }, most, out);
    } else {
        // Its halves side by side.
        let mid = clip.x0 + wide / 2;
        let halves = [IRect { x1: mid, ..clip }, IRect { x0: mid, ..clip }].map(|half| {
            let mut part = Cov::new(clip.y0);
            stroke_part(lines, style, m, r, half, most, &mut part);
            part
        });
        let mut rows = Cov::new(clip.y0);
        for y in clip.y0..clip.y1 {
            for part in &halves {
                for run in part.row(y) {
                    match part.span(run) {
                        Span::Solid => rows.push_solid(run.x0, run.x1),
                        Span::Aa(v) => rows.push_values(run.x0, v),
                    }
                }
            }
            rows.end_row();
        }
        rows.trim();
        join(out, &rows);
    }
}

/// What is asked of a stroke.
enum Want<'a> {
    /// How many dashes it takes, made one by one up to `most` of them.
    Count,
    /// No fewer dashes than it takes and the rows they cross, told without making them.
    Toll,
    /// Its outline, with the gaps after `most` dashes filled in.
    Each(&'a mut Raster),
}

/// What a stroke came to.
struct Told {
    /// The factor by which the coverage must be scaled.
    tint: f64,
    /// The dashes made, none if it is not drawn dash by dash.
    made: usize,
    /// For [`Want::Toll`]: no fewer dashes than it takes, and the rows of pixels they cross.
    dashes: f64,
    rows: f64,
}

/// Half the width of the pen in user space and where it is largest on the device, if `path` can be
/// stroked at all.
fn pen(style: &StrokeStyle, m: &Matrix) -> Option<(f64, f64)> {
    let scale = m.mean_scale();
    let max_scale = m.max_scale();
    if !(scale.is_finite() && scale > 0.0 && max_scale.is_finite()) || !style.width.is_finite() {
        return None;
    }
    // A zero width means the thinnest line the device can draw.
    let hw = if style.width <= 0.0 { 0.5 / scale } else { style.width * 0.5 };
    Some((hw, hw * max_scale))
}

/// The visible area grown by all that a pen that wide may reach.
fn guard_of(style: &StrokeStyle, hw_dev: f64, clip: IRect) -> Rect {
    let grow = hw_dev * style.miter_limit.max(1.5) + 2.0;
    Rect::new(clip.x0 as f64 - grow, clip.y0 as f64 - grow, clip.x1 as f64 + grow, clip.y1 as f64 + grow)
}

/// The lines of `path` to be stroked as far as they show within `clip`, each of them once.
fn lines_of(path: &Path, style: &StrokeStyle, m: &Matrix, clip: IRect) -> Vec<Poly> {
    let mut polys = Vec::new();
    if let Some((_, hw_dev)) = pen(style, m) {
        flatten(path, m, hw_dev, &guard_of(style, hw_dev, clip), style.dash.is_empty(), &mut polys);
        distinct(&mut polys);
    }
    polys
}

/// Strokes `polys` (see [`lines_of`]) as far as they show within `clip`, which is the clip of the
/// raster if one is given.
fn stroke_lines(polys: &[Poly], style: &StrokeStyle, m: &Matrix, clip: IRect, want: Want<'_>, most: usize) -> Told {
    let mut told = Told { tint: 1.0, made: 0, dashes: 0.0, rows: 0.0 };
    let Some((hw, hw_dev)) = pen(style, m) else { return told };
    let (scale, max_scale) = (m.mean_scale(), m.max_scale());
    let guard = guard_of(style, hw_dev, clip);
    let step = if hw_dev <= TOLERANCE { std::f64::consts::PI } else { 2.0 * (1.0 - TOLERANCE / hw_dev).acos() };
    let (x0, y0, x1, y1) = (clip.x0 as f64, clip.y0 as f64, clip.x1 as f64, clip.y1 as f64);
    let back = m.invert();
    let view = back.map(|b| [b.apply(x0, y0), b.apply(x1, y0), b.apply(x1, y1), b.apply(x0, y1)]);
    let wide = 2.0 * hw_dev >= (x1 - x0).min(y1 - y0);
    let doubled: Vec<f64>;
    let pattern: &[f64] = if style.dash.len() % 2 == 1 {
        doubled = style.dash.iter().chain(style.dash.iter()).copied().collect();
        &doubled
    } else {
        &style.dash
    };
    let period: f64 = pattern.iter().sum();
    let ok = pattern.iter().all(|d| *d >= 0.0) && period > 0.0 && period.is_finite() && style.dash_phase.is_finite();
    let dashes = match (back, view) {
        (Some(back), Some(view)) if ok && period * scale >= style.finest.max(FINEST_DASHES) => {
            let closes = match style.cap {
                Cap::Butt => 0.0,
                Cap::Square => 2.0 * hw,
                Cap::Round => {
                    let s = (SCALLOP / max_scale).min(hw);
                    2.0 * (s * (2.0 * hw - s)).sqrt()
                }
            };
            let mut ends = pattern.to_vec();
            for i in 1..ends.len() {
                ends[i] += ends[i - 1];
            }
            Some(Dashes {
                pattern,
                ends,
                phase: style.dash_phase.rem_euclid(period),
                closes,
                solid: pattern.chunks(2).all(|p| p[1] <= closes),
                most,
                view,
                hw,
                cap: style.cap,
                // Two pixels, in whatever direction they are longest.
                margin: 2.0 * back.max_scale(),
                m,
                guard,
            })
        }
        _ => None,
    };
    let r = match want {
        Want::Toll => {
            for p in dashes.iter().flat_map(|d| polys.iter().map(move |p| d.toll(p, y1 - y0))) {
                told.dashes += p.0;
                told.rows += p.1;
            }
            return told;
        }
        Want::Count => {
            // The last dash of a line is given without being counted as made.
            let (mut made, mut given) = (0, 0);
            if let Some(dashes) = &dashes {
                for p in polys {
                    dashes.split(p, &mut made, &mut |_| {
                        given += 1;
                        given < most
                    });
                    if made.max(given) >= most {
                        break;
                    }
                }
            }
            told.made = made.max(given);
            return told;
        }
        Want::Each(r) => r,
    };
    let mut cx = Ctx {
        r,
        m: *m,
        hw,
        scale: max_scale,
        cap: style.cap,
        join: style.join,
        miter_limit: style.miter_limit.max(1.0),
        step: step.clamp(1e-3, std::f64::consts::PI),
        view: view.filter(|_| wide),
        covered: false,
        pts: Vec::new(),
        smooth: Vec::new(),
        dirs: Vec::new(),
        left: Vec::new(),
        right: Vec::new(),
        dev: Vec::new(),
    };
    // The time is asked every so many lines or dashes: out of it, the ones that are left are not made.
    let (mut since, mut out_of_time) = (0u32, false);
    let mut late = || {
        since += 1;
        since % ASK_LINES == 0 && give_up()
    };
    match &dashes {
        Some(dashes) => {
            for p in polys {
                dashes.split(p, &mut told.made, &mut |dash| {
                    cx.polyline(dash);
                    out_of_time = late();
                    !cx.covered && !out_of_time
                });
                if out_of_time {
                    break;
                }
            }
        }
        None => {
            for p in polys {
                cx.polyline(p);
                if cx.covered || late() {
                    break;
                }
            }
            if ok {
                // Inked fraction of one period, caps included.
                let ext = if style.cap == Cap::Butt { 0.0 } else { 2.0 * hw };
                let ink: f64 = pattern.chunks(2).map(|p| (p[0] + ext).min(p[0] + p[1])).sum();
                told.tint = (ink / period).clamp(0.0, 1.0);
            }
        }
    }
    if let (true, Some(view)) = (cx.covered, view) {
        // The visible area itself, the same way around as everything else.
        if m.det() > 0.0 { cx.emit(view.iter()) } else { cx.emit(view.iter().rev()) }
    }
    told
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::IRect;
    use crate::raster::FillRule;

    fn area(path: &Path, style: &StrokeStyle, m: &Matrix) -> f64 {
        let mut r = Raster::new();
        r.begin(IRect { x0: 0, y0: 0, x1: 200, y1: 200 });
        let t = stroke_into(path, style, m, &mut r);
        r.finish(FillRule::NonZero).area() * t
    }

    #[test]
    fn caps_joins_and_dashes() {
        let m = Matrix::IDENTITY;
        let mut p = Path::new();
        p.move_to(20.5, 50.25);
        p.line_to(120.5, 50.25);
        let mut st = StrokeStyle { width: 6.0, ..Default::default() };
        assert!((area(&p, &st, &m) - 600.0).abs() < 1e-3);
        st.cap = Cap::Square;
        assert!((area(&p, &st, &m) - 636.0).abs() < 1e-3);
        st.cap = Cap::Round;
        let a = area(&p, &st, &m);
        assert!((a - (600.0 + std::f64::consts::PI * 9.0)).abs() < 0.1, "{a}");
        // Dashes: 10 on, 10 off over 100 units → 5 dashes.
        st.cap = Cap::Butt;
        st.dash = vec![10.0].into();
        assert!((area(&p, &st, &m) - 300.0).abs() < 1e-3);
        st.dash_phase = 5.0;
        assert!((area(&p, &st, &m) - 300.0).abs() < 1e-3);
        // A pattern far below the pixel becomes a tint.
        st.dash = vec![3e-6, 1e-6].into();
        st.dash_phase = 0.0;
        assert!((area(&p, &st, &m) - 450.0).abs() < 1e-3);
        // A right angle with each join.
        let mut q = Path::new();
        q.move_to(50.0, 50.0);
        q.line_to(100.0, 50.0);
        q.line_to(100.0, 100.0);
        let mut st = StrokeStyle { width: 10.0, ..Default::default() };
        assert!((area(&q, &st, &m) - 1000.0).abs() < 1e-3, "{}", area(&q, &st, &m));
        st.join = Join::Bevel;
        assert!((area(&q, &st, &m) - 987.5).abs() < 1e-3);
        st.join = Join::Round;
        let a = area(&q, &st, &m);
        assert!((a - (975.0 + std::f64::consts::PI * 25.0 / 4.0)).abs() < 0.05, "{a}");
        // Closed square, scaled: a frame.
        let mut s = Path::new();
        s.rect(10.0, 10.0, 20.0, 20.0);
        let st = StrokeStyle { width: 2.0, ..Default::default() };
        let a = area(&s, &st, &Matrix::scale(3.0, 3.0));
        assert!((a - 9.0 * (22.0 * 22.0 - 18.0 * 18.0)).abs() < 1e-2, "{a}");
        // A line that is closed turns right back at each end: its ends are joins, whatever the caps are.
        let mut back = Path::new();
        back.move_to(20.5, 50.25);
        back.line_to(120.5, 50.25);
        back.close();
        for cap in [Cap::Butt, Cap::Round, Cap::Square] {
            let mut st = StrokeStyle { width: 6.0, cap, join: Join::Round, ..Default::default() };
            let a = area(&back, &st, &m);
            assert!((a - (600.0 + std::f64::consts::PI * 9.0)).abs() < 0.1, "{cap:?}: {a}");
            for join in [Join::Miter, Join::Bevel] {
                st.join = join;
                let a = area(&back, &st, &m);
                assert!((a - 600.0).abs() < 1e-3, "{cap:?} {join:?}: {a}");
            }
        }
        // Zero-length subpath with round caps: a dot.
        let mut d = Path::new();
        d.move_to(60.0, 60.0);
        d.line_to(60.0, 60.0);
        let st = StrokeStyle { width: 20.0, cap: Cap::Round, ..Default::default() };
        let a = area(&d, &st, &m);
        assert!((a - std::f64::consts::PI * 100.0).abs() < 0.2, "{a}");
        // With square or butt caps it has no direction: nothing.
        for cap in [Cap::Square, Cap::Butt] {
            let st = StrokeStyle { width: 20.0, cap, ..Default::default() };
            assert_eq!(area(&d, &st, &m), 0.0);
        }
        // A dash of no length has the direction of its line: with square caps, a square. One stands at
        // the start of this line and none at its end.
        let st = StrokeStyle { width: 6.0, cap: Cap::Square, dash: vec![0.0, 25.0].into(), ..Default::default() };
        let a = area(&p, &st, &m);
        assert!((a - 4.0 * 36.0).abs() < 1e-3, "{a}");
    }

    /// Random numbers (xorshift).
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) % n
        }

        fn real(&mut self, a: f64, b: f64) -> f64 {
            a + (b - a) * self.below(1 << 40) as f64 / (1u64 << 40) as f64
        }

        fn one_of<T: Copy>(&mut self, v: &[T]) -> T {
            v[self.below(v.len() as u64) as usize]
        }
    }

    /// Strokes `path` both ways and compares the pixels. Lines only: curves come with their
    /// vertices worked out by `flatten`.
    fn compare(path: &Path, style: &StrokeStyle, m: &Matrix, what: &str) {
        let clip = IRect { x0: 0, y0: 0, x1: 48, y1: 40 };
        let hw_dev = 0.5 * style.width * m.max_scale();
        let huge = Rect::new(-1e9, -1e9, 1e9, 1e9);
        let mut polys = Vec::new();
        flatten(path, m, hw_dev, &huge, false, &mut polys);
        let lines: Vec<_> = polys
            .into_iter()
            .map(|p| reference::Line { pts: p.pts.into_iter().zip(p.smooth).collect(), closed: p.closed, tangent: p.tangent })
            .collect();
        let step = 2.0 * (1.0 - TOLERANCE / hw_dev).clamp(-1.0, 1.0).acos();
        // Fine bands, so that rows whose edges cross come out alike.
        let mut r = Raster::new();
        r.bands = 64;
        r.begin(clip);
        reference::stroke(&lines, style, step.max(1e-3), m, &mut r);
        let want = r.finish(FillRule::NonZero);
        r.begin(clip);
        assert_eq!(stroke_into(path, style, m, &mut r), 1.0);
        let got = r.finish(FillRule::NonZero);
        for (x, y) in (0..40).flat_map(|y| (0..48).map(move |x| (x, y))) {
            let (a, b) = (got.at(x, y), want.at(x, y));
            assert!((a - b).abs() < 0.02, "{what}: pixel {x},{y}: {a} instead of {b}; {style:?} {m:?} {path:?}");
        }
    }

    #[test]
    fn outlines_cover_what_their_pieces_do() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for case in 0..500 {
            let mut p = Path::new();
            // Some lines go a long way out of sight.
            let far = rng.one_of(&[0.0, 10.0, 300.0]);
            for _ in 0..1 + rng.below(2) {
                let at = |rng: &mut Rng| (rng.real(-far, 48.0 + far), rng.real(-far, 40.0 + far));
                let (x, y) = at(&mut rng);
                p.move_to(x, y);
                for _ in 0..1 + rng.below(5) {
                    let ((x1, y1), (x2, y2), (x3, y3)) = (at(&mut rng), at(&mut rng), at(&mut rng));
                    if rng.below(3) == 0 { p.cubic_to(x1, y1, x2, y2, x3, y3) } else { p.line_to(x3, y3) }
                }
                if rng.below(3) == 0 {
                    p.close();
                }
            }
            let width = rng.one_of(&[0.4, 1.0, 3.0, 9.0, 30.0, 200.0]) * rng.real(0.7, 1.4);
            let dash = match rng.below(5) {
                0 => vec![3.0, 2.0],
                1 => vec![0.0, 4.0],
                2 => vec![7.0, 0.5, 1.0],
                3 => vec![rng.real(0.5, 60.0), rng.real(0.5, 60.0)],
                _ => Vec::new(),
            };
            let style = StrokeStyle {
                width,
                cap: rng.one_of(&[Cap::Butt, Cap::Round, Cap::Square]),
                join: rng.one_of(&[Join::Miter, Join::Round, Join::Bevel]),
                miter_limit: rng.one_of(&[1.0, 2.0, 10.0]),
                dash: dash.into(),
                dash_phase: rng.one_of(&[0.0, 1.5, 100.0]),
                finest: FINEST_DASHES,
            };
            // Turned, stretched and mirrored around the middle of the view.
            let (s, c) = rng.real(0.0, 6.3).sin_cos();
            let (kx, ky) = (rng.one_of(&[1.0, 0.6, 1.7]), rng.one_of(&[1.0, 0.6, -1.0]));
            let m = match rng.below(3) {
                0 => Matrix::IDENTITY,
                _ => Matrix::new(1.0, 0.0, 0.0, 1.0, -24.0, -20.0).then(&Matrix::new(kx * c, kx * s, -ky * s, ky * c, 24.0, 20.0)),
            };
            compare(&p, &style, &m, &format!("case {case}"));
        }
    }

    #[test]
    fn endless_lines_with_wide_pens_take_no_time() {
        let mut p = Path::new();
        p.move_to(165.0, 59939.0);
        p.cubic_to(165.0, 59939.0, 193.0, 373.0, 515.0, 98866311.0);
        let m = Matrix::scale(6e5, 6e5);
        for cap in [Cap::Butt, Cap::Round, Cap::Square] {
            for width in [2e-6, 1.0, 26845403.0, 1e15] {
                for dash in [vec![2.0, 2.0], vec![12.0, 4.0, 2.0, 4.0], vec![0.0, 1e-4]] {
                    let st = StrokeStyle { width, cap, dash: dash.into(), ..Default::default() };
                    let a = area(&p, &st, &m);
                    // This pen covers everything within its reach.
                    let all = width == 26845403.0 && cap != Cap::Butt;
                    assert!(if all { a == 40000.0 } else { (0.0..=40000.0).contains(&a) }, "{cap:?} {width}: {a}");
                }
            }
        }
    }

    #[test]
    fn huge_dash_counts_zero_dashes_and_negative_phase() {
        use std::time::{Duration, Instant};

        let m = Matrix::IDENTITY;
        let mut line = Path::new();
        line.move_to(20.5, 50.25);
        line.line_to(120.5, 50.25);

        // Zero-length dashes: round caps draw discs, square caps draw squares, butt caps draw nothing.
        let st_round = StrokeStyle { width: 6.0, cap: Cap::Round, dash: vec![0.0, 25.0].into(), ..Default::default() };
        let a = area(&line, &st_round, &m);
        assert!((a - 4.0 * std::f64::consts::PI * 9.0).abs() < 0.4, "round dots: {a}");
        let st_sq = StrokeStyle { width: 6.0, cap: Cap::Square, dash: vec![0.0, 25.0].into(), ..Default::default() };
        assert!((area(&line, &st_sq, &m) - 4.0 * 36.0).abs() < 1e-2, "square dots");
        let st_butt = StrokeStyle { width: 6.0, cap: Cap::Butt, dash: vec![0.0, 25.0].into(), ..Default::default() };
        assert_eq!(area(&line, &st_butt, &m), 0.0, "butt zero-length dashes");
        // Diagonal line with zero-length dashes and square caps.
        let mut diag = Path::new();
        diag.move_to(20.0, 20.0);
        diag.line_to(120.0, 120.0); // length 100*sqrt(2) ≈ 141.42 -> 6 dots at 0, 25, 50, 75, 100, 125
        let a = area(&diag, &st_sq, &m);
        assert!((a - 6.0 * 36.0).abs() < 0.2, "diagonal square dots: {a}");

        // A dash array of all zeros draws a solid line.
        for zeros in [vec![0.0], vec![0.0, 0.0], vec![0.0, 0.0, 0.0]] {
            for cap in [Cap::Butt, Cap::Round, Cap::Square] {
                let solid = StrokeStyle { width: 6.0, cap, ..Default::default() };
                let zst = StrokeStyle { width: 6.0, cap, dash: zeros.clone().into(), ..Default::default() };
                assert!((area(&line, &zst, &m) - area(&line, &solid, &m)).abs() < 1e-3, "zeros {zeros:?} {cap:?}");
            }
        }

        // Negative dash phase wraps modulo the period.
        let raster_of = |st: &StrokeStyle| {
            let mut r = Raster::new();
            r.begin(IRect { x0: 0, y0: 0, x1: 200, y1: 200 });
            let t = stroke_into(&line, st, &m, &mut r);
            assert_eq!(t, 1.0);
            r.finish(FillRule::NonZero)
        };
        for (neg, pos) in [(-10.0, 30.0), (-5.0, 35.0), (-45.0, 35.0), (-1e15, (-1e15_f64).rem_euclid(40.0))] {
            let a = raster_of(&StrokeStyle { width: 6.0, dash: vec![10.0, 30.0].into(), dash_phase: neg, ..Default::default() });
            let b = raster_of(&StrokeStyle { width: 6.0, dash: vec![10.0, 30.0].into(), dash_phase: pos, ..Default::default() });
            for x in 15..125 {
                assert!((a.at(x, 50) - b.at(x, 50)).abs() < 1e-3, "phase {neg} vs {pos} at x={x}: {} vs {}", a.at(x, 50), b.at(x, 50));
            }
        }
        assert!((area(&line, &StrokeStyle { width: 6.0, dash: vec![10.0, 30.0].into(), dash_phase: -10.0, ..Default::default() }, &m) - 180.0).abs() < 1e-2);

        // ~2*10^16 dashes: dash 1e-3 on a path of 1e13 units, under identity, zoomed, straddling the
        // viewport from -1e13 to +1e13, and under a strongly anisotropic matrix.
        let t = Instant::now();
        let mut huge = Path::new();
        huge.move_to(0.0, 50.0);
        huge.line_to(1e13, 50.0);
        let st = StrokeStyle { width: 6.0, dash: vec![1e-3, 1e-3].into(), ..Default::default() };
        let a = area(&huge, &st, &m);
        assert!((a - 600.0).abs() < 1.0, "identity 1e13: {a}");

        let mut huge_zoom = Path::new();
        huge_zoom.move_to(0.0, 0.5);
        huge_zoom.line_to(1e13, 0.5);
        let st_z = StrokeStyle { width: 0.06, dash: vec![1e-3, 1e-3].into(), ..Default::default() };
        let a = area(&huge_zoom, &st_z, &Matrix::scale(100.0, 100.0));
        assert!((a - 600.0).abs() < 20.0, "zoomed 0..1e13: {a}");

        // Straddling the viewport from -1e13 to +1e13 so `lo` is ~1e13 (where 1e-3 < ulp(lo)).
        let mut straddle = Path::new();
        straddle.move_to(-1e13, 0.5);
        straddle.line_to(1e13, 0.5);
        for cap in [Cap::Butt, Cap::Round, Cap::Square] {
            let st_s = StrokeStyle { width: 0.06, cap, dash: vec![1e-3, 1e-3].into(), ..Default::default() };
            let a = area(&straddle, &st_s, &Matrix::scale(100.0, 100.0));
            assert!((400.0..=1250.0).contains(&a), "straddle -1e13..1e13 {cap:?}: {a}");
        }

        // Anisotropic matrix: 1e13 user units mapped into 100 device pixels horizontally while mean
        // scale is large, so every one of the 1e16 dashes lies inside the viewport.
        let mut aniso = Path::new();
        aniso.move_to(0.0, 0.0);
        aniso.line_to(1e13, 0.0);
        let m_aniso = Matrix::new(1e-11, 0.0, 0.0, 1e13, 0.0, 50.0);
        let st_a = StrokeStyle { width: 6e-13, dash: vec![1e-3, 1e-3].into(), ..Default::default() };
        let a = area(&aniso, &st_a, &m_aniso);
        assert!((250.0..=650.0).contains(&a), "anisotropic 1e13: {a}");

        assert!(t.elapsed() < Duration::from_secs(1), "huge dash tests took {:?}", t.elapsed());
    }

    #[test]
    fn a_stroke_out_of_time_is_cut_short() {
        use crate::sys::limit;
        use std::time::{Duration, Instant};
        // Thousands of lines, plain or dashed: with the time of the page out none of them is made
        // to the end, and whoever set the time knows. With time to spare they are all there.
        let clip = IRect { x0: 0, y0: 0, x1: 200, y1: 200 };
        let mut path = Path::new();
        for i in 0..3000 {
            let y = 0.5 + 0.066 * i as f64;
            path.move_to(-5.0, y);
            path.line_to(205.0, y + 0.3);
        }
        let m = Matrix::IDENTITY;
        for dash in [vec![], vec![3.0, 2.0]] {
            let dashed = !dash.is_empty();
            let style = StrokeStyle { width: 0.05, dash: dash.into(), ..StrokeStyle::default() };
            let whole = |parts: bool| {
                let mut r = Raster::new();
                r.begin(clip);
                if parts {
                    let lines = lines_of(&path, &style, &m, clip);
                    let mut out = Cov::new(clip.y0);
                    stroke_part(&lines, &style, &m, &mut r, clip, 5000, &mut out);
                    out.area()
                } else {
                    stroke_into(&path, &style, &m, &mut r);
                    r.finish(FillRule::NonZero).area()
                }
            };
            let want = whole(false);
            assert!(want > if dashed { 15_000.0 } else { 25_000.0 }, "{want}");
            {
                let far = limit(Some(Instant::now() + Duration::from_secs(3600)));
                assert_eq!(whole(false), want);
                assert!((whole(true) - want).abs() < 0.03 * want);
                assert!(!far.passed());
            }
            for parts in [false, true] {
                if parts && !dashed {
                    continue;
                }
                let over = limit(Some(Instant::now()));
                let got = whole(parts);
                assert!(over.passed());
                assert!(got < 0.2 * want, "{got} of {want}");
            }
            assert_eq!(whole(false), want);
        }
    }

    #[test]
    fn parts_hold_what_the_whole_does() {
        let clip = IRect { x0: 0, y0: 0, x1: 96, y1: 80 };
        // Steep lines apart from each other: dashes begin or end at few heights in any one row
        // and none cross, which is what the raster is exact with.
        let mut lines = Path::new();
        for i in 0..12 {
            lines.move_to(2.3 + 7.8 * i as f64, -20.0 - 1.37 * i as f64);
            lines.line_to(3.8 + 7.8 * i as f64, 100.0);
        }
        // Corners, where the outline of a dash crosses itself, and a curve.
        let mut closed = Path::new();
        closed.move_to(10.0, 2.5);
        closed.line_to(30.0, 78.0);
        closed.line_to(50.0, 2.0);
        closed.line_to(70.0, 78.5);
        closed.line_to(90.0, 2.5);
        closed.close();
        closed.move_to(40.25, 30.5);
        closed.cubic_to(44.0, 50.0, 52.0, 50.0, 55.5, 31.0);
        let mut seed = 7u64;
        let mut rnd = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let mut split = 0;
        for case in 0..60 {
            let (path, near) = if case % 2 == 0 { (&lines, 1e-4) } else { (&closed, 0.05) };
            let cap = [Cap::Butt, Cap::Round, Cap::Square][case % 3];
            let join = [Join::Miter, Join::Round, Join::Bevel][case / 3 % 3];
            let dash: Vec<f64> = (0..[2, 4, 3][case % 3]).map(|_| 6.0 + 8.0 * rnd()).collect();
            let style =
                StrokeStyle { width: 0.3 + 1.7 * rnd(), cap, join, miter_limit: 1.5, dash: dash.into(), dash_phase: 9.0 * rnd(), finest: FINEST_DASHES };
            let a = 0.05 * rnd();
            let m = Matrix::new(a.cos(), a.sin(), -a.sin(), a.cos(), 3.0 * rnd(), 2.0 * rnd());
            let mut r = Raster::new();
            r.begin(clip);
            assert_eq!(stroke_into(path, &style, &m, &mut r), 1.0);
            let whole = r.finish(FillRule::NonZero);
            assert!(whole.area() > 50.0);
            for most in [16, 60] {
                let lines = lines_of(path, &style, &m, clip);
                split += (stroke_lines(&lines, &style, &m, clip, Want::Count, most).made >= most) as usize;
                let mut parts = Cov::new(clip.y0);
                stroke_part(&lines, &style, &m, &mut r, clip, most, &mut parts);
                for y in clip.y0..clip.y1 {
                    for x in clip.x0..clip.x1 {
                        let (w, p) = (whole.at(x, y), parts.at(x, y));
                        assert!((w - p).abs() < near as f32, "case {case}, {most} at once, {x},{y}: {w} whole, {p} in parts");
                    }
                }
                assert!((whole.area() - parts.area()).abs() < 20.0 * near, "case {case}: {} whole, {} in parts", whole.area(), parts.area());
            }
        }
        assert!(split > 60, "{split}");
    }

    #[test]
    fn dashes_beyond_the_millionth_are_dashes_still() {
        // 2200 lines of 512 dashes each, a pixel long and a pixel apart: every other column is inked.
        let clip = IRect { x0: 0, y0: 0, x1: 1024, y1: 2200 };
        let mut lines = Path::new();
        for i in 0..2200 {
            lines.move_to(0.0, i as f64 + 0.5);
            lines.line_to(1024.0, i as f64 + 0.5);
        }
        let style = StrokeStyle { width: 1.0, dash: vec![1.0, 1.0].into(), ..Default::default() };
        let m = Matrix::IDENTITY;
        assert!(dashes_many(&lines, &style, &m, clip));
        let few = IRect { y1: 2000, ..clip };
        assert!(!dashes_many(&lines, &style, &m, few));
        let mut r = Raster::new();
        let cov = stroke_parts(&lines, &style, &m, &mut r, clip);
        assert!((cov.area() - 512.0 * 2200.0).abs() < 1e-3, "{}", cov.area());
        for y in [0, 1, 1023, 1024, 2047, 2048, 2050, 2199] {
            for x in [0, 1, 2, 3, 510, 511, 1022, 1023] {
                assert_eq!(cov.at(x, y), if x % 2 == 0 { 1.0 } else { 0.0 }, "{x},{y}");
            }
        }
        // A single row with that many: its parts, side by side. Four lines an eighth of a pixel
        // wide with 32 dashes to the pixel.
        let row = IRect { x0: 0, y0: 0, x1: 16384, y1: 1 };
        let mut flat = Path::new();
        for i in 0..4 {
            flat.move_to(0.0, 0.0625 + 0.25 * i as f64);
            flat.line_to(16384.0, 0.0625 + 0.25 * i as f64);
        }
        let style = StrokeStyle { width: 0.125, dash: vec![1.0 / 64.0, 1.0 / 64.0].into(), ..Default::default() };
        assert!(dashes_many(&flat, &style, &m, row));
        let cov = stroke_parts(&flat, &style, &m, &mut r, row);
        assert!((cov.area() - 0.25 * 16384.0).abs() < 1.0, "{}", cov.area());
        for x in 0..16384 {
            assert!((cov.at(x, 0) - 0.25).abs() < 0.02, "{x}: {}", cov.at(x, 0));
        }
    }

    #[test]
    fn a_line_drawn_again_covers_nothing_new() {
        // The same lines many times over, with other lines among them: what one of each covers.
        let clip = IRect { x0: 0, y0: 0, x1: 200, y1: 200 };
        let m = Matrix::new(1.5, 0.25, -0.5, 1.25, 20.0, 10.0);
        let each = |p: &mut Path, k: usize| match k {
            0 => {
                p.move_to(5.0, 60.0);
                p.line_to(120.0, 70.0);
            }
            1 => {
                p.move_to(10.0, 20.0);
                p.cubic_to(40.0, 90.0, 80.0, -30.0, 110.0, 50.0);
                p.line_to(90.0, 80.0);
            }
            2 => {
                p.move_to(30.0, 30.0);
                p.line_to(70.0, 30.0);
                p.line_to(50.0, 60.0);
                p.close();
            }
            // As the first, the other way: another line, whose dashes fall elsewhere.
            _ => {
                p.move_to(120.0, 70.0);
                p.line_to(5.0, 60.0);
            }
        };
        let (mut once, mut often) = (Path::new(), Path::new());
        for k in 0..4 {
            each(&mut once, k);
        }
        for i in 0..3000 {
            each(&mut often, [0, 1, 0, 2, 3, 1, 0][i % 7]);
        }
        for dash in [vec![], vec![7.0, 3.0], vec![0.25, 0.25, 1.0]] {
            for (width, cap, join) in [(6.0, Cap::Butt, Join::Miter), (0.5, Cap::Round, Join::Round), (30.0, Cap::Square, Join::Bevel)] {
                let style = StrokeStyle { width, cap, join, dash: dash.clone().into(), dash_phase: 1.0, ..Default::default() };
                let cov = |path: &Path| {
                    let mut r = Raster::new();
                    r.begin(clip);
                    let tint = stroke_into(path, &style, &m, &mut r);
                    (r.finish(FillRule::NonZero), tint)
                };
                let ((a, ta), (b, tb)) = (cov(&once), cov(&often));
                assert_eq!(ta, tb);
                for y in 0..200 {
                    for x in 0..200 {
                        assert!((a.at(x, y) - b.at(x, y)).abs() < 1e-4, "{dash:?} {width} at {x},{y}: {} and {}", a.at(x, y), b.at(x, y));
                    }
                }
                // And they take what one of each takes.
                assert_eq!(dash_rows(&once, &style, &m, clip), dash_rows(&often, &style, &m, clip));
            }
        }
    }

    #[test]
    fn dashes_are_told_by_the_rows_they_cross() {
        let clip = IRect { x0: 0, y0: 0, x1: 300, y1: 200 };
        let mut r = Raster::new();
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut seen = 0;
        for _ in 0..400 {
            let mut path = Path::new();
            for _ in 0..rng.below(4) + 1 {
                path.move_to(rng.real(-100.0, 400.0), rng.real(-100.0, 300.0));
                for _ in 0..rng.below(3) + 1 {
                    if rng.below(3) == 0 {
                        path.cubic_to(rng.real(-100.0, 400.0), rng.real(-100.0, 300.0), rng.real(-100.0, 400.0), rng.real(-100.0, 300.0), rng.real(-100.0, 400.0), rng.real(-100.0, 300.0));
                    } else {
                        path.line_to(rng.real(-100.0, 400.0), rng.real(-100.0, 300.0));
                    }
                }
                if rng.below(4) == 0 {
                    path.close();
                }
            }
            let dash: Vec<f64> = (0..rng.below(3) + 1).map(|_| rng.real(0.5, 12.0)).collect();
            let style = StrokeStyle {
                width: rng.one_of(&[0.0, 0.3, 2.0, 9.0, 60.0]),
                cap: rng.one_of(&[Cap::Butt, Cap::Round, Cap::Square]),
                // The point of a mitred corner is the corner's, not the dash's.
                join: rng.one_of(&[Join::Round, Join::Bevel]),
                dash: dash.into(),
                dash_phase: rng.real(0.0, 20.0),
                ..Default::default()
            };
            let s = rng.real(0.4, 3.0);
            let m = Matrix::new(s, rng.real(-0.3, 0.3), rng.real(-0.3, 0.3), s, rng.real(-20.0, 20.0), rng.real(-20.0, 20.0));
            // Never fewer than the rows where the stroke shows: every such row is crossed by a dash.
            r.begin(clip);
            stroke_into(&path, &style, &m, &mut r);
            let cov = r.finish(FillRule::NonZero);
            let rows = (clip.y0..clip.y1).filter(|&y| (clip.x0..clip.x1).any(|x| cov.at(x, y) > 0.0)).count() as f64;
            let told = dash_rows(&path, &style, &m, clip);
            assert!(told >= rows, "{told} rows told, {rows} inked: {style:?} through {m:?}");
            seen += (rows > 0.0) as usize;
            // Nor fewer than the dashes made.
            let lines = lines_of(&path, &style, &m, clip);
            let made = stroke_lines(&lines, &style, &m, clip, Want::Count, usize::MAX).made as f64;
            let toll = stroke_lines(&lines, &style, &m, clip, Want::Toll, usize::MAX);
            assert!(toll.dashes >= made && toll.rows >= made, "{} dashes and {} rows told, {made} made", toll.dashes, toll.rows);
        }
        assert!(seen > 200, "{seen}");
        // Nothing where there are no dashes, or none shows, or they are not drawn one by one.
        let mut line = Path::new();
        line.move_to(0.0, 100.0);
        line.line_to(300.0, 100.0);
        let m = Matrix::IDENTITY;
        let dashed = StrokeStyle { width: 4.0, dash: vec![2.0, 2.0].into(), ..Default::default() };
        assert_eq!(dash_rows(&line, &StrokeStyle { width: 4.0, ..Default::default() }, &m, clip), 0.0);
        assert_eq!(dash_rows(&line, &dashed, &m, IRect { y0: 150, ..clip }), 0.0);
        assert_eq!(dash_rows(&line, &StrokeStyle { finest: 4.5, ..dashed.clone() }, &m, clip), 0.0);
        // 75 dashes across five rows and a little more each.
        let told = dash_rows(&line, &dashed, &m, clip);
        assert!((375.0..=75.0 * 8.0).contains(&told), "{told}");
        assert_eq!(dashed.dash_period(), 4.0);
        assert_eq!(StrokeStyle { dash: vec![1.0, 2.0, 3.0].into(), ..Default::default() }.dash_period(), 12.0);
    }

    #[test]
    fn dashes_finer_than_are_drawn_are_their_tone() {
        let clip = IRect { x0: 0, y0: 0, x1: 200, y1: 200 };
        let mut line = Path::new();
        line.move_to(-10.0, 100.0);
        line.line_to(210.0, 100.0);
        let m = Matrix::scale(2.0, 2.0).then(&Matrix::translate(0.0, -100.0));
        let draw = |style: &StrokeStyle| {
            let mut r = Raster::new();
            r.begin(clip);
            let tint = stroke_into(&line, style, &m, &mut r);
            (r.finish(FillRule::NonZero), tint)
        };
        // A period of eight pixels: dash by dash unless told to draw none finer than nine.
        let style = StrokeStyle { width: 10.0, dash: vec![3.0, 1.0].into(), ..Default::default() };
        let (cov, tint) = draw(&style);
        assert_eq!(tint, 1.0);
        assert!((cov.area() - 0.75 * 200.0 * 20.0).abs() < 1e-6, "{}", cov.area());
        for finest in [0.0, f64::NAN, 1.0, 8.0] {
            let (same, tint) = draw(&StrokeStyle { finest, ..style.clone() });
            assert_eq!((same.area(), tint), (cov.area(), 1.0), "{finest}");
        }
        for finest in [8.5, 100.0, f64::INFINITY] {
            let (solid, tint) = draw(&StrokeStyle { finest, ..style.clone() });
            assert_eq!(tint, 0.75, "{finest}");
            assert!((solid.area() - 200.0 * 20.0).abs() < 1e-6, "{finest}: {}", solid.area());
            assert!(!dashes_many(&line, &StrokeStyle { finest, ..style.clone() }, &m, clip));
        }
        // With caps that close the gaps there is none to average.
        let (_, tint) = draw(&StrokeStyle { finest: 9.0, cap: Cap::Square, ..style.clone() });
        assert_eq!(tint, 1.0);
    }
}
