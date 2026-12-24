//! Type 3 fonts: glyphs are content streams the interpreter runs.

use crate::encoding::{Base, Encoding};
use crate::metrics;
use crate::{Glyph, NO_GLYPH};
use h1_core::doc::Document;
use h1_core::geom::{Matrix, Rect};
use h1_core::object::{Dict, Object, Stream};
use std::sync::Arc;

pub struct Type3 {
    /// FontMatrix.
    pub matrix: Matrix,
    /// FontBBox.
    pub bbox: Rect,
    /// The font's /Resources, resolved.
    pub resources: Option<Arc<Dict>>,
    procs: Vec<Option<Arc<Stream>>>,
}

impl Type3 {
    pub(crate) fn load(doc: &Document, font: &Dict, descriptor: Option<&Dict>) -> (Type3, Vec<Glyph>) {
        let matrix = doc
            .key_nums(font, b"FontMatrix")
            .and_then(|v| Matrix::from_slice(&v))
            .filter(Matrix::is_finite)
            .unwrap_or_else(|| Matrix::new(0.001, 0.0, 0.0, 0.001, 0.0, 0.0));
        let bbox = match doc.key_nums(font, b"FontBBox").as_deref() {
            Some([a, b, c, d, ..]) if [a, b, c, d].iter().all(|v| v.is_finite()) => Rect::from_corners(*a, *b, *c, *d),
            _ => Rect::from_corners(0.0, 0.0, 0.0, 0.0),
        };
        let encoding = Encoding::load(doc, font);
        let names = encoding.names(encoding.base.unwrap_or(Base::Standard));
        let char_procs = doc.key_dict(font, b"CharProcs");
        let procs: Vec<Option<Arc<Stream>>> = names
            .iter()
            .map(|name| {
                let o = char_procs.as_ref().filter(|_| !name.is_empty())?.get(name.as_bytes())?;
                match doc.resolve(o) {
                    Object::Stream(s) => Some(s),
                    _ => None,
                }
            })
            .collect();
        let widths = metrics::simple(doc, font);
        let missing = descriptor.and_then(|d| doc.key_num(d, b"MissingWidth")).unwrap_or(0.0);
        let glyphs = (0u32..)
            .zip(procs.iter().zip(&widths.values))
            .map(|(code, (proc, width))| {
                let w = width.unwrap_or(missing) * matrix.a;
                Glyph {
                    code,
                    glyph: if proc.is_some() { code } else { NO_GLYPH },
                    advance: if w.is_finite() { w.clamp(-1e5, 1e5) as f32 } else { 0.0 },
                    is_space: code == 32,
                    v_advance: 0.0,
                    v_origin: [0.0, 0.0],
                    x_scale: 1.0,
                }
            })
            .collect();
        (Type3 { matrix, bbox, resources: doc.key_dict(font, b"Resources"), procs }, glyphs)
    }

    /// The glyph procedure (content stream) of a character code, through /Encoding /Differences and
    /// /CharProcs.
    pub fn char_proc(&self, code: u32) -> Option<Arc<Stream>> {
        self.procs.get(usize::try_from(code).ok()?)?.clone()
    }
}
