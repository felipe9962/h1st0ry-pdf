//! Opaque marks no larger than a pixel, of one colour, laid one next to another.
//!
//! A plotter fills an area with a million round dots that overlap. Where they cover part of a pixel,
//! what shows is the part all of them cover together, not what is left after laying the opacity of
//! each one over that of the others as if where they fall were a matter of chance: a hundred dots
//! on the same half of a pixel cover half of it. So marks of one colour that follow each other are
//! gathered here, on a grid of samples in every pixel they touch, and go on the tape as one dab
//! per pixel once something else is painted.
//!
//! A mark alone in its pixel leaves the exact area it has, not that of the samples it holds.
//!
//! The marks gathered on several tapes make the same sum in whatever way they were shared out:
//! nothing here depends on their order, and the sums are of whole numbers.

use h1_core::cov::Cov;
use h1_core::geom::{IRect, Point};
use h1_core::raster::Raster;

use crate::clip::Clip;
use crate::tape::Dab;

thread_local! {
    /// For the coverage of a clip where marks are laid.
    static RASTER: std::cell::RefCell<Raster> = std::cell::RefCell::new(Raster::new());
}

/// Samples of a pixel, down and across.
const SIDE: usize = 16;
/// Rows of pixels whose index is kept together.
const STRIP: usize = 16;
/// The unit of the areas added up.
const UNIT: f32 = (1 << 20) as f32;

/// Where the samples of each row stand in their cells. Each row has its own place, so that the
/// upright side of a mark is not measured in sixteenths.
const PLACES: [f32; SIDE] = {
    let mut p = [0.0; SIDE];
    let mut i = 0;
    while i < SIDE {
        p[i] = ((i as u8).reverse_bits() >> 4) as f32 / SIDE as f32 + 0.5 / SIDE as f32;
        i += 1;
    }
    p
};

/// A mark in device space, its box no larger than a pixel.
#[derive(Clone, Copy)]
pub enum Speck {
    /// Two discs of radius `r` and what lies between them, `a` and `b` being closer than half of it.
    Dot { a: Point, b: Point, r: f64 },
    /// A rectangle: its corners.
    Box { lo: Point, hi: Point },
}

/// What the marks leave in a pixel.
struct Grain {
    /// The samples covered, a row in each.
    rows: [u16; SIDE],
    /// The area of the marks, in samples and as many times `UNIT`.
    area: u64,
    /// How many samples they cover, each mark on its own.
    hits: u64,
    x: i32,
    y: i32,
}

/// Marks of one colour under one clip, gathered.
#[derive(Default)]
pub struct Specks {
    rgb: [f32; 3],
    clip: Option<Clip>,
    /// The coverage of the clip, if it is more than a rectangle, over the pixels where marks have
    /// been laid under it.
    cover: Option<(IRect, Cov)>,
    grains: Vec<Grain>,
    /// For the pixels of every `STRIP` rows where there are any, their grain, counted from one.
    slots: Vec<Vec<u32>>,
    w: i32,
    h: i32,
}

/// The whole number not below `v`, that is above minus one.
#[inline(always)]
fn ceil(v: f32) -> i32 {
    let i = v as i32;
    i + ((i as f32) < v) as i32
}

impl Specks {
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.grains.is_empty()
    }

    /// Whether marks of this colour under this clip can join those gathered.
    #[inline]
    pub fn takes(&self, rgb: [f32; 3], clip: &Clip) -> bool {
        self.rgb == rgb && self.clip.as_ref().is_some_and(|c| c.same(clip))
    }

    /// Begins a gathering on a page of `w × h` pixels. Only while empty.
    pub fn begin(&mut self, rgb: [f32; 3], clip: &Clip, w: i32, h: i32) {
        debug_assert!(self.is_empty());
        self.rgb = rgb;
        if !self.clip.as_ref().is_some_and(|c| c.same(clip)) {
            self.clip = Some(clip.clone());
            self.cover = None;
        }
        (self.w, self.h) = (w, h);
        self.slots.resize_with((h as usize).div_ceil(STRIP), Vec::new);
    }

    /// The grain of a pixel; `None` off the page and out of the clip.
    #[inline]
    fn grain(&mut self, x: i32, y: i32) -> Option<&mut Grain> {
        let r = &self.clip.as_ref()?.rect;
        if x < r.x0.max(0) || x >= r.x1.min(self.w) || y < r.y0.max(0) || y >= r.y1.min(self.h) {
            return None;
        }
        let slots = &mut self.slots[y as usize / STRIP];
        if slots.is_empty() {
            slots.resize(self.w as usize * STRIP, 0);
        }
        let slot = &mut slots[y as usize % STRIP * self.w as usize + x as usize];
        if *slot == 0 {
            self.grains.push(Grain { rows: [0; SIDE], area: 0, hits: 0, x, y });
            *slot = self.grains.len() as u32;
        }
        Some(&mut self.grains[*slot as usize - 1])
    }

    /// Adds a mark.
    pub fn add(&mut self, s: &Speck) {
        const N: f64 = SIDE as f64;
        // Its box and its area.
        let (x0, y0, x1, y1, area) = match *s {
            Speck::Dot { a, b, r } => {
                let long = ((b.x - a.x) * (b.x - a.x) + (b.y - a.y) * (b.y - a.y)).sqrt();
                (a.x.min(b.x) - r, a.y.min(b.y) - r, a.x.max(b.x) + r, a.y.max(b.y) + r, (std::f64::consts::PI * r + 2.0 * long) * r)
            }
            Speck::Box { lo, hi } => (lo.x, lo.y, hi.x, hi.y, (hi.x - lo.x) * (hi.y - lo.y)),
        };
        if !(area > 0.0 && x1 - x0 <= 1.001 && y1 - y0 <= 1.001 && x0.abs() < 1e6 && y0.abs() < 1e6) {
            return;
        }
        // In samples, from the corner of the first pixel it touches: it ends within the one after.
        let below = |v: f64| v as i32 - (v < (v as i32) as f64) as i32;
        let (px, py) = (below(x0), below(y0));
        let to = |p: Point| (((p.x - px as f64) * N) as f32, ((p.y - py as f64) * N) as f32);
        let row = |y: f64| (ceil(((y - py as f64) * N) as f32 - 0.5).max(0) as usize).min(2 * SIDE);
        let (mut first, mut end) = (row(y0), row(y1));
        // The samples it covers in each row, and how many in each of the four pixels.
        let mut rows = [0u32; 2 * SIDE];
        let mut held = [[0u32; 2]; 2];
        let mut put = |j: usize, from: f32, until: f32| {
            const S: i32 = SIDE as i32;
            let at = PLACES[j % SIDE];
            let i = ceil(from - at).max(0);
            let k = ceil(until - at).min(2 * S).max(i);
            rows[j] = ((1u64 << k) - (1u64 << i)) as u32;
            let left = k.min(S) - i.min(S);
            held[j / SIDE][0] += left as u32;
            held[j / SIDE][1] += (k - i - left) as u32;
        };
        match *s {
            Speck::Dot { a, b, r } => {
                let (one, two) = (to(a), to(b));
                let r2 = ((r * N) * (r * N)) as f32;
                let half = |c: (f32, f32), j: usize| {
                    let y = j as f32 + 0.5 - c.1;
                    r2 - y * y
                };
                for j in first..end {
                    let h = half(one, j);
                    let w = h.max(0.0).sqrt();
                    let (mut from, mut until) = (one.0 - w, one.0 + w);
                    if one != two {
                        let k = half(two, j);
                        let w = k.max(0.0).sqrt();
                        if h <= 0.0 {
                            (from, until) = (two.0 - w, two.0 + w);
                        } else if k > 0.0 {
                            (from, until) = (from.min(two.0 - w), until.max(two.0 + w));
                        }
                    }
                    put(j, from, until);
                }
            }
            Speck::Box { lo, hi } => {
                let (from, until) = (to(lo).0, to(hi).0);
                for j in first..end {
                    put(j, from, until);
                }
            }
        }
        let mut hits = held[0][0] + held[0][1] + held[1][0] + held[1][1];
        if hits == 0 {
            // It falls between the samples: the one next to its centre stands for it.
            let c = to(Point::new((x0 + x1) * 0.5, (y0 + y1) * 0.5));
            let j = (c.1 as usize).min(2 * SIDE - 1);
            let i = ((c.0 - PLACES[j % SIDE] + 0.5) as usize).min(2 * SIDE - 1);
            rows[j] = 1 << i;
            held[j / SIDE][i / SIDE] = 1;
            (hits, first, end) = (1, j, j + 1);
        }
        let each = (area as f32 * (SIDE * SIDE) as f32 / hits as f32 * UNIT) as u64;
        for (down, held) in held.iter().enumerate() {
            let part = first.max(down * SIDE)..end.min((down + 1) * SIDE);
            for (across, &n) in held.iter().enumerate() {
                if n == 0 {
                    continue;
                }
                let Some(g) = self.grain(px + across as i32, py + down as i32) else { continue };
                g.hits += n as u64;
                g.area += n as u64 * each;
                for (to, r) in g.rows[part.start % SIDE..].iter_mut().zip(&rows[part.clone()]) {
                    *to |= (r >> (across * SIDE)) as u16;
                }
            }
        }
    }

    /// Adds what `other` gathered, which is of the same colour and under the same clip.
    pub fn join(&mut self, other: &Specks) {
        for o in &other.grains {
            let Some(g) = self.grain(o.x, o.y) else { continue };
            for (a, b) in g.rows.iter_mut().zip(o.rows) {
                *a |= b;
            }
            g.area += o.area;
            g.hits += o.hits;
        }
    }

    /// The colour and the clip of the marks.
    pub fn kind(&self) -> Option<([f32; 3], &Clip)> {
        self.clip.as_ref().map(|c| (self.rgb, c))
    }

    /// Gives up the index of the pixels: what is gathered can be joined to others, not added to.
    pub fn close(&mut self) {
        self.slots = Vec::new();
    }

    /// Works out the coverage of the clip over the pixels with marks, if it is more than a rectangle.
    fn clipped(&mut self) {
        let Some(clip) = self.clip.as_ref().filter(|c| !c.is_rect()) else { return self.cover = None };
        let mut b = IRect { x0: i32::MAX, y0: i32::MAX, x1: i32::MIN, y1: i32::MIN };
        for g in &self.grains {
            b = IRect { x0: b.x0.min(g.x), y0: b.y0.min(g.y), x1: b.x1.max(g.x + 1), y1: b.y1.max(g.y + 1) };
        }
        if self.grains.is_empty() || self.cover.as_ref().is_some_and(|(r, _)| r.x0 <= b.x0 && r.y0 <= b.y0 && r.x1 >= b.x1 && r.y1 >= b.y1) {
            return;
        }
        // The second time under a clip, all of it: no more than twice for each, however the marks come.
        let lim = if self.cover.is_some() { clip.rect.intersect(&IRect { x0: 0, y0: 0, x1: self.w, y1: self.h }) } else { b };
        let whole = IRect { x0: 0, y0: 0, x1: self.w, y1: self.h };
        self.cover = RASTER.with(|r| clip.own_cov(lim, whole, &mut r.borrow_mut())).map(|c| (lim, c));
    }

    /// Hands over what was gathered, as a dab for each pixel, and is empty again.
    pub fn lay(&mut self, mut to: impl FnMut(Dab)) {
        self.clipped();
        let cov = self.cover.as_ref().map(|(_, c)| c);
        for g in &self.grains {
            // The index may be gone (see `close`).
            if let Some(slots) = self.slots.get_mut(g.y as usize / STRIP) {
                slots[g.y as usize % STRIP * self.w as usize + g.x as usize] = 0;
            }
            let a = g.cover() * cov.map_or(1.0, |c| c.at(g.x, g.y));
            if a > 0.0 {
                to(Dab::new(g.x, g.y, a, self.rgb));
            }
        }
        self.grains.clear();
    }
}

impl Grain {
    /// The part of the pixel the marks cover.
    fn cover(&self) -> f32 {
        let on = self.rows.iter().map(|r| r.count_ones()).sum::<u32>() as f32;
        // Each mark stands for this much of every sample it holds, about one, and this many marks
        // hold each of the samples covered: chance decides what they leave of it.
        let part = self.area as f32 / UNIT / self.hits as f32;
        let deep = self.hits as f32 / on;
        let miss = 1.0 - part;
        let left = if deep == 1.0 { miss } else { miss.abs().powf(deep).copysign(miss) };
        (on / (SIDE * SIDE) as f32 * (1.0 - left)).min(1.0)
    }
}
