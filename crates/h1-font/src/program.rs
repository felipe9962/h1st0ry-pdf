//! Font programs (embedded, built in or from the system) behind one interface.

use crate::names;
use h1_cff::{CffFont, Held, Type1Font};
use h1_core::geom::Matrix;
use h1_core::path::Path;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

/// Glyph handles keep their upper byte for the font they belong to.
pub const MAX_GLYPHS: u32 = 1 << 24;

pub enum Bytes {
    Static(&'static [u8]),
    Shared(Arc<[u8]>),
}

impl Bytes {
    fn get(&self) -> &[u8] {
        match self {
            Bytes::Static(b) => b,
            Bytes::Shared(b) => b,
        }
    }

    /// `part`, a piece of these bytes, kept where it lies: a table of a font file is not copied
    /// to be read, whether it is a few thousand bytes or the outlines of every letter of a
    /// language, which are many megabytes.
    fn hold(&self, part: &[u8]) -> Option<Held> {
        let range = within(self.get(), part)?;
        Some(match self {
            Bytes::Static(b) => {
                let all: &'static [u8] = b;
                Held::Fixed(all.get(range)?)
            }
            Bytes::Shared(b) => Held::Shared(b.clone(), range),
        })
    }
}

/// Where `part` lies in `whole`, if it is a piece of it.
fn within(whole: &[u8], part: &[u8]) -> Option<Range<usize>> {
    let from = (part.as_ptr() as usize).checked_sub(whole.as_ptr() as usize)?;
    let to = from.checked_add(part.len())?;
    (to <= whole.len()).then_some(from..to)
}

/// An sfnt file. The parsed form borrows the bytes, so it can only be kept for static data; for
/// embedded fonts it is made again when needed, from where its tables were found to lie the first
/// time: a glyph asks for it more than once, and a page has thousands. What the font's programs
/// left the first time they were run is kept, and handed to it each time.
pub struct Sfnt {
    data: Bytes,
    index: u32,
    parsed: Option<h1_ttf::Font<'static>>,
    plan: Option<h1_ttf::Plan>,
    ran: OnceLock<h1_ttf::Ran>,
}

impl Sfnt {
    fn new(data: Bytes, index: u32) -> Option<Sfnt> {
        let (parsed, plan) = match &data {
            Bytes::Static(b) => (Some(h1_ttf::Font::parse(b, index).ok()?), None),
            Bytes::Shared(b) => (None, Some(h1_ttf::Font::parse(b, index).ok()?.plan())),
        };
        Some(Sfnt { data, index, parsed, plan, ran: OnceLock::new() })
    }

    pub fn with<R>(&self, f: impl FnOnce(&h1_ttf::Font) -> R) -> Option<R> {
        match &self.parsed {
            Some(p) => Some(f(p)),
            None => {
                let again = self.plan.as_ref().and_then(|p| h1_ttf::Font::again(self.data.get(), p));
                let font = match again {
                    Some(font) => font,
                    None => h1_ttf::Font::parse(self.data.get(), self.index).ok()?,
                };
                let known = self.ran.get();
                if let Some(ran) = known {
                    font.resume(ran);
                }
                let r = f(&font);
                if known.is_none()
                    && let Some(ran) = font.ran()
                {
                    let _ = self.ran.set(ran);
                }
                Some(r)
            }
        }
    }
}

pub struct Type1 {
    font: Type1Font,
    names: Vec<String>,
    index: HashMap<String, u32>,
}

pub enum Outlines {
    Glyf,
    Cff(Box<CffFont>),
    Type1(Box<Type1>),
}

/// What the PDF says the program is; the bytes have the last word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    Type1,
    TrueType,
    Compact,
}

pub struct Program {
    pub sfnt: Option<Sfnt>,
    pub outlines: Outlines,
    by_unicode: OnceLock<HashMap<u32, u32>>,
}

impl Program {
    /// Recognizes the format from the data; `None` when nothing can be drawn with it.
    pub fn load(data: Vec<u8>, hint: Hint, length1: Option<usize>, length2: Option<usize>) -> Option<Program> {
        let signature = data.get(..4).unwrap_or(&[]);
        let first = match signature {
            [0, 1, 0, 0] | b"true" | b"OTTO" | b"ttcf" => Hint::TrueType,
            [b'%', b'!', ..] | [0x80, 1, ..] => Hint::Type1,
            [1, 0..=9, 4..=255, 1..=4] => Hint::Compact,
            _ => hint,
        };
        // A compact font is its bytes and nothing else: it keeps them as they came. If they are
        // no such font after all, they come back for the other ways to read them.
        let data = if first == Hint::Compact {
            match CffFont::parse_held(Held::Own(data)) {
                Ok(font) if font.num_glyphs() > 0 => return Program::new(None, Outlines::Cff(Box::new(font))),
                Ok(font) => font.into_held(),
                Err((_, held)) => held,
            }
        } else {
            Held::Own(data)
        };
        let Held::Own(data) = data else { return None };
        let data: Arc<[u8]> = data.into();
        let order = match first {
            Hint::TrueType => [Hint::TrueType, Hint::Compact, Hint::Type1],
            Hint::Type1 => [Hint::Type1, Hint::Compact, Hint::TrueType],
            Hint::Compact => [Hint::Compact, Hint::Type1, Hint::TrueType],
        };
        order.into_iter().find_map(|kind| match kind {
            Hint::TrueType => Program::from_sfnt(Bytes::Shared(data.clone()), 0),
            Hint::Compact => Program::from_cff(&data),
            Hint::Type1 => Program::from_type1(&data, length1, length2),
        })
    }

    fn new(sfnt: Option<Sfnt>, outlines: Outlines) -> Option<Program> {
        let p = Program { sfnt, outlines, by_unicode: OnceLock::new() };
        (p.num_glyphs() > 0).then_some(p)
    }

    pub fn from_sfnt(data: Bytes, index: u32) -> Option<Program> {
        if let Some(sfnt) = Sfnt::new(match &data {
            Bytes::Static(b) => Bytes::Static(b),
            Bytes::Shared(b) => Bytes::Shared(b.clone()),
        }, index)
        {
            if sfnt.with(|f| f.has_glyf()) == Some(true) {
                return Program::new(Some(sfnt), Outlines::Glyf);
            }
            let held = sfnt.with(|f| f.table(b"CFF ").and_then(|t| sfnt.data.hold(t))).flatten()?;
            let cff = CffFont::parse_held(held).ok()?;
            return Program::new(Some(sfnt), Outlines::Cff(Box::new(cff)));
        }
        // OpenType stripped down to little more than its CFF table.
        let cff = bare_table(data.get(), b"CFF ").and_then(|t| data.hold(t)).and_then(|h| CffFont::parse_held(h).ok())?;
        Program::new(None, Outlines::Cff(Box::new(cff)))
    }

    fn from_cff(data: &Arc<[u8]>) -> Option<Program> {
        let from = |at: usize| CffFont::parse_held(Held::Shared(data.clone(), at..data.len())).ok();
        let font = from(0).or_else(|| {
            // Some producers leave stray bytes in front of the header.
            let skip = data.iter().take(1024).skip(1).position(|b| *b == 1)? + 1;
            from(skip)
        })?;
        Program::new(None, Outlines::Cff(Box::new(font)))
    }

    pub fn from_type1(data: &[u8], length1: Option<usize>, length2: Option<usize>) -> Option<Program> {
        let font = Type1Font::parse(data, length1, length2).ok()?;
        // The parser gives them in no particular order. Handles have to be the same every time, and
        // glyph 0 has to be the undefined glyph as in the other formats.
        let mut names = font.glyph_names();
        names.sort_by(|a, b| (a != ".notdef", a).cmp(&(b != ".notdef", b)));
        let index = names.iter().cloned().zip(0u32..MAX_GLYPHS).collect();
        Program::new(None, Outlines::Type1(Box::new(Type1 { font, names, index })))
    }

    pub fn num_glyphs(&self) -> u32 {
        let n = match &self.outlines {
            Outlines::Glyf => self.sfnt.as_ref().and_then(|s| s.with(|f| u32::from(f.num_glyphs()))).unwrap_or(0),
            Outlines::Cff(c) => c.num_glyphs(),
            Outlines::Type1(t) => t.names.len() as u32,
        };
        n.min(MAX_GLYPHS)
    }

    /// True for programs whose glyphs are found through an sfnt cmap.
    pub fn is_truetype(&self) -> bool {
        matches!(self.outlines, Outlines::Glyf)
    }

    /// Type 1 programs know their glyphs by name only; an index in one of them means nothing.
    pub fn has_glyph_order(&self) -> bool {
        !matches!(self.outlines, Outlines::Type1(_))
    }

    pub fn is_cid_keyed(&self) -> bool {
        matches!(&self.outlines, Outlines::Cff(c) if c.is_cid_keyed())
    }

    pub fn glyph_by_cid(&self, cid: u32) -> Option<u32> {
        match &self.outlines {
            Outlines::Cff(c) if c.is_cid_keyed() => c.glyph_by_cid(cid),
            _ => None,
        }
    }

    pub fn glyph_by_name(&self, name: &str) -> Option<u32> {
        match &self.outlines {
            Outlines::Cff(c) => c.glyph_by_name(name).or_else(|| self.post_name(name)),
            Outlines::Type1(t) => t.index.get(name).copied(),
            Outlines::Glyf => self.post_name(name),
        }
    }

    fn post_name(&self, name: &str) -> Option<u32> {
        self.sfnt.as_ref()?.with(|f| f.glyph_by_name(name))?.map(u32::from)
    }

    /// Glyph of a code in the encoding built into a Type 1 or CFF program.
    pub fn glyph_by_code(&self, code: u8) -> Option<u32> {
        match &self.outlines {
            Outlines::Cff(c) => c.glyph_by_code(code),
            Outlines::Type1(t) => t.index.get(t.font.encoding_name(code)?).copied(),
            Outlines::Glyf => None,
        }
    }

    pub fn glyph_name(&self, glyph: u32) -> Option<String> {
        match &self.outlines {
            Outlines::Cff(c) => c.glyph_name(glyph),
            Outlines::Type1(t) => t.names.get(glyph as usize).cloned(),
            Outlines::Glyf => {
                let g = u16::try_from(glyph).ok()?;
                self.sfnt.as_ref()?.with(|f| f.glyph_name(g)).flatten()
            }
        }
    }

    pub fn has_unicode_cmap(&self) -> bool {
        self.sfnt.as_ref().and_then(|s| s.with(|f| f.cmap_subtables().iter().any(is_unicode_cmap))).unwrap_or(false)
    }

    /// Glyph of a character through the cmap or, for Type 1 and CFF, through the glyph names.
    pub fn glyph_by_unicode(&self, u: u32) -> Option<u32> {
        if let Some(s) = &self.sfnt
            && let Some(g) = s.with(|f| f.glyph_for_unicode(u)).flatten()
        {
            return Some(u32::from(g));
        }
        if self.is_truetype() || self.is_cid_keyed() {
            return None;
        }
        let map = self.by_unicode.get_or_init(|| {
            let _p = h1_core::prof!("font.names");
            let mut m = HashMap::new();
            for g in 0..self.num_glyphs().min(1 << 16) {
                let u = match &self.outlines {
                    // Read where the font has it written: nearly every name is plain letters.
                    Outlines::Cff(c) => c.glyph_name_bytes(g).and_then(|b| match std::str::from_utf8(b) {
                        Ok(name) => names::to_unicode(name),
                        Err(_) => names::to_unicode(&String::from_utf8_lossy(b)),
                    }),
                    _ => self.glyph_name(g).as_deref().and_then(names::to_unicode),
                };
                if let Some(u) = u {
                    m.entry(u).or_insert(g);
                }
            }
            m
        });
        map.get(&u).copied()
    }

    fn matrix(&self, glyph: u32) -> Matrix {
        let m = match &self.outlines {
            Outlines::Glyf => {
                let upem = self.sfnt.as_ref().and_then(|s| s.with(|f| f.units_per_em())).unwrap_or(1000);
                let k = 1.0 / f64::from(upem.max(1));
                return Matrix::new(k, 0.0, 0.0, k, 0.0, 0.0);
            }
            Outlines::Cff(c) => {
                let head = || self.sfnt.as_ref()?.with(|f| f.table(b"head").map(|_| f.units_per_em()))?;
                cff_matrix(c.font_matrix(), c.font_matrix_for_glyph(glyph), head())
            }
            Outlines::Type1(t) => t.font.font_matrix(),
        };
        let m = Matrix::new(m[0].into(), m[1].into(), m[2].into(), m[3].into(), m[4].into(), m[5].into());
        // A usable matrix has an area of around one em per thousand units; accept five orders around it.
        let sane = m.is_finite() && (1e-11..1e-1).contains(&m.det().abs());
        if sane { m } else { Matrix::new(0.001, 0.0, 0.0, 0.001, 0.0, 0.0) }
    }

    /// Advance stated by the font program, in ems.
    pub fn advance(&self, glyph: u32) -> Option<f64> {
        if let Some(s) = &self.sfnt
            && let Ok(g) = u16::try_from(glyph)
            && let Some((w, upem)) = s.with(|f| {
                (f.table(b"hmtx").is_some() && g < f.num_glyphs().max(1)).then(|| (f.advance_width(g), f.units_per_em()))
            }).flatten()
        {
            return Some(f64::from(w) / f64::from(upem.max(1)));
        }
        let mut sink = Sink::new(Matrix::IDENTITY);
        let metrics = match &self.outlines {
            Outlines::Glyf => return None,
            Outlines::Cff(c) => c.outline(glyph, &mut sink),
            Outlines::Type1(t) => t.font.outline(t.names.get(glyph as usize)?, &mut sink),
        };
        let w = f64::from(metrics.ok()?.advance_width?) * self.matrix(glyph).a;
        w.is_finite().then_some(w)
    }

    /// Outline in text space for font size 1.
    pub fn outline(&self, glyph: u32) -> Option<Path> {
        let mut sink = Sink::new(self.matrix(glyph));
        match &self.outlines {
            Outlines::Glyf => {
                let g = u16::try_from(glyph).ok()?;
                self.sfnt.as_ref()?.with(|f| f.outline(g, &mut sink).is_ok_and(|drawn| drawn)).filter(|drawn| *drawn)?;
            }
            Outlines::Cff(c) => {
                c.outline(glyph, &mut sink).ok()?;
            }
            Outlines::Type1(t) => {
                t.font.outline(t.names.get(glyph as usize)?, &mut sink).ok()?;
            }
        }
        (sink.finite && !sink.path.is_empty()).then_some(sink.path)
    }
}

/// The matrix that applies to a CFF glyph, given the font's, the product of it and the one of the glyph's
/// part of a CID-keyed font, and the units per em of the sfnt around it.
fn cff_matrix(top: [f32; 6], glyph: [f32; 6], upem: Option<u16>) -> [f32; 6] {
    let scale = |k: f32| [k, 0.0, 0.0, k, 0.0, 0.0];
    let is_default = |m: &[f32; 6]| m.iter().zip(scale(0.001)).all(|(a, b)| (a - b).abs() < 1e-7);
    let mut m = glyph;
    if is_default(&top) {
        // The default is what the parser reports for "not given" too. A part that brings the whole
        // scale itself must then not be scaled again.
        let part = glyph.map(|v| v * 1000.0);
        if (part[0] * part[3] - part[1] * part[2]).abs() < 1e-2 {
            m = part;
        }
    }
    match upem {
        // The default matrix inside an sfnt says nothing: there the em is in the `head` table.
        Some(u) if u != 1000 && is_default(&m) => scale(1.0 / f32::from(u.max(1))),
        _ => m,
    }
}

pub fn is_unicode_cmap(sub: &(u16, u16, u16)) -> bool {
    matches!(sub, (0, 0..=4 | 6, _) | (3, 1 | 10, _))
}

/// Finds a table by reading the directory only.
fn bare_table<'a>(data: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
    let count = usize::from(u16::from_be_bytes([*data.get(4)?, *data.get(5)?]));
    let records = data.get(12..)?;
    let record = records.chunks_exact(16).take(count).find(|r| r.starts_with(tag))?;
    let word = |i: usize| record.get(i..i + 4).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes);
    let (offset, len) = (word(8)? as usize, word(12)? as usize);
    let table = data.get(offset..)?;
    Some(table.get(..len).unwrap_or(table))
}

struct Sink {
    path: Path,
    m: Matrix,
    finite: bool,
}

impl Sink {
    fn new(m: Matrix) -> Sink {
        Sink { path: Path::new(), m, finite: true }
    }

    fn at(&mut self, x: f32, y: f32) -> (f64, f64) {
        let p = self.m.apply(x.into(), y.into());
        self.finite &= p.x.is_finite() && p.y.is_finite();
        (p.x, p.y)
    }
}

impl h1_ttf::OutlineSink for Sink {
    fn move_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.at(x, y);
        self.path.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.at(x, y);
        self.path.line_to(x, y);
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (cx, cy) = self.at(cx, cy);
        let (x, y) = self.at(x, y);
        self.path.quad_to(cx, cy, x, y);
    }
    fn close(&mut self) {
        self.path.close();
    }
}

impl h1_cff::OutlineSink for Sink {
    fn move_to(&mut self, x: f32, y: f32) {
        h1_ttf::OutlineSink::move_to(self, x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        h1_ttf::OutlineSink::line_to(self, x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (x1, y1) = self.at(x1, y1);
        let (x2, y2) = self.at(x2, y2);
        let (x, y) = self.at(x, y);
        self.path.cubic_to(x1, y1, x2, y2, x, y);
    }
    fn close(&mut self) {
        self.path.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cff_matrices() {
        let k = |v: f32| [v, 0.0, 0.0, v, 0.0, 0.0];
        let close = |a: [f32; 6], b: f32| (a[0] / b - 1.0).abs() < 1e-3 && (a[3] / b - 1.0).abs() < 1e-3;
        // Plain fonts; matrix split in 0.001 and 1; both parts complete; only the part's given.
        assert!(close(cff_matrix(k(0.001), k(0.001), None), 0.001));
        assert!(close(cff_matrix(k(0.0005), k(0.0005), None), 0.0005));
        assert!(close(cff_matrix(k(1.0), k(0.001), None), 0.001));
        assert!(close(cff_matrix(k(0.001), k(1e-6), None), 0.001));
        assert!(close(cff_matrix(k(0.001), k(0.001 / 64.0), None), 1.0 / 64.0));
        // Inside an sfnt.
        assert!(close(cff_matrix(k(0.001), k(0.001), Some(2048)), 1.0 / 2048.0));
        assert!(close(cff_matrix(k(0.001), k(0.001), Some(1000)), 0.001));
        assert!(close(cff_matrix(k(0.0005), k(0.0005), Some(2048)), 0.0005));
        assert!(close(cff_matrix(k(0.001), k(0.001), Some(0)), 1.0));
    }
}
