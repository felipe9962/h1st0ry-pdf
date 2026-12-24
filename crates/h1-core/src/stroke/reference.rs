//! A stroke piece by piece, as the standard describes it: a rectangle per segment, a wedge per join,
//! a polygon per cap, and every dash of the line whether it shows or not. The tests hold the outlines
//! of the parent module against it.

use super::{Cap, Join, StrokeStyle, add, arc, left, mul, sub};
use crate::geom::{Matrix, Point};
use crate::raster::Raster;

/// A line with the vertices that lie inside a curve marked.
#[derive(Clone)]
pub struct Line {
    pub pts: Vec<(Point, bool)>,
    pub closed: bool,
    pub tangent: Point,
}

struct Pieces<'a> {
    r: &'a mut Raster,
    m: &'a Matrix,
    style: &'a StrokeStyle,
    step: f64,
}

fn dir(a: Point, b: Point) -> (Point, f64) {
    let d = sub(b, a);
    let l = d.x.hypot(d.y);
    (mul(d, 1.0 / l), l)
}

impl Pieces<'_> {
    fn emit(&mut self, p: &[Point]) {
        let area: f64 = (0..p.len()).map(|i| (p[i], p[(i + 1) % p.len()])).map(|(a, b)| a.x * b.y - b.x * a.y).sum();
        let mut dev: Vec<[f64; 2]> = p.iter().map(|q| self.m.apply(q.x, q.y)).map(|d| [d.x, d.y]).collect();
        if area < 0.0 {
            dev.reverse();
        }
        self.r.polygon(&dev);
    }

    fn cap(&mut self, p: Point, d: Point) {
        let n = mul(left(d), 0.5 * self.style.width);
        let mut out = vec![add(p, n)];
        match self.style.cap {
            Cap::Butt => return,
            Cap::Square => out.extend([sub(add(p, n), mul(left(n), -1.0)), sub(sub(p, n), mul(left(n), -1.0))]),
            Cap::Round => arc(&mut out, self.step, p, n, std::f64::consts::PI, 4),
        }
        out.push(sub(p, n));
        self.emit(&out);
    }

    fn join(&mut self, v: Point, d0: Point, d1: Point, smooth: bool) {
        let (cross, dot) = (d0.x * d1.y - d0.y * d1.x, d0.x * d1.x + d0.y * d1.y);
        if cross.abs() < 1e-12 && dot > 0.0 {
            return;
        }
        let side = if cross > 0.0 { -0.5 } else { 0.5 } * self.style.width;
        let (o0, o1) = (mul(left(d0), side), mul(left(d1), side));
        let mut out = vec![v, add(v, o0)];
        let lim = self.style.miter_limit;
        match if smooth { Join::Round } else { self.style.join } {
            Join::Round => arc(&mut out, self.step, v, o0, -side.signum() * cross.abs().atan2(dot), 1),
            Join::Miter if lim * lim * (1.0 + dot) >= 2.0 => out.push(add(v, mul(add(o0, o1), 1.0 / (1.0 + dot)))),
            _ => {}
        }
        out.push(add(v, o1));
        self.emit(&out);
    }

    fn line(&mut self, line: &Line) {
        let mut pts = line.pts.clone();
        pts.dedup_by(|b, a| a.0 == b.0);
        if line.closed && pts.len() > 1 && pts[0].0 == pts[pts.len() - 1].0 {
            pts.pop();
        }
        let n = pts.len();
        if n == 1 {
            if self.style.cap == Cap::Round || line.tangent != Point::default() {
                let d = if self.style.cap == Cap::Round { Point::new(1.0, 0.0) } else { line.tangent };
                self.cap(pts[0].0, d);
                self.cap(pts[0].0, mul(d, -1.0));
            }
            return;
        }
        let closed = line.closed && n > 2;
        let segs = if closed { n } else { n - 1 };
        for i in 0..segs {
            let (a, b) = (pts[i].0, pts[(i + 1) % n].0);
            let d = dir(a, b).0;
            let w = mul(left(d), 0.5 * self.style.width);
            self.emit(&[add(a, w), add(b, w), sub(b, w), sub(a, w)]);
            if i > 0 || closed {
                self.join(a, dir(pts[(i + n - 1) % n].0, a).0, d, pts[i].1);
            } else {
                self.cap(a, d);
            }
            if i + 1 == segs && !closed {
                self.cap(b, mul(d, -1.0));
            }
        }
    }
}

/// Every dash of a line.
fn dashes(line: &Line, style: &StrokeStyle) -> Vec<Line> {
    let mut pattern = style.dash.to_vec();
    if pattern.len() % 2 == 1 {
        pattern.extend_from_within(..);
    }
    let period: f64 = pattern.iter().sum();
    let (mut i, mut left) = (0, style.dash_phase.rem_euclid(period));
    while left >= pattern[i] && left > 0.0 {
        left -= pattern[i];
        i = (i + 1) % pattern.len();
    }
    let mut left = pattern[i] - left;
    let start_on = i % 2 == 0;
    let mut pts = line.pts.clone();
    if line.closed {
        pts.push(pts[0]);
    }
    let mut out: Vec<Line> = Vec::new();
    let mut cur: Option<Line> = None;
    for w in pts.windows(2) {
        let (a, b) = (w[0].0, w[1].0);
        if a == b {
            continue;
        }
        let (d, len) = dir(a, b);
        let begin = |at: f64| Some(Line { pts: vec![(add(a, mul(d, at)), false)], closed: false, tangent: d });
        let mut at = 0.0;
        if i % 2 == 0 && cur.is_none() {
            cur = begin(0.0);
        }
        // A gap that ends where the segment does leaves the next dash to the next segment.
        while if i % 2 == 0 { left <= len - at } else { left < len - at } {
            at += left;
            if let Some(mut c) = cur.take() {
                c.pts.push((add(a, mul(d, at)), false));
                out.push(c);
            }
            i = (i + 1) % pattern.len();
            left = pattern[i];
            if i % 2 == 0 {
                cur = begin(at);
            }
        }
        left -= len - at;
        if let Some(c) = &mut cur {
            c.pts.push(w[1]);
        }
    }
    if let Some(mut c) = cur {
        if line.closed && start_on && !out.is_empty() {
            c.pts.extend(out.remove(0).pts);
        }
        out.push(c);
    }
    out
}

pub fn stroke(lines: &[Line], style: &StrokeStyle, step: f64, m: &Matrix, r: &mut Raster) {
    let mut p = Pieces { r, m, style, step };
    for l in lines {
        if style.dash.is_empty() {
            p.line(l);
        } else {
            dashes(l, style).iter().for_each(|d| p.line(d));
        }
    }
}
