//! From the rows of an image, and those of its mask, to premultiplied pixels.

use crate::convert::{Blend, Format, Linear, Scratch, to16};
use crate::reduce::{Axis, Grid, Partial, Reducer, Row, edge};
use crate::source::{Role, Samples};
use std::marker::PhantomData;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// What the opacity of a sample comes from when there is one for each sample of the image.
pub enum Alpha<'a> {
    /// The colour key of the image itself.
    Key,
    /// A byte per sample.
    Bytes(&'a [u8]),
    /// Another image of the same size.
    Mask(&'a Samples<'a>),
}

enum Mode<'a> {
    /// Opaque samples, added up as they are.
    Opaque(Format),
    /// A stencil to paint with a colour: 0 paints, or 1 when inverted.
    Stencil { inverted: bool },
    /// Only the opacity that the samples of a mask stand for.
    Opacity,
    /// Colours times the opacities on the same grid.
    Same(Alpha<'a>, Blend),
    /// Colours times the opacities on another grid.
    Crossed { mask: &'a Samples<'a>, x: Cross, y: Cross, runs: Runs, blend: Blend },
}

/// The image laid under the output grid, with all that is needed to work out any of its pixels.
pub struct Painter<'a> {
    base: &'a Samples<'a>,
    grid: Arc<Grid>,
    mode: Mode<'a>,
    fill: [f32; 3],
}

/// Pieces into which the output cells, the samples of the image and those of its mask cut an axis:
/// (sample of the image, sample of the mask, length).
struct Cross {
    pieces: Vec<(u32, u32, f32)>,
    /// Where those of each output cell end.
    ends: Vec<u32>,
}

/// The most pieces along one axis.
const MAX_PIECES: u64 = 1 << 24;

impl Cross {
    /// `n` cells between `a` and `b`, in samples of an image that is `extent` of them long. `other` is
    /// the length of the mask in samples of its own. Samples begin before their place by `shifts`.
    fn new(a: f64, b: f64, n: usize, extent: f64, other: f64, shifts: [f64; 2]) -> Cross {
        const TINY: f64 = 1e-9;
        let ratio = other / extent;
        let mut c = Cross { pieces: Vec::new(), ends: Vec::with_capacity(n) };
        let (last_i, last_m) = (extent.ceil() as u32 - 1, other.ceil() as u32 - 1);
        for k in 0..n {
            let mut u = edge(a, b, k, n).max(0.0);
            let end = edge(a, b, k + 1, n).min(extent);
            let mut i = (u + shifts[0] + TINY) as u32;
            let mut m = (u * ratio + shifts[1] + TINY) as u32;
            while u < end {
                let (ni, nm) = ((i + 1) as f64 - shifts[0], ((m + 1) as f64 - shifts[1]) / ratio);
                let next = ni.min(nm).min(end);
                if next > u {
                    c.pieces.push((i.min(last_i), m.min(last_m), (next - u) as f32));
                    u = next;
                }
                i += (ni <= next + TINY) as u32;
                m += (nm <= next + TINY) as u32;
            }
            c.ends.push(c.pieces.len() as u32);
        }
        c
    }

    fn of(&self, k: usize) -> Range<usize> {
        let start = if k == 0 { 0 } else { self.ends[k - 1] };
        start as usize..self.ends[k] as usize
    }
}

/// The pieces of an axis that follow one another along one sample of the image, each a whole sample
/// of the mask: (sample of the image, first sample of the mask, how many, length of each).
struct Runs {
    list: Vec<(u32, u32, u32, f32)>,
    /// Where those of each output cell end.
    ends: Vec<u32>,
}

impl Runs {
    fn new(c: &Cross) -> Runs {
        let mut r = Runs { list: Vec::new(), ends: Vec::with_capacity(c.ends.len()) };
        let mut at = 0;
        for &end in &c.ends {
            let first = r.list.len();
            for &(i, m, w) in &c.pieces[at..end as usize] {
                match r.list[first..].last_mut() {
                    // Lengths that are the same but for how they were rounded.
                    Some(l) if l.0 == i && l.1 + l.2 == m && (w - l.3).abs() <= l.3 * 1e-5 => l.2 += 1,
                    _ => r.list.push((i, m, 1, w)),
                }
            }
            at = end as usize;
            r.ends.push(r.list.len() as u32);
        }
        r
    }
}

/// The sum of many opacities.
fn sum16(v: &[u16]) -> u64 {
    v.chunks(4096).map(|c| c.iter().map(|&a| a as u32).sum::<u32>() as u64).sum()
}

/// Whether an image and its mask, both cut by `w` × `h` cells, are little enough work for `Crossed`.
pub fn can_cross(base: &Samples<'_>, mask: &Samples<'_>, w: u32, h: u32) -> bool {
    let n = |a: u32, b: u32, c: u32| a as u64 + b as u64 + c as u64;
    let (x, y) = (n(base.width, mask.width, w), n(base.height, mask.height, h));
    x <= MAX_PIECES && y <= MAX_PIECES && x * y <= 1 << 33
}

impl<'a> Painter<'a> {
    /// `src` is in samples of `base`.
    pub fn new(base: &'a Samples<'a>, src: [f64; 4], w: u32, h: u32, fill: [f32; 3]) -> Painter<'a> {
        let [x0, y0, x1, y1] = src;
        let grid = Grid {
            x: Axis::new(x0, x1, w as usize, base.extent[0], base.shift),
            y: Axis::new(y0, y1, h as usize, base.extent[1].min(base.rows() as f64), base.shift),
        };
        Painter::laid(base, Arc::new(grid), fill)
    }

    /// The image under a grid that a painter of it has laid already: nothing of it is worked out again.
    pub fn laid(base: &'a Samples<'a>, grid: Arc<Grid>, fill: [f32; 3]) -> Painter<'a> {
        let mode = match base.role {
            Role::Stencil { inverted } => Mode::Stencil { inverted },
            _ => Mode::Opaque(base.conv.format()),
        };
        Painter { base, grid, mode, fill }
    }

    /// The grid, to lay it under another painter of the same image.
    pub fn grid(&self) -> Arc<Grid> {
        self.grid.clone()
    }

    /// Opacity from a mask over the same rectangle: its pixels are black.
    pub fn opacity(mut self) -> Painter<'a> {
        self.mode = Mode::Opacity;
        self
    }

    /// With an opacity per sample.
    pub fn with_alpha(mut self, alpha: Alpha<'a>, blend: Blend) -> Painter<'a> {
        self.mode = Mode::Same(alpha, blend);
        self
    }

    /// With a mask that has its own size.
    pub fn with_mask(mut self, mask: &'a Samples<'a>, src: [f64; 4], blend: Blend) -> Painter<'a> {
        let [x0, y0, x1, y1] = src;
        let (w, h) = (self.grid.x.spans.len(), self.grid.y.spans.len());
        let shifts = [self.base.shift, mask.shift];
        let x = Cross::new(x0, x1, w, self.base.extent[0], mask.extent[0], shifts);
        let y = Cross::new(y0, y1, h, self.base.extent[1], mask.extent[1], shifts);
        let runs = Runs::new(&x);
        self.mode = Mode::Crossed { mask, x, y, runs, blend };
        self
    }

    /// Rows of samples that are needed.
    pub fn rows(&self) -> Range<u32> {
        self.grid.y.lo..self.grid.y.hi
    }

    /// Output rows that rows `r` of samples have a part in.
    pub fn cells(&self, r: Range<u32>) -> Range<usize> {
        self.grid.y.cells(r.start, r.end)
    }

    /// Rows of samples that output rows `r` need.
    pub fn needs(&self, r: Range<usize>) -> Range<u32> {
        let s = &self.grid.y.spans[r];
        let used = || s.iter().filter(|s| s.n > 0);
        match (used().next(), used().next_back()) {
            (Some(a), Some(b)) => a.i..b.i + b.n,
            _ => 0..0,
        }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.grid.x.spans.len(), self.grid.y.spans.len())
    }

    /// Rough number of operations to work out the pixmap.
    pub fn work(&self) -> u64 {
        let (w, h) = self.size();
        let g = &self.grid;
        let cols = (g.x.hi - g.x.lo) as u64 * self.base.conv.packing.nc as u64;
        let base = cols * (g.y.hi - g.y.lo) as u64 + 4 * w as u64 * h as u64;
        match &self.mode {
            Mode::Crossed { x, y, .. } => base + 4 * x.pieces.len() as u64 * y.pieces.len() as u64,
            Mode::Same(..) => 8 * base,
            _ => base,
        }
    }

    /// Fraction of a pixel that lies on the image.
    pub fn coverage(&self, i: usize, j: usize) -> f64 {
        self.grid.x.cov[i] * self.grid.y.cov[j]
    }

    fn channels(&self) -> usize {
        match &self.mode {
            Mode::Opaque(Format::One(..)) | Mode::Stencil { .. } | Mode::Opacity => 1,
            Mode::Opaque(Format::Three(..)) => 3,
            _ => 4,
        }
    }

    /// Someone to give rows to, for output rows `cells`.
    pub fn worker(&self, cells: Range<usize>) -> Worker<'_> {
        let how = match &self.mode {
            Mode::Crossed { mask, x, y, runs, blend } => {
                let at = if cells.start == 0 { 0 } else { y.ends[cells.start - 1] as usize };
                How::Cross(Crosser {
                    mask,
                    x,
                    y,
                    runs,
                    blend: *blend,
                    j: cells.start,
                    end: cells.end,
                    at,
                    sums: vec![0.0; x.ends.len() * 4],
                    rows: 0.0,
                    first: false,
                    row: vec![0.0; x.ends.len() * 4],
                    opacity_of: None,
                    weights: Vec::new(),
                    colour_of: None,
                    colours: Vec::new(),
                    tmp: Vec::new(),
                })
            }
            _ => How::Reduce(Reducer::new(&self.grid, self.channels(), cells)),
        };
        let (rgb, alpha, rgba, tmp) = Default::default();
        Worker { p: self, how, scratch: Scratch::default(), rgb, alpha, rgba, tmp }
    }

    /// The pixels of an output row from its sums.
    fn finish(&self, part: &Partial, out: &mut [f32]) {
        let g = &self.grid;
        // Rows may be missing at the end of the image.
        let whole = part.first && part.last;
        let ycov = if whole { g.y.cov[part.j] } else { (part.rows / g.y.step).min(g.y.cov[part.j]) };
        let area = g.x.step * g.y.step;
        let out = out.as_chunks_mut::<4>().0;
        let covs = g.x.cov.iter().map(|c| c * ycov);
        match &self.mode {
            Mode::Opaque(Format::One(l, max)) => {
                let k = l.scale(max * area);
                for ((o, s), cov) in out.iter_mut().zip(&part.sums).zip(covs) {
                    *o = opaque(l, k, [*s; 3], cov);
                }
            }
            Mode::Opaque(Format::Three(l, max)) => {
                let k = l.scale(max * area);
                for ((o, s), cov) in out.iter_mut().zip(part.sums.as_chunks::<3>().0).zip(covs) {
                    *o = opaque(l, k, *s, cov);
                }
            }
            Mode::Stencil { inverted } => {
                for ((o, s), cov) in out.iter_mut().zip(&part.sums).zip(covs) {
                    let ones = s / area;
                    let a = if *inverted { ones } else { cov - ones };
                    // What is left of the difference of two equal numbers is not paint.
                    let a = if a < 1e-9 { 0.0 } else { a.min(cov) as f32 };
                    *o = [self.fill[0] * a, self.fill[1] * a, self.fill[2] * a, a];
                }
            }
            Mode::Opacity => {
                for ((o, s), cov) in out.iter_mut().zip(&part.sums).zip(covs) {
                    *o = [0.0, 0.0, 0.0, (s / (65535.0 * area)).min(cov) as f32];
                }
            }
            Mode::Same(..) | Mode::Crossed { .. } => {
                let k = 1.0 / (65535.0 * area);
                for ((o, s), cov) in out.iter_mut().zip(part.sums.as_chunks::<4>().0).zip(covs) {
                    let a = (s[3] * k).min(cov);
                    // Beyond single precision, it is as opaque as it can be.
                    let a = if a > cov - 1e-7 { cov } else { a };
                    *o = [(s[0] * k).min(a) as f32, (s[1] * k).min(a) as f32, (s[2] * k).min(a) as f32, a as f32];
                }
            }
        }
    }
}

impl Linear {
    pub(crate) fn scale(&self, div: f64) -> [f64; 3] {
        std::array::from_fn(|c| (self.hi[c] - self.lo[c]) / div)
    }
}

#[inline(always)]
pub(crate) fn opaque(l: &Linear, k: [f64; 3], s: [f64; 3], cov: f64) -> [f32; 4] {
    let c = |i: usize| (l.lo[i] * cov + k[i] * s[i]).clamp(0.0, cov) as f32;
    [c(0), c(1), c(2), cov as f32]
}

/// Appends the opacities, in 16 bits, that columns `xa..xb` of a row of a mask stand for.
fn opacities(m: &Samples<'_>, raw: &[u8], xa: usize, xb: usize, s: &mut Scratch, out: &mut Vec<u16>) {
    let grey = |c: [f64; 3]| 0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2];
    let Format::One(l, max) = m.conv.format() else {
        let mut rgb = std::mem::take(&mut s.rgb);
        rgb.clear();
        m.conv.rgb(raw, xa, xb, s, &mut rgb);
        out.extend(rgb.as_chunks::<3>().0.iter().map(|c| (grey(c.map(|v| v as f64)) + 0.5) as u16));
        s.rgb = rgb;
        return;
    };
    let (mut lo, mut hi) = (grey(l.lo), grey(l.hi));
    if let Role::Stencil { inverted } = m.role {
        (lo, hi) = if inverted { (0.0, 1.0) } else { (1.0, 0.0) };
    }
    let f = |v: u32| to16((lo + (hi - lo) * v as f64 / max) as f32);
    match m.conv.row(raw, xa, xb, s) {
        Row::U8(r) => {
            let t: [u16; 256] = std::array::from_fn(|v| f(v as u32));
            out.extend(r.iter().map(|&v| t[v as usize]));
        }
        Row::U16(r) => out.extend(r.iter().map(|&v| f(v as u32))),
    }
}

enum How<'p> {
    Reduce(Reducer<'p>),
    Cross(Crosser<'p>),
}

/// Takes rows of packed samples in order, and gives sums of output rows.
pub struct Worker<'p> {
    p: &'p Painter<'p>,
    how: How<'p>,
    scratch: Scratch,
    rgb: Vec<u16>,
    alpha: Vec<u16>,
    rgba: Vec<u16>,
    tmp: Vec<u8>,
}

impl Worker<'_> {
    /// Adds row `y`, which must be whole.
    pub fn push(&mut self, y: u32, raw: &[u8], emit: &mut dyn FnMut(Partial)) {
        let p = self.p;
        if !p.rows().contains(&y) {
            return;
        }
        let (xa, xb) = (p.grid.x.lo as usize, p.grid.x.hi as usize);
        let conv = &p.base.conv;
        let red = match &mut self.how {
            How::Cross(c) => {
                self.rgb.clear();
                conv.rgb(raw, xa, xb, &mut self.scratch, &mut self.rgb);
                c.push(y, xa, &self.rgb, &mut self.alpha, &mut self.scratch, emit);
                return;
            }
            How::Reduce(r) => r,
        };
        match &p.mode {
            Mode::Opacity => {
                self.alpha.clear();
                opacities(p.base, raw, xa, xb, &mut self.scratch, &mut self.alpha);
                red.push(y, Row::U16(&self.alpha), emit);
            }
            Mode::Same(alpha, blend) => {
                self.rgb.clear();
                self.alpha.clear();
                conv.rgb(raw, xa, xb, &mut self.scratch, &mut self.rgb);
                match alpha {
                    Alpha::Key => conv.key_row(raw, xa, xb, &mut self.scratch, &mut self.alpha),
                    Alpha::Bytes(b) => {
                        let at = y as usize * p.base.width as usize;
                        self.alpha.extend(b[at + xa..at + xb].iter().map(|&a| a as u16 * 257));
                    }
                    Alpha::Mask(m) if y < m.rows() => {
                        let row = m.row(y, &mut self.tmp);
                        opacities(m, row, xa, xb, &mut self.scratch, &mut self.alpha);
                    }
                    Alpha::Mask(_) => self.alpha.resize(xb - xa, 0),
                }
                self.rgba.clear();
                let px = self.rgb.as_chunks::<3>().0.iter().zip(&self.alpha);
                self.rgba.extend(px.flat_map(|(c, &a)| {
                    let [r, g, b] = blend.premultiply(*c, a);
                    [r, g, b, a]
                }));
                red.push(y, Row::U16(&self.rgba), emit);
            }
            _ => red.push(y, conv.row(raw, xa, xb, &mut self.scratch), emit),
        }
    }

    /// No more rows: hands over what is left.
    pub fn finish(&mut self, emit: &mut dyn FnMut(Partial)) {
        match &mut self.how {
            How::Reduce(r) => r.finish(emit),
            How::Cross(c) => c.close(false, emit),
        }
    }
}

/// The counterpart of `Reducer` for a mask on another grid.
struct Crosser<'p> {
    mask: &'p Samples<'p>,
    x: &'p Cross,
    y: &'p Cross,
    runs: &'p Runs,
    blend: Blend,
    j: usize,
    end: usize,
    /// Next vertical piece.
    at: usize,
    sums: Vec<f64>,
    rows: f64,
    first: bool,
    /// Horizontal sums of the last pair of rows.
    row: Vec<f64>,
    /// Which row of the mask the opacities at hand are from.
    opacity_of: Option<u32>,
    /// Of each run of that row of the mask, what it gives of a colour and of opacity: the sum of
    /// its opacities by its length, three times as a part of one and once as it is.
    weights: Vec<[f64; 4]>,
    /// Which row of the image the colours at hand are from, and those colours, each with a one
    /// after it.
    colour_of: Option<u32>,
    colours: Vec<[f64; 4]>,
    tmp: Vec<u8>,
}

impl Crosser<'_> {
    fn push(
        &mut self,
        y: u32,
        xa: usize,
        rgb: &[u16],
        alpha: &mut Vec<u16>,
        s: &mut Scratch,
        emit: &mut dyn FnMut(Partial),
    ) {
        let mut done = None;
        while self.j < self.end {
            let Range { start, end } = self.y.of(self.j);
            while self.at < end && self.y.pieces[self.at].0 < y {
                self.at += 1;
            }
            if self.at < end && self.y.pieces[self.at].0 > y {
                return;
            }
            self.first |= self.at == start && self.at < end;
            while self.at < end && self.y.pieces[self.at].0 == y {
                let (_, m, w) = self.y.pieces[self.at];
                if done != Some(m) {
                    done = Some(m);
                    self.cross(y, m, xa, rgb, alpha, s);
                }
                for (a, &b) in self.sums.iter_mut().zip(&self.row) {
                    *a += w as f64 * b;
                }
                self.rows += w as f64;
                self.at += 1;
            }
            if self.at < end {
                return;
            }
            self.close(true, emit);
        }
    }

    /// Horizontal sums of the row of colours at hand, which is row `y` of the image, by row `m` of
    /// the mask.
    fn cross(&mut self, y: u32, m: u32, xa: usize, rgb: &[u16], alpha: &mut Vec<u16>, s: &mut Scratch) {
        if m >= self.mask.rows() {
            self.row.fill(0.0);
            return;
        }
        let straight = matches!(self.blend, Blend::Straight);
        if self.opacity_of != Some(m) {
            self.opacity_of = Some(m);
            alpha.clear();
            let row = self.mask.row(m, &mut self.tmp);
            opacities(self.mask, row, 0, self.mask.width as usize, s, alpha);
            if straight {
                // A colour times the sum of its opacities: a mask much finer than the image is
                // added up a run of samples at a time, and once for all the rows of the image that
                // this row of the mask crosses.
                const K: f64 = 1.0 / 65535.0;
                self.weights.clear();
                self.weights.extend(self.runs.list.iter().map(|&(_, m, n, w)| {
                    let sum = if n == 1 { alpha[m as usize] as f64 } else { sum16(&alpha[m as usize..(m + n) as usize]) as f64 };
                    let a = w as f64 * sum;
                    [a * K, a * K, a * K, a]
                }));
            }
        }
        let rgb = rgb.as_chunks::<3>().0;
        let mut at = 0;
        if straight {
            if self.colour_of != Some(y) || self.colours.len() != rgb.len() {
                self.colour_of = Some(y);
                self.colours.clear();
                self.colours.extend(rgb.iter().map(|c| [c[0] as f64, c[1] as f64, c[2] as f64, 1.0]));
            }
            let colours = &self.colours[..];
            for (o, &end) in self.row.as_chunks_mut::<4>().0.iter_mut().zip(&self.runs.ends) {
                let mut v = [0.0f64; 4];
                let runs = &self.runs.list[at..end as usize];
                for (&(i, ..), w) in runs.iter().zip(&self.weights[at..end as usize]) {
                    let c = &colours[i as usize - xa];
                    v[0] += w[0] * c[0];
                    v[1] += w[1] * c[1];
                    v[2] += w[2] * c[2];
                    v[3] += w[3] * c[3];
                }
                at = end as usize;
                *o = v;
            }
            return;
        }
        for (o, &end) in self.row.as_chunks_mut::<4>().0.iter_mut().zip(&self.x.ends) {
            let mut v = [0.0f64; 4];
            for &(i, m, w) in &self.x.pieces[at..end as usize] {
                let a = alpha[m as usize];
                let c = self.blend.premultiply(rgb[i as usize - xa], a);
                let w = w as f64;
                v[0] += w * c[0] as f64;
                v[1] += w * c[1] as f64;
                v[2] += w * c[2] as f64;
                v[3] += w * a as f64;
            }
            at = end as usize;
            *o = v;
        }
    }

    fn close(&mut self, last: bool, emit: &mut dyn FnMut(Partial)) {
        if self.j >= self.end {
            return;
        }
        if self.rows > 0.0 {
            let n = self.sums.len();
            let sums = std::mem::replace(&mut self.sums, vec![0.0; n]);
            emit(Partial { j: self.j, sums, rows: self.rows, first: self.first, last, again: 0 });
        }
        self.at = self.y.ends[self.j] as usize;
        self.rows = 0.0;
        self.first = false;
        self.j += 1;
    }
}

/// The pixmap being painted by several threads, a row each time.
pub struct Canvas<'a> {
    p: &'a Painter<'a>,
    out: *mut f32,
    /// The row of the pixmap that `out` begins with.
    first: usize,
    /// Rows already painted, or being so.
    taken: Vec<AtomicBool>,
    /// Colours are left as they are, and not times their opacity.
    straight: bool,
    borrow: PhantomData<&'a mut [f32]>,
}

// SAFETY: `put` is the only thing that touches `out`, and it never does so twice for the same row.
unsafe impl Sync for Canvas<'_> {}

impl<'a> Canvas<'a> {
    /// `out` has four values for each pixel.
    pub fn new(p: &'a Painter<'a>, out: &'a mut [f32]) -> Canvas<'a> {
        let (w, h) = p.size();
        assert_eq!(out.len(), 4 * w * h);
        Canvas::part(p, 0, out)
    }

    /// A part of the pixmap: the rows from `first` on that `out` has room for, and no others.
    pub fn part(p: &'a Painter<'a>, first: usize, out: &'a mut [f32]) -> Canvas<'a> {
        let n = 4 * p.size().0;
        let rows = if n == 0 { 0 } else { out.len() / n };
        assert_eq!(out.len(), n * rows);
        let taken = (0..rows).map(|_| AtomicBool::new(false)).collect();
        Canvas { p, out: out.as_mut_ptr(), first, taken, straight: false, borrow: PhantomData }
    }

    /// With every colour as it is, and not times its opacity: each row is turned as soon as it is
    /// painted, by whoever paints it.
    pub fn straight(mut self, straight: bool) -> Canvas<'a> {
        self.straight = straight;
        self
    }

    /// Paints an output row whose sums are complete, and those after it that are the same. Each one
    /// is painted once.
    pub fn put(&self, part: &Partial) {
        let n = 4 * self.p.size().0;
        // One that was painted here, to copy the others from.
        let mut done: Option<*const f32> = None;
        for j in part.j..=part.j + part.again {
            // The rows of another part of the pixmap are not painted here.
            let Some(t) = j.checked_sub(self.first).filter(|&t| t < self.taken.len()) else { continue };
            if self.taken[t].swap(true, Ordering::Relaxed) {
                continue;
            }
            // SAFETY: the buffer has `taken.len()` rows of `n` values and is borrowed for as long as
            // `self` lives; rows do not overlap, and only one thread gets to take each.
            let row = unsafe { std::slice::from_raw_parts_mut(self.out.add(t * n), n) };
            match done {
                // SAFETY: that row is another one, was taken and written whole by this call, and
                // nobody else writes to it.
                Some(from) => row.copy_from_slice(unsafe { std::slice::from_raw_parts(from, n) }),
                None => {
                    self.p.finish(part, row);
                    if self.straight {
                        h1_core::simd::unpremultiply(row);
                    }
                    done = Some(row.as_ptr());
                }
            }
        }
    }

    /// Leaves with nothing on them the rows that nothing was painted on, whatever they had.
    pub fn blank_rest(&self) {
        let n = 4 * self.p.size().0;
        for (t, taken) in self.taken.iter().enumerate() {
            if !taken.swap(true, Ordering::Relaxed) {
                // SAFETY: as in `put`: the row is one of the buffer, and was nobody's until now.
                unsafe { std::slice::from_raw_parts_mut(self.out.add(t * n), n) }.fill(0.0);
            }
        }
    }
}
