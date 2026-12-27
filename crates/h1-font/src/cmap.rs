//! CMaps: splitting strings into character codes, codes to CIDs, and ToUnicode maps.
//!
//! The parser is a flat token loop over a bounded amount of input: it never recurses and its work and
//! memory are linear in the bytes it reads.

use crate::rangemap::RangeMap;
use h1_core::doc::Document;
use h1_core::object::{Object, ObjRef, Stream};
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

/// Decoded CMap bytes looked at; the largest CMaps in use are around one megabyte.
pub const MAX_CMAP_BYTES: usize = 16 << 20;
/// Codespace ranges kept; real CMaps have fewer than ten.
const MAX_CODESPACES: usize = 512;
/// Longest chain of /UseCMap.
const MAX_PARENTS: usize = 8;

/// Character collections of the predefined CMaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ordering {
    Japan1,
    Gb1,
    Cns1,
    Korea1,
}

impl Ordering {
    pub fn from_name(name: &[u8]) -> Option<Ordering> {
        match name {
            b"Japan1" | b"Japan2" => Some(Ordering::Japan1),
            b"GB1" => Some(Ordering::Gb1),
            b"CNS1" => Some(Ordering::Cns1),
            b"Korea1" => Some(Ordering::Korea1),
            _ => None,
        }
    }
}

/// How the codes of a CMap relate to Unicode, known from its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnicodeForm {
    Ucs2,
    Utf16,
    Utf32,
    Utf8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CodeSpace {
    len: u8,
    lo: [u8; 4],
    hi: [u8; 4],
}

impl CodeSpace {
    fn new(len: u8, lo: u32, hi: u32) -> CodeSpace {
        let align = |v: u32| (v << (8 * (4 - u32::from(len.clamp(1, 4))))).to_be_bytes();
        CodeSpace { len: len.clamp(1, 4), lo: align(lo), hi: align(hi) }
    }

    /// Leading bytes of `text` inside the range, at most `len`.
    fn matching(&self, text: &[u8]) -> usize {
        text.iter()
            .zip(self.lo.iter().zip(&self.hi))
            .take(usize::from(self.len))
            .take_while(|(b, (lo, hi))| *lo <= *b && *b <= *hi)
            .count()
    }
}

/// Values for codes of one to four bytes, kept apart: `<20>` and `<0020>` are different codes.
#[derive(Debug)]
struct ByLength<V>([RangeMap<V>; 4]);

impl<V: Copy> Default for ByLength<V> {
    fn default() -> Self {
        ByLength([RangeMap::default(), RangeMap::default(), RangeMap::default(), RangeMap::default()])
    }
}

type RawRange<V> = (u8, u32, u32, V);

impl<V: Copy> ByLength<V> {
    fn build(ranges: &[RawRange<V>]) -> ByLength<V> {
        let of = |n: u8| -> RangeMap<V> {
            let v: Vec<(u32, u32, V)> = ranges.iter().filter(|r| r.0 == n).map(|r| (r.1, r.2, r.3)).collect();
            RangeMap::build(&v)
        };
        ByLength([of(1), of(2), of(3), of(4)])
    }

    /// Exact length first; then other lengths, because some producers write `<20>` for `<0020>`.
    fn get(&self, code: u32, len: u8) -> Option<(u32, V)> {
        let exact = usize::from(len.clamp(1, 4)) - 1;
        self.0
            .get(exact)
            .and_then(|m| m.get(code))
            .or_else(|| self.0.iter().enumerate().filter(|(i, _)| *i != exact).find_map(|(_, m)| m.get(code)))
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(RangeMap::is_empty)
    }
}

/// One character code cut from a string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Code {
    pub value: u32,
    pub len: u8,
    /// False when the bytes are outside every codespace range.
    pub valid: bool,
}

#[derive(Debug)]
pub struct CMap {
    /// 1 for vertical writing.
    pub wmode: u8,
    /// Set when codes are Unicode values in a known form.
    pub unicode: Option<UnicodeForm>,
    /// Character collection of a predefined CMap.
    pub ordering: Option<Ordering>,
    /// True for Identity-H/V and for names this crate has no data for: CID = code.
    pub identity: bool,
    /// True when the CMap came from a name and not from a stream.
    pub predefined: bool,
    spaces: Vec<CodeSpace>,
    /// For each first byte, bit n - 1 set if some codespace of n bytes accepts it.
    first: Box<[u8; 256]>,
    cids: ByLength<u32>,
    notdef: ByLength<u32>,
    parent: Option<Arc<CMap>>,
}

impl CMap {
    fn assemble(wmode: u8, own_spaces: Vec<CodeSpace>, parent: Option<Arc<CMap>>) -> CMap {
        let mut spaces = own_spaces;
        if let Some(p) = &parent {
            for s in &p.spaces {
                if spaces.len() < MAX_CODESPACES && !spaces.contains(s) {
                    spaces.push(*s);
                }
            }
        }
        if spaces.is_empty() {
            spaces.push(CodeSpace::new(2, 0, 0xffff));
        }
        spaces.sort_by_key(|s| s.len);
        let mut first = Box::new([0u8; 256]);
        for s in &spaces {
            for b in s.lo[0]..=s.hi[0] {
                if let Some(slot) = first.get_mut(usize::from(b)) {
                    *slot |= 1 << (s.len - 1);
                }
            }
        }
        CMap {
            wmode,
            unicode: None,
            ordering: None,
            identity: false,
            predefined: false,
            spaces,
            first,
            cids: ByLength::default(),
            notdef: ByLength::default(),
            parent,
        }
    }

    pub fn identity(wmode: u8) -> CMap {
        let mut m = CMap::assemble(wmode, Vec::new(), None);
        m.identity = true;
        m.predefined = true;
        m
    }

    /// A CMap known by name. Names without data become two-byte identity maps whose writing mode
    /// follows the `-V` suffix.
    pub fn by_name(name: &[u8]) -> Arc<CMap> {
        if let Some(m) = predefined(name) {
            return m;
        }
        let wmode = u8::from(name.ends_with(b"-V") || name == b"V");
        let mut m = CMap::identity(wmode);
        m.unicode = unicode_form(name);
        match m.unicode {
            Some(UnicodeForm::Utf16) => {
                m.spaces = vec![
                    CodeSpace::new(2, 0, 0xd7ff),
                    CodeSpace::new(2, 0xe000, 0xffff),
                    CodeSpace::new(4, 0xd800_dc00, 0xdbff_dfff),
                ];
                m.first = Box::new(std::array::from_fn(|b| if (0xd8..=0xdb).contains(&b) { 8 } else { 2 }));
            }
            Some(UnicodeForm::Utf32) => {
                m.spaces = vec![CodeSpace::new(4, 0, 0x0010_ffff)];
                m.first = Box::new(std::array::from_fn(|b| if b == 0 { 8 } else { 0 }));
            }
            Some(UnicodeForm::Utf8) => {
                m.spaces = vec![
                    CodeSpace::new(1, 0, 0x7f),
                    CodeSpace::new(2, 0xc280, 0xdfbf),
                    CodeSpace::new(3, 0xe0_8080, 0xef_bfbf),
                    CodeSpace::new(4, 0xf080_8080, 0xf4bf_bfbf),
                ];
                m.first = Box::new(std::array::from_fn(|b| match b {
                    0..=0x7f => 1,
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 4,
                    0xf0..=0xf4 => 8,
                    _ => 0,
                }));
            }
            Some(UnicodeForm::Ucs2) | None => {}
        }
        if m.unicode.is_some() {
            m.ordering = [
                (&b"UniJIS"[..], Ordering::Japan1),
                (b"UniGB", Ordering::Gb1),
                (b"UniCNS", Ordering::Cns1),
                (b"UniKS", Ordering::Korea1),
                (b"UniAKR", Ordering::Korea1),
            ]
            .iter()
            .find(|(p, _)| name.starts_with(p))
            .map(|(_, o)| *o);
        }
        Arc::new(m)
    }

    /// Cuts the next code from `text`; `None` only at the end of the text.
    pub fn next_code(&self, text: &[u8]) -> Option<Code> {
        let first = *text.first()?;
        let take = |n: usize| -> (u32, u8) {
            let n = n.clamp(1, 4).min(text.len());
            (text.iter().take(n).fold(0u32, |v, b| v << 8 | u32::from(*b)), n as u8)
        };
        let lengths = self.first.get(usize::from(first)).copied().unwrap_or(0);
        let mut best = (0usize, 0u8);
        if lengths != 0 {
            for s in &self.spaces {
                if lengths & (1 << (s.len - 1)) == 0 {
                    continue;
                }
                let n = s.matching(text);
                if n == usize::from(s.len) {
                    let (value, len) = take(n);
                    return Some(Code { value, len, valid: true });
                }
                // `spaces` is sorted by length, so the shortest of the best partial matches stays.
                if n > best.0 {
                    best = (n, s.len);
                }
            }
        }
        // ISO 32000-1, 9.7.6.3: skip as many bytes as the best partial match asks for, or as the
        // shortest codespace range when nothing matches.
        let n = if best.0 > 0 { best.1 } else { self.spaces.first().map_or(1, |s| s.len) };
        let (value, len) = take(usize::from(n));
        Some(Code { value, len, valid: false })
    }

    /// CID of a code; `None` when the CMap does not define it.
    pub fn cid(&self, code: Code) -> Option<u32> {
        if !code.valid {
            return None;
        }
        self.walk(|m| {
            if m.identity {
                return Some(code.value & 0xffff);
            }
            m.cids.get(code.value, code.len).map(|(i, cid)| cid.saturating_add(i))
        })
        .or_else(|| self.walk(|m| m.notdef.get(code.value, code.len).map(|(_, cid)| cid)))
    }

    /// First hit going up the chain of used CMaps.
    fn walk<T>(&self, f: impl Fn(&CMap) -> Option<T>) -> Option<T> {
        let mut m = self;
        for _ in 0..=MAX_PARENTS {
            if let Some(v) = f(m) {
                return Some(v);
            }
            m = m.parent.as_deref()?;
        }
        None
    }

    /// Unicode value of a code of a `Uni*` CMap.
    pub fn code_to_unicode(&self, code: Code) -> Option<u32> {
        let v = code.value;
        let u = match self.unicode? {
            UnicodeForm::Ucs2 => v,
            UnicodeForm::Utf16 if code.len == 4 => utf16_pair(v >> 16, v & 0xffff)?,
            UnicodeForm::Utf16 | UnicodeForm::Utf32 => v,
            UnicodeForm::Utf8 => match code.len {
                1 => v,
                2 => (v >> 8 & 0x1f) << 6 | v & 0x3f,
                3 => (v >> 16 & 0x0f) << 12 | (v >> 8 & 0x3f) << 6 | v & 0x3f,
                _ => (v >> 24 & 0x07) << 18 | (v >> 16 & 0x3f) << 12 | (v >> 8 & 0x3f) << 6 | v & 0x3f,
            },
        };
        (u <= 0x10_ffff).then_some(u)
    }

    /// Loads the /Encoding of a Type 0 font.
    pub fn load(doc: &Document, encoding: &Object) -> Arc<CMap> {
        let mut seen = HashSet::new();
        load_object(doc, encoding, &mut seen, 0).unwrap_or_else(|| CMap::by_name(b"Identity-H"))
    }
}

fn utf16_pair(hi: u32, lo: u32) -> Option<u32> {
    let ok = (0xd800..0xdc00).contains(&hi) && (0xdc00..0xe000).contains(&lo);
    ok.then(|| 0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00))
}

fn unicode_form(name: &[u8]) -> Option<UnicodeForm> {
    let has = |p: &[u8]| name.windows(p.len()).any(|w| w == p);
    if !name.starts_with(b"Uni") {
        return None;
    }
    if has(b"UCS2") {
        Some(UnicodeForm::Ucs2)
    } else if has(b"UTF16") {
        Some(UnicodeForm::Utf16)
    } else if has(b"UTF32") {
        Some(UnicodeForm::Utf32)
    } else if has(b"UTF8") {
        Some(UnicodeForm::Utf8)
    } else {
        None
    }
}

/// The nesting of /UseCMap is limited by `depth` and by the set of streams already visited.
fn load_object(doc: &Document, o: &Object, seen: &mut HashSet<ObjRef>, depth: usize) -> Option<Arc<CMap>> {
    if let Some(r) = o.as_ref()
        && !seen.insert(r)
    {
        return None;
    }
    match doc.resolve(o) {
        Object::Name(n) => Some(CMap::by_name(n.as_bytes())),
        Object::Stream(s) => {
            if s.id.num != 0 && o.as_ref() != Some(s.id) && !seen.insert(s.id) {
                return None;
            }
            Some(load_stream(doc, &s, seen, depth))
        }
        _ => None,
    }
}

fn load_stream(doc: &Document, s: &Stream, seen: &mut HashSet<ObjRef>, depth: usize) -> Arc<CMap> {
    let body = parse(&crate::stream::bytes(doc, s, MAX_CMAP_BYTES));
    let mut parent = None;
    if depth < MAX_PARENTS {
        if let Some(o) = s.dict.get(b"UseCMap") {
            parent = load_object(doc, o, seen, depth + 1);
        }
        if parent.is_none() {
            parent = body.use_cmap.as_deref().map(CMap::by_name);
        }
    }
    let wmode = doc.key_int(&s.dict, b"WMode").or(body.wmode);
    if body.cids.is_empty() && parent.is_none() {
        // A stream that maps nothing: trust its name if it is a predefined one, else read codes as CIDs.
        let name = doc.resolve_key(&s.dict, b"CMapName");
        let known = name.as_name().and_then(predefined);
        if let Some(m) = known {
            return m;
        }
        let mut m = CMap::assemble(0, body.spaces, None);
        m.wmode = u8::from(wmode == Some(1));
        m.identity = true;
        return Arc::new(m);
    }
    Arc::new(build(body, wmode, parent))
}

fn build(body: Parsed, wmode: Option<i64>, parent: Option<Arc<CMap>>) -> CMap {
    let inherited = parent.as_ref().map_or(0, |p| p.wmode);
    let mut spaces = body.spaces;
    if spaces.is_empty() && parent.is_none() {
        // No codespace at all: the lengths used by the mappings are the only hint.
        for len in 1..=4u8 {
            if body.cids.iter().any(|r| r.0 == len) {
                spaces.push(CodeSpace::new(len, 0, u32::MAX >> (32 - 8 * u32::from(len))));
                break;
            }
        }
    }
    let mut m = CMap::assemble(wmode.map_or(inherited, |w| u8::from(w == 1)), spaces, parent);
    m.cids = ByLength::build(&body.cids);
    m.notdef = ByLength::build(&body.notdef);
    m
}

/// Map from character codes to Unicode, from a /ToUnicode stream.
#[derive(Debug, Default)]
pub struct ToUnicode {
    map: ByLength<u32>,
    identity: bool,
}

impl ToUnicode {
    pub fn load(doc: &Document, dict: &h1_core::object::Dict) -> Option<ToUnicode> {
        match doc.resolve_key(dict, b"ToUnicode") {
            Object::Stream(s) => {
                let t = ToUnicode::parse(&crate::stream::bytes(doc, &s, MAX_CMAP_BYTES));
                (!t.map.is_empty()).then_some(t)
            }
            Object::Name(n) if n.as_bytes().starts_with(b"Identity") => {
                Some(ToUnicode { map: ByLength::default(), identity: true })
            }
            _ => None,
        }
    }

    pub fn parse(data: &[u8]) -> ToUnicode {
        ToUnicode { map: ByLength::build(&parse(data).unicode), identity: false }
    }

    /// First code point a character code stands for.
    pub fn get(&self, code: u32, len: u8) -> Option<u32> {
        if self.identity {
            return Some(code);
        }
        let (i, first) = self.map.get(code, len)?;
        let u = first.checked_add(i)?;
        (u != 0 && u <= 0x10_ffff).then_some(u)
    }
}

// ---------------------------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Tok<'a> {
    Int(i64),
    /// Hexadecimal string: its first four bytes and its length in bytes.
    Hex { value: u32, len: usize },
    Name(&'a [u8]),
    Word(&'a [u8]),
    ArrayOpen,
    ArrayClose,
    /// Anything without meaning here (dictionaries, literal strings, braces, stray delimiters).
    Other,
}

struct Lexer<'a> {
    data: &'a [u8],
    pos: usize,
}

fn is_space(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_delimiter(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

impl<'a> Lexer<'a> {
    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn take_while(&mut self, f: impl Fn(u8) -> bool) -> &'a [u8] {
        let rest = self.data.get(self.pos..).unwrap_or(&[]);
        let n = rest.iter().position(|b| !f(*b)).unwrap_or(rest.len());
        self.pos += n;
        rest.get(..n).unwrap_or(&[])
    }

    fn next(&mut self) -> Option<Tok<'a>> {
        loop {
            self.take_while(is_space);
            let b = self.peek()?;
            match b {
                b'%' => {
                    self.take_while(|b| b != b'\n' && b != b'\r');
                }
                b'/' => {
                    self.pos += 1;
                    return Some(Tok::Name(self.take_while(|b| !is_space(b) && !is_delimiter(b))));
                }
                b'<' => {
                    self.pos += 1;
                    if self.peek() == Some(b'<') {
                        self.pos += 1;
                        return Some(Tok::Other);
                    }
                    let digits = self.take_while(|b| b != b'>' && b != b'<');
                    if self.peek() == Some(b'>') {
                        self.pos += 1;
                    }
                    return Some(hex_string(digits));
                }
                b'[' | b']' | b'>' | b'{' | b'}' | b')' => {
                    self.pos += 1;
                    return Some(match b {
                        b'[' => Tok::ArrayOpen,
                        b']' => Tok::ArrayClose,
                        _ => Tok::Other,
                    });
                }
                b'(' => {
                    self.skip_literal();
                    return Some(Tok::Other);
                }
                _ => {
                    let w = self.take_while(|b| !is_space(b) && !is_delimiter(b));
                    return Some(match std::str::from_utf8(w).ok().and_then(|s| s.parse::<i64>().ok()) {
                        Some(v) => Tok::Int(v),
                        None => Tok::Word(w),
                    });
                }
            }
        }
    }

    fn skip_literal(&mut self) {
        let mut depth = 0usize;
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'\\' => self.pos += 1,
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

fn hex_string(digits: &[u8]) -> Tok<'static> {
    let mut value = 0u32;
    let mut nibbles = 0usize;
    for d in digits.iter().filter_map(|b| (*b as char).to_digit(16)) {
        if nibbles < 8 {
            value = value << 4 | d;
        }
        nibbles += 1;
    }
    if nibbles % 2 == 1 {
        if nibbles < 8 {
            value <<= 4;
        }
        nibbles += 1;
    }
    Tok::Hex { value, len: nibbles / 2 }
}

/// First code point of a UTF-16BE string of `len` bytes that starts with the bytes of `value`.
fn first_code_point(value: u32, len: usize) -> Option<u32> {
    match len {
        1 | 2 => Some(value),
        3 => Some(value >> 8),
        4.. => {
            let (hi, lo) = (value >> 16, value & 0xffff);
            Some(utf16_pair(hi, lo).unwrap_or(hi))
        }
        _ => None,
    }
}

#[derive(Debug, Default)]
struct Parsed {
    spaces: Vec<CodeSpace>,
    cids: Vec<RawRange<u32>>,
    notdef: Vec<RawRange<u32>>,
    unicode: Vec<RawRange<u32>>,
    use_cmap: Option<Vec<u8>>,
    wmode: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    None,
    CodeSpace,
    CidRange,
    CidChar,
    NotdefRange,
    NotdefChar,
    BfRange,
    BfChar,
}

fn parse(data: &[u8]) -> Parsed {
    let data = data.get(..MAX_CMAP_BYTES).unwrap_or(data);
    let mut lx = Lexer { data, pos: 0 };
    let mut out = Parsed::default();
    let mut section = Section::None;
    // The operands seen since the last complete entry (or the last two tokens outside sections).
    let mut pending = [Tok::Other; 3];
    let mut count = 0usize;
    // Inside the array of a bfrange: the next code and the last one.
    let mut array: Option<(u8, u32, u32)> = None;
    while let Some(tok) = lx.next() {
        if let Tok::Word(w) = tok {
            let next = match w {
                b"begincodespacerange" => Section::CodeSpace,
                b"begincidrange" => Section::CidRange,
                b"begincidchar" => Section::CidChar,
                b"beginnotdefrange" => Section::NotdefRange,
                b"beginnotdefchar" => Section::NotdefChar,
                b"beginbfrange" => Section::BfRange,
                b"beginbfchar" => Section::BfChar,
                _ => Section::None,
            };
            match (w, pending) {
                (b"usecmap", [_, _, Tok::Name(n)]) => out.use_cmap = Some(n.to_vec()),
                (b"def", [_, Tok::Name(b"WMode"), Tok::Int(v)]) => out.wmode = Some(v),
                _ => {}
            }
            section = next;
            pending = [Tok::Other; 3];
            count = 0;
            array = None;
            continue;
        }
        if section == Section::None {
            pending = [pending[1], pending[2], tok];
            continue;
        }
        if let Some((len, code, last)) = array {
            match tok {
                Tok::Hex { value, len: n } => {
                    if let Some(u) = first_code_point(value, n)
                        && code <= last
                    {
                        out.unicode.push((len, code, code, u));
                    }
                    array = Some((len, code.saturating_add(1), if code == u32::MAX { 0 } else { last }));
                }
                Tok::ArrayClose => array = None,
                _ => {}
            }
            continue;
        }
        if let Some(slot) = pending.get_mut(count) {
            *slot = tok;
        }
        count += 1;
        let needed = match section {
            Section::CodeSpace | Section::CidChar | Section::NotdefChar | Section::BfChar => 2,
            _ => 3,
        };
        if count < needed {
            continue;
        }
        count = 0;
        entry(section, &pending, &mut out, &mut array);
    }
    out
}

fn entry(section: Section, ops: &[Tok; 3], out: &mut Parsed, array: &mut Option<(u8, u32, u32)>) {
    let code = |t: Tok| match t {
        Tok::Hex { value, len } if (1..=4).contains(&len) => Some((len as u8, value)),
        _ => None,
    };
    let cid = |t: Tok| match t {
        Tok::Int(v) => u32::try_from(v).ok(),
        _ => None,
    };
    let Some((len, lo)) = code(ops[0]) else { return };
    match section {
        Section::CodeSpace => {
            if let Some((n, hi)) = code(ops[1]) {
                let s = CodeSpace::new(len.max(n), lo, hi);
                if out.spaces.len() < MAX_CODESPACES && !out.spaces.contains(&s) {
                    out.spaces.push(s);
                }
            }
        }
        Section::CidRange | Section::NotdefRange => {
            if let (Some((n, hi)), Some(c)) = (code(ops[1]), cid(ops[2])) {
                let list = if section == Section::CidRange { &mut out.cids } else { &mut out.notdef };
                list.push((len.max(n), lo, hi, c));
            }
        }
        Section::CidChar | Section::NotdefChar => {
            if let Some(c) = cid(ops[1]) {
                let list = if section == Section::CidChar { &mut out.cids } else { &mut out.notdef };
                list.push((len, lo, lo, c));
            }
        }
        Section::BfChar => {
            if let Tok::Hex { value, len: n } = ops[1]
                && let Some(u) = first_code_point(value, n)
            {
                out.unicode.push((len, lo, lo, u));
            }
        }
        Section::BfRange => {
            let Some((n, hi)) = code(ops[1]) else { return };
            match ops[2] {
                Tok::Hex { value, len: m } => {
                    if let Some(u) = first_code_point(value, m) {
                        // Only the first code of a range onto a sequence keeps its first character;
                        // the last one is what counts up.
                        let step = m <= 2 || utf16_pair(value >> 16, value & 0xffff).is_some() && m == 4;
                        if step {
                            out.unicode.push((len.max(n), lo, hi, u));
                        } else {
                            out.unicode.extend((lo..=hi).take(256).map(|c| (len.max(n), c, c, u)));
                        }
                    }
                }
                Tok::ArrayOpen => *array = Some((len.max(n), lo, hi)),
                _ => {}
            }
        }
        Section::None => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Predefined CMaps
// ---------------------------------------------------------------------------------------------

/// Built by tools/gen_cmaps.py, which documents the format.
static PACKED: &[u8] = include_bytes!("../data/cmaps.bin");

struct Packed {
    name: &'static [u8],
    ordering: Ordering,
    wmode: u8,
    parent: Option<usize>,
    body: &'static [u8],
    built: OnceLock<Arc<CMap>>,
}

struct Varints<'a>(&'a [u8]);

impl<'a> Varints<'a> {
    fn next(&mut self) -> Option<u32> {
        // Most numbers are small and take one byte.
        if let Some((&b, rest)) = self.0.split_first()
            && b < 0x80
        {
            self.0 = rest;
            return Some(u32::from(b));
        }
        let mut v = 0u32;
        for shift in (0..35).step_by(7) {
            let (&b, rest) = self.0.split_first()?;
            self.0 = rest;
            v |= u32::from(b & 0x7f).checked_shl(shift).unwrap_or(0);
            if b < 0x80 {
                return Some(v);
            }
        }
        None
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }
}

fn directory() -> &'static [Packed] {
    static DIRECTORY: OnceLock<Vec<Packed>> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        let mut r = Varints(PACKED);
        let count = r.next().unwrap_or(0);
        let mut out = Vec::new();
        for _ in 0..count {
            let mut one = || -> Option<Packed> {
                let n = r.next()? as usize;
                let name = r.take(n)?;
                let ordering = match r.next()? {
                    0 => Ordering::Japan1,
                    1 => Ordering::Gb1,
                    2 => Ordering::Cns1,
                    _ => Ordering::Korea1,
                };
                let wmode = r.next()? as u8;
                let parent = (r.next()? as usize).checked_sub(1);
                let n = r.next()? as usize;
                Some(Packed { name, ordering, wmode, parent, body: r.take(n)?, built: OnceLock::new() })
            };
            match one() {
                Some(p) => out.push(p),
                None => break,
            }
        }
        out
    })
}

fn predefined(name: &[u8]) -> Option<Arc<CMap>> {
    static IDENTITY: OnceLock<[Arc<CMap>; 2]> = OnceLock::new();
    if let b"Identity-H" | b"Identity-V" = name {
        let both = IDENTITY.get_or_init(|| [Arc::new(CMap::identity(0)), Arc::new(CMap::identity(1))]);
        return Some(both[usize::from(name.ends_with(b"V"))].clone());
    }
    let dir = directory();
    // Parents always come earlier in the file, so this cannot loop.
    let i = dir.iter().position(|p| p.name == name)?;
    build_packed(dir, i)
}

fn build_packed(dir: &[Packed], index: usize) -> Option<Arc<CMap>> {
    let p = dir.get(index)?;
    if let Some(m) = p.built.get() {
        return Some(m.clone());
    }
    let parent = match p.parent {
        Some(i) if i < index => Some(build_packed(dir, i)?),
        _ => None,
    };
    let _p = h1_core::prof!("font.cmap");
    let mut r = Varints(p.body);
    let mut spaces = Vec::new();
    for _ in 0..r.next()? {
        spaces.push(CodeSpace::new(r.next()? as u8, r.next()?, r.next()?));
    }
    let mut m = CMap::assemble(p.wmode, spaces, parent);
    m.notdef = unpack_ranges(&mut r)?;
    m.cids = unpack_ranges(&mut r)?;
    m.predefined = true;
    m.ordering = Some(p.ordering);
    m.unicode = unicode_form(p.name);
    let m = Arc::new(m);
    Some(p.built.get_or_init(|| m).clone())
}

/// The ranges of a packed CMap, those of each length of code apart and in the order they were
/// written, which is the order of their codes.
fn unpack_ranges(r: &mut Varints) -> Option<ByLength<u32>> {
    let mut maps = ByLength::default();
    for map in &mut maps.0 {
        let (mut next, mut expect) = (0u32, 0i64);
        let count = r.next()? as usize;
        // A range is three numbers, a byte each at the least.
        let mut ranges: Vec<(u32, u32, u32)> = Vec::with_capacity(count.min(r.0.len() / 3));
        for _ in 0..count {
            let lo = next.wrapping_add(r.next()?);
            let hi = lo.wrapping_add(r.next()?);
            let z = i64::from(r.next()?);
            let cid = expect + if z & 1 == 0 { z / 2 } else { -(z + 1) / 2 };
            ranges.push((lo, hi, u32::try_from(cid).ok()?));
            next = hi.wrapping_add(1);
            expect = cid + i64::from(hi.wrapping_sub(lo)) + 1;
        }
        *map = RangeMap::build(&ranges);
    }
    Some(maps)
}

/// Unicode value of a CID of one of Adobe's CJK collections, from the `Uni*` CMaps read backwards.
pub fn cid_to_unicode(ordering: Ordering, cid: u32) -> Option<u32> {
    static TABLES: [OnceLock<Vec<u32>>; 4] = [const { OnceLock::new() }; 4];
    // The last column is a legacy CMap whose single bytes lead to the half-width Latin letters, which
    // most of the Unicode CMaps leave out.
    let (slot, sources, half_width): (usize, &[&[u8]], &[u8]) = match ordering {
        Ordering::Japan1 => {
            (0, &[b"UniJIS-UTF16-H", b"UniJIS-UCS2-HW-H", b"UniJIS-UCS2-H", b"UniJIS-UTF16-V"], b"90ms-RKSJ-H")
        }
        Ordering::Gb1 => (1, &[b"UniGB-UTF16-H", b"UniGB-UCS2-H", b"UniGB-UTF16-V"], b"GBK-EUC-H"),
        Ordering::Cns1 => (2, &[b"UniCNS-UTF16-H", b"UniCNS-UCS2-H", b"UniCNS-UTF16-V"], b"ETen-B5-H"),
        Ordering::Korea1 => (3, &[b"UniKS-UTF16-H", b"UniKS-UCS2-H", b"UniKS-UTF16-V"], b"KSCms-UHC-HW-H"),
    };
    let table = TABLES.get(slot)?.get_or_init(|| {
        let _p = h1_core::prof!("font.cids");
        let mut t: Vec<u32> = Vec::new();
        let mut add = |c: usize, u: u32| {
            if t.len() <= c {
                t.resize(c + 1, 0);
            }
            if let Some(v) = t.get_mut(c)
                && *v == 0
            {
                *v = u;
            }
        };
        for map in sources.iter().filter_map(|n| predefined(n)) {
            for (len, ranges) in (1u8..).zip(&map.cids.0) {
                for (lo, hi, offset, cid) in ranges.iter() {
                    let first = cid.saturating_add(offset) as usize;
                    for (code, c) in (lo..=hi).zip(first..0x10000) {
                        let Some(u) = map.code_to_unicode(Code { value: code, len, valid: true }) else { continue };
                        add(c, u);
                    }
                }
            }
        }
        if let Some(map) = predefined(half_width) {
            for u in 0x20..=0x7e {
                if let Some(c) = map.cid(Code { value: u, len: 1, valid: true }).filter(|c| (1..0x10000).contains(c)) {
                    add(c as usize, u);
                }
            }
        }
        t
    });
    table.get(cid as usize).copied().filter(|u| *u != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use h1_core::object::Dict;

    fn stream_map(text: &str) -> CMap {
        let p = parse(text.as_bytes());
        let parent = p.use_cmap.as_deref().map(CMap::by_name);
        let w = p.wmode;
        build(p, w, parent)
    }

    fn codes(m: &CMap, mut text: &[u8]) -> Vec<(u32, u8, Option<u32>)> {
        let mut out = Vec::new();
        while let Some(c) = m.next_code(text) {
            assert!(c.len > 0);
            text = &text[usize::from(c.len)..];
            out.push((c.value, c.len, m.cid(c)));
        }
        out
    }

    #[test]
    fn mixed_length_codespaces() {
        let m = stream_map(
            "/CIDInit /ProcSet findresource begin 12 dict begin begincmap /WMode 0 def\n\
             3 begincodespacerange <00> <7F> <8000><FFFF> <E0000000> <E0FFFFFF> endcodespacerange % c\n\
             2 begincidrange <20> <7e> 100 <8123> <8125> 1 endcidrange\n\
             2 begincidchar <41> 7 <8200> 65535 endcidchar\n\
             1 beginnotdefrange <00> <1f> 3 endnotdefrange endcmap",
        );
        assert_eq!(
            codes(&m, &[0x20, 0x41, 0x81, 0x24, 0x82, 0x00, 0x05, 0x90, 0x00, 0x81]),
            vec![
                (0x20, 1, Some(100)),
                (0x41, 1, Some(7)),
                (0x8124, 2, Some(2)),
                (0x8200, 2, Some(65535)),
                (0x05, 1, Some(3)),
                (0x9000, 2, None),
                (0x81, 1, None),
            ]
        );
        assert_eq!(m.wmode, 0);
    }

    #[test]
    fn codespace_is_a_box_of_bytes() {
        // 90ms-RKSJ: the second byte has its own range.
        let m = CMap::by_name(b"90ms-RKSJ-H");
        assert!(m.predefined);
        assert_eq!(
            codes(&m, b"A\xb1\x82\xa0\x81\x20B"),
            vec![(0x41, 1, Some(264)), (0xb1, 1, Some(343)), (0x82a0, 2, Some(843)), (0x8120, 2, None), (0x42, 1, Some(265))]
        );
    }

    #[test]
    fn use_cmap_and_wmode() {
        let m = stream_map("/Identity-H usecmap /WMode 1 def 1 begincidchar <0005> 9 endcidchar");
        assert_eq!(m.wmode, 1);
        assert_eq!(codes(&m, &[0, 5, 0, 6]), vec![(5, 2, Some(9)), (6, 2, Some(6))]);
        let v = CMap::by_name(b"V");
        assert_eq!(v.wmode, 1);
        // Ideographic comma: rotated form in V, everything else from H.
        assert_eq!(codes(&v, &[0x21, 0x22, 0x30, 0x21]), vec![(0x2122, 2, Some(7887)), (0x3021, 2, Some(1125))]);
    }

    #[test]
    fn unknown_names() {
        let m = CMap::by_name(b"Whatever-V");
        assert!(m.identity && m.wmode == 1);
        assert_eq!(codes(&m, &[1, 2, 3]), vec![(0x102, 2, Some(0x102)), (3, 1, None)]);
        let u = CMap::by_name(b"UniJIS2004-UTF16-H");
        let c = u.next_code(&[0xd8, 0x40, 0xdc, 0x0b, 0]).unwrap();
        assert_eq!((c.len, u.code_to_unicode(c)), (4, Some(0x2000b)));
        let u = CMap::by_name(b"UniGB-UTF8-H");
        let c = u.next_code("中".as_bytes()).unwrap();
        assert_eq!(u.code_to_unicode(c), Some(0x4e2d));
    }

    #[test]
    fn predefined_all_unpack() {
        let dir = directory();
        assert_eq!(dir.len(), 59);
        for (i, p) in dir.iter().enumerate() {
            let m = build_packed(dir, i).unwrap();
            assert_eq!(m.wmode, u8::from(p.name.ends_with(b"V")), "{:?}", String::from_utf8_lossy(p.name));
            assert!(!m.cids.is_empty() || m.parent.is_some());
        }
        // Spot checks against the published CMaps.
        let gb = CMap::by_name(b"GBK-EUC-H");
        assert_eq!(codes(&gb, &[0xb0, 0xa1]), vec![(0xb0a1, 2, Some(940))]);
        let ks = CMap::by_name(b"UniKS-UTF16-H");
        assert_eq!(codes(&ks, &[0xac, 0x00]), vec![(0xac00, 2, Some(1086))]);
    }

    /// The ranges of every packed CMap come out as they did when they were first gathered in one
    /// list, a number at a time, and then told apart by the length of their codes.
    #[test]
    fn packed_ranges_either_way() {
        fn slowly(r: &mut Varints) -> Option<u32> {
            let mut v = 0u32;
            for shift in (0..35).step_by(7) {
                let (&b, rest) = r.0.split_first()?;
                r.0 = rest;
                v |= u32::from(b & 0x7f).checked_shl(shift).unwrap_or(0);
                if b < 0x80 {
                    return Some(v);
                }
            }
            None
        }
        fn gathered(r: &mut Varints) -> Option<Vec<RawRange<u32>>> {
            let mut out = Vec::new();
            for len in 1..=4u8 {
                let (mut next, mut expect) = (0u32, 0i64);
                for _ in 0..slowly(r)? {
                    let lo = next.wrapping_add(slowly(r)?);
                    let hi = lo.wrapping_add(slowly(r)?);
                    let z = i64::from(slowly(r)?);
                    let cid = expect + if z & 1 == 0 { z / 2 } else { -(z + 1) / 2 };
                    out.push((len, lo, hi, u32::try_from(cid).ok()?));
                    next = hi.wrapping_add(1);
                    expect = cid + i64::from(hi.wrapping_sub(lo)) + 1;
                }
            }
            Some(out)
        }
        let pieces = |m: &ByLength<u32>| -> Vec<Vec<(u32, u32, u32, u32)>> { m.0.iter().map(|m| m.iter().collect()).collect() };
        let mut ranges = 0;
        for p in directory() {
            let (mut old, mut new) = (Varints(p.body), Varints(p.body));
            for r in [&mut old, &mut new] {
                for _ in 0..3 * r.next().unwrap() {
                    r.next().unwrap();
                }
            }
            for _ in 0..2 {
                let (was, is) = (ByLength::build(&gathered(&mut old).unwrap()), unpack_ranges(&mut new).unwrap());
                assert_eq!(pieces(&was), pieces(&is), "{:?}", String::from_utf8_lossy(p.name));
                assert_eq!(old.0, new.0);
                ranges += pieces(&is).iter().map(Vec::len).sum::<usize>();
            }
            assert!(new.0.is_empty());
        }
        assert!(ranges > 100_000, "{ranges}");
        // Cut short anywhere, there is nothing either way.
        let whole = directory().iter().find(|p| p.name == b"UniJIS-UTF16-H").unwrap().body;
        for cut in (0..whole.len()).step_by(97) {
            let (mut old, mut new) = (Varints(&whole[..cut]), Varints(&whole[..cut]));
            let (was, is) = (gathered(&mut old).map(|r| pieces(&ByLength::build(&r))), unpack_ranges(&mut new).map(|m| pieces(&m)));
            assert_eq!(was, is, "{cut}");
        }
    }

    #[test]
    fn collections_back_to_unicode() {
        assert_eq!(cid_to_unicode(Ordering::Japan1, 843), Some(0x3042));
        assert_eq!(cid_to_unicode(Ordering::Japan1, 34), Some(0x41));
        assert_eq!(cid_to_unicode(Ordering::Japan1, 264), Some(0x41));
        assert_eq!(cid_to_unicode(Ordering::Gb1, 940), Some(0x554a));
        assert_eq!(cid_to_unicode(Ordering::Korea1, 1086), Some(0xac00));
        assert_eq!(cid_to_unicode(Ordering::Gb1, 814 + 32), Some(0x41));
        assert_eq!(cid_to_unicode(Ordering::Cns1, 13648 + 33), Some(0x41));
        assert_eq!(cid_to_unicode(Ordering::Korea1, 8094 + 33), Some(0x41));
        assert_eq!(cid_to_unicode(Ordering::Japan1, 0), None);
        assert_eq!(cid_to_unicode(Ordering::Japan1, u32::MAX), None);
    }

    #[test]
    fn to_unicode() {
        let t = ToUnicode::parse(
            b"2 beginbfchar <01> <0041> <0002> <D840DC0B> endbfchar\n\
              3 beginbfrange <10> <12> <0061> <20> <22> [<0030> <00660069> <0032>] <30> <31> <00660066> endbfrange",
        );
        assert_eq!(t.get(1, 1), Some(0x41));
        assert_eq!(t.get(2, 2), Some(0x2000b));
        assert_eq!(t.get(0x12, 1), Some(0x63));
        assert_eq!(t.get(0x21, 1), Some(0x66));
        assert_eq!(t.get(0x22, 1), Some(0x32));
        assert_eq!(t.get(0x31, 1), Some(0x66));
        assert_eq!(t.get(0x99, 1), None);
    }

    #[test]
    fn hostile_bodies() {
        for junk in [&b"{"[..], b"<", b">", b"(", b")", b"[", b"<<", b"/", b"%", b"\\(", b"<00>", b"begincidrange "] {
            let mut text = b"1 begincidrange <00> <10> 5 ".to_vec();
            text.extend(junk.iter().copied().cycle().take(3_000_000));
            text.extend_from_slice(b"\n1 begincidchar <41> 9 endcidchar");
            let p = parse(&text);
            assert_eq!(p.cids.first(), Some(&(1, 0, 0x10, 5)));
        }
        let mut text = String::from("begincodespacerange ");
        for i in 0..200_000u32 {
            text.push_str(&format!("<{i:06x}> <{i:06x}> "));
        }
        assert!(parse(text.as_bytes()).spaces.len() <= MAX_CODESPACES);
        let p = parse(b"begincidrange <ffffffff> <00000000> 1 <00> <ff> -5 <0011223344> <01> 3 <00> <ff> 4294967295 endcidrange");
        let m = build(p, None, None);
        assert_eq!(m.cid(Code { value: 255, len: 1, valid: true }), Some(u32::MAX));
        assert_eq!(m.cid(Code { value: 255, len: 4, valid: true }), Some(u32::MAX));
    }

    #[test]
    fn use_cmap_loop() {
        let doc = Document::from_bytes(
            b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[]/Count 0>>endobj\n\
              3 0 obj<</Type/CMap/UseCMap 4 0 R/Length 43>>stream\n1 begincidchar <0001> 11 endcidchar        \nendstream endobj\n\
              4 0 obj<</Type/CMap/WMode 1/UseCMap 3 0 R/Length 43>>stream\n1 begincidchar <0002> 22 endcidchar        \nendstream endobj\n\
              trailer<</Root 1 0 R>>\n%%EOF"
                .to_vec(),
        )
        .unwrap();
        let mut d = Dict::new();
        d.insert(b"Encoding", Object::Ref(ObjRef { num: 3, generation: 0 }));
        let m = CMap::load(&doc, d.get(b"Encoding").unwrap());
        assert_eq!(codes(&m, &[0, 1, 0, 2]), vec![(1, 2, Some(11)), (2, 2, Some(22))]);
        assert_eq!(m.wmode, 1);
    }
}
