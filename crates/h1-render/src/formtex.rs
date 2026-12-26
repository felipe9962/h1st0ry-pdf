//! Isolated groups drawn more than once: the second time a group is asked for at
//! about the same size it is rendered into a texture of its own, and every copy
//! from then on is that texture seen through its matrix.
//!
//! A texture holds the group at four samples per device pixel or more (sides are
//! powers of two, so that near sizes share one), which is what keeps a copy of a
//! copy of a copy sharp. The texture of a group too large for that is not as sharp
//! as the group: it saves drawing the group again within a page, but a page that
//! shows the group once draws it directly, whatever other pages left. A group whose
//! content depends on the graphics state it inherits is kept once per state.
//!
//! A group that does nothing but place other forms, one of them more than once, is a picture
//! made of copies, and copies laid over each other are not what they are when each is first
//! brought down to the pixels of the page and laid then: one such group drawn directly on the
//! page is put together at the samples of a texture, a strip at a time, and brought down after.

use std::sync::Arc;

use h1_core::geom::{IRect, Matrix};
use h1_core::object::{Dict, Name, Object};
use h1_core::stroke::StrokeStyle;

use super::text::TextState;
use super::{Cat, Form, GState, Interp, PaintState, Res};
use crate::canvas::{Blend, Canvas, Clip, Paint, Shader, Source};
use crate::color::ColorSpace;
use crate::content::ContentLexer;
use crate::tex::{LayerShader, Tex, TexShader};

/// Texels per device pixel a texture aims for.
const OVERSAMPLE: f64 = 4.0;
/// Below this many per pixel a texture is not used.
const MIN_OVERSAMPLE: f64 = 2.0;
const MIN_SIDE: u32 = 64;
const MAX_SIDE: u32 = 2048;
/// Variants (inherited states) kept per form and size.
const MAX_VARIANTS: usize = 8;
/// The most content of a form that is read to see whether it only places others.
const ARRANGED_BYTES: usize = 4096;
/// Pixels of the page past which a group is not put together finer than the page.
const FINE_AREA: usize = 1 << 21;
/// Samples in a strip of a group put together finer than the page.
const FINE_STRIP: usize = 1 << 20;

/// The inherited graphics state a form can see.
pub(super) struct Inherit {
    fill: PaintState,
    stroke: PaintState,
    line: StrokeStyle,
    text: TextState,
    res: Option<Arc<Dict>>,
    no_color: bool,
}

fn same_space(a: &Arc<ColorSpace>, b: &Arc<ColorSpace>) -> bool {
    Arc::ptr_eq(a, b)
        || matches!(
            (&**a, &**b),
            (ColorSpace::Gray, ColorSpace::Gray) | (ColorSpace::Rgb, ColorSpace::Rgb) | (ColorSpace::Cmyk, ColorSpace::Cmyk)
        )
}

fn same_arc<T: ?Sized>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

fn same_paint(a: &PaintState, b: &PaintState) -> bool {
    a.rgb.map(f32::to_bits) == b.rgb.map(f32::to_bits) && same_space(&a.cs, &b.cs) && same_arc(&a.pattern, &b.pattern)
}

impl Inherit {
    fn same(&self, o: &Inherit) -> bool {
        let (l, m) = (&self.line, &o.line);
        let (t, u) = (&self.text, &o.text);
        self.no_color == o.no_color
            && same_paint(&self.fill, &o.fill)
            && same_paint(&self.stroke, &o.stroke)
            && l.width.to_bits() == m.width.to_bits()
            && l.cap == m.cap
            && l.join == m.join
            && l.miter_limit.to_bits() == m.miter_limit.to_bits()
            && l.dash_phase.to_bits() == m.dash_phase.to_bits()
            && (Arc::ptr_eq(&l.dash, &m.dash) || l.dash.is_empty() && m.dash.is_empty())
            && same_arc(&t.font, &u.font)
            && [t.size, t.char_space, t.word_space, t.h_scale, t.leading, t.rise].map(f64::to_bits)
                == [u.size, u.char_space, u.word_space, u.h_scale, u.leading, u.rise].map(f64::to_bits)
            && t.mode == u.mode
            && same_arc(&self.res, &o.res)
    }
}

pub(super) struct FormTex {
    inherit: Inherit,
    tex: Option<Arc<Tex>>,
    /// The last drawing of a page that asked for it.
    asked: usize,
}

/// The side of the texture for a footprint of `d` device pixels.
fn side(d: f64) -> Option<u32> {
    if !(d > 0.0) || !d.is_finite() {
        return None;
    }
    let want = (d * OVERSAMPLE).ceil().max(MIN_SIDE as f64);
    if want <= MAX_SIDE as f64 {
        Some((want as u32).next_power_of_two())
    } else if MAX_SIDE as f64 >= d * MIN_OVERSAMPLE {
        Some(MAX_SIDE)
    } else {
        None
    }
}

/// The name of a form placed more than once by a content that does nothing but place forms.
fn arranged(content: &[u8]) -> Option<Name> {
    if content.len() > ARRANGED_BYTES {
        return None;
    }
    let mut lx = ContentLexer::new(content);
    let mut st: Vec<Object> = Vec::new();
    let mut placed: Vec<Name> = Vec::new();
    let mut twice = None;
    while let Some(op) = lx.next_op(&mut st) {
        match op {
            b"q" | b"Q" | b"cm" | b"gs" => {}
            b"Do" => {
                let Some(Object::Name(n)) = st.last() else { return None };
                if placed.contains(n) {
                    twice = Some(n.clone());
                } else {
                    placed.push(n.clone());
                }
            }
            _ => return None,
        }
        st.clear();
    }
    twice
}

/// Adds to `out`, rows of `w` pixels, the mean of each `k` by `k` samples of `px`, rows of `w * k`.
fn reduce(px: &[f32], w: usize, k: usize, out: &mut [f32]) {
    let each = 1.0 / (k * k) as f32;
    for (o, rows) in out.chunks_exact_mut(w * 4).zip(px.chunks_exact(w * k * k * 4)) {
        for row in rows.chunks_exact(w * k * 4) {
            for (o, s) in o.chunks_exact_mut(4).zip(row.chunks_exact(k * 4)) {
                for s in s.chunks_exact(4) {
                    o[0] += s[0];
                    o[1] += s[1];
                    o[2] += s[2];
                    o[3] += s[3];
                }
            }
        }
        for v in o.iter_mut() {
            *v *= each;
        }
    }
}

impl<'a> Interp<'a> {
    /// Draws an isolated group that only places other forms, one of them more than once, at the
    /// samples of a texture, and paints what they come to. `saved` and the matrix are those of
    /// [`Interp::draw_cached`], which is asked first. Returns false when the form is not such a
    /// group, or is not drawn on the page, or covers too much of it.
    pub(super) fn draw_fine(&mut self, form: &Arc<Form>, saved: &GState) -> bool {
        let k = (OVERSAMPLE / (self.os * self.dev)).floor();
        let b = form.bbox;
        if !(k >= 2.0) || form.heavy.is_some() || self.t.canvas.in_knockout() || self.hidden() {
            return false;
        }
        if !(b.x0.is_finite() && b.y0.is_finite() && b.x1.is_finite() && b.y1.is_finite()) || b.width() <= 0.0 || b.height() <= 0.0 {
            return false;
        }
        let Some(name) = arranged(&form.content) else { return false };
        let res = match &form.resources {
            Some(r) => std::mem::replace(&mut self.res, Some(r.clone())),
            None => self.res.clone(),
        };
        let copies = matches!(self.lookup(Cat::XObject, &name), Res::Form(_));
        self.res = res;
        if !copies {
            return false;
        }
        let m = self.t.gs.ctm;
        let dev = IRect::covering(&m.transform_rect(&b));
        let clip = saved.clip.intersect_rect(dev.intersect(&self.t.canvas.rect()));
        if clip.is_empty() {
            return true;
        }
        let rect = clip.rect;
        let (w, h) = (rect.width() as usize, rect.height() as usize);
        if w * h > FINE_AREA {
            return false;
        }
        let k = k as usize;
        let rows = (FINE_STRIP / (w * k * k)).max(1);
        let mut acc = vec![0.0f32; w * h * 4];
        let no_color = self.t.no_color;
        for (i, out) in acc.chunks_mut(rows * w * 4).enumerate() {
            let y0 = rect.y0 + (i * rows) as i32;
            let y1 = y0 + (out.len() / (w * 4)) as i32;
            let fine = IRect::new(rect.x0 * k as i32, y0 * k as i32, rect.x1 * k as i32, y1 * k as i32);
            let mut gs = saved.clone();
            gs.ctm = m.then(&Matrix::scale(k as f64, k as f64));
            gs.clip = Clip::rect(fine);
            gs.fill_alpha = 1.0;
            gs.stroke_alpha = 1.0;
            gs.blend = Blend::Normal;
            gs.smask = None;
            let finer = self.os * k as f64;
            let os = std::mem::replace(&mut self.os, finer);
            let canvas = self.aside(Canvas::transparent(fine), gs, no_color, |me| {
                me.clip_user_rect(&b);
                me.run_form(form);
            });
            self.os = os;
            if self.stopped {
                return true;
            }
            reduce(&canvas.layers[0].px, w, k, out);
        }
        let mask = self.current_mask();
        let sh: Arc<dyn Shader> = Arc::new(LayerShader::from_premul(rect, acc));
        let p = Paint { src: Source::Shader(&sh), alpha: saved.fill_alpha, blend: saved.blend, smask: mask.as_ref() };
        self.t.canvas.fill_clip(&clip, &p);
        true
    }

    /// Draws an isolated group through its texture when it has one or deserves one. `saved` is
    /// the state at the `Do`; the current matrix already includes the form's. Returns false
    /// when the form has to be drawn directly.
    pub(super) fn draw_cached(&mut self, form: &Arc<Form>, saved: &GState) -> bool {
        let b = form.bbox;
        let m = self.t.gs.ctm;
        if !(b.x0.is_finite() && b.y0.is_finite() && b.x1.is_finite() && b.y1.is_finite()) || b.width() <= 0.0 || b.height() <= 0.0 || self.hidden() {
            return false;
        }
        // A texture is a filled rectangle, and in a knockout group it would erase everything
        // under its box instead of what is under the group's own marks.
        if self.t.canvas.in_knockout() {
            return false;
        }
        let dev = IRect::covering(&m.transform_rect(&b));
        let clip = saved.clip.intersect_rect(dev.intersect(&self.t.canvas.rect()));
        if clip.is_empty() {
            return true;
        }
        // Footprint in device pixels (the target itself may be a texture).
        let dw = b.width() * m.a.hypot(m.b) / self.os;
        let dh = b.height() * m.c.hypot(m.d) / self.os;
        let (Some(tw), Some(th)) = (side(dw), side(dh)) else { return false };
        let Some(inv) = m.invert() else { return false };
        let inherit = Inherit {
            fill: saved.fill.clone(),
            stroke: saved.stroke.clone(),
            line: saved.line.clone(),
            text: saved.text.clone(),
            res: if form.resources.is_none() { self.res.clone() } else { None },
            no_color: self.t.no_color,
        };
        let key = (form.key, tw, th);
        // Fewer texels per pixel of the page than a texture should have.
        let coarse = (tw as f64 / dw).min(th as f64 / dh) * self.dev < OVERSAMPLE;
        let drawing = self.cache.drawing;
        let list = self.cache.form_tex.entry(key).or_default();
        let tex = match list.iter().position(|e| e.inherit.same(&inherit)) {
            None => {
                // First time: draw it directly and remember it was seen.
                if list.len() >= MAX_VARIANTS {
                    list.clear();
                }
                list.push(FormTex { inherit, tex: None, asked: drawing });
                return false;
            }
            Some(i) => {
                let e = &mut list[i];
                if std::mem::replace(&mut e.asked, drawing) != drawing && coarse {
                    return false;
                }
                e.tex.clone()
            }
        };
        let to_tex = Matrix::translate(-b.x0, -b.y0).then(&Matrix::scale(tw as f64 / b.width(), th as f64 / b.height()));
        let tex = match tex {
            Some(t) => t,
            None => {
                let rect = IRect::new(0, 0, tw as i32, th as i32);
                let mut gs = saved.clone();
                gs.ctm = to_tex;
                gs.clip = Clip::rect(rect);
                gs.fill_alpha = 1.0;
                gs.stroke_alpha = 1.0;
                gs.blend = Blend::Normal;
                gs.smask = None;
                let os = std::mem::replace(&mut self.os, ((tw as f64 / dw) * (th as f64 / dh)).sqrt());
                let no_color = self.t.no_color;
                let canvas = self.aside(Canvas::transparent(rect), gs, no_color, |me| me.run_form(form));
                self.os = os;
                if self.stopped {
                    return true;
                }
                let t = Arc::new(Tex::new(&canvas.layers[0].px, tw as usize, th as usize, false));
                self.cache.bytes += t.bytes();
                self.cache.trim();
                // The entry may have gone in the meantime (nested textures, a trimmed cache).
                let list = self.cache.form_tex.entry(key).or_default();
                match list.iter_mut().find(|e| e.inherit.same(&inherit)) {
                    Some(e) => e.tex = Some(t.clone()),
                    None => list.push(FormTex { inherit, tex: Some(t.clone()), asked: drawing }),
                }
                t
            }
        };
        let mask = self.current_mask();
        let sh: Arc<dyn Shader> = Arc::new(TexShader::new(tex, inv.then(&to_tex)));
        let p = Paint { src: Source::Shader(&sh), alpha: saved.fill_alpha, blend: saved.blend, smask: mask.as_ref() };
        self.t.canvas.fill_clip(&clip, &p);
        true
    }
}
