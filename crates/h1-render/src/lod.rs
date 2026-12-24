//! Shapes far smaller than a pixel.
//!
//! A map with a million buildings, a drawing at a thousandth of its scale: whatever is much smaller
//! than a pixel cannot show its form, only how much ink it has and where. Such shapes skip the
//! rasteriser and are laid as dabs (see [`Dab`]): the exact area of the shape, as opacity on the
//! pixels its box touches. The ink of the page is what the rasteriser would have left, a little less
//! sharply placed than it would have placed it, and at a small part of the cost.
//!
//! Dabs are laid one over the other, so ink that the rasteriser would have joined in one shape
//! (two glyphs of a word in the same pixel, two sides of a thin outline) adds up as if their
//! overlap within the pixel were a matter of chance. Only plain paint is laid this way: a solid colour, normal
//! blending, no soft mask, no clipping path, no group.

use std::sync::{Arc, Mutex};

use h1_core::geom::{IRect, Matrix, Point, Rect};
use h1_core::path::{TOLERANCE, Verb, flatten_cubic, flatten_quad};
use h1_core::sys::pool;
use h1_font::Font;

use super::Interp;
use crate::canvas::Blend;
use crate::tape::{Dab, Tape};

/// Text is laid as ink when its em is smaller than this, in pixels.
pub(super) const TINY_EM: f64 = 1.0;
/// A filled outline is laid as ink when its box is no larger than this, in pixels.
const TINY_FILL: f64 = 1.0;
/// Points of an outline that may be laid as ink.
const TINY_POINTS: usize = 40;
/// A stroke is laid as ink along its path when it is no wider than this, in pixels.
pub(crate) const HAIR: f64 = 1.0 / 16.0;
/// Points from which the stroke of a path is laid by several threads, and those of each part.
const HAIR_SPLIT: usize = 1 << 15;
const HAIR_PART: usize = 1 << 15;
/// Pixels in the box of a part, for each of its points, up to which its ink is gathered pixel by
/// pixel before it is laid: lines that crowd a few pixels, as those of a grid seen from afar do.
const HAIR_CROWD: usize = 16;
/// Opacity below which a dab is not worth laying.
const FAINT: f32 = 1.0e-6;
/// Glyphs whose ink is remembered.
const INKS: usize = 1024;

/// The ink of a glyph, for font size 1: its area, and the centre and half the size of its box.
#[derive(Clone, Copy, Default)]
pub(super) struct GlyphInk {
    /// The glyph plus one; zero when the slot is empty.
    key: u64,
    pub ink: f32,
    pub cx: f32,
    pub cy: f32,
    pub hw: f32,
    pub hh: f32,
}

/// The ink of the glyphs of the font in use.
#[derive(Default)]
pub(super) struct Inks {
    font: Option<Arc<Font>>,
    slots: Vec<GlyphInk>,
}

#[inline(always)]
fn floor(v: f64) -> i32 {
    let i = v as i32;
    i - (v < i as f64) as i32
}

/// Lays `ink`, an area in pixels, spread evenly over the box `b` (x0, y0, x1, y1), on the pixels of
/// `lim` the box touches.
#[inline]
pub(super) fn deposit(tape: &mut Tape, lim: &IRect, b: [f64; 4], ink: f64, alpha: f32, rgb: [f32; 3]) {
    let [mut x0, mut y0, mut x1, mut y1] = b;
    if !(ink > 0.0 && x1 >= x0 && y1 >= y0) {
        return;
    }
    if x1 < lim.x0 as f64 || x0 >= lim.x1 as f64 || y1 < lim.y0 as f64 || y0 >= lim.y1 as f64 {
        return;
    }
    // Whatever is larger than a few pixels is not for here; its ink is kept anyway.
    if x1 - x0 > 4.0 {
        let c = (x0 + x1) * 0.5;
        (x0, x1) = (c - 2.0, c + 2.0);
    }
    if y1 - y0 > 4.0 {
        let c = (y0 + y1) * 0.5;
        (y0, y1) = (c - 2.0, c + 2.0);
    }
    let (w, h) = (x1 - x0, y1 - y0);
    let (px0, py0) = (floor(x0), floor(y0));
    let (px1, py1) = (if w > 0.0 { floor(x1) } else { px0 }, if h > 0.0 { floor(y1) } else { py0 });
    for py in py0..=py1 {
        let fy = if h > 0.0 { ((py as f64 + 1.0).min(y1) - (py as f64).max(y0)) / h } else { 1.0 };
        if !(fy > 0.0) || py < lim.y0 || py >= lim.y1 {
            continue;
        }
        for px in px0..=px1 {
            let fx = if w > 0.0 { ((px as f64 + 1.0).min(x1) - (px as f64).max(x0)) / w } else { 1.0 };
            if !(fx > 0.0) || px < lim.x0 || px >= lim.x1 {
                continue;
            }
            let a = (ink * fx * fy).min(1.0) as f32 * alpha;
            if a > FAINT {
                tape.dab(Dab { x: px, y: py, a, rgb });
            }
        }
    }
}

/// Twice the signed area between the origin and the outline of `path`, every subpath closed.
fn twice_area(verbs: &[Verb], p: &[Point]) -> f64 {
    let cross = |a: Point, b: Point| a.x * b.y - b.x * a.y;
    let mut sum = 0.0;
    let (mut start, mut cur) = (Point::new(0.0, 0.0), Point::new(0.0, 0.0));
    let mut i = 0;
    for v in verbs {
        match v {
            Verb::Move => {
                sum += cross(cur, start);
                start = p[i];
                cur = start;
                i += 1;
            }
            Verb::Line => {
                sum += cross(cur, p[i]);
                cur = p[i];
                i += 1;
            }
            Verb::Quad => {
                let (a, b) = (p[i], p[i + 1]);
                sum += (2.0 * (cross(cur, a) + cross(a, b)) + cross(cur, b)) / 3.0;
                cur = b;
                i += 2;
            }
            Verb::Cubic => {
                let (a, b, c) = (p[i], p[i + 1], p[i + 2]);
                sum += (6.0 * cross(cur, a) + 3.0 * cross(cur, b) + cross(cur, c) + 3.0 * cross(a, b) + 3.0 * cross(a, c) + 6.0 * cross(b, c)) / 10.0;
                cur = c;
                i += 3;
            }
            Verb::Close => {
                sum += cross(cur, start);
                cur = start;
            }
        }
    }
    sum + cross(cur, start)
}

/// Where the length of line in a pixel goes.
trait Lengths {
    fn add(&mut self, x: i32, y: i32, len: f64);
    /// A subpath is over.
    fn flush(&mut self);
}

/// The length of line in every pixel of a box.
struct Grid {
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    len: Vec<f32>,
}

impl Lengths for Grid {
    #[inline]
    fn add(&mut self, x: i32, y: i32, len: f64) {
        let (cx, cy) = (x.wrapping_sub(self.x0), y.wrapping_sub(self.y0));
        if (cx as u32) < self.w as u32 && (cy as u32) < self.h as u32 {
            self.len[(cy * self.w + cx) as usize] += len as f32;
        }
    }

    #[inline]
    fn flush(&mut self) {}
}

/// Thin lines on their way to the tape: the length of line in the last pixels walked, which a
/// closed outline smaller than a pixel visits several times.
struct Hair<'t> {
    tape: &'t mut Tape,
    lim: IRect,
    /// Opacity per pixel of length.
    weight: f64,
    alpha: f32,
    rgb: [f32; 3],
    cells: [(i32, i32, f64); 8],
    used: usize,
}

impl Lengths for Hair<'_> {
    #[inline]
    fn add(&mut self, x: i32, y: i32, len: f64) {
        for c in &mut self.cells[..self.used] {
            if c.0 == x && c.1 == y {
                c.2 += len;
                return;
            }
        }
        if self.used == self.cells.len() {
            self.flush();
        }
        self.cells[self.used] = (x, y, len);
        self.used += 1;
    }

    fn flush(&mut self) {
        for &(x, y, len) in &self.cells[..self.used] {
            let a = (len * self.weight).min(1.0) as f32 * self.alpha;
            if a > FAINT && x >= self.lim.x0 && x < self.lim.x1 && y >= self.lim.y0 && y < self.lim.y1 {
                self.tape.dab(Dab { x, y, a, rgb: self.rgb });
            }
        }
        self.used = 0;
    }
}

/// The line from `p` to `q` inside the box `edge`: its length in every pixel it crosses.
#[inline]
fn walk(p: Point, q: Point, edge: &[f64; 4], add: &mut impl FnMut(i32, i32, f64)) {
    let (mut x0, mut y0, mut x1, mut y1) = (p.x, p.y, q.x, q.y);
    let [ex0, ey0, ex1, ey1] = *edge;
    let inside = x0 >= ex0 && x0 <= ex1 && x1 >= ex0 && x1 <= ex1 && y0 >= ey0 && y0 <= ey1 && y1 >= ey0 && y1 <= ey1;
    if !inside {
        // What lies outside is cut away (and what is not a number never gets in).
        let (dx, dy) = (x1 - x0, y1 - y0);
        let (mut t0, mut t1) = (0.0f64, 1.0f64);
        for (d, lo, hi) in [(dx, ex0 - x0, ex1 - x0), (dy, ey0 - y0, ey1 - y0)] {
            if d == 0.0 {
                if !(lo <= 0.0 && hi >= 0.0) {
                    return;
                }
            } else {
                let (a, b) = (lo / d, hi / d);
                let (a, b) = if a <= b { (a, b) } else { (b, a) };
                t0 = t0.max(a);
                t1 = t1.min(b);
            }
        }
        if !(t0 < t1) {
            return;
        }
        (x1, y1) = (x0 + dx * t1, y0 + dy * t1);
        (x0, y0) = (x0 + dx * t0, y0 + dy * t0);
    }
    let (dx, dy) = (x1 - x0, y1 - y0);
    let len = (dx * dx + dy * dy).sqrt();
    if !(len > 0.0) {
        return;
    }
    let (mut ix, mut iy) = (floor(x0), floor(y0));
    let (jx, jy) = (floor(x1), floor(y1));
    if ix == jx && iy == jy {
        return add(ix, iy, len);
    }
    // From pixel to pixel, by the side that comes first.
    let (sx, sy) = (if dx > 0.0 { 1 } else { -1 }, if dy > 0.0 { 1 } else { -1 });
    let (kx, ky) = (if dx != 0.0 { 1.0 / dx.abs() } else { f64::INFINITY }, if dy != 0.0 { 1.0 / dy.abs() } else { f64::INFINITY });
    let mut tx = if dx > 0.0 {
        (ix as f64 + 1.0 - x0) * kx
    } else if dx < 0.0 {
        (x0 - ix as f64) * kx
    } else {
        f64::INFINITY
    };
    let mut ty = if dy > 0.0 {
        (iy as f64 + 1.0 - y0) * ky
    } else if dy < 0.0 {
        (y0 - iy as f64) * ky
    } else {
        f64::INFINITY
    };
    let mut t = 0.0;
    let mut left = (jx - ix).unsigned_abs() + (jy - iy).unsigned_abs() + 2;
    loop {
        let next = tx.min(ty).min(1.0);
        if next > t {
            add(ix, iy, (next - t) * len);
            t = next;
        }
        left -= 1;
        if next >= 1.0 || left == 0 {
            break;
        }
        if tx <= ty {
            ix += sx;
            tx += kx;
        } else {
            iy += sy;
            ty += ky;
        }
    }
}


/// A thin stroke to lay: the matrix of its path, where it may fall, and its ink.
struct HairJob {
    m: Matrix,
    lim: IRect,
    /// Opacity per pixel of length.
    weight: f64,
    alpha: f32,
    rgb: [f32; 3],
}

impl HairJob {
    fn edge(&self) -> [f64; 4] {
        [self.lim.x0 as f64, self.lim.y0 as f64, self.lim.x1 as f64, self.lim.y1 as f64]
    }

    /// Lays the subpaths `verbs`, whose points are `p`, on `tape`.
    fn lay(&self, tape: &mut Tape, verbs: &[Verb], p: &[Point]) {
        let mut hair = Hair { tape, lim: self.lim, weight: self.weight, alpha: self.alpha, rgb: self.rgb, cells: [(0, 0, 0.0); 8], used: 0 };
        self.trace(&mut hair, verbs, p);
    }

    /// The ink of the subpaths `verbs`, whose points are `p`, gathered pixel by pixel: one dab for
    /// all the line in each, row after row. `None` when the lines are too far apart for that.
    fn gather(&self, verbs: &[Verb], p: &[Point]) -> Option<Vec<Dab>> {
        let (m, lim) = (&self.m, self.lim);
        // The control points of a curve hold it. What is no number is left out by `min` and `max`.
        let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        for q in p {
            let d = m.apply(q.x, q.y);
            x0 = x0.min(d.x);
            y0 = y0.min(d.y);
            x1 = x1.max(d.x);
            y1 = y1.max(d.y);
        }
        let clamp = |v: f64, lo: i32, hi: i32| v.clamp(lo as f64, hi as f64) as i32;
        let (bx0, by0) = (clamp(x0.floor(), lim.x0, lim.x1), clamp(y0.floor(), lim.y0, lim.y1));
        let (bx1, by1) = (clamp(x1.floor() + 1.0, lim.x0, lim.x1), clamp(y1.floor() + 1.0, lim.y0, lim.y1));
        let (w, h) = ((bx1 - bx0).max(0), (by1 - by0).max(0));
        let area = w as usize * h as usize;
        if area > p.len().saturating_mul(HAIR_CROWD) {
            return None;
        }
        let mut grid = Grid { x0: bx0, y0: by0, w, h, len: vec![0.0; area] };
        self.trace(&mut grid, verbs, p);
        let mut dabs = Vec::new();
        for (i, &len) in grid.len.iter().enumerate() {
            if len > 0.0 {
                let a = (len as f64 * self.weight).min(1.0) as f32 * self.alpha;
                if a > FAINT {
                    dabs.push(Dab { x: bx0 + i as i32 % w, y: by0 + i as i32 / w, a, rgb: self.rgb });
                }
            }
        }
        Some(dabs)
    }

    /// Walks the subpaths `verbs`, whose points are `p`, and tells `to` the length of line in each
    /// pixel.
    fn trace<L: Lengths>(&self, to: &mut L, verbs: &[Verb], p: &[Point]) {
        let m = &self.m;
        let edge = self.edge();
        let guard = Rect::new(edge[0] - 1.0, edge[1] - 1.0, edge[2] + 1.0, edge[3] + 1.0);
        let (mut start, mut cur) = (Point::new(0.0, 0.0), Point::new(0.0, 0.0));
        let mut i = 0;
        for v in verbs {
            match v {
                Verb::Move => {
                    to.flush();
                    start = m.apply(p[i].x, p[i].y);
                    cur = start;
                    i += 1;
                }
                Verb::Line => {
                    let q = m.apply(p[i].x, p[i].y);
                    walk(cur, q, &edge, &mut |x, y, len| to.add(x, y, len));
                    cur = q;
                    i += 1;
                }
                Verb::Quad => {
                    let (a, b) = (m.apply(p[i].x, p[i].y), m.apply(p[i + 1].x, p[i + 1].y));
                    let mut at = cur;
                    flatten_quad(cur, a, b, &guard, TOLERANCE, &mut |x, y| {
                        let q = Point::new(x, y);
                        walk(at, q, &edge, &mut |x, y, len| to.add(x, y, len));
                        at = q;
                    });
                    cur = b;
                    i += 2;
                }
                Verb::Cubic => {
                    let (a, b, c) = (m.apply(p[i].x, p[i].y), m.apply(p[i + 1].x, p[i + 1].y), m.apply(p[i + 2].x, p[i + 2].y));
                    let mut at = cur;
                    flatten_cubic(cur, a, b, c, &guard, TOLERANCE, &mut |x, y| {
                        let q = Point::new(x, y);
                        walk(at, q, &edge, &mut |x, y, len| to.add(x, y, len));
                        at = q;
                    });
                    cur = c;
                    i += 3;
                }
                Verb::Close => {
                    walk(cur, start, &edge, &mut |x, y, len| to.add(x, y, len));
                    cur = start;
                }
            }
        }
        to.flush();
    }
}

impl Interp<'_> {
    /// Whether paint in the state as it is can be laid as dabs, if the canvas takes them.
    #[inline]
    pub(super) fn lod_ok(&self, stroke: bool) -> bool {
        let gs = &self.t.gs;
        let p = if stroke { &gs.stroke } else { &gs.fill };
        gs.blend == Blend::Normal && gs.smask.is_none() && gs.clip.cov.is_none() && p.pattern.is_none() && self.t.hidden == 0 && self.t.canvas.can_dab()
    }

    /// Lays the path as ink if it is one small outline of straight sides: its area, on the pixels
    /// its box touches. Says whether it did.
    #[inline]
    pub(super) fn fill_tiny(&mut self, lim: IRect) -> bool {
        let _p = h1_core::prof!("lod.fill");
        let path = &self.t.path;
        let n = path.pts.len();
        let v = &path.verbs;
        if !(3..=TINY_POINTS).contains(&n) || v[0] != Verb::Move || v[1..].contains(&Verb::Move) || !self.lod_ok(false) {
            return false;
        }
        // In device space and from its first point, where the numbers are small. The control points of a
        // curve hold it, so their box holds the shape.
        let m = &self.t.gs.ctm;
        let first = m.apply(path.pts[0].x, path.pts[0].y);
        let (mut x0, mut y0, mut x1, mut y1) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        let mut pts = [Point::new(0.0, 0.0); TINY_POINTS];
        for (d, p) in pts[1..n].iter_mut().zip(&path.pts[1..]) {
            let q = m.apply(p.x, p.y);
            *d = Point::new(q.x - first.x, q.y - first.y);
            x0 = x0.min(d.x);
            y0 = y0.min(d.y);
            x1 = x1.max(d.x);
            y1 = y1.max(d.y);
        }
        if !(x1 - x0 <= TINY_FILL && y1 - y0 <= TINY_FILL) {
            return false;
        }
        let twice = twice_area(v, &pts[..n]);
        if !(twice.is_finite() && first.x.is_finite() && first.y.is_finite()) {
            return false;
        }
        let (x0, y0, x1, y1) = (x0 + first.x, y0 + first.y, x1 + first.x, y1 + first.y);
        let (alpha, rgb) = (self.t.gs.fill_alpha, self.t.gs.fill.rgb);
        let Some(tape) = self.t.canvas.dabbing() else { return false };
        deposit(tape, &lim, [x0, y0, x1, y1], (twice.abs() * 0.5).min((x1 - x0) * (y1 - y0)), alpha, rgb);
        true
    }

    /// Lays the stroke of the path as ink if its line is far thinner than a pixel: in every pixel,
    /// the length of line in it times its width. Says whether it did.
    pub(super) fn stroke_hair(&mut self, lim: IRect) -> bool {
        let _p = h1_core::prof!("lod.hair");
        let m = self.t.gs.ctm;
        let line = &self.t.gs.line;
        let (scale, max) = (m.mean_scale(), m.max_scale());
        let width = line.width * max;
        // Zero is the thinnest line of the device, not a thin one; dashes are for the stroker.
        if !(line.width > 0.0 && width <= HAIR && scale > 0.0 && max <= scale * 1.02) || !line.dash.is_empty() || !self.lod_ok(true) {
            return false;
        }
        let (alpha, rgb) = (self.t.gs.stroke_alpha, self.t.gs.stroke.rgb);
        let path = &self.t.path;
        let Some(tape) = self.t.canvas.dabbing() else { return false };
        let job = HairJob { m, lim, weight: width, alpha, rgb };
        let threads = pool().threads();
        if path.pts.len() < HAIR_SPLIT || threads < 2 {
            job.lay(tape, &path.verbs, &path.pts);
            return true;
        }
        // A long path, by several threads: parts that begin where a subpath does, a few at a time,
        // each gathered pixel by pixel or, if its lines are far apart, on a tape of its own; then one
        // after the other onto the tape, as if laid in order.
        let mut parts: Vec<(usize, usize)> = vec![(0, 0)];
        let (mut i, mut last) = (0, 0);
        for (k, v) in path.verbs.iter().enumerate() {
            if *v == Verb::Move && i - last >= HAIR_PART {
                parts.push((k, i));
                last = i;
            }
            i += match v {
                Verb::Move | Verb::Line => 1,
                Verb::Quad => 2,
                Verb::Cubic => 3,
                Verb::Close => 0,
            };
        }
        parts.push((path.verbs.len(), path.pts.len()));
        let part = |k: usize| {
            let ((v0, p0), (v1, p1)) = (parts[k], parts[k + 1]);
            (&path.verbs[v0..v1], &path.pts[p0..p1])
        };
        let mut at = 0;
        while at + 1 < parts.len() {
            let n = (parts.len() - 1 - at).min(threads * 4);
            let gathered: Vec<Mutex<Option<Vec<Dab>>>> = (0..n).map(|_| Mutex::new(None)).collect();
            pool().run(n, |k| {
                let (verbs, pts) = part(at + k);
                *gathered[k].lock().unwrap_or_else(|e| e.into_inner()) = job.gather(verbs, pts);
            });
            let gathered: Vec<Option<Vec<Dab>>> = gathered.into_iter().map(|g| g.into_inner().unwrap_or_else(|e| e.into_inner())).collect();
            // Those whose lines are far apart.
            let apart: Vec<usize> = (0..n).filter(|&k| gathered[k].is_none()).collect();
            let sides: Vec<Mutex<Tape>> = apart.iter().map(|_| Mutex::new(tape.side())).collect();
            pool().run(apart.len(), |j| {
                let (verbs, pts) = part(at + apart[j]);
                job.lay(&mut sides[j].lock().unwrap_or_else(|e| e.into_inner()), verbs, pts);
            });
            let mut sides = sides.into_iter();
            for dabs in gathered {
                match dabs {
                    Some(dabs) => tape.dabs(&dabs),
                    None => {
                        if let Some(side) = sides.next() {
                            tape.append(side.into_inner().unwrap_or_else(|e| e.into_inner()));
                        }
                    }
                }
            }
            at += n;
        }
        true
    }

    /// The ink of a glyph of `font`.
    #[inline]
    pub(super) fn glyph_ink(&mut self, font: &Arc<Font>, glyph: u32) -> GlyphInk {
        let inks = &mut self.inks;
        if !inks.font.as_ref().is_some_and(|f| Arc::ptr_eq(f, font)) {
            inks.font = Some(font.clone());
            inks.slots.clear();
            inks.slots.resize(INKS, GlyphInk::default());
        }
        let slot = (glyph ^ glyph >> 10) as usize & (INKS - 1);
        let key = glyph as u64 + 1;
        if inks.slots[slot].key != key {
            let mut g = GlyphInk { key, ..Default::default() };
            if let Some(o) = font.outline(glyph) {
                let b = o.bounds();
                let ink = twice_area(&o.verbs, &o.pts).abs() * 0.5;
                if ink.is_finite() && b.x0.is_finite() && b.x1.is_finite() && b.y0.is_finite() && b.y1.is_finite() {
                    g.ink = ink.min((b.x1 - b.x0) * (b.y1 - b.y0)) as f32;
                    g.cx = ((b.x0 + b.x1) * 0.5) as f32;
                    g.cy = ((b.y0 + b.y1) * 0.5) as f32;
                    g.hw = ((b.x1 - b.x0) * 0.5) as f32;
                    g.hh = ((b.y1 - b.y0) * 0.5) as f32;
                }
            }
            inks.slots[slot] = g;
        }
        inks.slots[slot]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use h1_core::path::Path;

    #[test]
    fn area_of_curves() {
        // A circle of four cubics, a square with a hole, a quadratic blob: against many chords.
        let k = 0.5522847498;
        let mut p = Path::new();
        p.move_to(1.0, 0.0);
        p.cubic_to(1.0, k, k, 1.0, 0.0, 1.0);
        p.cubic_to(-k, 1.0, -1.0, k, -1.0, 0.0);
        p.cubic_to(-1.0, -k, -k, -1.0, 0.0, -1.0);
        p.cubic_to(k, -1.0, 1.0, -k, 1.0, 0.0);
        p.close();
        assert!((twice_area(&p.verbs, &p.pts) * 0.5 - std::f64::consts::PI).abs() < 2e-3);
        let mut q = Path::new();
        q.rect(0.0, 0.0, 4.0, 4.0);
        q.move_to(1.0, 1.0);
        q.line_to(1.0, 3.0);
        q.line_to(3.0, 3.0);
        q.line_to(3.0, 1.0);
        assert!((twice_area(&q.verbs, &q.pts) * 0.5 - 12.0).abs() < 1e-12);
        let mut r = Path::new();
        r.move_to(0.3, 0.1);
        r.quad_to(2.0, -1.0, 3.0, 1.5);
        r.cubic_to(4.0, 3.0, 1.0, 2.5, 0.5, 4.0);
        r.quad_to(-1.0, 2.0, 0.3, 0.1);
        let mut chords = Path::new();
        let far = Rect::new(-100.0, -100.0, 100.0, 100.0);
        let mut cur = Point::new(0.0, 0.0);
        let mut i = 0;
        for v in &r.verbs {
            match v {
                Verb::Move => {
                    cur = r.pts[i];
                    chords.move_to(cur.x, cur.y);
                    i += 1;
                }
                Verb::Quad => {
                    flatten_quad(cur, r.pts[i], r.pts[i + 1], &far, 1e-7, &mut |x, y| chords.line_to(x, y));
                    cur = r.pts[i + 1];
                    i += 2;
                }
                Verb::Cubic => {
                    flatten_cubic(cur, r.pts[i], r.pts[i + 1], r.pts[i + 2], &far, 1e-7, &mut |x, y| chords.line_to(x, y));
                    cur = r.pts[i + 2];
                    i += 3;
                }
                _ => unreachable!(),
            }
        }
        assert!(chords.pts.len() > 500);
        assert!((twice_area(&r.verbs, &r.pts) - twice_area(&chords.verbs, &chords.pts)).abs() < 1e-5, "{} {}", twice_area(&r.verbs, &r.pts), twice_area(&chords.verbs, &chords.pts));
    }

    #[test]
    fn hair_length() {
        // The length laid is the length of the line inside the limits, whatever pixels it crosses.
        let edge = [0.0, 0.0, 40.0, 30.0];
        let lines = [
            ((1.25, 2.5), (33.75, 21.125), 1.0),
            ((35.0, 3.0), (2.0, 3.0), 1.0),
            ((7.5, 28.0), (7.5, 1.0), 1.0),
            ((3.2, 3.3), (3.6, 3.4), 1.0),
            ((5.0, 5.0), (9.0, 9.0), 1.0),
            ((-10.0, 15.0), (50.0, 15.0), 40.0 / 60.0),
            ((20.0, -5.0), (25.0, 45.0), 30.0 / 50.0),
            ((-5.0, -5.0), (-1.0, 12.0), 0.0),
            ((f64::NAN, 2.0), (3.0, 4.0), 0.0),
            ((1e300, 2.0), (-1e300, 4.0), -1.0),
        ];
        for ((x0, y0), (x1, y1), part) in lines {
            let (mut total, mut cells) = (0.0, 0);
            walk(Point::new(x0, y0), Point::new(x1, y1), &edge, &mut |x, y, len| {
                assert!((0..=40).contains(&x) && (0..=30).contains(&y) && len > 0.0 && len < 1.5, "{x} {y} {len}");
                total += len;
                cells += 1;
            });
            assert!(cells <= 80);
            if part == 0.0 {
                assert_eq!(cells, 0);
            } else if part > 0.0 {
                let want = (x1 - x0).hypot(y1 - y0) * part;
                assert!((total - want).abs() < 1e-9, "{x0} {y0} {x1} {y1}: {total} {want}");
            }
        }
    }

    #[test]
    fn deposits_keep_the_ink() {
        let mut tape = Tape::new(16, 16);
        let lim = IRect { x0: 0, y0: 0, x1: 16, y1: 16 };
        deposit(&mut tape, &lim, [3.5, 4.75, 4.25, 5.0], 0.1, 1.0, [0.0; 3]);
        deposit(&mut tape, &lim, [8.0, 8.0, 8.0, 8.0], 0.25, 1.0, [0.0; 3]);
        deposit(&mut tape, &lim, [-0.5, 2.0, 0.5, 2.5], 0.2, 1.0, [0.0; 3]);
        let rgb = tape.finish();
        let ink: f64 = rgb.chunks_exact(3).map(|p| 1.0 - p[0] as f64 / 255.0).sum();
        // The third one is half outside.
        assert!((ink - 0.45).abs() < 0.02, "{ink}");
        assert!(rgb[(8 * 16 + 8) * 3] < 200 && rgb[(4 * 16 + 3) * 3] < 255 && rgb[(4 * 16 + 4) * 3] < 255);
    }
}
