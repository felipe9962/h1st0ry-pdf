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
//! overlap within the pixel were a matter of chance. Round dots and small squares, which plotters
//! lay side by side to fill whole areas, are joined first if they are opaque (see
//! [`crate::speck`]). Only plain paint is laid this way: a solid colour, normal
//! blending, no soft mask, no clipping path, no group.

use std::sync::{Arc, Mutex};

use h1_core::geom::{IRect, Matrix, Point, Rect};
use h1_core::path::{TOLERANCE, Verb, flatten_cubic, flatten_quad};
use h1_core::stroke::Cap;
use h1_core::sys::pool;
use h1_font::Font;

use super::Interp;
use crate::canvas::{Blend, Clip};
use crate::code::{NUMERIC, op};
use crate::speck::Speck;
use crate::tape::{Dab, Tape};

/// Text is laid as ink when its em is smaller than this, in pixels.
pub(super) const TINY_EM: f64 = 1.0;
/// A filled outline is laid as ink when its box is no larger than this, in pixels.
const TINY_FILL: f64 = 1.0;
/// Points of an outline that may be laid as ink.
const TINY_POINTS: usize = 40;
/// A stroke with round caps is a dot when it is no longer than this part of its width.
const DOT_LONG: f64 = 0.25;
/// A stroke is laid as ink along its path when it is no wider than this, in pixels.
pub(crate) const HAIR: f64 = 1.0 / 12.0;
/// Points from which the stroke of a path is laid by several threads, and those of each part.
pub(super) const HAIR_SPLIT: usize = 1 << 15;
pub(super) const HAIR_PART: usize = 1 << 15;
/// Pixels in the box of a part, for each of its points, up to which its ink is gathered pixel by
/// pixel before it is laid: lines that crowd a few pixels, as those of a grid seen from afar do.
const HAIR_CROWD: usize = 16;
/// Lengths gathered one by one before they are added to the grid all threads share.
const LOOSE: usize = 1 << 14;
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
    #[cfg(target_arch = "aarch64")]
    return v.floor() as i32;
    #[cfg(not(target_arch = "aarch64"))]
    {
        let i = v as i32;
        i - (v < i as f64) as i32
    }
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
    // The part of the box in each column and each row it touches.
    let (px, fx, nx) = parts(x0, x1);
    let (py, fy, ny) = parts(y0, y1);
    for (j, &fy) in fy[..ny].iter().enumerate() {
        let y = py + j as i32;
        if y < lim.y0 || y >= lim.y1 {
            continue;
        }
        let ink = ink * fy;
        for (i, &fx) in fx[..nx].iter().enumerate() {
            let x = px + i as i32;
            let a = (ink * fx).min(1.0) as f32 * alpha;
            if a > FAINT && x >= lim.x0 && x < lim.x1 {
                tape.dab(Dab::new(x, y, a, rgb));
            }
        }
    }
}

/// Of a stretch no longer than four pixels: the first it touches, and the part of it in that one and
/// those that follow, as many as are said.
#[inline(always)]
fn parts(a: f64, b: f64) -> (i32, [f64; 6], usize) {
    let (i, j) = (floor(a), floor(b));
    let mut part = [1.0; 6];
    if i == j {
        return (i, part, 1);
    }
    let each = 1.0 / (b - a);
    let n = (j - i) as usize;
    part[0] = (i as f64 + 1.0 - a) * each;
    if n == 1 {
        part[1] = 1.0 - part[0];
    } else {
        for p in &mut part[1..n.min(5)] {
            *p = each;
        }
        part[n.min(5)] = (b - j as f64) * each;
    }
    (i, part, n.min(5) + 1)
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

/// Room for the points of a small outline and for the points of each of its pieces, kept from one
/// to the next: there may be millions.
pub(super) struct Outline {
    pts: [Point; TINY_POINTS],
    pieces: [u8; TINY_POINTS],
}

impl Default for Outline {
    fn default() -> Outline {
        Outline { pts: [Point::new(0.0, 0.0); TINY_POINTS], pieces: [0; TINY_POINTS] }
    }
}

/// Whether the closed outline through the points `p` fills what its signed area says and no more.
/// After the first point come its pieces, of as many points as `pieces` tells: one for a line, two or
/// three for a curve with its control points; none at all if every one is a line. It does if it goes
/// once round the mean of its points and never back, and no curve goes half way round: then no part
/// of it lies over another, nor is any taken away from another, as the two halves of a bow-tie are.
/// The rest is for the rasteriser.
#[inline]
fn plain(pieces: &[u8], p: &[Point]) -> bool {
    let n = p.len();
    if pieces.is_empty() && n <= 3 {
        // A triangle cannot do otherwise.
        return true;
    }
    let (mut sx, mut sy) = (0.0, 0.0);
    for q in p {
        sx += q.x;
        sy += q.y;
    }
    // From the mean, and as many times larger as there are points: which way a turn goes does not
    // depend on the size.
    let many = n as f64;
    let at = |i: usize| Point::new(p[i].x * many - sx, p[i].y * many - sy);
    // Which way the turn about the mean from one point to another goes: 1 one way and 2 the other,
    // nothing if both lie the same way from it, and 4 if it cannot be told, the mean lying between
    // them or on one of them.
    let turn = |a: Point, b: Point| -> u32 {
        let t = a.x * b.y - b.x * a.y;
        let way = (t > 0.0) as u32 | ((t < 0.0) as u32) << 1;
        if way == 0 && !(a.x * b.x + a.y * b.y > 0.0) {
            return 4;
        }
        way
    };
    // Every way it turns, and how often it changes sides of a line across the mean: twice for every
    // time it goes round.
    let (mut ways, mut sides) = (0, 0);
    let first = at(0);
    let mut a = first;
    let mut up = a.y >= 0.0;
    let mut step = |a: &mut Point, b: Point| {
        ways |= turn(*a, b);
        sides += (up != (b.y >= 0.0)) as u32;
        up = b.y >= 0.0;
        *a = b;
    };
    if pieces.is_empty() {
        for i in 1..n {
            step(&mut a, at(i));
        }
        step(&mut a, first);
        return sides <= 2 && ways < 3;
    }
    let mut more = 0;
    let mut i = 1;
    for &k in pieces {
        let k = k as usize;
        let from = a;
        for j in i..i + k {
            step(&mut a, at(j));
        }
        if k > 1 {
            // The control points hold the curve, and it goes round as they do when they do it in less
            // than half a turn: from the first to each of the others.
            more |= turn(from, a);
            if k == 3 {
                more |= turn(from, at(i + 1));
            }
        }
        i += k;
    }
    step(&mut a, first);
    sides <= 2 && (ways | more) < 3
}

/// Where the length of line in a pixel goes.
trait Lengths {
    fn add(&mut self, x: i32, y: i32, len: f64);
    /// A subpath is over.
    fn flush(&mut self);
}

/// Lengths are added up in steps of this many to the pixel: whole numbers come to the same whatever the
/// order they are added in, so it does not matter how a path was cut.
const STEPS: f64 = (1u64 << 32) as f64;

/// A length within a pixel in steps: the low bits of the number once 2^52 is added to it.
#[inline(always)]
fn steps(len: f64) -> u64 {
    const BIAS: f64 = (1u64 << 52) as f64;
    (len * STEPS + BIAS).to_bits() & ((1 << 52) - 1)
}

/// The length of line in every pixel of a box, in steps.
struct Grid {
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    len: Vec<u64>,
}

impl Lengths for Grid {
    #[inline]
    fn add(&mut self, x: i32, y: i32, len: f64) {
        let (cx, cy) = (x.wrapping_sub(self.x0), y.wrapping_sub(self.y0));
        if (cx as u32) < self.w as u32 && (cy as u32) < self.h as u32 {
            self.len[cy as usize * self.w as usize + cx as usize] += steps(len);
        }
    }

    #[inline]
    fn flush(&mut self) {}
}

/// Lengths on their way to the grid all the threads share, from lines too far apart to be gathered
/// in one of their own.
struct Loose<'g> {
    grid: &'g Mutex<Grid>,
    some: Vec<(i32, i32, f64)>,
}

impl Loose<'_> {
    fn send(&mut self) {
        let mut g = self.grid.lock().unwrap_or_else(|e| e.into_inner());
        for (x, y, len) in self.some.drain(..) {
            g.add(x, y, len);
        }
    }
}

impl Lengths for Loose<'_> {
    #[inline]
    fn add(&mut self, x: i32, y: i32, len: f64) {
        if self.some.len() == self.some.capacity() {
            self.send();
        }
        self.some.push((x, y, len));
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
                self.tape.dab(Dab::new(x, y, a, self.rgb));
            }
        }
        self.used = 0;
    }
}

/// The stretch from `a` to `b` of a row or a column of pixels: its length in each.
#[inline(always)]
fn along(a: f64, b: f64, mut add: impl FnMut(i32, f64)) {
    let (a, b) = if a <= b { (a, b) } else { (b, a) };
    let (i, j) = (floor(a), floor(b));
    if i == j {
        if b > a {
            add(i, b - a);
        }
        return;
    }
    add(i, i as f64 + 1.0 - a);
    for k in i + 1..j {
        add(k, 1.0);
    }
    if b > j as f64 {
        add(j, b - j as f64);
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
    if dy == 0.0 {
        let iy = floor(y0);
        return along(x0, x1, |ix, len| add(ix, iy, len));
    }
    if dx == 0.0 {
        let ix = floor(x0);
        return along(y0, y1, |iy, len| add(ix, iy, len));
    }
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
    let (kx, ky) = (1.0 / dx.abs(), 1.0 / dy.abs());
    let mut tx = if dx > 0.0 { ix as f64 + 1.0 - x0 } else { x0 - ix as f64 } * kx;
    let mut ty = if dy > 0.0 { iy as f64 + 1.0 - y0 } else { y0 - iy as f64 } * ky;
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
pub(super) struct HairJob {
    m: Matrix,
    lim: IRect,
    /// Opacity per pixel of length.
    weight: f64,
    alpha: f32,
    rgb: [f32; 3],
    /// The clip it is under: one shape at most.
    clip: Clip,
}

thread_local! {
    /// The lengths a thread gathers before it adds them to those of all: see [`HairInk::gather`].
    static OWN: std::cell::Cell<Vec<u64>> = const { std::cell::Cell::new(Vec::new()) };
}

/// The ink of a long thin stroke, gathered by several threads.
pub(super) struct HairInk {
    job: HairJob,
    grid: Mutex<Grid>,
}

impl HairJob {
    fn edge(&self) -> [f64; 4] {
        [self.lim.x0 as f64, self.lim.y0 as f64, self.lim.x1 as f64, self.lim.y1 as f64]
    }

    /// Lays the subpaths `verbs`, whose points are `p`, on `tape`.
    fn lay(&self, tape: &mut Tape, verbs: &[Verb], p: &[Point]) {
        if !tape.under(&self.clip) {
            return;
        }
        let mut hair = Hair { tape, lim: self.lim, weight: self.weight, alpha: self.alpha, rgb: self.rgb, cells: [(0, 0, 0.0); 8], used: 0 };
        self.trace(&mut hair, verbs, |i| self.m.apply(p[i].x, p[i].y));
    }
}

impl HairInk {
    pub fn new(job: HairJob) -> HairInk {
        let l = job.lim;
        let (w, h) = ((l.x1 - l.x0).max(0), (l.y1 - l.y0).max(0));
        HairInk { job, grid: Mutex::new(Grid { x0: l.x0, y0: l.y0, w, h, len: vec![0; w as usize * h as usize] }) }
    }

    /// Adds the subpaths `verbs`, whose points are `p`; leaves these in device space.
    pub fn gather(&self, verbs: &[Verb], p: &mut [Point]) {
        let (m, lim) = (&self.job.m, self.job.lim);
        // The control points of a curve hold it. What is no number fails every comparison.
        let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
        for q in p.iter_mut() {
            *q = m.apply(q.x, q.y);
            let d = [q.x, q.y];
            for k in 0..2 {
                lo[k] = if d[k] < lo[k] { d[k] } else { lo[k] };
                hi[k] = if d[k] > hi[k] { d[k] } else { hi[k] };
            }
        }
        let ([x0, y0], [x1, y1]) = (lo, hi);
        let clamp = |v: f64, lo: i32, hi: i32| v.clamp(lo as f64, hi as f64) as i32;
        let (bx0, by0) = (clamp(x0.floor(), lim.x0, lim.x1), clamp(y0.floor(), lim.y0, lim.y1));
        let (bx1, by1) = (clamp(x1.floor() + 1.0, lim.x0, lim.x1), clamp(y1.floor() + 1.0, lim.y0, lim.y1));
        let (w, h) = ((bx1 - bx0).max(0), (by1 - by0).max(0));
        let area = w as usize * h as usize;
        if area > p.len().saturating_mul(HAIR_CROWD) {
            let mut loose = Loose { grid: &self.grid, some: Vec::with_capacity(LOOSE) };
            self.job.trace(&mut loose, verbs, |i| p[i]);
            loose.send();
            return;
        }
        // In room this thread keeps, which is nought everywhere from one time to the next: asking for it
        // and clearing it every time takes as long as a good part of the lines do.
        let mut len = OWN.take();
        if len.len() < area {
            len.resize(area, 0);
        }
        let mut own = Grid { x0: bx0, y0: by0, w, h, len };
        self.job.trace(&mut own, verbs, |i| p[i]);
        let mut all = self.grid.lock().unwrap_or_else(|e| e.into_inner());
        let wide = all.w as usize;
        let at = (by0 - all.y0) as usize * wide + (bx0 - all.x0) as usize;
        for (r, row) in own.len[..area].chunks_exact_mut(w.max(1) as usize).enumerate() {
            for (d, v) in all.len[at + r * wide..].iter_mut().zip(row) {
                *d += *v;
                *v = 0;
            }
        }
        drop(all);
        OWN.set(own.len);
    }

    /// Lays what was gathered: a dab for all the line in each pixel, row after row.
    pub fn lay(&self, tape: &mut Tape) {
        if !tape.under(&self.job.clip) {
            return;
        }
        let grid = self.grid.lock().unwrap_or_else(|e| e.into_inner());
        let mut row = Vec::with_capacity(grid.w as usize);
        for (r, line) in grid.len.chunks_exact(grid.w.max(1) as usize).enumerate() {
            for (c, &len) in line.iter().enumerate() {
                if len > 0 {
                    let a = (len as f64 * (1.0 / STEPS) * self.job.weight).min(1.0) as f32 * self.job.alpha;
                    if a > FAINT {
                        row.push(Dab::new(grid.x0 + c as i32, grid.y0 + r as i32, a, self.job.rgb));
                    }
                }
            }
            tape.dabs(&row);
            row.clear();
        }
    }
}

impl HairJob {
    /// Walks the subpaths `verbs`, whose points in device space are given by `p`, and tells `to` the
    /// length of line in each pixel.
    #[inline(always)]
    fn trace<L: Lengths>(&self, to: &mut L, verbs: &[Verb], p: impl Fn(usize) -> Point) {
        let edge = self.edge();
        let guard = Rect::new(edge[0] - 1.0, edge[1] - 1.0, edge[2] + 1.0, edge[3] + 1.0);
        let (mut start, mut cur) = (Point::new(0.0, 0.0), Point::new(0.0, 0.0));
        let mut i = 0;
        for v in verbs {
            match v {
                Verb::Move => {
                    to.flush();
                    start = p(i);
                    cur = start;
                    i += 1;
                }
                Verb::Line => {
                    let q = p(i);
                    walk(cur, q, &edge, &mut |x, y, len| to.add(x, y, len));
                    cur = q;
                    i += 1;
                }
                Verb::Quad => {
                    let (a, b) = (p(i), p(i + 1));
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
                    let (a, b, c) = (p(i), p(i + 1), p(i + 2));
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
    /// Whether paint in the state as it is can be laid as dabs, under a clip of one shape at most, if
    /// the canvas takes them.
    #[inline]
    pub(super) fn lod_ok(&self, stroke: bool) -> bool {
        let gs = &self.t.gs;
        let p = if stroke { &gs.stroke } else { &gs.fill };
        gs.blend == Blend::Normal && gs.smask.is_none() && !gs.clip.is_nested() && p.pattern.is_none() && self.t.hidden == 0 && self.t.canvas.can_dab()
    }

    /// Whether opaque marks in the state as it is can be laid as specks, under a clip of one shape at
    /// most, if the canvas takes them.
    #[inline]
    fn specks_ok(&self, stroke: bool) -> bool {
        let gs = &self.t.gs;
        let (p, alpha) = if stroke { (&gs.stroke, gs.stroke_alpha) } else { (&gs.fill, gs.fill_alpha) };
        alpha >= 1.0 && gs.blend == Blend::Normal && gs.smask.is_none() && !gs.clip.is_nested() && p.pattern.is_none() && self.t.hidden == 0 && self.t.canvas.can_dab()
    }

    /// Lays the stroke of the line from `a` to `b` as a speck, if it is no more than a dot. Says whether
    /// it did.
    #[inline]
    pub(super) fn stroke_dot(&mut self, a: Point, b: Point) -> bool {
        let gs = &self.t.gs;
        if gs.line.cap != Cap::Round || !gs.line.dash.is_empty() || !self.specks_ok(true) {
            return false;
        }
        let m = &gs.ctm;
        let (scale, max) = (m.mean_scale(), m.max_scale());
        let width = gs.line.width * scale;
        let (a, b) = (m.apply(a.x, a.y), m.apply(b.x, b.y));
        let long = (b.x - a.x).hypot(b.y - a.y);
        if !(width > 0.0 && max <= scale * 1.02 && long <= DOT_LONG * width && width + long <= TINY_FILL && a.x.is_finite() && a.y.is_finite()) {
            return false;
        }
        let Some(tape) = self.t.canvas.dabbing(&gs.clip) else { return false };
        tape.speck(&Speck::Dot { a, b, r: width * 0.5 }, &gs.clip, gs.stroke.rgb);
        true
    }

    /// Lays a filled rectangle, given its box and its area, as a speck. Says whether it did.
    #[inline]
    fn fill_box(&mut self, b: [f64; 4], ink: f64) -> bool {
        let whole = (b[2] - b[0]) * (b[3] - b[1]);
        if !(whole > 0.0 && ink >= whole * 0.9999 && self.specks_ok(false)) {
            return false;
        }
        let Some(tape) = self.t.canvas.dabbing(&self.t.gs.clip) else { return false };
        let s = Speck::Box { lo: Point::new(b[0], b[1]), hi: Point::new(b[2], b[3]) };
        tape.speck(&s, &self.t.gs.clip, self.t.gs.fill.rgb);
        true
    }

    /// Lays the path as ink if it is one small outline of straight sides: its area, on the pixels
    /// its box touches. Says whether it did.
    #[inline]
    pub(super) fn fill_tiny(&mut self, lim: IRect) -> bool {
        let path = &self.t.path;
        let n = path.pts.len();
        let v = &path.verbs;
        // One outline, and nothing after it is closed: what `fill_code` takes.
        let last = v.len() - 1;
        if !(3..=TINY_POINTS).contains(&n)
            || v[0] != Verb::Move
            || v[1..].iter().enumerate().any(|(i, v)| *v == Verb::Move || (*v == Verb::Close && i + 1 != last))
            || !(self.lod_ok(false) || self.specks_ok(false))
        {
            return false;
        }
        // In device space and from its first point, where the numbers are small. The control points of a
        // curve hold it, so their box holds the shape.
        let m = &self.t.gs.ctm;
        let first = m.apply(path.pts[0].x, path.pts[0].y);
        let (mut x0, mut y0, mut x1, mut y1) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        let Outline { pts, pieces } = &mut self.outline;
        pts[0] = Point::new(0.0, 0.0);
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
        let (mut sides, mut kept) = (0, n);
        if v.iter().any(|v| matches!(v, Verb::Quad | Verb::Cubic)) {
            // As `fill_code` has them: a control point on one of the ends adds nothing to what holds
            // the curve, and with both there it is a line.
            let (mut from, mut to, mut curves) = (1, 1, false);
            for verb in &v[1..] {
                let k = match verb {
                    Verb::Line => 1,
                    Verb::Quad => 2,
                    Verb::Cubic => 3,
                    _ => continue,
                };
                let (cur, end) = (pts[to - 1], pts[from + k - 1]);
                let first = to;
                for j in from..from + k - 1 {
                    let q = pts[j];
                    if !((q.x == cur.x && q.y == cur.y) || (q.x == end.x && q.y == end.y)) {
                        pts[to] = q;
                        to += 1;
                    }
                }
                pts[to] = end;
                to += 1;
                from += k;
                pieces[sides] = (to - first) as u8;
                sides += 1;
                curves |= to - first > 1;
            }
            kept = to;
            if !curves {
                sides = 0;
            }
        }
        if !plain(&pieces[..sides], &pts[..kept]) {
            return false;
        }
        let ink = (twice.abs() * 0.5).min((x1 - x0) * (y1 - y0));
        let b = [x0 + first.x, y0 + first.y, x1 + first.x, y1 + first.y];
        if self.fill_box(b, ink) {
            return true;
        }
        if !self.lod_ok(false) {
            return false;
        }
        let (alpha, rgb) = (self.t.gs.fill_alpha, self.t.gs.fill.rgb);
        let Some(tape) = self.t.canvas.dabbing(&self.t.gs.clip) else { return false };
        deposit(tape, &lim, b, ink, alpha, rgb);
        true
    }

    /// The same for an outline that never was the path: `at` is where it begins, and `ops` and `vals`
    /// are the operators that follow and their operands. Says how many of each it took, if it did.
    #[inline]
    pub(super) fn fill_code(&mut self, at: [u64; 2], ops: &[u32], vals: &[u64]) -> Option<(usize, usize)> {
        const LINE: u32 = op::LINE as u32 | 2 << 8 | NUMERIC;
        const CURVE: u32 = op::CURVE as u32 | 6 << 8 | NUMERIC;
        const CURVE_V: u32 = op::CURVE_V as u32 | 4 << 8 | NUMERIC;
        const CURVE_Y: u32 = op::CURVE_Y as u32 | 4 << 8 | NUMERIC;
        const CLOSE: u32 = op::CLOSE as u32 | NUMERIC;
        const FILL: u32 = op::FILL as u32 | NUMERIC;
        let m = &self.t.gs.ctm;
        let (fx, fy) = (f64::from_bits(at[0]), f64::from_bits(at[1]));
        // In device space from the first point on, as above.
        let corner = |c: &[u64; 2]| {
            let (x, y) = (f64::from_bits(c[0]) - fx, f64::from_bits(c[1]) - fy);
            Point::new(x * m.a + y * m.c, x * m.b + y * m.d)
        };
        let cross = |a: Point, b: Point| a.x * b.y - b.x * a.y;
        let (mut lo, mut hi) = ([0.0f64; 2], [0.0f64; 2]);
        let mut grow = |p: Point| {
            let d = [p.x, p.y];
            for k in 0..2 {
                lo[k] = if d[k] < lo[k] { d[k] } else { lo[k] };
                hi[k] = if d[k] > hi[k] { d[k] } else { hi[k] };
            }
            hi[0] - lo[0] <= TINY_FILL && hi[1] - lo[1] <= TINY_FILL
        };
        let mut cur = Point::new(0.0, 0.0);
        let (mut twice, mut round) = (0.0, 0.0);
        let (mut used, mut sides) = (0, 0);
        // The points and the pieces, for `plain`.
        let Outline { pts, pieces } = &mut self.outline;
        pts[0] = Point::new(0.0, 0.0);
        let (mut n, mut parts, mut curves) = (1, 0, 0);
        for &w in ops.get(..TINY_POINTS).unwrap_or(ops) {
            let v = &vals[used..];
            match w {
                LINE => {
                    let p = corner(v.first_chunk()?);
                    if !grow(p) {
                        return None;
                    }
                    twice += cross(cur, p);
                    cur = p;
                    used += 2;
                    *pts.get_mut(n)? = p;
                    n += 1;
                    pieces[parts] = 1;
                    parts += 1;
                }
                CURVE | CURVE_V | CURVE_Y => {
                    let many = if w == CURVE { 6 } else { 4 };
                    let v = v.get(..many)?.as_chunks::<2>().0;
                    let (a, b, c) = match w {
                        CURVE => (corner(&v[0]), corner(&v[1]), corner(&v[2])),
                        CURVE_V => (cur, corner(&v[0]), corner(&v[1])),
                        _ => (corner(&v[0]), corner(&v[1]), corner(&v[1])),
                    };
                    if !(grow(a) && grow(b) && grow(c)) {
                        return None;
                    }
                    round += 6.0 * cross(cur, a) + 3.0 * cross(cur, b) + cross(cur, c) + 3.0 * cross(a, b) + 3.0 * cross(a, c) + 6.0 * cross(b, c);
                    // A control point on one of the ends adds nothing to what holds the curve, and with
                    // both there it is a line.
                    let from = n;
                    for q in [a, b] {
                        if !((q.x == cur.x && q.y == cur.y) || (q.x == c.x && q.y == c.y)) {
                            *pts.get_mut(n)? = q;
                            n += 1;
                        }
                    }
                    *pts.get_mut(n)? = c;
                    n += 1;
                    pieces[parts] = (n - from) as u8;
                    parts += 1;
                    if n - from > 1 {
                        curves = usize::MAX;
                    }
                    cur = c;
                    used += many;
                }
                CLOSE => {
                    // Only the last side may be left out.
                    if ops.get(sides + 1) != Some(&FILL) {
                        return None;
                    }
                }
                FILL => break,
                _ => return None,
            }
            sides += 1;
        }
        if used == 0 || ops.get(sides) != Some(&FILL) || !plain(&pieces[..parts & curves], &pts[..n]) || !(self.lod_ok(false) || self.specks_ok(false)) {
            return None;
        }
        let twice = twice + round * 0.1;
        let at = m.apply(fx, fy);
        if !(twice.is_finite() && at.x.is_finite() && at.y.is_finite()) {
            return None;
        }
        let ink = (twice.abs() * 0.5).min((hi[0] - lo[0]) * (hi[1] - lo[1]));
        let b = [at.x + lo[0], at.y + lo[1], at.x + hi[0], at.y + hi[1]];
        if !self.fill_box(b, ink) {
            if !self.lod_ok(false) {
                return None;
            }
            let lim = self.reach();
            let (alpha, rgb) = (self.t.gs.fill_alpha, self.t.gs.fill.rgb);
            deposit(self.t.canvas.dabbing(&self.t.gs.clip)?, &lim, b, ink, alpha, rgb);
        }
        Some((sides + 1, used))
    }

    /// How to lay the stroke of the path as ink, if its line is far thinner than a pixel: in every
    /// pixel, the length of line in it times its width.
    pub(super) fn hair_job(&self, lim: IRect) -> Option<HairJob> {
        let m = self.t.gs.ctm;
        let line = &self.t.gs.line;
        let (scale, max) = (m.mean_scale(), m.max_scale());
        let width = line.width * max;
        // Zero is the thinnest line of the device, not a thin one; dashes are for the stroker.
        if !(line.width > 0.0 && width <= HAIR && scale > 0.0 && max <= scale * 1.02) || !line.dash.is_empty() || !self.lod_ok(true) {
            return None;
        }
        Some(HairJob { m, lim, weight: width, alpha: self.t.gs.stroke_alpha, rgb: self.t.gs.stroke.rgb, clip: self.t.gs.clip.clone() })
    }

    /// Lays the stroke of the path as ink if [`Interp::hair_job`] says it can be. Says whether it did.
    pub(super) fn stroke_hair(&mut self, lim: IRect) -> bool {
        let _p = h1_core::prof!("lod.hair");
        let Some(job) = self.hair_job(lim) else { return false };
        let path = &self.t.path;
        let Some(tape) = self.t.canvas.dabbing(&self.t.gs.clip) else { return false };
        if path.pts.len() < HAIR_SPLIT {
            job.lay(tape, &path.verbs, &path.pts);
            return true;
        }
        // A long path, by several threads: parts that begin where a subpath does.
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
        let ink = HairInk::new(job);
        pool().run(parts.len() - 1, |k| {
            let ((v0, p0), (v1, p1)) = (parts[k], parts[k + 1]);
            ink.gather(&path.verbs[v0..v1], &mut path.pts[p0..p1].to_vec());
        });
        ink.lay(tape);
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
    fn outlines_that_are_what_their_area_says() {
        let lines = |p: &[(f64, f64)]| {
            let pts: Vec<Point> = p.iter().map(|&(x, y)| Point::new(x, y)).collect();
            // Told that all are lines, or one by one.
            let plain = (plain(&[], &pts), plain(&vec![1; pts.len() - 1], &pts));
            assert_eq!(plain.0, plain.1, "{p:?}");
            plain.0
        };
        // Three points, a square, the same with its first corner again, a dart and a star.
        assert!(lines(&[(0.0, 0.0), (0.4, 0.1), (0.2, 0.7)]));
        assert!(lines(&[(0.0, 0.0), (0.5, 0.0), (0.5, 0.5), (0.0, 0.5)]));
        assert!(lines(&[(0.0, 0.0), (0.0, 0.5), (0.5, 0.5), (0.5, 0.0), (0.0, 0.0)]));
        assert!(lines(&[(0.0, 0.0), (0.5, 0.2), (0.0, 0.4), (0.15, 0.2)]));
        let star = |points: usize, inner: f64, skip: usize| -> Vec<(f64, f64)> {
            (0..points)
                .map(|i| {
                    let (r, a) = (if i % 2 == 0 { 0.45 } else { inner }, std::f64::consts::TAU * (i * skip) as f64 / points as f64);
                    (0.5 + r * a.cos(), 0.5 + r * a.sin())
                })
                .collect()
        };
        for inner in [0.44, 0.3, 0.1] {
            for points in [4, 8, 10, 30] {
                let mut s = star(points, inner, 1);
                assert!(lines(&s), "{points} {inner}");
                s.reverse();
                assert!(lines(&s), "{points} {inner} back");
                s.rotate_left(3);
                assert!(lines(&s), "{points} {inner} from another");
            }
        }
        // A bow-tie, two turns, a star drawn in one stroke, and one that goes back on itself.
        assert!(!lines(&[(0.0, 0.0), (0.5, 0.5), (0.5, 0.0), (0.0, 0.5)]));
        assert!(!lines(&[(0.1, 0.0), (0.0, 0.1), (-0.1, 0.0), (0.2, 0.0), (0.0, 0.2), (-0.2, 0.0), (0.0, -0.3)]));
        assert!(!lines(&star(5, 0.45, 2)));
        assert!(!lines(&star(14, 0.45, 2)));
        assert!(!lines(&[(0.0, 0.0), (0.5, 0.0), (0.5, 0.5), (0.3, 0.1), (0.4, 0.4), (0.0, 0.5)]));
        // Nothing can be told of what is not a number.
        assert!(!lines(&[(0.0, 0.0), (0.5, f64::NAN), (0.5, 0.5), (0.0, 0.5)]));
        // A circle of four curves, and rounds of others; an eight of two, and a loop of one.
        let k = 0.5522847498;
        let curves = |p: &[(f64, f64)]| {
            let pts: Vec<Point> = p.iter().map(|&(x, y)| Point::new(x * 0.4, y * 0.4)).collect();
            plain(&vec![3; pts.len() / 3], &pts)
        };
        assert!(curves(&[(1.0, 0.0), (1.0, k), (k, 1.0), (0.0, 1.0), (-k, 1.0), (-1.0, k), (-1.0, 0.0), (-1.0, -k), (-k, -1.0), (0.0, -1.0), (k, -1.0), (1.0, -k), (1.0, 0.0)]));
        for arcs in [3, 5, 12] {
            // A round of so many arcs, from any of them and either way.
            let (step, mut round) = (std::f64::consts::TAU / arcs as f64, vec![(1.0, 0.0)]);
            let k = 4.0 / 3.0 * (step / 4.0).tan();
            for i in 0..arcs {
                let (a, b) = (step * i as f64, step * (i + 1) as f64);
                round.push((a.cos() - k * a.sin(), a.sin() + k * a.cos()));
                round.push((b.cos() + k * b.sin(), b.sin() - k * b.cos()));
                round.push((b.cos(), b.sin()));
            }
            assert!(curves(&round), "{arcs}");
            round.reverse();
            assert!(curves(&round), "{arcs} back");
        }
        assert!(!curves(&[(0.0, 0.0), (1.0, 1.0), (1.0, -1.0), (0.0, 0.0), (-1.0, 1.0), (-1.0, -1.0), (0.0, 0.0)]));
        assert!(!curves(&[(0.0, 0.0), (1.0, 1.0), (-1.0, 1.0), (0.2, 0.0)]));
        // A curve that goes more than half way round is not known to be one.
        assert!(!curves(&[(1.0, 0.0), (1.0, 2.0), (-1.0, 2.0), (-1.0, 0.0), (-1.0, -2.0), (1.0, -2.0), (1.0, 0.0)]));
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
    fn the_cuts_of_a_path_do_not_show() {
        // Short strokes near each other and all over the place, level, upright and slanted, closed and
        // open, and curves: whole, and in parts of which some go to a grid of their own and some do not.
        let mut path = Path::new();
        let mut cuts = vec![(0, 0)];
        let mut n = 1u64;
        let mut some = |max: f64| {
            n = n.wrapping_mul(0x5851f42d4c957f2d).wrapping_add(0x14057b7ef767814f);
            (n >> 40) as f64 / (1u64 << 24) as f64 * max
        };
        for i in 0..6000 {
            let near = i / 1000 % 2 == 0;
            let (x, y) = if near { (30.0 + some(8.0), 20.0 + some(8.0)) } else { (some(130.0) - 10.0, some(130.0) - 10.0) };
            match i % 4 {
                0 => path.rect(x, y, some(3.0), some(3.0)),
                1 => {
                    path.move_to(x, y);
                    path.line_to(x + some(5.0), y - some(2.0));
                    path.line_to(x, y + some(1.0));
                    path.close();
                }
                2 => {
                    path.move_to(x, y);
                    path.cubic_to(x + some(4.0), y, x, y + some(4.0), x + 1.0, y + 1.0);
                }
                _ => {
                    path.move_to(x, y);
                    path.line_to(x, y);
                    path.line_to(x, y + some(9.0));
                }
            }
            if i % 700 == 699 || some(100.0) < 1.0 {
                cuts.push((path.verbs.len(), path.pts.len()));
            }
        }
        cuts.push((path.verbs.len(), path.pts.len()));
        let ink = |cuts: &[(usize, usize)]| {
            let lim = IRect { x0: 3, y0: 0, x1: 100, y1: 90 };
            let m = Matrix::new(0.9, 0.1, -0.1, 0.9, 2.0, 1.0);
            let ink = HairInk::new(HairJob { m, lim, weight: 0.05, alpha: 1.0, rgb: [0.0; 3], clip: Clip::rect(lim) });
            for w in cuts.windows(2) {
                ink.gather(&path.verbs[w[0].0..w[1].0], &mut path.pts[w[0].1..w[1].1].to_vec());
            }
            ink.grid.into_inner().unwrap().len
        };
        let whole = ink(&[cuts[0], cuts[cuts.len() - 1]]);
        assert!(whole.iter().filter(|&&v| v > 0).count() > 5000);
        assert!(cuts.len() > 40);
        assert!(whole == ink(&cuts));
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
