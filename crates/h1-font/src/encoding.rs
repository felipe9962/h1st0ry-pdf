//! Encodings of simple fonts: a glyph name for each of the 256 codes.

use crate::data;
use h1_core::doc::Document;
use h1_core::object::{Dict, Object};
use std::borrow::Cow;

/// Entries of a /Differences array that are looked at (256 codes, each possibly named repeatedly).
const MAX_DIFFERENCES: usize = 1 << 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    /// The encoding inside the font program.
    BuiltIn,
    Standard,
    WinAnsi,
    MacRoman,
    MacExpert,
    Symbol,
    ZapfDingbats,
}

impl Base {
    fn from_name(name: &[u8]) -> Option<Base> {
        Some(match name {
            b"StandardEncoding" => Base::Standard,
            b"WinAnsiEncoding" => Base::WinAnsi,
            b"MacRomanEncoding" => Base::MacRoman,
            b"MacExpertEncoding" => Base::MacExpert,
            _ => return None,
        })
    }

    pub fn table(self) -> Option<&'static [&'static str; 256]> {
        Some(match self {
            Base::BuiltIn => return None,
            Base::Standard => &data::STANDARD,
            Base::WinAnsi => &data::WIN_ANSI,
            Base::MacRoman => &data::MAC_ROMAN,
            Base::MacExpert => &data::MAC_EXPERT,
            Base::Symbol => &data::SYMBOL,
            Base::ZapfDingbats => &data::ZAPF_DINGBATS,
        })
    }
}

/// The /Encoding entry of a simple font as written in the file.
#[derive(Clone, Debug, Default)]
pub struct Encoding {
    /// Named base encoding, `None` when absent or unknown.
    pub base: Option<Base>,
    /// True when the font has a usable /Encoding entry.
    pub present: bool,
    /// `(code, glyph name)` in file order.
    pub differences: Vec<(u8, String)>,
}

/// Codes of the Mac OS character set that MacRomanEncoding leaves undefined (ISO 32000-1, table 115).
const MAC_OS: &[(u8, &str)] = &[
    (0xad, "notequal"), (0xb0, "infinity"), (0xb2, "lessequal"), (0xb3, "greaterequal"), (0xb6, "partialdiff"),
    (0xb7, "summation"), (0xb8, "product"), (0xb9, "pi"), (0xba, "integral"), (0xbd, "Omega"), (0xc3, "radical"),
    (0xc5, "approxequal"), (0xc6, "Delta"), (0xd7, "lozenge"), (0xf0, "apple"),
];

impl Encoding {
    pub fn load(doc: &Document, font: &Dict) -> Encoding {
        let mut e = Encoding::default();
        match doc.resolve_key(font, b"Encoding") {
            Object::Name(n) => {
                e.base = Base::from_name(n.as_bytes());
                e.present = e.base.is_some();
            }
            o => {
                let Some(d) = o.as_dict() else { return e };
                e.present = true;
                e.base = doc.resolve_key(d, b"BaseEncoding").as_name().and_then(Base::from_name);
                let list = doc.resolve_key(d, b"Differences");
                e.differences = differences(doc, list.as_array().unwrap_or(&[]));
            }
        }
        e
    }

    /// Glyph names per code: `base` overlaid with the differences; "" where undefined.
    pub fn names(&self, base: Base) -> Vec<Cow<'static, str>> {
        let mut names: Vec<Cow<'static, str>> = match base.table() {
            Some(t) => t.iter().map(|n| Cow::Borrowed(*n)).collect(),
            None => vec![Cow::Borrowed(""); 256],
        };
        if base == Base::MacRoman {
            for (code, name) in MAC_OS {
                if let Some(slot) = names.get_mut(usize::from(*code)) {
                    *slot = Cow::Borrowed(name);
                }
            }
        }
        for (code, name) in &self.differences {
            if let Some(slot) = names.get_mut(usize::from(*code)) {
                *slot = Cow::Owned(name.clone());
            }
        }
        names
    }

    pub fn is_difference(&self, code: u8) -> bool {
        self.differences.iter().any(|d| d.0 == code)
    }
}

fn differences(doc: &Document, list: &[Object]) -> Vec<(u8, String)> {
    let mut named: Vec<Option<String>> = vec![None; 256];
    let mut code = 0i64;
    for o in list.iter().take(MAX_DIFFERENCES) {
        let o = doc.resolve(o);
        if let Some(n) = o.as_name() {
            if let Some(slot) = usize::try_from(code).ok().and_then(|c| named.get_mut(c)) {
                *slot = Some(String::from_utf8_lossy(n).into_owned());
            }
            code = code.saturating_add(1);
        } else if o.as_num().is_some() {
            // A number too large for a code names nothing.
            code = o.as_int().unwrap_or(-1 << 32);
        }
    }
    (0..=255u8).zip(named).filter_map(|(c, n)| Some((c, n?))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use h1_core::lexer::parse_object;

    fn doc() -> Document {
        crate::testing::doc("")
    }

    fn load(text: &str) -> Encoding {
        let o = parse_object(text.as_bytes()).unwrap();
        Encoding::load(&doc(), o.as_dict().unwrap())
    }

    #[test]
    fn names_and_differences() {
        let e = load("<</Encoding/WinAnsiEncoding>>");
        assert!(e.present && e.base == Some(Base::WinAnsi) && e.differences.is_empty());
        assert_eq!(e.names(Base::WinAnsi)[0x80], "Euro");
        let e = load("<</Encoding<</BaseEncoding/MacRomanEncoding/Differences[65/B/C 300/D -5/E 255/F/G 32 1/H 66/X]>>>>");
        let n = e.names(e.base.unwrap());
        assert_eq!((&*n[65], &*n[66], &*n[67], &*n[255], &*n[1], &*n[0]), ("B", "X", "C", "F", "H", ""));
        assert!(e.is_difference(66) && !e.is_difference(67));
        assert_eq!(n[128], "Adieresis");
    }

    #[test]
    fn damaged_encodings() {
        assert!(!load("<<>>").present);
        assert!(!load("<</Encoding/Nonsense>>").present);
        assert!(!load("<</Encoding 12>>").present);
        let e = load("<</Encoding<</Differences[9223372036854775807/A/B/C(x)null 3.0/D]>>>>");
        assert!(e.present && e.base.is_none());
        assert_eq!(e.differences, vec![(3, "D".to_string())]);
        let e = load("<</Encoding<</Differences 7>>>>");
        assert!(e.present && e.differences.is_empty());
    }
}
