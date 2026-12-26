//! The cells of a tiling pattern drawn one by one, laid side by side as the paint of what the
//! pattern fills.
//!
//! A cell is painted on a canvas of its own and laid on the whole, weighted by how much of each
//! pixel is inside its box. Where every cell is of paint that makes its pixels when they are asked
//! for (see [`Shader::light`]), nothing is painted beforehand: the cells are kept as that paint,
//! and the pixels of the whole are made a few rows at a time by whoever paints with them, value for
//! value those of painting the cells first, and kept nowhere.

use std::cell::RefCell;
use std::ops::Range;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use h1_core::cov::{Cov, Span};
use h1_core::geom::IRect;
use h1_core::simd::{over, unpremultiply};
use h1_core::sys::{SharedMut, pool};

use crate::canvas::{Layer, Listed, Shader, shade_row};
use crate::tape::{BAND_VALUES, PARTS_WORTH};
use crate::tex::LayerShader;

/// Lays row `y` of a painted cell (`src`, premultiplied, its first pixel at `x_src`) on the same
/// row of the whole (`dst`, its first pixel at `x_dst`), each pixel weighted by `edge`: how much of
/// it is inside the box of the cell. Cells that do not overlap add up (`additive`); overlapping
/// ones cover each other.
#[inline]
fn lay_row(edge: &Cov, y: i32, src: &[f32], x_src: i32, dst: &mut [f32], x_dst: i32, additive: bool) {
    for r in edge.row(y) {
        let span = edge.span(r);
        let so = (r.x0 - x_src) as usize * 4;
        let d0 = (r.x0 - x_dst) as usize * 4;
        for k in 0..(r.x1 - r.x0) as usize {
            let c = match span {
                Span::Solid => 1.0,
                Span::Aa(v) => v[k],
            };
            let s = &src[so + k * 4..so + k * 4 + 4];
            let d = &mut dst[d0 + k * 4..d0 + k * 4 + 4];
            // What stops at the edge of the cell has already left out the part of the pixel beyond
            // it; only what goes on past the edge is cut here. Taking the product for both leaves a
            // seam between cells that fill their boxes.
            let c = if c < 1.0 && s[3] > c { c / s[3] } else { 1.0 };
            if additive {
                for q in 0..4 {
                    d[q] += s[q] * c;
                }
            } else {
                let keep = 1.0 - s[3] * c;
                for q in 0..4 {
                    d[q] = d[q] * keep + s[q] * c;
                }
            }
        }
    }
}

/// Lays a painted cell (`src`) on the whole (`acc`, premultiplied, over `region`), weighted by
/// `edge`. The rows ask nothing of each other: the threads share those of a large cell.
pub(crate) fn lay_cell(acc: &mut [f32], region: IRect, src: &Layer, edge: &Cov, additive: bool) {
    let w = region.width().max(0) as usize;
    let most = (BAND_VALUES as usize / (4 * src.w.max(1))).max(1);
    let (c0, c1) = (edge.y0, edge.y1());
    let parts = ((c1 - c0).max(0) as usize).div_ceil(most);
    let shared = SharedMut::new(acc);
    let lay = |i: usize| {
        // SAFETY: the parts are disjoint ranges of rows, and each writes to its own rows only.
        let acc = unsafe { shared.get() };
        let a = c0 + (i * most) as i32;
        for y in a..(a + most as i32).min(c1) {
            if edge.row(y).is_empty() {
                continue;
            }
            let from = &src.px[(y - src.rect.y0) as usize * src.w * 4..][..src.w * 4];
            let to = &mut acc[(y - region.y0) as usize * w * 4..][..w * 4];
            lay_row(edge, y, from, src.rect.x0, to, region.x0, additive);
        }
    };
    if parts < PARTS_WORTH {
        (0..parts).for_each(lay);
    } else {
        pool().run(parts, lay);
    }
}

/// Row `y` of a fill that waits (see [`Listed`]) over `row`, premultiplied, whose first pixel is at
/// `x0`: what [`crate::canvas::Canvas::fill_with_cov`] leaves on that row of a canvas. Rows as far
/// as `until` come after this one. `made` and `veil` are room to work in.
fn fill_row(f: &Listed, y: i32, until: i32, x0: i32, row: &mut [f32], made: &mut Vec<f32>, veil: &mut Vec<f32>) {
    if y < f.lim.y0 || y >= f.lim.y1 {
        return;
    }
    for r in f.cov.row(y) {
        let (cx0, cx1) = (r.x0.max(f.lim.x0), r.x1.min(f.lim.x1));
        if cx0 >= cx1 {
            continue;
        }
        let s = match f.cov.span(r) {
            Span::Solid => None,
            Span::Aa(v) => Some(&v[(cx0 - r.x0) as usize..(cx1 - r.x0) as usize]),
        };
        let n = (cx1 - cx0) as usize;
        let dst = &mut row[(cx0 - x0) as usize * 4..][..n * 4];
        if let Some(m) = &f.smask {
            // Through a soft mask every pixel has its own opacity: the general way of a canvas,
            // for a layer that is no group of any special kind.
            veil.clear();
            veil.resize(n, f.alpha);
            m.mul_row(y, cx0, veil);
            made.clear();
            made.resize(n * 4, 0.0);
            shade_row(&*f.shader, y, cx0, until, made);
            for i in 0..n {
                let q = &made[i * 4..i * 4 + 4];
                let mut a = q[3] * veil[i];
                a *= match s {
                    None => 1.0,
                    Some(v) => v[i],
                };
                if a <= 0.0 {
                    continue;
                }
                let d = &mut dst[i * 4..i * 4 + 4];
                let (under, k) = (d[3], 1.0 - a);
                d[0] = d[0] * k + q[0] * a;
                d[1] = d[1] * k + q[1] * a;
                d[2] = d[2] * k + q[2] * a;
                d[3] = under + a - under * a;
            }
            continue;
        }
        if f.shader.show(y, cx0, n, until, &mut |src| over(dst, src, f.alpha, s)) {
            continue;
        }
        made.clear();
        made.resize(n * 4, 0.0);
        f.shader.row(y, cx0, made);
        over(dst, made, f.alpha, s);
    }
}

/// The group of a soft mask painted alone, on nothing: as the paint it is of, where all of it can
/// wait, or as its pixels.
pub(crate) enum Alone<'a> {
    Waits(&'a [Listed]),
    Painted(&'a Layer),
}

/// The values of a soft mask over `rect`: its group, which reaches no further than `lim`, laid
/// through `clip` on `backdrop` (on nothing, for a mask of opacity), and of each pixel its
/// luminosity or its opacity, through `apply`. What [`crate::canvas::Canvas::draw_layer`] leaves
/// of an isolated group on a canvas of that backdrop, read the same way, value for value. The rows
/// ask nothing of each other: the threads share them, and nothing is painted that is not a value.
pub(crate) fn mask_values(rect: IRect, lim: IRect, group: &Alone<'_>, clip: Option<&Cov>, backdrop: Option<[f32; 3]>, apply: &(dyn Fn(f32) -> f32 + Sync)) -> Vec<f32> {
    let ground = match backdrop {
        Some(b) => [b[0], b[1], b[2], 1.0],
        None => [0.0; 4],
    };
    let value = |d: &[f32; 4]| apply(if backdrop.is_some() { 0.3 * d[0] + 0.59 * d[1] + 0.11 * d[2] } else { d[3] }.clamp(0.0, 1.0));
    // Where the group leaves nothing.
    let empty = value(&ground);
    let (w, h) = (rect.width().max(0) as usize, rect.height().max(0) as usize);
    let lim = lim.intersect(&rect);
    if lim.is_empty() {
        return vec![empty; w * h];
    }
    let mut data = vec![0.0f32; w * h];
    if empty != 0.0 && lim != rect {
        for y in rect.y0..rect.y1 {
            let row = &mut data[(y - rect.y0) as usize * w..][..w];
            if y < lim.y0 || y >= lim.y1 {
                row.fill(empty);
            } else {
                row[..(lim.x0 - rect.x0) as usize].fill(empty);
                row[(lim.x1 - rect.x0) as usize..].fill(empty);
            }
        }
    }
    let n = lim.width() as usize;
    let most = (BAND_VALUES as usize / (4 * n)).max(1);
    let parts = (lim.height() as usize).div_ceil(most);
    let shared = SharedMut::new(&mut data[..]);
    let rows = |i: usize| {
        // SAFETY: the parts are disjoint ranges of rows, and each writes to its own rows only.
        let data = unsafe { shared.get() };
        let a = lim.y0 + (i * most) as i32;
        let b = (a + most as i32).min(lim.y1);
        let (mut row, mut ink, mut veil) = (Vec::new(), Vec::new(), Vec::new());
        let mut cov = vec![1.0f32; n];
        for y in a..b {
            let src: &[f32] = match group {
                Alone::Waits(fills) => {
                    row.clear();
                    row.resize(n * 4, 0.0);
                    for f in *fills {
                        fill_row(f, y, b, lim.x0, &mut row, &mut ink, &mut veil);
                    }
                    &row
                }
                Alone::Painted(l) => &l.px[((y - l.rect.y0) as usize * l.w + (lim.x0 - l.rect.x0) as usize) * 4..][..n * 4],
            };
            if let Some(c) = clip {
                cov.fill(0.0);
                for r in c.row(y) {
                    let (p, q) = (r.x0.max(lim.x0), r.x1.min(lim.x1));
                    if p >= q {
                        continue;
                    }
                    let dst = &mut cov[(p - lim.x0) as usize..(q - lim.x0) as usize];
                    match c.span(r) {
                        Span::Solid => dst.fill(1.0),
                        Span::Aa(v) => dst.copy_from_slice(&v[(p - r.x0) as usize..(q - r.x0) as usize]),
                    }
                }
            }
            let out = &mut data[(y - rect.y0) as usize * w + (lim.x0 - rect.x0) as usize..][..n];
            for i in 0..n {
                let s = &src[i * 4..i * 4 + 4];
                let a = s[3] * cov[i];
                out[i] = if s[3] <= 0.0 || a <= 0.0 {
                    empty
                } else {
                    // The colour of the group, laid as much as it is there.
                    let (c, k) = ([s[0] / s[3], s[1] / s[3], s[2] / s[3]], 1.0 - a);
                    value(&[ground[0] * k + c[0] * a, ground[1] * k + c[1] * a, ground[2] * k + c[2] * a, ground[3] + a - ground[3] * a])
                };
            }
        }
    };
    if parts < PARTS_WORTH {
        (0..parts).for_each(rows);
    } else {
        pool().run(parts, rows);
    }
    data
}

/// A cell kept as the paint it is of.
pub(crate) struct Cell {
    /// The pixels it can touch: those of the canvas it would be painted on.
    pub rect: IRect,
    /// How much of each pixel is inside its box.
    pub edge: Cov,
    /// What is painted in it, in order.
    pub fills: Vec<Listed>,
}

/// The cells of a pattern over `rect`, kept as the paint they are of.
pub(crate) struct Tiles {
    rect: IRect,
    additive: bool,
    /// In the order they are laid.
    cells: Vec<Cell>,
    /// Rows made in a go, at most: about what a band of the tape has.
    most: i32,
    /// The cells that reach each run of `most` rows, in the order they are laid.
    reach: Vec<Vec<u32>>,
    /// What tells it from every other there has been.
    id: u64,
    /// Bytes of what the cells keep that is theirs alone: where each is.
    bytes: usize,
    /// All its pixels, once something asks what only they can tell.
    whole: OnceLock<LayerShader>,
}

/// The rows of a pattern that a thread made last: those of the band that it is painting.
#[derive(Default)]
struct Made {
    /// Whose they are; nobody's at zero.
    id: u64,
    y0: i32,
    y1: i32,
    px: Vec<f32>,
    /// A row of a cell, one of its paint, and one of what a soft mask lets through.
    row: Vec<f32>,
    ink: Vec<f32>,
    veil: Vec<f32>,
}

thread_local! {
    static MADE: RefCell<Made> = RefCell::new(Made::default());
}

/// Patterns kept this way so far.
static KEPT: AtomicU64 = AtomicU64::new(0);

impl Tiles {
    pub(crate) fn new(rect: IRect, additive: bool, cells: Vec<Cell>) -> Tiles {
        let (w, h) = (rect.width().max(0), rect.height().max(0));
        let most = (BAND_VALUES / (4 * w.max(1))).max(1);
        let mut reach = vec![Vec::new(); (h as usize).div_ceil(most as usize)];
        for (i, c) in cells.iter().enumerate() {
            let (a, b) = (c.rect.y0.max(rect.y0), c.rect.y1.min(rect.y1));
            if a < b {
                for part in &mut reach[((a - rect.y0) / most) as usize..=((b - 1 - rect.y0) / most) as usize] {
                    part.push(i as u32);
                }
            }
        }
        let bytes = cells.iter().map(|c| c.edge.bytes() + c.fills.iter().map(|f| f.cov.bytes()).sum::<usize>()).sum();
        Tiles { rect, additive, cells, most, reach, id: KEPT.fetch_add(1, Ordering::Relaxed) + 1, bytes, whole: OnceLock::new() }
    }

    /// Rows `rows`, all of one run of `most`, as straight RGBA into `out`.
    fn draw(&self, rows: Range<i32>, out: &mut Vec<f32>, row: &mut Vec<f32>, ink: &mut Vec<f32>, veil: &mut Vec<f32>) {
        let w = self.rect.width() as usize;
        out.clear();
        out.resize((rows.end - rows.start).max(0) as usize * w * 4, 0.0);
        if rows.is_empty() {
            return;
        }
        for &i in &self.reach[((rows.start - self.rect.y0) / self.most) as usize] {
            let cell = &self.cells[i as usize];
            // Only the rows that its box reaches are laid.
            let (a, b) = (rows.start.max(cell.rect.y0).max(cell.edge.y0), rows.end.min(cell.rect.y1).min(cell.edge.y1()));
            let wide = cell.rect.width().max(0) as usize;
            for y in a..b {
                row.clear();
                row.resize(wide * 4, 0.0);
                for f in &cell.fills {
                    fill_row(f, y, b, cell.rect.x0, row, ink, veil);
                }
                let at = (y - rows.start) as usize * w * 4;
                lay_row(&cell.edge, y, row, cell.rect.x0, &mut out[at..at + w * 4], self.rect.x0, self.additive);
            }
        }
        unpremultiply(out);
    }

    /// All the pixels, made once.
    fn whole(&self) -> &LayerShader {
        self.whole.get_or_init(|| {
            let r = self.rect;
            let (w, h) = (r.width().max(0) as usize, r.height().max(0) as usize);
            let mut data = vec![0.0f32; w * h * 4];
            let shared = SharedMut::new(&mut data[..]);
            pool().run(self.reach.len(), |i| {
                let a = r.y0 + i as i32 * self.most;
                let b = (a + self.most).min(r.y1);
                let (mut px, mut row, mut ink, mut veil) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
                self.draw(a..b, &mut px, &mut row, &mut ink, &mut veil);
                // SAFETY: the runs are disjoint ranges of rows.
                let all = unsafe { shared.get() };
                all[(a - r.y0) as usize * w * 4..][..px.len()].copy_from_slice(&px);
            });
            LayerShader::new(r, data)
        })
    }
}

impl Shader for Tiles {
    fn holds(&self, note: &mut dyn FnMut(usize, usize)) {
        note(self as *const Tiles as usize, self.bytes);
        for c in &self.cells {
            for f in &c.fills {
                f.shader.holds(note);
                if let Some(m) = &f.smask {
                    note(m.data.as_ptr() as usize, std::mem::size_of_val(&m.data[..]));
                }
            }
        }
        if let Some(whole) = self.whole.get() {
            whole.holds(note);
        }
    }

    fn ready(&self) {
        self.whole();
    }

    /// What hides is told by the pixels alone: they are all made for it, once, and kept.
    fn hides(&self, r: IRect) -> bool {
        self.whole().hides(r)
    }

    fn show(&self, y: i32, x0: i32, n: usize, until: i32, with: &mut dyn FnMut(&[f32])) -> bool {
        let r = &self.rect;
        if y < r.y0 || y >= r.y1 || x0 < r.x0 || n > (r.x1 - x0).max(0) as usize {
            return false;
        }
        if let Some(whole) = self.whole.get() {
            return whole.show(y, x0, n, until, with);
        }
        let w = r.width() as usize;
        // Taken out while it is used: what is asked of the cells may come back here.
        let mut k = MADE.with(|m| m.take());
        if k.id != self.id || y < k.y0 || y >= k.y1 {
            // The rows that are to be asked for, of the run that this one is in.
            let run = r.y0 + ((y - r.y0) / self.most + 1) * self.most;
            let end = until.min(r.y1).min(run).max(y + 1);
            k.id = 0;
            self.draw(y..end, &mut k.px, &mut k.row, &mut k.ink, &mut k.veil);
            (k.id, k.y0, k.y1) = (self.id, y, end);
        }
        let at = ((y - k.y0) as usize * w + (x0 - r.x0) as usize) * 4;
        with(&k.px[at..at + n * 4]);
        MADE.with(|m| m.replace(k));
        true
    }

    fn row(&self, y: i32, x0: i32, out: &mut [f32]) {
        let r = &self.rect;
        let n = out.len() / 4;
        let (a, b) = (x0.max(r.x0), x0.saturating_add(n as i32).min(r.x1));
        if y < r.y0 || y >= r.y1 || a >= b {
            out.fill(0.0);
            return;
        }
        let (from, to) = ((a - x0) as usize * 4, (b - x0) as usize * 4);
        out[..from].fill(0.0);
        out[to..].fill(0.0);
        let mid = &mut out[from..to];
        self.show(y, a, (b - a) as usize, i32::MAX, &mut |src| mid.copy_from_slice(src));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use h1_core::raster::{FillRule, Raster};

    use super::*;
    use crate::canvas::{Blend, Canvas, Clip, Mask, Paint, SoftMask, Source};

    /// Colours that can wait: made from the place of each pixel, some letting what is under them
    /// be seen, and nothing outside `rect`.
    struct Wave {
        rect: IRect,
        k: u32,
        /// Whether all are opaque.
        solid: bool,
        /// Whether it shows what it would write.
        shows: bool,
    }

    impl Wave {
        fn at(&self, x: i32, y: i32) -> [f32; 4] {
            let h = (x as u32).wrapping_mul(0x9e37_79b1) ^ (y as u32).wrapping_mul(0x85eb_ca6b) ^ self.k.wrapping_mul(0xc2b2_ae35);
            let h = (h ^ h >> 15).wrapping_mul(0x2c1b_3c6d);
            let v = |s: u32| ((h >> s) & 0xff) as f32 / 255.0;
            [v(0), v(8), v(16), if self.solid || h >> 30 != 0 { 1.0 } else { v(22) }]
        }
    }

    impl Shader for Wave {
        fn row(&self, y: i32, x0: i32, out: &mut [f32]) {
            let r = &self.rect;
            for (i, o) in out.chunks_exact_mut(4).enumerate() {
                let x = x0 + i as i32;
                let inside = x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1;
                o.copy_from_slice(&if inside { self.at(x, y) } else { [0.0; 4] });
            }
        }

        fn show(&self, y: i32, x0: i32, n: usize, _until: i32, with: &mut dyn FnMut(&[f32])) -> bool {
            if self.shows {
                let mut px = vec![0.0; n * 4];
                self.row(y, x0, &mut px);
                with(&px);
            }
            self.shows
        }

        fn light(&self) -> bool {
            true
        }
    }

    fn same(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
    }

    /// The pixels a box touches, and how much of each is inside it.
    fn edge(raster: &mut Raster, b: [f64; 4], region: IRect) -> (IRect, Cov) {
        let tb = IRect { x0: b[0].floor() as i32, y0: b[1].floor() as i32, x1: b[2].ceil() as i32, y1: b[3].ceil() as i32 }.intersect(&region);
        raster.begin(tb);
        raster.polygon(&[[b[0], b[1]], [b[2], b[1]], [b[2], b[3]], [b[0], b[3]]]);
        (tb, raster.finish(FillRule::NonZero))
    }

    /// Cells of `size` every `step`, from `from` on, over `region`: each of one to three fills, of
    /// all its pixels or of those of a shape, opaque or not.
    fn cells(region: IRect, from: [f64; 2], size: [f64; 2], step: [f64; 2], solid: bool) -> Vec<Cell> {
        let mut raster = Raster::new();
        let mut out = Vec::new();
        let (mut y, mut k) = (from[1], 0u32);
        while y < region.y1 as f64 {
            let mut x = from[0];
            while x < region.x1 as f64 {
                let (rect, cov) = edge(&mut raster, [x, y, x + size[0], y + size[1]], region);
                x += step[0];
                if rect.is_empty() {
                    continue;
                }
                k += 1;
                let mut fills = Vec::new();
                for i in 0..if solid { 1 } else { 1 + k % 3 } {
                    let wave: Arc<dyn Shader> = Arc::new(Wave { rect, k: k * 4 + i, solid, shows: (k + i) % 2 == 0 });
                    let (lim, cov) = if i == 0 {
                        (rect, Cov::rect(rect))
                    } else {
                        // Under a clip that is not of whole pixels, and less than the cell.
                        let (w, h) = (rect.width() as f64, rect.height() as f64);
                        let (x0, y0) = (rect.x0 as f64 + 0.3 * w, rect.y0 as f64 + 0.2 * h);
                        let lim = IRect { x1: rect.x1 - 1, ..rect };
                        raster.begin(lim);
                        raster.polygon(&[[x0, y0], [x0 + 0.6 * w, y0 + 0.1 * h], [x0 + 0.2 * w, y0 + 0.7 * h]]);
                        (lim, raster.finish(FillRule::NonZero))
                    };
                    fills.push(Listed { cov: Arc::new(cov), lim, shader: wave, alpha: if solid || i == 0 { 1.0 } else { 0.6 }, smask: None });
                }
                out.push(Cell { rect, edge: cov, fills });
            }
            y += step[1];
        }
        out
    }

    /// The cells painted one by one and laid on the pixels of the whole: the way of all others.
    fn painted(region: IRect, additive: bool, cells: Vec<Cell>) -> LayerShader {
        let mut acc = vec![0.0f32; region.width() as usize * region.height() as usize * 4];
        for c in cells {
            let made = Canvas::of_listed(c.rect, c.fills);
            lay_cell(&mut acc, region, &made.layers[0], &c.edge, additive);
        }
        LayerShader::from_premul(region, acc)
    }

    /// Row `y` of both, whole and in part, shown and written.
    #[track_caller]
    fn same_row(a: &dyn Shader, b: &dyn Shader, region: IRect, y: i32, until: i32) {
        let w = region.width() as usize;
        for (x0, n) in [(region.x0, w), (region.x0 + w as i32 / 3, w / 2), (region.x1 - 1, 1)] {
            let (mut pa, mut pb) = (Vec::new(), Vec::new());
            assert!(a.show(y, x0, n, until, &mut |p| pa.extend_from_slice(p)));
            assert!(b.show(y, x0, n, until, &mut |p| pb.extend_from_slice(p)));
            assert!(pa.len() == n * 4 && same(&pa, &pb), "row {y} from {x0}, {n} pixels");
        }
        // Beyond both ends, where there is nothing.
        let (mut pa, mut pb) = (vec![7.0f32; (w + 5) * 4], vec![3.0f32; (w + 5) * 4]);
        a.row(y, region.x0 - 2, &mut pa);
        b.row(y, region.x0 - 2, &mut pb);
        assert!(same(&pa, &pb), "row {y} written");
    }

    /// Layouts: cells side by side with edges that are not those of the pixels, cells that lie on
    /// each other, and cells large enough for the threads to share their rows.
    fn layouts() -> Vec<(IRect, bool, [f64; 2], [f64; 2], [f64; 2], bool)> {
        let small = IRect { x0: -7, y0: 11, x1: 143, y1: 131 };
        let large = IRect { x0: 3, y0: -5, x1: 1403, y1: 595 };
        vec![
            (small, true, [-20.25, 2.5], [37.5, 25.25], [37.5, 25.25], false),
            (small, false, [-20.25, 2.5], [37.5, 25.25], [29.0, 17.75], false),
            (small, true, [-7.0, 11.0], [30.0, 24.0], [30.0, 24.0], true),
            (small, true, [-7.0, 11.0], [30.0, 24.0], [41.0, 30.0], true),
            (large, true, [-100.5, -40.25], [700.25, 300.5], [700.25, 300.5], false),
            (large, false, [-100.5, -40.25], [700.25, 300.5], [650.0, 280.0], false),
        ]
    }

    #[test]
    fn cells_kept_as_their_paint_give_the_pixels_of_painted_ones() {
        for (region, additive, from, size, step, solid) in layouts() {
            let want = painted(region, additive, cells(region, from, size, step, solid));
            let got = Tiles::new(region, additive, cells(region, from, size, step, solid));
            let what = format!("{region:?} {additive} {size:?} {step:?}");
            // The large ones in several goes, the small ones in one.
            assert!(!got.cells.is_empty() && (got.reach.len() > 1) == (region.width() > 1000), "{what}");
            // In order, a row at a time and as many as there are; from the last to the first; and
            // any.
            for y in region.y0..region.y1 {
                same_row(&want, &got, region, y, y + 1);
            }
            for y in region.y0..region.y1 {
                same_row(&want, &got, region, y, region.y1);
            }
            for y in (region.y0..region.y1).rev() {
                same_row(&want, &got, region, y, i32::MAX);
            }
            for i in 0..region.height() {
                same_row(&want, &got, region, region.y0 + (i * 37) % region.height(), region.y0 + i);
            }
            assert!(got.whole.get().is_none(), "{what}");
            // What they hide, which takes all the pixels; and the rows again, now from those.
            let (w, h) = (region.width(), region.height());
            let mut hidden = 0;
            for (x0, y0, x1, y1) in [(0, 0, w, h), (1, 1, w - 1, h - 1), (w / 3, h / 3, w / 2, h / 2), (0, h / 2, w, h / 2 + 1), (w / 2, 0, w / 2 + 1, h), (5, 5, 5, 9)] {
                let r = IRect { x0: region.x0 + x0, y0: region.y0 + y0, x1: region.x0 + x1, y1: region.y0 + y1 };
                assert_eq!(want.hides(r), got.hides(r), "{what} {r:?}");
                hidden += want.hides(r) as usize;
            }
            // Opaque cells side by side hide all they cover; any others, nothing.
            assert_eq!(hidden > 0, solid && step == size, "{what}");
            assert!(got.whole.get().is_some(), "{what}");
            for y in region.y0..region.y1 {
                same_row(&want, &got, region, y, region.y1);
            }
            // Outside there is nothing to show.
            assert!(!got.show(region.y0 - 1, region.x0, 1, i32::MAX, &mut |_| panic!()));
            assert!(!got.show(region.y0, region.x0 - 1, 1, i32::MAX, &mut |_| panic!()));
            assert!(!got.show(region.y0, region.x0, w as usize + 1, i32::MAX, &mut |_| panic!()));
        }
    }

    #[test]
    fn every_thread_makes_its_own_rows() {
        let (region, additive, from, size, step, solid) = layouts().remove(5);
        let want = painted(region, additive, cells(region, from, size, step, solid));
        let got = Tiles::new(region, additive, cells(region, from, size, step, solid));
        let other = Tiles::new(region, true, cells(region, from, size, size, solid));
        std::thread::scope(|s| {
            for t in 0..4 {
                let (want, got, other) = (&want, &got, &other);
                s.spawn(move || {
                    for i in 0..region.height() {
                        let y = region.y0 + (i * 7 + t * 13) % region.height();
                        same_row(want, got, region, y, y + 3);
                        // The rows of another between those of this one.
                        other.show(y, region.x0, 1, y + 2, &mut |_| {});
                    }
                });
            }
        });
        // When all the pixels are asked for at once, as many threads make them.
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| assert_eq!(got.hides(region), want.hides(region)));
            }
        });
        for y in region.y0..region.y1 {
            same_row(&want, &got, region, y, region.y1);
        }
    }

    #[test]
    fn a_canvas_that_puts_fills_off_paints_what_one_that_does_not() {
        let rect = IRect { x0: 4, y0: -3, x1: 700, y1: 277 };
        let paint = |c: &mut Canvas, light: usize, blend: Blend, then: bool| {
            for i in 0..light as i32 {
                let lim = IRect { x0: 9 + i, y0: i, x1: 650 - 3 * i, y1: 200 + i };
                let wave: Arc<dyn Shader> = Arc::new(Wave { rect: lim, k: i as u32, solid: false, shows: i % 2 == 0 });
                c.fill_clip(&Clip::rect(lim), &Paint { src: Source::Shader(&wave), alpha: [1.0, 0.5, 0.0][i as usize % 3], blend, smask: None });
            }
            if then {
                let p = Paint { src: Source::Solid([1.0, 0.25, 0.0]), alpha: 0.7, blend: Blend::Normal, smask: None };
                c.fill(&Cov::rect(IRect { x0: 0, y0: 0, x1: 300, y1: 100 }), &Clip::rect(rect), &p);
            }
        };
        let direct = |light: usize, blend: Blend, then: bool| {
            let mut c = Canvas::transparent(rect);
            paint(&mut c, light, blend, then);
            c
        };
        // Put off, and painted when they are asked for: those of no opacity are not even kept.
        let mut c = Canvas::listing(rect);
        paint(&mut c, 6, Blend::Normal, false);
        assert!(c.layers[0].px.is_empty());
        let fills = c.take_listed().expect("put off");
        assert_eq!(fills.len(), 4);
        assert!(same(&Canvas::of_listed(rect, fills).layers[0].px, &direct(6, Blend::Normal, false).layers[0].px));
        // Painted as soon as anything else comes: other paint, paint laid another way, or more
        // fills than are worth keeping.
        for (light, blend, then) in [(6, Blend::Normal, true), (0, Blend::Normal, true), (3, Blend::Multiply, false), (60, Blend::Normal, false)] {
            let mut c = Canvas::listing(rect);
            paint(&mut c, light, blend, then);
            assert!(c.take_listed().is_none(), "{light} {then}");
            assert!(same(&c.layers[0].px, &direct(light, blend, then).layers[0].px), "{light} {then}");
        }
        // Nothing at all painted is nothing put off, and a canvas with nothing on it.
        let mut c = Canvas::listing(rect);
        assert!(c.take_listed().is_some_and(|f| f.is_empty()));
        assert!(Canvas::of_listed(rect, Vec::new()).layers[0].px.iter().all(|&v| v == 0.0));
    }

    /// A soft mask over `rect` less a margin, that lets through all, some or nothing in turns, and
    /// half beyond.
    fn veil(rect: IRect) -> Arc<SoftMask> {
        let r = IRect { x0: rect.x0 + 7, y0: rect.y0 + 5, x1: rect.x1 - 9, y1: rect.y1 - 4 };
        let data = (0..r.width() as usize * r.height() as usize).map(|i| [0.0, 0.25, 1.0, 0.625][(i * 7 + i / 13) % 4]).collect();
        Arc::new(SoftMask { rect: r, data, outside: 0.5 })
    }

    /// A shape with no edge along the pixels, inside `lim`.
    fn slanted(raster: &mut Raster, lim: IRect, k: f64) -> Cov {
        raster.begin(lim);
        let (x, y, w, h) = (lim.x0 as f64, lim.y0 as f64, lim.width() as f64, lim.height() as f64);
        raster.polygon(&[[x + 0.3 + k, y + 0.4], [x + w - 0.6, y + 0.1 * h + k], [x + 0.8 * w, y + h - 0.3], [x + 0.1 * w, y + 0.7 * h]]);
        raster.finish(FillRule::NonZero)
    }

    /// Fills `count` times inside `within`, all with paint that can wait: colours for each pixel,
    /// with a soft mask or with none, and plain colours through the mask; all the clip, a shape
    /// that shares its edges and one that does not; through a clip of whole pixels and through
    /// one that is not.
    fn veiled(c: &mut Canvas, within: IRect, mask: &Arc<SoftMask>, count: usize) {
        let mut raster = Raster::new();
        let through = Clip::rect(within).intersect(slanted(&mut raster, IRect { x0: within.x0 + 30, y0: within.y0 + 8, x1: within.x1 - 60, y1: within.y1 - 11 }, 3.0));
        for i in 0..count {
            let k = i as i32;
            let lim = IRect { x0: within.x0 + 5 * k, y0: within.y0 + 2 * k, x1: within.x1 - 11 * k, y1: within.y1 - 3 * k };
            let wave: Arc<dyn Shader> = Arc::new(Wave { rect: lim, k: i as u32, solid: i % 2 == 0, shows: i % 3 == 0 });
            let src = if i % 4 == 3 { Source::Solid([0.2, 0.9, 0.4]) } else { Source::Shader(&wave) };
            let p = Paint { src, alpha: [1.0, 0.5][i % 2], blend: Blend::Normal, smask: (i != 1).then_some(mask) };
            let clip = if i % 3 == 2 { through.clone() } else { Clip::rect(lim) };
            match i % 3 {
                0 => c.fill_clip(&clip, &p),
                1 => c.fill_mask(Mask::Cov(slanted(&mut raster, lim, 1.5)), &clip, &p),
                _ => c.fill_mask(Mask::Lone(slanted(&mut raster, lim, 0.0)), &clip, &p),
            }
        }
    }

    #[test]
    fn fills_through_a_soft_mask_wait_as_the_others_do() {
        let rect = IRect { x0: 4, y0: -3, x1: 700, y1: 277 };
        let mask = veil(rect);
        let mut direct = Canvas::transparent(rect);
        veiled(&mut direct, rect, &mask, 7);
        // Something of every kind of them is there.
        assert!(direct.layers[0].px.chunks_exact(4).filter(|p| p[3] > 0.0 && p[3] < 1.0).count() > 1000);
        let mut c = Canvas::listing(rect);
        veiled(&mut c, rect, &mask, 7);
        assert!(c.layers[0].px.is_empty());
        let fills = c.take_listed().expect("put off");
        assert_eq!(fills.len(), 7);
        assert_eq!(fills.iter().filter(|f| f.smask.is_some()).count(), 6);
        assert!(same(&Canvas::of_listed(rect, fills).layers[0].px, &direct.layers[0].px));
        // As the one cell of a pattern they are the same pixels, made a few rows at a time.
        let mut c = Canvas::listing(rect);
        veiled(&mut c, rect, &mask, 7);
        let got = Tiles::new(rect, true, vec![Cell { rect, edge: Cov::rect(rect), fills: c.take_listed().unwrap() }]);
        let want = LayerShader::from_premul(rect, direct.layers[0].px.clone());
        for y in rect.y0..rect.y1 {
            same_row(&want, &got, rect, y, rect.y1);
        }
        let mut held = 0;
        got.holds(&mut |_, bytes| held += bytes);
        assert!(held >= std::mem::size_of_val(&mask.data[..]));
        // A plain colour with no mask is painted when it comes, and so is all that waited.
        for mask_last in [false, true] {
            let last = |c: &mut Canvas| {
                let p = Paint { src: Source::Solid([1.0, 0.25, 0.0]), alpha: 0.7, blend: Blend::Normal, smask: mask_last.then_some(&mask) };
                c.fill_mask(Mask::Cov(slanted(&mut Raster::new(), rect, 9.0)), &Clip::rect(rect), &p);
            };
            let (mut c, mut direct) = (Canvas::listing(rect), Canvas::transparent(rect));
            veiled(&mut c, rect, &mask, 4);
            veiled(&mut direct, rect, &mask, 4);
            last(&mut c);
            last(&mut direct);
            let fills = c.take_listed();
            assert_eq!(fills.is_some(), mask_last);
            let px = match fills {
                Some(fills) => Canvas::of_listed(rect, fills).layers.remove(0).px,
                None => c.layers.remove(0).px,
            };
            assert!(same(&px, &direct.layers[0].px), "{mask_last}");
        }
    }

    /// The values of a soft mask made a few rows at a time from its group painted alone, as its
    /// paint or as its pixels, are those of painting the group on what the mask has behind it and
    /// reading that.
    #[test]
    fn the_values_of_a_soft_mask_are_those_of_its_group_painted() {
        // Small enough for one thread, and large enough for all of them.
        for rect in [IRect { x0: -6, y0: 3, x1: 150, y1: 90 }, IRect { x0: 4, y0: -3, x1: 1300, y1: 577 }] {
            let lim = IRect { x0: rect.x0 + 9, y0: rect.y0 + 4, x1: rect.x1 - 13, y1: rect.y1 - 7 };
            let mask = veil(lim);
            let mut raster = Raster::new();
            let shaped = Clip::rect(lim).intersect(slanted(&mut raster, lim, 2.0));
            let square = |v: f32| v * v;
            let plain = |v: f32| v;
            let cases: [(Option<[f32; 3]>, &Clip, &(dyn Fn(f32) -> f32 + Sync)); 4] =
                [(Some([0.2, 0.5, 0.9]), &Clip::rect(lim), &plain), (Some([1.0, 1.0, 1.0]), &shaped, &square), (None, &Clip::rect(lim), &square), (None, &shaped, &plain)];
            for (backdrop, clip, apply) in cases {
                // The way of a canvas: the backdrop, the group on it, and the values read from that.
                let mut c = Canvas::transparent(rect);
                if let Some(b) = backdrop {
                    for p in c.layers[0].px.chunks_exact_mut(4) {
                        p.copy_from_slice(&[b[0], b[1], b[2], 1.0]);
                    }
                }
                c.push_group(lim, true, false, false);
                veiled(&mut c, lim, &mask, 6);
                c.pop_group(clip, 1.0, Blend::Normal, None);
                let want: Vec<f32> = c.layers[0]
                    .px
                    .chunks_exact(4)
                    .map(|p| apply(if backdrop.is_some() { 0.3 * p[0] + 0.59 * p[1] + 0.11 * p[2] } else { p[3] }.clamp(0.0, 1.0)))
                    .collect();
                assert!(want.iter().any(|&v| v > 0.3) && want.iter().any(|&v| v < 0.2));
                // The group alone, as its pixels.
                let mut alone = Canvas::transparent(rect);
                veiled(&mut alone, lim, &mask, 6);
                let through = alone.resolve_clip(clip, lim);
                assert_eq!(through.is_some(), !clip.is_rect());
                let got = mask_values(rect, lim, &Alone::Painted(&alone.layers[0]), through.as_deref(), backdrop, apply);
                assert!(same(&got, &want), "painted {rect:?} {backdrop:?}");
                // And as the paint it is of.
                let mut alone = Canvas::listing(rect);
                veiled(&mut alone, lim, &mask, 6);
                let fills = alone.take_listed().expect("put off");
                let got = mask_values(rect, lim, &Alone::Waits(&fills), through.as_deref(), backdrop, apply);
                assert!(same(&got, &want), "waiting {rect:?} {backdrop:?}");
                // A group that reaches nothing leaves what was behind.
                let got = mask_values(rect, IRect::EMPTY, &Alone::Waits(&[]), None, backdrop, apply);
                let behind = apply(backdrop.map_or(0.0, |b| (0.3 * b[0] + 0.59 * b[1] + 0.11 * b[2]).clamp(0.0, 1.0)));
                assert!(got.len() == want.len() && got.iter().all(|v| v.to_bits() == behind.to_bits()));
            }
        }
    }

    /// A fill with a colour for each pixel is the same whether the threads share its rows or one
    /// paints them all: each row is the colours over what was there, weighted by the coverage.
    #[test]
    fn rows_shared_among_threads_are_the_rows_of_one() {
        for (w, h) in [(40, 30), (900, 400)] {
            let rect = IRect { x0: -5, y0: 2, x1: -5 + w, y1: 2 + h };
            let mut raster = Raster::new();
            raster.begin(rect);
            let (x, y, w, h) = (rect.x0 as f64, rect.y0 as f64, w as f64, h as f64);
            raster.polygon(&[[x + 0.3, y + 0.4], [x + w - 0.6, y + 0.1 * h], [x + 0.8 * w, y + h - 0.3], [x + 0.1 * w, y + 0.7 * h]]);
            let cov = raster.finish(FillRule::NonZero);
            for shows in [false, true] {
                let wave: Arc<dyn Shader> = Arc::new(Wave { rect, k: 9, solid: false, shows });
                let mut c = Canvas::transparent(rect);
                for alpha in [1.0, 0.4] {
                    c.fill_with_cov(&cov, rect, None, &Paint { src: Source::Shader(&wave), alpha, blend: Blend::Normal, smask: None });
                }
                let mut want = vec![0.0f32; c.layers[0].px.len()];
                let mut made = Vec::new();
                for alpha in [1.0, 0.4] {
                    for y in rect.y0..rect.y1 {
                        for r in cov.row(y) {
                            let n = (r.x1 - r.x0) as usize;
                            made.clear();
                            made.resize(n * 4, 0.0);
                            wave.row(y, r.x0, &mut made);
                            let at = ((y - rect.y0) as usize * rect.width() as usize + (r.x0 - rect.x0) as usize) * 4;
                            let s = match cov.span(r) {
                                Span::Solid => None,
                                Span::Aa(v) => Some(v),
                            };
                            over(&mut want[at..at + n * 4], &made, alpha, s);
                        }
                    }
                }
                assert!(same(&c.layers[0].px, &want), "{w}x{h} {shows}");
            }
        }
    }
}
