//! Glyph names: Unicode values, Mac Roman codes and the improvised names found in real files.

use crate::data::{DINGBATS, GLYPH_LIST, MAC_ROMAN};

/// Marks a place where no name is.
const NONE: u16 = u16::MAX;

/// A number made of the letters of a name, the same for the same name.
const fn sum(name: &[u8]) -> usize {
    let mut h = 0x811c_9dc5u32;
    let mut i = 0;
    while i < name.len() {
        h = (h ^ name[i] as u32).wrapping_mul(0x0100_0193);
        i += 1;
    }
    // Only the low bits are used, and the last letters alone would decide them.
    (h ^ (h >> 15)) as usize
}

/// Where each name of a list is, by the sum of its letters: the place the sum gives, or the first
/// free one after it. Worked out when the program is built.
const fn places<const N: usize, const M: usize>(list: &[(&str, u32); N]) -> [u16; M] {
    assert!(M.is_power_of_two() && 2 * N <= M && N < NONE as usize);
    let mut at = [NONE; M];
    let mut i = 0;
    while i < N {
        let mut k = sum(list[i].0.as_bytes()) & (M - 1);
        while at[k] != NONE {
            k = (k + 1) & (M - 1);
        }
        at[k] = i as u16;
        i += 1;
    }
    at
}

static GLYPH_PLACES: [u16; 16384] = places(&GLYPH_LIST);
static DINGBAT_PLACES: [u16; 512] = places(&DINGBATS);

/// The value a list gives a name. The name is looked for where its sum says and in the places
/// after it up to the first empty one: one or two looks, where halving a list of four thousand
/// names compared a dozen of them letter by letter. A font is asked for hundreds of names as it
/// is read, and for all it has the first time a letter is missing.
fn lookup<const N: usize, const M: usize>(list: &'static [(&'static str, u32); N], places: &[u16; M], name: &str) -> Option<u32> {
    let mut k = sum(name.as_bytes()) & (M - 1);
    loop {
        let (known, u) = list.get(usize::from(*places.get(k)?))?;
        if *known == name {
            return Some(*u);
        }
        k = (k + 1) & (M - 1);
    }
}

fn hex(s: &str) -> Option<u32> {
    let ok = s.bytes().all(|b| b.is_ascii_hexdigit());
    let v = if ok { u32::from_str_radix(s, 16).ok()? } else { return None };
    (v <= 0x10_ffff && !(0xd800..0xe000).contains(&v)).then_some(v)
}

/// Unicode value of one component of a glyph name (Adobe Glyph List specification, section 2).
fn component(name: &str) -> Option<u32> {
    if let Some(u) = lookup(&GLYPH_LIST, &GLYPH_PLACES, name) {
        return Some(u);
    }
    // `uniXXXX...`: the first of possibly several UTF-16 units.
    if let Some(u) = name.strip_prefix("uni").and_then(|h| h.get(..4)).and_then(hex) {
        return Some(u);
    }
    if let Some(h) = name.strip_prefix('u')
        && (4..=6).contains(&h.len())
        && let Some(u) = hex(h)
    {
        return Some(u);
    }
    lookup(&DINGBATS, &DINGBAT_PLACES, name)
}

/// The character a glyph name stands for; ligatures yield their presentation form when there is one.
pub fn to_unicode(name: &str) -> Option<u32> {
    if name.is_empty() || name == ".notdef" {
        return None;
    }
    if let Some(u) = component(name) {
        return Some(u);
    }
    let stem = name.split('.').next().filter(|s| !s.is_empty())?;
    match stem {
        "f_f" => return Some(0xfb00),
        "f_i" => return Some(0xfb01),
        "f_l" => return Some(0xfb02),
        "f_f_i" => return Some(0xfb03),
        "f_f_l" => return Some(0xfb04),
        _ => {}
    }
    if stem.contains('_') {
        return None;
    }
    if let Some(u) = component(stem) {
        return Some(u);
    }
    // The Symbol font's names that the glyph list does not carry.
    match stem {
        "copyrightserif" | "copyrightsans" => Some(0xa9),
        "registerserif" | "registersans" => Some(0xae),
        "trademarkserif" | "trademarksans" => Some(0x2122),
        _ => None,
    }
}

/// Plain character behind a small capital, old-style figure or similar variant, for fonts that lack it.
pub fn plain_variant(name: &str) -> Option<u32> {
    let base = ["oldstyle", "small", "superior", "inferior", "sc", "fitted"].iter().find_map(|s| name.strip_suffix(s))?;
    // `Asmall` is a small capital A and `Aacutesmall` one with an accent: both read as capitals.
    component(base)
}

/// Other code points under which fonts file the same shape.
pub fn alternates(u: u32) -> &'static [u32] {
    match u {
        0x20 => &[0xa0],
        0xa0 => &[0x20],
        0x2d => &[0xad, 0x2010, 0x2212],
        0xad | 0x2010 | 0x2011 => &[0x2d],
        0x2212 => &[0x2d],
        0xaf => &[0x2c9],
        0x2c9 => &[0xaf],
        0xb5 => &[0x3bc],
        0x3bc => &[0xb5],
        0xb7 => &[0x2219, 0x22c5],
        0x2219 | 0x22c5 => &[0xb7],
        0x2126 => &[0x3a9],
        0x3a9 => &[0x2126],
        0x2206 => &[0x394],
        0x394 => &[0x2206],
        0x2044 => &[0x2215],
        0x2215 => &[0x2044],
        0x162 => &[0x21a],
        0x163 => &[0x21b],
        0x21a => &[0x162],
        0x21b => &[0x163],
        0x15e => &[0x218],
        0x15f => &[0x219],
        0x218 => &[0x15e],
        0x219 => &[0x15f],
        0x110 => &[0xd0],
        0xd0 => &[0x110],
        0x2022 => &[0x25cf, 0xb7],
        0x25cf => &[0x2022],
        0x275b => &[0x2018],
        0x275c => &[0x2019],
        0x275d => &[0x201c],
        0x275e => &[0x201d],
        0x2329 => &[0x27e8, 0x3008],
        0x232a => &[0x27e9, 0x3009],
        0x20ac => &[0x20a0],
        0x2d0 => &[0x3a],
        0x3d1 => &[0x3b8],
        0x3d5 => &[0x3c6],
        0x3c6 => &[0x3d5],
        0x3d6 => &[0x3c0],
        0x3d2 => &[0x3a5],
        // Pieces of the Symbol font that the glyph list keeps in the private use area.
        0xf8e8 => &[0xae],
        0xf8e9 => &[0xa9],
        0xf8ea => &[0x2122],
        0xf6da => &[0xae],
        0xf6d9 => &[0xa9],
        0xf6db => &[0x2122],
        0xf8e5 => &[0x203e, 0xaf],
        0xf8e6 => &[0x23d0, 0x2502, 0x7c],
        0xf8e7 => &[0x23af, 0x2500],
        0xf8eb => &[0x239b],
        0xf8ec => &[0x239c],
        0xf8ed => &[0x239d],
        0xf8ee => &[0x23a1],
        0xf8ef => &[0x23a2],
        0xf8f0 => &[0x23a3],
        0xf8f1 => &[0x23a7],
        0xf8f2 => &[0x23a8],
        0xf8f3 => &[0x23a9],
        0xf8f4 => &[0x23aa],
        0xf8f5 => &[0x23ae],
        0xf8f6 => &[0x239e],
        0xf8f7 => &[0x239f],
        0xf8f8 => &[0x23a0],
        0xf8f9 => &[0x23a4],
        0xf8fa => &[0x23a5],
        0xf8fb => &[0x23a6],
        0xf8fc => &[0x23ab],
        0xf8fd => &[0x23ac],
        0xf8fe => &[0x23ad],
        _ => &[],
    }
}

/// Code of a glyph name in the standard Mac encoding: MacRomanEncoding plus the additions of
/// ISO 32000-1, table 115.
pub fn mac_code(name: &str) -> Option<u8> {
    let extra = match name {
        "notequal" => 173,
        "infinity" => 176,
        "lessequal" => 178,
        "greaterequal" => 179,
        "partialdiff" => 182,
        "summation" => 183,
        "product" => 184,
        "pi" => 185,
        "integral" => 186,
        "Omega" => 189,
        "radical" => 195,
        "approxequal" => 197,
        "Delta" => 198,
        "lozenge" => 215,
        "Euro" => 219,
        "apple" => 240,
        _ => 0u8,
    };
    if extra != 0 {
        return Some(extra);
    }
    if name.is_empty() {
        return None;
    }
    MAC_ROMAN.iter().position(|n| *n == name).and_then(|i| u8::try_from(i).ok())
}

/// Glyph index spelled out in names such as `g12`, `glyph12`, `cid12`, `gid12` or `index12`.
pub fn index_in_name(name: &str) -> Option<u32> {
    let digits = ["glyph", "index", "gid", "cid", "g", "G"].iter().find_map(|p| {
        let rest = name.strip_prefix(p)?;
        (!rest.is_empty() && rest.len() <= 7 && rest.bytes().all(|b| b.is_ascii_digit())).then_some(rest)
    })?;
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name is found by its sum exactly when it is in the list, with the value the list gives
    /// it: what halving the list in order found before.
    #[test]
    fn a_name_found_by_its_sum_or_by_halving() {
        fn halved(list: &[(&str, u32)], name: &str) -> Option<u32> {
            let i = list.binary_search_by(|e| e.0.cmp(name)).ok()?;
            Some(list[i].1)
        }
        fn check<const N: usize, const M: usize>(list: &'static [(&'static str, u32); N], places: &[u16; M]) {
            // In order and each once: halving finds the only one there is.
            assert!(list.windows(2).all(|w| w[0].0 < w[1].0));
            assert_eq!(places.iter().filter(|p| **p != NONE).count(), N);
            for (name, u) in list {
                assert_eq!(lookup(list, places, name), Some(*u), "{name}");
                let mut near = vec![format!("{name}x"), format!("x{name}"), name.to_uppercase(), name.to_lowercase(), name.chars().rev().collect()];
                near.push(name[..name.len() - 1].to_string());
                near.push(name[1..].to_string());
                near.push(format!("{name}.alt"));
                for other in near {
                    assert_eq!(lookup(list, places, &other), halved(list, &other), "{other}");
                }
            }
            let mut x = 0x2545_f491u32;
            for _ in 0..200_000 {
                let mut name = String::new();
                for _ in 0..1 + x % 6 {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    name.push(char::from(b"abcdefghijklmnopqrstuvwxyzAEIOU0123456789._"[(x % 43) as usize]));
                }
                assert_eq!(lookup(list, places, &name), halved(list, &name), "{name}");
            }
            assert_eq!(lookup(list, places, ""), None);
        }
        check(&GLYPH_LIST, &GLYPH_PLACES);
        check(&DINGBATS, &DINGBAT_PLACES);
    }

    #[test]
    fn unicode_of_names() {
        assert_eq!(to_unicode("A"), Some(0x41));
        assert_eq!(to_unicode("Aacute"), Some(0xc1));
        assert_eq!(to_unicode("zukatakana"), Some(0x30ba));
        assert_eq!(to_unicode("uni0414"), Some(0x414));
        assert_eq!(to_unicode("uni04140301"), Some(0x414));
        assert_eq!(to_unicode("u1F600"), Some(0x1f600));
        assert_eq!(to_unicode("a.alt"), Some(0x61));
        assert_eq!(to_unicode("Aacute.sc.x"), Some(0xc1));
        assert_eq!(to_unicode("uni0414.swsh"), Some(0x414));
        assert_eq!(to_unicode("f_f_i"), Some(0xfb03));
        assert_eq!(to_unicode("a20"), Some(0x2714));
        assert_eq!(to_unicode("registersans"), Some(0xf8e8));
        for bad in ["", ".notdef", ".null", "g12", "uniD800", "uniXYZW", "u110000", "a_b", "nosuchname", "uni", "u12é4"] {
            assert_eq!(to_unicode(bad), None, "{bad}");
        }
    }

    #[test]
    fn variants_and_indices() {
        assert_eq!(plain_variant("oneoldstyle"), Some(0x31));
        assert_eq!(plain_variant("Asmall"), Some(0x41));
        assert_eq!(plain_variant("nothing"), None);
        assert_eq!(index_in_name("g12"), Some(12));
        assert_eq!(index_in_name("glyph00345"), Some(345));
        assert_eq!(index_in_name("cid7"), Some(7));
        assert_eq!(index_in_name("g"), None);
        assert_eq!(index_in_name("germandbls"), None);
        assert_eq!(index_in_name("g99999999999"), None);
    }

    #[test]
    fn mac_codes() {
        assert_eq!(mac_code("A"), Some(0x41));
        assert_eq!(mac_code("Adieresis"), Some(0x80));
        assert_eq!(mac_code("space"), Some(0x20));
        assert_eq!(mac_code("Omega"), Some(189));
        assert_eq!(mac_code(""), None);
        assert_eq!(mac_code("afii10017"), None);
    }
}
