//! `post` table glyph name lookups (formats 1.0, 2.0, and 2.5) with lazy reverse indexing.

use std::sync::OnceLock;

use crate::named::Named;
use crate::reader::{read_i8, read_u16, read_u32};

const POST_V1: u32 = 0x0001_0000;
const POST_V2: u32 = 0x0002_0000;
const POST_V25: u32 = 0x0002_5000;

/// Maximum number of custom Pascal strings addressable by `post` format 2.0
/// (indices 258..=32767).
const MAX_CUSTOM_NAMES: usize = 32_768 - 258;

/// The names of the glyphs that have one, in the order of the glyphs, and where each is by name.
#[derive(Debug)]
struct NameToGid<'a> {
    names: Box<[(&'a [u8], u16)]>,
    named: Named,
}

impl<'a> NameToGid<'a> {
    fn new(names: Vec<(&'a [u8], u16)>) -> NameToGid<'a> {
        let names = names.into_boxed_slice();
        let named = Named::new(u32::try_from(names.len()).unwrap_or(0), |i| names.get(i as usize).map(|e| e.0));
        NameToGid { names, named }
    }

    /// The first glyph of a name.
    fn find(&self, target: &[u8]) -> Option<u16> {
        let at = self.named.find(target, |i| self.names.get(i as usize).map(|e| e.0))?;
        self.names.get(at as usize).map(|e| e.1)
    }
}

#[derive(Debug)]
pub(crate) struct PostIndex<'a> {
    /// Lazily parsed Pascal string pool for format 2.0 (`name_idx - 258`).
    custom_names: OnceLock<Box<[&'a [u8]]>>,
    /// Lazily constructed table of the glyphs by name for `glyph_by_name`.
    name_to_gid: OnceLock<NameToGid<'a>>,
}

impl<'a> PostIndex<'a> {
    pub(crate) fn new() -> Self {
        Self {
            custom_names: OnceLock::new(),
            name_to_gid: OnceLock::new(),
        }
    }

    pub(crate) fn glyph_name(&self, post: &'a [u8], glyph: u16) -> Option<String> {
        let bytes = self.glyph_name_bytes(post, glyph)?;
        std::str::from_utf8(bytes).ok().map(str::to_owned)
    }

    pub(crate) fn glyph_by_name(&self, post: &'a [u8], name: &str) -> Option<u16> {
        let version = read_u32(post, 0)?;
        let target = name.as_bytes();
        match version {
            POST_V1 => {
                for (i, &mac_name) in MAC_GLYPH_NAMES.iter().enumerate() {
                    if mac_name.as_bytes() == target {
                        return Some(i as u16);
                    }
                }
                None
            }
            POST_V2 | POST_V25 => {
                self.name_to_gid.get_or_init(|| self.build_name_map(post)).find(target)
            }
            _ => None,
        }
    }

    fn glyph_name_bytes(&self, post: &'a [u8], glyph: u16) -> Option<&'a [u8]> {
        let version = read_u32(post, 0)?;
        match version {
            POST_V1 => MAC_GLYPH_NAMES
                .get(usize::from(glyph))
                .map(|s| s.as_bytes()),
            POST_V2 => {
                if post.len() < 34 {
                    return None;
                }
                let declared_n = usize::from(read_u16(post, 32)?);
                let avail_n = declared_n.min((post.len() - 34) / 2);
                let g = usize::from(glyph);
                if g >= avail_n {
                    return None;
                }
                let name_idx = usize::from(read_u16(post, 34 + g * 2)?);
                if name_idx < MAC_GLYPH_NAMES.len() {
                    Some(MAC_GLYPH_NAMES[name_idx].as_bytes())
                } else if name_idx < 32_768 {
                    let pool = self
                        .custom_names
                        .get_or_init(|| parse_custom_names(post, declared_n));
                    pool.get(name_idx - MAC_GLYPH_NAMES.len()).copied()
                } else {
                    None
                }
            }
            POST_V25 => {
                if post.len() < 34 {
                    return None;
                }
                let declared_n = usize::from(read_u16(post, 32)?);
                let avail_n = declared_n.min(post.len() - 34);
                let g = usize::from(glyph);
                if g >= avail_n {
                    return None;
                }
                let delta = i32::from(read_i8(post, 34 + g)?);
                let mac_idx = i32::from(glyph) + delta;
                if (0..MAC_GLYPH_NAMES.len() as i32).contains(&mac_idx) {
                    Some(MAC_GLYPH_NAMES[mac_idx as usize].as_bytes())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn build_name_map(&self, post: &'a [u8]) -> NameToGid<'a> {
        let Some(version) = read_u32(post, 0) else {
            return NameToGid::new(Vec::new());
        };
        if post.len() < 34 {
            return NameToGid::new(Vec::new());
        }
        let Some(declared_n) = read_u16(post, 32).map(usize::from) else {
            return NameToGid::new(Vec::new());
        };

        let entries: Vec<(&'a [u8], u16)> = match version {
            POST_V2 => {
                let avail_n = declared_n.min((post.len() - 34) / 2);
                let pool = self
                    .custom_names
                    .get_or_init(|| parse_custom_names(post, declared_n));
                let mut v = Vec::with_capacity(avail_n);
                for g in 0..avail_n {
                    let Some(name_idx) = read_u16(post, 34 + g * 2).map(usize::from) else {
                        break;
                    };
                    let bytes = if name_idx < MAC_GLYPH_NAMES.len() {
                        Some(MAC_GLYPH_NAMES[name_idx].as_bytes())
                    } else if name_idx < 32_768 {
                        pool.get(name_idx - MAC_GLYPH_NAMES.len()).copied()
                    } else {
                        None
                    };
                    if let Some(b) = bytes {
                        v.push((b, g as u16));
                    }
                }
                v
            }
            POST_V25 => {
                let avail_n = declared_n.min(post.len() - 34);
                let mut v = Vec::with_capacity(avail_n);
                for g in 0..avail_n {
                    let Some(delta) = read_i8(post, 34 + g) else {
                        break;
                    };
                    let mac_idx = g as i32 + i32::from(delta);
                    if (0..MAC_GLYPH_NAMES.len() as i32).contains(&mac_idx) {
                        v.push((MAC_GLYPH_NAMES[mac_idx as usize].as_bytes(), g as u16));
                    }
                }
                v
            }
            _ => Vec::new(),
        };

        // They are in the order of the glyphs, so the first of a name is its lowest glyph ID.
        NameToGid::new(entries)
    }
}

fn parse_custom_names(post: &[u8], declared_num_glyphs: usize) -> Box<[&[u8]]> {
    let Some(pool_start) = declared_num_glyphs
        .checked_mul(2)
        .and_then(|n| 34usize.checked_add(n))
    else {
        return Box::new([]);
    };
    if pool_start >= post.len() {
        return Box::new([]);
    }

    let mut names = Vec::new();
    let mut pos = pool_start;
    while pos < post.len() && names.len() < MAX_CUSTOM_NAMES {
        let len = usize::from(post[pos]);
        pos += 1;
        let Some(end) = pos.checked_add(len) else {
            break;
        };
        if end > post.len() {
            break;
        }
        names.push(&post[pos..end]);
        pos = end;
    }
    names.into_boxed_slice()
}

/// The 258 standard Macintosh glyph names defined by the TrueType / OpenType `post` specification.
const MAC_GLYPH_NAMES: [&str; 258] = [
    ".notdef",
    ".null",
    "nonmarkingreturn",
    "space",
    "exclam",
    "quotedbl",
    "numbersign",
    "dollar",
    "percent",
    "ampersand",
    "quotesingle",
    "parenleft",
    "parenright",
    "asterisk",
    "plus",
    "comma",
    "hyphen",
    "period",
    "slash",
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "colon",
    "semicolon",
    "less",
    "equal",
    "greater",
    "question",
    "at",
    "A",
    "B",
    "C",
    "D",
    "E",
    "F",
    "G",
    "H",
    "I",
    "J",
    "K",
    "L",
    "M",
    "N",
    "O",
    "P",
    "Q",
    "R",
    "S",
    "T",
    "U",
    "V",
    "W",
    "X",
    "Y",
    "Z",
    "bracketleft",
    "backslash",
    "bracketright",
    "asciicircum",
    "underscore",
    "grave",
    "a",
    "b",
    "c",
    "d",
    "e",
    "f",
    "g",
    "h",
    "i",
    "j",
    "k",
    "l",
    "m",
    "n",
    "o",
    "p",
    "q",
    "r",
    "s",
    "t",
    "u",
    "v",
    "w",
    "x",
    "y",
    "z",
    "braceleft",
    "bar",
    "braceright",
    "asciitilde",
    "Adieresis",
    "Aring",
    "Ccedilla",
    "Eacute",
    "Ntilde",
    "Odieresis",
    "Udieresis",
    "aacute",
    "agrave",
    "acircumflex",
    "adieresis",
    "atilde",
    "aring",
    "ccedilla",
    "eacute",
    "egrave",
    "ecircumflex",
    "edieresis",
    "iacute",
    "igrave",
    "icircumflex",
    "idieresis",
    "ntilde",
    "oacute",
    "ograve",
    "ocircumflex",
    "odieresis",
    "otilde",
    "uacute",
    "ugrave",
    "ucircumflex",
    "udieresis",
    "dagger",
    "degree",
    "cent",
    "sterling",
    "section",
    "bullet",
    "paragraph",
    "germandbls",
    "registered",
    "copyright",
    "trademark",
    "acute",
    "dieresis",
    "notequal",
    "AE",
    "Oslash",
    "infinity",
    "plusminus",
    "lessequal",
    "greaterequal",
    "yen",
    "mu",
    "partialdiff",
    "summation",
    "product",
    "pi",
    "integral",
    "ordfeminine",
    "ordmasculine",
    "Omega",
    "ae",
    "oslash",
    "questiondown",
    "exclamdown",
    "logicalnot",
    "radical",
    "florin",
    "approxequal",
    "Delta",
    "guillemotleft",
    "guillemotright",
    "ellipsis",
    "nonbreakingspace",
    "Agrave",
    "Atilde",
    "Otilde",
    "OE",
    "oe",
    "endash",
    "emdash",
    "quotedblleft",
    "quotedblright",
    "quoteleft",
    "quoteright",
    "divide",
    "lozenge",
    "ydieresis",
    "Ydieresis",
    "fraction",
    "currency",
    "guilsinglleft",
    "guilsinglright",
    "fi",
    "fl",
    "daggerdbl",
    "periodcentered",
    "quotesinglbase",
    "quotedblbase",
    "perthousand",
    "Acircumflex",
    "Ecircumflex",
    "Aacute",
    "Edieresis",
    "Egrave",
    "Iacute",
    "Icircumflex",
    "Idieresis",
    "Igrave",
    "Oacute",
    "Ocircumflex",
    "apple",
    "Ograve",
    "Uacute",
    "Ucircumflex",
    "Ugrave",
    "dotlessi",
    "circumflex",
    "tilde",
    "macron",
    "breve",
    "dotaccent",
    "ring",
    "cedilla",
    "hungarumlaut",
    "ogonek",
    "caron",
    "Lslash",
    "lslash",
    "Scaron",
    "scaron",
    "Zcaron",
    "zcaron",
    "brokenbar",
    "Eth",
    "eth",
    "Yacute",
    "yacute",
    "Thorn",
    "thorn",
    "minus",
    "multiply",
    "onesuperior",
    "twosuperior",
    "threesuperior",
    "onehalf",
    "onequarter",
    "threequarters",
    "franc",
    "Gbreve",
    "gbreve",
    "Idotaccent",
    "Scedilla",
    "scedilla",
    "Cacute",
    "cacute",
    "Ccaron",
    "ccaron",
    "dcroat",
];
