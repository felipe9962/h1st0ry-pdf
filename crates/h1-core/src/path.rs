//! Paths in user space and their flattening into device-space outlines.

use crate::geom::{Matrix, Point, Rect};
use crate::raster::Raster;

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
