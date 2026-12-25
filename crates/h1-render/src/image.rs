//! Images. The samples come from h1-image already averaged over the pixels they cover; here they are
//! placed on the page: upright ones pixel by pixel, the rest through a texture.

use std::sync::Arc;

use h1_core::geom::{IRect, Matrix, Rect};
use h1_core::object::{Dict, Object, Stream};
use h1_core::path::Path;
use h1_core::raster::FillRule;
use h1_image::Image;

use super::Interp;
use crate::canvas::{Paint, Shader, Source};
use crate::content::ContentLexer;
use crate::tex::{LayerShader, Tex};

/// Images remembered between uses.
const MAX_IMAGES: usize = 4096;
/// Texels of the texture of a turned image.
const MAX_TEXELS: f64 = 4_194_304.0;
/// A slant below this many pixels across the whole image counts as none.
const UPRIGHT: f64 = 1e-3;

/// A texture seen through an affine map; boxes are cut to the texture, so its border does not fade.
struct TexView {
    tex: Tex,
    /// Device space to texel space.
    inv: Matrix,
    hu: f64,
    hv: f64,
}

impl TexView {
    fn new(tex: Tex, inv: Matrix) -> TexView {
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
        note(self as *const TexView as usize, self.tex.bytes());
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

impl Interp<'_> {
    pub(super) fn do_image(&mut self, s: &Arc<Stream>) {
        if self.hidden() {
            return;
        }
        let known = if s.id.num != 0 { self.cache.images.get(&s.id).cloned() } else { None };
        let img = match known {
            Some(i) => i,
            None => {
                let i = Image::load(self.doc, s, self.res.as_deref()).map(Arc::new);
                if s.id.num != 0 {
                    if self.cache.images.len() >= MAX_IMAGES {
                        self.cache.images.clear();
                    }
                    self.cache.images.insert(s.id, i.clone());
                }
                i
            }
        };
        if let Some(img) = img {
            self.paint_image(&img);
        }
    }

    pub(super) fn do_inline_image(&mut self, dict: Dict, lx: &mut ContentLexer<'_>) {
        let data = lx.inline_data(inline_len(&dict));
        if self.hidden() {
            return;
        }
        if let Some(img) = Image::load_inline(self.doc, &dict, data, self.res.as_deref()) {
            self.paint_image(&img);
        }
    }

    fn paint_image(&mut self, img: &Image) {
        self.clock();
        if img.width == 0 || img.height == 0 {
            return;
        }
        let (iw, ih) = (img.width as f64, img.height as f64);
        let ctm = self.t.gs.ctm;
        // Samples, counted from the top left corner, to device space.
        let m = Matrix::new(1.0 / iw, 0.0, 0.0, -1.0 / ih, 0.0, 1.0).then(&ctm);
        if !m.is_finite() {
            return;
        }
        let region = IRect::covering(&ctm.transform_rect(&Rect::new(0.0, 0.0, 1.0, 1.0))).intersect(&self.reach());
        if region.is_empty() {
            return;
        }
        if img.width == 1 && img.height == 1 && !img.has_alpha && self.paint_sample(img, region) {
            return;
        }
        let across = m.b.abs() * iw < UPRIGHT && m.c.abs() * ih < UPRIGHT && m.a != 0.0 && m.d != 0.0;
        let turned = m.a.abs() * iw < UPRIGHT && m.d.abs() * ih < UPRIGHT && m.b != 0.0 && m.c != 0.0;
        if across || turned {
            if let Some(sh) = self.image_upright(img, &m, region, turned) {
                let clip = self.t.gs.clip.intersect_rect(region);
                self.image_ink(img, Arc::new(sh), |me, p| me.t.canvas.fill_clip(&clip, p));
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
    fn image_upright(&mut self, img: &Image, m: &Matrix, region: IRect, turned: bool) -> Option<LayerShader> {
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
        let pm = img.render(self.doc, src, pw, ph, fill, self.deadline)?;
        let (w, h, pw, ph) = (w as usize, h as usize, pw as usize, ph as usize);
        let mut data = pm.data;
        if turned || kx < 0.0 || ky < 0.0 {
            let mut out = vec![0.0f32; w * h * 4];
            for y in 0..h {
                let sy = if ky < 0.0 { h - 1 - y } else { y };
                for x in 0..w {
                    let sx = if kx < 0.0 { w - 1 - x } else { x };
                    let from = if turned { (sx * pw + sy) * 4 } else { (sy * pw + sx) * 4 };
                    out[(y * w + x) * 4..][..4].copy_from_slice(&data[from..from + 4]);
                }
            }
            data = out;
        }
        let _ = ph;
        Some(LayerShader::from_premul(region, data))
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
        let tex = Tex::new(&pm.data, tw as usize, th as usize, false);
        let to_tex = Matrix::translate(-src.x0, -src.y0).then(&Matrix::scale(tw / src.width(), th / src.height()));
        Some(TexView::new(tex, inv.then(&to_tex)))
    }
}
