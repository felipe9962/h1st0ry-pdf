//! Paths in user space and their flattening into device-space outlines.

use std::sync::Arc;

use crate::flat::{Flat, Flats};
use crate::geom::{Matrix, Point, Rect};
use crate::raster::{FillRule, Raster};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verb {
    Move,
    Line,
    Quad,
    Cubic,
    Close,
}

#[derive(Clone, Default, Debug)]
pub struct Path {
    pub verbs: Vec<Verb>,
    pub pts: Vec<Point>,
    start: Point,
    cur: Point,
    has_cur: bool,
    /// Whether a contour is being built: there is a current point and nothing has been closed since.
    open: bool,
    /// The path as polygons, for a path that is shared and so never changes: the outline of a
    /// letter, which is filled again and again (see [`crate::flat`]).
    flats: Flats,
}

/// Flattening tolerance in device pixels.
pub const TOLERANCE: f64 = 0.02;

impl Path {
    pub fn new() -> Path {
        Path::default()
    }

    pub fn clear(&mut self) {
        self.verbs.clear();
        self.pts.clear();
        self.has_cur = false;
        self.open = false;
        if !self.flats.is_empty() {
            self.flats = Flats::default();
        }
    }

    /// The polygon of a shared path that is fine enough for the scales of `level` (see
    /// [`crate::flat`]), made the first time it is asked for. `None` for a path that goes twice
    /// over some place, which only the sweep fills as it should.
    pub(crate) fn flat(self: &Arc<Path>, level: usize) -> Option<&Arc<Flat>> {
        self.flats.get(self, level)
    }

    pub fn is_empty(&self) -> bool {
        self.verbs.is_empty()
    }

    pub fn current(&self) -> Option<Point> {
        if self.has_cur { Some(self.cur) } else { None }
    }

    pub fn move_to(&mut self, x: f64, y: f64) {
        // A move right after a move replaces it.
        if self.verbs.last() == Some(&Verb::Move) {
            self.pts.pop();
            self.verbs.pop();
        }
        self.verbs.push(Verb::Move);
        self.pts.push(Point::new(x, y));
        self.start = Point::new(x, y);
        self.cur = self.start;
        self.has_cur = true;
        self.open = true;
    }

    /// Begins the contour that goes on without a move: where the one just closed began, or at
    /// `(x, y)` when there is none.
    #[cold]
    fn begin(&mut self, x: f64, y: f64) {
        let p = if self.has_cur { self.start } else { Point::new(x, y) };
        self.move_to(p.x, p.y);
    }

    pub fn line_to(&mut self, x: f64, y: f64) {
        if !self.open {
            let fresh = !self.has_cur;
            self.begin(x, y);
            if fresh {
                return;
            }
        }
        self.verbs.push(Verb::Line);
        self.pts.push(Point::new(x, y));
        self.cur = Point::new(x, y);
    }

    pub fn quad_to(&mut self, x1: f64, y1: f64, x: f64, y: f64) {
        if !self.open {
            self.begin(x1, y1);
        }
        self.verbs.push(Verb::Quad);
        self.pts.push(Point::new(x1, y1));
        self.pts.push(Point::new(x, y));
        self.cur = Point::new(x, y);
    }

    pub fn cubic_to(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, x: f64, y: f64) {
        if !self.open {
            self.begin(x1, y1);
        }
        self.verbs.push(Verb::Cubic);
        self.pts.push(Point::new(x1, y1));
        self.pts.push(Point::new(x2, y2));
        self.pts.push(Point::new(x, y));
        self.cur = Point::new(x, y);
    }

    pub fn close(&mut self) {
        if !self.has_cur || self.verbs.last() == Some(&Verb::Close) {
            return;
        }
        self.verbs.push(Verb::Close);
        self.cur = self.start;
        self.open = false;
    }

    pub fn rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        self.move_to(x, y);
        self.line_to(x + w, y);
        self.line_to(x + w, y + h);
        self.line_to(x, y + h);
        self.close();
    }

    /// Adds `other`, which begins with a move, as if what built it had gone on building this path
    /// instead. Any other path is left out.
    pub fn extend(&mut self, other: &Path) {
        if other.verbs.first() != Some(&Verb::Move) {
            return;
        }
        // A move right after a move replaces it.
        if self.verbs.last() == Some(&Verb::Move) {
            self.pts.pop();
            self.verbs.pop();
        }
        self.verbs.extend_from_slice(&other.verbs);
        self.pts.extend_from_slice(&other.pts);
        self.start = other.start;
        self.cur = other.cur;
        self.has_cur = other.has_cur;
        self.open = other.open;
    }

    /// Bounding box of all control points.
    pub fn bounds(&self) -> Rect {
        let mut r = Rect::EMPTY;
        for p in &self.pts {
            r.add_point(p.x, p.y);
        }
        r
    }

    /// Appends `other` transformed by `m`.
    pub fn append(&mut self, other: &Path, m: &Matrix) {
        let mut i = 0;
        for v in &other.verbs {
            match v {
                Verb::Move => {
                    let p = m.apply(other.pts[i].x, other.pts[i].y);
                    self.move_to(p.x, p.y);
                    i += 1;
                }
                Verb::Line => {
                    let p = m.apply(other.pts[i].x, other.pts[i].y);
                    self.line_to(p.x, p.y);
                    i += 1;
                }
                Verb::Quad => {
                    let a = m.apply(other.pts[i].x, other.pts[i].y);
                    let b = m.apply(other.pts[i + 1].x, other.pts[i + 1].y);
                    self.quad_to(a.x, a.y, b.x, b.y);
                    i += 2;
                }
                Verb::Cubic => {
                    let a = m.apply(other.pts[i].x, other.pts[i].y);
                    let b = m.apply(other.pts[i + 1].x, other.pts[i + 1].y);
                    let c = m.apply(other.pts[i + 2].x, other.pts[i + 2].y);
                    self.cubic_to(a.x, a.y, b.x, b.y, c.x, c.y);
                    i += 3;
                }
                Verb::Close => self.close(),
            }
        }
    }

    /// If the path is a single axis-aligned rectangle (as written by `re`
    /// or four lines), returns it.
    pub fn as_rect(&self) -> Option<Rect> {
        let v = &self.verbs;
        let n = v.len();
        let lines_ok = match n {
            4 => v[0] == Verb::Move && v[1..4].iter().all(|x| *x == Verb::Line),
            5 => {
                v[0] == Verb::Move
                    && v[1..4].iter().all(|x| *x == Verb::Line)
                    && (v[4] == Verb::Close || (v[4] == Verb::Line && self.pts[4] == self.pts[0]))
            }
            6 => v[0] == Verb::Move && v[1..5].iter().all(|x| *x == Verb::Line) && v[5] == Verb::Close && self.pts[4] == self.pts[0],
            _ => false,
        };
        if !lines_ok {
            return None;
        }
        let p = &self.pts;
        let a = p[0].x == p[1].x && p[1].y == p[2].y && p[2].x == p[3].x && p[3].y == p[0].y;
        let b = p[0].y == p[1].y && p[1].x == p[2].x && p[2].y == p[3].y && p[3].x == p[0].x;
        if a || b { Some(Rect::from_corners(p[0].x, p[0].y, p[2].x, p[2].y)) } else { None }
    }

    /// Whether filling the path, transformed by `m`, is sure to paint all of `r`: nothing of its
    /// outline comes into `r`, which is inside by `rule`. A curve is taken for all that its control
    /// points enclose, and by halves when that reaches `r`: one that passes very close can make
    /// this say no, and nothing makes it say yes amiss.
    pub fn covers(&self, m: &Matrix, rule: FillRule, r: &Rect) -> bool {
        if r.is_empty() {
            return false;
        }
        let mut turns = Turns { r: *r, mid: Point::new(0.5 * (r.x0 + r.x1), 0.5 * (r.y0 + r.y1)), n: 0 };
        self.keeps_out(m, &mut turns)
            && match rule {
                FillRule::NonZero => turns.n != 0,
                FillRule::EvenOdd => turns.n & 1 != 0,
            }
    }

    /// Whether nothing of the outline of the path, transformed by `m`, comes within `reach` of `r`:
    /// a line drawn along it that spreads no further leaves no ink there. Curves are taken as in
    /// [`Path::covers`], and every contour for a closed one: this can say no of an outline that
    /// keeps away, and never yes of one that comes in.
    pub fn misses(&self, m: &Matrix, r: &Rect, reach: f64) -> bool {
        if r.is_empty() {
            return true;
        }
        if !(reach >= 0.0 && reach.is_finite()) {
            return false;
        }
        let r = Rect::new(r.x0 - reach, r.y0 - reach, r.x1 + reach, r.y1 + reach);
        self.keeps_out(m, &mut Turns { r, mid: Point::new(0.5 * (r.x0 + r.x1), 0.5 * (r.y0 + r.y1)), n: 0 })
    }

    /// Whether the outline of the path, transformed by `m` and with its contours closed, is sure to
    /// keep out of the rectangle of `turns`, which is told how it goes around its middle.
    fn keeps_out(&self, m: &Matrix, turns: &mut Turns) -> bool {
        // Where the contour began, where it has got to, and whether anything is drawn in it yet.
        let (mut first, mut cur, mut open) = (turns.mid, turns.mid, false);
        let mut i = 0;
        for v in &self.verbs {
            let n = match v {
                Verb::Move | Verb::Line => 1,
                Verb::Quad => 2,
                Verb::Cubic => 3,
                Verb::Close => 0,
            };
            let Some(pts) = self.pts.get(i..i + n) else { return false };
            i += n;
            let mut hull = [cur; 4];
            for (h, p) in hull[1..].iter_mut().zip(pts) {
                *h = m.apply(p.x, p.y);
            }
            if n == 0 || *v == Verb::Move {
                // Filling closes what was left open.
                if open && !turns.piece(&[cur, first], 0.0, 0) {
                    return false;
                }
                if n == 1 {
                    first = hull[1];
                }
                (cur, open) = (first, false);
                continue;
            }
            if !open {
                (first, open) = (cur, true);
            }
            // The polyline that stands for a curve is all within what the control points enclose,
            // but only this close to the halves of the curve.
            let slack = match v {
                Verb::Quad => 0.25 * square(bend(hull[0], hull[1], hull[2])).sqrt(),
                Verb::Cubic => 0.75 * square(bend(hull[0], hull[1], hull[2])).max(square(bend(hull[1], hull[2], hull[3]))).sqrt(),
                _ => 0.0,
            };
            if !turns.piece(&hull[..=n], TOLERANCE.max(slack / (MAX_SEGMENTS * MAX_SEGMENTS)), HALVINGS) {
                return false;
            }
            cur = hull[n];
        }
        !open || turns.piece(&[cur, first], 0.0, 0)
    }

    /// Flattens the path, transformed by `m`, into `r` for filling.
    pub fn fill_into(&self, m: &Matrix, r: &mut Raster) {
        let clip = r.clip();
        let guard = Rect::new(clip.x0 as f64 - 1.0, clip.y0 as f64 - 1.0, clip.x1 as f64 + 1.0, clip.y1 as f64 + 1.0);
        let mut i = 0;
        let mut cur = Point::new(0.0, 0.0);
        for v in &self.verbs {
            match v {
                Verb::Move => {
                    cur = m.apply(self.pts[i].x, self.pts[i].y);
                    r.move_to(cur.x, cur.y);
                    i += 1;
                }
                Verb::Line => {
                    cur = m.apply(self.pts[i].x, self.pts[i].y);
                    r.line_to(cur.x, cur.y);
                    i += 1;
                }
                Verb::Quad => {
                    let p = [cur, m.apply(self.pts[i].x, self.pts[i].y), m.apply(self.pts[i + 1].x, self.pts[i + 1].y)];
                    append(&quad(p, &guard, TOLERANCE), r.points());
                    cur = p[2];
                    i += 2;
                }
                Verb::Cubic => {
                    let at = |k: usize| m.apply(self.pts[i + k].x, self.pts[i + k].y);
                    let p = [cur, at(0), at(1), at(2)];
                    append(&cubic(p, &guard, TOLERANCE), r.points());
                    cur = p[3];
                    i += 3;
                }
                Verb::Close => r.close(),
            }
        }
        r.close();
    }
}

const MAX_SEGMENTS: f64 = 4096.0;

/// How many times [`Path::covers`] halves a curve to see that it keeps out of a rectangle.
const HALVINGS: u32 = 3;

/// The times an outline that keeps out of a rectangle goes around its middle.
struct Turns {
    r: Rect,
    mid: Point,
    n: i32,
}

impl Turns {
    /// Whether a line can be drawn with the points `p` on one side of it and the rectangle, grown
    /// by `slack`, wholly on the other: nothing of what the points enclose is in the rectangle.
    fn apart(&self, p: &[Point], slack: f64) -> bool {
        let r = Rect::new(self.r.x0 - slack, self.r.y0 - slack, self.r.x1 + slack, self.r.y1 + slack);
        if !p.iter().all(|q| q.x.is_finite() && q.y.is_finite()) {
            return false;
        }
        if p.iter().all(|q| q.x < r.x0) || p.iter().all(|q| q.x > r.x1) || p.iter().all(|q| q.y < r.y0) || p.iter().all(|q| q.y > r.y1) {
            return true;
        }
        let corners = [(r.x0, r.y0), (r.x1, r.y0), (r.x1, r.y1), (r.x0, r.y1)];
        for (i, a) in p.iter().enumerate() {
            for b in &p[i + 1..] {
                let (dx, dy) = (b.x - a.x, b.y - a.y);
                if dx == 0.0 && dy == 0.0 {
                    continue;
                }
                let side = |x: f64, y: f64| dx * (y - a.y) - dy * (x - a.x);
                let (lo, hi) = p.iter().fold((0.0f64, 0.0f64), |(lo, hi), q| (lo.min(side(q.x, q.y)), hi.max(side(q.x, q.y))));
                let (rlo, rhi) = corners.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), c| (lo.min(side(c.0, c.1)), hi.max(side(c.0, c.1))));
                if hi <= 0.0 && rlo > 0.0 || lo >= 0.0 && rhi < 0.0 {
                    return true;
                }
            }
        }
        false
    }

    /// Adds a piece of outline with control points `p`, halving it up to `halvings` times: no, if
    /// it may still come into the rectangle. Halves are kept `slack` away from it.
    fn piece(&mut self, p: &[Point], slack: f64, halvings: u32) -> bool {
        self.part(p, 0.0, slack, halvings)
    }

    fn part(&mut self, p: &[Point], now: f64, slack: f64, halvings: u32) -> bool {
        if self.apart(p, now) {
            // Out of the rectangle, the piece goes around the middle as its chord does.
            let (a, b, m) = (p[0], p[p.len() - 1], self.mid);
            if (a.y <= m.y) != (b.y <= m.y) {
                let side = (b.x - a.x) * (m.y - a.y) - (b.y - a.y) * (m.x - a.x);
                if a.y <= m.y {
                    self.n += (side > 0.0) as i32;
                } else {
                    self.n -= (side < 0.0) as i32;
                }
            }
            return true;
        }
        if halvings == 0 || p.len() < 3 || !slack.is_finite() {
            return false;
        }
        let mid = |a: Point, b: Point| Point::new(0.5 * (a.x + b.x), 0.5 * (a.y + b.y));
        if p.len() == 3 {
            let (a, b) = (mid(p[0], p[1]), mid(p[1], p[2]));
            let c = mid(a, b);
            self.part(&[p[0], a, c], slack, slack, halvings - 1) && self.part(&[c, b, p[2]], slack, slack, halvings - 1)
        } else {
            let (a, b, c) = (mid(p[0], p[1]), mid(p[1], p[2]), mid(p[2], p[3]));
            let (d, e) = (mid(a, b), mid(b, c));
            let f = mid(d, e);
            self.part(&[p[0], a, d, f], slack, slack, halvings - 1) && self.part(&[f, e, c, p[3]], slack, slack, halvings - 1)
        }
    }
}

/// A curve as a polynomial in t from 0 to 1, and the points to replace it with.
struct Curve {
    /// Coefficients of t³, t², t and 1.
    c: [[f64; 2]; 4],
    /// Its end point, which rounding must not move.
    end: [f64; 2],
    segments: i32,
}

impl Curve {
    /// The point after segment `k` of the first `segments - 1`.
    #[inline(always)]
    fn point(&self, k: i32, step: f64) -> [f64; 2] {
        // Forward differencing would drift; evaluate directly.
        let t = k as f64 * step;
        let [a, b, c, d] = &self.c;
        [((a[0] * t + b[0]) * t + c[0]) * t + d[0], ((a[1] * t + b[1]) * t + c[1]) * t + d[1]]
    }

    /// Calls `out` with every point after the first.
    fn each(&self, out: &mut dyn FnMut(f64, f64)) {
        let step = 1.0 / self.segments as f64;
        for k in 1..self.segments {
            let [x, y] = self.point(k, step);
            out(x, y);
        }
        out(self.end[0], self.end[1]);
    }
}

/// Appends every point of a curve after the first.
#[inline]
fn append(c: &Curve, out: &mut Vec<[f64; 2]>) {
    let step = 1.0 / c.segments as f64;
    out.reserve(c.segments as usize);
    out.extend((1..c.segments).map(|k| c.point(k, step)));
    out.push(c.end);
}

/// True when the box of the given points lies entirely on one side of
/// `guard`, so only the end points matter for filling.
#[inline]
fn outside(guard: &Rect, pts: &[Point]) -> bool {
    let p = pts[0];
    if p.x >= guard.x0 && p.x <= guard.x1 && p.y >= guard.y0 && p.y <= guard.y1 {
        return false;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for p in pts {
        x0 = x0.min(p.x);
        x1 = x1.max(p.x);
        y0 = y0.min(p.y);
        y1 = y1.max(p.y);
    }
    x1 < guard.x0 || x0 > guard.x1 || y1 < guard.y0 || y0 > guard.y1
}

/// p0 - 2 p1 + p2
#[inline(always)]
fn bend(p0: Point, p1: Point, p2: Point) -> [f64; 2] {
    [p0.x - 2.0 * p1.x + p2.x, p0.y - 2.0 * p1.y + p2.y]
}

#[inline(always)]
fn square(d: [f64; 2]) -> f64 {
    d[0] * d[0] + d[1] * d[1]
}

/// Segments that keep a curve within `1 / per` of its polyline when `a` and `b` bound its bends.
#[inline(always)]
fn segments(a: [f64; 2], b: [f64; 2], per: f64, guard: &Rect, pts: &[Point]) -> i32 {
    let mut dd = square(a).max(square(b)).sqrt();
    if !(square(a) + square(b)).is_finite() {
        // Coordinates so large that the squares overflowed, or not numbers at all.
        dd = a[0].hypot(a[1]).max(b[0].hypot(b[1]));
        if !(a[0] + a[1] + b[0] + b[1]).is_finite() || !dd.is_finite() {
            return 1;
        }
    }
    if outside(guard, pts) {
        return 1;
    }
    let n = (dd * per).sqrt().min(MAX_SEGMENTS);
    let k = n as i32;
    (k + ((k as f64) < n) as i32).max(1)
}

#[inline]
fn quad(p: [Point; 3], guard: &Rect, tol: f64) -> Curve {
    let [p0, p1, p2] = p;
    let d = bend(p0, p1, p2);
    let c = [[0.0; 2], d, [2.0 * (p1.x - p0.x), 2.0 * (p1.y - p0.y)], [p0.x, p0.y]];
    Curve { c, end: [p2.x, p2.y], segments: segments(d, d, 0.25 / tol, guard, &p) }
}

#[inline]
fn cubic(p: [Point; 4], guard: &Rect, tol: f64) -> Curve {
    let [p0, p1, p2, p3] = p;
    let (d, e) = (bend(p0, p1, p2), bend(p1, p2, p3));
    let c = [
        [e[0] - d[0], e[1] - d[1]],
        [3.0 * d[0], 3.0 * d[1]],
        [3.0 * (p1.x - p0.x), 3.0 * (p1.y - p0.y)],
        [p0.x, p0.y],
    ];
    Curve { c, end: [p3.x, p3.y], segments: segments(d, e, 0.75 / tol, guard, &p) }
}

/// Emits the points of a quadratic curve after `p0` (the end point included).
pub fn flatten_quad(p0: Point, p1: Point, p2: Point, guard: &Rect, tol: f64, out: &mut dyn FnMut(f64, f64)) {
    quad([p0, p1, p2], guard, tol).each(out);
}

/// Emits the points of a cubic curve after `p0` (the end point included).
pub fn flatten_cubic(p0: Point, p1: Point, p2: Point, p3: Point, guard: &Rect, tol: f64, out: &mut dyn FnMut(f64, f64)) {
    cubic([p0, p1, p2, p3], guard, tol).each(out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::IRect;

    /// Random numbers (xorshift).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() * n as f64) as usize % n
        }
    }

    fn turn(deg: f64, cx: f64, cy: f64) -> Matrix {
        let (s, c) = deg.to_radians().sin_cos();
        Matrix { a: c, b: s, c: -s, d: c, e: cx - c * cx + s * cy, f: cy - s * cx - c * cy }
    }

    const SAME: Matrix = Matrix { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: 0.0, f: 0.0 };

    fn square(x0: f64, y0: f64, x1: f64, y1: f64, back: bool) -> Path {
        let mut p = Path::new();
        p.move_to(x0, y0);
        if back {
            p.line_to(x0, y1);
            p.line_to(x1, y1);
            p.line_to(x1, y0);
        } else {
            p.line_to(x1, y0);
            p.line_to(x1, y1);
            p.line_to(x0, y1);
        }
        p.close();
        p
    }

    /// A circle of `arcs` cubic curves.
    fn circle(cx: f64, cy: f64, r: f64, arcs: usize, back: bool) -> Path {
        let step = std::f64::consts::TAU / arcs as f64 * if back { -1.0 } else { 1.0 };
        let h = 4.0 / 3.0 * (step / 4.0).tan();
        let at = |k: usize| (k as f64 * step).sin_cos();
        let mut p = Path::new();
        p.move_to(cx + r, cy);
        for k in 0..arcs {
            let ((s0, c0), (s1, c1)) = (at(k), at(k + 1));
            p.cubic_to(
                cx + r * (c0 - h * s0),
                cy + r * (s0 + h * c0),
                cx + r * (c1 + h * s1),
                cy + r * (s1 - h * c1),
                cx + r * c1,
                cy + r * s1,
            );
        }
        p.close();
        p
    }

    #[test]
    fn what_covers_all_of_a_rectangle() {
        let r = Rect::new(100.0, 100.0, 300.0, 200.0);
        let both = |p: &Path, m: &Matrix| (p.covers(m, FillRule::NonZero, &r), p.covers(m, FillRule::EvenOdd, &r));
        // Rectangles around it, as they come and turned.
        assert_eq!(both(&square(100.0, 100.0, 300.0, 200.0, false), &SAME), (false, false));
        assert_eq!(both(&square(99.0, 99.0, 301.0, 201.0, false), &SAME), (true, true));
        assert_eq!(both(&square(99.0, 99.0, 301.0, 201.0, true), &SAME), (true, true));
        assert_eq!(both(&square(-500.0, -500.0, 900.0, 900.0, false), &turn(31.0, 200.0, 150.0)), (true, true));
        assert_eq!(both(&square(90.0, 90.0, 310.0, 210.0, false), &turn(1.0, 200.0, 150.0)), (true, true));
        // Turned further, a corner is left out.
        assert_eq!(both(&square(90.0, 90.0, 310.0, 210.0, false), &turn(9.0, 200.0, 150.0)), (false, false));
        // Beside it, and with only a part of it inside.
        assert_eq!(both(&square(400.0, 90.0, 900.0, 210.0, false), &SAME), (false, false));
        assert_eq!(both(&square(90.0, 90.0, 200.0, 210.0, false), &SAME), (false, false));
        // A triangle.
        let mut t = Path::new();
        t.move_to(-1000.0, 0.0);
        t.line_to(1500.0, 0.0);
        t.line_to(200.0, 900.0);
        assert_eq!(both(&t, &SAME), (true, true));
        // The side that filling adds to close it goes through the rectangle.
        let mut c = Path::new();
        c.move_to(-50.0, 50.0);
        c.line_to(400.0, 50.0);
        c.line_to(400.0, 250.0);
        assert_eq!(both(&c, &SAME), (false, false));
        // Twice around: inside by one rule, outside by the other.
        let mut twice = square(0.0, 0.0, 400.0, 300.0, false);
        twice.extend(&square(50.0, 50.0, 350.0, 250.0, false));
        assert_eq!(both(&twice, &SAME), (true, false));
        // There and back: a hole.
        let mut hole = square(0.0, 0.0, 400.0, 300.0, false);
        hole.extend(&square(50.0, 50.0, 350.0, 250.0, true));
        assert_eq!(both(&hole, &SAME), (false, false));
        // Circles: far around, close around (seen only by halves), and too small.
        let far = (300.0f64 - 200.0).hypot(200.0 - 150.0);
        for arcs in [4, 8] {
            for back in [false, true] {
                assert_eq!(both(&circle(200.0, 150.0, 3.0 * far, arcs, back), &SAME), (true, true), "{arcs} {back}");
                assert_eq!(both(&circle(200.0, 150.0, 1.03 * far, arcs, back), &SAME), (true, true), "{arcs} {back}");
                assert_eq!(both(&circle(200.0, 150.0, 0.99 * far, arcs, back), &SAME), (false, false), "{arcs} {back}");
            }
        }
        // Quadratic curves.
        let mut q = Path::new();
        q.move_to(-400.0, 150.0);
        q.quad_to(200.0, -900.0, 800.0, 150.0);
        q.quad_to(200.0, 1200.0, -400.0, 150.0);
        assert_eq!(both(&q, &SAME), (true, true));
        // Nothing, and what is not a number.
        assert_eq!(both(&Path::new(), &SAME), (false, false));
        let mut odd = square(99.0, 99.0, 301.0, 201.0, false);
        odd.pts[2].x = f64::NAN;
        assert_eq!(both(&odd, &SAME), (false, false));
        let mut odd = square(99.0, 99.0, 301.0, 201.0, false);
        odd.pts[2].x = f64::INFINITY;
        assert_eq!(both(&odd, &SAME), (false, false));
        assert!(!square(0.0, 0.0, 400.0, 300.0, false).covers(&SAME, FillRule::NonZero, &Rect::new(100.0, 100.0, 100.0, 200.0)));
    }

    /// What it says is covered, the rasteriser paints whole; and it does say so of what is clearly covered.
    #[test]
    fn covered_is_painted_whole() {
        let mut rng = Rng(0x9e3779b97f4a7c15);
        let clip = IRect { x0: 0, y0: 0, x1: 64, y1: 48 };
        let mut raster = Raster::new();
        let (mut yes, mut no) = (0, 0);
        for round in 0..6000 {
            let (x0, y0) = (rng.below(40) as i32, rng.below(30) as i32);
            let lim = IRect { x0, y0, x1: x0 + 1 + rng.below(24) as i32, y1: y0 + 1 + rng.below(18) as i32 };
            let (cx, cy) = (0.5 * (lim.x0 + lim.x1) as f64, 0.5 * (lim.y0 + lim.y1) as f64);
            let reach = 0.5 * ((lim.x1 - lim.x0) as f64).hypot((lim.y1 - lim.y0) as f64);
            // From much too small to much larger than needed, about a centre that wanders.
            let size = reach * (0.3 + 2.5 * rng.next());
            let (ox, oy) = (cx + reach * (rng.next() - 0.5), cy + reach * (rng.next() - 0.5));
            let mut path = match rng.below(4) {
                0 => square(ox - size, oy - size, ox + size, oy + size, rng.below(2) == 0),
                1 => circle(ox, oy, size, 3 + rng.below(8), rng.below(2) == 0),
                2 => {
                    let mut p = Path::new();
                    let n = 3 + rng.below(6);
                    let turns = 1 + rng.below(2);
                    for k in 0..n {
                        let (s, c) = (std::f64::consts::TAU * (turns * k) as f64 / n as f64).sin_cos();
                        let d = size * (0.6 + 0.8 * rng.next());
                        if k == 0 { p.move_to(ox + d * c, oy + d * s) } else { p.line_to(ox + d * c, oy + d * s) }
                    }
                    p
                }
                _ => {
                    let mut p = Path::new();
                    p.move_to(ox - size, oy);
                    p.quad_to(ox + size * (rng.next() - 0.5), oy - 3.0 * size * rng.next(), ox + size, oy);
                    p.cubic_to(ox + 2.0 * size * rng.next(), oy + size, ox, oy + 3.0 * size * rng.next(), ox - size, oy + size * rng.next());
                    p
                }
            };
            if rng.below(5) == 0 {
                path.extend(&square(ox - 0.5 * size, oy - 0.5 * size, ox + 0.5 * size, oy + 0.5 * size, rng.below(2) == 0));
            }
            let m = turn(360.0 * rng.next(), cx, cy);
            let rule = if rng.below(2) == 0 { FillRule::NonZero } else { FillRule::EvenOdd };
            let within = Rect::new(lim.x0 as f64 + 2e-7, lim.y0 as f64 + 2e-7, lim.x1 as f64 - 2e-7, lim.y1 as f64 - 2e-7);
            let says = path.covers(&m, rule, &within);
            raster.begin(clip);
            path.fill_into(&m, &mut raster);
            let cov = raster.finish(rule);
            let whole = (lim.y0..lim.y1).all(|y| (lim.x0..lim.x1).all(|x| cov.at(x, y) == 1.0));
            assert!(!says || whole, "round {round}: said covered, painted less");
            // A square or a circle with room to spare, alone, has to be seen.
            let clear = path.verbs.len() <= 12 && path.verbs.iter().filter(|v| **v == Verb::Move).count() == 1;
            let d = (ox - cx).hypot(oy - cy);
            if clear && path.verbs.contains(&Verb::Cubic) && !path.verbs.contains(&Verb::Quad) && size > 1.05 * (reach + d) + 1.0 {
                assert!(says, "round {round}: a circle well around it");
            }
            if says { yes += 1 } else { no += 1 }
        }
        assert!(yes > 500 && no > 500, "{yes} {no}");
    }

    /// Where it says that a line misses, the stroke leaves nothing; and it does say so of what
    /// goes around from well away.
    #[test]
    fn what_misses_leaves_no_ink() {
        use crate::stroke::{Cap, Join, StrokeStyle, stroke_into};
        let mut rng = Rng(0x2545f4914f6cdd1d);
        let clip = IRect { x0: 0, y0: 0, x1: 64, y1: 48 };
        let mut raster = Raster::new();
        let (mut yes, mut no) = (0, 0);
        for round in 0..6000 {
            let (x0, y0) = (rng.below(40) as i32, rng.below(30) as i32);
            let lim = IRect { x0, y0, x1: x0 + 1 + rng.below(24) as i32, y1: y0 + 1 + rng.below(18) as i32 };
            let (cx, cy) = (0.5 * (lim.x0 + lim.x1) as f64, 0.5 * (lim.y0 + lim.y1) as f64);
            let half = 0.5 * ((lim.x1 - lim.x0) as f64).hypot((lim.y1 - lim.y0) as f64);
            let size = half * (0.3 + 4.0 * rng.next());
            let (ox, oy) = (cx + half * (rng.next() - 0.5), cy + half * (rng.next() - 0.5));
            let kind = rng.below(4);
            let mut path = match kind {
                0 => square(ox - size, oy - size, ox + size, oy + size, rng.below(2) == 0),
                1 => circle(ox, oy, size, 3 + rng.below(8), rng.below(2) == 0),
                2 => {
                    // Left open: what closes it for a fill is no part of the line.
                    let mut p = Path::new();
                    let n = 2 + rng.below(6);
                    for k in 0..n {
                        let (s, c) = (std::f64::consts::TAU * k as f64 / n as f64).sin_cos();
                        let d = size * (0.6 + 0.8 * rng.next());
                        if k == 0 { p.move_to(ox + d * c, oy + d * s) } else { p.line_to(ox + d * c, oy + d * s) }
                    }
                    p
                }
                _ => {
                    let mut p = Path::new();
                    p.move_to(ox - size, oy);
                    p.quad_to(ox + size * (rng.next() - 0.5), oy - 3.0 * size * rng.next(), ox + size, oy);
                    p.cubic_to(ox + 2.0 * size * rng.next(), oy + size, ox, oy + 3.0 * size * rng.next(), ox - size, oy + size * rng.next());
                    p
                }
            };
            if rng.below(5) == 0 {
                path.extend(&square(ox - 0.5 * size, oy - 0.5 * size, ox + 0.5 * size, oy + 0.5 * size, rng.below(2) == 0));
            }
            let line = StrokeStyle {
                width: 0.2 + 5.0 * rng.next(),
                cap: [Cap::Butt, Cap::Round, Cap::Square][rng.below(3)],
                join: [Join::Miter, Join::Round, Join::Bevel][rng.below(3)],
                miter_limit: 1.0 + 9.0 * rng.next(),
                ..StrokeStyle::default()
            };
            let m = turn(360.0 * rng.next(), cx, cy);
            // As far as joins and caps go from the outline, and the pixels that touch them.
            let reach = 0.5 * line.width * line.miter_limit.max(1.5) + 2.0;
            let says = path.misses(&m, &lim.to_rect(), reach);
            raster.begin(clip);
            stroke_into(&path, &line, &m, &mut raster);
            let cov = raster.finish(FillRule::NonZero);
            let none = (lim.y0..lim.y1).all(|y| (lim.x0..lim.x1).all(|x| cov.at(x, y) == 0.0));
            assert!(!says || none, "round {round}: said to miss, and left ink");
            // A square or a circle with room to spare, alone, has to be seen to go around.
            let alone = path.verbs.iter().filter(|v| **v == Verb::Move).count() == 1;
            // The corners of what it must keep out of are this far from the middle of the shape.
            let far = (ox - cx).hypot(oy - cy) + half + reach * std::f64::consts::SQRT_2;
            if alone && kind == 0 && size > far + 1.0 {
                assert!(says, "round {round}: a square well around it");
            }
            if alone && kind == 1 && size > 1.05 * far + 1.0 {
                assert!(says, "round {round}: a circle well around it");
            }
            if says { yes += 1 } else { no += 1 }
        }
        assert!(yes > 300 && no > 300, "{yes} {no}");
        // No rectangle: nothing to miss. A reach that is no number: no saying.
        let around = square(0.0, 0.0, 400.0, 300.0, false);
        assert!(around.misses(&SAME, &Rect::new(100.0, 100.0, 100.0, 200.0), 1.0));
        assert!(around.misses(&SAME, &Rect::new(100.0, 100.0, 300.0, 200.0), 50.0));
        assert!(!around.misses(&SAME, &Rect::new(100.0, 100.0, 300.0, 200.0), 150.0));
        assert!(!around.misses(&SAME, &Rect::new(100.0, 100.0, 300.0, 200.0), f64::NAN));
        assert!(!around.misses(&SAME, &Rect::new(100.0, 100.0, 300.0, 200.0), -1.0));
    }
}
