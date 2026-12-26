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
//! [`crate::speck`]). Paint of a solid colour is laid this way wherever it goes but straight into a
//! knockout group: on the page or in a group, under clips and soft masks, which leave of each dab
//! the part they let through on its pixel, and with any blend mode.
//!
//! A stroke is one shape however many times its path goes over the same line, so each line of a
//! thin stroke is laid once (see [`Seen`]): drawings are full of lines written twice.

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use h1_core::geom::{IRect, Matrix, Point, Rect};
use h1_core::path::{TOLERANCE, Verb, flatten_cubic, flatten_quad};
use h1_core::stroke::Cap;
use h1_core::sys::pool;
use h1_font::Font;

use super::Interp;
use crate::canvas::{Blend, Clip, Mask, SoftMask};
use h1_core::cov::Cov;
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
/// The pixels of a box are gone through one by one when fewer than one in so many have anything.
const HAIR_SPARSE: usize = 4;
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

/// The lengths one thread gathers in the box of its lines, and which of its pixels have any: when
/// the lines are far apart few do, and only those are added to the grid all the threads share.
#[derive(Default)]
struct Own {
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    len: Vec<u64>,
    /// The pixels that have a length, as [`Own::place`] writes them, and room for one more.
    some: Vec<u64>,
    n: usize,
}

impl Own {
    #[inline(always)]
    fn place(cx: i32, cy: i32) -> u64 {
        (cy as u64) << 32 | cx as u64
    }
}

impl Lengths for Own {
    #[inline]
    fn add(&mut self, x: i32, y: i32, len: f64) {
        let (cx, cy) = (x.wrapping_sub(self.x0), y.wrapping_sub(self.y0));
        if (cx as u32) < self.w as u32 && (cy as u32) < self.h as u32 {
            let (i, more) = (cy as usize * self.w as usize + cx as usize, steps(len));
            let was = self.len[i];
            // Written down whether it is new or not, and kept only when it is: a pixel is new once,
            // when it is given its first length.
            self.some[self.n] = Own::place(cx, cy);
            self.n += ((was == 0) & (more != 0)) as usize;
            self.len[i] = was + more;
        }
    }

    #[inline]
    fn flush(&mut self) {}
}

/// The lengths of the lines of a path in a box too wide to keep one at hand for every pixel of it:
/// only those of the pixels the lines go through, found by where they are, until these are so many
/// of the box's that one for every pixel is no more to keep.
#[derive(Default)]
struct Far {
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    /// The pixels that have a length: where each is, as [`Own::place`] writes it and one more, and
    /// its length in steps. A power of two of them, all nought where there is none.
    slots: Vec<[u64; 2]>,
    /// The slots taken, in the order they were.
    taken: Vec<u32>,
    /// A length for every pixel of the box, once the lines go through that many: the slots hold
    /// none then.
    all: Vec<u64>,
}

/// The slots a [`Far`] begins with, and the most it keeps from one path to the next.
const FAR_FIRST: usize = 1 << 10;
const FAR_KEPT: usize = 1 << 16;
/// A box whose pixels with a length are more than one in this many has a length kept for every one.
const FAR_SHARE: usize = 32;

impl Far {
    /// Where the pixel at `place` is looked for first among `room` slots, a power of two.
    #[inline(always)]
    fn home(place: u64, room: usize) -> usize {
        (place.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - room.trailing_zeros())) as usize
    }

    /// For the lines of a path within the box given.
    fn begin(&mut self, x0: i32, y0: i32, w: i32, h: i32) {
        (self.x0, self.y0, self.w, self.h) = (x0, y0, w, h);
        debug_assert!(self.taken.is_empty() && self.all.is_empty());
        if self.slots.is_empty() {
            self.slots.resize(FAR_FIRST, [0; 2]);
        }
    }

    /// Twice the slots, with what there was in the order it came.
    #[cold]
    fn grow(&mut self) {
        let room = self.slots.len() * 2;
        let mut slots = vec![[0u64; 2]; room];
        for t in &mut self.taken {
            let s = self.slots[*t as usize];
            let mut i = Far::home(s[0], room);
            while slots[i][0] != 0 {
                i = (i + 1) & (room - 1);
            }
            slots[i] = s;
            *t = i as u32;
        }
        self.slots = slots;
    }

    /// From then on, a length for every pixel of the box.
    #[cold]
    fn spread(&mut self) {
        let wide = self.w as usize;
        self.all = vec![0; wide * self.h as usize];
        for t in self.taken.drain(..) {
            let [place, len] = std::mem::take(&mut self.slots[t as usize]);
            let place = place - 1;
            self.all[(place >> 32) as usize * wide + place as u32 as usize] = len;
        }
    }

    /// Tells `lay` every pixel that has a length, once each, and is left with none.
    fn each(&mut self, mut lay: impl FnMut(i32, i32, u64)) {
        let wide = self.w.max(1) as usize;
        for (i, &len) in self.all.iter().enumerate() {
            if len != 0 {
                lay(self.x0 + (i % wide) as i32, self.y0 + (i / wide) as i32, len);
            }
        }
        self.all = Vec::new();
        for t in self.taken.drain(..) {
            let [place, len] = std::mem::take(&mut self.slots[t as usize]);
            let place = place - 1;
            lay(self.x0 + place as u32 as i32, self.y0 + (place >> 32) as i32, len);
        }
        if self.slots.len() > FAR_KEPT {
            self.slots = Vec::new();
        }
    }
}

impl Lengths for Far {
    #[inline]
    fn add(&mut self, x: i32, y: i32, len: f64) {
        let (cx, cy) = (x.wrapping_sub(self.x0), y.wrapping_sub(self.y0));
        if (cx as u32) >= self.w as u32 || (cy as u32) >= self.h as u32 {
            return;
        }
        let more = steps(len);
        if !self.all.is_empty() {
            self.all[cy as usize * self.w as usize + cx as usize] += more;
            return;
        }
        if more == 0 {
            return;
        }
        let (place, room) = (Own::place(cx, cy) + 1, self.slots.len());
        let mut i = Far::home(place, room);
        loop {
            let s = &mut self.slots[i];
            if s[0] == place {
                s[1] += more;
                return;
            }
            if s[0] == 0 {
                break;
            }
            i = (i + 1) & (room - 1);
        }
        self.slots[i] = [place, more];
        self.taken.push(i as u32);
        if self.taken.len() * 2 > room {
            if self.taken.len() * FAR_SHARE > self.w as usize * self.h as usize {
                self.spread();
            } else {
                self.grow();
            }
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

/// Two numbers made one that tells them from any other two.
#[inline(always)]
pub(crate) fn mix(a: u64, b: u64) -> u64 {
    let m = (a as u128).wrapping_mul(b as u128);
    m as u64 ^ (m >> 64) as u64
}

/// What the numbers of points are made with, one for each time the program runs: lines are told
/// apart by a number each, and nobody can write two lines that have the same without knowing this.
/// Which lines are laid does not depend on it.
pub(crate) fn salt() -> [u64; 2] {
    static SALT: std::sync::OnceLock<[u64; 2]> = std::sync::OnceLock::new();
    *SALT.get_or_init(|| {
        use std::hash::BuildHasher;
        let any = std::collections::hash_map::RandomState::new();
        [any.hash_one(1u64), any.hash_one(2u64)]
    })
}

/// A number for a point. Nought is nought whatever its sign.
#[inline(always)]
fn point_key(p: Point, salt: [u64; 2]) -> u64 {
    let (x, y) = ((p.x + 0.0).to_bits(), (p.y + 0.0).to_bits());
    // What is added keeps the two apart when one of the factors comes to nought.
    mix(x ^ salt[0], y ^ salt[1]).wrapping_add(x.rotate_left(29)).wrapping_add(y.wrapping_mul(0xff51_afd7_ed55_8ccd))
}

/// What is known of a line before it is laid: nought if there is nothing to lay, and if there is,
/// [`TURNED`] says that it is laid from its second end. The rest is a number for the line, the same
/// whichever end it is written from; once sifted, only [`FRESH`] is left of it.
///
/// The end a line is laid from is the one further left, or further up of two that are as far: it
/// is where the line is that says so, and not the numbers of its ends, which are others every time
/// the program runs.
#[inline(always)]
fn line_key(a: Point, ka: u64, b: Point, kb: u64) -> u64 {
    if a.x == b.x && a.y == b.y {
        return 0;
    }
    let back = b.x < a.x || (b.x == a.x && b.y < a.y);
    let (lo, hi) = if back { (kb, ka) } else { (ka, kb) };
    let k = mix(lo ^ 0x1656_67b1_9e37_79f9, hi ^ 0x27d4_eb2f_1656_67c5).wrapping_add(hi);
    (k | FRESH) & !TURNED | if back { TURNED } else { 0 }
}

const FRESH: u64 = 1;
const TURNED: u64 = 2;

/// Where a key is looked for first among `room` places.
#[inline(always)]
fn home(key: u64, room: usize) -> usize {
    ((key >> 32) * room as u64 >> 32) as usize
}

/// Leaves of every key what [`line_key`] says, and nought of those that are in `table` already or
/// come twice. `table` is all nought where it is free, and has room to spare for all the keys.
/// Tells how many it took in.
#[inline]
fn sift_own(table: &mut [u64], keys: &mut [u64]) -> usize {
    let (room, mut held) = (table.len(), 0);
    for e in keys {
        if *e == 0 {
            continue;
        }
        let key = *e & !TURNED;
        let mut i = home(key, room);
        *e = loop {
            if table[i] == 0 {
                table[i] = key;
                held += 1;
                break FRESH | *e & TURNED;
            }
            if table[i] == key {
                break 0;
            }
            i += 1;
            if i == room {
                i = 0;
            }
        };
    }
    held
}

/// The lines of a square of the page that are laid already.
#[derive(Default)]
struct Tile {
    slots: Vec<u64>,
    held: usize,
}

/// A square holds little until it is seen to have lines.
const TILE_FIRST: usize = 64;
/// The lines a square is meant for.
const TILE_LINES: usize = 384;
/// Places for each of the lines a square is meant for, once it is seen to have them: the squares
/// that have lines have more than their share, and making room again costs more than the room.
const TILE_ROOM: usize = 4;
/// The lines sifted at a time: a square has room for all of them before any is looked for.
const TILE_RUN: usize = 64;

impl Tile {
    /// As [`sift_own`]; `room` is what a square with as many lines as most is given.
    fn sift(&mut self, keys: &mut [u64], room: usize) {
        for some in keys.chunks_mut(TILE_RUN) {
            // Never more than seven parts in ten full.
            let need = self.held + some.len();
            if need * 10 > self.slots.len() * 7 {
                let most = if need * 10 > TILE_FIRST * 7 { room } else { TILE_FIRST };
                let mut more = vec![0; most.max(need * 5 / 3 + 1).max(self.slots.len() * 2)];
                sift_own(&mut more, &mut self.slots);
                self.slots = more;
            }
            self.held += sift_own(&mut self.slots, some);
        }
    }
}

/// The lines of a path that are laid already or are being laid, by whatever thread: the stroke of a
/// path is one shape, and a line it goes over again adds nothing to it. Which of the two a thread
/// lays makes no difference, since both are the same line laid from the same end.
///
/// They are kept by where they are on the page, in squares of it: a drawing goes from one line to
/// another nearby, so a thread looks where it has just looked, and seldom where another is looking.
struct Seen {
    x0: f64,
    y0: f64,
    /// Squares to the pixel, and how many of them there are across and down.
    fine: f64,
    wide: i32,
    high: i32,
    tiles: Box<[Mutex<Tile>]>,
    room: usize,
}

impl Seen {
    /// For a path of some `lines`, more or less, laid within `lim`.
    fn new(lim: IRect, lines: usize) -> Seen {
        let (w, h) = ((lim.x1 - lim.x0).max(1) as f64, (lim.y1 - lim.y0).max(1) as f64);
        let side = (w * h / (lines / TILE_LINES).max(1) as f64).sqrt().max(4.0);
        let (wide, high) = ((w / side).ceil().max(1.0) as i32, (h / side).ceil().max(1.0) as i32);
        let tiles = wide as usize * high as usize;
        let room = (lines / tiles).saturating_mul(TILE_ROOM).max(TILE_FIRST);
        Seen {
            x0: lim.x0 as f64,
            y0: lim.y0 as f64,
            fine: 1.0 / side,
            wide,
            high,
            tiles: (0..tiles).map(|_| Mutex::default()).collect(),
            room,
        }
    }

    /// The square of a line: that of its middle, which is the same whichever end it is written from.
    #[inline(always)]
    fn tile(&self, a: Point, b: Point) -> u32 {
        let (x, y) = ((a.x + b.x) * 0.5 - self.x0, (a.y + b.y) * 0.5 - self.y0);
        // What is beyond the squares goes to the nearest, and what is no number to the first.
        let (tx, ty) = (((x * self.fine) as i32).clamp(0, self.wide - 1), ((y * self.fine) as i32).clamp(0, self.high - 1));
        (ty * self.wide + tx) as u32
    }

    /// As [`sift_own`], for some lines of the path, each in the square `at` says.
    fn sift(&self, keys: &mut [u64], at: &[u32]) {
        let mut i = 0;
        while i < keys.len() {
            let tile = at[i];
            let mut j = i + 1;
            while j < keys.len() && at[j] == tile {
                j += 1;
            }
            // One thread at a time in a square, for as long as its lines are there.
            let mut held = self.tiles[tile as usize].lock().unwrap_or_else(|e| e.into_inner());
            held.sift(&mut keys[i..j], self.room);
            drop(held);
            i = j;
        }
    }
}

/// Whether `a` and `b`, which hold a curve between `p` and `q`, lie on the line from one to the other
/// as near as curves are followed, and between the two: the curve is that line then.
#[inline]
fn level(p: Point, a: Point, b: Point, q: Point) -> bool {
    let (dx, dy) = (q.x - p.x, q.y - p.y);
    let long = dx * dx + dy * dy;
    let on = |c: Point| {
        let (cx, cy) = (c.x - p.x, c.y - p.y);
        let (along, off) = (cx * dx + cy * dy, cx * dy - cy * dx);
        along >= 0.0 && along <= long && off * off <= TOLERANCE * TOLERANCE * long
    };
    long > 0.0 && on(a) && on(b)
}

/// Whether a curve from `p` to `q` held by `a` and then `b` is followed from `q`: the same curve is
/// followed from the same end whichever way it is written, and so cut at the same places.
#[inline]
fn turned(p: Point, a: Point, b: Point, q: Point) -> bool {
    let after = |u: Point, v: Point| u.x > v.x || (u.x == v.x && u.y > v.y);
    after(p, q) || (p.x == q.x && p.y == q.y && after(a, b))
}

/// Tells `to` every line of the subpaths `verbs`, whose points in device space are given by `p`, and
/// with `None` that a subpath is over. Curves are told as the lines they are followed by.
#[inline(always)]
fn lines(verbs: &[Verb], p: impl Fn(usize) -> Point, guard: &Rect, mut to: impl FnMut(Option<(Point, Point)>)) {
    let (mut start, mut cur) = (Point::new(0.0, 0.0), Point::new(0.0, 0.0));
    let mut i = 0;
    for v in verbs {
        match v {
            Verb::Move => {
                to(None);
                start = p(i);
                cur = start;
                i += 1;
            }
            Verb::Line => {
                let q = p(i);
                to(Some((cur, q)));
                cur = q;
                i += 1;
            }
            Verb::Quad | Verb::Cubic => {
                let n = if *v == Verb::Quad { 2 } else { 3 };
                let (a, b, q) = (p(i), p(i + n - 2), p(i + n - 1));
                if level(cur, a, b, q) {
                    to(Some((cur, q)));
                } else {
                    let back = turned(cur, a, b, q);
                    let (from, a, b, end) = if back { (q, b, a, cur) } else { (cur, a, b, q) };
                    let mut at = from;
                    let mut out = |x: f64, y: f64| {
                        let next = Point::new(x, y);
                        to(Some((at, next)));
                        at = next;
                    };
                    if n == 2 {
                        flatten_quad(from, a, end, guard, TOLERANCE, &mut out);
                    } else {
                        flatten_cubic(from, a, b, end, guard, TOLERANCE, &mut out);
                    }
                }
                cur = q;
                i += n;
            }
            Verb::Close => {
                to(Some((cur, start)));
                cur = start;
            }
        }
    }
    to(None);
}

/// The keys of the lines of the subpaths `verbs`, in the order [`lines`] tells them, each given to `to`
/// with the ends of its line. A line wholly beyond one side of `edge` has nothing to lay.
#[inline(always)]
fn keys_of(verbs: &[Verb], p: impl Fn(usize) -> Point, guard: &Rect, edge: &[f64; 4], mut to: impl FnMut(u64, Point, Point)) {
    let salt = salt();
    let [x0, y0, x1, y1] = *edge;
    // The end of a line is most often where the next begins.
    let (mut last, mut key) = (Point::new(f64::NAN, f64::NAN), 0);
    lines(verbs, p, guard, |l| {
        if let Some((a, b)) = l {
            let out = (a.x < x0 && b.x < x0) || (a.x > x1 && b.x > x1) || (a.y < y0 && b.y < y0) || (a.y > y1 && b.y > y1);
            let line = if out {
                0
            } else {
                let ka = if a.x.to_bits() == last.x.to_bits() && a.y.to_bits() == last.y.to_bits() { key } else { point_key(a, salt) };
                (last, key) = (b, point_key(b, salt));
                line_key(a, ka, b, key)
            };
            to(line, a, b);
        }
    });
}

thread_local! {
    /// The keys of the lines of a short path a thread is about to lay, and a table to sift them.
    static KEYS: Cell<Vec<u64>> = const { Cell::new(Vec::new()) };
    static TABLE: Cell<Vec<u64>> = const { Cell::new(Vec::new()) };
    /// The ends of the subpaths of a short path that has caps, and a table to settle them.
    static ENDS: Cell<(Vec<End>, Vec<[u64; 2]>)> = const { Cell::new((Vec::new(), Vec::new())) };
    /// The points of a short path in device space, and the lengths it lays if it stays within a
    /// small box: these are all nought from one path to the next.
    static PATCH: Cell<(Vec<Point>, Own)> =
        const { Cell::new((Vec::new(), Own { x0: 0, y0: 0, w: 0, h: 0, len: Vec::new(), some: Vec::new(), n: 0 })) };
    /// The lengths a short path lays if its box is wider than that: none from one path to the next.
    static FAR: Cell<Far> = const { Cell::new(Far { x0: 0, y0: 0, w: 0, h: 0, slots: Vec::new(), taken: Vec::new(), all: Vec::new() }) };
}

/// Pixels in the box of a short path up to which a length is kept at hand for every one of them.
/// In a wider box they are kept for the pixels its lines go through (see [`Far`]). Either way the
/// lengths of a path are added up pixel by pixel before any is laid: the stroke of a path is one
/// shape, and what two of its lines leave in a pixel is the sum of both, not one over the other,
/// whatever it is painted with.
const PATCH_AREA: usize = 1 << 16;

/// What the caps of a thin stroke add to it, as length of line: at the end of a line that no other
/// line of the path goes on from, and where a subpath is a point and no more.
#[derive(Clone, Copy)]
struct Caps {
    end: f64,
    dot: f64,
}

/// An end of a subpath of a thin stroke that has caps, to be settled with all the others of its path.
#[derive(Clone, Copy)]
struct End {
    /// A number for the point…
    at: u64,
    /// … one for the line that ends there, nought if the subpath is that point and no more…
    line: u64,
    /// … and its pixel.
    x: i32,
    y: i32,
}

/// Tells `to` the ends of the subpaths `verbs`, whose points are given by `p`, where a cap may be:
/// both ends of one that is not closed, each with the nearest point of the subpath that is not on
/// it, which says what line ends there; and with `None`, the point of a subpath that never leaves
/// it. A subpath with no line in it and never closed is not there at all.
fn ends(verbs: &[Verb], p: impl Fn(usize) -> Point, mut to: impl FnMut(Point, Option<Point>)) {
    let same = |a: Point, b: Point| a.x == b.x && a.y == b.y;
    // The points `from..till` come after `first` in a subpath.
    let mut over = |first: Point, from: usize, till: usize, closed: bool| {
        let Some(k) = (from..till).find(|&k| !same(p(k), first)) else { return to(first, None) };
        if closed {
            return;
        }
        to(first, Some(p(k)));
        let last = p(till - 1);
        let near = (from..till - 1).rev().map(&p).find(|q| !same(*q, last)).unwrap_or(first);
        if !same(near, last) {
            to(last, Some(near));
        }
    };
    let mut first = None;
    let (mut from, mut i, mut any) = (0, 0, false);
    for v in verbs {
        match v {
            Verb::Move => {
                if let Some(f) = first.filter(|_| any) {
                    over(f, from, i, false);
                }
                first = Some(p(i));
                i += 1;
                (from, any) = (i, false);
            }
            Verb::Line => (i, any) = (i + 1, true),
            Verb::Quad => (i, any) = (i + 2, true),
            Verb::Cubic => (i, any) = (i + 3, true),
            Verb::Close => {
                // What follows goes on from where the subpath began.
                if let Some(f) = first {
                    over(f, from, i, true);
                }
                (from, any) = (i, false);
            }
        }
    }
    if let Some(f) = first.filter(|_| any) {
        over(f, from, i, false);
    }
}

/// What ends at the points of a square of the page where subpaths of a long path with caps end:
/// each point once, however many times the path comes to it.
#[derive(Default)]
struct Spots {
    held: usize,
    /// A number for the point, nought where there is none; then one for the line that ends there,
    /// whether more than one does, and the pixel, counted along the rows of what the path is laid
    /// within.
    slots: Vec<[u64; 2]>,
}

impl Spots {
    /// The number of the line is above this many bits, and nought if there is none.
    const LINE: u32 = 34;
    /// More than one line ends there.
    const MANY: u64 = 1 << 33;

    /// Notes that the line numbered `line` ends at the point numbered `at`, in `pixel`: no line, if
    /// nought.
    fn meet(&mut self, at: u64, line: u64, pixel: u32) {
        // Never more than seven parts in ten full.
        if (self.held + 1) * 10 > self.slots.len() * 7 {
            let room = (self.slots.len() * 2).max(16);
            let old = std::mem::replace(&mut self.slots, vec![[0; 2]; room]);
            for s in old.into_iter().filter(|s| s[0] != 0) {
                let i = self.slot(s[0]);
                self.slots[i] = s;
            }
        }
        let i = self.slot(at);
        let s = &mut self.slots[i];
        if s[0] == 0 {
            *s = [at, line << Self::LINE | pixel as u64];
            self.held += 1;
        } else if line != 0 {
            match s[1] >> Self::LINE {
                0 => s[1] |= line << Self::LINE,
                l if l != line => s[1] |= Self::MANY,
                _ => {}
            }
        }
    }

    /// Where the point numbered `at` is, or would be put.
    fn slot(&self, at: u64) -> usize {
        let room = self.slots.len();
        let mut i = home(at, room);
        while self.slots[i][0] != 0 && self.slots[i][0] != at {
            i += 1;
            if i == room {
                i = 0;
            }
        }
        i
    }

    /// Tells `add` what the caps add, pixel by pixel: as [`settle`].
    fn settle(&self, caps: Caps, mut add: impl FnMut(u32, f64)) {
        for s in self.slots.iter().filter(|s| s[0] != 0 && s[1] & Self::MANY == 0) {
            let len = if s[1] >> Self::LINE == 0 { caps.dot } else { caps.end };
            if len > 0.0 {
                add(s[1] as u32, len);
            }
        }
    }
}

/// Tells `add` what the caps at `ends` add, in the order these come: a cap where one line ends
/// and no other does, however many times it is written; a dot where there is a point and no line;
/// nothing where lines meet, which is a join. What is added does not depend on the order. `table`
/// is room to work in.
fn settle(caps: Caps, ends: &[End], table: &mut Vec<[u64; 2]>, mut add: impl FnMut(i32, i32, f64)) {
    const MANY: u64 = 1;
    const DONE: u64 = 2;
    let room = ends.len() * 2;
    table.clear();
    table.resize(room, [0; 2]);
    let slot = |table: &[[u64; 2]], at: u64| {
        let mut i = home(at, room);
        while table[i][0] != 0 && table[i][0] != at {
            i += 1;
            if i == room {
                i = 0;
            }
        }
        i
    };
    for e in ends {
        let i = slot(table, e.at);
        let s = &mut table[i];
        s[0] = e.at;
        if e.line != 0 {
            if s[1] & !3 == 0 {
                s[1] |= e.line;
            } else if s[1] & !3 != e.line {
                s[1] |= MANY;
            }
        }
    }
    for e in ends {
        let i = slot(table, e.at);
        let s = &mut table[i];
        if s[1] & (MANY | DONE) != 0 {
            continue;
        }
        s[1] |= DONE;
        let len = if s[1] & !3 == 0 { caps.dot } else { caps.end };
        if len > 0.0 {
            add(e.x, e.y, len);
        }
    }
}

/// The lines sifted and then walked at a time by [`HairJob::trace_new`].
const BATCH: usize = 128;

/// Some lines of a path on their way to being laid: their keys, the squares they are in and their ends.
struct Batch {
    n: usize,
    keys: [u64; BATCH],
    at: [u32; BATCH],
    ends: [(Point, Point); BATCH],
}

impl Batch {
    /// Walks those that `seen` did not have, and is left with none.
    #[inline(always)]
    fn lay<L: Lengths>(&mut self, seen: &Seen, edge: &[f64; 4], to: &mut L) {
        let n = std::mem::take(&mut self.n);
        seen.sift(&mut self.keys[..n], &self.at[..n]);
        for (key, &(a, b)) in self.keys[..n].iter().zip(&self.ends) {
            if *key != 0 {
                let (a, b) = if key & TURNED != 0 { (b, a) } else { (a, b) };
                walk(a, b, edge, &mut |x, y, len| to.add(x, y, len));
            }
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
    /// How its lines end.
    cap: Cap,
    /// The clip and the soft mask it is under, and the blend mode it is painted with.
    clip: Clip,
    blend: Blend,
    smask: Option<Arc<SoftMask>>,
}

thread_local! {
    /// The lengths a thread gathers before it adds them to those of all, and where they are: see
    /// [`HairInk::gather`].
    static OWN: Cell<(Vec<u64>, Vec<u64>)> = const { Cell::new((Vec::new(), Vec::new())) };
}

/// The ink of a long thin stroke, gathered by several threads.
pub(super) struct HairInk {
    job: HairJob,
    grid: Mutex<Grid>,
    seen: Seen,
    /// The points where its subpaths end, if it has caps, in the squares the lines are kept in.
    ends: Box<[Mutex<Spots>]>,
}

impl HairJob {
    fn edge(&self) -> [f64; 4] {
        [self.lim.x0 as f64, self.lim.y0 as f64, self.lim.x1 as f64, self.lim.y1 as f64]
    }

    /// Beyond it a curve is as good as the line between its ends.
    fn guard(&self) -> Rect {
        let edge = self.edge();
        Rect::new(edge[0] - 1.0, edge[1] - 1.0, edge[2] + 1.0, edge[3] + 1.0)
    }

    /// What its caps add, if they add anything: half a disc or half a square of the width of the
    /// line at an end, and a whole disc where a subpath is a point, which only round ones show.
    fn caps(&self) -> Option<Caps> {
        match self.cap {
            Cap::Butt => None,
            Cap::Round => Some(Caps { end: std::f64::consts::PI / 8.0 * self.weight, dot: std::f64::consts::PI / 4.0 * self.weight }),
            Cap::Square => Some(Caps { end: 0.5 * self.weight, dot: 0.0 }),
        }
    }

    /// Tells `to` the ends of the subpaths `verbs`, whose points in device space are given by `p`,
    /// where a cap may be and would be within reach.
    fn ends(&self, verbs: &[Verb], p: impl Fn(usize) -> Point, mut to: impl FnMut(End)) {
        let salt = salt();
        let [x0, y0, x1, y1] = self.edge();
        ends(verbs, p, |at, near| {
            if !(at.x >= x0 && at.x < x1 && at.y >= y0 && at.y < y1) {
                return;
            }
            let ka = point_key(at, salt);
            let line = near.map_or(0, |q| (line_key(at, ka, q, point_key(q, salt)) & !3).max(4));
            to(End { at: ka | 1, line, x: floor(at.x), y: floor(at.y) });
        });
    }

    /// Tells `to` what the caps of the subpaths `verbs` add, whose points in device space are given
    /// by `p`.
    #[inline]
    fn cap<L: Lengths>(&self, to: &mut L, verbs: &[Verb], p: impl Fn(usize) -> Point) {
        let Some(caps) = self.caps() else { return };
        let (mut ends, mut table) = ENDS.take();
        ends.clear();
        self.ends(verbs, p, |e| ends.push(e));
        let mut one = |e: &End| {
            let len = if e.line == 0 { caps.dot } else { caps.end };
            if len > 0.0 {
                to.add(e.x, e.y, len);
            }
        };
        match &ends[..] {
            [] => {}
            [e] => one(e),
            // The two ends of one line, most often.
            [a, b] if a.at != b.at => {
                one(a);
                one(b);
            }
            _ => settle(caps, &ends, &mut table, |x, y, len| to.add(x, y, len)),
        }
        ENDS.set((ends, table));
    }

    /// Lays the subpaths `verbs`, whose points are `p`, on `tape`: all of the path.
    fn lay(&self, tape: &mut Tape, verbs: &[Verb], p: &[Point]) {
        tape.under(&self.clip, self.blend, self.smask.as_ref());
        let mut hair = Hair { tape, lim: self.lim, weight: self.weight, alpha: self.alpha, rgb: self.rgb, cells: [(0, 0, 0.0); 8], used: 0 };
        // One line is there once. Its caps go first: they are where it begins and ends.
        if verbs.len() <= 2 {
            let at = |i: usize| self.m.apply(p[i].x, p[i].y);
            self.cap(&mut hair, verbs, at);
            self.trace(&mut hair, verbs, at, None);
            return hair.flush();
        }
        let (mut dev, mut own) = PATCH.take();
        dev.clear();
        // The control points of a curve hold it. What is no number fails every comparison.
        let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
        dev.extend(p.iter().map(|q| {
            let q = self.m.apply(q.x, q.y);
            let d = [q.x, q.y];
            for k in 0..2 {
                lo[k] = if d[k] < lo[k] { d[k] } else { lo[k] };
                hi[k] = if d[k] > hi[k] { d[k] } else { hi[k] };
            }
            q
        }));
        let at = |i: usize| dev[i];
        let mut keys = KEYS.take();
        keys.clear();
        keys_of(verbs, at, &self.guard(), &self.edge(), |key, _, _| keys.push(key));
        let room = keys.len() * 2;
        if room <= 64 {
            sift_own(&mut [0; 64][..room], &mut keys);
        } else {
            let mut table = TABLE.take();
            table.clear();
            table.resize(room, 0);
            sift_own(&mut table, &mut keys);
            TABLE.set(table);
        }
        let lim = self.lim;
        let clamp = |v: f64, lo: i32, hi: i32| v.clamp(lo as f64, hi as f64) as i32;
        let (x0, y0) = (clamp(lo[0].floor(), lim.x0, lim.x1), clamp(lo[1].floor(), lim.y0, lim.y1));
        let (x1, y1) = (clamp(hi[0].floor() + 1.0, lim.x0, lim.x1), clamp(hi[1].floor() + 1.0, lim.y0, lim.y1));
        let (w, h) = ((x1 - x0).max(0), (y1 - y0).max(0));
        let area = w as usize * h as usize;
        if area <= PATCH_AREA {
            // All of it is added up, and then each pixel is laid once.
            (own.x0, own.y0, own.w, own.h, own.n) = (x0, y0, w, h, 0);
            if own.len.len() < area {
                own.len.resize(area, 0);
                own.some.resize(area + 1, 0);
            }
            self.trace(&mut own, verbs, at, Some(&keys));
            self.cap(&mut own, verbs, at);
            for &place in &own.some[..own.n] {
                let (cx, cy) = (place as u32 as usize, (place >> 32) as usize);
                let len = std::mem::take(&mut own.len[cy * w as usize + cx]);
                let a = (len as f64 * (1.0 / STEPS) * self.weight).min(1.0) as f32 * self.alpha;
                if a > FAINT {
                    hair.tape.dab(Dab::new(x0 + cx as i32, y0 + cy as i32, a, self.rgb));
                }
            }
        } else {
            // The same, with a length only where the lines go.
            let mut far = FAR.take();
            far.begin(x0, y0, w, h);
            self.trace(&mut far, verbs, at, Some(&keys));
            self.cap(&mut far, verbs, at);
            far.each(|x, y, len| {
                let a = (len as f64 * (1.0 / STEPS) * self.weight).min(1.0) as f32 * self.alpha;
                if a > FAINT {
                    hair.tape.dab(Dab::new(x, y, a, self.rgb));
                }
            });
            FAR.set(far);
        }
        KEYS.set(keys);
        PATCH.set((dev, own));
    }
}

/// Pixels in the box of a thin stroke up to which its ink is worked out for a canvas that takes no
/// dabs.
const COVER_AREA: usize = 1 << 22;

impl HairJob {
    /// How much of each pixel the stroke of the subpaths `verbs`, whose points are `p`, covers:
    /// the ink [`HairJob::lay`] lays as dabs, for a canvas that takes none. Nothing when the box
    /// of the path within the limits is too large to keep a length for every pixel of it.
    fn cover(&self, verbs: &[Verb], p: &[Point]) -> Option<Cov> {
        let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
        let dev: Vec<Point> = p
            .iter()
            .map(|q| {
                let q = self.m.apply(q.x, q.y);
                let d = [q.x, q.y];
                for k in 0..2 {
                    lo[k] = if d[k] < lo[k] { d[k] } else { lo[k] };
                    hi[k] = if d[k] > hi[k] { d[k] } else { hi[k] };
                }
                q
            })
            .collect();
        let at = |i: usize| dev[i];
        let mut keys = Vec::new();
        keys_of(verbs, at, &self.guard(), &self.edge(), |key, _, _| keys.push(key));
        let mut table = vec![0u64; keys.len() * 2];
        sift_own(&mut table, &mut keys);
        let lim = self.lim;
        let clamp = |v: f64, lo: i32, hi: i32| v.clamp(lo as f64, hi as f64) as i32;
        let (x0, y0) = (clamp(lo[0].floor(), lim.x0, lim.x1), clamp(lo[1].floor(), lim.y0, lim.y1));
        let (x1, y1) = (clamp(hi[0].floor() + 1.0, lim.x0, lim.x1), clamp(hi[1].floor() + 1.0, lim.y0, lim.y1));
        let (w, h) = ((x1 - x0).max(0), (y1 - y0).max(0));
        let area = w as usize * h as usize;
        if area > COVER_AREA {
            return None;
        }
        let mut cov = Cov::new(y0);
        if area == 0 {
            return Some(cov);
        }
        let mut grid = Grid { x0, y0, w, h, len: vec![0; area] };
        self.trace(&mut grid, verbs, at, Some(&keys));
        self.cap(&mut grid, verbs, at);
        let mut vals: Vec<f32> = Vec::with_capacity(w as usize);
        for row in grid.len.chunks_exact(w as usize) {
            vals.clear();
            vals.extend(row.iter().map(|&len| (len as f64 * (1.0 / STEPS) * self.weight).min(1.0) as f32));
            cov.push_values(x0, &vals);
            cov.end_row();
        }
        Some(cov)
    }
}

impl HairInk {
    /// Adds what the caps add, once all the path is in: the ends are then forgotten.
    fn cap(&self) {
        let Some(caps) = self.job.caps() else { return };
        let mut grid = self.grid.lock().unwrap_or_else(|e| e.into_inner());
        let (x0, y0, wide) = (grid.x0, grid.y0, grid.w.max(1) as u32);
        for spots in &self.ends {
            let spots = std::mem::take(&mut *spots.lock().unwrap_or_else(|e| e.into_inner()));
            spots.settle(caps, |pixel, len| grid.add(x0 + (pixel % wide) as i32, y0 + (pixel / wide) as i32, len));
        }
    }

    /// For a path of some `lines`, more or less.
    pub fn new(job: HairJob, lines: usize) -> HairInk {
        let l = job.lim;
        let (w, h) = ((l.x1 - l.x0).max(0), (l.y1 - l.y0).max(0));
        let seen = Seen::new(l, lines);
        let ends = if job.caps().is_some() { seen.tiles.len() } else { 0 };
        HairInk {
            job,
            grid: Mutex::new(Grid { x0: l.x0, y0: l.y0, w, h, len: vec![0; w as usize * h as usize] }),
            seen,
            ends: (0..ends).map(|_| Mutex::default()).collect(),
        }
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
        // The ends where a cap may be, for when all the path is in: what a cap adds depends on
        // what else ends there.
        if !self.ends.is_empty() {
            let wide = (lim.x1 - lim.x0) as u32;
            // One thread at a time in a square, and it stays while the ends it comes to are there.
            let mut held: Option<(usize, std::sync::MutexGuard<Spots>)> = None;
            self.job.ends(verbs, |i| p[i], |e| {
                let mid = Point::new(e.x as f64 + 0.5, e.y as f64 + 0.5);
                let tile = self.seen.tile(mid, mid) as usize;
                if held.as_ref().is_none_or(|h| h.0 != tile) {
                    held = None;
                    held = Some((tile, self.ends[tile].lock().unwrap_or_else(|e| e.into_inner())));
                }
                let line = if e.line == 0 { 0 } else { (e.line >> Spots::LINE).max(1) };
                let pixel = ((e.y - lim.y0) as u32).wrapping_mul(wide).wrapping_add((e.x - lim.x0) as u32);
                if let Some((_, spots)) = &mut held {
                    spots.meet(e.at, line, pixel);
                }
            });
        }
        let ([x0, y0], [x1, y1]) = (lo, hi);
        let clamp = |v: f64, lo: i32, hi: i32| v.clamp(lo as f64, hi as f64) as i32;
        let (bx0, by0) = (clamp(x0.floor(), lim.x0, lim.x1), clamp(y0.floor(), lim.y0, lim.y1));
        let (bx1, by1) = (clamp(x1.floor() + 1.0, lim.x0, lim.x1), clamp(y1.floor() + 1.0, lim.y0, lim.y1));
        let (w, h) = ((bx1 - bx0).max(0), (by1 - by0).max(0));
        let area = w as usize * h as usize;
        // Only the lines that no other part of the path has, nor this one twice.
        if area > p.len().saturating_mul(HAIR_CROWD) {
            let mut loose = Loose { grid: &self.grid, some: Vec::with_capacity(LOOSE) };
            self.job.trace_new(&mut loose, verbs, |i| p[i], &self.seen);
            return loose.send();
        }
        // In room this thread keeps, which is nought everywhere from one time to the next: asking for it
        // and clearing it every time takes as long as a good part of the lines do.
        // What there was is not kept when more is needed: the one is nought and the other nothing.
        let (mut len, mut some) = OWN.take();
        if len.len() < area {
            len = vec![0; area];
        }
        if some.len() <= area {
            some = vec![0; area + 1];
        }
        let mut own = Own { x0: bx0, y0: by0, w, h, len, some, n: 0 };
        self.job.trace_new(&mut own, verbs, |i| p[i], &self.seen);
        let mut all = self.grid.lock().unwrap_or_else(|e| e.into_inner());
        let (wide, w) = (all.w as usize, w as usize);
        let at = (by0 - all.y0) as usize * wide + (bx0 - all.x0) as usize;
        if own.n.saturating_mul(HAIR_SPARSE) < area {
            // Few pixels have anything: one by one, which comes to the same sums.
            for &place in &own.some[..own.n] {
                let (cx, cy) = (place as u32 as usize, (place >> 32) as usize);
                let v = &mut own.len[cy * w + cx];
                all.len[at + cy * wide + cx] += *v;
                *v = 0;
            }
        } else {
            for (r, row) in own.len[..area].chunks_exact_mut(w.max(1)).enumerate() {
                for (d, v) in all.len[at + r * wide..].iter_mut().zip(row) {
                    *d += *v;
                    *v = 0;
                }
            }
        }
        drop(all);
        OWN.set((own.len, own.some));
    }

    /// Lays what was gathered: a dab for all the line in each pixel, row after row.
    pub fn lay(&self, tape: &mut Tape) {
        tape.under(&self.job.clip, self.job.blend, self.job.smask.as_ref());
        self.cap();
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
    /// length of line in each pixel. With `keys`, those of its lines once sifted: only the ones
    /// that are left are walked.
    #[inline(always)]
    fn trace<L: Lengths>(&self, to: &mut L, verbs: &[Verb], p: impl Fn(usize) -> Point, keys: Option<&[u64]>) {
        let edge = self.edge();
        let mut k = 0;
        lines(verbs, p, &self.guard(), |l| {
            let Some((mut a, mut b)) = l else { return to.flush() };
            if let Some(keys) = keys {
                let key = keys.get(k).copied().unwrap_or(FRESH);
                k += 1;
                if key == 0 {
                    return;
                }
                if key & TURNED != 0 {
                    (a, b) = (b, a);
                }
            }
            walk(a, b, &edge, &mut |x, y, len| to.add(x, y, len));
        });
    }

    /// As [`HairJob::trace`] for the lines `seen` does not have, which it has from then on: the
    /// path is gone through once, and its lines are sifted and walked a few at a time. `to` is not
    /// told where a subpath ends.
    #[inline(always)]
    fn trace_new<L: Lengths>(&self, to: &mut L, verbs: &[Verb], p: impl Fn(usize) -> Point, seen: &Seen) {
        let edge = self.edge();
        let nowhere = Point::new(0.0, 0.0);
        let mut some = Batch { n: 0, keys: [0; BATCH], at: [0; BATCH], ends: [(nowhere, nowhere); BATCH] };
        keys_of(verbs, p, &self.guard(), &edge, |key, a, b| {
            // A line with nothing to lay is in no square.
            if key == 0 {
                return;
            }
            (some.keys[some.n], some.at[some.n], some.ends[some.n]) = (key, seen.tile(a, b), (a, b));
            some.n += 1;
            if some.n == BATCH {
                some.lay(seen, &edge, to);
            }
        });
        some.lay(seen, &edge, to);
    }
}

impl Interp<'_> {
    /// Whether paint in the state as it is can be laid as dabs, under whatever clip and soft mask
    /// there are and with whatever blend mode, if the canvas takes them. In a knockout group what
    /// is painted takes the place of what the group held where it lies, which is what lying over
    /// it does when the paint lets nothing through: only that is laid as dabs there.
    #[inline]
    pub(super) fn lod_ok(&self, stroke: bool) -> bool {
        let gs = &self.t.gs;
        let (p, alpha) = if stroke { (&gs.stroke, gs.stroke_alpha) } else { (&gs.fill, gs.fill_alpha) };
        p.pattern.is_none()
            && self.t.hidden == 0
            && self.t.canvas.can_dab()
            && (!self.t.canvas.in_knockout() || alpha >= 1.0 && gs.blend == Blend::Normal && gs.smask.is_none())
    }

    /// The soft mask that what is painted now is under, if there is one: painted first, if it was not.
    #[inline]
    pub(super) fn dab_mask(&mut self) -> Option<Arc<SoftMask>> {
        if self.t.gs.smask.is_none() {
            return None;
        }
        self.current_mask()
    }

    /// Whether opaque marks in the state as it is can be laid as specks, under whatever clip there
    /// is, if the canvas takes them.
    #[inline]
    fn specks_ok(&self, stroke: bool) -> bool {
        let gs = &self.t.gs;
        let (p, alpha) = if stroke { (&gs.stroke, gs.stroke_alpha) } else { (&gs.fill, gs.fill_alpha) };
        alpha >= 1.0 && gs.blend == Blend::Normal && gs.smask.is_none() && p.pattern.is_none() && self.t.hidden == 0 && self.t.canvas.can_dab()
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
        let Some(tape) = self.t.canvas.dabbing(&gs.clip, Blend::Normal, None) else { return false };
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
        let Some(tape) = self.t.canvas.dabbing(&self.t.gs.clip, Blend::Normal, None) else { return false };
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
        let mask = self.dab_mask();
        let Some(tape) = self.t.canvas.dabbing(&self.t.gs.clip, self.t.gs.blend, mask.as_ref()) else { return false };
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
            let mask = self.dab_mask();
            deposit(self.t.canvas.dabbing(&self.t.gs.clip, self.t.gs.blend, mask.as_ref())?, &lim, b, ink, alpha, rgb);
        }
        Some((sides + 1, used))
    }

    /// The width in pixels of the line of the path, if it is far thinner than a pixel and its
    /// stroke can be laid as ink: in every pixel, the length of line in it times its width.
    fn hair_width(&self) -> Option<f64> {
        let m = self.t.gs.ctm;
        let line = &self.t.gs.line;
        let (scale, max) = (m.mean_scale(), m.max_scale());
        let width = line.width * max;
        // Zero is the thinnest line of the device, not a thin one; dashes are for the stroker.
        (line.width > 0.0 && width <= HAIR && scale > 0.0 && max <= scale * 1.02 && line.dash.is_empty()).then_some(width)
    }

    /// How to lay the stroke of the path as ink, if [`Interp::hair_width`] says it can be.
    pub(super) fn hair_job(&mut self, lim: IRect) -> Option<HairJob> {
        let m = self.t.gs.ctm;
        let width = self.hair_width()?;
        if !self.lod_ok(true) {
            return None;
        }
        let smask = self.dab_mask();
        let gs = &self.t.gs;
        Some(HairJob { m, lim, weight: width, alpha: gs.stroke_alpha, rgb: gs.stroke.rgb, cap: gs.line.cap, clip: gs.clip.clone(), blend: gs.blend, smask })
    }

    /// [`Interp::stroke_hair`] on a canvas that takes no dabs, as the texture of a group is: the
    /// same ink, as how much of each pixel the stroke covers, so that a line is the same line
    /// wherever it is drawn.
    fn stroke_hair_cover(&mut self, lim: IRect) -> bool {
        let Some(width) = self.hair_width() else { return false };
        if self.t.hidden != 0 {
            return false;
        }
        let gs = &self.t.gs;
        let job = HairJob { m: gs.ctm, lim, weight: width, alpha: 1.0, rgb: [0.0; 3], cap: gs.line.cap, clip: gs.clip.clone(), blend: gs.blend, smask: None };
        let Some(cov) = job.cover(&self.t.path.verbs, &self.t.path.pts) else { return false };
        self.paint(Mask::Cov(cov), true, 1.0);
        true
    }

    /// Lays the stroke of the path as ink if [`Interp::hair_job`] says it can be. Says whether it did.
    pub(super) fn stroke_hair(&mut self, lim: IRect) -> bool {
        let _p = h1_core::prof!("lod.hair");
        if !self.t.canvas.can_dab() {
            return self.stroke_hair_cover(lim);
        }
        let Some(job) = self.hair_job(lim) else { return false };
        let path = &self.t.path;
        let Some(tape) = self.t.canvas.dabbing(&self.t.gs.clip, job.blend, job.smask.as_ref()) else { return false };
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
        let ink = HairInk::new(job, path.verbs.len());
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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
            let ink = HairInk::new(HairJob { m, lim, weight: 0.05, alpha: 1.0, rgb: [0.0; 3], cap: Cap::Butt, clip: Clip::rect(lim), blend: Blend::Normal, smask: None }, 16);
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

    /// A shape of a drawing: a line of several sides, closed or not, or a curve.
    enum Shape {
        Sides(Vec<(f64, f64)>, bool),
        Curve([(f64, f64); 4]),
    }

    /// Writes a shape in one of four ways that stroke the same.
    fn write(path: &mut Path, shape: &Shape, how: usize) {
        match shape {
            Shape::Sides(p, closed) => match how {
                // As it is, and from the other end.
                0 | 1 => {
                    let p: Vec<_> = if how == 0 { p.clone() } else { p.iter().rev().copied().collect() };
                    path.move_to(p[0].0, p[0].1);
                    p[1..].iter().for_each(|q| path.line_to(q.0, q.1));
                    if *closed {
                        path.close();
                    }
                }
                // Every side a subpath of its own, there and back.
                2 => {
                    let n = p.len();
                    for k in 0..n - 1 + *closed as usize {
                        let (a, b) = (p[k], p[(k + 1) % n]);
                        path.move_to(a.0, a.1);
                        path.line_to(b.0, b.1);
                        path.line_to(a.0, a.1);
                        path.close();
                    }
                }
                // Sides that are curves with nothing round about them.
                _ => {
                    path.move_to(p[0].0, p[0].1);
                    for (k, w) in p.windows(2).enumerate() {
                        let (a, b) = (w[0], w[1]);
                        let on = |t: f64| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
                        match k % 3 {
                            0 => path.cubic_to(a.0, a.1, on(0.7).0, on(0.7).1, b.0, b.1),
                            1 => path.cubic_to(on(0.2).0, on(0.2).1, b.0, b.1, b.0, b.1),
                            _ => path.quad_to(on(0.9).0, on(0.9).1, b.0, b.1),
                        }
                    }
                    if *closed {
                        path.close();
                    }
                }
            },
            Shape::Curve(c) => {
                let c = if how % 2 == 0 { *c } else { [c[3], c[2], c[1], c[0]] };
                path.move_to(c[0].0, c[0].1);
                path.cubic_to(c[1].0, c[1].1, c[2].0, c[2].1, c[3].0, c[3].1);
            }
        }
    }

    /// A drawing, and how many of its shapes: once each, and then with every one of them several times
    /// more, far from where it was first and written in other ways.
    fn drawing(shapes: usize) -> (Path, Path, Vec<(usize, usize)>) {
        let mut n = 3u64;
        let mut some = |max: f64| {
            n = n.wrapping_mul(0x5851f42d4c957f2d).wrapping_add(0x14057b7ef767814f);
            (n >> 40) as f64 / (1u64 << 24) as f64 * max
        };
        let all: Vec<Shape> = (0..shapes)
            .map(|i| {
                let (x, y) = (some(110.0) - 5.0, some(100.0) - 5.0);
                match i % 3 {
                    0 => Shape::Sides(vec![(x, y), (x + 0.2 + some(3.0), y), (x + 0.3 + some(3.0), y + 0.2 + some(3.0)), (x, y + 0.4 + some(2.0))], true),
                    1 => Shape::Sides(vec![(x, y), (x + 0.1 + some(40.0), y - some(9.0)), (x - 0.1 - some(2.0), y + 0.1 + some(5.0))], false),
                    _ => Shape::Curve([(x, y), (x + 1.0 + some(4.0), y), (x, y + 1.0 + some(4.0)), (x + 1.0, y + 1.0)]),
                }
            })
            .collect();
        let (mut once, mut again) = (Path::new(), Path::new());
        let mut cuts = vec![(0, 0)];
        all.iter().for_each(|s| write(&mut once, s, 0));
        for round in 0..5 {
            for i in 0..all.len() {
                // The first time as they are and in their order, and then from the last to the first.
                let k = if round == 0 { i } else { all.len() - 1 - i };
                write(&mut again, &all[k], if round == 0 { 0 } else { (k + round) % 4 });
                if some(300.0) < 1.0 {
                    cuts.push((again.verbs.len(), again.pts.len()));
                }
            }
        }
        cuts.push((again.verbs.len(), again.pts.len()));
        (once, again, cuts)
    }

    #[test]
    fn every_line_is_new_once() {
        // All the threads have the same lines, each from another one on.
        let seen = Seen::new(IRect { x0: 0, y0: 0, x1: 40, y1: 40 }, 16 * TILE_LINES);
        assert_eq!(seen.tiles.len(), 16);
        let new = AtomicUsize::new(0);
        let key = |i: u64| (mix(i, 0x9e37_79b9_7f4a_7c15) | FRESH) & !TURNED | (i & 1) * TURNED;
        // A line is always in the same square, and those that follow it are often there too.
        let tile = |i: u64| (i / 40 % 16) as u32;
        std::thread::scope(|s| {
            for t in 0..6u64 {
                let (seen, new) = (&seen, &new);
                s.spawn(move || {
                    for part in 0..60 {
                        let which = |i: u64| (t * 9000 + part * 1000 + i) % 60_000;
                        let mut keys: Vec<u64> = (0..1000).map(|i| key(which(i))).chain([0, key(7)]).collect();
                        let tiles: Vec<u32> = (0..1000).map(|i| tile(which(i))).chain([tile(which(999)), tile(7)]).collect();
                        seen.sift(&mut keys, &tiles);
                        assert!(keys.iter().all(|k| *k & !(FRESH | TURNED) == 0 && (*k == 0 || *k & FRESH != 0)));
                        new.fetch_add(keys.iter().filter(|k| **k != 0).count(), Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(new.into_inner(), 60_000);
        assert_eq!(seen.tiles.iter().map(|t| t.lock().unwrap().held).sum::<usize>(), 60_000);
        // And alone, with a table of its own.
        let mut keys: Vec<u64> = (0..500).map(|i| key(i % 200)).collect();
        sift_own(&mut vec![0; 1024], &mut keys);
        assert_eq!(keys.iter().filter(|k| **k != 0).count(), 200);
        assert!(keys[..200].iter().enumerate().all(|(i, k)| *k == FRESH | (i as u64 & 1) * TURNED));
    }

    #[test]
    fn a_line_written_again_adds_nothing() {
        let (once, again, cuts) = drawing(4000);
        let lim = IRect { x0: 3, y0: 0, x1: 100, y1: 90 };
        let m = Matrix::new(0.9, 0.1, -0.1, 0.9, 2.0, 1.0);
        let job = || HairJob { m, lim, weight: 0.05, alpha: 1.0, rgb: [0.0; 3], cap: Cap::Butt, clip: Clip::rect(lim), blend: Blend::Normal, smask: None };
        // Gathered: the path whole, and in parts that several threads take as they come.
        let whole = |path: &Path| {
            let ink = HairInk::new(job(), path.verbs.len());
            ink.gather(&path.verbs, &mut path.pts.clone());
            ink.grid.into_inner().unwrap().len
        };
        let want = whole(&once);
        assert!(want.iter().filter(|&&v| v > 0).count() > 5000);
        assert!(want == whole(&again));
        assert!(cuts.len() > 40);
        for threads in [1, 4] {
            let ink = HairInk::new(job(), 16);
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..threads {
                    s.spawn(|| {
                        while let Some(w) = cuts.windows(2).nth(next.fetch_add(1, Ordering::Relaxed)) {
                            ink.gather(&again.verbs[w[0].0..w[1].0], &mut again.pts[w[0].1..w[1].1].to_vec());
                        }
                    });
                }
            });
            assert!(want == ink.grid.into_inner().unwrap().len);
        }
        // Laid at once, as a short path is: the same picture.
        let (once, again, _) = drawing(600);
        let picture = |path: &Path| {
            let mut tape = Tape::new(100, 90);
            job().lay(&mut tape, &path.verbs, &path.pts);
            tape.finish()
        };
        let want = picture(&once);
        assert!(want.iter().filter(|&&v| v < 250).count() > 1000);
        assert!(want == picture(&again));
        // One that goes over itself and nothing else: one line.
        let mut line = Path::new();
        line.move_to(10.0, 10.5);
        line.line_to(60.0, 10.5);
        let mut over = line.clone();
        for _ in 0..40 {
            over.line_to(10.0, 10.5);
            over.line_to(60.0, 10.5);
        }
        over.close();
        assert!(picture(&line) == picture(&over));
    }

    #[test]
    fn ends_of_subpaths() {
        let ends_of = |path: &Path| {
            let mut all = Vec::new();
            ends(&path.verbs, |i| path.pts[i], |at, near| all.push(((at.x, at.y), near.map(|q| (q.x, q.y)))));
            all
        };
        let (a, b, c) = ((1.0, 2.0), (3.0, 2.0), (3.0, 5.0));
        // A line has two, each with the other.
        let mut p = Path::new();
        p.move_to(a.0, a.1);
        p.line_to(b.0, b.1);
        assert_eq!(ends_of(&p), [(a, Some(b)), (b, Some(a))]);
        // Several lines: the first and the last point, each with the one next to it that is not it.
        p.line_to(b.0, b.1);
        p.line_to(c.0, c.1);
        p.line_to(c.0, c.1);
        assert_eq!(ends_of(&p), [(a, Some(b)), (c, Some(b))]);
        // Closed, none; and what follows begins where it began.
        p.close();
        assert_eq!(ends_of(&p), []);
        p.line_to(b.0, b.1);
        assert_eq!(ends_of(&p), [(a, Some(b)), (b, Some(a))]);
        // A point: a line to itself, closed or not, or nothing but closed. Alone it is not there.
        for how in 0..4 {
            let mut p = Path::new();
            p.move_to(a.0, a.1);
            match how {
                0 => p.line_to(a.0, a.1),
                1 => p.close(),
                2 => {
                    p.line_to(a.0, a.1);
                    p.cubic_to(a.0, a.1, a.0, a.1, a.0, a.1);
                    p.close();
                }
                _ => {}
            }
            p.move_to(c.0, c.1);
            assert_eq!(ends_of(&p), if how < 3 { vec![(a, None)] } else { vec![] }, "{how}");
        }
    }

    #[test]
    fn caps_of_thin_strokes() {
        use std::f64::consts::PI;
        const WIDE: f64 = 0.05;
        let lim = IRect { x0: 0, y0: 0, x1: 64, y1: 64 };
        let job = |cap| HairJob { m: Matrix::IDENTITY, lim, weight: WIDE, alpha: 1.0, rgb: [0.0; 3], cap, clip: Clip::rect(lim), blend: Blend::Normal, smask: None };
        // As a long path is laid: the length of line in every pixel.
        let long = |cap, path: &Path| {
            let ink = HairInk::new(job(cap), path.verbs.len());
            ink.gather(&path.verbs, &mut path.pts.clone());
            ink.cap();
            ink.grid.into_inner().unwrap().len
        };
        let sum = |grid: &[u64]| grid.iter().sum::<u64>() as f64 / STEPS;
        let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
        let twice = |path: &Path| {
            let mut all = path.clone();
            all.verbs.extend_from_slice(&path.verbs);
            all.pts.extend_from_slice(&path.pts);
            all
        };

        // Points, written in their three ways: a disc each when caps are round, and nothing when
        // they are not; and the same however many times each is written.
        let mut dots = Path::new();
        for k in 0..300 {
            let (x, y) = (5.3 + (k % 20) as f64 * 0.37, 6.1 + (k / 20) as f64 * 0.41);
            dots.move_to(x, y);
            match k % 3 {
                0 => dots.line_to(x, y),
                1 => dots.close(),
                _ => {
                    dots.line_to(x, y);
                    dots.line_to(x, y);
                    dots.close();
                }
            }
        }
        assert!(near(sum(&long(Cap::Round, &dots)), 300.0 * PI / 4.0 * WIDE));
        assert!(sum(&long(Cap::Square, &dots)) == 0.0 && sum(&long(Cap::Butt, &dots)) == 0.0);
        assert!(long(Cap::Round, &dots) == long(Cap::Round, &twice(&dots)));

        // Lines apart: two caps each, half a disc or half a square; written twice, the same.
        let mut lines = Path::new();
        for k in 0..200 {
            let (x, y) = (4.2 + (k % 20) as f64 * 0.83, 30.3 + (k / 20) as f64 * 0.57);
            lines.move_to(x, y);
            lines.line_to(x + 0.21, y + 0.1);
        }
        let bare = sum(&long(Cap::Butt, &lines));
        assert!(bare > 40.0);
        assert!(near(sum(&long(Cap::Round, &lines)), bare + 400.0 * PI / 8.0 * WIDE));
        assert!(near(sum(&long(Cap::Square, &lines)), bare + 400.0 * 0.5 * WIDE));
        assert!(long(Cap::Round, &lines) == long(Cap::Round, &twice(&lines)));

        // Lines end to end, a subpath each: caps at the two ends of them all and nowhere else.
        // Closed, none.
        let mut chain = Path::new();
        let mut ring = Path::new();
        let at = |k: usize| (5.0 + k as f64 * 0.3, 50.0 + (k % 2) as f64 * 0.2);
        ring.move_to(at(0).0, at(0).1);
        for k in 0..100 {
            chain.move_to(at(k).0, at(k).1);
            chain.line_to(at(k + 1).0, at(k + 1).1);
            ring.line_to(at(k + 1).0, at(k + 1).1);
        }
        ring.close();
        let bare = sum(&long(Cap::Butt, &chain));
        assert!(near(sum(&long(Cap::Round, &chain)), bare + 2.0 * PI / 8.0 * WIDE));
        assert!(long(Cap::Butt, &ring) == long(Cap::Round, &ring));

        // In parts that several threads take as they come: the same.
        let mut all = twice(&dots);
        for more in [&lines, &chain, &lines, &dots] {
            all.verbs.extend_from_slice(&more.verbs);
            all.pts.extend_from_slice(&more.pts);
        }
        let mut cuts = vec![(0, 0)];
        let mut pts = 0;
        for (i, v) in all.verbs.iter().enumerate() {
            if *v == Verb::Move && i > 0 && i % 7 == 0 {
                cuts.push((i, pts));
            }
            pts += match v {
                Verb::Move | Verb::Line => 1,
                Verb::Quad => 2,
                Verb::Cubic => 3,
                Verb::Close => 0,
            };
        }
        cuts.push((all.verbs.len(), all.pts.len()));
        assert!(cuts.len() > 20);
        for cap in [Cap::Round, Cap::Square] {
            let want = long(cap, &all);
            let ink = HairInk::new(job(cap), 16);
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| {
                        while let Some(w) = cuts.windows(2).nth(next.fetch_add(1, Ordering::Relaxed)) {
                            ink.gather(&all.verbs[w[0].0..w[1].0], &mut all.pts[w[0].1..w[1].1].to_vec());
                        }
                    });
                }
            });
            ink.cap();
            assert!(want == ink.grid.into_inner().unwrap().len);
        }

        // Laid at once, as a short path is, and gathered, as a long one: the same picture.
        for cap in [Cap::Butt, Cap::Round, Cap::Square] {
            for path in [&dots, &twice(&dots), &lines, &chain, &ring, &all] {
                let mut short = Tape::new(64, 64);
                job(cap).lay(&mut short, &path.verbs, &path.pts);
                let mut gathered = Tape::new(64, 64);
                let ink = HairInk::new(job(cap), path.verbs.len());
                ink.gather(&path.verbs, &mut path.pts.clone());
                ink.lay(&mut gathered);
                assert!(short.finish() == gathered.finish());
            }
        }
        // And there is something in it.
        let mut tape = Tape::new(64, 64);
        job(Cap::Round).lay(&mut tape, &dots.verbs, &dots.pts);
        assert!(tape.finish().iter().filter(|&&v| v < 255).count() > 100);
    }

    #[test]
    fn a_thin_stroke_is_one_coat_whatever_it_is_painted_with() {
        // In a box too wide to keep a length at hand for every pixel of it.
        let (w, h) = (700, 600);
        assert!((w * h) as usize > PATCH_AREA);
        let lim = IRect { x0: 0, y0: 0, x1: w, y1: h };
        let mut n = 9u64;
        let mut some = |max: f64| {
            n = n.wrapping_mul(0x5851f42d4c957f2d).wrapping_add(0x14057b7ef767814f);
            (n >> 40) as f64 / (1u64 << 24) as f64 * max
        };
        // Lines through the middle of one pixel, to every side of it.
        let mut fan = Path::new();
        for k in 0..60 {
            let t = k as f64 / 60.0 * std::f64::consts::PI;
            let (dx, dy) = (t.cos() * 280.0, t.sin() * 280.0);
            fan.move_to(350.5 - dx, 300.5 - dy);
            fan.line_to(350.5 + dx, 300.5 + dy);
        }
        // One line that crosses itself where it pleases, and so many of them that few pixels are
        // left without any.
        let mut scribble = Path::new();
        scribble.move_to(some(700.0), some(600.0));
        for _ in 0..300 {
            scribble.line_to(some(700.0), some(600.0));
        }
        let mut thick = scribble.clone();
        for _ in 0..4000 {
            thick.line_to(some(700.0), some(600.0));
        }
        let job = |blend, alpha, cap| HairJob { m: Matrix::IDENTITY, lim, weight: 0.08, alpha, rgb: [0.5; 3], cap, clip: Clip::rect(lim), blend, smask: None };
        let short = |job: HairJob, path: &Path| {
            let mut tape = Tape::new(w, h);
            job.lay(&mut tape, &path.verbs, &path.pts);
            tape.finish()
        };
        // Laid at once, as a short path is, and gathered, as a long one: the same picture, which is
        // that of the lengths added up pixel by pixel.
        for (blend, alpha) in [(Blend::Normal, 1.0), (Blend::Multiply, 1.0), (Blend::Normal, 0.5), (Blend::Multiply, 0.5)] {
            for (path, cap) in [(&fan, Cap::Butt), (&fan, Cap::Round), (&scribble, Cap::Square), (&thick, Cap::Butt)] {
                let mut gathered = Tape::new(w, h);
                let ink = HairInk::new(job(blend, alpha, cap), path.verbs.len());
                ink.gather(&path.verbs, &mut path.pts.clone());
                ink.lay(&mut gathered);
                let picture = short(job(blend, alpha, cap), path);
                assert!(picture.iter().filter(|&&v| v < 255).count() > 10_000);
                assert!(picture == gathered.finish());
            }
        }
        // Where sixty lines cross there is all the ink a pixel holds, once: half grey over white is
        // half grey, multiplied or not, and half of that when it is half as opaque.
        let middle = (300 * w as usize + 350) * 3;
        for (blend, alpha, grey) in [(Blend::Normal, 1.0, 128), (Blend::Multiply, 1.0, 128), (Blend::Normal, 0.5, 191), (Blend::Multiply, 0.5, 191)] {
            let picture = short(job(blend, alpha, Cap::Butt), &fan);
            assert!((picture[middle] as i32 - grey).abs() <= 1, "{blend:?} {alpha}: {}", picture[middle]);
        }
        // Nothing is left of one path for the next.
        let far = FAR.take();
        assert!(far.taken.is_empty() && far.all.is_empty() && far.slots.iter().all(|s| *s == [0; 2]));
    }

    #[test]
    fn lengths_far_apart_add_up() {
        let mut n = 5u64;
        let mut some = |max: u64| {
            n = n.wrapping_mul(0x5851f42d4c957f2d).wrapping_add(0x14057b7ef767814f);
            (n >> 33) % max
        };
        let mut far = Far::default();
        // Few pixels of a wide box, with more room for them made as they come; and so many of a
        // small one that a length is kept for each: twice each, the second with what the first left.
        for (wide, high, pixels, adds, all) in [(3000, 2500, 900, 20_000, false), (3000, 2500, 40_000, 90_000, false), (300, 250, 9000, 60_000, true), (3000, 2500, 900, 20_000, false)] {
            let mut want = std::collections::BTreeMap::new();
            let spots: Vec<(i32, i32)> = (0..pixels).map(|_| (some(wide) as i32, some(high) as i32)).collect();
            far.begin(-7, 40, wide as i32, high as i32);
            for _ in 0..adds {
                let (x, y) = spots[some(pixels) as usize];
                let len = some(1 << 20) as f64 / (1u64 << 21) as f64;
                far.add(x - 7, y + 40, len);
                // Outside the box: nothing.
                far.add(-8, y + 40, len);
                far.add(x - 7, 40 + high as i32, len);
                if steps(len) != 0 {
                    *want.entry((y + 40, x - 7)).or_insert(0u64) += steps(len);
                }
            }
            assert_eq!(!far.all.is_empty(), all);
            let mut got = Vec::new();
            far.each(|x, y, len| got.push(((y, x), len)));
            // Once each.
            got.sort();
            assert!(got.len() > pixels as usize / 2);
            assert!(got == want.into_iter().collect::<Vec<_>>());
            assert!(far.taken.is_empty() && far.all.is_empty() && far.slots.iter().all(|s| *s == [0; 2]));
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
