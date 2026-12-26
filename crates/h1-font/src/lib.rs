//! PDF fonts: from a font dictionary to character decoding, metrics and glyph outlines
//! (ISO 32000-1, chapter 9).
//!
//! `Font::load` turns any font dictionary into something that can show text. Fonts that are not
//! embedded, or whose program cannot be read, are drawn with one of twelve built-in faces that have
//! the metrics of Helvetica, Times and Courier.
#![forbid(unsafe_code)]

mod cmap;
mod composite;
pub mod data;
mod encoding;
mod faces;
mod mathsynth;
mod metrics;
mod names;
mod program;
mod rangemap;
mod simple;
mod stream;
mod substitute;
mod synth;
mod system;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
mod type3;
mod unicode;

use composite::Composite;
use h1_core::doc::Document;
use h1_core::object::{Dict, Object};
use h1_core::geom::Rect;
use h1_core::path::Path;
use program::{Hint, Program};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, Mutex, PoisonError};
use substitute::{Substitute, Traits};

pub use type3::Type3;
pub use unicode::FontText;

/// Glyph handle of a character with nothing to draw.
pub const NO_GLYPH: u32 = u32::MAX;

/// How many characters of a string are taken at a time (see [`Font::decode_some`]).
pub const PIECE: usize = 4096;

/// Largest font program read, after decompression.
const MAX_PROGRAM: usize = 256 << 20;
/// Points kept in the outline cache of one font before it starts afresh. Real fonts stay far below;
/// a small hostile file can hold thousands of glyphs with tens of thousands of points each.
const MAX_CACHED_POINTS: usize = 4 << 20;

/// One character of a shown string.
#[derive(Clone, Copy, Debug)]
pub struct Glyph {
    /// Character code as read from the string (1 to 4 bytes, big-endian).
    pub code: u32,
    /// Handle to pass to `Font::outline`; `NO_GLYPH` when there is nothing to draw.
    /// For Type 3 fonts this is the character code.
    pub glyph: u32,
    /// Horizontal advance (w0) in text space for font size 1: `width / 1000` for ordinary fonts,
    /// `width × FontMatrix.a` for Type 3.
    pub advance: f32,
    /// True when word spacing (Tw) applies: a single-byte code 32.
    pub is_space: bool,
    /// Vertical writing only: vertical advance (w1y / 1000, normally negative).
    pub v_advance: f32,
    /// Vertical writing only: the position vector v (vx / 1000, vy / 1000).
    pub v_origin: [f32; 2],
    /// Horizontal stretch to apply to the outline (1.0 unless a substitute font had to be
    /// squeezed to the widths the PDF declares).
    pub x_scale: f32,
}

enum Kind {
    /// One entry per code.
    Simple(Vec<Glyph>),
    Composite(Box<Composite>),
    Type3(Box<Type3>, Vec<Glyph>),
}

/// Hashes glyph handles, which are numbers that follow one another: the outlines are asked for
/// with every letter that is shown.
#[derive(Default)]
struct Handle(u64);

impl Hasher for Handle {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u32(u32::from(*b));
        }
    }

    fn write_u32(&mut self, n: u32) {
        let h = (self.0 ^ u64::from(n)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = h ^ h >> 32;
    }
}

#[derive(Default)]
struct Cache {
    /// Each outline with the box that holds its points.
    outlines: HashMap<u32, Option<(Arc<Path>, Rect)>, BuildHasherDefault<Handle>>,
    points: usize,
}

/// A loaded PDF font. Immutable; the outline cache sits behind a lock.
pub struct Font {
    name: String,
    kind: Kind,
    program: Option<Program>,
    cache: Mutex<Cache>,
}

impl Font {
    /// Never fails: a damaged or missing font program falls back to a substitute, a font that
    /// cannot be understood at all yields a font that decodes characters with sane advances and no
    /// outlines.
    pub fn load(doc: &Document, dict: &Dict) -> Font {
        let subtype = doc.resolve_key(dict, b"Subtype");
        let subtype = match subtype.as_name() {
            Some(n) => n,
            None if dict.contains(b"DescendantFonts") => b"Type0",
            None if dict.contains(b"CharProcs") => b"Type3",
            None => b"Type1",
        };
        match subtype {
            b"Type3" => {
                let descriptor = doc.key_dict(dict, b"FontDescriptor");
                let (t, glyphs) = Type3::load(doc, dict, descriptor.as_deref());
                Font::new(base_name(doc, dict, b"Name"), Kind::Type3(Box::new(t), glyphs), None)
            }
            b"Type0" => Font::load_composite(doc, dict),
            _ => {
                let name = base_name(doc, dict, b"BaseFont");
                let descriptor = doc.key_dict(dict, b"FontDescriptor");
                let program = descriptor.as_deref().and_then(|d| embedded_program(doc, d));
                let traits = Traits::load(doc, descriptor.as_deref());
                let src = simple::Source {
                    doc,
                    dict,
                    descriptor: descriptor.as_deref(),
                    traits,
                    truetype: subtype == b"TrueType",
                };
                let mut substitute = Substitute::choose(&name, &traits);
                if program.is_none() {
                    substitute = substitute.installed(&name);
                }
                let glyphs = simple::load(&src, program.as_ref(), &substitute);
                Font::new(name, Kind::Simple(glyphs), program)
            }
        }
    }

    fn load_composite(doc: &Document, dict: &Dict) -> Font {
        // One level only, so a /DescendantFonts that leads back here is just a poor CID font.
        let descendant = match doc.resolve_key(dict, b"DescendantFonts") {
            Object::Array(a) => a.first().map_or(Object::Null, |o| doc.resolve(o)),
            o => o,
        };
        let empty = Dict::new();
        let cid_font = descendant.as_dict().unwrap_or(&empty);
        let descriptor = doc.key_dict(cid_font, b"FontDescriptor").or_else(|| doc.key_dict(dict, b"FontDescriptor"));
        let program = descriptor.as_deref().and_then(|d| embedded_program(doc, d));
        let mut name = base_name(doc, cid_font, b"BaseFont");
        if name.is_empty() {
            name = base_name(doc, dict, b"BaseFont");
        }
        let mut substitute = Substitute::choose(&name, &Traits::load(doc, descriptor.as_deref()));
        if program.is_none() {
            substitute = substitute.installed(&name);
        }
        let c = Composite::load(doc, dict, cid_font, program.as_ref(), substitute);
        Font::new(name, Kind::Composite(Box::new(c)), program)
    }

    fn new(name: String, kind: Kind, program: Option<Program>) -> Font {
        Font { name, kind, program, cache: Mutex::default() }
    }

    /// /BaseFont as written in the file, subset prefix included (/Name for Type 3 fonts).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// True when glyphs come from a font program inside the PDF.
    pub fn is_embedded(&self) -> bool {
        self.program.is_some()
    }

    /// Writing mode 1 (Type 0 fonts with a vertical CMap such as Identity-V).
    pub fn vertical(&self) -> bool {
        matches!(&self.kind, Kind::Composite(c) if c.cmap.wmode == 1)
    }

    /// The character of each one-byte code, for fonts whose codes are one byte and that draw outlines.
    #[inline]
    pub fn simple(&self) -> Option<&[Glyph]> {
        match &self.kind {
            Kind::Simple(glyphs) => Some(glyphs),
            _ => None,
        }
    }

    /// Splits `text` into characters (appends to `out`).
    pub fn decode(&self, text: &[u8], out: &mut Vec<Glyph>) {
        self.decode_some(text, usize::MAX, out);
    }

    /// Splits the beginning of `text` into characters, `most` of them at most (appends to `out`),
    /// and returns how many bytes of it they were: a string can be longer than there is memory
    /// for all its characters at once, and is then taken a piece at a time.
    pub fn decode_some(&self, text: &[u8], most: usize, out: &mut Vec<Glyph>) -> usize {
        match &self.kind {
            Kind::Simple(glyphs) | Kind::Type3(_, glyphs) => {
                let some = &text[..text.len().min(most)];
                out.extend(some.iter().filter_map(|b| glyphs.get(usize::from(*b))));
                some.len()
            }
            Kind::Composite(c) => c.decode(self.program.as_ref(), text, most, out),
        }
    }

    /// Outline of a glyph in text space for font size 1 (glyph space × FontMatrix, so 1 unit = 1 em),
    /// y up. `None` when the glyph is empty or missing. Cached: asking twice returns the same `Arc`.
    pub fn outline(&self, glyph: u32) -> Option<Arc<Path>> {
        self.outline_in(glyph).map(|(path, _)| path)
    }

    /// The outline of a glyph as [`Font::outline`] gives it, with the box that holds its points
    /// ([`Path::bounds`]), found once for all the times the glyph is shown.
    pub fn outline_in(&self, glyph: u32) -> Option<(Arc<Path>, Rect)> {
        if glyph == NO_GLYPH || matches!(self.kind, Kind::Type3(..)) {
            return None;
        }
        let lock = || self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = lock().outlines.get(&glyph) {
            return known.clone();
        }
        let (slot, index) = faces::split(glyph);
        let path = match slot {
            faces::OWN => self.program.as_ref().and_then(|p| p.outline(index)),
            _ => faces::outline(slot, index),
        };
        let path = path.map(|p| {
            let b = p.bounds();
            (Arc::new(p), b)
        });
        let mut cache = lock();
        let points = path.as_ref().map_or(0, |(p, _)| p.pts.len()) + 1;
        if cache.points.saturating_add(points) > MAX_CACHED_POINTS {
            *cache = Cache::default();
        }
        // Another thread may have been faster: everybody gets the outline that is in the cache.
        if let Some(known) = cache.outlines.get(&glyph) {
            return known.clone();
        }
        cache.points += points;
        cache.outlines.insert(glyph, path.clone());
        path
    }

    /// Name of a glyph in the font program that draws it, when that has names. For diagnostics.
    pub fn glyph_name(&self, glyph: u32) -> Option<String> {
        if glyph == NO_GLYPH || matches!(self.kind, Kind::Type3(..)) {
            return None;
        }
        match faces::split(glyph) {
            (faces::OWN, index) => self.program.as_ref()?.glyph_name(index),
            (slot, index) => faces::face(slot)?.glyph_name(index),
        }
    }

    /// The Type 3 parts of the font; `None` for every other kind.
    pub fn type3(&self) -> Option<&Type3> {
        match &self.kind {
            Kind::Type3(t, _) => Some(t),
            _ => None,
        }
    }
}

impl std::fmt::Debug for Font {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match &self.kind {
            Kind::Simple(_) => "simple",
            Kind::Composite(_) => "composite",
            Kind::Type3(..) => "Type3",
        };
        let program = match self.program.as_ref().map(|p| (&p.outlines, p.sfnt.is_some())) {
            None if matches!(self.kind, Kind::Type3(..)) => "glyph procedures",
            None => "substitute",
            Some((program::Outlines::Glyf, _)) => "TrueType",
            Some((program::Outlines::Cff(_), true)) => "OpenType CFF",
            Some((program::Outlines::Cff(_), false)) => "CFF",
            Some((program::Outlines::Type1(_), _)) => "Type 1",
        };
        let glyphs = self.program.as_ref().map_or(0, Program::num_glyphs);
        f.debug_struct("Font")
            .field("name", &self.name)
            .field("kind", &kind)
            .field("program", &program)
            .field("glyphs", &glyphs)
            .field("vertical", &self.vertical())
            .finish()
    }
}

fn base_name(doc: &Document, dict: &Dict, key: &[u8]) -> String {
    match doc.resolve_key(dict, key) {
        Object::Name(n) => String::from_utf8_lossy(n.as_bytes()).into_owned(),
        Object::Str(s) => String::from_utf8_lossy(&s).into_owned(),
        _ => String::new(),
    }
}

/// The embedded font program of a descriptor, whatever key it sits under and whatever it really is.
fn embedded_program(doc: &Document, descriptor: &Dict) -> Option<Program> {
    let keys: [(&[u8], Hint); 3] =
        [(b"FontFile2", Hint::TrueType), (b"FontFile3", Hint::Compact), (b"FontFile", Hint::Type1)];
    keys.iter().find_map(|(key, hint)| {
        let Object::Stream(s) = doc.resolve_key(descriptor, key) else { return None };
        let length = |k: &[u8]| doc.key_int(&s.dict, k).and_then(|n| usize::try_from(n).ok());
        let data = stream::bytes(doc, &s, MAX_PROGRAM);
        Program::load(data, *hint, length(b"Length1"), length(b"Length2"))
    })
}

const _: () = {
    const fn shareable<T: Send + Sync>() {}
    shareable::<Font>()
};
