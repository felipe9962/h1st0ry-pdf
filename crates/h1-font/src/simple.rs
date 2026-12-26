//! Simple fonts: 256 codes, resolved to glyphs and advances when the font is loaded.

use crate::cmap::ToUnicode;
use crate::encoding::{Base, Encoding};
use crate::faces::{self, OWN};
use crate::names;
use crate::program::{Outlines, Program, is_unicode_cmap};
use crate::substitute::{FLAG_NONSYMBOLIC, FLAG_SYMBOLIC, Kind, Substitute, Traits};
use crate::{Glyph, NO_GLYPH, data, metrics};
use h1_core::doc::Document;
use h1_core::object::Dict;

/// Everything about the font that glyph selection needs.
pub struct Source<'a> {
    pub doc: &'a Document,
    pub dict: &'a Dict,
    pub descriptor: Option<&'a Dict>,
    pub traits: Traits,
    pub truetype: bool,
}

/// Finds glyph, advance and stretch for every code. `program` is the embedded font, if usable.
pub fn load(src: &Source, program: Option<&Program>, substitute: &Substitute) -> Vec<Glyph> {
    let encoding = Encoding::load(src.doc, src.dict);
    let widths = metrics::simple(src.doc, src.dict);
    let missing = src.descriptor.and_then(|d| src.doc.key_num(d, b"MissingWidth")).filter(|w| w.is_finite());
    let to_unicode = ToUnicode::load(src.doc, src.dict);
    let mut out = Vec::with_capacity(256);
    if let Some(p) = program {
        let glyphs = embedded_glyphs(p, &encoding, src, to_unicode.as_ref());
        // A TrueType font keeps its first glyph for the codes it has no glyph for, often a box, and that is
        // what such a code draws: whoever reads the page is meant to see that something is missing there.
        let lost = (matches!(p.outlines, Outlines::Glyf) && p.outline(0).is_some()).then_some(0);
        for (code, own) in (0..=255u8).zip(glyphs) {
            let width = match widths.values.get(usize::from(code)).copied().flatten() {
                Some(w) => w / 1000.0,
                None if widths.present => missing.unwrap_or(0.0) / 1000.0,
                None => own
                    .and_then(|g| p.advance(g))
                    .or(missing.map(|w| w / 1000.0))
                    .or_else(|| p.advance(0))
                    .unwrap_or(0.0),
            };
            out.push(glyph(code, own.or(lost).map_or(NO_GLYPH, |g| faces::handle(OWN, g)), width, 1.0));
        }
        return out;
    }
    let names = substitute_names(&encoding, src.truetype, src.traits.has(FLAG_NONSYMBOLIC), substitute.kind);
    for (code, name) in (0..=255u8).zip(&names) {
        let handle = substitute.glyph(code, name).or_else(|| {
            // Private names (`g12`) say nothing to a stand-in; /ToUnicode may.
            let private = names::to_unicode(name).is_none() && name != ".notdef";
            let u = to_unicode.as_ref().filter(|_| private)?.get(code.into(), 1)?;
            substitute.by_unicode(None, u)
        });
        let natural = handle.and_then(|h| {
            let (slot, g) = faces::split(h);
            faces::advance(slot, g)
        });
        let declared = match widths.values.get(usize::from(code)).copied().flatten() {
            Some(w) => Some((w / 1000.0, true)),
            None if widths.present => Some((missing.unwrap_or(0.0) / 1000.0, false)),
            None => None,
        };
        let (width, scale) = match declared {
            Some((w, explicit)) => (w, stretch(w, natural, explicit)),
            None => match (substitute.standard_width(name), natural) {
                (Some(w), n) => (w, stretch(w, n, true)),
                // The standard metrics are whole thousandths.
                (None, Some(n)) => ((n * 1000.0).round() / 1000.0, 1.0),
                // Files that encode the space as `.notdef` still mean a space.
                (None, None) => {
                    let space = (code == 32).then(|| substitute.glyph(32, "space")).flatten().and_then(|h| {
                        let (slot, g) = faces::split(h);
                        faces::advance(slot, g)
                    });
                    match space {
                        Some(n) => ((n * 1000.0).round() / 1000.0, 1.0),
                        None => (missing.unwrap_or(0.0) / 1000.0, 1.0),
                    }
                }
            },
        };
        out.push(glyph(code, handle.unwrap_or(NO_GLYPH), width, scale));
    }
    out
}

fn glyph(code: u8, glyph: u32, width: f64, x_scale: f32) -> Glyph {
    Glyph {
        code: code.into(),
        glyph,
        advance: if width.is_finite() { width.clamp(-1e5, 1e5) as f32 } else { 0.0 },
        is_space: code == 32,
        v_advance: 0.0,
        v_origin: [0.0, 0.0],
        x_scale,
    }
}

/// Stretch that gives a substituted glyph the declared width. A width that is only a default may
/// squeeze a glyph that would run into its neighbours but never inflates it.
pub fn stretch(declared: f64, natural: Option<f64>, explicit: bool) -> f32 {
    let Some(natural) = natural else { return 1.0 };
    if !(declared > 0.0 && natural > 0.0) {
        return 1.0;
    }
    let ratio = declared / natural;
    if !ratio.is_finite() || (ratio - 1.0).abs() <= 0.02 || (ratio > 1.0 && !explicit) {
        return 1.0;
    }
    ratio.clamp(0.5, 2.0) as f32
}

fn substitute_names(encoding: &Encoding, truetype: bool, nonsymbolic: bool, kind: Kind) -> Vec<std::borrow::Cow<'static, str>> {
    let base = match kind {
        // These two always keep their own encoding: files that say WinAnsi here do not mean it.
        Kind::Symbol => Base::Symbol,
        Kind::Dingbats => Base::ZapfDingbats,
        Kind::Text | Kind::Wingdings => match encoding.base {
            Some(Base::MacExpert) if truetype => Base::WinAnsi,
            Some(b) => b,
            // A TrueType font that says nothing of its characters is taken for one of Windows,
            // unless it says they are the Latin ones: those have the standard encoding.
            None if truetype && !encoding.present && !nonsymbolic => Base::WinAnsi,
            None => Base::Standard,
        },
    };
    encoding.names(base)
}

fn embedded_glyphs(p: &Program, e: &Encoding, src: &Source, tu: Option<&ToUnicode>) -> Vec<Option<u32>> {
    // The kind of program decides, except that an OpenType font with CFF outlines can be used as
    // either: then the font dictionary has the say.
    let by_cmap = match &p.outlines {
        Outlines::Glyf => true,
        Outlines::Cff(_) => src.truetype && p.sfnt.is_some(),
        Outlines::Type1(_) => false,
    };
    let mut glyphs = if by_cmap { truetype_glyphs(p, e, src, tu) } else { type1_glyphs(p, e, src, tu) };
    if glyphs.iter().all(Option::is_none) && p.has_glyph_order() {
        let n = p.num_glyphs();
        glyphs = (0..256u32).map(|c| (c > 0 && c < n).then_some(c)).collect();
    }
    glyphs
}

/// A glyph found by looking a name's character up, in any of its equivalent code points.
fn by_character(p: &Program, u: u32) -> Option<u32> {
    std::iter::once(&u).chain(names::alternates(u)).find_map(|u| p.glyph_by_unicode(*u))
}

fn type1_glyphs(p: &Program, e: &Encoding, src: &Source, tu: Option<&ToUnicode>) -> Vec<Option<u32>> {
    let symbolic = src.traits.flags.is_some_and(|f| f & FLAG_SYMBOLIC != 0);
    let table = e.names(e.base.unwrap_or(Base::BuiltIn));
    let n = if p.has_glyph_order() { p.num_glyphs() } else { 0 };
    let mut glyphs: Vec<Option<u32>> = (0..=255u8)
        .zip(&table)
        .map(|(code, name)| {
            if p.is_cid_keyed() {
                // No names at all: such files use the code as CID.
                return p.glyph_by_cid(code.into()).filter(|g| *g != 0);
            }
            if name.is_empty() {
                return p.glyph_by_code(code);
            }
            if name == ".notdef" {
                return None;
            }
            let u = names::to_unicode(name);
            p.glyph_by_name(name)
                .or_else(|| by_character(p, u?))
                .or_else(|| names::index_in_name(name).filter(|g| u.is_none() && *g < n))
                .or_else(|| {
                    // The named encoding does not fit a font with an encoding of its own: use that one.
                    let g = p.glyph_by_code(code).filter(|_| !e.is_difference(code))?;
                    let standard = data::STANDARD.get(usize::from(code)).copied();
                    (symbolic || p.glyph_name(g).as_deref() != standard).then_some(g)
                })
                .or_else(|| by_character(p, tu.filter(|_| u.is_none())?.get(code.into(), 1)?))
        })
        .collect();
    if glyphs.iter().all(Option::is_none) && !p.is_cid_keyed() {
        // A lost built-in encoding: the glyph names usually still follow the standard one.
        for (slot, name) in glyphs.iter_mut().zip(&data::STANDARD) {
            *slot = p.glyph_by_name(name).filter(|_| !name.is_empty());
        }
    }
    glyphs
}

/// `a.alt` → `a`.
fn stem(name: &str) -> Option<&str> {
    name.split_once('.').map(|(s, _)| s).filter(|s| !s.is_empty())
}

/// ISO 32000-1, 9.6.6.4, with the fallbacks viewers have settled on.
fn truetype_glyphs(p: &Program, e: &Encoding, src: &Source, tu: Option<&ToUnicode>) -> Vec<Option<u32>> {
    let Some(sfnt) = &p.sfnt else { return vec![None; 256] };
    let flags = src.traits.flags.unwrap_or(0);
    let nonsymbolic = flags & FLAG_NONSYMBOLIC != 0;
    let symbolic = flags & FLAG_SYMBOLIC != 0;
    let base = match e.base {
        Some(Base::MacExpert) => Base::WinAnsi,
        Some(b) => b,
        None => Base::Standard,
    };
    let mut table = e.names(base);
    if base == Base::MacRoman
        && !e.is_difference(0xdb)
        && let Some(name) = table.get_mut(0xdb)
    {
        // Table 115 again: in TrueType fonts the euro has taken the place of the currency sign.
        *name = "Euro".into();
    }
    let n = p.num_glyphs();
    let own_name = |name: &str| match &p.outlines {
        Outlines::Cff(c) => c.glyph_by_name(name),
        _ => None,
    };
    sfnt.with(|f| {
        let subtables = f.cmap_subtables();
        let unicode = subtables.iter().any(is_unicode_cmap);
        let symbol_cmap = subtables.iter().any(|s| (s.0, s.1) == (3, 0));
        // The standard has symbolic fonts ignore /Encoding, but the flag is wrong so often that viewers
        // believe it only when there is no better cmap than the symbol one.
        let use_names = e.present && (nonsymbolic || !symbolic || unicode || !symbol_cmap);
        let of_char = |u: u32| std::iter::once(&u).chain(names::alternates(u)).find_map(|u| f.glyph_for_unicode(*u));
        let mac = |c: u8| subtables.iter().any(|s| (s.0, s.1) == (1, 0)).then(|| f.glyph_for_mac_roman(c)).flatten();
        let symbol = |c: u8| symbol_cmap.then(|| f.glyph_for_symbol(c)).flatten();
        let by_post = |name: &str, u: Option<u32>| {
            let uni = || f.glyph_by_name(&format!("uni{:04X}", u?));
            f.glyph_by_name(name).or_else(uni).or_else(|| f.glyph_by_name(stem(name)?))
        };
        let by_name = |code: u8, name: &str| -> Option<u32> {
            if name.is_empty() || name == ".notdef" {
                return None;
            }
            let u = names::to_unicode(name);
            // A variant asked for by the name the font itself gives it (`a.sc`) is that glyph, and
            // not the plain character the name would otherwise stand for.
            let variant = stem(name).filter(|_| e.is_difference(code)).and_then(|_| f.glyph_by_name(name).map(u32::from).or_else(|| own_name(name)));
            if variant.is_some() {
                return variant;
            }
            u.and_then(of_char)
                .or_else(|| mac(names::mac_code(name).or_else(|| names::mac_code(stem(name)?))?))
                .or_else(|| by_post(name, u).filter(|_| e.is_difference(code)))
                .or_else(|| symbol(code))
                .or_else(|| f.glyph_for_unicode(0xf000 + u32::from(code)))
                .or_else(|| by_post(name, u))
                .map(u32::from)
                .or_else(|| own_name(name))
                .or_else(|| names::index_in_name(name).filter(|g| u.is_none() && *g < n))
                .or_else(|| of_char(tu?.get(code.into(), 1)?).map(u32::from))
        };
        let by_code = |code: u8| -> Option<u32> {
            let latin = data::WIN_ANSI.get(usize::from(code)).copied().filter(|_| code >= 0x20 && code != 0x7f);
            symbol(code).or_else(|| mac(code)).map(u32::from).or_else(|| p.glyph_by_code(code)).or_else(|| {
                let u = latin.and_then(names::to_unicode).unwrap_or(code.into());
                f.glyph_for_unicode(0xf000 + u32::from(code)).or_else(|| of_char(u)).map(u32::from)
            })
        };
        (0..=255u8)
            .zip(&table)
            .map(|(code, name)| {
                if use_names {
                    // Subset fonts number their glyphs from 1 up: there the code says more than a name.
                    let unknown = names::to_unicode(name).is_none() || symbolic && code < 0x20;
                    by_name(code, name).or_else(|| by_code(code).filter(|_| unknown && name != ".notdef"))
                } else {
                    by_code(code).or_else(|| by_name(code, name).filter(|_| e.present))
                }
                .filter(|g| *g != 0)
                // A symbol cmap that sends the code to glyph 0 on purpose is asking for that glyph
                // (subsetters that number from 0 do it); a code without an entry draws nothing.
                .or_else(|| (!use_names && f.symbol_maps_to_first_glyph(code)).then_some(0))
            })
            .collect()
    })
    .unwrap_or_else(|| vec![None; 256])
}
