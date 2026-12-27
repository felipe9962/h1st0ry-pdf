//! PDF images: from an image XObject or an inline image to the pixels of any rectangle of it, at any size.
//!
//! Every output pixel is the exact average of the samples under it, each one converted to device RGB and
//! weighted by its opacity and by the area that falls inside the pixel. Images whose samples do not fit in
//! memory are decompressed, filtered and added up in pieces, by several threads, and never held whole.

mod convert;
mod near;
mod paint;
mod reduce;
mod resident;
mod source;
mod stream;
mod unfilter;

use convert::Blend;
use h1_core::doc::Document;
use h1_core::object::{Dict, ObjRef, Object, Stream, StreamData};
use h1_core::sys::pool;
use near::Near;
use paint::{Alpha, Canvas, Painter};
use reduce::Grid;
use source::{Access, Body, Codec, Layer, Role, Samples, expired};
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub struct Image {
    /// Samples across and down.
    pub width: u32,
    pub height: u32,
    /// /ImageMask true: a one-bit stencil, painted with the current fill colour.
    pub is_mask: bool,
    /// /Interpolate.
    pub interpolate: bool,
    /// It has an /SMask, a /Mask (stencil or colour key), or opacity inside its JPEG 2000 data.
    pub has_alpha: bool,
    base: Layer,
    mask: Option<Mask>,
}

struct Mask {
    layer: Layer,
    blend: Blend,
}

/// Premultiplied RGBA, row-major, top row first, four values per pixel, in device RGB from 0 to 1.
/// The opacity is the fraction of the pixel covered by the image times that of the image there.
pub struct Pixmap {
    pub width: u32,
    pub height: u32,
    pub data: Vec<f32>,
}

/// What [`Image::render_straight`] gives: the pixels, or the image to make them from.
pub enum Straight {
    Pixels(Pixmap),
    Rows(Rows),
}

/// An image under a grid of pixels, to work them out a few rows at a time: its samples stay in memory,
/// and the pixels made of them never all at once. Any rows of it are, value for value, those of the
/// [`Pixmap`] of the whole.
pub struct Rows {
    samples: Arc<Samples<'static>>,
    /// The opacity of each sample, when a mask of the same size gives it, and how the colours go
    /// with it.
    veil: Option<(Arc<Samples<'static>>, Blend)>,
    grid: Arc<Grid>,
    fill: [f32; 3],
    /// The short way to its pixels, if it has one: looked for the first time that they are drawn.
    near: OnceLock<Option<Near>>,
}

impl Rows {
    fn near(&self) -> Option<&Near> {
        if self.veil.is_some() {
            return None;
        }
        self.near.get_or_init(|| Near::new(&self.samples, &self.grid)).as_ref()
    }

    /// Whether the image has an opacity of its own, and what is under it may show through.
    pub fn veiled(&self) -> bool {
        self.veil.is_some()
    }

    /// Pixels across and down.
    pub fn size(&self) -> (usize, usize) {
        (self.grid.x.spans.len(), self.grid.y.spans.len())
    }

    /// What tells its samples from any others, and the bytes that they take.
    pub fn held(&self) -> (usize, usize) {
        let of = |s: &Samples<'_>| match &s.body {
            Body::Bytes(b) => b.len(),
            Body::Flate { .. } => 0,
        };
        (Arc::as_ptr(&self.samples) as usize, of(&self.samples) + self.veil.as_ref().map_or(0, |(m, _)| of(m)))
    }

    /// The fraction of each column of pixels that lies on the image, and that of each row. Of an
    /// image that lets nothing through (see [`Rows::veiled`]), the opacity of a pixel is that of its
    /// column times that of its row.
    pub fn covers(&self) -> (&[f64], &[f64]) {
        (&self.grid.x.cov, &self.grid.y.cov)
    }

    /// Rows `rows` of the pixels, into `out`: four values for each pixel, the colours as they are and
    /// not times the opacity.
    pub fn draw(&self, rows: Range<usize>, out: &mut [f32]) {
        let rows = rows.start.min(self.size().1)..rows.end.min(self.size().1);
        let p = Painter::laid(&self.samples, self.grid.clone(), self.fill);
        let p = match &self.veil {
            Some((m, blend)) => p.with_alpha(Alpha::Mask(m), *blend),
            None => p,
        };
        if let Some(near) = self.near()
            && near.draw(&p, &self.samples, &self.grid, rows.clone(), out)
        {
            return;
        }
        let canvas = Canvas::part(&p, rows.start, out).straight(true);
        if !rows.is_empty() {
            let mut worker = p.worker(rows.clone());
            let mut tmp = Vec::new();
            for y in p.needs(rows) {
                worker.push(y, self.samples.row(y, &mut tmp), &mut |part| canvas.put(&part));
            }
            worker.finish(&mut |part| canvas.put(&part));
        }
        canvas.blank_rest();
    }
}

/// The largest pixmap, in pixels.
const MAX_OUTPUT: u64 = 1 << 27;

impl Image {
    /// Bytes of samples it keeps for the next time it is drawn: its own and those of its mask.
    pub fn kept(&self) -> usize {
        self.base.kept() + self.mask.as_ref().map_or(0, |m| m.layer.kept())
    }

    /// Reads the dictionary, the colour space and those of the mask. Nothing is decoded, but for the
    /// headers of a codestream when the dictionary lacks the size. `None` if it cannot be drawn.
    pub fn load(doc: &Document, stream: &Arc<Stream>, res: Option<&Dict>) -> Option<Image> {
        let mut base = Layer::load(doc, stream, res, None)?;
        let d = &stream.dict;
        let is_mask = matches!(base.role, Role::Stencil { .. });
        let mut mask = None;
        if !is_mask {
            let part = |key: &[u8], role: Role| match doc.resolve_key(d, key) {
                Object::Stream(s) => Layer::load(doc, &s, res, Some(role)).map(|l| (l, s)),
                _ => None,
            };
            if let Some((layer, s)) = part(b"SMask", Role::Opacity) {
                let matte = doc.key_nums(&s.dict, b"Matte").and_then(|m| base.to_rgb(&m));
                mask = Some(Mask { layer, blend: matte.map_or(Blend::Straight, Blend::Matte) });
                base.in_data = 0;
            } else if base.in_data == 0 {
                mask = part(b"Mask", Role::Stencil { inverted: false })
                    .map(|(layer, _)| Mask { layer, blend: Blend::Straight });
            }
        }
        Some(Image {
            width: base.width,
            height: base.height,
            is_mask,
            interpolate: doc.resolve_key(d, b"Interpolate").as_bool() == Some(true),
            has_alpha: mask.is_some() || base.in_data != 0 || base.has_key(),
            base,
            mask,
        })
    }

    /// An inline image. `dict` has the keys and names as written, short or long; `data` is what lies
    /// between ID and EI; named colour spaces are looked up in `res`.
    pub fn load_inline(doc: &Document, dict: &Dict, data: &[u8], res: Option<&Dict>) -> Option<Image> {
        const KEYS: [(&[u8], &[u8]); 9] = [
            (b"BPC", b"BitsPerComponent"),
            (b"CS", b"ColorSpace"),
            (b"D", b"Decode"),
            (b"DP", b"DecodeParms"),
            (b"F", b"Filter"),
            (b"H", b"Height"),
            (b"IM", b"ImageMask"),
            (b"I", b"Interpolate"),
            (b"W", b"Width"),
        ];
        let mut full = Dict::new();
        for (k, v) in dict.iter() {
            match KEYS.iter().find(|(short, _)| *short == k.as_bytes()) {
                Some((_, long)) if dict.contains(long) => {}
                Some((_, long)) => full.insert(long, v.clone()),
                None => full.insert(k.as_bytes(), v.clone()),
            }
        }
        // Object number 0: these data are never encrypted on their own.
        let id = ObjRef { num: 0, generation: 0 };
        let stream = Stream { dict: full, data: StreamData::Owned(Arc::from(data)), id };
        Image::load(doc, &Arc::new(stream), res)
    }

    /// Draws the rectangle `src = [x0, y0, x1, y1]` of the image as `w` × `h` pixels, each the exact
    /// average of the image over its footprint. The rectangle is in samples, from the top left corner of
    /// the first one, x to the right and y down, and may lie partly or wholly outside the image, where
    /// there is nothing. `fill` is the colour for stencils. `None` if the image cannot be decoded, if
    /// the rectangle or the size make no sense, or when `deadline` passes.
    pub fn render(
        &self,
        doc: &Document,
        src: [f64; 4],
        w: u32,
        h: u32,
        fill: [f32; 3],
        deadline: Option<Instant>,
    ) -> Option<Pixmap> {
        match self.draw(doc, src, w, h, fill, None, false, false, deadline)? {
            Straight::Pixels(p) => Some(p),
            Straight::Rows(_) => None,
        }
    }

    /// [`Image::render`] with the colour of each pixel as it is, and not times its opacity: what
    /// [`h1_core::simd::unpremultiply`] makes of those pixels, made as they are drawn.
    ///
    /// `per` is how many samples of the image go into a pixel, along its rows and down its columns,
    /// as whoever places the image knows it: what tells how far a codec may shrink it, whatever
    /// part of it the rectangle is. The same image placed the same way is decoded the same, whether
    /// all of it shows or a corner, and [`Image::ahead`] knows what to decode with no more than that.
    ///
    /// With `by_rows`, of an image and the pixels made from it the lesser is what is kept: an image
    /// that has every sample in memory, its own and those of a mask of the same size if it has one,
    /// and takes less room there than its pixels would is given as it is, to draw the pixels as
    /// they are needed.
    #[allow(clippy::too_many_arguments)]
    pub fn render_straight(
        &self,
        doc: &Document,
        src: [f64; 4],
        w: u32,
        h: u32,
        fill: [f32; 3],
        per: [f64; 2],
        by_rows: bool,
        deadline: Option<Instant>,
    ) -> Option<Straight> {
        self.draw(doc, src, w, h, fill, Some(per), true, by_rows, deadline)
    }

    /// How many samples of a layer go into a pixel that takes `per` of the image each way: the
    /// lesser of the two.
    fn shrunk(&self, l: &Layer, per: [f64; 2]) -> f64 {
        let k = [l.width as f64 / self.width as f64, l.height as f64 / self.height as f64];
        (per[0] * k[0]).min(per[1] * k[1])
    }

    /// What [`Image::ahead`] would decode for an image drawn with `per` samples to a pixel (see
    /// [`Image::render_straight`]), in pixels of samples, and whether a codec that works on several
    /// threads has most of it. Nothing when the samples are there, or are not of those that wait.
    pub fn wanting(&self, doc: &Document, per: [f64; 2]) -> (u64, bool) {
        let of = |l: &Layer| l.wanting(doc, self.shrunk(l, per)).unwrap_or(0);
        let (base, mask) = (of(&self.base), self.mask.as_ref().map_or(0, |m| of(&m.layer)));
        (base + mask, self.base.codec == Codec::Dct && base > mask)
    }

    /// Decodes what [`Image::render_straight`] will ask for when the image is drawn with `per`
    /// samples to a pixel, and leaves it where it will be found: several images can be decoded at
    /// once, each by one thread, before any of them is drawn. What does not come out is tried again,
    /// or said, when the image is drawn.
    pub fn ahead(&self, doc: &Document, per: [f64; 2], deadline: Option<Instant>) {
        for l in std::iter::once(&self.base).chain(self.mask.as_ref().map(|m| &m.layer)) {
            let scale = self.shrunk(l, per);
            if l.wanting(doc, scale).is_some() {
                let _ = l.samples(doc, scale, deadline);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &self,
        doc: &Document,
        src: [f64; 4],
        w: u32,
        h: u32,
        fill: [f32; 3],
        per: Option<[f64; 2]>,
        straight: bool,
        by_rows: bool,
        deadline: Option<Instant>,
    ) -> Option<Straight> {
        let [x0, y0, x1, y1] = src;
        let sane = src.iter().all(|v| v.abs() < 1e15) && x0 < x1 && y0 < y1;
        if !sane || w == 0 || h == 0 || w as u64 * h as u64 > MAX_OUTPUT || expired(deadline) {
            return None;
        }
        let len = w as usize * h as usize * 4;
        if x1 <= 0.0 || y1 <= 0.0 || x0 >= self.width as f64 || y0 >= self.height as f64 {
            return Some(Straight::Pixels(Pixmap { width: w, height: h, data: zeros(len)? }));
        }

        // The same rectangle in samples of a layer, and how many of them go into a pixel.
        let size = [self.width as f64, self.height as f64];
        let inside = |s: &Samples<'_>| {
            let k = [s.extent[0] / size[0], s.extent[1] / size[1]];
            [x0 * k[0], y0 * k[1], x1 * k[0], y1 * k[1]]
        };
        let scale = |l: &Layer| match per {
            Some(per) => self.shrunk(l, per),
            None => {
                let k = [l.width as f64 / size[0], l.height as f64 / size[1]];
                ((x1 - x0) * k[0] / w as f64).min((y1 - y0) * k[1] / h as f64)
            }
        };
        let p_samples = h1_core::prof!("image.samples");
        let access = self.base.samples(doc, scale(&self.base), deadline)?;
        let base = access.samples();
        let mask = self.mask.as_ref().and_then(|m| Some((m.layer.samples(doc, scale(&m.layer), deadline)?, m.blend)));
        drop(p_samples);
        let _p = h1_core::prof!("image.paint");
        if expired(deadline) {
            return None;
        }

        let rect = inside(base);
        if by_rows
            && let Access::Kept(kept) = &access
            && kept.role == Role::Colour
            && kept.alpha.is_none()
            && kept.conv.key.is_none()
            && let Body::Bytes(b) = &kept.body
        {
            // A mask with a sample for each of the image's, all of them in memory, goes with it.
            let veil = match (&self.mask, &mask) {
                (None, _) => Some((None, 0)),
                (Some(_), Some((Access::Kept(m), blend))) if m.same_grid(kept) => match &m.body {
                    Body::Bytes(mb) => Some((Some((m.clone(), *blend)), mb.len())),
                    Body::Flate { .. } => None,
                },
                _ => None,
            };
            if let Some((veil, more)) = veil
                && b.len() + more < len * std::mem::size_of::<f32>()
            {
                let grid = Painter::new(kept, rect, w, h, fill).grid();
                return Some(Straight::Rows(Rows { samples: kept.clone(), veil, grid, fill, near: OnceLock::new() }));
            }
        }
        let mut out = Pixmap { width: w, height: h, data: zeros(len)? };
        let painter = Painter::new(base, rect, w, h, fill);
        let mut late = None;
        let painter = match &mask {
            Some((m, blend)) => {
                let m = m.samples();
                let whole = matches!(m.body, Body::Bytes(_));
                if whole && m.same_grid(base) {
                    painter.with_alpha(Alpha::Mask(m), *blend)
                } else if whole && paint::can_cross(base, m, w, h) {
                    painter.with_mask(m, rect, *blend)
                } else {
                    // Too much to match sample by sample: the average colour times the average opacity.
                    late = Some(m);
                    painter
                }
            }
            None => match &base.alpha {
                Some((a, true)) => painter.with_alpha(Alpha::Bytes(a), Blend::Done),
                Some((a, false)) => painter.with_alpha(Alpha::Bytes(a), Blend::Straight),
                None if base.conv.key.is_some() => painter.with_alpha(Alpha::Key, Blend::Straight),
                None => painter,
            },
        };
        // With an opacity still to come, the colours wait for it.
        paint_as(&painter, base, &mut out.data, straight && late.is_none(), deadline)?;
        if let Some(m) = late {
            let mut opacity = zeros(len)?;
            let shade = Painter::new(m, inside(m), w, h, fill).opacity();
            paint(&shade, m, &mut opacity, deadline)?;
            let px = out.data.as_chunks_mut::<4>().0.iter_mut().zip(opacity.as_chunks::<4>().0);
            for (i, (o, a)) in px.enumerate() {
                let cov = shade.coverage(i % w as usize, i / w as usize) as f32;
                let a = if cov > 0.0 { (a[3] / cov).min(1.0) } else { 0.0 };
                *o = o.map(|v| v * a);
            }
            if straight {
                h1_core::simd::unpremultiply(&mut out.data);
            }
        }
        Some(Straight::Pixels(out))
    }
}

/// `len` zeros, if there is memory for them, asked for as zeros: memory that comes clean from the system
/// is not written again to make it so.
fn zeros(len: usize) -> Option<Vec<f32>> {
    let layout = std::alloc::Layout::array::<f32>(len).ok()?;
    if layout.size() == 0 {
        return Some(Vec::new());
    }
    // SAFETY: the layout has a size; the block is that of a `Vec<f32>` of `len` values, all of them
    // written, since every byte at zero is the value zero; and the vector is the only owner of it.
    unsafe {
        let at = std::alloc::alloc_zeroed(layout).cast::<f32>();
        (!at.is_null()).then(|| Vec::from_raw_parts(at, len, len))
    }
}

/// Runs the rows of `s` through the painter.
fn paint(p: &Painter<'_>, s: &Samples<'_>, out: &mut [f32], deadline: Option<Instant>) -> Option<()> {
    paint_as(p, s, out, false, deadline)
}

/// Runs the rows of `s` through the painter, for pixels premultiplied or `straight`.
fn paint_as(p: &Painter<'_>, s: &Samples<'_>, out: &mut [f32], straight: bool, deadline: Option<Instant>) -> Option<()> {
    let canvas = Canvas::new(p, out).straight(straight);
    if p.rows().is_empty() {
        return Some(());
    }
    if let Body::Flate { data, predictor } = &s.body {
        return stream::run(p, s, data, predictor, &canvas, stream::Cuts::new(h1_core::sys::abreast()), deadline);
    }
    // Bands of output rows, each with the rows of samples that it needs.
    let h = p.size().1;
    let bands = if p.work() < 1 << 17 { 1 } else { h.min(4 * pool().threads()) };
    let stop = AtomicBool::new(false);
    pool().run(bands, |b| {
        let cells = b * h / bands..(b + 1) * h / bands;
        let mut worker = p.worker(cells.clone());
        let mut tmp = Vec::new();
        for y in p.needs(cells) {
            if stop.load(Ordering::Relaxed) || expired(deadline) {
                stop.store(true, Ordering::Relaxed);
                return;
            }
            worker.push(y, s.row(y, &mut tmp), &mut |part| canvas.put(&part));
        }
        worker.finish(&mut |part| canvas.put(&part));
    });
    (!stop.into_inner()).then_some(())
}

#[cfg(test)]
mod tests;
