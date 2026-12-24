//! Choice of a stand-in for a font that is not embedded or cannot be read.

use crate::cmap::Ordering;
use crate::faces::{self, Family, Slot, SystemFont};
use crate::{data, names, synth};
use h1_core::doc::Document;
use h1_core::object::Dict;

const FLAG_FIXED: i64 = 1;
const FLAG_SERIF: i64 = 1 << 1;
pub const FLAG_SYMBOLIC: i64 = 1 << 2;
pub const FLAG_NONSYMBOLIC: i64 = 1 << 5;
const FLAG_ITALIC: i64 = 1 << 6;
const FLAG_FORCE_BOLD: i64 = 1 << 18;

/// What the font descriptor says about the looks of the font.
#[derive(Clone, Copy, Debug, Default)]
pub struct Traits {
    /// `None` when there is no descriptor or it has no /Flags.
    pub flags: Option<i64>,
    pub weight: f64,
    pub italic_angle: f64,
}

impl Traits {
    pub fn load(doc: &Document, descriptor: Option<&Dict>) -> Traits {
        let Some(d) = descriptor else { return Traits::default() };
        Traits {
            flags: doc.key_int(d, b"Flags"),
            weight: doc.key_num(d, b"FontWeight").unwrap_or(0.0),
            italic_angle: doc.key_num(d, b"ItalicAngle").unwrap_or(0.0),
        }
    }

    pub(crate) fn has(&self, flag: i64) -> bool {
        self.flags.is_some_and(|f| f & flag != 0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Symbol,
    Dingbats,
    /// Microsoft's Wingdings: its codes mean pictures, never letters.
    Wingdings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Substitute {
    pub kind: Kind,
    pub family: Family,
    pub bold: bool,
    pub italic: bool,
    /// One of the standard Helvetica or Times names, whose metrics are Adobe's. They differ from
    /// Arial's and Times New Roman's for a few characters.
    pub adobe: bool,
    /// Arial, Times New Roman or Courier New: the Liberation faces follow their design and metrics,
    /// where the TeX Gyre ones follow Helvetica, Times and Courier.
    pub microsoft: bool,
    /// The very font, installed on the system (see [`Substitute::installed`]).
    pub named: Option<Slot>,
}

/// Names of standard fonts, which every reader has its own faces for.
const STANDARD: &[&str] = &["helvetica", "times", "courier", "symbol", "symbolmt", "zapfdingbats", "dingbats"];

const ADOBE: &[&str] = &[
    "helvetica", "helvetica-bold", "helvetica-oblique", "helvetica-boldoblique", "times-roman", "times-bold",
    "times-italic", "times-bolditalic",
];

/// Name without subset prefixes (`ABCDEF+`).
pub fn strip_subset(name: &str) -> &str {
    let mut rest = name;
    for _ in 0..4 {
        match rest.split_once('+') {
            Some((p, r)) if p.len() == 6 && p.bytes().all(|b| b.is_ascii_uppercase()) => rest = r,
            _ => break,
        }
    }
    rest
}

const MONO: &[&str] = &[
    "courier", "mono", "consol", "typewriter", "cmtt", "lmtt", "menlo", "monaco", "fixed", "terminal", "inconsolata",
    "lucidasanstyp", "lettergothic", "ocra", "ocrb", "gothicmbbb", "msgothic", "msmincho", "sourcecode", "firacode",
];
const SANS: &[&str] = &[
    "arial", "helvet", "sans", "verdana", "tahoma", "calibri", "segoe", "univers", "frutiger", "futura", "myriad",
    "trebuchet", "roboto", "lucida", "gothic", "gill", "optima", "franklin", "swiss", "corbel", "candara",
    "impact", "eurostile", "avenir", "akzidenz", "interstate", "dinpro", "lato", "ubuntu", "cantarell",
    "nimbussan", "microsoftyahei", "simhei", "malgun", "meiryo", "geneva", "cmss", "lmss",
];
const SERIF: &[&str] = &[
    "times", "serif", "roman", "georgia", "garamond", "palatino", "palladio", "bookman", "bookantiqua", "cambria",
    "century", "schoolbook", "minion", "caslon", "baskerville", "bodoni", "didot", "constantia", "charter", "utopia",
    "nimbusrom", "termes", "pagella", "bonum", "schola", "libertine", "goudy", "perpetua", "rockwell", "sabon", "bembo",
    "mincho", "ming", "song", "batang", "myungjo", "cmr", "cmbx", "cmti", "cmsl", "cmcsc", "lmr", "sfrm", "stix",
];

impl Substitute {
    pub fn choose(name: &str, traits: &Traits) -> Substitute {
        let key: String = strip_subset(name)
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '_')
            .flat_map(char::to_lowercase)
            .take(200)
            .collect();
        let has = |list: &[&str]| list.iter().any(|w| key.contains(w));
        // Families are matched without punctuation; `Monotype Corsiva` is not a monospaced font.
        let flat = key.replace(['-', ',', '.'], "").replace("monotype", "");
        let like = |list: &[&str]| list.iter().any(|w| flat.contains(w));
        let family = if like(MONO) {
            Family::Mono
        } else if like(SANS) {
            Family::Sans
        } else if like(SERIF) {
            Family::Serif
        } else if traits.has(FLAG_FIXED) {
            Family::Mono
        } else if traits.has(FLAG_SERIF) {
            Family::Serif
        } else {
            Family::Sans
        };
        // Style words are only trusted after the family: `,Bold`, `-BoldMT`, `BoldItalic`, `-Bd`.
        let ends = |list: &[&str]| list.iter().any(|w| key.ends_with(w) || key.ends_with(&format!("{w}mt")));
        let bold = has(&["bold", "black", "heavy", "cmbx", "extrabd"])
            || ends(&["demi", "-bd", ",bd", "-bdit", "-bdcn", "-semibd"])
            || traits.has(FLAG_FORCE_BOLD)
            || traits.weight >= 600.0;
        let italic = has(&["italic", "oblique", "slanted", "kursiv", "cmti", "cmsl", "cmmi", "lmri"])
            || ends(&["-it", ",it", "-bdit", "-boldit", "-semiboldit", "-ital", "-obl", "-boldobl", "-boldita"])
            || traits.has(FLAG_ITALIC)
            || traits.italic_angle.abs() > 1.0;
        let stem = key.split([',', '-']).next().unwrap_or("");
        let kind = if matches!(stem, "symbol" | "symbolmt" | "symbolset" | "symbolneu" | "standardsymbolsl" | "standardsymbolsps" | "s050000l") {
            Kind::Symbol
        } else if stem.contains("zapfdingbats") || matches!(stem, "dingbats" | "zadb" | "d050000l") {
            Kind::Dingbats
        } else if matches!(stem, "wingdings" | "wingdingsregular") {
            Kind::Wingdings
        } else {
            Kind::Text
        };
        let family = if kind == Kind::Symbol { Family::Serif } else { family };
        // The Liberation faces were drawn to stand in for exactly these.
        let microsoft = like(&["arial", "timesnewroman", "couriernew"]);
        Substitute { kind, family, bold, italic, adobe: ADOBE.contains(&key.as_str()), microsoft, named: None }
    }

    /// The same, with the font itself if it has a name of its own and the system has it installed:
    /// for a font whose program the document does not bring.
    pub fn installed(self, name: &str) -> Substitute {
        let name = strip_subset(name);
        let stem = name.split([',', '-']).next().unwrap_or("").to_lowercase();
        if name.is_empty() || matches!(self.kind, Kind::Symbol | Kind::Dingbats) || STANDARD.contains(&stem.as_str()) {
            return self;
        }
        Substitute { named: faces::named(name, self.bold, self.italic), ..self }
    }

    pub fn slot(&self) -> Slot {
        let slot = faces::built_in(self.family, self.bold, self.italic);
        if self.microsoft { faces::wide(slot).unwrap_or(slot) } else { slot }
    }

    /// Glyph for a code of a simple font given its glyph name.
    pub fn glyph(&self, code: u8, name: &str) -> Option<u32> {
        match self.kind {
            Kind::Text => self.by_name(name),
            Kind::Symbol => {
                if name.is_empty() || name == ".notdef" {
                    return None;
                }
                let slot = faces::system(SystemFont::Symbol);
                if let Some(f) = faces::face(slot) {
                    let g = f.glyph_by_name(name).or_else(|| {
                        // The Microsoft and Apple versions file their glyphs under the character code.
                        let own = data::SYMBOL.iter().position(|n| *n == name).and_then(|c| u8::try_from(c).ok())?;
                        f.sfnt.as_ref()?.with(|s| s.glyph_for_symbol(own))?.map(u32::from)
                    });
                    if let Some(g) = g {
                        return Some(faces::handle(slot, g));
                    }
                }
                // The two forms of phi changed places in Unicode after the glyph list was made.
                match name {
                    "phi" => faces::find(self.slot(), None, 0x3d5),
                    "phi1" => faces::find(self.slot(), None, 0x3c6),
                    _ => self.by_name(name),
                }
            }
            Kind::Dingbats => {
                if name.is_empty() || name == ".notdef" || name == "space" {
                    return None;
                }
                let own = data::ZAPF_DINGBATS.iter().position(|n| *n == name).and_then(|c| u8::try_from(c).ok());
                self.dingbat(own, name)
            }
            Kind::Wingdings => {
                let own = self.named.and_then(|slot| {
                    let g = faces::face(slot)?.sfnt.as_ref()?.with(|s| s.glyph_for_symbol(code))??;
                    Some(faces::handle(slot, g.into()))
                });
                own.or_else(|| self.dingbat(wingdings_as_dingbats(code), ""))
            }
        }
    }

    fn dingbat(&self, code: Option<u8>, name: &str) -> Option<u32> {
        let known = code.and_then(|c| data::ZAPF_DINGBATS.get(usize::from(c)).copied()).unwrap_or(name);
        let u = names::to_unicode(known);
        let slot = faces::system(SystemFont::Dingbats);
        if let Some(f) = faces::face(slot)
            && let Some(g) = f.glyph_by_name(known).or_else(|| f.glyph_by_unicode(u?))
        {
            return Some(faces::handle(slot, g));
        }
        if let Some(c) = code.filter(|c| synth::has(*c)) {
            return Some(faces::handle(faces::SYNTH, u32::from(c)));
        }
        faces::find(self.slot(), None, u?)
    }

    fn by_name(&self, name: &str) -> Option<u32> {
        if name.is_empty() || name == ".notdef" {
            return None;
        }
        let u = names::to_unicode(name);
        let own = self.named.and_then(|slot| {
            let by_name = || faces::face(slot)?.glyph_by_name(name).map(|g| faces::handle(slot, g));
            u.and_then(|u| faces::find_in(slot, u)).or_else(by_name)
        });
        let slot = self.slot();
        own.or_else(|| u.and_then(|u| faces::find(slot, None, u)))
            .or_else(|| faces::face(slot)?.glyph_by_name(name).map(|g| faces::handle(slot, g)))
            .or_else(|| names::plain_variant(name).and_then(|u| self.by_unicode(None, u)))
    }

    pub fn by_unicode(&self, ordering: Option<Ordering>, u: u32) -> Option<u32> {
        self.named.and_then(|slot| faces::find_in(slot, u)).or_else(|| faces::find(self.slot(), ordering, u))
    }

    /// Glyph of a CID that is only known to be a glyph index of the original.
    pub fn by_index(&self, cid: u32) -> Option<u32> {
        // The Liberation faces share their glyph order with the Microsoft fonts for the Latin part.
        let slot = self.named.or_else(|| faces::wide(self.slot()))?;
        // The stand-in's own "undefined" box would tell the reader nothing.
        faces::face(slot).filter(|f| cid > 0 && cid < f.num_glyphs()).map(|_| faces::handle(slot, cid))
    }

    /// Width in ems of a glyph name in the metrics of the standard 14 fonts, where the stand-in's differ.
    pub fn standard_width(&self, name: &str) -> Option<f64> {
        let (names, widths) = match self.kind {
            Kind::Symbol => (&data::SYMBOL, &synth::SYMBOL_WIDTHS),
            Kind::Dingbats => (&data::ZAPF_DINGBATS, &synth::DINGBATS_WIDTHS),
            _ => return self.adobe_width(name),
        };
        let i = names.iter().position(|n| !n.is_empty() && *n == name)?;
        widths.get(i).map(|w| f64::from(*w) / 1000.0)
    }

    fn adobe_width(&self, name: &str) -> Option<f64> {
        let serif = self.family == Family::Serif;
        let thousandths: u16 = match name {
            _ if !self.adobe => return None,
            "macron" => 333,
            "periodcentered" => if serif { 250 } else { 278 },
            "plusminus" | "divide" => match (serif, self.bold, self.italic) {
                (false, ..) => 584,
                (true, false, false) => 564,
                (true, false, true) => 675,
                (true, true, _) => 570,
            },
            "mu" => match (serif, self.bold, self.italic) {
                (false, false, _) | (true, true, false) => 556,
                (false, true, _) => 611,
                (true, false, _) => 500,
                (true, true, true) => 576,
            },
            _ => return None,
        };
        Some(f64::from(thousandths) / 1000.0)
    }
}

/// ZapfDingbats code that looks like a Wingdings code, for the bullets and marks people really use.
fn wingdings_as_dingbats(code: u8) -> Option<u8> {
    Some(match code {
        0x6c | 0x9f => 0x6c,
        0x6d | 0xa1 => 0x6d,
        0x6e | 0xa7 => 0x6e,
        0x6f | 0xa8 | 0x71 | 0x72 => 0x6f,
        0x74 | 0x75 | 0x77 => 0x75,
        0x76 => 0x76,
        0xab => 0x48,
        0xd8 | 0xe0 | 0xe8 | 0xf0 => 0xd4,
        0xfb => 0x38,
        0xfc => 0x34,
        0x80..=0x8a if code > 0x80 => 0xac + (code - 0x81),
        0x8c..=0x95 => 0xb6 + (code - 0x8c),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Family::{Mono, Sans, Serif};

    fn pick(name: &str, flags: i64) -> (Family, bool, bool) {
        let s = Substitute::choose(name, &Traits { flags: Some(flags), ..Traits::default() });
        assert_eq!(s.kind, Kind::Text, "{name}");
        (s.family, s.bold, s.italic)
    }

    #[test]
    fn standard_names_and_aliases() {
        for (name, want) in [
            ("Helvetica", (Sans, false, false)),
            ("Helvetica-Bold", (Sans, true, false)),
            ("Helvetica-Oblique", (Sans, false, true)),
            ("Helvetica-BoldOblique", (Sans, true, true)),
            ("Times-Roman", (Serif, false, false)),
            ("Times-BoldItalic", (Serif, true, true)),
            ("Courier", (Mono, false, false)),
            ("Courier-BoldOblique", (Mono, true, true)),
            ("Arial", (Sans, false, false)),
            ("ArialMT", (Sans, false, false)),
            ("Arial,Bold", (Sans, true, false)),
            ("Arial-BoldMT", (Sans, true, false)),
            ("Arial-BoldItalicMT", (Sans, true, true)),
            ("ABCDEF+Arial-ItalicMT", (Sans, false, true)),
            ("TimesNewRoman", (Serif, false, false)),
            ("Times New Roman,Italic", (Serif, false, true)),
            ("TimesNewRomanPS-BoldItalicMT", (Serif, true, true)),
            ("CourierNew", (Mono, false, false)),
            ("CourierNewPS-BoldMT", (Mono, true, false)),
            ("QWERTY+ASDFGH+CourierNew,BoldItalic", (Mono, true, true)),
        ] {
            // The name decides, whatever the flags say about the family.
            for flags in [0, FLAG_NONSYMBOLIC, FLAG_SERIF, FLAG_FIXED] {
                assert_eq!(pick(name, flags), want, "{name}");
            }
        }
    }

    #[test]
    fn hints_and_flags() {
        assert_eq!(pick("DejaVuSansMono-Bold", 0), (Mono, true, false));
        assert_eq!(pick("MSSansSerif", 0), (Sans, false, false));
        assert_eq!(pick("Garamond-Heavy", 0), (Serif, true, false));
        assert_eq!(pick("MyriadPro-It", 0), (Sans, false, true));
        assert_eq!(pick("MonotypeCorsiva", FLAG_SERIF), (Serif, false, false));
        assert_eq!(pick("MS-Mincho", 0), (Mono, false, false));
        assert_eq!(pick("CenturyGothic", FLAG_SERIF), (Sans, false, false));
        assert_eq!(pick("Unknown", FLAG_SERIF), (Serif, false, false));
        assert_eq!(pick("Unknown", FLAG_FIXED | FLAG_SERIF), (Mono, false, false));
        assert_eq!(pick("Unknown", FLAG_ITALIC | FLAG_FORCE_BOLD), (Sans, true, true));
        assert_eq!(pick("", 0), (Sans, false, false));
        let t = Traits { flags: None, weight: 700.0, italic_angle: -12.0 };
        let s = Substitute::choose("Foo", &t);
        assert!(s.bold && s.italic);
        assert_eq!(strip_subset("ABCDEF+X"), "X");
        assert_eq!(strip_subset("ABCDE+X"), "ABCDE+X");
    }

    #[test]
    fn pictorial_fonts() {
        let kind = |n: &str| Substitute::choose(n, &Traits::default()).kind;
        assert_eq!(kind("Symbol"), Kind::Symbol);
        assert_eq!(kind("ABCDEF+SymbolMT,Bold"), Kind::Symbol);
        assert_eq!(kind("ZapfDingbats"), Kind::Dingbats);
        assert_eq!(kind("ITCZapfDingbats-Medium"), Kind::Dingbats);
        assert_eq!(kind("Wingdings-Regular"), Kind::Wingdings);
        assert_eq!(kind("SymbolicLogic"), Kind::Text);
        let z = Substitute::choose("ZapfDingbats", &Traits::default());
        assert!(z.glyph(0x34, "a20").is_some());
        assert_eq!(z.glyph(0x20, "space"), None);
        let width = |font: &str, name: &str| Substitute::choose(font, &Traits::default()).standard_width(name);
        assert_eq!(width("Helvetica-Bold", "mu"), Some(0.611));
        assert_eq!(width("Times-Italic", "plusminus"), Some(0.675));
        assert_eq!((width("Times-Italic", "a"), width("ArialMT", "mu"), width("Courier", "mu")), (None, None, None));
        assert_eq!(z.standard_width("a20"), Some(0.846));
        let s = Substitute::choose("Symbol", &Traits::default());
        assert!(s.glyph(0x61, "alpha").is_some());
        assert_eq!(s.standard_width("alpha"), Some(0.631));
        let w = Substitute::choose("Wingdings", &Traits::default());
        assert!(w.glyph(0xfc, "udieresis").is_some());
        assert_eq!(w.glyph(0x41, "A"), None);
    }

    #[test]
    fn every_latin_name_is_drawable() {
        let s = Substitute::choose("Helvetica", &Traits::default());
        for table in [&data::STANDARD, &data::WIN_ANSI, &data::MAC_ROMAN] {
            for name in table.iter().filter(|n| !n.is_empty()) {
                assert!(s.glyph(0, name).is_some(), "{name}");
            }
        }
    }
}
