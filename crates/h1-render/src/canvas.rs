//! The compositor: a stack of pixel layers and the operations that paint
//! coverage masks into them.
//!
//! Every layer holds premultiplied RGBA in `f32`. The bottom layer is the
//! page (opaque white to begin with); the others are transparency groups,
//! soft-mask renderings and pattern cells in progress. Paint arrives as a
//! sparse coverage mask ([`Cov`]) plus a colour source, so the work done is
//! proportional to what is actually covered.

use std::sync::Arc;

use h1_core::cov::{Cov, Span};
use h1_core::geom::IRect;
use h1_core::raster::{Raster, Shape};

pub use crate::clip::Clip;
use crate::clip::{ClipNode, ClipWork, Marks};
use crate::seam::{Edge, Seams};
use crate::tape::{Dab, Painted, Tape};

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

    /// Tells of the large buffers it keeps alive: something that tells each from the others, and its
    /// size in bytes.
    fn holds(&self, _note: &mut dyn FnMut(usize, usize)) {}
}

pub enum Source<'a> {
    Solid([f32; 3]),
    Shader(&'a Arc<dyn Shader>),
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

pub struct Canvas {
    pub layers: Vec<Layer>,
    scratch: Scratch,
    probe: Option<Probe>,
    behind: Option<Behind>,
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
}

impl Canvas {
    /// A canvas with an opaque white page of `w × h` pixels.
    pub fn new(w: i32, h: i32) -> Canvas {
        let mut base = Layer::new(IRect { x0: 0, y0: 0, x1: w, y1: h });
        base.px.fill(1.0);
        Canvas { layers: vec![base], scratch: Scratch::default(), probe: None, behind: None, clip_cache: None, clip_marks: Marks::default(), seams: None, seams_on: (0, IRect::EMPTY), tape: None }
    }

    /// A white page of `w × h` pixels whose paint is recorded and rendered by
    /// [`Canvas::into_rgb8`], in bands and on every thread.
    pub fn recording(w: i32, h: i32) -> Canvas {
        Canvas { layers: Vec::new(), scratch: Scratch::default(), probe: None, behind: None, clip_cache: None, clip_marks: Marks::default(), seams: None, seams_on: (0, IRect::EMPTY), tape: Some(Box::new(Tape::new(w, h))) }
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
        Canvas { layers: Vec::new(), scratch: Scratch::default(), probe: None, behind: None, clip_cache: None, clip_marks: Marks::default(), seams: None, seams_on: (0, IRect::EMPTY), tape: Some(Box::new(tape)) }
    }

    /// Whether [`Canvas::dabbing`] gives a tape.
    #[inline]
    pub fn can_dab(&self) -> bool {
        self.tape.as_deref().is_some_and(|t| t.plain())
    }

    /// The tape, while single-pixel dabs can stand for paint under `clip`: recording, outside any
    /// group, and the clip one shape at most. The dabs laid on it are under that clip.
    #[inline]
    pub fn dabbing(&mut self, clip: &Clip) -> Option<&mut Tape> {
        let t = self.tape.as_deref_mut()?;
        (t.plain() && t.under(clip)).then_some(t)
    }

    /// Makes this an opaque white canvas over `rect`, keeping its buffers.
    pub fn reset(&mut self, rect: IRect) {
        self.layers.truncate(1);
        if self.layers.is_empty() {
            self.layers.push(Layer::new(IRect { x0: 0, y0: 0, x1: 0, y1: 0 }));
        }
        let l = &mut self.layers[0];
        l.rect = rect;
        l.w = rect.width().max(0) as usize;
        l.px.clear();
        l.px.resize(l.w * rect.height().max(0) as usize * 4, 1.0);
        self.probe = None;
        self.behind = None;
        self.clip_cache = None;
        self.clip_marks.clear();
        self.part_seams();
    }

    /// Watches the canvas as it is now for edges that meet (see [`Probe`]).
    pub(crate) fn watch(&mut self) {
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
        Canvas { layers: vec![Layer::new(rect)], scratch: Scratch::default(), probe: None, behind: None, clip_cache: None, clip_marks: Marks::default(), seams: None, seams_on: (0, IRect::EMPTY), tape: None }
    }

    /// Evaluates `clip` over `lim` on a direct (non-taping) canvas, caching the last mask.
    fn resolve_clip(&mut self, clip: &Clip, lim: IRect) -> Option<Arc<Cov>> {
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

    /// Paints a mask through the clip.
    pub fn fill_mask(&mut self, m: Mask, clip: &Clip, p: &Paint<'_>) {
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
        if cov.is_empty() || p.alpha <= 0.0 && !self.top().knockout {
            return;
        }
        let Canvas { layers, scratch, probe, behind, .. } = self;
        let layer = layers.last_mut().unwrap();
        let lim = layer.rect.intersect(&clip_rect);
        let y0 = cov.y0.max(lim.y0);
        let y1 = cov.y1().min(lim.y1);
        let fast = p.blend == Blend::Normal
            && p.smask.is_none()
            && !layer.knockout
            && layer.ga.is_none()
            && matches!(p.src, Source::Solid(_));
        let covers = p.alpha >= 1.0 && p.blend == Blend::Normal && p.smask.is_none() && !layer.knockout && matches!(p.src, Source::Solid(_));
        // Paint this faint leaves no edge worth the name.
        let mut watch = if p.alpha >= 0.1 { probe.as_mut() } else { None };
        let rgb = match p.src {
            Source::Solid(c) => c,
            _ => [0.0; 3],
        };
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
                if let Some(pr) = &mut probe {
                    pr.note(y, cx0, cx1, &s, covers);
                }
                if fast {
                    span_solid_normal(layer, y, cx0, cx1, s, rgb, p.alpha);
                } else {
                    span_general(layer, scratch, y, cx0, cx1, s, p);
                }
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
    }

    /// [`Canvas::fill_with_cov`] of a shape, given the pixels it can touch, that may have a border
    /// in common with others: `seams` holds their edges.
    pub(crate) fn fill_beside(&mut self, cov: &Cov, clip_rect: IRect, clip_cov: Option<&Cov>, p: &Paint<'_>, seams: &mut Seams, bounds: IRect) {
        debug_assert!(self.tape.is_none());
        // Only the edges of the shape count: those of the clip are the same for all that is inside.
        let plain = p.blend == Blend::Normal && p.smask.is_none() && !cov.is_solid();
        let top = self.top();
        let rgb = match p.src {
            Source::Solid(c) if plain && p.alpha > 0.0 && !top.knockout && top.ga.is_none() => c,
            _ => return self.fill_with_cov(cov, clip_rect, clip_cov, p),
        };
        let Canvas { layers, probe, behind, .. } = self;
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
                    if let Some(pr) = &mut probe {
                        pr.note(y, cx0, cx1, &s, covers);
                    }
                    return span_solid_normal(layer, y, cx0, cx1, s, rgb, p.alpha);
                };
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
        let lim = child.rect.intersect(&clip.rect).intersect(&self.layers.last().unwrap().rect);
        if lim.is_empty() {
            return;
        }
        let resolved = self.resolve_clip(clip, lim);
        self.draw_layer_with_cov(child, clip.rect, resolved.as_deref(), alpha, blend, smask);
    }

    fn draw_layer_with_cov(&mut self, child: &Layer, clip_rect: IRect, clip_cov: Option<&Cov>, alpha: f32, blend: Blend, smask: Option<&SoftMask>) {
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
    pub fn into_rgb8_of(mut self, k: usize) -> Painted {
        match self.tape.take() {
            Some(t) => t.finish_of(k),
            None => Painted { rgb: self.into_rgb8(), met: 0, work: 0, late: false },
        }
    }

    /// The page as 8-bit RGB.
    pub fn into_rgb8(mut self) -> Vec<u8> {
        if let Some(t) = self.tape.take() {
            return t.finish();
        }
        let base = &self.layers[0];
        let mut out = vec![0u8; base.px.len() / 4 * 3];
        rgb8(&base.px, &mut out);
        out
    }
}

#[inline]
pub fn to8(v: f32) -> u8 {
    (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

/// Premultiplied RGBA to 8-bit RGB.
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
            sh.row(y, x0, &mut sc.src);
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
