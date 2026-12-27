//! Faces shared by all fonts: the built-in ones and fonts found on the system.
//!
//! There are two built-in sets of twelve faces. TeX Gyre (Heros, Termes, Cursor) comes first: its
//! designs are those of the standard fonts a document without embedded fonts was made for, where
//! Liberation follows Arial and Times New Roman. Liberation has the scripts TeX Gyre lacks, and
//! the glyph order of the Microsoft fonts.
//!
//! A glyph handle is `slot << 24 | glyph index`. Slot 0 is the font's own program, the others are
//! resolved here, so handles need no per-font state.

use crate::cmap::Ordering;
use crate::program::{Bytes, Program};
use crate::{mathsynth, names, synth, system};
use h1_core::path::Path;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

pub const SLOT_SHIFT: u32 = 24;
const INDEX_MASK: u32 = (1 << SLOT_SHIFT) - 1;

/// Where the glyphs of a handle come from.
pub type Slot = u8;
pub const OWN: Slot = 0;
const FIRST_BUILT_IN: Slot = 1;
const FIRST_SYSTEM: Slot = 16;
/// The Liberation counterparts of the built-in faces, in the same order.
const FIRST_WIDE: Slot = 32;
/// Hand-drawn glyphs; the glyph index is the ZapfDingbats code or `MATH` plus the Symbol code.
pub const SYNTH: Slot = 64;
const MATH: u32 = 256;
/// Installed fonts that documents name, in the order they are first asked for.
const FIRST_NAMED: Slot = 128;
const NAMED_SLOTS: usize = 64;
/// Names remembered, installed or not.
const MAX_NAMES: usize = 4096;
static NAMED: [OnceLock<Program>; NAMED_SLOTS] = [const { OnceLock::new() }; NAMED_SLOTS];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Sans,
    Serif,
    Mono,
}

pub fn handle(slot: Slot, glyph: u32) -> u32 {
    u32::from(slot) << SLOT_SHIFT | glyph & INDEX_MASK
}

pub fn split(handle: u32) -> (Slot, u32) {
    ((handle >> SLOT_SHIFT) as Slot, handle & INDEX_MASK)
}

macro_rules! fonts {
    ($prefix:literal, $ext:literal: $($file:literal),*) => { [$(include_bytes!(concat!("../fonts/", $prefix, $file, $ext))),*] };
}

static GYRE: [&[u8]; 12] = fonts!("texgyre", ".otf":
    "heros-regular", "heros-bold", "heros-italic", "heros-bolditalic",
    "termes-regular", "termes-bold", "termes-italic", "termes-bolditalic",
    "cursor-regular", "cursor-bold", "cursor-italic", "cursor-bolditalic"
);

static LIBERATION: [&[u8]; 12] = fonts!("Liberation", ".ttf":
    "Sans-Regular", "Sans-Bold", "Sans-Italic", "Sans-BoldItalic",
    "Serif-Regular", "Serif-Bold", "Serif-Italic", "Serif-BoldItalic",
    "Mono-Regular", "Mono-Bold", "Mono-Italic", "Mono-BoldItalic"
);

pub fn built_in(family: Family, bold: bool, italic: bool) -> Slot {
    let f = match family {
        Family::Sans => 0,
        Family::Serif => 4,
        Family::Mono => 8,
    };
    FIRST_BUILT_IN + f + u8::from(bold) + 2 * u8::from(italic)
}

/// The Liberation face that stands behind a built-in one.
pub fn wide(slot: Slot) -> Option<Slot> {
    if (FIRST_WIDE..FIRST_WIDE + 12).contains(&slot) {
        return Some(slot);
    }
    (FIRST_BUILT_IN..FIRST_BUILT_IN + 12).contains(&slot).then(|| slot - FIRST_BUILT_IN + FIRST_WIDE)
}

/// Position among the twelve faces of a set, for a slot of either set.
fn built_in_index(slot: Slot) -> Option<u8> {
    let first = if slot >= FIRST_WIDE { FIRST_WIDE } else { FIRST_BUILT_IN };
    slot.checked_sub(first).filter(|i| *i < 12)
}

/// Fonts looked for on the system, in slot order from `FIRST_SYSTEM`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemFont {
    Symbol,
    Dingbats,
    Cjk(Ordering, Family),
    /// Fonts with wide coverage, tried one after the other for characters nothing else has.
    Fallback(u8),
}

pub const FALLBACKS: u8 = 4;
const SYSTEM_SLOTS: usize = 10 + FALLBACKS as usize;

fn system_index(f: SystemFont) -> usize {
    match f {
        SystemFont::Symbol => 0,
        SystemFont::Dingbats => 1,
        SystemFont::Cjk(o, family) => {
            let o = match o {
                Ordering::Japan1 => 0,
                Ordering::Gb1 => 1,
                Ordering::Cns1 => 2,
                Ordering::Korea1 => 3,
            };
            2 + 2 * o + usize::from(family == Family::Serif)
        }
        SystemFont::Fallback(i) => 10 + usize::from(i.min(FALLBACKS - 1)),
    }
}

fn system_at(index: usize) -> Option<SystemFont> {
    Some(match index {
        0 => SystemFont::Symbol,
        1 => SystemFont::Dingbats,
        2..=9 => {
            let o = [Ordering::Japan1, Ordering::Gb1, Ordering::Cns1, Ordering::Korea1].get((index - 2) / 2)?;
            SystemFont::Cjk(*o, if index % 2 == 1 { Family::Serif } else { Family::Sans })
        }
        10..SYSTEM_SLOTS => SystemFont::Fallback((index - 10) as u8),
        _ => return None,
    })
}

pub fn system(f: SystemFont) -> Slot {
    FIRST_SYSTEM + system_index(f) as Slot
}

/// The installed font a document names.
pub fn named(name: &str, bold: bool, italic: bool) -> Option<Slot> {
    static KNOWN: Mutex<Option<HashMap<(String, bool, bool), Option<Slot>>>> = Mutex::new(None);
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let known = known.get_or_insert_default();
    let key = (name.to_string(), bold, italic);
    if let Some(slot) = known.get(&key) {
        return *slot;
    }
    let free = NAMED.iter().position(|n| n.get().is_none())?;
    if known.len() >= MAX_NAMES {
        return None;
    }
    let slot = system::named(name, bold, italic).and_then(|p| NAMED[free].set(p).ok()).map(|()| FIRST_NAMED + free as Slot);
    known.insert(key, slot);
    slot
}

/// The face behind a slot, loaded on first use and kept for the life of the process.
pub fn face(slot: Slot) -> Option<&'static Program> {
    static BUILT_IN: [OnceLock<Option<Program>>; 24] = [const { OnceLock::new() }; 24];
    static SYSTEM: [OnceLock<Option<Program>>; SYSTEM_SLOTS] = [const { OnceLock::new() }; SYSTEM_SLOTS];
    if let Some(i) = slot.checked_sub(FIRST_NAMED) {
        return NAMED.get(usize::from(i))?.get();
    }
    if let Some(i) = slot.checked_sub(FIRST_SYSTEM).map(usize::from).filter(|_| slot < FIRST_WIDE) {
        return SYSTEM.get(i)?.get_or_init(|| system::load(system_at(i)?)).as_ref();
    }
    let i = usize::from(built_in_index(slot)?);
    let (set, at): (&[&'static [u8]; 12], usize) = if slot >= FIRST_WIDE { (&LIBERATION, 12 + i) } else { (&GYRE, i) };
    let data = set[i];
    BUILT_IN[at].get_or_init(|| Program::from_sfnt(Bytes::Static(data), 0)).as_ref()
}

/// Outline of a handle that does not belong to the font's own program.
pub fn outline(slot: Slot, glyph: u32) -> Option<Path> {
    if slot == SYNTH {
        return match glyph.checked_sub(MATH) {
            Some(code) => mathsynth::outline(u8::try_from(code).ok()?),
            None => synth::outline(u8::try_from(glyph).ok()?),
        };
    }
    face(slot)?.outline(glyph)
}

/// Advance in ems of a shared face; hand-drawn glyphs have the width of the font they stand in for.
pub fn advance(slot: Slot, glyph: u32) -> Option<f64> {
    if slot == SYNTH {
        if let Some(code) = glyph.checked_sub(MATH) {
            return mathsynth::advance(u8::try_from(code).ok()?);
        }
        let w = *synth::DINGBATS_WIDTHS.get(glyph as usize)?;
        return Some(f64::from(w) / 1000.0);
    }
    face(slot)?.advance(glyph)
}

pub fn sans_outline(u: u32) -> Option<Path> {
    let slot = built_in(Family::Sans, false, false);
    [Some(slot), wide(slot)].into_iter().flatten().find_map(|s| {
        let f = face(s)?;
        f.outline(f.glyph_by_unicode(u)?)
    })
}

/// Looks a character (or an equivalent one) up in one face.
pub fn find_in(slot: Slot, u: u32) -> Option<u32> {
    let f = face(slot)?;
    std::iter::once(&u)
        .chain(names::alternates(u))
        .find_map(|u| f.glyph_by_unicode(*u))
        .map(|g| handle(slot, g))
}

fn is_cjk(u: u32) -> bool {
    matches!(u, 0x1100..=0x11ff | 0x2e80..=0x9fff | 0xa960..=0xa97f | 0xac00..=0xd7ff | 0xf900..=0xfaff
        | 0xfe30..=0xfe4f | 0xff00..=0xffef | 0x20000..=0x3ffff)
}

/// Finds a character for a substituted font: the chosen face and its Liberation counterpart, the
/// other built-in families in the same style, then system fonts and at last the hand-drawn symbols.
pub fn find(slot: Slot, ordering: Option<Ordering>, u: u32) -> Option<u32> {
    if u < 0x20 || (0x7f..0xa0).contains(&u) {
        return None;
    }
    if let Some(h) = find_in(slot, u) {
        return Some(h);
    }
    let index = built_in_index(slot).unwrap_or(0);
    let style = index % 4;
    let serif = (4..8).contains(&index);
    if !is_cjk(u) {
        let other = |first: Slot| [0, 4, 8].iter().find_map(|f| find_in(first + f + style, u));
        // A Liberation face keeps to its own set before it borrows from the other.
        let (near, far) = if slot >= FIRST_WIDE { (FIRST_WIDE, FIRST_BUILT_IN) } else { (FIRST_BUILT_IN, FIRST_WIDE) };
        let twin = wide(slot).filter(|w| *w != slot);
        if let Some(h) = twin.and_then(|w| find_in(w, u)).or_else(|| other(near)).or_else(|| other(far)) {
            return Some(h);
        }
    }
    if is_cjk(u) || ordering.is_some() {
        let family = if serif { Family::Serif } else { Family::Sans };
        let guess = match u {
            0x3040..=0x30ff | 0x31f0..=0x31ff | 0xff61..=0xff9f => Ordering::Japan1,
            0x1100..=0x11ff | 0x3130..=0x318f | 0xa960..=0xa97f | 0xac00..=0xd7ff => Ordering::Korea1,
            _ => Ordering::Gb1,
        };
        let o = ordering.unwrap_or(guess);
        if let Some(h) = find_in(system(SystemFont::Cjk(o, family)), u) {
            return Some(h);
        }
    }
    let drawn = || mathsynth::code_of(u).map(|c| handle(SYNTH, MATH + u32::from(c)));
    // Control-like and private characters have no agreed look: a chance hit would be noise.
    if matches!(u, 0x2000..=0x200f | 0x2028..=0x202f | 0xe000..=0xf8ff | 0xfe00..=0xfe0f | 0xfeff) {
        return drawn();
    }
    (0..FALLBACKS).find_map(|i| find_in(system(SystemFont::Fallback(i)), u)).or_else(drawn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_faces_work() {
        for slot in (FIRST_BUILT_IN..FIRST_BUILT_IN + 12).chain(FIRST_WIDE..FIRST_WIDE + 12) {
            let f = face(slot).unwrap_or_else(|| panic!("face {slot}"));
            let g = f.glyph_by_unicode(0x41).unwrap_or_else(|| panic!("A in {slot}"));
            let b = f.outline(g).unwrap().bounds();
            assert!(b.height() > 0.5 && b.height() < 0.8, "{slot} {b:?}");
            assert!(f.advance(g).unwrap() > 0.5);
        }
        assert!(face(0).is_none() && face(13).is_none() && face(SYNTH).is_none() && face(255).is_none());
        assert!(face(FIRST_NAMED + NAMED_SLOTS as Slot - 1).is_none());
        let sans = face(built_in(Family::Sans, true, false)).unwrap();
        let m = sans.advance(sans.glyph_by_unicode(0x4d).unwrap()).unwrap();
        assert!((m - 0.833).abs() < 0.0005);
    }

    /// In every built-in face a name leads to the first glyph that has it, and a character
    /// without a place in the face's own table to the first glyph whose name stands for it.
    #[test]
    fn built_in_glyphs_by_name_and_by_character() {
        for slot in (FIRST_BUILT_IN..FIRST_BUILT_IN + 12).chain(FIRST_WIDE..FIRST_WIDE + 12) {
            let f = face(slot).unwrap();
            let names: Vec<Option<String>> = (0..f.num_glyphs()).map(|g| f.glyph_name(g)).collect();
            let mut first: HashMap<&str, u32> = HashMap::new();
            let mut of_character: HashMap<u32, u32> = HashMap::new();
            for (g, name) in (0u32..).zip(&names) {
                let Some(name) = name else { continue };
                first.entry(name).or_insert(g);
                if let Some(u) = names::to_unicode(name) {
                    of_character.entry(u).or_insert(g);
                }
            }
            assert!(first.len() > 200, "{slot}");
            for (name, g) in &first {
                assert_eq!(f.glyph_by_name(name), Some(*g), "{slot} {name}");
                assert_eq!(f.glyph_by_name(&format!("{name}?")), None, "{slot} {name}");
            }
            if f.is_truetype() {
                continue;
            }
            let in_table = |u: u32| f.sfnt.as_ref().and_then(|s| s.with(|t| t.glyph_for_unicode(u)).flatten()).map(u32::from);
            for u in (0..0x3100).chain(0xf000..0x10000).chain(0x1d400..0x1d800) {
                assert_eq!(f.glyph_by_unicode(u), in_table(u).or_else(|| of_character.get(&u).copied()), "{slot} {u:x}");
            }
        }
    }

    #[test]
    fn slots_round_trip() {
        for i in 0..SYSTEM_SLOTS {
            assert_eq!(system_index(system_at(i).unwrap()), i);
        }
        assert!(system_at(SYSTEM_SLOTS).is_none());
        const { assert!(FIRST_SYSTEM as usize + SYSTEM_SLOTS <= SYNTH as usize) };
        assert_eq!(split(handle(5, 77)), (5, 77));
    }

    #[test]
    fn finds_equivalents() {
        let slot = built_in(Family::Serif, false, true);
        assert_eq!(split(find(slot, None, 0x3b1).unwrap()).0, slot);
        assert_eq!(split(find(slot, None, 0x5d0).unwrap()).0, wide(slot).unwrap());
        assert_eq!(split(find(slot, None, 0x61).unwrap()).0, slot);
        assert!(find(slot, None, 0x2126).is_some());
        assert!(find(slot, None, 0xf8e8).is_some());
        assert_eq!(find(slot, None, 0x07), None);
        assert_eq!(find(slot, None, 0xe123), None);
    }
}
