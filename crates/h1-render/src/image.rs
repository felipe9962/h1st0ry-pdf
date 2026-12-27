//! Images. The samples come from h1-image already averaged over the pixels they cover; here they are
//! placed on the page: upright ones pixel by pixel, the rest through a texture.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use h1_core::geom::{IRect, Matrix, Rect};
use h1_core::object::{Dict, Object, Stream};
use h1_core::path::Path;
use h1_core::raster::FillRule;
use h1_image::{Image, Rows, Straight};

use super::{Cat, Interp, MAX_SAVED, Res, args};
use crate::canvas::{Paint, Shader, Source};
use crate::content::ContentLexer;
use crate::tape::BAND_VALUES;
use crate::tex::{LayerShader, OPAQUE};

/// Images remembered between uses.
const MAX_IMAGES: usize = 4096;
/// Texels of the texture of a turned image.
const MAX_TEXELS: f64 = 4_194_304.0;
/// A slant below this many pixels across the whole image counts as none.
const UPRIGHT: f64 = 1e-3;
/// How much content after an image is looked through for the others it draws, how many of them
/// are decoded at once, and the most pixels of samples that are decoded so before they are drawn.
const IMAGES_SOUGHT_IN: usize = 1 << 18;
const IMAGES_ABREAST: usize = 64;
const IMAGES_AHEAD: u64 = 1 << 25;
/// Rows of the device that one thread puts the way the device runs at a time, of an image that is
/// mirrored, and the pixels below which one thread does all of them.
const TURN_ROWS: usize = 32;
const TURN_ALONE: usize = 1 << 16;

/// The texels of an image at any angle, premultiplied RGBA. A pixel takes in a few of them at the
/// most, two or three each way, so they are added up as they are, each for the part of it that the
/// pixel has: there is no table of sums to make first, nor to keep.
struct Texels {
    w: usize,
    h: usize,
    px: Vec<f32>,
}

impl Texels {
    /// `None` when the pixels are not `w` × `h`.
    fn new(px: Vec<f32>, w: usize, h: usize) -> Option<Texels> {
        (w > 0 && h > 0 && px.len() == w * h * 4).then_some(Texels { w, h, px })
    }

    /// Mean premultiplied colour over the box, in texel units: what lies off the texels is nothing.
    #[inline]
    fn mean(&self, x0: f64, y0: f64, x1: f64, y1: f64) -> [f32; 4] {
        let area = (x1 - x0) * (y1 - y0);
        if !(area > 0.0) || !area.is_finite() {
            return [0.0; 4];
        }
        let (w, h) = (self.w as f64, self.h as f64);
        let (cx0, cx1) = (x0.clamp(0.0, w), x1.clamp(0.0, w));
        let (cy0, cy1) = (y0.clamp(0.0, h), y1.clamp(0.0, h));
        if cx0 >= cx1 || cy0 >= cy1 {
            return [0.0; 4];
        }
        // The texels the box reaches, and how much of the first and of the last of them it has
        // each way: those between are whole.
        let (i0, i1) = (cx0 as usize, (cx1.ceil() as usize).min(self.w));
        let (j0, j1) = (cy0 as usize, (cy1.ceil() as usize).min(self.h));
        let part = |lo: f64, hi: f64, at: usize| hi.min((at + 1) as f64) - lo.max(at as f64);
        let mut sum = [0.0f64; 4];
        for j in j0..j1 {
            let row = self.px[(j * self.w + i0) * 4..(j * self.w + i1) * 4].as_chunks::<4>().0;
            let mut acc = [0.0f64; 4];
            for (i, t) in row.iter().enumerate() {
                let wx = part(cx0, cx1, i0 + i);
                for q in 0..4 {
                    acc[q] += wx * t[q] as f64;
                }
            }
            let wy = part(cy0, cy1, j);
            for q in 0..4 {
                sum[q] += wy * acc[q];
            }
        }
        let k = 1.0 / area;
        std::array::from_fn(|q| (sum[q] * k).max(0.0) as f32)
    }
}

/// A texture seen through an affine map; boxes are cut to the texture, so its border does not fade.
struct TexView {
    tex: Texels,
    /// Device space to texel space.
    inv: Matrix,
    hu: f64,
    hv: f64,
}

impl TexView {
    fn new(tex: Texels, inv: Matrix) -> TexView {
        // A pixel becomes a parallelogram; a box of its area and proportions stands in for it.
        let mut hu = 0.5 * (inv.a.abs() + inv.c.abs());
        let mut hv = 0.5 * (inv.b.abs() + inv.d.abs());
        let bound = 4.0 * hu * hv;
        let area = inv.det().abs();
        if bound > 0.0 && area > 0.0 && area < bound {
            let s = (area / bound).sqrt();
            hu *= s;
            hv *= s;
        }
        TexView { tex, inv, hu: hu.max(1e-3), hv: hv.max(1e-3) }
    }
}

/// `[lo, hi]` cut to `[0, size]`, never thinner than `min`.
fn cut(lo: f64, hi: f64, size: f64, min: f64) -> (f64, f64) {
    let (a, b) = (lo.clamp(0.0, size), hi.clamp(0.0, size));
    if b - a >= min {
        return (a, b);
    }
    let mid = (0.5 * (lo + hi)).clamp(0.5 * min, (size - 0.5 * min).max(0.5 * min));
    ((mid - 0.5 * min).max(0.0), (mid + 0.5 * min).min(size))
}

impl Shader for TexView {
    fn holds(&self, note: &mut dyn FnMut(usize, usize)) {
        note(self.tex.px.as_ptr() as usize, std::mem::size_of_val(&self.tex.px[..]));
    }

    fn row(&self, y: i32, x0: i32, out: &mut [f32]) {
        let m = &self.inv;
        let (w, h) = (self.tex.w as f64, self.tex.h as f64);
        let fy = y as f64 + 0.5;
        for (i, o) in out.chunks_exact_mut(4).enumerate() {
            let fx = (x0 + i as i32) as f64 + 0.5;
            let u = m.a * fx + m.c * fy + m.e;
            let v = m.b * fx + m.d * fy + m.f;
            if !(u.is_finite() && v.is_finite()) {
                o.fill(0.0);
                continue;
            }
            let (u0, u1) = cut(u - self.hu, u + self.hu, w, 2e-3);
            let (v0, v1) = cut(v - self.hv, v + self.hv, h, 2e-3);
            let c = self.tex.mean(u0, v0, u1, v1);
            if c[3] > 1e-6 {
                let k = 1.0 / c[3];
                o[0] = (c[0] * k).min(1.0);
                o[1] = (c[1] * k).min(1.0);
                o[2] = (c[2] * k).min(1.0);
                o[3] = c[3].min(1.0);
            } else {
                o.fill(0.0);
            }
        }
    }
}

/// An image whose rows run along those of the device, drawn from its samples as its rows are asked
/// for, a few at a time: its pixels are never all held, and they are those of a [`LayerShader`] made
/// of the whole of it.
struct ImageRows {
    rect: IRect,
    rows: Rows,
    /// Whether its columns run from the right of the device to the left, and whether its rows run
    /// from the bottom up: the rows that are drawn are then put the other way round.
    back: (bool, bool),
    /// What tells it from every other there has been.
    id: u64,
    /// As that of a [`LayerShader`].
    solid: OnceLock<IRect>,
}

/// The rows of an image that a thread made last: those of the band that it is painting.
#[derive(Default)]
struct Kept {
    /// Whose they are; nobody's at zero.
    id: u64,
    y0: i32,
    y1: i32,
    px: Vec<f32>,
}

thread_local! {
    static KEPT: RefCell<Kept> = RefCell::new(Kept::default());
}

/// Images drawn by rows so far.
static DRAWN: AtomicU64 = AtomicU64::new(0);

impl ImageRows {
    fn new(rect: IRect, rows: Rows, back: (bool, bool)) -> ImageRows {
        ImageRows { rect, rows, back, id: DRAWN.fetch_add(1, Ordering::Relaxed) + 1, solid: OnceLock::new() }
    }

    /// The part of `rect` left when the rows and columns at its edges that let something be seen
    /// through them are taken away.
    fn solid(&self) -> IRect {
        *self.solid.get_or_init(|| {
            let r = self.rect;
            let (across, down) = self.rows.covers();
            let (w, h) = (across.len(), down.len());
            if w == 0 || h == 0 || self.rows.veiled() {
                return IRect::EMPTY;
            }
            let hides = |x: usize, y: usize| (across[x] * down[y]) as f32 >= OPAQUE;
            let (mx, my) = (w / 2, h / 2);
            let (Some(x0), Some(y0)) = ((0..w).find(|&x| hides(x, my)), (0..h).find(|&y| hides(mx, y))) else {
                return IRect::EMPTY;
            };
            let x1 = (x0..w).rev().find(|&x| hides(x, my)).map_or(x0, |x| x + 1);
            let y1 = (y0..h).rev().find(|&y| hides(mx, y)).map_or(y0, |y| y + 1);
            // The opacity of a pixel is that of its column times that of its row: where the least
            // of the ones and the least of the others make a pixel that hides, every pixel does.
            let least = |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min);
            if ((least(&across[x0..x1]) * least(&down[y0..y1])) as f32) < OPAQUE {
                return IRect::EMPTY;
            }
            // Counted so far as the image has them; on the device from the other end when it is
            // the other way round.
            let (x0, x1) = if self.back.0 { (w - x1, w - x0) } else { (x0, x1) };
            let (y0, y1) = if self.back.1 { (h - y1, h - y0) } else { (y0, y1) };
            IRect { x0: r.x0 + x0 as i32, y0: r.y0 + y0 as i32, x1: r.x0 + x1 as i32, y1: r.y0 + y1 as i32 }
        })
    }
}

impl Shader for ImageRows {
    fn holds(&self, note: &mut dyn FnMut(usize, usize)) {
        let (id, bytes) = self.rows.held();
        note(id, bytes);
    }

    fn hides(&self, r: IRect) -> bool {
        let s = self.solid();
        !r.is_empty() && r.x0 >= s.x0 && r.y0 >= s.y0 && r.x1 <= s.x1 && r.y1 <= s.y1
    }

    fn light(&self) -> bool {
        true
    }

    fn show(&self, y: i32, x0: i32, n: usize, until: i32, with: &mut dyn FnMut(&[f32])) -> bool {
        let r = &self.rect;
        if y < r.y0 || y >= r.y1 || x0 < r.x0 || n > (r.x1 - x0).max(0) as usize {
            return false;
        }
        let w = r.width() as usize;
        KEPT.with(|k| {
            let k = &mut *k.borrow_mut();
            if k.id != self.id || y < k.y0 || y >= k.y1 {
                // The rows that are to be asked for, and no more of them than a band of the tape has.
                let most = (BAND_VALUES as usize / (4 * w)).max(1) as i32;
                let end = until.min(r.y1).min(y.saturating_add(most)).max(y + 1);
                k.id = 0;
                k.px.resize((end - y) as usize * w * 4, 0.0);
                let (a, b) = ((y - r.y0) as usize, (end - r.y0) as usize);
                let h = r.height() as usize;
                self.rows.draw(if self.back.1 { h - b..h - a } else { a..b }, &mut k.px);
                match self.back {
                    (false, false) => {}
                    // Every pixel the other way round is both at once.
                    (true, true) => k.px.as_chunks_mut::<4>().0.reverse(),
                    (true, false) => k.px.chunks_exact_mut(w * 4).for_each(|row| row.as_chunks_mut::<4>().0.reverse()),
                    (false, true) => {
                        let n = b - a;
                        for i in 0..n / 2 {
                            let (head, tail) = k.px.split_at_mut((n - 1 - i) * w * 4);
                            head[i * w * 4..][..w * 4].swap_with_slice(&mut tail[..w * 4]);
                        }
                    }
                }
                (k.id, k.y0, k.y1) = (self.id, y, end);
            }
            let at = ((y - k.y0) as usize * w + (x0 - r.x0) as usize) * 4;
            with(&k.px[at..at + n * 4]);
        });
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

/// An image whose rows run down the columns of the device, with its pixels kept the way the image
/// runs. The rows of the device are put together as they are asked for, a few at a time and by
/// whoever paints them: they are never all held that way, and they are those of a [`LayerShader`]
/// made of the whole of it.
struct Turned {
    rect: IRect,
    /// Straight RGBA: a row for each column of `rect`, of as many pixels as `rect` has rows.
    data: Vec<f32>,
    /// Whether the rows of the image run from the right of the device to the left, and whether
    /// its columns run from the bottom up.
    back: (bool, bool),
    /// What tells it from every other there has been.
    id: u64,
    /// As that of a [`LayerShader`].
    solid: OnceLock<IRect>,
}

impl Turned {
    /// `None` when the pixels are not those of `rect`.
    fn new(rect: IRect, data: Vec<f32>, back: (bool, bool)) -> Option<Turned> {
        let (w, h) = (rect.width().max(0) as usize, rect.height().max(0) as usize);
        (w > 0 && h > 0 && data.len() == w * h * 4)
            .then(|| Turned { rect, data, back, id: DRAWN.fetch_add(1, Ordering::Relaxed) + 1, solid: OnceLock::new() })
    }

    /// The row of the image that column `x` of `rect` is.
    #[inline(always)]
    fn line(&self, x: usize) -> &[f32] {
        let (w, h) = (self.rect.width() as usize, self.rect.height() as usize);
        &self.data[(if self.back.0 { w - 1 - x } else { x }) * h * 4..][..h * 4]
    }

    /// The part of `rect` left when the rows and columns at its edges that let something be seen
    /// through them are taken away, if nothing in it does.
    fn solid(&self) -> IRect {
        *self.solid.get_or_init(|| {
            let r = self.rect;
            let (w, h) = (r.width() as usize, r.height() as usize);
            let hides = |x: usize, y: usize| self.line(x)[(if self.back.1 { h - 1 - y } else { y }) * 4 + 3] >= OPAQUE;
            let (mx, my) = (w / 2, h / 2);
            let (Some(x0), Some(y0)) = ((0..w).find(|&x| hides(x, my)), (0..h).find(|&y| hides(mx, y))) else {
                return IRect::EMPTY;
            };
            let x1 = (x0..w).rev().find(|&x| hides(x, my)).map_or(x0, |x| x + 1);
            let y1 = (y0..h).rev().find(|&y| hides(mx, y)).map_or(y0, |y| y + 1);
            // Column by column of the device, which is how the pixels lie.
            if !(x0..x1).all(|x| (y0..y1).all(|y| hides(x, y))) {
                return IRect::EMPTY;
            }
            IRect { x0: r.x0 + x0 as i32, y0: r.y0 + y0 as i32, x1: r.x0 + x1 as i32, y1: r.y0 + y1 as i32 }
        })
    }

    /// Rows `a..a + n` of `rect` into `out`, the way the device runs. Every column of the device
    /// gives the pixels it has in those rows, which lie together in the image.
    fn rows(&self, a: usize, n: usize, out: &mut [f32]) {
        let (w, h) = (self.rect.width() as usize, self.rect.height() as usize);
        let out = out.as_chunks_mut::<4>().0;
        for x in 0..w {
            let line = self.line(x).as_chunks::<4>().0;
            if self.back.1 {
                for (j, p) in line[h - a - n..h - a].iter().rev().enumerate() {
                    out[j * w + x] = *p;
                }
            } else {
                for (j, p) in line[a..a + n].iter().enumerate() {
                    out[j * w + x] = *p;
                }
            }
        }
    }
}

impl Shader for Turned {
    fn holds(&self, note: &mut dyn FnMut(usize, usize)) {
        note(self.data.as_ptr() as usize, std::mem::size_of_val(&self.data[..]));
    }

    fn hides(&self, r: IRect) -> bool {
        let s = self.solid();
        !r.is_empty() && r.x0 >= s.x0 && r.y0 >= s.y0 && r.x1 <= s.x1 && r.y1 <= s.y1
    }

    fn show(&self, y: i32, x0: i32, n: usize, until: i32, with: &mut dyn FnMut(&[f32])) -> bool {
        let r = &self.rect;
        if y < r.y0 || y >= r.y1 || x0 < r.x0 || n > (r.x1 - x0).max(0) as usize {
            return false;
        }
        let w = r.width() as usize;
        KEPT.with(|k| {
            let k = &mut *k.borrow_mut();
            if k.id != self.id || y < k.y0 || y >= k.y1 {
                // The rows that are to be asked for, and no more of them than a band of the tape has.
                let most = (BAND_VALUES as usize / (4 * w)).max(1) as i32;
                let end = until.min(r.y1).min(y.saturating_add(most)).max(y + 1);
                k.id = 0;
                let rows = (end - y) as usize;
                k.px.resize(rows * w * 4, 0.0);
                self.rows((y - r.y0) as usize, rows, &mut k.px);
                (k.id, k.y0, k.y1) = (self.id, y, end);
            }
            let at = ((y - k.y0) as usize * w + (x0 - r.x0) as usize) * 4;
            with(&k.px[at..at + n * 4]);
        });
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

/// The colours of one source through the opacity of another: a stencil filled with a pattern.
struct Through {
    shape: Arc<dyn Shader>,
    ink: Arc<dyn Shader>,
}

impl Shader for Through {
    fn holds(&self, note: &mut dyn FnMut(usize, usize)) {
        self.shape.holds(note);
        self.ink.holds(note);
    }

    fn row(&self, y: i32, x0: i32, out: &mut [f32]) {
        self.ink.row(y, x0, out);
        let mut shape = vec![0.0f32; out.len()];
        self.shape.row(y, x0, &mut shape);
        for (o, s) in out.chunks_exact_mut(4).zip(shape.chunks_exact(4)) {
            o[3] *= s[3];
        }
    }
}

/// Bytes of an inline image without filters, from its dictionary alone.
fn inline_len(d: &Dict) -> Option<usize> {
    let get = |short: &[u8], long: &[u8]| d.get(short).or_else(|| d.get(long));
    if get(b"F", b"Filter").is_some() {
        return None;
    }
    let side = |o: Option<&Object>| o.and_then(|o| o.as_int()).filter(|v| (1..=1 << 24).contains(v)).map(|v| v as usize);
    let w = side(get(b"W", b"Width"))?;
    let h = side(get(b"H", b"Height"))?;
    let bits = if get(b"IM", b"ImageMask").and_then(|o| o.as_bool()) == Some(true) {
        1
    } else {
        let bpc = get(b"BPC", b"BitsPerComponent").and_then(|o| o.as_int()).filter(|v| matches!(v, 1 | 2 | 4 | 8 | 16))? as usize;
        let cs = get(b"CS", b"ColorSpace")?;
        let name = match cs {
            Object::Array(a) => a.first().and_then(|o| o.as_name()).filter(|n| matches!(*n, b"I" | b"Indexed"))?,
            o => o.as_name()?,
        };
        let n = match name {
            b"G" | b"DeviceGray" | b"CalGray" | b"I" | b"Indexed" => 1,
            b"RGB" | b"DeviceRGB" | b"CalRGB" | b"Lab" => 3,
            b"CMYK" | b"DeviceCMYK" => 4,
            _ => return None,
        };
        bpc * n
    };
    w.checked_mul(bits)?.div_ceil(8).checked_mul(h)
}

/// How an image of `iw` by `ih` samples lies on the device through `ctm`: the matrix from its
/// samples, counted from the top left corner, to the device, and whether its rows run along the
/// rows of the device, or along its columns.
fn placed(iw: f64, ih: f64, ctm: &Matrix) -> Option<(Matrix, bool, bool)> {
    let m = Matrix::new(1.0 / iw, 0.0, 0.0, -1.0 / ih, 0.0, 1.0).then(ctm);
    if !m.is_finite() {
        return None;
    }
    let across = m.b.abs() * iw < UPRIGHT && m.c.abs() * ih < UPRIGHT && m.a != 0.0 && m.d != 0.0;
    let turned = m.a.abs() * iw < UPRIGHT && m.d.abs() * ih < UPRIGHT && m.b != 0.0 && m.c != 0.0;
    Some((m, across, turned))
}

/// How many samples of an image go into a pixel, along its rows and down its columns, when it
/// lies along the rows of the device or, `turned`, along its columns.
fn per_pixel(m: &Matrix, turned: bool) -> [f64; 2] {
    if turned { [1.0 / m.b.abs(), 1.0 / m.c.abs()] } else { [1.0 / m.a.abs(), 1.0 / m.d.abs()] }
}

/// Where the last `Do` of `data` ends, if there is one: no image is drawn after that.
fn last_do(data: &[u8]) -> Option<usize> {
    let mut end = data.len();
    while let Some(p) = data[..end].iter().rposition(|&b| b == b'o') {
        if p > 0 && data[p - 1] == b'D' {
            return Some(p + 1);
        }
        end = p;
    }
    None
}

impl Interp<'_> {
    /// The image of a stream, as it is remembered or read now.
    fn image_of(&mut self, s: &Arc<Stream>) -> Option<Arc<Image>> {
        let known = if s.id.num != 0 { self.cache.image(&s.id) } else { None };
        match known {
            Some(i) => i,
            None => {
                let i = Image::load(self.doc, s, self.res.as_deref()).map(Arc::new);
                if s.id.num != 0 {
                    self.cache.keep_image(s.id, i.clone(), MAX_IMAGES);
                }
                i
            }
        }
    }

    /// What there is to decode of an image before it is drawn through `ctm`, if it lies along
    /// the rows or the columns of the device and some of it may show: the image, the samples of
    /// it to a pixel, the pixels of samples to decode and whether one codec on several threads
    /// has most of them.
    fn image_wanting(&mut self, s: &Arc<Stream>, ctm: &Matrix) -> Option<(Arc<Image>, [f64; 2], u64, bool)> {
        let img = self.image_of(s)?;
        if img.width == 0 || img.height == 0 || (img.width == 1 && img.height == 1) {
            return None;
        }
        let (m, across, turned) = placed(img.width as f64, img.height as f64, ctm)?;
        if !across && !turned {
            return None;
        }
        let shown = IRect::covering(&ctm.transform_rect(&Rect::new(0.0, 0.0, 1.0, 1.0))).intersect(&self.t.canvas.rect());
        if shown.is_empty() {
            return None;
        }
        let per = per_pixel(&m, turned);
        let (work, threaded) = img.wanting(self.doc, per);
        (work > 0).then_some((img, per, work, threaded))
    }

    /// Decodes the images that the content draws from here on, several at once, when the one it is
    /// about to draw is still to be decoded. Each is otherwise decoded when the content gets to
    /// it, one after the other: a page of many images spends most of its time there, and most of
    /// that with threads that have nothing to do.
    ///
    /// The content after `lx` is read for what places an image and nothing else, with the matrix
    /// kept as the page will keep it, so each image is decoded as it will be asked for, and the
    /// page comes out the same as when they are decoded in turn. Every image is decoded by one
    /// thread: one that its codec can spread over several, and that is most of the work, is left
    /// for its turn. It is done whatever threads there are, so that their number changes nothing.
    pub(super) fn images_ahead(&mut self, first: &Arc<Stream>, lx: &ContentLexer<'_>) {
        if self.sink.is_some() || first.id.num == 0 {
            return;
        }
        let here = lx.data.as_ptr() as usize + lx.pos;
        if self.sought.0 <= here && here < self.sought.1 {
            return;
        }
        let ctm = self.t.gs.ctm;
        let Some(one) = self.image_wanting(first, &ctm) else { return };
        let rest = &lx.data[lx.pos..(lx.pos + IMAGES_SOUGHT_IN).min(lx.data.len())];
        let Some(end) = last_do(rest) else { return };
        let _p = h1_core::prof!("images.ahead");
        let mut ids = vec![first.id];
        let mut lot = vec![one];
        let mut total = lot[0].2;
        // The state as the page keeps it: the matrices saved from here on, those saved before
        // that are still to be taken back, and the saves that had no room.
        let mut ctm = ctm;
        let mut saved: Vec<Matrix> = Vec::new();
        let mut below = self.t.saved.len();
        let mut unsaved = self.t.unsaved;
        let mut ahead = ContentLexer { data: &lx.data[..lx.pos + end], pos: lx.pos };
        let mut st: Vec<Object> = Vec::with_capacity(16);
        while let Some(op) = ahead.next_op(&mut st) {
            match op {
                b"q" => {
                    if below + saved.len() >= MAX_SAVED {
                        unsaved += 1;
                    } else {
                        saved.push(ctm);
                    }
                }
                b"Q" => {
                    if unsaved > 0 {
                        unsaved -= 1;
                    } else if let Some(m) = saved.pop() {
                        ctm = m;
                    } else if below > self.t.floor {
                        below -= 1;
                        ctm = self.t.saved[below].ctm;
                    }
                }
                b"cm" => {
                    if let Some(m) = Matrix::from_slice(&args::<6>(&st)) {
                        ctm = m.then(&ctm);
                    }
                }
                b"Do" => {
                    if let Some(Object::Name(n)) = st.last()
                        && let Res::Image(s) = self.lookup(Cat::XObject, n)
                        && s.id.num != 0
                        && !ids.contains(&s.id)
                        && s.dict.get(b"OC").is_none_or(|o| self.layers.visible(self.doc, o))
                    {
                        ids.push(s.id);
                        if let Some(one) = self.image_wanting(&s, &ctm) {
                            total += one.2;
                            lot.push(one);
                        }
                    }
                }
                // What comes after an inline image, or inside content that may not show, is
                // left for when the page gets there.
                b"BI" => break,
                b"BDC" if matches!(st.first(), Some(Object::Name(n)) if n.as_bytes() == b"OC") => break,
                _ => {}
            }
            st.clear();
            if lot.len() >= IMAGES_ABREAST || total > IMAGES_AHEAD || self.stopped {
                break;
            }
        }
        self.sought = (here, lx.data.as_ptr() as usize + ahead.pos.max(lx.pos + 1));
        lot.retain(|one| !(one.3 && one.2 * 2 > total));
        if lot.len() < 2 || self.stopped {
            return;
        }
        let (doc, deadline) = (self.doc, self.deadline);
        h1_core::sys::pool().run(lot.len(), |i| lot[i].0.ahead(doc, lot[i].1, deadline));
        // Decoding them may take long and much room.
        self.clock();
    }

    pub(super) fn do_image(&mut self, s: &Arc<Stream>) {
        if self.hidden() {
            return;
        }
        let img = self.image_of(s);
        if let Some(img) = img {
            self.paint_image(&img);
            if s.id.num != 0 {
                self.cache.weigh_image(&s.id, img.kept());
            }
            // Its samples are made as it is painted, and one whose time ran out meanwhile is not.
            self.clock();
        }
    }

    pub(super) fn do_inline_image(&mut self, dict: Dict, lx: &mut ContentLexer<'_>) {
        let data = lx.inline_data(inline_len(&dict));
        if self.hidden() {
            return;
        }
        if let Some(img) = Image::load_inline(self.doc, &dict, data, self.res.as_deref()) {
            self.paint_image(&img);
            self.clock();
        }
    }

    fn paint_image(&mut self, img: &Image) {
        let _p = h1_core::prof!("image");
        self.clock();
        if img.width == 0 || img.height == 0 {
            return;
        }
        let ctm = self.t.gs.ctm;
        let Some((m, across, turned)) = placed(img.width as f64, img.height as f64, &ctm) else { return };
        let region = IRect::covering(&ctm.transform_rect(&Rect::new(0.0, 0.0, 1.0, 1.0))).intersect(&self.reach());
        if region.is_empty() {
            return;
        }
        if img.width == 1 && img.height == 1 && !img.has_alpha && self.paint_sample(img, region) {
            return;
        }
        if across || turned {
            if let Some(sh) = self.image_upright(img, &m, region, turned) {
                let clip = self.t.gs.clip.intersect_rect(region);
                self.image_ink(img, sh, |me, p| me.t.canvas.fill_clip(&clip, p));
            }
        } else if let Some(sh) = self.image_view(img, &m, region) {
            let mut edge = Path::new();
            edge.rect(0.0, 0.0, 1.0, 1.0);
            self.raster.begin(region);
            edge.fill_into(&ctm, &mut self.raster);
            let cov = self.mask(FillRule::NonZero);
            self.image_ink(img, Arc::new(sh), |me, p| me.t.canvas.fill_mask(cov, &me.t.gs.clip, p));
        }
    }

    /// An image of one sample with no opacity of its own is its colour all over its square, and a
    /// stencil of one sample is that square or nothing: a fill, with no pixels to make for it, that
    /// goes the way fills go. Says whether it is painted.
    fn paint_sample(&mut self, img: &Image, lim: IRect) -> bool {
        let Some(pm) = img.render(self.doc, [0.0, 0.0, 1.0, 1.0], 1, 1, self.t.gs.fill.rgb, self.deadline) else {
            return false;
        };
        let [r, g, b, a] = [pm.data[0], pm.data[1], pm.data[2], pm.data[3]];
        if img.is_mask && a <= 0.0 {
            return true;
        }
        if a != 1.0 {
            return false;
        }
        let mut edge = Path::new();
        edge.rect(0.0, 0.0, 1.0, 1.0);
        // A stencil lets the fill of the state through; anything else brings its own colour.
        let own = (!img.is_mask).then(|| {
            let fill = &mut self.t.gs.fill;
            (std::mem::replace(&mut fill.rgb, [r, g, b]), fill.pattern.take())
        });
        if let Some(cov) = self.fill_cover(&edge, FillRule::NonZero, lim, true) {
            self.paint(cov, false, 1.0);
        }
        if let Some((rgb, pattern)) = own {
            let fill = &mut self.t.gs.fill;
            (fill.rgb, fill.pattern) = (rgb, pattern);
        }
        true
    }

    /// Paints with the image as the source, or with the fill pattern through it when it is a stencil.
    fn image_ink(&mut self, img: &Image, sh: Arc<dyn Shader>, put: impl FnOnce(&mut Self, &Paint<'_>)) {
        let mask = self.current_mask();
        let (alpha, blend) = (self.t.gs.fill_alpha, self.t.gs.blend);
        let pattern = if img.is_mask { self.t.gs.fill.pattern.clone() } else { None };
        match pattern {
            None => put(self, &Paint { src: Source::Shader(&sh), alpha, blend, smask: mask.as_ref() }),
            Some(pat) => {
                let rgb = self.t.gs.fill.rgb;
                let region = self.reach();
                if let Some(ink) = self.pattern_shader(&pat, rgb, region) {
                    let both: Arc<dyn Shader> = Arc::new(Through { shape: sh, ink });
                    put(self, &Paint { src: Source::Shader(&both), alpha, blend, smask: mask.as_ref() });
                }
            }
        }
    }

    /// An image whose rows run along the rows of the device, or along its columns (`turned`): every
    /// pixel of `region` gets the exact mean of what it covers.
    fn image_upright(&mut self, img: &Image, m: &Matrix, region: IRect, turned: bool) -> Option<Arc<dyn Shader>> {
        // Device x and y each depend on one image axis: `k` pixels a sample, from `o`.
        let (kx, ky) = if turned { (m.c, m.b) } else { (m.a, m.d) };
        let span = |k: f64, o: f64, lo: i32, hi: i32| {
            let (a, b) = ((lo as f64 - o) / k, (hi as f64 - o) / k);
            (a.min(b), a.max(b))
        };
        let (xa, xb) = span(kx, m.e, region.x0, region.x1);
        let (ya, yb) = span(ky, m.f, region.y0, region.y1);
        let (w, h) = (region.width() as u32, region.height() as u32);
        let fill = self.t.gs.fill.rgb;
        let (src, pw, ph) = if turned { ([ya, xa, yb, xb], h, w) } else { ([xa, ya, xb, yb], w, h) };
        // The pixels of one whose rows are rows of the device can be made as they are asked for,
        // whichever way they run.
        let by_rows = !turned;
        let pm = match img.render_straight(self.doc, src, pw, ph, fill, per_pixel(m, turned), by_rows, self.deadline)? {
            Straight::Rows(rows) => return Some(Arc::new(ImageRows::new(region, rows, (kx < 0.0, ky < 0.0)))),
            Straight::Pixels(pm) => pm,
        };
        let (w, h, pw) = (w as usize, h as usize, pw as usize);
        let mut data = pm.data;
        if turned {
            // The pixels stay as the image has them: whoever paints a few rows puts those the way
            // the device runs, and no more.
            return Some(Arc::new(Turned::new(region, data, (kx < 0.0, ky < 0.0))?));
        }
        if kx < 0.0 || ky < 0.0 {
            let mut out = vec![0.0f32; w * h * 4];
            // A few rows of the device at a time, by whoever takes them.
            let lot = if w * h < TURN_ALONE { h } else { TURN_ROWS };
            let lots: Vec<Mutex<Option<&mut [f32]>>> = out.chunks_mut(lot * w * 4).map(|c| Mutex::new(Some(c))).collect();
            let from = &data;
            h1_core::sys::pool().run(lots.len(), |i| {
                let Some(rows) = lots[i].lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
                let (y0, n) = (i * lot, rows.len() / (w * 4));
                for j in 0..n {
                    let y = y0 + j;
                    let src = &from[(if ky < 0.0 { h - 1 - y } else { y }) * pw * 4..][..w * 4];
                    let dst = &mut rows[j * w * 4..][..w * 4];
                    if kx < 0.0 {
                        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4).rev()) {
                            d.copy_from_slice(s);
                        }
                    } else {
                        dst.copy_from_slice(src);
                    }
                }
            });
            drop(lots);
            data = out;
        }
        Some(Arc::new(LayerShader::new(region, data)))
    }

    /// An image at any angle: the part of it that shows, as a texture at about the resolution of the
    /// device.
    fn image_view(&mut self, img: &Image, m: &Matrix, region: IRect) -> Option<TexView> {
        let inv = m.invert()?;
        let (iw, ih) = (img.width as f64, img.height as f64);
        let seen = inv.transform_rect(&region.to_rect()).intersect(&Rect::new(0.0, 0.0, iw, ih));
        if seen.is_empty() || !(seen.width() > 0.0 && seen.height() > 0.0) {
            return None;
        }
        let src = Rect::new(seen.x0.floor(), seen.y0.floor(), seen.x1.ceil().min(iw), seen.y1.ceil().min(ih));
        // Two texels for each pixel when the image is reduced; its own samples when it is enlarged.
        let mut tw = (src.width() * (2.0 * m.a.hypot(m.b)).min(1.0)).ceil().max(1.0);
        let mut th = (src.height() * (2.0 * m.c.hypot(m.d)).min(1.0)).ceil().max(1.0);
        let over = tw * th / MAX_TEXELS;
        if over > 1.0 {
            let k = over.sqrt();
            tw = (tw / k).floor().max(1.0);
            th = (th / k).floor().max(1.0);
        }
        let fill = self.t.gs.fill.rgb;
        let pm = img.render(self.doc, [src.x0, src.y0, src.x1, src.y1], tw as u32, th as u32, fill, self.deadline)?;
        let tex = Texels::new(pm.data, tw as usize, th as usize)?;
        let to_tex = Matrix::translate(-src.x0, -src.y0).then(&Matrix::scale(tw / src.width(), th / src.height()));
        Some(TexView::new(tex, inv.then(&to_tex)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tex::Tex;

    /// Numbers between 0 and 1 that do not repeat.
    fn numbers() -> impl FnMut() -> f64 {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// Premultiplied pixels of any colour and opacity.
    fn pixels(n: usize, next: &mut impl FnMut() -> f64) -> Vec<f32> {
        let mut px = Vec::with_capacity(n * 4);
        for _ in 0..n {
            let a = next();
            px.extend([(a * next()) as f32, (a * next()) as f32, (a * next()) as f32, a as f32]);
        }
        px
    }

    /// The texels of an image added up as they are give the mean that the table of sums gives, to
    /// the last figures of a pixel: boxes inside one texel, over two or three, over many, and
    /// partly or wholly off the texels.
    #[test]
    fn texels_added_up_as_they_are() {
        let mut next = numbers();
        for (w, h) in [(1usize, 1usize), (5, 3), (64, 40), (1, 37), (33, 1), (200, 150)] {
            let px = pixels(w * h, &mut next);
            let sums = Tex::new(&px, w, h, false);
            let texels = Texels::new(px.clone(), w, h).unwrap();
            let (fw, fh) = (w as f64, h as f64);
            for i in 0..6000 {
                let size = [0.013, 0.5, 1.0, 2.3, 7.7, fw.max(fh)][i % 6];
                let (bw, bh) = (size * (0.2 + next()), size * (0.2 + next()));
                let (x0, y0) = (next() * (fw + 2.0) - 1.0 - 0.5 * bw, next() * (fh + 2.0) - 1.0 - 0.5 * bh);
                // Some with their sides on those of the texels.
                let (x0, y0) = if i % 5 == 0 { (x0.round(), y0.round()) } else { (x0, y0) };
                let (bw, bh) = if i % 10 == 0 { (bw.ceil(), bh.ceil()) } else { (bw, bh) };
                let (a, b) = (texels.mean(x0, y0, x0 + bw, y0 + bh), sums.mean(x0, y0, x0 + bw, y0 + bh));
                for q in 0..4 {
                    assert!((a[q] - b[q]).abs() <= 1e-6, "{w}x{h} box {x0},{y0} {bw}x{bh}: {a:?} and {b:?}");
                }
            }
            // A box that is a texel is that texel, and one that is all of them, their mean.
            for (j, i) in [(0, 0), (h - 1, w - 1), (h / 2, w / 3)] {
                let want = &px[(j * w + i) * 4..][..4];
                assert_eq!(texels.mean(i as f64, j as f64, (i + 1) as f64, (j + 1) as f64), want, "{w}x{h}");
            }
            let all = texels.mean(0.0, 0.0, fw, fh);
            for q in 0..4 {
                let want = px.iter().skip(q).step_by(4).map(|&v| v as f64).sum::<f64>() / (fw * fh);
                assert!((all[q] as f64 - want).abs() <= 1e-6, "{w}x{h}");
            }
            // Nothing where there are no texels, nor in a box that is not one.
            assert_eq!(texels.mean(fw, 0.0, fw + 3.0, 1.0), [0.0; 4]);
            assert_eq!(texels.mean(-2.0, -2.0, 0.0, 0.0), [0.0; 4]);
            assert_eq!(texels.mean(0.5, 0.5, 0.5, 2.0), [0.0; 4]);
            assert_eq!(texels.mean(0.0, 0.0, f64::NAN, 1.0), [0.0; 4]);
        }
        assert!(Texels::new(vec![0.0; 7], 1, 2).is_none() && Texels::new(Vec::new(), 0, 0).is_none());
    }

    /// The pixels of a turned image, kept the way the image runs, come out row by row of the device
    /// as those of a layer made of all of them: each way it may lie, whole rows and parts of them,
    /// in order and not, and what it hides is what the layer hides.
    #[test]
    fn a_turned_image_row_by_row() {
        let mut next = numbers();
        for (w, h, solid) in [(7usize, 5usize, false), (1, 9, true), (9, 1, false), (40, 300, true), (300, 40, true), (131, 77, false)] {
            let rect = IRect { x0: -3, y0: 11, x1: -3 + w as i32, y1: 11 + h as i32 };
            // As the image has them: a row for each column of the device.
            let mut data = pixels(w * h, &mut next);
            if solid {
                // Opaque but for the first row of the image and the first pixel of each row.
                for (i, p) in data.chunks_exact_mut(4).enumerate() {
                    p[3] = if i < h || i % h == 0 { 0.5 } else { 1.0 };
                }
            }
            for back in [(false, false), (true, false), (false, true), (true, true)] {
                let mut flat = vec![0.0f32; w * h * 4];
                for y in 0..h {
                    for x in 0..w {
                        let (sx, sy) = (if back.0 { w - 1 - x } else { x }, if back.1 { h - 1 - y } else { y });
                        flat[(y * w + x) * 4..][..4].copy_from_slice(&data[(sx * h + sy) * 4..][..4]);
                    }
                }
                let layer = LayerShader::new(rect, flat);
                let turned = Turned::new(rect, data.clone(), back).unwrap();
                let (mut a, mut b) = (vec![0.0f32; (w + 4) * 4], vec![1.0f32; (w + 4) * 4]);
                // In order, then from the bottom up, then here and there; beyond its sides too.
                let mut rows: Vec<i32> = (0..h as i32 + 2).chain((-1..h as i32).rev()).collect();
                rows.extend((0..64).map(|_| (next() * h as f64) as i32));
                for (i, y) in rows.into_iter().enumerate() {
                    let y = rect.y0 - 1 + y + (i > h + 1) as i32;
                    let x0 = rect.x0 - 2 + (next() * 4.0) as i32;
                    let n = 1 + (next() * (w + 3) as f64) as usize;
                    turned.row(y, x0, &mut a[..n * 4]);
                    layer.row(y, x0, &mut b[..n * 4]);
                    assert!(a[..n * 4] == b[..n * 4], "{w}x{h} {back:?}: row {y} from {x0}, {n} pixels");
                    // What is shown without a copy is the same, a few rows ahead or to the end.
                    let (xa, na) = (x0.max(rect.x0), (n as i32 - (rect.x0 - x0).max(0)).clamp(0, rect.x1 - x0.max(rect.x0)) as usize);
                    let until = y + 1 + (next() * 50.0) as i32;
                    let (mut got, mut want) = (Vec::new(), Vec::new());
                    let shown = turned.show(y, xa, na, until, &mut |px| got.extend_from_slice(px));
                    let there = layer.show(y, xa, na, until, &mut |px| want.extend_from_slice(px));
                    assert_eq!(shown, there, "{w}x{h} {back:?}: row {y} from {xa}, {na} pixels");
                    assert!(got == want, "{w}x{h} {back:?}: row {y} from {xa}, {na} pixels shown");
                }
                for _ in 0..200 {
                    let (x0, y0) = (rect.x0 - 1 + (next() * (w + 2) as f64) as i32, rect.y0 - 1 + (next() * (h + 2) as f64) as i32);
                    let r = IRect { x0, y0, x1: x0 + (next() * (w + 1) as f64) as i32, y1: y0 + (next() * (h + 1) as f64) as i32 };
                    assert_eq!(turned.hides(r), layer.hides(r), "{w}x{h} {back:?}: {r:?}");
                }
                assert_eq!(turned.hides(rect), layer.hides(rect));
            }
            assert!(Turned::new(rect, vec![0.0; w * h * 4 - 4], (false, false)).is_none());
        }
    }
}
