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

use std::sync::Arc;

use h1_core::geom::{IRect, Matrix};
use h1_core::object::Dict;
use h1_core::stroke::StrokeStyle;

use super::text::TextState;
use super::{Form, GState, Interp, PaintState};
use crate::canvas::{Blend, Canvas, Clip, Paint, Shader, Source};
use crate::color::ColorSpace;
use crate::tex::{Tex, TexShader};

/// Texels per device pixel a texture aims for.
const OVERSAMPLE: f64 = 4.0;
/// Below this many per pixel a texture is not used.
const MIN_OVERSAMPLE: f64 = 2.0;
const MIN_SIDE: u32 = 64;
const MAX_SIDE: u32 = 2048;
/// Variants (inherited states) kept per form and size.
const MAX_VARIANTS: usize = 8;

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

impl<'a> Interp<'a> {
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
