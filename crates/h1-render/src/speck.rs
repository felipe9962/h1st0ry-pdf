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
//! A mark laid again where one like it was laid adds nothing: it covers what was covered. So what
//! each mark adds is written down next to a number made of where it is, and what the ones that
//! came before added is taken away again. They are looked for a square of pixels at a time, when
//! the marks are laid and before that every time there are many more: one after another is much
//! quicker than each as it comes, and marks that come again and again take no room.
//!
//! The marks gathered on several tapes make the same sum in whatever way they were shared out:
//! nothing here depends on their order, and the sums are of whole numbers.

use h1_core::cov::Cov;
use h1_core::geom::{IRect, Point};
use h1_core::raster::Raster;

use crate::clip::Clip;
use crate::interp::lod::{mix, salt};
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
/// The side of the squares of pixels whose marks are written down together.
const TILE: usize = 16;
/// The marks the first list of a square has room for, and the most any that follows has.
const FIRST: usize = 16;
const BLOCK: usize = 1 << 12;
/// The marks written down before the ones that came more than once are looked for.
const SIFT: usize = 1 << 22;
/// The bits of the area each sample of a mark stands for.
const EACH: u32 = 28;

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

/// What a mark added, as it is written down.
#[derive(Clone, Copy)]
struct Mark {
    /// The number that tells it from any other, never nought. Its lowest bits are where it begins
    /// in its square of pixels, across and down, counted from the pixels before the square: a
    /// mark may begin just off the page.
    key: u64,
    /// The area each of its samples stands for, in the lowest [`EACH`] bits, and above them how
    /// many it has in the pixel where it begins and the one to its right, and in the two below
    /// them: nine bits each.
    what: u64,
}

impl Mark {
    /// What is written down of the area of each sample and of how many there are in each pixel.
    #[inline(always)]
    fn what(each: u32, held: [[u32; 2]; 2]) -> u64 {
        let n = held[0][0] as u64 | (held[0][1] as u64) << 9 | (held[1][0] as u64) << 18 | (held[1][1] as u64) << 27;
        each as u64 | n << EACH
    }

    #[inline(always)]
    fn new(key: u64, across: usize, down: usize, what: u64) -> Mark {
        Mark { key: key & !0x7ff | 0x400 | (down as u64) << 5 | across as u64, what }
    }

    #[inline]
    fn at(&self) -> (i32, i32) {
        ((self.key & 31) as i32, (self.key >> 5 & 31) as i32)
    }

    #[inline]
    fn each(&self) -> u64 {
        self.what & ((1 << EACH) - 1)
    }

    /// How many samples it has in the `i`-th of its four pixels.
    #[inline]
    fn held(&self, i: usize) -> u64 {
        self.what >> (EACH as usize + 9 * i) & 511
    }
}

/// The marks that begin in a square of pixels, in the order they came.
#[derive(Default)]
struct Notes {
    /// In lists that are not made longer: the ones that are full, or were when others came after.
    full: Vec<Vec<Mark>>,
    /// The one being filled.
    open: Vec<Mark>,
    held: usize,
}

impl Notes {
    /// Writes a mark down.
    #[inline(always)]
    fn push(&mut self, m: Mark) {
        if self.open.len() == self.open.capacity() {
            self.more();
        }
        self.open.push(m);
        self.held += 1;
    }

    #[cold]
    #[inline(never)]
    fn more(&mut self) {
        let room = (self.open.capacity() * 2).clamp(FIRST, BLOCK);
        let was = std::mem::replace(&mut self.open, Vec::with_capacity(room));
        if !was.is_empty() {
            self.full.push(was);
        }
    }

    /// All of them, as they came.
    fn all(&self) -> impl Iterator<Item = &Mark> {
        self.full.iter().flatten().chain(&self.open)
    }

    /// Takes in those of another, after its own.
    fn take(&mut self, mut other: Notes) {
        if self.held == 0 {
            return *self = other;
        }
        self.held += other.held;
        if self.full.is_empty() && other.full.is_empty() && self.open.capacity() - self.open.len() >= other.open.len() {
            return self.open.extend_from_slice(&other.open);
        }
        let was = std::mem::replace(&mut self.open, other.open);
        if !was.is_empty() {
            self.full.push(was);
        }
        self.full.append(&mut other.full);
    }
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
    /// What each mark added, by the square of pixels it begins in: those of every `STRIP` rows
    /// together. The ones that came more than once are among them until they are looked for.
    seen: Vec<Vec<Notes>>,
    /// The squares that have any, as they are found in `seen`.
    some: Vec<(u32, u32)>,
    /// How many marks are written down, and how many there are before the ones that came more
    /// than once are looked for.
    noted: usize,
    most: usize,
    /// For telling which marks of a square had come before: their numbers, nought where there is
    /// none, and which those marks were, counted as they came.
    table: Vec<u64>,
    again: Vec<usize>,
    /// What the numbers of the marks are made with.
    salt: [u64; 2],
    w: i32,
    h: i32,
}

/// A number for a mark: two marks have the same only if they are the same shape in the same place,
/// for all anybody can tell without knowing what the numbers are made with.
#[inline(always)]
fn key_of(s: &Speck, [one, two]: [u64; 2]) -> u64 {
    let bits = |v: f64| (v + 0.0).to_bits();
    // What is added keeps the two apart when one of the factors comes to nought.
    let pair = |a: u64, b: u64, kind: u64| {
        mix(a ^ one ^ kind, b ^ two).wrapping_add(a.rotate_left(29)).wrapping_add(b.wrapping_mul(0xff51_afd7_ed55_8ccd))
    };
    match *s {
        Speck::Dot { a, b, r } => {
            let at = pair(bits(a.x), bits(a.y), 1);
            let at = if a == b { at } else { pair(at, pair(bits(b.x), bits(b.y), 2), 3) };
            pair(at, bits(r), 4)
        }
        Speck::Box { lo, hi } => pair(pair(bits(lo.x), bits(lo.y), 5), pair(bits(hi.x), bits(hi.y), 6), 7),
    }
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
        // Nothing is left of what was gathered before.
        self.forget();
        self.rgb = rgb;
        (self.salt, self.most) = (salt(), SIFT);
        if !self.clip.as_ref().is_some_and(|c| c.same(clip)) {
            self.clip = Some(clip.clone());
            self.cover = None;
        }
        (self.w, self.h) = (w, h);
        self.slots.resize_with((h as usize).div_ceil(STRIP), Vec::new);
        self.seen.resize_with((h as usize).div_ceil(STRIP), Vec::new);
    }

    /// The marks of the square `(row, col)`, which is noted if it had none: `more` are coming.
    #[inline(always)]
    fn notes(&mut self, row: usize, col: usize, more: usize) -> Option<&mut Notes> {
        let strip = self.seen.get_mut(row)?;
        if strip.is_empty() {
            strip.resize_with((self.w.max(1) as usize).div_ceil(TILE), Notes::default);
        }
        let notes = strip.get_mut(col)?;
        if notes.held == 0 {
            self.some.push((row as u32, col as u32));
        }
        self.noted += more;
        Some(notes)
    }

    /// Looks for the marks that came more than once, in every square.
    #[cold]
    #[inline(never)]
    fn sweep(&mut self) {
        let all = self.noted;
        for i in 0..self.some.len() {
            let (row, col) = self.some[i];
            self.sift(row as usize, col as usize, false);
        }
        // The next time, when there are twice as many; four times, if nearly all were new.
        let gone = all - self.noted;
        self.most = self.noted.saturating_mul(if gone * 8 < all { 4 } else { 2 }).max(SIFT);
    }

    /// Takes away what the mark `m` of the square `(row, col)` added.
    #[cold]
    #[inline(never)]
    fn undo(&mut self, row: usize, col: usize, m: Mark) {
        let (across, down) = m.at();
        let (x, y) = ((col * TILE) as i32 + across - 1, (row * STRIP) as i32 + down - 1);
        for i in 0..4 {
            let n = m.held(i);
            if n == 0 {
                continue;
            }
            let Some(g) = self.grain(x + (i & 1) as i32, y + (i >> 1) as i32) else { continue };
            g.hits = g.hits.saturating_sub(n);
            g.area = g.area.saturating_sub(n * m.each());
        }
    }

    /// Looks among the marks of the square `(row, col)` for the ones that had come before, and
    /// takes away what they added. They are not kept, unless these are the `last` marks of the
    /// square, which is then forgotten.
    fn sift(&mut self, row: usize, col: usize, last: bool) {
        // Not without the index of the pixels: what is closed is joined to another, which does it.
        if self.slots.is_empty() {
            return;
        }
        let Some(notes) = self.seen.get_mut(row).and_then(|s| s.get_mut(col)).filter(|n| n.held > 1) else { return };
        let mut notes = std::mem::take(notes);
        let (mut table, mut again) = (std::mem::take(&mut self.table), std::mem::take(&mut self.again));
        // Never more than half full.
        let room = (notes.held * 2).next_power_of_two().max(4 * TILE);
        table.clear();
        table.resize(room, 0);
        again.clear();
        for (i, m) in notes.all().enumerate() {
            let mut at = (m.key >> 32) as usize & (room - 1);
            loop {
                let k = table[at];
                if k == 0 {
                    table[at] = m.key;
                    break;
                }
                if k == m.key {
                    self.undo(row, col, *m);
                    again.push(i);
                    break;
                }
                at = (at + 1) & (room - 1);
            }
        }
        if !again.is_empty() && !last {
            let mut kept = Vec::with_capacity(notes.held - again.len());
            let mut skip = again.iter().copied().peekable();
            for (i, m) in notes.all().enumerate() {
                if skip.peek() == Some(&i) {
                    skip.next();
                } else {
                    kept.push(*m);
                }
            }
            notes = Notes { held: kept.len(), full: Vec::new(), open: kept };
            self.noted -= again.len();
        }
        (self.table, self.again) = (table, again);
        if let Some(to) = self.seen.get_mut(row).and_then(|s| s.get_mut(col)) {
            *to = notes;
        }
    }

    /// The bytes the marks written down take.
    #[inline]
    pub fn bytes(&self) -> usize {
        self.noted * std::mem::size_of::<Mark>()
    }

    /// Forgets the marks, which are laid or given up.
    fn forget(&mut self) {
        for (row, col) in self.some.drain(..) {
            if let Some(notes) = self.seen.get_mut(row as usize).and_then(|s| s.get_mut(col as usize)) {
                *notes = Notes::default();
            }
        }
        (self.noted, self.most) = (0, SIFT);
        // The room for telling them apart is kept, if it is not much.
        if self.table.capacity() > 1 << 16 {
            self.table = Vec::new();
        }
        if self.again.capacity() > 1 << 16 {
            self.again = Vec::new();
        }
    }

    /// The grain of a pixel; `None` off the page and out of the clip.
    #[inline(always)]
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
        let each = ((area as f32 * (SIDE * SIDE) as f32 / hits as f32 * UNIT) as u32).min((1 << EACH) - 1);
        // To each of the four pixels its own: the rows of the two above, and of the two below.
        let (top, low) = (first.min(SIDE)..end.min(SIDE), first.max(SIDE)..end.max(SIDE));
        let (above, below) = (rows.get(top.clone()).unwrap_or_default(), rows.get(low.clone()).unwrap_or_default());
        let any = self.give(px, py, held[0][0], each, above, top.start, 0)
            | self.give(px + 1, py, held[0][1], each, above, top.start, SIDE)
            | self.give(px, py + 1, held[1][0], each, below, low.start - SIDE, 0)
            | self.give(px + 1, py + 1, held[1][1], each, below, low.start - SIDE, SIDE);
        if any {
            self.jot(s, px, py, Mark::what(each, held));
        }
    }

    /// Gives the pixel `(x, y)` the `n` samples a mark has in it: the ones `rows` tells, from
    /// the row `from` of the pixel on and `shift` bits up. Whether there was something to give
    /// and a pixel to give it to.
    #[inline(always)]
    fn give(&mut self, x: i32, y: i32, n: u32, each: u32, rows: &[u32], from: usize, shift: usize) -> bool {
        if n == 0 {
            return false;
        }
        let Some(g) = self.grain(x, y) else { return false };
        g.hits += n as u64;
        g.area += n as u64 * each as u64;
        for (to, r) in g.rows[from..].iter_mut().zip(rows) {
            *to |= (r >> shift) as u16;
        }
        true
    }

    /// Writes down what the mark `s` added from the pixel `(px, py)` on, in the square where
    /// it begins.
    #[inline(never)]
    fn jot(&mut self, s: &Speck, px: i32, py: i32, what: u64) {
        let (row, col) = (py.max(0) as usize / STRIP, px.max(0) as usize / TILE);
        let m = Mark::new(key_of(s, self.salt), (px + 1) as usize - col * TILE, (py + 1) as usize - row * STRIP, what);
        if let Some(notes) = self.notes(row, col, 1) {
            notes.push(m);
        }
        if self.noted >= self.most {
            self.sweep();
        }
    }

    /// Adds what `other` gathered, which is of the same colour and under the same clip.
    pub fn join(&mut self, mut other: Specks) {
        for o in &other.grains {
            let Some(g) = self.grain(o.x, o.y) else { continue };
            for (a, b) in g.rows.iter_mut().zip(o.rows) {
                *a |= b;
            }
            g.area += o.area;
            g.hits += o.hits;
        }
        // Its marks are written down here from now on: the ones that were here already are
        // looked for with the rest.
        for (row, col) in std::mem::take(&mut other.some) {
            let (row, col) = (row as usize, col as usize);
            let Some(theirs) = other.seen.get_mut(row).and_then(|s| s.get_mut(col)).map(std::mem::take) else { continue };
            if let Some(notes) = self.notes(row, col, theirs.held) {
                notes.take(theirs);
            }
        }
        if self.noted >= self.most {
            self.sweep();
        }
    }

    /// The colour and the clip of the marks.
    pub fn kind(&self) -> Option<([f32; 3], &Clip)> {
        self.clip.as_ref().map(|c| (self.rgb, c))
    }

    /// Gives up the index of the pixels: what is gathered can be joined to others, not added to.
    pub fn close(&mut self) {
        self.slots = Vec::new();
        (self.table, self.again) = (Vec::new(), Vec::new());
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
        // What the marks that came more than once added after the first time is not there.
        for i in 0..self.some.len() {
            let (row, col) = self.some[i];
            self.sift(row as usize, col as usize, true);
        }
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
        self.forget();
    }
}

impl Grain {
    /// The part of the pixel the marks cover.
    fn cover(&self) -> f32 {
        let on = self.rows.iter().map(|r| r.count_ones()).sum::<u32>() as f32;
        if !(on > 0.0 && self.hits > 0) {
            return 0.0;
        }
        // Each mark stands for this much of every sample it holds, about one, and this many marks,
        // all of them different, hold each of the samples covered.
        let part = self.area as f32 / UNIT / self.hits as f32;
        let deep = (self.hits as f32 / on).max(1.0);
        let whole = if deep == 1.0 {
            part
        } else if part <= 1.0 {
            // Chance decides what they leave of it.
            1.0 - (1.0 - part).powf(deep)
        } else {
            // A mark that is more than the samples it holds reaches beyond them, where the others
            // that hold them reach as well: the more they are, the less that is of what they cover,
            // and never more than what one of them reaches.
            let over = part - 1.0;
            1.0 + over.min(1.0).powf(deep) * over.max(1.0)
        };
        (on / (SIDE * SIDE) as f32 * whole).min(1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIDE_PX: i32 = 40;

    fn page() -> Specks {
        let mut s = Specks::default();
        s.begin([0.0; 3], &Clip::rect(IRect { x0: 0, y0: 0, x1: SIDE_PX, y1: SIDE_PX }), SIDE_PX, SIDE_PX);
        s
    }

    /// What was gathered, pixel by pixel.
    fn laid(mut s: Specks) -> Vec<(i32, i32, f32)> {
        let mut all = Vec::new();
        s.lay(|d| all.push((d.x, d.y, d.a)));
        all.sort_by(|a, b| (a.1, a.0).cmp(&(b.1, b.0)));
        all
    }

    /// Small marks all over a square of pixels, boxes and dots, some across the edge of a pixel.
    fn marks() -> Vec<Speck> {
        let mut all = Vec::new();
        for j in 0..90 {
            for i in 0..90 {
                let (x, y) = (5.03 + i as f64 * 0.11, 7.01 + j as f64 * 0.13);
                all.push(if (i + j) % 3 == 0 {
                    Speck::Dot { a: Point::new(x, y), b: Point::new(x + 0.004, y), r: 0.03 }
                } else {
                    Speck::Box { lo: Point::new(x, y), hi: Point::new(x + 0.05, y + 0.04) }
                });
            }
        }
        all
    }

    #[test]
    fn a_mark_laid_again_adds_nothing() {
        let marks = marks();
        let mut once = page();
        marks.iter().for_each(|m| once.add(m));
        // One after the other, all of them again and again, and backwards.
        let mut thrice = page();
        marks.iter().for_each(|m| (0..3).for_each(|_| thrice.add(m)));
        let mut again = page();
        (0..3).for_each(|_| marks.iter().for_each(|m| again.add(m)));
        marks.iter().rev().for_each(|m| again.add(m));
        // And looked for long before they are laid, more than once.
        let mut often = page();
        for k in 0..40 {
            marks.iter().skip(k % 3).for_each(|m| often.add(m));
            if k % 7 == 3 {
                often.sweep();
                assert!(often.noted == marks.len());
            }
        }
        let once = laid(once);
        assert!(once.len() > 100 && once.iter().any(|d| d.2 > 0.05 && d.2 < 0.9));
        assert!(once == laid(thrice));
        assert!(once == laid(again));
        assert!(once == laid(often));
    }

    #[test]
    fn marks_gathered_apart_are_laid_once() {
        let marks = marks();
        let mut whole = page();
        marks.iter().for_each(|m| whole.add(m));
        // In three gatherings that share marks, which are then one.
        let mut parts = [page(), page(), page()];
        for (i, m) in marks.iter().enumerate() {
            parts[i % 3].add(m);
            if i % 7 < 3 {
                parts[(i + 1) % 3].add(m);
            }
            if i % 11 == 0 {
                parts[(i + 2) % 3].add(m);
            }
        }
        let [mut first, mut second, mut third] = parts;
        second.close();
        third.close();
        first.join(second);
        first.join(third);
        let whole = laid(whole);
        assert!(whole == laid(first));
        // One that takes in another, and both go to a third.
        let mut parts = [page(), page(), page()];
        for (i, m) in marks.iter().enumerate() {
            parts[i % 3].add(m);
            parts[(i + 1 + i % 2) % 3].add(m);
        }
        let [mut first, mut second, mut third] = parts;
        third.close();
        second.join(third);
        second.close();
        first.join(second);
        assert!(whole == laid(first));
    }

    #[test]
    fn however_marks_come_they_are_laid_once() {
        // Marks of any size anywhere on the page and across its edges.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut marks = Vec::new();
        for _ in 0..6000 {
            let (x, y) = (next(42_000) as f64 / 1000.0 - 1.0, next(42_000) as f64 / 1000.0 - 1.0);
            let size = (1 + next(900)) as f64 / 1000.0;
            marks.push(if next(2) == 0 {
                Speck::Dot { a: Point::new(x, y), b: Point::new(x + size * 0.3, y), r: size * 0.3 }
            } else {
                Speck::Box { lo: Point::new(x, y), hi: Point::new(x + size, y + size * 0.7) }
            });
        }
        let mut once = page();
        marks.iter().for_each(|m| once.add(m));
        let once = laid(once);
        assert!(once.len() > 1000);
        for _ in 0..6 {
            // Each of them up to four times, in any order, in four gatherings; what came more
            // than once is looked for at any time.
            let mut order: Vec<usize> = (0..marks.len()).flat_map(|i| std::iter::repeat_n(i, 1 + next(4) as usize)).collect();
            for i in (1..order.len()).rev() {
                order.swap(i, next(i as u64 + 1) as usize);
            }
            let mut parts = [page(), page(), page(), page()];
            for i in order {
                let part = &mut parts[next(4) as usize];
                part.add(&marks[i]);
                if next(700) == 0 {
                    part.sweep();
                }
            }
            // They are joined one to the next, closed or not, the last to the first.
            let mut all = page();
            for (k, mut part) in parts.into_iter().enumerate() {
                if next(2) == 0 {
                    part.close();
                }
                all.join(part);
                if k == 1 {
                    all.sweep();
                }
            }
            assert!(once == laid(all));
        }
    }

    #[test]
    fn a_gathering_forgets_what_it_laid() {
        let marks = marks();
        let mut s = page();
        marks.iter().for_each(|m| s.add(m));
        let mut first = Vec::new();
        s.lay(|d| first.push((d.x, d.y, d.a)));
        // The same marks painted again are other marks.
        s.begin([0.0; 3], &Clip::rect(IRect { x0: 0, y0: 0, x1: SIDE_PX, y1: SIDE_PX }), SIDE_PX, SIDE_PX);
        marks.iter().for_each(|m| s.add(m));
        let mut second = Vec::new();
        s.lay(|d| second.push((d.x, d.y, d.a)));
        assert!(!first.is_empty() && first == second);
    }

    #[test]
    fn marks_where_nothing_is_added_leave_nothing() {
        let marks = marks();
        let mut whole = page();
        marks.iter().for_each(|m| whole.add(m));
        // Under a clip that lets none of them through, and then under one that does.
        let mut s = Specks::default();
        s.begin([0.0; 3], &Clip::rect(IRect { x0: 30, y0: 30, x1: 31, y1: 31 }), SIDE_PX, SIDE_PX);
        marks.iter().for_each(|m| s.add(m));
        assert!(s.is_empty());
        s.begin([0.0; 3], &Clip::rect(IRect { x0: 0, y0: 0, x1: SIDE_PX, y1: SIDE_PX }), SIDE_PX, SIDE_PX);
        marks.iter().for_each(|m| s.add(m));
        assert!(laid(whole) == laid(s));
    }

    #[test]
    fn what_marks_cover_is_no_more_than_they_are() {
        // Whatever the marks and however many hold each sample, never more than the pixel, nor
        // than all of them put side by side; and where several hold each sample, no less than
        // the samples are, if the marks are as much as them.
        for on in [1u32, 3, 16, 100, 256] {
            let mut rows = [0u16; SIDE];
            (0..on).for_each(|k| rows[k as usize / SIDE] |= 1 << (k as usize % SIDE));
            for each in [0.01f32, 0.3, 0.9, 1.0, 1.5, 2.0, 2.7, 9.0, 40.0] {
                for deep in [1u64, 2, 3, 10, 1000] {
                    let hits = on as u64 * deep;
                    let g = Grain { rows, area: (each * UNIT) as u64 * hits, hits, x: 0, y: 0 };
                    let c = g.cover();
                    let side_by_side = each * hits as f32 / (SIDE * SIDE) as f32;
                    assert!(c.is_finite() && c > 0.0 && c <= 1.0 && c <= side_by_side * 1.001, "{on} {each} {deep}: {c}");
                    let samples = on as f32 / (SIDE * SIDE) as f32;
                    assert!(each < 1.0 || c >= samples * 0.999, "{on} {each} {deep}: {c} of {samples}");
                }
            }
        }
    }
}
