//! What the characters of a font mean, as opposed to how they look: Unicode text for search,
//! selection and copying (ISO 32000-1, 9.10).
//!
//! Drawing never needs this, so it is kept apart from [`Font`] and loaded only when asked for.

use crate::cmap::{CMap, Code, Ordering, cid_to_unicode};
use crate::encoding::{Base, Encoding};
use crate::rangemap::RangeMap;
use crate::substitute::{Kind as Look, Substitute, Traits};
use crate::{Font, Glyph, Kind, NO_GLYPH, PIECE, data, faces, names};
use h1_core::doc::Document;
use h1_core::object::{Dict, Object};
use std::collections::HashMap;
use std::sync::OnceLock;

/// UTF-16 units kept of the text of one character code. Real files stay below ten.
const MAX_UNITS: usize = 64;

/// The textual side of a font dictionary.
pub struct FontText {
    /// Height of the text above the baseline, in text space for font size 1.
    pub ascent: f32,
    /// Depth below the baseline in the same units; negative or zero.
    pub descent: f32,
    given: Option<ToUnicodeText>,
    /// `/ToUnicode /Identity-H`: codes said to be Unicode values.
    identity: bool,
    /// Simple fonts: the text of each code, from its glyph name.
    named: Vec<Box<str>>,
    ordering: Option<Ordering>,
    look: Look,
    /// Glyph of the embedded program → character, read from its cmap.
    reverse: OnceLock<HashMap<u32, u32>>,
}

impl FontText {
    /// Reads the textual side of the font `dict`, which `font` was loaded from.
    pub fn load(doc: &Document, dict: &Dict, font: &Font) -> FontText {
        let descendant = match doc.resolve_key(dict, b"DescendantFonts") {
            Object::Array(a) => a.first().map_or(Object::Null, |o| doc.resolve(o)),
            o => o,
        };
        let cid_font = descendant.as_dict();
        let descriptor = cid_font
            .and_then(|d| doc.key_dict(d, b"FontDescriptor"))
            .or_else(|| doc.key_dict(dict, b"FontDescriptor"));
        let look = Substitute::choose(&font.name, &Traits::load(doc, descriptor.as_deref())).kind;
        let (given, identity) = match doc.resolve_key(dict, b"ToUnicode") {
            Object::Stream(s) => {
                let t = ToUnicodeText::parse(&crate::stream::bytes(doc, &s, crate::cmap::MAX_CMAP_BYTES));
                (Some(t).filter(|t| !t.is_empty()), false)
            }
            Object::Name(n) => (None, n.as_bytes().starts_with(b"Identity")),
            _ => (None, false),
        };
        let (named, ordering) = match &font.kind {
            Kind::Simple(glyphs) => (simple_text(doc, dict, font, glyphs, look), None),
            Kind::Type3(_, glyphs) => (simple_text(doc, dict, font, glyphs, Look::Text), None),
            Kind::Composite(c) => (Vec::new(), ordering(doc, cid_font, &c.cmap)),
        };
        let (ascent, descent) = extent(doc, descriptor.as_deref(), font);
        FontText { ascent, descent, given, identity, named, ordering, look, reverse: OnceLock::new() }
    }

    /// Splits `text` into characters exactly as [`Font::decode`] does and gives each one to `f`
    /// with the text it stands for: "" when nothing in the file tells, several letters for a
    /// ligature.
    pub fn decode(&self, font: &Font, text: &[u8], mut f: impl FnMut(&Glyph, &str)) {
        // A piece at a time: a string can be longer than there is memory for all its characters.
        let mut glyphs = Vec::with_capacity(text.len().min(PIECE));
        let mut buf = String::new();
        let mut text = text;
        while !text.is_empty() {
            glyphs.clear();
            let taken = font.decode_some(text, PIECE, &mut glyphs);
            match &font.kind {
                Kind::Simple(_) | Kind::Type3(..) => {
                    for g in &glyphs {
                        buf.clear();
                        self.simple(font, g, &mut buf);
                        f(g, &buf);
                    }
                }
                Kind::Composite(c) => {
                    let mut rest = text;
                    for g in &glyphs {
                        // The same cut `Font::decode` made; only it knows how long each code was.
                        let Some(code) = c.cmap.next_code(rest) else { break };
                        rest = rest.get(usize::from(code.len.max(1))..).unwrap_or(&[]);
                        buf.clear();
                        self.composite(font, &c.cmap, code, g, &mut buf);
                        f(g, &buf);
                    }
                }
            }
            if taken == 0 {
                break;
            }
            text = &text[taken.min(text.len())..];
        }
    }

    fn simple(&self, font: &Font, g: &Glyph, out: &mut String) {
        if self.given(g.code, 1, out) {
            return;
        }
        if let Some(s) = usize::try_from(g.code).ok().and_then(|c| self.named.get(c))
            && !s.is_empty()
        {
            out.push_str(s);
            return;
        }
        if self.by_glyph(font, g.glyph, out) || self.look != Look::Text {
            return;
        }
        // Nothing to go by: most such files were written in some Latin encoding.
        if let Some(name) = usize::try_from(g.code).ok().and_then(|c| data::WIN_ANSI.get(c)) {
            text_of_name(name, false, out);
        }
    }

    fn composite(&self, font: &Font, cmap: &CMap, code: Code, g: &Glyph, out: &mut String) {
        if self.given(code.value, code.len, out) {
            return;
        }
        if let Some(u) = cmap.code_to_unicode(code)
            && push(u, out)
        {
            return;
        }
        if let Some(o) = self.ordering
            && let Some(u) = cmap.cid(code).and_then(|cid| cid_to_unicode(o, cid))
            && push(u, out)
        {
            return;
        }
        // Many files that say /Identity-H here have glyph numbers for codes, so the font is asked first.
        if !self.by_glyph(font, g.glyph, out) && self.identity {
            push(code.value, out);
        }
    }

    /// Text from the /ToUnicode CMap. A private-use character does not count: it is what a producer
    /// writes when it does not know, and the other sources may do better.
    fn given(&self, code: u32, len: u8, out: &mut String) -> bool {
        let from = out.len();
        if let Some(t) = &self.given {
            t.push(code, len, out);
        }
        if out.get(from..).is_some_and(|s| !s.is_empty() && !s.chars().all(private_use)) {
            return true;
        }
        out.truncate(from);
        false
    }

    /// Text from the font program itself: its cmap read backwards, else its glyph names.
    fn by_glyph(&self, font: &Font, glyph: u32, out: &mut String) -> bool {
        if glyph == NO_GLYPH || matches!(font.kind, Kind::Type3(..)) {
            return false;
        }
        if let (faces::OWN, index) = faces::split(glyph) {
            let u = self.reverse.get_or_init(|| reverse_cmap(font, self.look)).get(&index);
            if u.is_some_and(|u| push(*u, out)) {
                return true;
            }
        }
        font.glyph_name(glyph).is_some_and(|n| text_of_name(&n, self.look == Look::Dingbats, out))
    }
}

fn private_use(c: char) -> bool {
    matches!(u32::from(c), 0xe000..=0xf8ff | 0xf_0000..)
}

/// The ideographs of the Kangxi radicals, U+2F00 to U+2FD5: fonts draw both with the same glyph, and
/// programs that go from the glyph to the character often pick the radical, which nobody types.
const RADICALS: &str = "\
    一丨丶丿乙亅二亠人儿入八冂冖冫几凵刀力勹匕匚匸十卜卩厂厶又口囗土士夂夊夕大女子宀寸小尢尸屮山巛工己巾干幺广廴\
    廾弋弓彐彡彳心戈戶手支攴文斗斤方无日曰月木欠止歹殳毋比毛氏气水火爪父爻爿片牙牛犬玄玉瓜瓦甘生用田疋疒癶白皮皿\
    目矛矢石示禸禾穴立竹米糸缶网羊羽老而耒耳聿肉臣自至臼舌舛舟艮色艸虍虫血行衣襾見角言谷豆豕豸貝赤走足身車辛辰辵\
    邑酉釆里金長門阜隶隹雨靑非面革韋韭音頁風飛食首香馬骨高髟鬥鬯鬲鬼魚鳥鹵鹿麥麻黃黍黑黹黽鼎鼓鼠鼻齊齒龍龜龠";

/// The Arabic letters of the forms U+FE80 to U+FEF4, which have the joining drawn in, each with the
/// number of its forms.
const ARABIC_FORMS: [(u32, u32); 36] = [
    (0x621, 1), (0x622, 2), (0x623, 2), (0x624, 2), (0x625, 2), (0x626, 4), (0x627, 2), (0x628, 4),
    (0x629, 2), (0x62a, 4), (0x62b, 4), (0x62c, 4), (0x62d, 4), (0x62e, 4), (0x62f, 2), (0x630, 2),
    (0x631, 2), (0x632, 2), (0x633, 4), (0x634, 4), (0x635, 4), (0x636, 4), (0x637, 4), (0x638, 4),
    (0x639, 4), (0x63a, 4), (0x641, 4), (0x642, 4), (0x643, 4), (0x644, 4), (0x645, 4), (0x646, 4),
    (0x647, 4), (0x648, 2), (0x649, 2), (0x64a, 4),
];

fn arabic_letter(form: u32) -> u32 {
    let mut left = form - 0xfe80;
    for (letter, forms) in ARABIC_FORMS {
        if left < forms {
            return letter;
        }
        left -= forms;
    }
    form
}

/// Appends a character in the form a reader would type it; false when it is not text.
fn push(u: u32, out: &mut String) -> bool {
    let s = match u {
        0..=8 | 0x0e..=0x1f | 0x7f..=0x9f | 0xfeff | 0xfffd..=0xffff => return false,
        9..=13 | 0xa0 => " ",
        // Shown on the page, a soft hyphen is a hyphen.
        0xad => "-",
        0xfb00 => "ff",
        0xfb01 => "fi",
        0xfb02 => "fl",
        0xfb03 => "ffi",
        0xfb04 => "ffl",
        0xfb05 | 0xfb06 => "st",
        0xfef5 | 0xfef6 => "\u{644}\u{622}",
        0xfef7 | 0xfef8 => "\u{644}\u{623}",
        0xfef9 | 0xfefa => "\u{644}\u{625}",
        0xfefb | 0xfefc => "\u{644}\u{627}",
        _ => {
            let c = match u {
                0x2f00..=0x2fd5 => RADICALS.chars().nth((u - 0x2f00) as usize),
                0xfe80..=0xfef4 => char::from_u32(arabic_letter(u)),
                _ => char::from_u32(u),
            };
            let Some(c) = c else { return false };
            out.push(c);
            return true;
        }
    };
    out.push_str(s);
    true
}

/// Text of a glyph name (Adobe Glyph List specification, section 2). `pictures` lets the `a12` names
/// of ZapfDingbats through; in any other font such a name only counts glyphs.
fn text_of_name(name: &str, pictures: bool, out: &mut String) -> bool {
    let counted = name.strip_prefix('a').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if name.is_empty() || name == ".notdef" || counted && !pictures {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("");
    // `uni` with several values, and `f_f_j`.
    let from = out.len();
    let sequence = |s: &str, out: &mut String| -> bool {
        let Some(h) = s.strip_prefix("uni").filter(|h| h.len() > 4 && h.len() % 4 == 0 && h.is_ascii()) else {
            return false;
        };
        let units: Option<Vec<u16>> = (0..h.len().min(4 * MAX_UNITS))
            .step_by(4)
            .map(|i| u16::from_str_radix(h.get(i..i + 4)?, 16).ok())
            .collect();
        units.is_some_and(|u| push_utf16(&u, out))
    };
    if sequence(stem, out) {
        return true;
    }
    if let Some(u) = names::to_unicode(name) {
        // Adobe's list files small capitals and old-style figures under private-use values.
        let private = char::from_u32(u).is_some_and(private_use);
        return push(names::plain_variant(name).filter(|_| private).unwrap_or(u), out);
    }
    if stem.contains('_') {
        let whole = stem.split('_').all(|part| sequence(part, out) || names::to_unicode(part).is_some_and(|u| push(u, out)));
        if whole {
            return true;
        }
        out.truncate(from);
    }
    names::plain_variant(name).is_some_and(|u| push(u, out))
}

fn push_utf16(units: &[u16], out: &mut String) -> bool {
    let from = out.len();
    for c in char::decode_utf16(units.iter().copied()).flatten() {
        push(c.into(), out);
    }
    out.len() > from
}

/// Whether the descriptor of a font says its characters are the Latin ones.
fn nonsymbolic(doc: &Document, dict: &Dict) -> bool {
    let flags = doc.key_dict(dict, b"FontDescriptor").and_then(|d| doc.key_int(&d, b"Flags"));
    flags.is_some_and(|f| f & crate::substitute::FLAG_NONSYMBOLIC != 0)
}

/// Text of the 256 codes of a simple font, from the glyph names its encoding gives them.
fn simple_text(doc: &Document, dict: &Dict, font: &Font, glyphs: &[Glyph], look: Look) -> Vec<Box<str>> {
    let encoding = Encoding::load(doc, dict);
    let truetype = font.program.as_ref().is_some_and(|p| p.is_truetype());
    let base = match look {
        Look::Symbol => Base::Symbol,
        Look::Dingbats => Base::ZapfDingbats,
        // Its codes are pictures under any encoding the file may claim.
        Look::Wingdings => return Vec::new(),
        Look::Text => match (encoding.base, font.is_embedded()) {
            (Some(b), _) => b,
            // The program has an encoding of its own, and that is the one that was used to draw.
            (None, true) if !truetype || !encoding.present => Base::BuiltIn,
            (None, false) if !encoding.present && doc.resolve_key(dict, b"Subtype").is_name(b"TrueType") && !nonsymbolic(doc, dict) => {
                Base::WinAnsi
            }
            (None, _) => Base::Standard,
        },
    };
    let pictures = look == Look::Dingbats;
    encoding
        .names(base)
        .iter()
        .zip(glyphs)
        .map(|(name, g)| {
            let mut s = String::new();
            if !text_of_name(name, pictures, &mut s)
                && base == Base::BuiltIn
                && let Some(own) = font.glyph_name(g.glyph)
            {
                text_of_name(&own, pictures, &mut s);
            }
            s.into_boxed_str()
        })
        .collect()
}

fn ordering(doc: &Document, cid_font: Option<&Dict>, cmap: &CMap) -> Option<Ordering> {
    let info = cid_font.and_then(|d| doc.key_dict(d, b"CIDSystemInfo"));
    let named = info.and_then(|d| match doc.resolve_key(&d, b"Ordering") {
        Object::Str(s) => Ordering::from_name(&s),
        Object::Name(n) => Ordering::from_name(n.as_bytes()),
        _ => None,
    });
    named.or(cmap.ordering)
}

/// Characters by glyph index, from every cmap of an embedded TrueType or OpenType program. Where
/// several characters share a glyph the lowest wins, which is the plain one (space before no-break
/// space, hyphen before soft hyphen).
fn reverse_cmap(font: &Font, look: Look) -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    let Some(sfnt) = font.program.as_ref().and_then(|p| p.sfnt.as_ref()) else { return map };
    sfnt.with(|f| {
        let subtables = f.cmap_subtables();
        let mut add = |g: Option<u16>, u: u32| {
            if let Some(g) = g.filter(|g| *g != 0) {
                map.entry(u32::from(g)).or_insert(u);
            }
        };
        if subtables.iter().any(crate::program::is_unicode_cmap) {
            let planes = if subtables.iter().any(|s| matches!(s.2, 12 | 13)) { 0x3_0000 } else { 0x1_0000 };
            for u in (0x20..0xd800).chain(0xf900..planes) {
                add(f.glyph_for_unicode(u), u);
            }
        }
        if look == Look::Text {
            for (code, (mac, win)) in (0u8..=255).zip(data::MAC_ROMAN.iter().zip(&data::WIN_ANSI)).skip(32) {
                if let Some(u) = names::to_unicode(mac) {
                    add(f.glyph_for_mac_roman(code), u);
                }
                if let Some(u) = names::to_unicode(win) {
                    add(f.glyph_for_symbol(code), u);
                }
            }
        }
    });
    map
}

/// Ascent and descent for the boxes around text.
fn extent(doc: &Document, descriptor: Option<&Dict>, font: &Font) -> (f32, f32) {
    if let Kind::Type3(t, glyphs) = &font.kind {
        let r = t.matrix.transform_rect(&t.bbox);
        let (top, bottom) = (r.y1.max(0.0) as f32, r.y0.min(0.0) as f32);
        if top > 0.0 && top - bottom < 1e4 {
            return (top, bottom);
        }
        // An empty /FontBBox is allowed and common: the widths are the only measure left.
        let widths: Vec<f32> = glyphs.iter().filter(|g| g.glyph != NO_GLYPH).map(|g| g.advance.abs()).collect();
        let em = 2.0 * widths.iter().sum::<f32>() / widths.len().max(1) as f32;
        return if em > 0.0 { (0.75 * em, -0.25 * em) } else { (0.8, -0.2) };
    }
    let get = |k: &[u8]| descriptor.and_then(|d| doc.key_num(d, k)).map(|v| (v / 1000.0) as f32);
    let ascent = get(b"Ascent").filter(|a| (0.4..=1.3).contains(a)).unwrap_or(0.8);
    // Positive in the files of more than one producer.
    let descent = get(b"Descent").map(|d| -d.abs()).filter(|d| (-0.6..=-0.05).contains(d)).unwrap_or(-0.2);
    (ascent, descent)
}

// ---------------------------------------------------------------------------------------------
// ToUnicode CMaps, whole strings
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Value {
    Char(u32),
    /// Index in `strings`; the last unit counts up along the range.
    Str(u32),
}

/// A /ToUnicode CMap with everything it says. The reader in `cmap.rs` keeps the first character of
/// each entry, which is all that choosing a stand-in glyph needs.
struct ToUnicodeText {
    /// By length of the code in bytes: `<20>` and `<0020>` differ.
    maps: [RangeMap<Value>; 4],
    strings: Vec<Box<[u16]>>,
}

enum Tok<'a> {
    Hex(&'a [u8]),
    Name(&'a [u8]),
    Word(&'a [u8]),
    Open,
    Close,
    Other,
}

/// The tokens that matter in a bf section; everything else is skipped over.
struct Tokens<'a>(&'a [u8]);

impl<'a> Iterator for Tokens<'a> {
    type Item = Tok<'a>;

    fn next(&mut self) -> Option<Tok<'a>> {
        let space = |b: &u8| matches!(b, 0 | 9 | 10 | 12 | 13 | 32);
        let delimiter = |b: &u8| matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%');
        let regular = |d: &[u8]| d.iter().position(|b| space(b) || delimiter(b)).unwrap_or(d.len());
        loop {
            let start = self.0.iter().position(|b| !space(b))?;
            let d = self.0.get(start..)?;
            let (&first, rest) = d.split_first()?;
            let (tok, left) = match first {
                b'%' => {
                    let n = rest.iter().position(|b| matches!(b, b'\n' | b'\r')).unwrap_or(rest.len());
                    self.0 = rest.get(n..)?;
                    continue;
                }
                b'<' if rest.first() == Some(&b'<') => (Tok::Other, rest.get(1..)),
                b'<' => {
                    let n = rest.iter().position(|b| matches!(b, b'>' | b'<')).unwrap_or(rest.len());
                    let closed = usize::from(rest.get(n) == Some(&b'>'));
                    (Tok::Hex(rest.get(..n)?), rest.get(n + closed..))
                }
                b'/' => {
                    let n = regular(rest);
                    (Tok::Name(rest.get(..n)?), rest.get(n..))
                }
                b'[' => (Tok::Open, Some(rest)),
                b']' => (Tok::Close, Some(rest)),
                b if delimiter(&b) => (Tok::Other, Some(rest)),
                _ => {
                    let n = regular(d);
                    (Tok::Word(d.get(..n)?), d.get(n..))
                }
            };
            self.0 = left.unwrap_or(&[]);
            return Some(tok);
        }
    }
}

fn hex_bytes(digits: &[u8], max: usize) -> Vec<u8> {
    let nibbles: Vec<u8> =
        digits.iter().filter_map(|b| char::from(*b).to_digit(16)).map(|d| d as u8).take(2 * max).collect();
    nibbles.chunks(2).map(|c| c.first().unwrap_or(&0) << 4 | c.get(1).unwrap_or(&0)).collect()
}

/// A character code: its length and value.
fn code_of(t: &Tok) -> Option<(u8, u32)> {
    let Tok::Hex(digits) = t else { return None };
    let b = hex_bytes(digits, 5);
    (1..=4).contains(&b.len()).then(|| (b.len() as u8, b.iter().fold(0, |v, b| v << 8 | u32::from(*b))))
}

impl ToUnicodeText {
    fn parse(data: &[u8]) -> ToUnicodeText {
        let mut ranges: [Vec<(u32, u32, Value)>; 4] = Default::default();
        let mut strings: Vec<Box<[u16]>> = Vec::new();
        let mut value = |t: &Tok| -> Option<Value> {
            let units: Vec<u16> = match t {
                Tok::Hex(digits) => match hex_bytes(digits, 2 * MAX_UNITS).as_slice() {
                    [one] => vec![u16::from(*one)],
                    b => b.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect(),
                },
                Tok::Name(n) => {
                    let mut s = String::new();
                    text_of_name(std::str::from_utf8(n).ok()?, false, &mut s);
                    s.encode_utf16().collect()
                }
                _ => return None,
            };
            let mut chars = char::decode_utf16(units.iter().copied());
            match (chars.next()?, chars.next()) {
                (Ok(c), None) => Some(Value::Char(c.into())),
                _ => {
                    let i = u32::try_from(strings.len()).ok()?;
                    strings.push(units.into_boxed_slice());
                    Some(Value::Str(i))
                }
            }
        };
        let mut add = |len: u8, lo: u32, hi: u32, v: Value| {
            if let Some(r) = ranges.get_mut(usize::from(len.clamp(1, 4)) - 1) {
                r.push((lo, hi, v));
            }
        };
        let mut tokens = Tokens(data);
        let mut section = None;
        while let Some(tok) = tokens.next() {
            if let Tok::Word(w) = tok {
                section = match w {
                    b"beginbfchar" => Some(false),
                    b"beginbfrange" => Some(true),
                    _ => None,
                };
                continue;
            }
            let Some(range) = section else { continue };
            let Some((len, lo)) = code_of(&tok) else { continue };
            // An entry cut short by `endbfchar` leaves the section open, and the next word closes it.
            let Some(second) = tokens.next() else { break };
            if !range {
                if let Some(v) = value(&second) {
                    add(len, lo, lo, v);
                }
                continue;
            }
            let Some((n, hi)) = code_of(&second) else { continue };
            let len = len.max(n);
            match tokens.next() {
                Some(Tok::Open) => {
                    let mut code = Some(lo);
                    for t in tokens.by_ref() {
                        if matches!(t, Tok::Close | Tok::Word(_)) {
                            break;
                        }
                        if let Some(c) = code.filter(|c| *c <= hi) {
                            if let Some(v) = value(&t) {
                                add(len, c, c, v);
                            }
                            code = c.checked_add(1);
                        }
                    }
                }
                Some(t) => {
                    if let Some(v) = value(&t) {
                        add(len, lo, hi, v);
                    }
                }
                None => break,
            }
        }
        ToUnicodeText { maps: ranges.map(|r| RangeMap::build(&r)), strings }
    }

    fn is_empty(&self) -> bool {
        self.maps.iter().all(RangeMap::is_empty)
    }

    fn push(&self, code: u32, len: u8, out: &mut String) {
        let exact = usize::from(len.clamp(1, 4)) - 1;
        // Other lengths next: some producers write `<20>` for `<0020>`.
        let others = || self.maps.iter().enumerate().filter(|(i, _)| *i != exact).find_map(|(_, m)| m.get(code));
        let Some((offset, value)) = self.maps.get(exact).and_then(|m| m.get(code)).or_else(others) else { return };
        match value {
            Value::Char(u) => {
                push(u.saturating_add(offset), out);
            }
            Value::Str(i) => {
                let Some(units) = usize::try_from(i).ok().and_then(|i| self.strings.get(i)) else { return };
                let mut units = units.to_vec();
                if let Some(last) = units.last_mut() {
                    *last = last.wrapping_add(offset as u16);
                }
                push_utf16(&units, out);
            }
        }
    }
}

const _: () = {
    const fn shareable<T: Send + Sync>() {}
    shareable::<FontText>()
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    /// Text of a string shown with object 3 as font.
    fn read(objects: &[u8], text: &[u8]) -> String {
        let doc = testing::doc_bytes(objects);
        let dict = testing::dict(&doc, 3);
        let font = Font::load(&doc, &dict);
        let t = FontText::load(&doc, &dict, &font);
        let (mut out, mut n) = (String::new(), 0);
        t.decode(&font, text, |_, s| {
            out.push_str(s);
            n += 1;
        });
        let mut glyphs = Vec::new();
        font.decode(text, &mut glyphs);
        assert_eq!(n, glyphs.len());
        out
    }

    #[test]
    fn encodings_of_simple_fonts() {
        let win = b"3 0 obj\n<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>\nendobj\n";
        assert_eq!(read(win, b"A\xf1o \x80\x93q\x94\xa0\xad"), "Año €“q” -");
        let diff = b"3 0 obj\n<</Type/Font/Subtype/Type1/BaseFont/X/Encoding<</Differences[1/f_i/fl/f_f_j/uni00410301/A.sc/a12/Bsmall]>>>>\nendobj\n";
        assert_eq!(read(diff, b"\x01\x02\x03\x04\x05\x07"), "fiflffjA\u{301}AB");
        let symbol = b"3 0 obj\n<</Type/Font/Subtype/Type1/BaseFont/Symbol>>\nendobj\n";
        assert_eq!(read(symbol, b"abp"), "αβπ");
        let bare = b"3 0 obj\n<</Type/Font/Subtype/TrueType/BaseFont/Arial>>\nendobj\n";
        assert_eq!(read(bare, b"d\xeda"), "día");
    }

    #[test]
    fn to_unicode_strings() {
        let cmap = b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
            1 begincodespacerange <00> <FF> endcodespacerange\n\
            3 beginbfchar <01> <00660066 0069> <02> <D835DC00> <03> /eacute endbfchar\n\
            3 beginbfrange <10> <12> <0061> <20> <21> [<0078 0079> <007A>] <30> <32> <0041 0031> endbfrange\n\
            1 beginbfchar <40> <F0B7> endbfchar endcmap";
        let mut objects =
            b"3 0 obj\n<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding/ToUnicode 4 0 R>>\nendobj\n".to_vec();
        objects.extend(testing::stream(4, "", cmap));
        assert_eq!(read(&objects, b"\x01\x02\x03"), "ffi\u{1d400}é");
        assert_eq!(read(&objects, b"\x10\x11\x12\x20\x21\x30\x32"), "abcxyzA1A3");
        // Not in the map, and mapped to a private-use character: the encoding answers.
        assert_eq!(read(&objects, b"Z\x40"), "Z@");
    }

    #[test]
    fn letters_people_type() {
        let typed = |u: u32| {
            let mut s = String::new();
            push(u, &mut s);
            s
        };
        assert_eq!(typed(0xfb03), "ffi");
        assert_eq!((typed(0x2f00), typed(0x2f47), typed(0x2fd5)), ("一".into(), "日".into(), "龠".into()));
        assert_eq!((typed(0xfe80), typed(0xfe91), typed(0xfef4)), ("ء".into(), "ب".into(), "ي".into()));
        assert_eq!((typed(0xfefb), typed(0xfe7f)), ("لا".into(), "\u{fe7f}".into()));
        assert_eq!(ARABIC_FORMS.iter().map(|(_, n)| n).sum::<u32>(), 0xfef5 - 0xfe80);
        assert_eq!(RADICALS.chars().count(), 0x2fd6 - 0x2f00);
    }

    #[test]
    fn hostile_to_unicode_ends() {
        for bad in [
            &b"beginbfrange <00000000> <FFFFFFFF> <0041>"[..],
            b"beginbfrange <00> <FF> [<41>",
            b"beginbfrange <00> <01> [",
            b"beginbfchar <",
            b"beginbfchar <01> <>",
            b"beginbfchar <0102030405> <41> <01>",
            b"beginbfrange <FFFFFFFF> <FFFFFFFF> [<41> <42>]",
            b"beginbfchar /a ( % <",
        ] {
            let t = ToUnicodeText::parse(bad);
            let mut s = String::new();
            t.push(u32::MAX, 4, &mut s);
            t.push(0, 1, &mut s);
        }
    }

    #[test]
    fn character_collections_and_glyph_order() {
        let japan = b"3 0 obj\n<</Type/Font/Subtype/Type0/BaseFont/M/Encoding/90ms-RKSJ-H/DescendantFonts[<</Type/Font/Subtype/CIDFontType0/BaseFont/M\
            /CIDSystemInfo<</Registry(Adobe)/Ordering(Japan1)/Supplement 2>>>>]>>\nendobj\n";
        assert_eq!(read(japan, b"\x82\xa0A\x8a\xbf"), "あA漢");
        let ucs2 = b"3 0 obj\n<</Type/Font/Subtype/Type0/BaseFont/M/Encoding/UniGB-UCS2-H/DescendantFonts[<</Type/Font/Subtype/CIDFontType2/BaseFont/M\
            /CIDSystemInfo<</Registry(Adobe)/Ordering(GB1)/Supplement 2>>>>]>>\nendobj\n";
        assert_eq!(read(ucs2, b"\x4e\x2d\x00a"), "中a");
        // An embedded TrueType font with glyph numbers for codes and no other hint than its cmap.
        let mut objects = b"3 0 obj\n<</Type/Font/Subtype/Type0/BaseFont/L/Encoding/Identity-H/DescendantFonts[<</Type/Font/Subtype/CIDFontType2/BaseFont/L\
            /CIDSystemInfo<</Registry(Adobe)/Ordering(Identity)/Supplement 0>>/CIDToGIDMap/Identity/FontDescriptor 4 0 R>>]>>\nendobj\n\
            4 0 obj\n<</Type/FontDescriptor/Flags 4/Ascent 905/Descent -212/FontFile2 5 0 R>>\nendobj\n"
            .to_vec();
        objects.extend(testing::stream(5, "", include_bytes!("../fonts/LiberationSans-Regular.ttf")));
        assert_eq!(read(&objects, b"\x00\x24\x00\x25\x00\x03\x00\x44"), "AB a");
        let doc = testing::doc_bytes(&objects);
        let dict = testing::dict(&doc, 3);
        let t = FontText::load(&doc, &dict, &Font::load(&doc, &dict));
        assert_eq!((t.ascent, t.descent), (0.905, -0.212));
    }

    #[test]
    fn glyph_procedures() {
        let mut objects = b"3 0 obj\n<</Type/Font/Subtype/Type3/FontBBox[0 -2 8 10]/FontMatrix[.1 0 0 .1 0 0]/FirstChar 65/LastChar 66/Widths[8 8]\
            /Encoding<</Differences[65/a65/eacute]>>/CharProcs<</a65 4 0 R/eacute 4 0 R>>>>\nendobj\n"
            .to_vec();
        objects.extend(testing::stream(4, "", b"8 0 d0"));
        assert_eq!(read(&objects, b"AB"), "Aé");
        let doc = testing::doc_bytes(&objects);
        let dict = testing::dict(&doc, 3);
        let t = FontText::load(&doc, &dict, &Font::load(&doc, &dict));
        assert_eq!((t.ascent, t.descent), (1.0, -0.2));
    }
}
