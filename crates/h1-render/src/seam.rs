//! Shapes that share a border.
//!
//! Coverage says how much of a pixel a shape takes, not which part. Laid one after the other, two
//! shapes that take the two sides of a pixel are taken to be spread evenly over it, and let
//! through what is under them: a grid of touching rectangles shows a pale line along every border.
//! Two edges in the same pixel are one border, seen from both sides, when what they cover adds up
//! to the whole pixel and one shape lies where the other does not. Then each is laid on its own
//! part of the pixel, and the result is exact: so much of one, so much of the other, and nothing
//! of what was there before if both are opaque.
//!
//! For that the last edge laid on each pixel of a band is remembered.

use h1_core::geom::IRect;

/// A whole pixel, in the units coverage is remembered in.
const WHOLE: u32 = 0xffff;
/// Coverage may be this far from adding up to one: borders that come from rounded numbers.
const SLACK: u32 = WHOLE / 64;
/// Coats that differ by less than this, in colour or opacity, leave no edge worth the name between
/// them.
const ALIKE: f32 = 0.1;

/// Where the inside of a shape lies from one of its edges. Two that face each other differ in the
/// two lowest bits, and in no other.
const RIGHT: u16 = 1;
const LEFT: u16 = 2;
const BELOW: u16 = 5;
const ABOVE: u16 = 6;
/// The bits of a stamp that hold one of these.
const SIDE: u16 = 7;
/// What two edges that face each other differ in.
const FACING: u16 = 3;

/// The last edge laid on a pixel, in as little as it takes: there is one for each.
#[derive(Clone, Copy, Default)]
struct Mark {
    /// Says whether the rest is of the band being painted, and where the inside lies.
    stamp: u16,
    /// Which of the paints of the band it was laid with.
    pen: u16,
    cov: u16,
    /// What the pixel held after it (see [`sum`]): if it is something else, there is more on it.
    sum: u16,
}

/// The last edge on every pixel of a band.
#[derive(Default)]
pub(crate) struct Seams {
    rect: IRect,
    w: usize,
    stamp: u16,
    marks: Vec<Mark>,
    /// Colour and opacity of the paints that have left a mark.
    pens: Vec<[f32; 4]>,
}

/// An edge being laid: a stretch of a row that a shape covers in part.
pub(crate) struct Edge<'a> {
    pub y: i32,
    pub x0: i32,
    /// The coverage of the whole stretch.
    pub cov: &'a [f32],
    /// The coverage of the pixel before the first, if it is known.
    pub before: Option<f32>,
    pub coat: Coat,
}

/// What a shape lays on a row.
#[derive(Clone, Copy)]
pub(crate) struct Coat {
    pub rgb: [f32; 3],
    pub alpha: f32,
    /// Its place among the paints of the band.
    pen: u16,
    /// Where the inside lies along an edge that is level.
    level: u16,
}

impl Coat {
    /// The coat on row `y` of a shape that can touch the pixels of `bounds`.
    pub fn on(mut self, y: i32, bounds: IRect) -> Coat {
        // Along a level edge coverage does not change from one pixel to the next: there it is the
        // top or the bottom of the shape, unless it is a part of it that says nothing.
        self.level = match (y == bounds.y0, y == bounds.y1 - 1) {
            (true, false) => BELOW,
            (false, true) => ABOVE,
            _ => 0,
        };
        self
    }
}

/// Something that tells a pixel from what it was before more paint fell on it.
#[inline(always)]
fn sum(p: &[f32]) -> u16 {
    let v = (p[0] + 3.0 * p[1] + 5.0 * p[2] + 7.0 * p[3]).to_bits();
    (v ^ v >> 16) as u16
}

impl Seams {
    /// Starts on the band `rect`, with no edges.
    pub fn begin(&mut self, rect: IRect) {
        self.rect = rect;
        self.w = rect.width().max(0) as usize;
        self.renew();
    }

    /// Forgets all edges: what is painted from here on goes somewhere else.
    pub fn renew(&mut self) {
        self.pens.clear();
        self.stamp = self.stamp.wrapping_add(SIDE + 1);
        if self.stamp == 0 {
            self.marks.fill(Mark::default());
            self.stamp = SIDE + 1;
        }
    }

    /// Gets ready for a shape of this colour and opacity.
    pub fn coat(&mut self, rgb: [f32; 3], alpha: f32) -> Coat {
        let n = self.w * self.rect.height().max(0) as usize;
        if self.marks.len() < n {
            self.marks.resize(n, Mark::default());
        }
        if self.pens.len() > u16::MAX as usize {
            self.renew();
        }
        let new = [rgb[0], rgb[1], rgb[2], alpha];
        if self.pens.last() != Some(&new) {
            self.pens.push(new);
        }
        Coat { rgb, alpha, pen: (self.pens.len() - 1) as u16, level: 0 }
    }

    /// Lays the pixels `from..to` of an edge on `px`, premultiplied RGBA: over what they hold or, if
    /// `BEHIND`, behind it. `watch` is told of each: its coverage and, if it closed a border, whether
    /// the coats on both sides are alike.
    pub fn lay<const BEHIND: bool>(&mut self, e: &Edge<'_>, from: usize, to: usize, px: &mut [f32], mut watch: impl FnMut(usize, f32, Option<bool>)) {
        let row = (e.y - self.rect.y0) as usize * self.w + (e.x0 - self.rect.x0) as usize;
        let Coat { rgb, alpha, pen, level } = e.coat;
        let src = [rgb[0], rgb[1], rgb[2], 1.0];
        let stamp = self.stamp;
        let cov = &e.cov[from..to];
        let marks = &mut self.marks[row + from..row + to];
        let mut before = if from > 0 { e.cov[from - 1] } else { e.before.unwrap_or(cov[0]) };
        for (i, ((m, p), &c)) in marks.iter_mut().zip(px.chunks_exact_mut(4)).zip(cov).enumerate() {
            let after = if from + i + 1 < e.cov.len() { e.cov[from + i + 1] } else { c };
            let grows = after - before;
            before = c;
            let side = if grows.abs() < 1.0e-4 {
                level
            } else if grows > 0.0 {
                RIGHT
            } else {
                LEFT
            };
            let part = (c * WHOLE as f32) as u16;
            if (m.stamp ^ stamp ^ side == FACING) && (m.cov as u32 + part as u32).abs_diff(WHOLE) < SLACK && m.sum == sum(p) {
                let old = self.pens[m.pen as usize];
                let alike = close::<BEHIND>(p, old, m.cov as f32 / WHOLE as f32, [rgb[0], rgb[1], rgb[2], alpha]);
                m.stamp = 0;
                watch(i, c, Some(alike));
                continue;
            }
            let a = c * alpha;
            let k = if BEHIND { 1.0 } else { 1.0 - a };
            let a = if BEHIND { (1.0 - p[3]) * a } else { a };
            for j in 0..4 {
                p[j] = p[j] * k + src[j] * a;
            }
            if c < 1.0 {
                *m = Mark { stamp: stamp | side, pen, cov: part, sum: sum(p) };
            }
            watch(i, c, None);
        }
    }
}

/// Lays on a pixel the coat `new` that closes a border with `old`, which covered `cov` of it: each
/// has its own part of the pixel. Tells whether the two are alike.
#[cold]
fn close<const BEHIND: bool>(p: &mut [f32], old: [f32; 4], cov: f32, new: [f32; 4]) -> bool {
    let (a, b) = (cov * old[3], (1.0 - cov) * new[3]);
    // How much the new coat hides of what the old one lets through.
    let k = (b / (1.0 - a)).min(1.0);
    let src = [new[0], new[1], new[2], 1.0];
    if BEHIND {
        let k = (1.0 - p[3]) * k;
        for j in 0..4 {
            p[j] += src[j] * k;
        }
    } else {
        let first = [old[0] * a, old[1] * a, old[2] * a, a];
        for j in 0..4 {
            p[j] += src[j] * b - (p[j] - first[j]) * k;
        }
    }
    (old[3] - new[3]).abs() < ALIKE && (0..3).all(|j| (old[j] * old[3] - new[j] * new[3]).abs() < ALIKE)
}
