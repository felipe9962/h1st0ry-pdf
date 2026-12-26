//! The compositor: a stack of pixel layers and the operations that paint
//! coverage masks into them.
//!
//! Every layer holds premultiplied RGBA in `f32`. The bottom layer is the
//! page, a group that begins with nothing painted and is laid on the white
//! paper at the very end; the others are transparency groups, soft-mask
//! renderings and pattern cells in progress. Paint arrives as a
//! sparse coverage mask ([`Cov`]) plus a colour source, so the work done is
//! proportional to what is actually covered.

use std::sync::Arc;

use h1_core::cov::{Cov, Run, SOLID, Span};
use h1_core::geom::IRect;
use h1_core::raster::{Raster, Shape};
use h1_core::sys::{SharedMut, pool};

pub use crate::clip::Clip;
use crate::clip::{ClipNode, ClipWork, Marks};
use crate::seam::{Edge, Seams};
use crate::tape::{BAND_VALUES, Dab, PARTS_WORTH, Painted, Paper, Tape};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Blend {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl Blend {
    /// All of them, each where its number says.
    pub const ALL: [Blend; 16] = [
        Blend::Normal,
        Blend::Multiply,
        Blend::Screen,
        Blend::Overlay,
        Blend::Darken,
        Blend::Lighten,
        Blend::ColorDodge,
        Blend::ColorBurn,
        Blend::HardLight,
        Blend::SoftLight,
        Blend::Difference,
        Blend::Exclusion,
        Blend::Hue,
        Blend::Saturation,
        Blend::Color,
        Blend::Luminosity,
    ];

    /// The mode whose number is `n`, the one `as u32` gives.
    #[inline]
    pub fn of(n: u32) -> Blend {
        Blend::ALL.get(n as usize).copied().unwrap_or_default()
    }

    /// The mode a name stands for; any other name is as good as none.
    pub fn from_name(n: &[u8]) -> Blend {
        Blend::known(n).unwrap_or(Blend::Normal)
    }

    /// The mode a name stands for, if it is one.
    pub fn known(n: &[u8]) -> Option<Blend> {
        Some(match n {
            b"Normal" | b"Compatible" => Blend::Normal,
            b"Multiply" => Blend::Multiply,
            b"Screen" => Blend::Screen,
            b"Overlay" => Blend::Overlay,
            b"Darken" => Blend::Darken,
            b"Lighten" => Blend::Lighten,
            b"ColorDodge" => Blend::ColorDodge,
            b"ColorBurn" => Blend::ColorBurn,
            b"HardLight" => Blend::HardLight,
            b"SoftLight" => Blend::SoftLight,
            b"Difference" => Blend::Difference,
            b"Exclusion" => Blend::Exclusion,
            b"Hue" => Blend::Hue,
            b"Saturation" => Blend::Saturation,
            b"Color" => Blend::Color,
            b"Luminosity" => Blend::Luminosity,
            _ => return None,
        })
    }

    #[inline]
    fn separable(self) -> bool {
        !matches!(self, Blend::Hue | Blend::Saturation | Blend::Color | Blend::Luminosity)
    }
}

#[inline]
fn blend_channel(mode: Blend, cb: f32, cs: f32) -> f32 {
    match mode {
        Blend::Normal => cs,
        Blend::Multiply => cb * cs,
        Blend::Screen => cb + cs - cb * cs,
        Blend::Overlay => hard_light(cs, cb),
        Blend::Darken => cb.min(cs),
        Blend::Lighten => cb.max(cs),
        Blend::ColorDodge => {
            if cb <= 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        Blend::ColorBurn => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        Blend::HardLight => hard_light(cb, cs),
        Blend::SoftLight => {
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let d = if cb <= 0.25 { ((16.0 * cb - 12.0) * cb + 4.0) * cb } else { cb.sqrt() };
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        Blend::Difference => (cb - cs).abs(),
        Blend::Exclusion => cb + cs - 2.0 * cb * cs,
        _ => cs,
    }
}

#[inline]
fn hard_light(cb: f32, cs: f32) -> f32 {
    if cs <= 0.5 { cb * 2.0 * cs } else { cb + (2.0 * cs - 1.0) - cb * (2.0 * cs - 1.0) }
}

#[inline]
fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn clip_color(mut c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    if n < 0.0 {
        for v in &mut c {
            *v = l + (*v - l) * l / (l - n);
        }
    }
    if x > 1.0 {
        for v in &mut c {
            *v = l + (*v - l) * (1.0 - l) / (x - l);
        }
    }
    c
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color([c[0] + d, c[1] + d, c[2] + d])
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let mut idx = [0usize, 1, 2];
    idx.sort_by(|&a, &b| c[a].partial_cmp(&c[b]).unwrap_or(std::cmp::Ordering::Equal));
    let (lo, mid, hi) = (idx[0], idx[1], idx[2]);
    let mut out = [0.0f32; 3];
    if c[hi] > c[lo] {
        out[mid] = (c[mid] - c[lo]) * s / (c[hi] - c[lo]);
        out[hi] = s;
    }
    out
}

/// The blend function `B(cb, cs)` for all three channels.
#[inline]
pub fn blend_rgb(mode: Blend, cb: [f32; 3], cs: [f32; 3]) -> [f32; 3] {
    if mode.separable() {
        [blend_channel(mode, cb[0], cs[0]), blend_channel(mode, cb[1], cs[1]), blend_channel(mode, cb[2], cs[2])]
    } else {
        match mode {
            Blend::Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
            Blend::Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
            Blend::Color => set_lum(cs, lum(cb)),
            _ => set_lum(cb, lum(cs)),
        }
    }
}


thread_local! {
    static CLIP_EVAL: std::cell::RefCell<(Raster, ClipWork)> = std::cell::RefCell::new((Raster::new(), ClipWork::default()));
}

/// A rendered soft mask: one opacity value per pixel of `rect`, `outside`
/// elsewhere.
#[derive(Debug)]
pub struct SoftMask {
    pub rect: IRect,
    pub data: Vec<f32>,
    pub outside: f32,
}

impl SoftMask {
    /// The opacity it leaves on the pixel `(x, y)`.
    #[inline]
    pub fn at(&self, x: i32, y: i32) -> f32 {
        let r = &self.rect;
        if x < r.x0 || x >= r.x1 || y < r.y0 || y >= r.y1 {
            return self.outside;
        }
        let w = r.width() as usize;
        self.data.get((y - r.y0) as usize * w + (x - r.x0) as usize).copied().unwrap_or(self.outside)
    }

    /// Multiplies `out` by the mask values of row `y` starting at `x0`.
    pub fn mul_row(&self, y: i32, x0: i32, out: &mut [f32]) {
        let w = self.rect.width() as usize;
        if y < self.rect.y0 || y >= self.rect.y1 || w == 0 {
            for v in out.iter_mut() {
                *v *= self.outside;
            }
            return;
        }
        let row = &self.data[(y - self.rect.y0) as usize * w..][..w];
        for (i, v) in out.iter_mut().enumerate() {
            let x = x0 + i as i32;
            *v *= if x >= self.rect.x0 && x < self.rect.x1 { row[(x - self.rect.x0) as usize] } else { self.outside };
        }
    }
}

/// A colour source that depends on the pixel.
pub trait Shader: Send + Sync {
    /// Writes straight (not premultiplied) RGBA for the pixels of row `y`
    /// starting at `x0`; `out.len()` is four times the pixel count.
    fn row(&self, y: i32, x0: i32, out: &mut [f32]);

    /// Calls `with` on what `row` would write for `n` pixels, where that is kept as it would be
    /// written or can be made so, and says whether it did. The rows after `y` are likely to be asked
    /// for next, as far as `until`.
    fn show(&self, _y: i32, _x0: i32, _n: usize, _until: i32, _with: &mut dyn FnMut(&[f32])) -> bool {
        false
    }

    /// Tells of the large buffers it keeps alive: something that tells each from the others, and its
    /// size in bytes.
    fn holds(&self, _note: &mut dyn FnMut(usize, usize)) {}

    /// Whether every pixel of `r` gets a colour through which nothing under it is seen.
    fn hides(&self, _r: IRect) -> bool {
        false
    }

    /// Told that it may be asked what it hides, by the thread that reads the page, while the
    /// others are free to help with what that takes.
    fn ready(&self) {}

    /// Whether it keeps no pixels of its own and makes them as they are asked for: painting with
    /// it can wait.
    fn light(&self) -> bool {
        false
    }

    /// The colour it gives every pixel there is, opaque, if it is one alone.
    fn flat(&self) -> Option<[f32; 3]> {
        None
    }
}

/// One colour everywhere, as paint that can wait.
pub(crate) struct Flat(pub [f32; 3]);

impl Shader for Flat {
    fn row(&self, _y: i32, _x0: i32, out: &mut [f32]) {
        let c = self.0;
        for o in out.chunks_exact_mut(4) {
            o.copy_from_slice(&[c[0], c[1], c[2], 1.0]);
        }
    }

    fn hides(&self, _r: IRect) -> bool {
        true
    }

    fn light(&self) -> bool {
        true
    }

    fn flat(&self) -> Option<[f32; 3]> {
        Some(self.0)
    }
}

/// A fill that waits to be painted: `shader` on the pixels of `cov` that are in `lim`, laid the
/// usual way.
pub(crate) struct Listed {
    pub cov: Arc<Cov>,
    pub lim: IRect,
    pub shader: Arc<dyn Shader>,
    pub alpha: f32,
    /// The soft mask it is painted through, if there is one.
    pub smask: Option<Arc<SoftMask>>,
}

/// The fills that a canvas puts off, at most: a list longer than this is no lighter to keep than
/// the pixels.
const LISTED_MOST: usize = 16;

pub enum Source<'a> {
    Solid([f32; 3]),
    Shader(&'a Arc<dyn Shader>),
}

impl<'a> Source<'a> {
    /// What a shader paints with: a plain colour, where it is of one alone.
    pub fn of(sh: &'a Arc<dyn Shader>) -> Source<'a> {
        match sh.flat() {
            Some(c) => Source::Solid(c),
            None => Source::Shader(sh),
        }
    }
}

/// Row `y` of a shader from `x0` on, into `out`: by [`Shader::show`] where it can, which is told
/// that the rows as far as `until` come next.
pub(crate) fn shade_row(sh: &dyn Shader, y: i32, x0: i32, until: i32, out: &mut [f32]) {
    let n = out.len() / 4;
    if !sh.show(y, x0, n, until, &mut |src| out.copy_from_slice(src)) {
        sh.row(y, x0, out);
    }
}

/// What a paint operation covers: coverage already rasterised, or an outline that can still be
/// rasterised a few rows at a time.
pub enum Mask {
    Cov(Cov),
    /// Coverage of something that shares no border with anything: letters.
    Lone(Cov),
    Shape(Shape),
}

impl Mask {
    pub fn empty() -> Mask {
        Mask::Cov(Cov::new(0))
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Mask::Cov(c) | Mask::Lone(c) => c.is_empty(),
            Mask::Shape(_) => false,
        }
    }

    /// The pixels it can touch.
    pub fn bounds(&self) -> IRect {
        match self {
            Mask::Cov(c) | Mask::Lone(c) => c.bounds(),
            Mask::Shape(s) => s.bounds(),
        }
    }
}

pub struct Layer {
    pub rect: IRect,
    pub w: usize,
    /// Premultiplied RGBA.
    pub px: Vec<f32>,
    pub isolated: bool,
    pub knockout: bool,
    /// Alpha contributed by the group's own elements (non-isolated groups
    /// that are not composited with plain Normal blending).
    pub ga: Option<Vec<f32>>,
    /// Initial backdrop of a non-isolated knockout group.
    pub backdrop: Option<Vec<f32>>,
}

impl Layer {
    pub fn new(rect: IRect) -> Layer {
        let w = rect.width().max(0) as usize;
        let h = rect.height().max(0) as usize;
        Layer { rect, w, px: vec![0.0; w * h * 4], isolated: true, knockout: false, ga: None, backdrop: None }
    }

    #[inline]
    fn offset(&self, x: i32, y: i32) -> usize {
        ((y - self.rect.y0) as usize * self.w + (x - self.rect.x0) as usize) * 4
    }

    #[inline]
    pub fn pixel(&self, x: i32, y: i32) -> [f32; 4] {
        let o = self.offset(x, y);
        [self.px[o], self.px[o + 1], self.px[o + 2], self.px[o + 3]]
    }
}

/// Parameters of one paint operation.
pub struct Paint<'a> {
    pub src: Source<'a>,
    pub alpha: f32,
    pub blend: Blend,
    pub smask: Option<&'a Arc<SoftMask>>,
}

#[derive(Default)]
struct Scratch {
    cov: Vec<f32>,
    shape: Vec<f32>,
    src: Vec<f32>,
}

/// Whether the pixels of row `y` are watched by a [`Probe`]: one row in eight.
#[inline]
fn watched(y: i32) -> bool {
    y & 7 == 3
}

/// Coverage between these is the edge of a shape crossing a pixel, for a [`Probe`].
const EDGE: std::ops::Range<f32> = 0.04..0.96;

/// A watch on some rows of a canvas for the pixels where the edge of a shape lands on the edge
/// of another. Coverage is one number per pixel: it says how much of the pixel a shape takes,
/// not which part. Where two edges meet, what is painted supposes each shape is spread evenly
/// over the pixel: shapes that share a border let through what is under them, and those that
/// lie one on the other hide too little of it. A page with many such pixels is drawn again
/// finer (see `Renderer::render`).
pub(crate) struct Probe {
    x0: i32,
    y0: i32,
    w: usize,
    /// For every pixel of the watched rows, one if an edge has crossed it since something last
    /// covered it whole, and two more if that was so already before the last edge.
    marks: Vec<u8>,
    /// Edges that landed on a pixel that had one.
    met: u64,
}

impl Probe {
    fn over(rect: IRect) -> Probe {
        let w = rect.width().max(0) as usize;
        let rows = (rect.height().max(0) as usize).div_ceil(8) + 1;
        Probe { x0: rect.x0, y0: rect.y0, w, marks: vec![0; w * rows], met: 0 }
    }

    /// A span of row `y`, which is watched, has been painted: `covers` if nothing shows through
    /// where it is whole.
    #[inline]
    fn note(&mut self, y: i32, x0: i32, x1: i32, s: &Span<'_>, covers: bool) {
        let at = ((y - self.y0) >> 3) as usize * self.w + (x0 - self.x0) as usize;
        let Some(m) = self.marks.get_mut(at..at + (x1 - x0) as usize) else { return };
        match s {
            Span::Solid => {
                if covers {
                    m.fill(0);
                }
            }
            Span::Aa(v) => {
                let mut met = 0;
                for (m, &c) in m.iter_mut().zip(*v) {
                    met += Probe::edge(m, c, covers);
                }
                self.met += met;
            }
        }
    }

    /// A pixel whose mark is `m` has been covered by `c`: whether two edges have met on it.
    #[inline(always)]
    fn edge(m: &mut u8, c: f32, covers: bool) -> u64 {
        if EDGE.contains(&c) {
            let met = *m & 1;
            *m = met << 1 | 1;
            return met as u64;
        }
        if covers && c >= EDGE.end {
            *m = 0;
        }
        0
    }

    /// Lays an edge on row `y` as [`Seams::lay`] does. The two sides of a border do not meet as
    /// others do, and what they leave is as even as it was if they are alike.
    fn lay<const BEHIND: bool>(this: Option<&mut Probe>, seams: &mut Seams, e: &Edge<'_>, from: usize, to: usize, px: &mut [f32], covers: bool) {
        let Some(this) = this else { return seams.lay::<BEHIND>(e, from, to, px, |_, _, _| {}) };
        let at = ((e.y - this.y0) >> 3) as usize * this.w + (e.x0 - this.x0) as usize;
        let marks = this.marks.get_mut(at + from..at + to).unwrap_or(&mut []);
        let mut met = 0;
        seams.lay::<BEHIND>(e, from, to, px, |i, c, closed| {
            let Some(m) = marks.get_mut(i) else { return };
            match closed {
                None => met += Probe::edge(m, c, covers),
                Some(true) if covers => *m = 0,
                Some(true) => *m >>= 1,
                Some(false) => {}
            }
        });
        this.met += met;
    }
}

/// What is still to be reached, row by row, on a canvas painted from the front to the back.
///
/// A long run of plain paint, one coat over another, costs as much as all of its coats if it is
/// laid in order, though only the top ones show. Laid from the last to the first, each coat goes
/// *behind* what is there, and where that is already opaque there is nothing left to do: the
/// work is that of what shows. The result is the same, since a coat over another is the other
/// behind it.
pub(crate) struct Behind {
    y0: i32,
    /// The stretches of each row that are not opaque yet, in order.
    open: Vec<Vec<(i32, i32)>>,
    /// Rows with something still open.
    left: usize,
}

/// Most stretches of a row of a band that are ready for paint, apart from each other.
const STRETCHES: usize = 6;
/// Stretches of a row nearer than this many pixels are one: what lies between them costs less to
/// make ready than one more stretch to go through.
const NEAR: i32 = 16;
/// The fewest pixels of a stretch covered whole that is left as it is (see [`Rest::solid`]).
const WIDE: i32 = 64;

/// A row of a band painted without making all of it ready (see [`Rest`]).
#[derive(Clone, Copy)]
pub(crate) struct RestRow {
    /// How many stretches are ready, and which: from left to right, apart from each other.
    n: u8,
    at: [(i32, i32); STRETCHES],
    /// The stretch whose pixels hold the colour laid over the ground until they are made ready;
    /// empty if there is none.
    pub(crate) inner: (i32, i32),
}

impl RestRow {
    const BARE: RestRow = RestRow { n: 0, at: [(0, 0); STRETCHES], inner: (i32::MAX, i32::MAX) };

    /// The stretches that are ready, from left to right.
    #[inline]
    pub(crate) fn ready(&self) -> &[(i32, i32)] {
        &self.at[..self.n as usize]
    }
}

/// What the pixels of a band that have not been made ready for paint hold: `ground`, or `over`
/// in one stretch of each row. A band of a page is mostly paper, or the plain colour laid on it
/// first, and only what something else falls on is given pixels to paint on: the rest is told
/// from here when the band is turned into bytes.
#[derive(Default)]
pub(crate) struct Rest {
    rows: Vec<RestRow>,
    y0: i32,
    pub(crate) ground: [f32; 4],
    pub(crate) over: [f32; 4],
    /// Nothing has been made ready, and no row has a stretch of `over`.
    bare: bool,
}

impl Rest {
    /// Begins a band whose rows are `y0..y1`: none of it ready, all of it holding nothing.
    pub(crate) fn begin(&mut self, y0: i32, y1: i32) {
        self.rows.clear();
        self.rows.resize((y1 - y0).max(0) as usize, RestRow::BARE);
        (self.y0, self.ground, self.over, self.bare) = (y0, [0.0; 4], [0.0; 4], true);
    }

    #[inline]
    pub(crate) fn bare(&self) -> bool {
        self.bare
    }

    pub(crate) fn rows(&self) -> &[RestRow] {
        &self.rows
    }

    /// Makes the pixels `x0..x1` of row `y` of `layer` ready for paint: those that are not are
    /// given what they hold, and so are the ones between them and a stretch that is ready a few
    /// pixels away, or the nearest one when the row has as many stretches as it can keep.
    #[inline]
    pub(crate) fn reach(&mut self, layer: &mut Layer, y: i32, x0: i32, x1: i32) {
        self.bare = false;
        let (ground, over) = (self.ground, self.over);
        let row = &mut self.rows[(y - self.y0) as usize];
        let n = row.n as usize;
        // Most paint falls where other paint has.
        if row.at[..n].iter().any(|s| s.0 <= x0 && x1 <= s.1) {
            return;
        }
        // The stretches `i..j` are the ones it touches or comes near: one with it from now on.
        let mut i = 0;
        while i < n && row.at[i].1 + NEAR < x0 {
            i += 1;
        }
        let mut j = i;
        while j < n && row.at[j].0 - NEAR <= x1 {
            j += 1;
        }
        if i == j && n == STRETCHES {
            if i == n || (i > 0 && x0 - row.at[i - 1].1 <= row.at[i].0 - x1) {
                i -= 1;
            } else {
                j += 1;
            }
        }
        let (lo, hi) = if i < j { (x0.min(row.at[i].0), x1.max(row.at[j - 1].1)) } else { (x0, x1) };
        let base = (y - layer.rect.y0) as usize * layer.w;
        let left = layer.rect.x0;
        let inner = row.inner;
        let px = &mut layer.px;
        let mut put = |a: i32, b: i32, v: &[f32; 4]| {
            if a >= b {
                return;
            }
            let px = &mut px[(base + (a - left) as usize) * 4..(base + (b - left) as usize) * 4];
            if v.iter().all(|c| c.to_bits() == 0) {
                px.fill(0.0);
            } else {
                for p in px.chunks_exact_mut(4) {
                    p.copy_from_slice(v);
                }
            }
        };
        let mut lay = |a: i32, b: i32| {
            put(a, b.min(inner.0), &ground);
            put(a.max(inner.0), b.min(inner.1), &over);
            put(a.max(inner.1), b, &ground);
        };
        let mut x = lo;
        for s in &row.at[i..j] {
            lay(x, s.0);
            x = s.1;
        }
        lay(x, hi);
        row.at.copy_within(j..n, i + 1);
        row.at[i] = (lo, hi);
        row.n = (n + 1 - (j - i)) as u8;
    }

    /// The pixels `x0..x1` of row `y` are covered whole by the first paint to fall on the band,
    /// which is opaque and of the colour `over`. True if they are left as they are, holding `over`
    /// from now on without being made ready: the first such stretch of the row, if it is a wide
    /// one. Any other is made ready to be painted.
    #[inline]
    pub(crate) fn solid(&mut self, layer: &mut Layer, y: i32, x0: i32, x1: i32) -> bool {
        let row = &mut self.rows[(y - self.y0) as usize];
        if row.inner.0 >= row.inner.1 && x1 - x0 >= WIDE && !row.ready().iter().any(|s| s.0 < x1 && x0 < s.1) {
            row.inner = (x0, x1);
            self.bare = false;
            return true;
        }
        self.reach(layer, y, x0, x1);
        false
    }
}

pub struct Canvas {
    pub layers: Vec<Layer>,
    scratch: Scratch,
    probe: Option<Probe>,
    behind: Option<Behind>,
    /// When set, the pixels of the bottom layer are made ready as paint falls on them, and what
    /// the first opaque paint covers whole is only noted (see [`Rest`]).
    pub(crate) rest: Option<Rest>,
    /// Last evaluated clip mask on a direct (non-taping) canvas, to avoid re-rasterising it.
    clip_cache: Option<(Arc<ClipNode>, IRect, Arc<Cov>)>,
    clip_marks: Marks,
    /// The edges of the shapes painted on the top layer of a canvas that paints at once, and which
    /// layer that is: how many there are, and where.
    seams: Option<Box<Seams>>,
    seams_on: (usize, IRect),
    /// When set, nothing is painted here: the operations go to the tape, which paints them
    /// later band by band.
    tape: Option<Box<Tape>>,
    /// When set, the bottom layer has no pixels yet and the fills of paint that can wait
    /// ([`Shader::light`]) are noted here instead of painted: the layer gets its pixels, and they
    /// are painted, as soon as anything else is done to the canvas (see [`Canvas::settle`]).
    listing: Option<Vec<Listed>>,
}

impl Canvas {
    /// A canvas with an opaque white page of `w × h` pixels.
    pub fn new(w: i32, h: i32) -> Canvas {
        let mut base = Layer::new(IRect { x0: 0, y0: 0, x1: w, y1: h });
        base.px.fill(1.0);
        Canvas { layers: vec![base], scratch: Scratch::default(), probe: None, behind: None, rest: None, clip_cache: None, clip_marks: Marks::default(), seams: None, seams_on: (0, IRect::EMPTY), tape: None, listing: None }
    }

    /// A white page of `w × h` pixels whose paint is recorded and rendered by
    /// [`Canvas::into_rgb8`], in bands and on every thread.
    pub fn recording(w: i32, h: i32) -> Canvas {
        Canvas { layers: Vec::new(), scratch: Scratch::default(), probe: None, behind: None, rest: None, clip_cache: None, clip_marks: Marks::default(), seams: None, seams_on: (0, IRect::EMPTY), tape: Some(Box::new(Tape::new(w, h))), listing: None }
    }

    /// True when paint is being recorded instead of applied.
    #[inline]
    pub fn taping(&self) -> bool {
        self.tape.is_some()
    }

    /// Puts another tape in the place of the one being recorded, and gives that one back.
    pub fn swap_tape(&mut self, tape: Tape) -> Option<Tape> {
        self.tape.as_deref_mut().map(|t| std::mem::replace(t, tape))
    }

    /// The tape being recorded.
    pub fn tape(&mut self) -> Option<&mut Tape> {
        self.tape.as_deref_mut()
    }

    /// The tape that was recorded.
    pub fn into_tape(self) -> Option<Tape> {
        self.tape.map(|t| *t)
    }

    /// A canvas that records what is painted on it.
    pub fn taped(tape: Tape) -> Canvas {
        Canvas { layers: Vec::new(), scratch: Scratch::default(), probe: None, behind: None, rest: None, clip_cache: None, clip_marks: Marks::default(), seams: None, seams_on: (0, IRect::EMPTY), tape: Some(Box::new(tape)), listing: None }
    }

    /// Whether [`Canvas::dabbing`] gives a tape.
    #[inline]
    pub fn can_dab(&self) -> bool {
        self.tape.is_some()
    }

    /// The tape, while single-pixel dabs can stand for paint: recording. The dabs laid on it are
    /// under `clip` and `smask`, and laid over what is there with `blend`: on the page or in the
    /// group that is open, where they are no different in a knockout group if they are of paint
    /// that hides what is under it.
    #[inline]
    pub fn dabbing(&mut self, clip: &Clip, blend: Blend, smask: Option<&Arc<SoftMask>>) -> Option<&mut Tape> {
        let t = self.tape.as_deref_mut()?;
        t.under(clip, blend, smask);
        Some(t)
    }

    /// Makes this a canvas over `rect` with nothing painted on it, keeping its buffers: the page
    /// is a group of its own that begins with nothing, and the paper is what shows in the end
    /// where nothing covers it ([`rgb8`]). What blends with what is under it finds no paper there.
    pub fn reset(&mut self, rect: IRect) {
        self.reset_as(rect, true);
    }

    /// [`Canvas::reset`] for who makes every pixel ready before painting on it or reading it (see
    /// `Tape::replay_light`): they are left holding whatever they held.
    pub(crate) fn reset_unready(&mut self, rect: IRect) {
        self.reset_as(rect, false);
    }

    /// Whether the bottom layer is laid on the plain way: no knockout, nothing kept beside it.
    pub(crate) fn plain_bottom(&self) -> bool {
        self.layers.first().is_some_and(|l| !l.knockout && l.ga.is_none() && l.backdrop.is_none())
    }

    fn reset_as(&mut self, rect: IRect, ready: bool) {
        self.listing = None;
        self.layers.truncate(1);
        if self.layers.is_empty() {
            self.layers.push(Layer::new(IRect { x0: 0, y0: 0, x1: 0, y1: 0 }));
        }
        let l = &mut self.layers[0];
        l.rect = rect;
        l.w = rect.width().max(0) as usize;
        let n = l.w * rect.height().max(0) as usize * 4;
        if ready {
            l.px.clear();
        }
        l.px.resize(n, 0.0);
        self.probe = None;
        self.behind = None;
        self.clip_cache = None;
        self.clip_marks.clear();
        self.part_seams();
    }

    /// Watches the canvas as it is now for edges that meet (see [`Probe`]).
    pub(crate) fn watch(&mut self) {
        self.settle();
        self.probe = Some(Probe::over(self.layers[0].rect));
    }

    /// How many edges have met on the watched rows since [`Canvas::watch`].
    pub(crate) fn met(&self) -> u64 {
        self.probe.as_ref().map_or(0, |p| p.met)
    }

    /// From here on plain paint is laid from the front to the back (see [`Behind`]): the last
    /// coat first, each one behind the others. Only solid colour with normal blending and no
    /// mask may come, and no group, until [`Canvas::end_behind`].
    pub(crate) fn begin_behind(&mut self) {
        self.settle();
        let rect = self.top().rect;
        let rows = rect.height().max(0) as usize;
        let open = (0..rows).map(|_| vec![(rect.x0, rect.x1)]).collect();
        self.behind = Some(Behind { y0: rect.y0, open, left: if rect.x0 < rect.x1 { rows } else { 0 } });
        self.layers.push(Layer::new(rect));
    }

    /// True when nothing more can show of what is laid behind.
    pub(crate) fn behind_done(&self) -> bool {
        self.behind.as_ref().is_some_and(|b| b.left == 0)
    }

    /// Lays what was painted since [`Canvas::begin_behind`] over what was there before.
    pub(crate) fn end_behind(&mut self) {
        if self.behind.take().is_none() {
            return;
        }
        let front = self.layers.pop().unwrap();
        let base = self.layers.last_mut().unwrap();
        for (d, s) in base.px.chunks_exact_mut(4).zip(front.px.chunks_exact(4)) {
            let a = s[3];
            if a >= 1.0 {
                d.copy_from_slice(s);
            } else if a > 0.0 {
                let k = 1.0 - a;
                for j in 0..4 {
                    d[j] = d[j] * k + s[j];
                }
            }
        }
    }

    /// A canvas whose bottom layer is transparent (pattern cells, masks).
    pub fn transparent(rect: IRect) -> Canvas {
        Canvas { layers: vec![Layer::new(rect)], scratch: Scratch::default(), probe: None, behind: None, rest: None, clip_cache: None, clip_marks: Marks::default(), seams: None, seams_on: (0, IRect::EMPTY), tape: None, listing: None }
    }

    /// A canvas like [`Canvas::transparent`] that puts off the fills of paint that can wait, for
    /// as long as nothing else is done to it: [`Canvas::take_listed`] gives them if that was all.
    pub(crate) fn listing(rect: IRect) -> Canvas {
        let mut c = Canvas::transparent(IRect { x0: rect.x0, y0: rect.y0, x1: rect.x0, y1: rect.y0 });
        (c.layers[0].rect, c.layers[0].w) = (rect, rect.width().max(0) as usize);
        c.listing = Some(Vec::new());
        c
    }

    /// The fills that were put off, if nothing else was done: the canvas is of no more use.
    pub(crate) fn take_listed(&mut self) -> Option<Vec<Listed>> {
        self.listing.take()
    }

    /// The canvas over `rect` on which `fills`, that were put off, are painted.
    pub(crate) fn of_listed(rect: IRect, fills: Vec<Listed>) -> Canvas {
        let mut c = Canvas::listing(rect);
        c.listing = Some(fills);
        c.settle();
        c
    }

    /// Paints the fills that were put off, on pixels made for them now: from here on this is a
    /// canvas that paints at once, and what is on it is what would be had it always been one.
    fn settle(&mut self) {
        let Some(fills) = self.listing.take() else { return };
        let l = &mut self.layers[0];
        l.px = vec![0.0; l.w * l.rect.height().max(0) as usize * 4];
        for f in &fills {
            self.fill_with_cov(&f.cov, f.lim, None, &Paint { src: Source::Shader(&f.shader), alpha: f.alpha, blend: Blend::Normal, smask: f.smask.as_ref() });
        }
    }

    /// Whether painting with `p` is put off: the canvas still does that, and the paint can wait. A
    /// plain colour is painted as soon now as later, unless it goes through a soft mask.
    fn puts_off(&self, p: &Paint<'_>) -> bool {
        self.listing.as_ref().is_some_and(|l| l.len() < LISTED_MOST)
            && p.blend == Blend::Normal
            && match p.src {
                Source::Shader(sh) => sh.light(),
                Source::Solid(_) => p.smask.is_some(),
            }
    }

    /// Puts off painting `cov`, within `lim`, with `p` (see [`Canvas::puts_off`]).
    fn put_off(&mut self, cov: Arc<Cov>, lim: IRect, p: &Paint<'_>) {
        if p.alpha <= 0.0 || cov.is_empty() {
            return;
        }
        let shader: Arc<dyn Shader> = match p.src {
            Source::Shader(sh) => sh.clone(),
            Source::Solid(c) => Arc::new(Flat(c)),
        };
        if let Some(list) = &mut self.listing {
            list.push(Listed { cov, lim, shader, alpha: p.alpha, smask: p.smask.cloned() });
        }
    }

    /// Evaluates `clip` over `lim` on a direct (non-taping) canvas, caching the last mask.
    pub(crate) fn resolve_clip(&mut self, clip: &Clip, lim: IRect) -> Option<Arc<Cov>> {
        let node = clip.mask.as_ref()?;
        let lim = lim.intersect(&clip.rect);
        if lim.is_empty() {
            return Some(Arc::new(Cov::new(lim.y0)));
        }
        if let Some((cached, r, cov)) = &self.clip_cache
            && Arc::ptr_eq(cached, node)
            && *r == lim
        {
            return Some(cov.clone());
        }
        let whole = self.top().rect;
        let cov = CLIP_EVAL.with(|cell| {
            let (raster, work) = &mut *cell.borrow_mut();
            work.clear_cache();
            std::mem::swap(&mut work.marks, &mut self.clip_marks);
            let c = clip.eval_cov(lim, whole, raster, work);
            std::mem::swap(&mut work.marks, &mut self.clip_marks);
            work.clear_cache();
            c
        });
        if let Some(c) = &cov {
            self.clip_cache = Some((node.clone(), lim, c.clone()));
        }
        cov
    }

    /// Composites premultiplied RGBA `acc` (resolved at 8×8 samples over `rect`, matching the top
    /// layer) onto the top layer without flagging edge conflation on [`Probe`].
    pub(crate) fn composite_acc(&mut self, rect: IRect, acc: &[[f32; 4]]) {
        self.settle();
        let is_base = self.layers.len() == 1;
        let layer = self.layers.last_mut().unwrap();
        debug_assert_eq!(layer.rect, rect);
        let w = layer.w;
        let h = rect.height().max(0) as usize;
        for r in 0..h {
            let y = rect.y0 + r as i32;
            let row_off = r * w;
            let px_row = &mut layer.px[row_off * 4..(row_off + w) * 4];
            let acc_row = &acc[row_off..row_off + w];
            for (d, s) in px_row.chunks_exact_mut(4).zip(acc_row) {
                let a = s[3];
                if a >= 1.0 {
                    d.copy_from_slice(s);
                } else if a > 0.0 {
                    let k = 1.0 - a;
                    for j in 0..4 {
                        d[j] = d[j] * k + s[j];
                    }
                }
            }
            if let Some(ga) = layer.ga.as_mut() {
                for (g, s) in ga[row_off..row_off + w].iter_mut().zip(acc_row) {
                    let a = s[3];
                    if a >= 1.0 {
                        *g = 1.0;
                    } else if a > 0.0 {
                        *g = *g * (1.0 - a) + a;
                    }
                }
            }
            if is_base
                && watched(y)
                && let Some(pr) = self.probe.as_mut()
            {
                let at = ((y - pr.y0) >> 3) as usize * pr.w + (rect.x0 - pr.x0) as usize;
                if let Some(marks) = pr.marks.get_mut(at..at + w) {
                    for (m, s) in marks.iter_mut().zip(acc_row) {
                        if s[3] >= 1.0 {
                            *m = 0;
                        }
                    }
                }
            }
        }
    }

    /// Lays on the top layer what coats that let see what is under them came to, resolved at 8×8
    /// samples within `lim` of `rect`, which is that of the layer: to each pixel, the sum over its
    /// samples of what was added, kept and owed (see `tape::Veil`).
    pub(crate) fn composite_veils(&mut self, rect: IRect, lim: IRect, veils: &[[f32; 12]]) {
        self.settle();
        let layer = self.layers.last_mut().unwrap();
        debug_assert_eq!(layer.rect, rect);
        let w = layer.w;
        let across = (lim.x0 - rect.x0) as usize..(lim.x1 - rect.x0) as usize;
        for r in (lim.y0 - rect.y0) as usize..(lim.y1 - rect.y0) as usize {
            let at = r * w + across.start..r * w + across.end;
            let veils = &veils[at.clone()];
            for (d, v) in layer.px[at.start * 4..at.end * 4].chunks_exact_mut(4).zip(veils) {
                let reached = v[3] + v[7];
                if reached > 0.0 {
                    // What no coat reached stays as it was.
                    let rest = (1.0 - reached).max(0.0);
                    let a = d[3];
                    for j in 0..3 {
                        d[j] = d[j] * (rest + v[4 + j]) + a * v[8 + j] + v[j];
                    }
                    d[3] = a * (rest + v[7]) + v[3];
                }
            }
            if let Some(ga) = layer.ga.as_mut() {
                for (g, v) in ga[at].iter_mut().zip(veils) {
                    let reached = v[3] + v[7];
                    if reached > 0.0 {
                        *g = *g * ((1.0 - reached).max(0.0) + v[7]) + v[3];
                    }
                }
            }
        }
    }

    /// Lays on the top layer what the coats of a chain came to over the samples they reached,
    /// within `lim` of `rect`, which is that of the layer (see [`Grounds`]): the rest of each pixel
    /// stays as it was.
    pub(crate) fn composite_grounds(&mut self, rect: IRect, lim: IRect, sums: &[[f32; 8]]) {
        self.settle();
        let layer = self.layers.last_mut().unwrap();
        debug_assert_eq!(layer.rect, rect);
        let w = layer.w;
        let across = (lim.x0 - rect.x0) as usize..(lim.x1 - rect.x0) as usize;
        for r in (lim.y0 - rect.y0) as usize..(lim.y1 - rect.y0) as usize {
            let at = r * w + across.start..r * w + across.end;
            let sums = &sums[at.clone()];
            for (d, s) in layer.px[at.start * 4..at.end * 4].chunks_exact_mut(4).zip(sums) {
                if s[4] > 0.0 {
                    let rest = (1.0 - s[4]).max(0.0);
                    for j in 0..4 {
                        d[j] = d[j] * rest + s[j];
                    }
                }
            }
            if let Some(ga) = layer.ga.as_mut() {
                for (g, s) in ga[at].iter_mut().zip(sums) {
                    if s[4] > 0.0 {
                        *g = *g * ((1.0 - s[4]).max(0.0) + s[5]) + s[6];
                    }
                }
            }
        }
    }

    #[inline]
    pub fn top(&self) -> &Layer {
        self.layers.last().unwrap()
    }

    /// The device rectangle paint can currently reach.
    #[inline]
    pub fn rect(&self) -> IRect {
        match &self.tape {
            Some(t) => t.rect(),
            None => self.top().rect,
        }
    }

    /// Whether paint goes into a knockout group, where the shape of what is painted matters as
    /// much as its colour.
    pub fn in_knockout(&self) -> bool {
        match &self.tape {
            Some(t) => t.in_knockout(),
            None => self.top().knockout,
        }
    }

    /// Paints, through the clip, letters whose shape is still to be worked out: a canvas that
    /// records leaves that for when it is played.
    pub fn fill_later(&mut self, later: h1_core::later::Later, clip: &Clip, p: &Paint<'_>) {
        match &mut self.tape {
            Some(t) => t.later(later, clip, p),
            None => {
                if let Some(mut s) = later.make(&mut h1_core::raster::Raster::new()) {
                    s.lone = true;
                    self.fill_mask(Mask::Shape(s), clip, p);
                }
            }
        }
    }

    /// Paints a mask through the clip.
    pub fn fill_mask(&mut self, m: Mask, clip: &Clip, p: &Paint<'_>) {
        let m = match m {
            // Paint that can wait does, on a canvas that puts it off: neither a colour for each
            // pixel nor one that goes through a soft mask has to do with the edges of other
            // shapes, and what is painted of them later is what [`Canvas::fill`] paints now.
            Mask::Cov(c) | Mask::Lone(c) if self.puts_off(p) => {
                let lim = self.rect().intersect(&clip.rect);
                if !lim.is_empty() && !c.is_empty() {
                    let c = match self.resolve_clip(clip, lim) {
                        None => c,
                        Some(through) => Cov::intersect_exact(&c, &through),
                    };
                    self.put_off(Arc::new(c), lim, p);
                }
                return;
            }
            m => m,
        };
        match (&mut self.tape, m) {
            (Some(t), Mask::Cov(c) | Mask::Lone(c)) => t.fill(Arc::new(c), clip, p),
            (Some(t), Mask::Shape(s)) => t.shape(s, clip, p),
            (None, Mask::Cov(c)) => self.fill_seamed(&c, clip, p),
            (None, Mask::Lone(c)) => self.fill(&c, clip, p),
            (None, Mask::Shape(s)) => {
                let b = s.bounds();
                let c = s.rows(&mut h1_core::raster::Scratch::default(), b.y0, b.y1);
                if s.lone { self.fill(&c, clip, p) } else { self.fill_seamed(&c, clip, p) }
            }
        }
    }

    /// [`Canvas::fill`] of a shape that may have a border in common with others, on a canvas that
    /// paints at once: what a tape does band by band (see [`Canvas::fill_beside`]).
    fn fill_seamed(&mut self, cov: &Cov, clip: &Clip, p: &Paint<'_>) {
        self.settle();
        debug_assert!(self.tape.is_none());
        if cov.is_empty() || p.alpha <= 0.0 && !self.top().knockout {
            return;
        }
        let top = self.top().rect;
        let lim = top.intersect(&clip.rect);
        if lim.is_empty() {
            return;
        }
        let resolved = self.resolve_clip(clip, lim);
        let mut seams = self.seams.take().unwrap_or_default();
        let on = (self.layers.len(), top);
        if self.seams_on != on {
            self.seams_on = on;
            seams.begin(top);
        }
        let bounds = IRect { x0: lim.x0, y0: cov.y0, x1: lim.x1, y1: cov.y1() };
        self.fill_beside(cov, clip.rect, resolved.as_deref(), p, &mut seams, bounds);
        self.seams = Some(seams);
    }

    /// Forgets the edges of the shapes painted so far: the layer painted on is another.
    #[inline]
    fn part_seams(&mut self) {
        if let Some(s) = &mut self.seams {
            s.renew();
        }
    }

    /// Paints a fill and the stroke of the same path as the one object they are (ISO 32000-2,
    /// 11.7.4.4): under the stroke only the stroke shows, over what was there before, however
    /// much it lets through. Both of plain colour, laid the usual way and with no soft mask: then
    /// laying the two one after the other gives just that if the fill is first made thinner
    /// under the stroke (see [`Cov::under_rows`]), and no group is needed.
    pub fn fill_both(&mut self, fill: Mask, stroke: Mask, clip: &Clip, pf: &Paint<'_>, ps: &Paint<'_>) {
        if fill.is_empty() {
            return self.fill_mask(stroke, clip, ps);
        }
        if stroke.is_empty() {
            return self.fill_mask(fill, clip, pf);
        }
        let cov = |m: Mask| match m {
            Mask::Cov(c) | Mask::Lone(c) => c,
            Mask::Shape(s) => {
                let b = s.bounds();
                s.rows(&mut h1_core::raster::Scratch::default(), b.y0, b.y1)
            }
        };
        let (under, over) = match (fill, stroke) {
            (Mask::Shape(f), Mask::Shape(s)) if self.tape.is_some() => return self.tape.as_mut().unwrap().both(f, s, clip, pf, ps),
            (f, s) => (cov(f), cov(s)),
        };
        self.fill_covs(Some(under), Some(over), clip, pf, ps);
    }

    /// [`Canvas::fill_both`] with the coverage of each, if it has any.
    pub fn fill_covs(&mut self, under: Option<Cov>, over: Option<Cov>, clip: &Clip, pf: &Paint<'_>, ps: &Paint<'_>) {
        match (under, over) {
            (Some(f), Some(s)) => {
                let f = Cov::under_rows(&f, &s, ps.alpha.clamp(0.0, 1.0), f.y0, f.y1());
                self.fill(&f, clip, pf);
                self.fill(&s, clip, ps);
            }
            (Some(f), None) => self.fill(&f, clip, pf),
            (None, Some(s)) => self.fill(&s, clip, ps),
            (None, None) => {}
        }
    }

    /// [`Canvas::fill_covs`] with an already evaluated clip coverage mask.
    pub(crate) fn fill_covs_with_cov(&mut self, under: Option<Cov>, over: Option<Cov>, clip_rect: IRect, clip_cov: Option<&Cov>, pf: &Paint<'_>, ps: &Paint<'_>) {
        match (under, over) {
            (Some(f), Some(s)) => {
                let f = Cov::under_rows(&f, &s, ps.alpha.clamp(0.0, 1.0), f.y0, f.y1());
                self.fill_with_cov(&f, clip_rect, clip_cov, pf);
                self.fill_with_cov(&s, clip_rect, clip_cov, ps);
            }
            (Some(f), None) => self.fill_with_cov(&f, clip_rect, clip_cov, pf),
            (None, Some(s)) => self.fill_with_cov(&s, clip_rect, clip_cov, ps),
            (None, None) => {}
        }
    }

    /// Paints `cov` (already limited to `clip.rect`) through the clip.
    pub fn fill(&mut self, cov: &Cov, clip: &Clip, p: &Paint<'_>) {
        self.settle();
        if let Some(t) = &mut self.tape {
            t.fill(Arc::new(cov.clone()), clip, p);
            return;
        }
        if cov.is_empty() || p.alpha <= 0.0 && !self.top().knockout {
            return;
        }
        let lim = self.top().rect.intersect(&clip.rect);
        if lim.is_empty() {
            return;
        }
        let resolved = self.resolve_clip(clip, lim);
        self.fill_with_cov(cov, clip.rect, resolved.as_deref(), p);
    }

    /// Paints `cov` through a clip whose coverage mask has already been evaluated.
    pub(crate) fn fill_with_cov(&mut self, cov: &Cov, clip_rect: IRect, clip_cov: Option<&Cov>, p: &Paint<'_>) {
        self.settle();
        if cov.is_empty() || p.alpha <= 0.0 && !self.top().knockout {
            return;
        }
        let Canvas { layers, scratch, probe, behind, rest, .. } = self;
        let layer = layers.last_mut().unwrap();
        let lim = layer.rect.intersect(&clip_rect);
        let y0 = cov.y0.max(lim.y0);
        let y1 = cov.y1().min(lim.y1);
        let fast = p.blend == Blend::Normal
            && p.smask.is_none()
            && !layer.knockout
            && layer.ga.is_none()
            && matches!(p.src, Source::Solid(_));
        // The same, of a colour for each pixel.
        let each = match p.src {
            Source::Shader(sh) if p.blend == Blend::Normal && p.smask.is_none() && !layer.knockout && layer.ga.is_none() => Some(&**sh),
            _ => None,
        };
        let covers = p.alpha >= 1.0 && p.blend == Blend::Normal && p.smask.is_none() && !layer.knockout && matches!(p.src, Source::Solid(_));
        // Paint this faint leaves no edge worth the name.
        let mut watch = if p.alpha >= 0.1 { probe.as_mut() } else { None };
        let rgb = match p.src {
            Source::Solid(c) => c,
            _ => [0.0; 3],
        };
        // A colour for each pixel takes its time to make, and the rows ask nothing of each other.
        if let Some(sh) = each
            && behind.is_none()
            && watch.is_none()
            && rows_abreast(layer, lim, y0..y1, cov, clip_cov, sh, p.alpha)
        {
            return;
        }
        let mut tmp: Vec<f32> = Vec::new();
        debug_assert!(behind.is_none() || fast);
        for y in y0..y1 {
            let mut open = match behind.as_mut() {
                Some(b) => {
                    let row = &mut b.open[(y - b.y0) as usize];
                    if row.is_empty() {
                        continue;
                    }
                    Some((row, &mut b.left))
                }
                None => None,
            };
            let runs = cov.row(y);
            if runs.is_empty() {
                continue;
            }
            let layer = &mut *layer;
            let scratch = &mut *scratch;
            let mut probe = if watched(y) { watch.as_deref_mut() } else { None };
            let mut emit = |x0: i32, x1: i32, s: Span<'_>| {
                // Clip horizontally to the layer and the clip rectangle.
                let (cx0, cx1) = (x0.max(lim.x0), x1.min(lim.x1));
                if cx0 >= cx1 {
                    return;
                }
                let s = match s {
                    Span::Solid => Span::Solid,
                    Span::Aa(v) => Span::Aa(&v[(cx0 - x0) as usize..(cx1 - x0) as usize]),
                };
                if let Some((row, left)) = &mut open {
                    // The stretch before may have been all that was left of the row.
                    if !row.is_empty() {
                        span_behind(layer, row, y, cx0, cx1, s, rgb, p.alpha, probe.as_deref_mut());
                        **left -= row.is_empty() as usize;
                    }
                    return;
                }
                if let Some(rest) = rest.as_mut() {
                    match s {
                        Span::Solid if rest.solid(layer, y, cx0, cx1) => return,
                        Span::Solid => {}
                        Span::Aa(_) => rest.reach(layer, y, cx0, cx1),
                    }
                }
                if let Some(pr) = &mut probe {
                    pr.note(y, cx0, cx1, &s, covers);
                }
                if fast {
                    span_solid_normal(layer, y, cx0, cx1, s, rgb, p.alpha);
                } else if let Some(sh) = each {
                    span_shader_normal(layer, scratch, y, cx0, cx1, s, sh, p.alpha, y1);
                } else {
                    span_general(layer, scratch, y, cx0, cx1, s, p);
                }
            };
            let rb = clip_cov.map(|c| c.row(y));
            if rb.is_none_or(|rb| within(runs, rb)) {
                for r in runs {
                    emit(r.x0, r.x1, cov.span(r));
                }
            } else if let (Some(c), Some(rb)) = (clip_cov, rb)
                && !rb.is_empty()
            {
                Cov::intersect_row(cov, runs, c, rb, &mut tmp, &mut emit);
            }
        }
    }

    /// [`Canvas::fill_with_cov`] of a shape, given the pixels it can touch, that may have a border
    /// in common with others: `seams` holds their edges.
    pub(crate) fn fill_beside(&mut self, cov: &Cov, clip_rect: IRect, clip_cov: Option<&Cov>, p: &Paint<'_>, seams: &mut Seams, bounds: IRect) {
        self.settle();
        debug_assert!(self.tape.is_none());
        // Only the edges of the shape count: those of the clip are the same for all that is inside.
        let plain = p.blend == Blend::Normal && p.smask.is_none() && !cov.is_solid();
        let top = self.top();
        let rgb = match p.src {
            Source::Solid(c) if plain && p.alpha > 0.0 && !top.knockout && top.ga.is_none() => c,
            _ => return self.fill_with_cov(cov, clip_rect, clip_cov, p),
        };
        let Canvas { layers, probe, behind, rest, .. } = self;
        let layer = layers.last_mut().unwrap();
        let lim = layer.rect.intersect(&clip_rect);
        let covers = p.alpha >= 1.0;
        // Paint this faint leaves no edge worth the name.
        let mut watch = if p.alpha >= 0.1 { probe.as_mut() } else { None };
        let mut tmp: Vec<f32> = Vec::new();
        let coat = seams.coat(rgb, p.alpha);
        for y in cov.y0.max(lim.y0)..cov.y1().min(lim.y1) {
            let mut open = match behind.as_mut() {
                Some(b) => Some((&mut b.open[(y - b.y0) as usize], &mut b.left)),
                None => None,
            };
            if open.as_ref().is_some_and(|(row, _)| row.is_empty()) {
                continue;
            }
            let mut probe = if watched(y) { watch.as_deref_mut() } else { None };
            let coat = coat.on(y, bounds);
            // Where the last stretch that is covered whole ends.
            let mut whole = i32::MIN;
            let mut emit = |x0: i32, x1: i32, s: Span<'_>| {
                let (cx0, cx1) = (x0.max(lim.x0), x1.min(lim.x1));
                if cx0 >= cx1 {
                    return;
                }
                let Span::Aa(v) = s else {
                    whole = cx1;
                    if let Some((row, left)) = &mut open {
                        if !row.is_empty() {
                            span_behind(layer, row, y, cx0, cx1, s, rgb, p.alpha, probe.as_deref_mut());
                            **left -= row.is_empty() as usize;
                        }
                        return;
                    }
                    if let Some(rest) = rest.as_mut()
                        && rest.solid(layer, y, cx0, cx1)
                    {
                        return;
                    }
                    if let Some(pr) = &mut probe {
                        pr.note(y, cx0, cx1, &s, covers);
                    }
                    return span_solid_normal(layer, y, cx0, cx1, s, rgb, p.alpha);
                };
                if let Some(rest) = rest.as_mut() {
                    rest.reach(layer, y, cx0, cx1);
                }
                // What lies outside the clip is not known.
                let before = if whole == cx0 { Some(1.0) } else { (cx0 > lim.x0).then_some(0.0) };
                let e = Edge { y, x0: cx0, cov: &v[(cx0 - x0) as usize..(cx1 - x0) as usize], before, coat };
                let o = layer.offset(cx0, y);
                let px = &mut layer.px[o..o + e.cov.len() * 4];
                let Some((row, _)) = &open else {
                    return Probe::lay::<false>(probe.as_deref_mut(), seams, &e, 0, e.cov.len(), px, covers);
                };
                for &(a, b) in &row[row.partition_point(|iv| iv.1 <= cx0)..] {
                    if a >= cx1 {
                        break;
                    }
                    let (a, b) = ((a.max(cx0) - cx0) as usize, (b.min(cx1) - cx0) as usize);
                    Probe::lay::<true>(probe.as_deref_mut(), seams, &e, a, b, &mut px[a * 4..b * 4], false);
                }
            };
            let runs = cov.row(y);
            match clip_cov {
                None => runs.iter().for_each(|r| emit(r.x0, r.x1, cov.span(r))),
                Some(c) if within(runs, c.row(y)) => runs.iter().for_each(|r| emit(r.x0, r.x1, cov.span(r))),
                Some(c) if !runs.is_empty() && !c.row(y).is_empty() => Cov::intersect_row(cov, runs, c, c.row(y), &mut tmp, &mut emit),
                Some(_) => {}
            }
        }
    }

    /// Paints the whole clip region.
    pub fn fill_clip(&mut self, clip: &Clip, p: &Paint<'_>) {
        if let Some(t) = &mut self.tape {
            t.area(clip, p);
            return;
        }
        let lim = self.rect().intersect(&clip.rect);
        if lim.is_empty() {
            return;
        }
        // Paint that can wait does, on a canvas that puts it off: laid the usual way on a bottom
        // layer, which is what there is while this holds, it is painted later as it would be now.
        if self.puts_off(p) {
            let cov = self.resolve_clip(clip, lim).unwrap_or_else(|| Arc::new(Cov::rect(lim)));
            return self.put_off(cov, lim, p);
        }
        self.settle();
        match self.resolve_clip(clip, lim) {
            None => {
                let c = Cov::rect(lim);
                self.fill_with_cov(&c, lim, None, p);
            }
            Some(c) => self.fill_with_cov(&c, lim, None, p),
        }
    }

    /// Paints the whole clip region using an already evaluated clip coverage mask.
    pub(crate) fn fill_clip_with_cov(&mut self, clip_rect: IRect, clip_cov: Option<&Cov>, p: &Paint<'_>) {
        let lim = self.rect().intersect(&clip_rect);
        if lim.is_empty() {
            return;
        }
        match clip_cov {
            None => {
                let c = Cov::rect(lim);
                self.fill_with_cov(&c, lim, None, p);
            }
            Some(c) => self.fill_with_cov(c, lim, None, p),
        }
    }

    /// Starts a transparency group covering `rect` (clamped to the current
    /// layer). `track_alpha` asks for the group's own alpha to be kept, which
    /// a non-isolated group needs unless it is composited back with plain
    /// Normal blending.
    pub fn push_group(&mut self, rect: IRect, isolated: bool, knockout: bool, track_alpha: bool) {
        if let Some(t) = &mut self.tape {
            t.push(rect, isolated, knockout, track_alpha);
            return;
        }
        self.settle();
        self.part_seams();
        let parent = self.layers.last().unwrap();
        let rect = rect.intersect(&parent.rect);
        let rect = if rect.is_empty() { IRect { x0: parent.rect.x0, y0: parent.rect.y0, x1: parent.rect.x0, y1: parent.rect.y0 } } else { rect };
        let mut l = Layer::new(rect);
        // What a group inside a knockout group sees behind it is what that group began with, and
        // not what was painted in it since: nothing at all, when that group is isolated.
        let isolated = isolated || (parent.knockout && parent.backdrop.is_none());
        let behind = if parent.knockout { parent.backdrop.as_ref().unwrap_or(&parent.px) } else { &parent.px };
        l.isolated = isolated;
        l.knockout = knockout;
        if !isolated {
            let w = l.w;
            for y in rect.y0..rect.y1 {
                let so = parent.offset(rect.x0, y);
                let d = l.offset(rect.x0, y);
                l.px[d..d + w * 4].copy_from_slice(&behind[so..so + w * 4]);
            }
            // A parent that keeps its own alpha needs the child's exactly: guessing it from the
            // coverage would turn an empty group under a soft mask into paint. A knockout parent
            // needs it too, to put the child in the place of what it painted before.
            if track_alpha || parent.ga.is_some() || parent.knockout {
                l.ga = Some(vec![0.0; l.w * rect.height().max(0) as usize]);
            }
            if knockout {
                l.backdrop = Some(l.px.clone());
            }
        }
        self.layers.push(l);
    }

    /// Removes the top layer without compositing it.
    pub fn pop_layer(&mut self) -> Layer {
        self.settle();
        debug_assert!(self.layers.len() > 1);
        self.layers.pop().unwrap()
    }

    /// Ends the group started by [`Canvas::push_group`] and composites it
    /// into the layer below.
    pub fn pop_group(&mut self, clip: &Clip, alpha: f32, blend: Blend, smask: Option<&Arc<SoftMask>>) {
        if let Some(t) = &mut self.tape {
            t.pop(clip, alpha, blend, smask);
            return;
        }
        if self.layers.len() < 2 {
            return;
        }
        self.part_seams();
        let child = self.layers.pop().unwrap();
        self.draw_layer(&child, clip, alpha, blend, smask.map(|m| &**m));
    }

    /// [`Canvas::pop_group`] with an already evaluated clip coverage mask.
    pub(crate) fn pop_group_with_cov(&mut self, clip_rect: IRect, clip_cov: Option<&Cov>, alpha: f32, blend: Blend, smask: Option<&Arc<SoftMask>>) {
        if self.layers.len() < 2 {
            return;
        }
        let child = self.layers.pop().unwrap();
        self.draw_layer_with_cov(&child, clip_rect, clip_cov, alpha, blend, smask.map(|m| &**m));
    }

    /// Composites `child` (at its own position) into the top layer.
    pub fn draw_layer(&mut self, child: &Layer, clip: &Clip, alpha: f32, blend: Blend, smask: Option<&SoftMask>) {
        self.settle();
        let lim = child.rect.intersect(&clip.rect).intersect(&self.layers.last().unwrap().rect);
        if lim.is_empty() {
            return;
        }
        let resolved = self.resolve_clip(clip, lim);
        self.draw_layer_with_cov(child, clip.rect, resolved.as_deref(), alpha, blend, smask);
    }

    fn draw_layer_with_cov(&mut self, child: &Layer, clip_rect: IRect, clip_cov: Option<&Cov>, alpha: f32, blend: Blend, smask: Option<&SoftMask>) {
        self.settle();
        let Canvas { layers, scratch, .. } = self;
        let parent = layers.last_mut().unwrap();
        let lim = child.rect.intersect(&clip_rect).intersect(&parent.rect);
        if lim.is_empty() {
            return;
        }
        let n = lim.width() as usize;
        for y in lim.y0..lim.y1 {
            // Coverage of the row: clip × opacity × soft mask.
            let cov = &mut scratch.cov;
            cov.clear();
            cov.resize(n, 0.0);
            match clip_cov {
                None => cov.fill(1.0),
                Some(c) => {
                    for r in c.row(y) {
                        let (a, b) = (r.x0.max(lim.x0), r.x1.min(lim.x1));
                        if a >= b {
                            continue;
                        }
                        let dst = &mut cov[(a - lim.x0) as usize..(b - lim.x0) as usize];
                        match c.span(r) {
                            Span::Solid => dst.fill(1.0),
                            Span::Aa(v) => dst.copy_from_slice(&v[(a - r.x0) as usize..(b - r.x0) as usize]),
                        }
                    }
                }
            }
            let shape = &mut scratch.shape;
            if parent.knockout {
                shape.clear();
                shape.extend_from_slice(cov);
            }
            if alpha != 1.0 {
                for v in cov.iter_mut() {
                    *v *= alpha;
                }
            }
            if let Some(m) = smask {
                m.mul_row(y, lim.x0, cov);
            }
            let so = child.offset(lim.x0, y);
            let src = &child.px[so..so + n * 4];
            let po = parent.offset(lim.x0, y);
            let gao = (y - parent.rect.y0) as usize * parent.w + (lim.x0 - parent.rect.x0) as usize;
            let cgo = (y - child.rect.y0) as usize * child.w + (lim.x0 - child.rect.x0) as usize;

            if child.isolated || child.ga.is_some() {
                for i in 0..n {
                    let a = cov[i];
                    let s = &src[i * 4..i * 4 + 4];
                    // Group colour (straight) and alpha.
                    let (c, ag) = if child.isolated {
                        if s[3] <= 0.0 {
                            if !parent.knockout {
                                continue;
                            }
                            ([0.0; 3], 0.0)
                        } else {
                            ([s[0] / s[3], s[1] / s[3], s[2] / s[3]], s[3])
                        }
                    } else {
                        // Remove the backdrop's contribution (ISO 32000-1, 11.4.8).
                        let ag = child.ga.as_ref().unwrap()[cgo + i];
                        if ag <= 0.0 {
                            if !parent.knockout {
                                continue;
                            }
                            ([0.0; 3], 0.0)
                        } else {
                            // The backdrop the child began with.
                            let behind = if parent.knockout { parent.backdrop.as_ref().unwrap_or(&parent.px) } else { &parent.px };
                            let p = &behind[po + i * 4..po + i * 4 + 4];
                            let a0 = p[3];
                            let c0 = if a0 > 0.0 { [p[0] / a0, p[1] / a0, p[2] / a0] } else { [0.0; 3] };
                            let an = s[3].max(1e-6);
                            let k = a0 / ag - a0;
                            let mut c = [0.0f32; 3];
                            for j in 0..3 {
                                let cn = s[j] / an;
                                c[j] = (cn + (cn - c0[j]) * k).clamp(0.0, 1.0);
                            }
                            (c, ag)
                        }
                    };
                    let d = &mut parent.px[po + i * 4..po + i * 4 + 4];
                    let ga = parent.ga.as_mut().map(|g| &mut g[gao + i]);
                    if parent.knockout {
                        let bd = parent.backdrop.as_ref().map(|b| [b[po + i * 4], b[po + i * 4 + 1], b[po + i * 4 + 2], b[po + i * 4 + 3]]);
                        let sh = if ag > 0.0 { shape[i] } else { 0.0 };
                        knockout_px(d, ga, bd, c, ag * a / shape[i].max(1e-6), sh, blend);
                    } else {
                        blend_px(d, ga, c, ag * a, blend);
                    }
                }
            } else {
                // Non-isolated, Normal: the layer already holds backdrop and
                // group together, so the result is a plain interpolation.
                let d = &mut parent.px[po..po + n * 4];
                for i in 0..n {
                    let a = cov[i];
                    if a <= 0.0 {
                        continue;
                    }
                    for j in 0..4 {
                        let k = i * 4 + j;
                        d[k] += (src[k] - d[k]) * a;
                    }
                }
                if let Some(g) = parent.ga.as_mut() {
                    // Without the child's own alpha the best estimate is the
                    // change in the parent's alpha; opaque backdrops leave it.
                    for i in 0..n {
                        let a = cov[i];
                        if a > 0.0 {
                            let v = &mut g[gao + i];
                            *v = *v + a - *v * a;
                        }
                    }
                }
            }
        }
    }

    /// The page as 8-bit RGB, each pixel the mean of `k × k` of the canvas, and what its tape has
    /// to tell.
    pub fn into_rgb8_of(self, k: usize) -> Painted {
        self.into_rgb8_as(k)
    }

    /// [`Canvas::into_rgb8_of`], with the page on the paper that is asked for.
    pub fn into_rgb8_as<P: Paper>(mut self, k: usize) -> Painted<P> {
        self.settle();
        match self.tape.take() {
            Some(t) => t.finish_as(k),
            None => Painted { rgb: P::whole(self.into_rgb8()), met: 0, work: 0, late: false },
        }
    }

    /// The page as 8-bit RGB.
    pub fn into_rgb8(mut self) -> Vec<u8> {
        self.settle();
        if let Some(t) = self.tape.take() {
            return t.finish();
        }
        let base = &self.layers[0];
        let mut out = vec![0u8; base.px.len() / 4 * 3];
        rgb8(&base.px, &mut out);
        out
    }
}

/// Whether the runs `clip` of a row of a clip let through whole all that the runs `shape` of a
/// shape cover of it: they lie in one stretch of the clip that is solid. Laid through such a clip
/// the row is what it is under none, run for run (see [`Cov::intersect_row`]).
#[inline]
fn within(shape: &[Run], clip: &[Run]) -> bool {
    let (Some(first), Some(last)) = (shape.first(), shape.last()) else { return false };
    let at = clip.partition_point(|q| q.x1 <= first.x0);
    clip.get(at).is_some_and(|q| q.a == SOLID && q.x0 <= first.x0 && last.x1 <= q.x1)
}

#[inline]
pub fn to8(v: f32) -> u8 {
    (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

/// Premultiplied RGBA to 8-bit RGB, over white paper.
pub fn rgb8(px: &[f32], out: &mut [u8]) {
    h1_core::simd::rgba_to_rgb8(px, out);
}

/// Normal blending of a constant colour: the hot path.
#[inline(always)]
fn span_solid_normal(layer: &mut Layer, y: i32, x0: i32, x1: i32, s: Span<'_>, rgb: [f32; 3], alpha: f32) {
    let o = layer.offset(x0, y);
    let n = (x1 - x0) as usize;
    let d = &mut layer.px[o..o + n * 4];
    let src = [rgb[0], rgb[1], rgb[2], 1.0];
    match s {
        Span::Solid if alpha >= 1.0 => {
            for p in d.chunks_exact_mut(4) {
                p.copy_from_slice(&src);
            }
        }
        Span::Solid => {
            let k = 1.0 - alpha;
            let sa = [src[0] * alpha, src[1] * alpha, src[2] * alpha, alpha];
            for p in d.chunks_exact_mut(4) {
                for j in 0..4 {
                    p[j] = p[j] * k + sa[j];
                }
            }
        }
        Span::Aa(v) => {
            for (p, &c) in d.chunks_exact_mut(4).zip(v) {
                let a = c * alpha;
                let k = 1.0 - a;
                for j in 0..4 {
                    p[j] = p[j] * k + src[j] * a;
                }
            }
        }
    }
}

/// Normal blending of a colour for each pixel, with nothing else to it: what [`span_general`] does
/// there, value for value, without going one pixel at a time through all that it can do. Rows as
/// far as `until` come after this one.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn span_shader_normal(layer: &mut Layer, sc: &mut Scratch, y: i32, x0: i32, x1: i32, s: Span<'_>, sh: &dyn Shader, alpha: f32, until: i32) {
    let n = (x1 - x0) as usize;
    let o = layer.offset(x0, y);
    let cov = match s {
        Span::Solid => None,
        Span::Aa(v) => Some(v),
    };
    let dst = &mut layer.px[o..o + n * 4];
    if sh.show(y, x0, n, until, &mut |src| h1_core::simd::over(dst, src, alpha, cov)) {
        return;
    }
    sc.src.clear();
    sc.src.resize(n * 4, 0.0);
    sh.row(y, x0, &mut sc.src);
    h1_core::simd::over(dst, &sc.src, alpha, cov);
}

/// Rows `ys` of a fill with a colour for each pixel, shared out among the threads, each row left
/// as [`span_shader_normal`] leaves it. Says whether it painted them: it does not where they are
/// too few for the sharing to save anything.
fn rows_abreast(layer: &mut Layer, lim: IRect, ys: std::ops::Range<i32>, cov: &Cov, clip_cov: Option<&Cov>, sh: &dyn Shader, alpha: f32) -> bool {
    let wide = lim.width().max(1) as usize;
    let most = (BAND_VALUES as usize / (4 * wide)).max(1);
    let parts = ((ys.end - ys.start).max(0) as usize).div_ceil(most);
    if parts < PARTS_WORTH || pool().threads() < 2 {
        return false;
    }
    let (lw, rect) = (layer.w, layer.rect);
    let shared = SharedMut::new(&mut layer.px[..]);
    pool().run(parts, |i| {
        let a = ys.start + (i * most) as i32;
        let b = (a + most as i32).min(ys.end);
        // SAFETY: the parts are disjoint ranges of rows, and each writes to its own rows only.
        let px = unsafe { shared.get() };
        let mut tmp: Vec<f32> = Vec::new();
        let mut made: Vec<f32> = Vec::new();
        for y in a..b {
            let runs = cov.row(y);
            if runs.is_empty() {
                continue;
            }
            let mut emit = |x0: i32, x1: i32, s: Span<'_>| {
                let (cx0, cx1) = (x0.max(lim.x0), x1.min(lim.x1));
                if cx0 >= cx1 {
                    return;
                }
                let s = match s {
                    Span::Solid => None,
                    Span::Aa(v) => Some(&v[(cx0 - x0) as usize..(cx1 - x0) as usize]),
                };
                let n = (cx1 - cx0) as usize;
                let o = ((y - rect.y0) as usize * lw + (cx0 - rect.x0) as usize) * 4;
                let dst = &mut px[o..o + n * 4];
                if sh.show(y, cx0, n, b, &mut |src| h1_core::simd::over(dst, src, alpha, s)) {
                    return;
                }
                made.clear();
                made.resize(n * 4, 0.0);
                sh.row(y, cx0, &mut made);
                h1_core::simd::over(dst, &made, alpha, s);
            };
            match clip_cov {
                None => {
                    for r in runs {
                        emit(r.x0, r.x1, cov.span(r));
                    }
                }
                Some(c) => {
                    let rb = c.row(y);
                    if !rb.is_empty() {
                        Cov::intersect_row(cov, runs, c, rb, &mut tmp, &mut emit);
                    }
                }
            }
        }
    });
    true
}

/// Lays a span behind what the layer holds, in the stretches of the row still `open`, and takes
/// out of them what it leaves opaque.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn span_behind(layer: &mut Layer, open: &mut Vec<(i32, i32)>, y: i32, x0: i32, x1: i32, s: Span<'_>, rgb: [f32; 3], alpha: f32, mut probe: Option<&mut Probe>) {
    let src = [rgb[0], rgb[1], rgb[2], 1.0];
    let shuts = matches!(s, Span::Solid) && alpha >= 1.0;
    let mut i = open.partition_point(|iv| iv.1 <= x0);
    while i < open.len() && open[i].0 < x1 {
        let (a, b) = open[i];
        let (p, q) = (a.max(x0), b.min(x1));
        let o = layer.offset(p, y);
        let d = &mut layer.px[o..o + (q - p) as usize * 4];
        match s {
            Span::Solid => {
                for px in d.chunks_exact_mut(4) {
                    let k = (1.0 - px[3]) * alpha;
                    for j in 0..4 {
                        px[j] += src[j] * k;
                    }
                }
                if let Some(pr) = probe.as_deref_mut() {
                    pr.note(y, p, q, &Span::Solid, shuts);
                }
            }
            Span::Aa(v) => {
                let v = &v[(p - x0) as usize..(q - x0) as usize];
                for (px, &c) in d.chunks_exact_mut(4).zip(v) {
                    let k = (1.0 - px[3]) * c * alpha;
                    for j in 0..4 {
                        px[j] += src[j] * k;
                    }
                }
                if let Some(pr) = probe.as_deref_mut() {
                    pr.note(y, p, q, &Span::Aa(v), false);
                }
            }
        }
        if !shuts {
            i += 1;
        } else if a < p && q < b {
            open[i].1 = p;
            open.insert(i + 1, (q, b));
            i += 2;
        } else if a < p {
            open[i].1 = p;
            i += 1;
        } else if q < b {
            open[i].0 = q;
            i += 1;
        } else {
            open.remove(i);
        }
    }
}

/// Lays dabs on a layer that holds all their pixels.
pub(crate) fn dabs(layer: &mut Layer, dabs: &[Dab]) {
    let (x0, y0, w) = (layer.rect.x0, layer.rect.y0, layer.w);
    for d in dabs {
        let o = ((d.y - y0) as usize * w + (d.x - x0) as usize) * 4;
        let Some(p) = layer.px.get_mut(o..o + 4) else { continue };
        let k = 1.0 - d.a;
        p[0] = p[0] * k + d.ink[0];
        p[1] = p[1] * k + d.ink[1];
        p[2] = p[2] * k + d.ink[2];
        p[3] = p[3] * k + d.a;
    }
}

/// Lays dabs on a layer, the page or a group that is not a knockout group, with the blend mode
/// `blend`: those on its pixels.
pub(crate) fn dabs_in(layer: &mut Layer, dabs: &[Dab], blend: Blend) {
    let r = layer.rect;
    let w = layer.w;
    let Layer { px, ga, .. } = layer;
    for d in dabs {
        if d.x < r.x0 || d.x >= r.x1 || d.y < r.y0 || d.y >= r.y1 {
            continue;
        }
        let at = (d.y - r.y0) as usize * w + (d.x - r.x0) as usize;
        let Some(p) = px.get_mut(at * 4..at * 4 + 4) else { continue };
        let own = ga.as_mut().and_then(|g| g.get_mut(at));
        if blend == Blend::Normal {
            let k = 1.0 - d.a;
            p[0] = p[0] * k + d.ink[0];
            p[1] = p[1] * k + d.ink[1];
            p[2] = p[2] * k + d.ink[2];
            p[3] = p[3] * k + d.a;
            if let Some(g) = own {
                *g = *g * k + d.a;
            }
        } else if d.a > 0.0 {
            let c = [(d.ink[0] / d.a).min(1.0), (d.ink[1] / d.a).min(1.0), (d.ink[2] / d.a).min(1.0)];
            blend_px(p, own, c, d.a, blend);
        }
    }
}

/// One coat of a solid colour over all that a clip lets through.
#[derive(Clone, Copy)]
pub(crate) struct Coat {
    pub rgb: [f32; 3],
    pub alpha: f32,
    pub blend: Blend,
}

impl Coat {
    /// Whether nothing of what is under it shows, whatever that is.
    #[inline]
    pub(crate) fn hides(&self) -> bool {
        self.alpha >= 1.0 && self.blend == Blend::Normal
    }

    /// Laid over `d`, premultiplied, where it covers the whole of it.
    #[inline]
    pub(crate) fn over(&self, d: &mut [f32; 4]) {
        blend_px(d, None, self.rgb, self.alpha.clamp(0.0, 1.0), self.blend);
    }
}

/// The coats of a chain of clips, each over fewer samples than the one before, and what the pixels
/// had before the first: nothing, if it is not given. In a knockout group a sample shows the last
/// coat over it laid on what the group began with, and elsewhere all of them, one on another. With
/// a soft mask, each coat is as opaque on a pixel as the mask lets it be there.
pub(crate) struct Chain<'a> {
    pub coats: &'a [Coat],
    pub under: Option<&'a [f32]>,
    pub knockout: bool,
    pub mask: Option<&'a SoftMask>,
    /// Where the layer starts, and how many pixels across it is.
    pub origin: (i32, i32),
    pub w: usize,
}

/// What some pixels had before a chain of coats and what the soft mask lets through on them; what
/// the coats over them so far make of that, what they keep of the alpha of the group and add to
/// it, and how many they are.
#[derive(Clone, Copy)]
struct Ground {
    under: [f32; 4],
    veil: f32,
    now: [f32; 4],
    ga: [f32; 2],
    at: u32,
}

/// What the coats of a [`Chain`] come to over the pixels of a band, sample by sample. It depends
/// on what each pixel had, in ways that have no short form for most blend modes: pixels that had
/// the same share one sum, which is carried only as far as the coats over the samples that are
/// told, when they are.
#[derive(Default)]
pub(crate) struct Grounds {
    /// To each pixel, one more than the ground it stands on: nought until it is asked for.
    of: Vec<u32>,
    grounds: Vec<Ground>,
    /// Where a ground is found by what it had: the turn it was put in, and one more than it.
    slots: Vec<(u32, u32)>,
    turn: u32,
    /// To each pixel, over the samples told: colour and alpha, how many they are, and what they
    /// keep of the alpha of the group and add to it.
    pub(crate) sums: Vec<[f32; 8]>,
}

impl Grounds {
    /// How many grounds are found by what they had: a band with more has one to nearly every
    /// pixel, and those past them are kept each for its own.
    const SHARED: usize = 1 << 12;
    const SLOTS: usize = Self::SHARED * 2;

    /// Ready for a chain over `rows` and `across` of a layer `w` pixels across with `npx` in all.
    pub(crate) fn begin(&mut self, npx: usize, w: usize, rows: std::ops::Range<usize>, across: std::ops::Range<usize>) {
        if self.of.len() < npx {
            self.of.resize(npx, 0);
            self.sums.resize(npx, [0.0; 8]);
        }
        for r in rows {
            self.of[r * w..][across.clone()].fill(0);
            self.sums[r * w..][across.clone()].fill([0.0; 8]);
        }
        self.grounds.clear();
        self.turn = self.turn.wrapping_add(1);
        if self.turn == 0 || self.slots.is_empty() {
            self.slots.clear();
            self.slots.resize(Self::SLOTS, (0, 0));
            self.turn = 1;
        }
    }

    /// Tells the samples of the 1/8-pixel span `[x0, x1)` of the pixel row `r` of the layer that
    /// the first `done` coats of `chain` are all they get.
    #[inline]
    pub(crate) fn tell(&mut self, chain: &Chain<'_>, done: usize, r: usize, x0: i32, x1: i32) {
        let Grounds { of, grounds, slots, turn, sums } = self;
        let row_off = r * chain.w;
        crate::clip::each_px(x0, x1, |col, part| {
            let p = row_off + col;
            let id = if of[p] != 0 {
                of[p] as usize - 1
            } else {
                let under = match chain.under {
                    Some(px) => [px[p * 4], px[p * 4 + 1], px[p * 4 + 2], px[p * 4 + 3]],
                    None => [0.0; 4],
                };
                let veil = chain.mask.map_or(1.0, |m| m.at(chain.origin.0 + col as i32, chain.origin.1 + r as i32));
                let key = [under[0].to_bits(), under[1].to_bits(), under[2].to_bits(), under[3].to_bits(), veil.to_bits()];
                let mut h = key[0].wrapping_mul(0x9E37_79B1)
                    ^ key[1].wrapping_mul(0x85EB_CA77).rotate_left(7)
                    ^ key[2].wrapping_mul(0xC2B2_AE3D).rotate_left(14)
                    ^ key[3].wrapping_mul(0x27D4_EB2F).rotate_left(21)
                    ^ key[4].wrapping_mul(0x1656_67B1).rotate_left(27);
                h ^= h >> 15;
                let mut s = h as usize & (Self::SLOTS - 1);
                let id = loop {
                    let (put, held) = slots[s];
                    if put != *turn {
                        let id = grounds.len();
                        grounds.push(Ground { under, veil, now: under, ga: [1.0, 0.0], at: 0 });
                        if id < Self::SHARED {
                            slots[s] = (*turn, id as u32 + 1);
                        }
                        break id;
                    }
                    let id = held as usize - 1;
                    let g = &grounds[id];
                    if [g.under[0].to_bits(), g.under[1].to_bits(), g.under[2].to_bits(), g.under[3].to_bits(), g.veil.to_bits()] == key {
                        break id;
                    }
                    s = (s + 1) & (Self::SLOTS - 1);
                };
                of[p] = id as u32 + 1;
                id
            };
            let g = &mut grounds[id];
            if g.at as usize != done {
                if chain.knockout {
                    let c = &chain.coats[done - 1];
                    let a = (c.alpha * g.veil).clamp(0.0, 1.0);
                    g.now = g.under;
                    blend_px(&mut g.now, None, c.rgb, a, c.blend);
                    g.ga = [0.0, a];
                } else {
                    for c in &chain.coats[g.at as usize..done] {
                        let a = (c.alpha * g.veil).clamp(0.0, 1.0);
                        blend_px(&mut g.now, None, c.rgb, a, c.blend);
                        g.ga = [g.ga[0] * (1.0 - a), g.ga[1] * (1.0 - a) + a];
                        // What is too small to show would stay at the smallest number there is,
                        // and every sum with it is many times slower.
                        if g.ga[0] < 1e-30 {
                            g.ga[0] = 0.0;
                        }
                    }
                    for v in &mut g.now {
                        if *v < 1e-30 {
                            *v = 0.0;
                        }
                    }
                }
                g.at = done as u32;
            }
            let s = &mut sums[p];
            for j in 0..4 {
                s[j] += g.now[j] * part;
            }
            s[4] += part;
            s[5] += g.ga[0] * part;
            s[6] += g.ga[1] * part;
        });
    }

    /// Tells the samples of a span, as [`Grounds::tell`] does, that they come to `now` whatever
    /// they had; `ga` is what the coats over them keep of the alpha of the group and add to it.
    #[inline]
    pub(crate) fn tell_all(&mut self, now: [f32; 4], ga: [f32; 2], row_off: usize, x0: i32, x1: i32) {
        let row = [now[0], now[1], now[2], now[3], 1.0, ga[0], ga[1]];
        let sums = &mut self.sums;
        crate::clip::each_px(x0, x1, |p, part| {
            for (s, v) in sums[row_off + p].iter_mut().zip(row) {
                *s += v * part;
            }
        });
    }
}

/// Composites straight colour `c` with alpha `a` over the pixel `d`.
#[inline]
fn blend_px(d: &mut [f32], ga: Option<&mut f32>, c: [f32; 3], a: f32, blend: Blend) {
    if a <= 0.0 {
        return;
    }
    let ab = d[3];
    if blend == Blend::Normal || ab <= 0.0 {
        let k = 1.0 - a;
        d[0] = d[0] * k + c[0] * a;
        d[1] = d[1] * k + c[1] * a;
        d[2] = d[2] * k + c[2] * a;
    } else {
        let cb = [(d[0] / ab).min(1.0), (d[1] / ab).min(1.0), (d[2] / ab).min(1.0)];
        let b = blend_rgb(blend, cb, c);
        let k = 1.0 - a;
        for j in 0..3 {
            d[j] = d[j] * k + a * ((1.0 - ab) * c[j] + ab * b[j]);
        }
    }
    d[3] = ab + a - ab * a;
    if let Some(g) = ga {
        *g = *g + a - *g * a;
    }
}

/// Knockout compositing: the element replaces what the group has painted so
/// far, in proportion to its shape, after being composited with the group's
/// initial backdrop.
#[inline]
fn knockout_px(d: &mut [f32], ga: Option<&mut f32>, backdrop: Option<[f32; 4]>, c: [f32; 3], opacity: f32, shape: f32, blend: Blend) {
    if shape <= 0.0 {
        return;
    }
    let mut r = backdrop.unwrap_or([0.0; 4]);
    blend_px(&mut r, None, c, opacity.clamp(0.0, 1.0), blend);
    for j in 0..4 {
        d[j] += (r[j] - d[j]) * shape;
    }
    if let Some(g) = ga {
        *g += (opacity.clamp(0.0, 1.0) - *g) * shape;
    }
}

fn span_general(layer: &mut Layer, sc: &mut Scratch, y: i32, x0: i32, x1: i32, s: Span<'_>, p: &Paint<'_>) {
    let n = (x1 - x0) as usize;
    // Shape (pure coverage) and opacity.
    sc.shape.clear();
    match s {
        Span::Solid => sc.shape.resize(n, 1.0),
        Span::Aa(v) => sc.shape.extend_from_slice(v),
    }
    sc.cov.clear();
    sc.cov.resize(n, p.alpha);
    if let Some(m) = p.smask {
        m.mul_row(y, x0, &mut sc.cov);
    }
    let shader = match p.src {
        Source::Shader(sh) => {
            sc.src.clear();
            sc.src.resize(n * 4, 0.0);
            shade_row(&**sh, y, x0, layer.rect.y1, &mut sc.src);
            true
        }
        _ => false,
    };
    let solid = match p.src {
        Source::Solid(c) => c,
        _ => [0.0; 3],
    };
    let o = layer.offset(x0, y);
    let gao = (y - layer.rect.y0) as usize * layer.w + (x0 - layer.rect.x0) as usize;
    let knockout = layer.knockout;
    for i in 0..n {
        let (c, mut op) = if shader {
            let q = &sc.src[i * 4..i * 4 + 4];
            ([q[0], q[1], q[2]], q[3] * sc.cov[i])
        } else {
            (solid, sc.cov[i])
        };
        let sh = sc.shape[i];
        let d = &mut layer.px[o + i * 4..o + i * 4 + 4];
        let ga = layer.ga.as_mut().map(|g| &mut g[gao + i]);
        if knockout {
            let bd = layer.backdrop.as_ref().map(|b| [b[o + i * 4], b[o + i * 4 + 1], b[o + i * 4 + 2], b[o + i * 4 + 3]]);
            knockout_px(d, ga, bd, c, op, sh, p.blend);
        } else {
            op *= sh;
            blend_px(d, ga, c, op, p.blend);
        }
    }
}
