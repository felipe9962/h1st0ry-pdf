//! Stroking: turns a path, a line style and a matrix into filled outlines.
//!
//! The pen is a circle in user space, so every piece (one quad per segment,
//! one wedge per join, one polygon per cap) is built there and then mapped to
//! device space; non-uniform matrices give the elliptical pen for free. All
//! pieces share one orientation and are filled with the non-zero rule, which
//! the rasteriser resolves as a true union.

use crate::geom::{Matrix, Point, Rect};
use crate::path::{Path, TOLERANCE, Verb};
use crate::raster::Raster;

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
}

impl Default for StrokeStyle {
    fn default() -> StrokeStyle {
        StrokeStyle { width: 1.0, cap: Cap::Butt, join: Join::Miter, miter_limit: 10.0, dash: std::sync::Arc::from([]), dash_phase: 0.0 }
    }
}

/// Dash patterns whose period is below this many device pixels are not
/// drawn dash by dash: the stroke is drawn solid and its coverage is scaled
/// by the inked fraction of the pattern, which is what such a line averages
/// to in every pixel.
const MIN_DASH_PERIOD_PX: f64 = 1.0 / 32.0;

struct Poly {
    pts: Vec<Point>,
    /// `smooth[i]`: vertex `i` lies inside a flattened curve.
    smooth: Vec<bool>,
    closed: bool,
    /// Direction used for caps when all points coincide.
    tangent: Point,
}

struct Ctx<'a> {
    r: &'a mut Raster,
    m: Matrix,
    hw: f64,
    cap: Cap,
    join: Join,
    miter_limit: f64,
    /// Arc step angle for the pen radius.
    step: f64,
    buf: Vec<Point>,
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

impl Ctx<'_> {
    /// Emits the polygon in `self.buf` with a normalised orientation.
    fn emit(&mut self) {
        let p = &self.buf;
        if p.len() < 3 {
            self.buf.clear();
            return;
        }
        let mut area = 0.0;
        let o = p[0];
        for i in 1..p.len() - 1 {
            area += (p[i].x - o.x) * (p[i + 1].y - o.y) - (p[i + 1].x - o.x) * (p[i].y - o.y);
        }
        self.dev.clear();
        if area >= 0.0 {
            for q in p.iter() {
                let d = self.m.apply(q.x, q.y);
                self.dev.push([d.x, d.y]);
            }
        } else {
            for q in p.iter().rev() {
                let d = self.m.apply(q.x, q.y);
                self.dev.push([d.x, d.y]);
            }
        }
        self.r.polygon(&self.dev);
        self.buf.clear();
    }

    /// Pushes the interior points of an arc around `c` starting at offset
    /// `u0` and sweeping `sweep` radians. The interior points sit slightly
    /// outside the circle so that the polygon has the area of the sector
    /// (chords alone would lose a constant fraction of small dots).
    fn arc(&mut self, c: Point, u0: Point, sweep: f64, min_steps: usize) {
        let n = ((sweep.abs() / self.step).ceil() as usize).max(min_steps).max(1);
        if n < 2 {
            return;
        }
        let th = sweep.abs() / n as f64;
        let ratio = th / th.sin();
        let k = if n == 2 { ratio } else { (-1.0 + (1.0 + (n - 2) as f64 * n as f64 * ratio).sqrt()) / (n - 2) as f64 };
        for i in 1..n {
            let a = sweep * i as f64 / n as f64;
            let (s, co) = a.sin_cos();
            self.buf.push(Point::new(c.x + k * (u0.x * co - u0.y * s), c.y + k * (u0.x * s + u0.y * co)));
        }
    }

    fn join(&mut self, v: Point, d0: Point, d1: Point, smooth: bool) {
        let cross = d0.x * d1.y - d0.y * d1.x;
        let dot = d0.x * d1.x + d0.y * d1.y;
        if cross.abs() < 1e-12 && dot > 0.0 {
            return;
        }
        let sigma = if cross > 0.0 { -1.0 } else { 1.0 };
        let o0 = mul(left(d0), sigma * self.hw);
        let o1 = mul(left(d1), sigma * self.hw);
        let kind = if smooth { Join::Round } else { self.join };
        self.buf.push(v);
        self.buf.push(add(v, o0));
        match kind {
            Join::Round => {
                let sweep = (o0.x * o1.y - o0.y * o1.x).atan2(o0.x * o1.x + o0.y * o1.y);
                // A full reversal has no defined side; sweep half a turn.
                let sweep = if dot < 0.0 && cross.abs() < 1e-12 { std::f64::consts::PI } else { sweep };
                self.arc(v, o0, sweep, 1);
            }
            Join::Miter => {
                let lim = self.miter_limit;
                if 1.0 + dot > 1e-9 && lim * lim * (1.0 + dot) >= 2.0 {
                    let k = 1.0 / (1.0 + dot);
                    self.buf.push(Point::new(v.x + (o0.x + o1.x) * k, v.y + (o0.y + o1.y) * k));
                }
            }
            Join::Bevel => {}
        }
        self.buf.push(add(v, o1));
        self.emit();
    }

    /// Cap at `p`; `d` points along the path away from the cap.
    fn cap(&mut self, p: Point, d: Point) {
        let n = mul(left(d), self.hw);
        match self.cap {
            Cap::Butt => {}
            Cap::Square => {
                let back = mul(d, -self.hw);
                self.buf.push(add(p, n));
                self.buf.push(sub(p, n));
                self.buf.push(add(sub(p, n), back));
                self.buf.push(add(add(p, n), back));
                self.emit();
            }
            Cap::Round => {
                self.buf.push(add(p, n));
                self.arc(p, n, std::f64::consts::PI, 4);
                self.buf.push(sub(p, n));
                self.emit();
            }
        }
    }

    fn dot(&mut self, p: Point, tangent: Point) {
        match self.cap {
            Cap::Butt => {}
            Cap::Square => {
                // A subpath of no length has no direction to square its caps along: it leaves
                // nothing (ISO 32000-1, 8.5.3.2). A dash of no length has that of its line.
                if tangent.x == 0.0 && tangent.y == 0.0 {
                    return;
                }
                let d = mul(tangent, self.hw);
                let n = left(d);
                self.buf.push(add(add(p, n), d));
                self.buf.push(add(sub(p, n), d));
                self.buf.push(sub(sub(p, n), d));
                self.buf.push(sub(add(p, n), d));
                self.emit();
            }
            Cap::Round => {
                // A regular polygon with the area of the disc.
                let n = ((std::f64::consts::TAU / self.step).ceil() as usize).max(8);
                let th = std::f64::consts::TAU / n as f64;
                let k = self.hw * (th / th.sin()).sqrt();
                for i in 0..n {
                    let (s, co) = (th * i as f64).sin_cos();
                    self.buf.push(Point::new(p.x + k * co, p.y + k * s));
                }
                self.emit();
            }
        }
    }

    fn polyline(&mut self, poly: &Poly) {
        // Drop repeated points, keeping the smooth flags of the survivors.
        let mut pts: Vec<Point> = Vec::with_capacity(poly.pts.len());
        let mut smooth: Vec<bool> = Vec::with_capacity(poly.pts.len());
        for (i, &p) in poly.pts.iter().enumerate() {
            if pts.last().is_some_and(|q| q.x == p.x && q.y == p.y) {
                continue;
            }
            pts.push(p);
            smooth.push(poly.smooth.get(i).copied().unwrap_or(false));
        }
        let mut closed = poly.closed;
        if closed && pts.len() > 1 && pts[0].x == pts[pts.len() - 1].x && pts[0].y == pts[pts.len() - 1].y {
            pts.pop();
            smooth.pop();
        }
        if pts.len() < 2 {
            if let Some(&p) = pts.first() {
                self.dot(p, poly.tangent);
            }
            return;
        }
        if pts.len() == 2 {
            closed = false;
        }
        let n = pts.len();
        let segs = if closed { n } else { n - 1 };
        let dir = |i: usize| -> Point {
            let a = pts[i];
            let b = pts[if i + 1 == n { 0 } else { i + 1 }];
            let d = sub(b, a);
            let l = d.x.hypot(d.y);
            Point::new(d.x / l, d.y / l)
        };
        let mut prev = if closed { dir(n - 1) } else { Point::new(0.0, 0.0) };
        for i in 0..segs {
            let a = pts[i];
            let b = pts[if i + 1 == n { 0 } else { i + 1 }];
            let d = dir(i);
            let nrm = mul(left(d), self.hw);
            self.buf.push(add(a, nrm));
            self.buf.push(add(b, nrm));
            self.buf.push(sub(b, nrm));
            self.buf.push(sub(a, nrm));
            self.emit();
            if i > 0 || closed {
                self.join(a, prev, d, smooth[i]);
            } else {
                self.cap(a, d);
            }
            prev = d;
        }
        if !closed {
            self.cap(pts[n - 1], Point::new(-prev.x, -prev.y));
        }
    }
}

/// Flattens `path` (user space) into polylines; curves are subdivided
/// according to their size on the device.
fn flatten(path: &Path, m: &Matrix, hw_dev: f64, guard: &Rect, out: &mut Vec<Poly>) {
    let mut cur: Option<Poly> = None;
    let mut i = 0;
    let finish = |cur: &mut Option<Poly>, out: &mut Vec<Poly>| {
        if let Some(p) = cur.take() {
            if p.pts.len() > 1 || p.closed {
                out.push(p);
            }
        }
    };
    let new_poly = |p: Point| Poly { pts: vec![p], smooth: vec![false], closed: false, tangent: Point::new(0.0, 0.0) };
    // Curves far outside the visible area are replaced by their chord.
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
                    let n = if !dd.is_finite() || far(&all) {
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

/// Splits polylines into dashes. Parts of the path outside `guard` (device
/// space, already grown by the pen) are skipped without visiting each dash.
fn dash(polys: &[Poly], pattern: &[f64], phase: f64, m: &Matrix, guard: &Rect, out: &mut Vec<Poly>) {
    let period: f64 = pattern.iter().sum();
    // Position inside the pattern → (element index, length left in it).
    let locate = |pos: f64| -> (usize, f64) {
        let mut p = pos.rem_euclid(period);
        for (i, &d) in pattern.iter().enumerate() {
            if p < d {
                return (i, d - p);
            }
            p -= d;
        }
        (0, pattern[0])
    };
    for poly in polys {
        let n = poly.pts.len();
        let segs = if poly.closed { n } else { n - 1 };
        let mut pos = phase;
        let (mut idx, mut left_len) = locate(pos);
        let mut cur: Option<Poly> = None;
        let mut first_dash: Option<usize> = None;
        let mut cur_from_start = false;
        let start_on = idx % 2 == 0;
        let begin = |p: Point, t: Point| Poly { pts: vec![p], smooth: vec![false], closed: false, tangent: t };
        for s in 0..segs {
            let a = poly.pts[s];
            let b = poly.pts[if s + 1 == n { 0 } else { s + 1 }];
            let len = (b.x - a.x).hypot(b.y - a.y);
            if len <= 0.0 {
                continue;
            }
            let tan = Point::new((b.x - a.x) / len, (b.y - a.y) / len);
            // Visible parameter range of the segment.
            let (da, db) = (m.apply(a.x, a.y), m.apply(b.x, b.y));
            let (mut t0, mut t1) = (0.0f64, 1.0f64);
            let mut visible = true;
            for (p, d, lo, hi) in [(da.x, db.x - da.x, guard.x0, guard.x1), (da.y, db.y - da.y, guard.y0, guard.y1)] {
                if d.abs() < 1e-300 {
                    if p < lo || p > hi {
                        visible = false;
                    }
                } else {
                    let (u0, u1) = ((lo - p) / d, (hi - p) / d);
                    let (u0, u1) = if u0 < u1 { (u0, u1) } else { (u1, u0) };
                    t0 = t0.max(u0);
                    t1 = t1.min(u1);
                }
            }
            if !visible || t0 >= t1 {
                // Whole segment hidden: just advance the pattern.
                if let Some(p) = cur.take() {
                    out.push(p);
                }
                pos += len;
                (idx, left_len) = locate(pos);
                continue;
            }
            let mut at = 0.0f64; // distance along the segment
            if t0 > 0.0 {
                if let Some(p) = cur.take() {
                    out.push(p);
                }
                at = t0 * len;
                pos += at;
                (idx, left_len) = locate(pos);
            }
            if idx % 2 == 0 && cur.is_none() {
                cur = Some(begin(Point::new(a.x + tan.x * at, a.y + tan.y * at), tan));
                cur_from_start = s == 0 && at == 0.0;
            }
            let end = t1 * len;
            loop {
                let room = end - at;
                if left_len > room {
                    left_len -= room;
                    pos += room;
                    at = end;
                    break;
                }
                at += left_len;
                pos += left_len;
                let q = Point::new(a.x + tan.x * at, a.y + tan.y * at);
                if idx % 2 == 0 {
                    if let Some(mut p) = cur.take() {
                        p.pts.push(q);
                        p.smooth.push(false);
                        if cur_from_start {
                            first_dash = Some(out.len());
                            cur_from_start = false;
                        }
                        out.push(p);
                    }
                }
                idx = (idx + 1) % pattern.len();
                left_len = pattern[idx];
                if idx % 2 == 0 {
                    cur = Some(begin(q, tan));
                }
                // Guard against patterns that make no progress.
                if left_len <= 0.0 && pattern.iter().all(|&d| d <= 0.0) {
                    break;
                }
            }
            if t1 < 1.0 {
                if let Some(mut p) = cur.take() {
                    p.pts.push(Point::new(a.x + tan.x * at, a.y + tan.y * at));
                    p.smooth.push(false);
                    out.push(p);
                }
                pos += len - at;
                (idx, left_len) = locate(pos);
            } else if let Some(p) = cur.as_mut() {
                p.pts.push(b);
                p.smooth.push(poly.smooth.get(if s + 1 == n { 0 } else { s + 1 }).copied().unwrap_or(false));
            }
        }
        if let Some(mut p) = cur.take() {
            // A closed path that starts and ends inside a dash joins both.
            if poly.closed && start_on && !cur_from_start {
                if let Some(fi) = first_dash {
                    let head = &out[fi];
                    p.pts.extend_from_slice(&head.pts);
                    p.smooth.extend_from_slice(&head.smooth);
                    out[fi] = p;
                    continue;
                }
            }
            out.push(p);
        }
    }
}

/// Adds the outline of the stroked `path` to `r`. Returns the factor by
/// which the resulting coverage must be scaled (1 except for dash patterns
/// too fine to resolve, see [`MIN_DASH_PERIOD_PX`]).
pub fn stroke_into(path: &Path, style: &StrokeStyle, m: &Matrix, r: &mut Raster) -> f64 {
    let scale = m.mean_scale();
    let max_scale = m.max_scale();
    if !(scale.is_finite() && scale > 0.0 && max_scale.is_finite()) || !style.width.is_finite() {
        return 1.0;
    }
    // A zero width means the thinnest line the device can draw.
    let hw = if style.width <= 0.0 { 0.5 / scale } else { style.width * 0.5 };
    let hw_dev = hw * max_scale;
    let clip = r.clip();
    let grow = hw_dev * style.miter_limit.max(1.5) + 2.0;
    let guard = Rect::new(clip.x0 as f64 - grow, clip.y0 as f64 - grow, clip.x1 as f64 + grow, clip.y1 as f64 + grow);

    let mut polys = Vec::new();
    flatten(path, m, hw_dev, &guard, &mut polys);
    let mut tint = 1.0;
    let doubled: Vec<f64>;
    let pat: &[f64] = if style.dash.len() % 2 == 1 {
        doubled = style.dash.iter().chain(style.dash.iter()).copied().collect();
        &doubled
    } else {
        &style.dash
    };
    let period: f64 = pat.iter().sum();
    let dash_ok = !pat.is_empty() && pat.iter().all(|d| d.is_finite() && *d >= 0.0) && period > 0.0 && style.dash_phase.is_finite();
    if dash_ok {
        if period * scale < MIN_DASH_PERIOD_PX {
            // Inked fraction of one period, caps included.
            let ext = if style.cap == Cap::Butt { 0.0 } else { 2.0 * hw };
            let mut ink = 0.0;
            for i in (0..pat.len()).step_by(2) {
                ink += (pat[i] + ext).min(pat[i] + pat[i + 1]);
            }
            tint = (ink / period).clamp(0.0, 1.0);
        } else {
            let mut dashed = Vec::new();
            dash(&polys, pat, style.dash_phase, m, &guard, &mut dashed);
            polys = dashed;
        }
    }
    let step = if hw_dev <= TOLERANCE { std::f64::consts::PI } else { 2.0 * (1.0 - TOLERANCE / hw_dev).acos() };
    let mut cx = Ctx {
        r,
        m: *m,
        hw,
        cap: style.cap,
        join: style.join,
        miter_limit: style.miter_limit.max(1.0),
        step: step.clamp(1e-3, std::f64::consts::PI),
        buf: Vec::new(),
        dev: Vec::new(),
    };
    for p in &polys {
        cx.polyline(p);
    }
    tint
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
        // A dash of no length has the direction of its line: with square caps, a square (four begin
        // before the end of this line).
        let st = StrokeStyle { width: 6.0, cap: Cap::Square, dash: vec![0.0, 25.0].into(), ..Default::default() };
        let a = area(&p, &st, &m);
        assert!((a - 4.0 * 36.0).abs() < 1e-3, "{a}");
    }
}
