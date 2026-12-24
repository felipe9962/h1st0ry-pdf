//! Type 0 fonts: codes through a CMap to CIDs, CIDs to glyphs of the descendant font.

use crate::cmap::{CMap, Code, Ordering, ToUnicode, cid_to_unicode};
use crate::faces::{self, OWN};
use crate::metrics::{CidWidths, VerticalMetrics};
use crate::program::Program;
use crate::simple::stretch;
use crate::substitute::{Kind, Substitute};
use crate::{Glyph, NO_GLYPH, data};
use h1_core::doc::Document;
use h1_core::object::{Dict, Object};
use std::sync::Arc;

/// Bytes of a /CIDToGIDMap that can matter: two for each of the 65536 CIDs.
const MAX_CID_MAP: usize = 1 << 17;

#[derive(Debug)]
enum Map {
    /// CID-keyed CFF: through its charset.
    Charset,
    /// CID = glyph index.
    Identity,
    /// /CIDToGIDMap stream, big-endian 16-bit entries.
    Table(Vec<u8>),
    /// Embedded TrueType without a map but with a CMap that leads to Unicode.
    Unicode,
    Substitute(Substitute),
}

pub struct Composite {
    pub cmap: Arc<CMap>,
    map: Map,
    widths: CidWidths,
    vertical: VerticalMetrics,
    ordering: Option<Ordering>,
    to_unicode: Option<ToUnicode>,
}

impl Composite {
    pub fn load(
        doc: &Document,
        font: &Dict,
        cid_font: &Dict,
        program: Option<&Program>,
        substitute: Substitute,
    ) -> Composite {
        let cmap = match font.get(b"Encoding") {
            Some(o) => CMap::load(doc, o),
            None => CMap::by_name(b"Identity-H"),
        };
        let ordering = doc
            .key_dict(cid_font, b"CIDSystemInfo")
            .and_then(|d| match doc.resolve_key(&d, b"Ordering") {
                Object::Str(s) => Ordering::from_name(&s),
                Object::Name(n) => Ordering::from_name(n.as_bytes()),
                _ => None,
            })
            .or(cmap.ordering);
        let map = match program {
            None => Map::Substitute(substitute),
            Some(p) => {
                let given = doc.resolve_key(cid_font, b"CIDToGIDMap");
                match given {
                    Object::Stream(s) => Map::Table(crate::stream::bytes(doc, &s, MAX_CID_MAP)),
                    Object::Name(_) if !p.is_cid_keyed() => Map::Identity,
                    _ if p.is_cid_keyed() => Map::Charset,
                    _ if p.is_truetype() && cmap.predefined && !cmap.identity && p.has_unicode_cmap() => Map::Unicode,
                    _ if p.is_truetype() && cmap.unicode.is_some() && p.has_unicode_cmap() => Map::Unicode,
                    _ => Map::Identity,
                }
            }
        };
        // Only stand-ins, and TrueType fonts read through Unicode, have a use for it.
        let to_unicode = match map {
            Map::Substitute(_) | Map::Unicode => ToUnicode::load(doc, font),
            _ => None,
        };
        Composite {
            cmap,
            map,
            widths: CidWidths::load(doc, cid_font),
            vertical: VerticalMetrics::load(doc, cid_font),
            ordering,
            to_unicode,
        }
    }

    pub fn decode(&self, program: Option<&Program>, text: &[u8], out: &mut Vec<Glyph>) {
        let count = program.map_or(0, Program::num_glyphs);
        let mut rest = text;
        while let Some(code) = self.cmap.next_code(rest) {
            // `len` is at least 1 and at most what is left.
            rest = rest.get(usize::from(code.len.max(1))..).unwrap_or(&[]);
            let cid = self.cmap.cid(code).unwrap_or(0);
            let (w0, explicit) = self.widths.get(cid);
            let mut x_scale = 1.0;
            let glyph = match self.glyph(program, count, code, cid) {
                Some(h) => {
                    let (slot, g) = faces::split(h);
                    if slot != OWN {
                        x_scale = stretch(w0.into(), faces::advance(slot, g), explicit);
                    }
                    h
                }
                None => NO_GLYPH,
            };
            let (v_advance, v_origin) =
                if self.cmap.wmode == 1 { self.vertical.get(cid, w0) } else { (0.0, [0.0, 0.0]) };
            out.push(Glyph {
                code: code.value,
                glyph,
                advance: w0,
                is_space: code.len == 1 && code.value == 32,
                v_advance,
                v_origin,
                x_scale,
            });
        }
    }

    fn unicode(&self, code: Code, cid: u32) -> Option<u32> {
        self.cmap
            .code_to_unicode(code)
            .or_else(|| cid_to_unicode(self.ordering?, cid))
            .or_else(|| self.to_unicode.as_ref()?.get(code.value, code.len))
    }

    fn glyph(&self, program: Option<&Program>, count: u32, code: Code, cid: u32) -> Option<u32> {
        let own = |g: u32| (g < count).then(|| faces::handle(OWN, g));
        match &self.map {
            // A CID the font lacks shows glyph 0, the font's own "undefined" mark (9.7.6.3).
            Map::Charset => own(program?.glyph_by_cid(cid).unwrap_or(0)),
            Map::Identity => own(cid),
            Map::Table(t) => {
                let i = (cid as usize).checked_mul(2)?;
                match t.get(i..i.checked_add(2)?) {
                    Some(&[hi, lo]) => own(u32::from(hi) << 8 | u32::from(lo)),
                    _ => None,
                }
            }
            Map::Unicode => match self.unicode(code, cid) {
                Some(u) => program?.glyph_by_unicode(u).and_then(own),
                None => own(cid),
            },
            Map::Substitute(s) => {
                if !code.valid {
                    return None;
                }
                match self.unicode(code, cid) {
                    Some(u @ 0xf020..=0xf0ff) if s.kind != Kind::Text => {
                        // Symbol fonts used through their Windows code page.
                        let c = (u & 0xff) as u8;
                        let table = if s.kind == Kind::Dingbats { &data::ZAPF_DINGBATS } else { &data::SYMBOL };
                        s.glyph(c, table.get(usize::from(c)).copied()?)
                    }
                    Some(u) => s.by_unicode(self.ordering, u),
                    // CIDs of an unknown font. With Identity they were glyph indices of the original, and the
                    // Liberation faces share their glyph order with the Microsoft fonts for the Latin part.
                    None if self.ordering.is_none() && s.kind == Kind::Text => {
                        let slot = faces::wide(s.slot())?;
                        // The stand-in's own "undefined" box would tell the reader nothing.
                        faces::face(slot).filter(|f| cid > 0 && cid < f.num_glyphs()).map(|_| faces::handle(slot, cid))
                    }
                    None => None,
                }
            }
        }
    }
}
