//! Tokeniser and object parser for PDF syntax (ISO 32000-1 §7.2–7.3). Never panics; malformed input
//! degrades to `Null` / `Eof`.

use crate::object::{Dict, Name, ObjRef, Object};
use std::sync::Arc;

const WS: u8 = 1;
const DELIM: u8 = 2;

const fn build_class() -> [u8; 256] {
    let mut t = [0u8; 256];
    let ws = [0u8, 9, 10, 12, 13, 32];
    let mut i = 0;
    while i < ws.len() {
        t[ws[i] as usize] = WS;
        i += 1;
    }
    let de = *b"()<>[]{}/%";
    let mut i = 0;
    while i < de.len() {
        t[de[i] as usize] = DELIM;
        i += 1;
    }
    t
}
static CLASS: [u8; 256] = build_class();

#[inline(always)]
pub fn is_ws(c: u8) -> bool {
    CLASS[c as usize] == WS
}
#[inline(always)]
pub fn is_delim(c: u8) -> bool {
    CLASS[c as usize] == DELIM
}
#[inline(always)]
pub fn is_regular(c: u8) -> bool {
    CLASS[c as usize] == 0
}

#[inline]
fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

static POW10: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19,
    1e20, 1e21, 1e22,
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tok {
    Eof,
    Int(i64),
    Real(f64),
    /// Raw name bytes `data[start..end]` (after the slash). `escaped` when it contains `#xx`.
    Name { start: usize, end: usize, escaped: bool },
    /// Decoded string bytes live in the caller's string arena at `start..end`.
    Str { start: usize, end: usize },
    ArrOpen,
    ArrClose,
    DictOpen,
    DictClose,
    BraceOpen,
    BraceClose,
    /// Any other run of regular characters: `data[start..end]`.
    Keyword { start: usize, end: usize },
}

#[derive(Clone)]
pub struct Lexer<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

impl<'a> Lexer<'a> {
    #[inline]
    pub fn new(data: &'a [u8]) -> Lexer<'a> {
        Lexer { data, pos: 0 }
    }

    #[inline]
    pub fn at(data: &'a [u8], pos: usize) -> Lexer<'a> {
        Lexer { data, pos: pos.min(data.len()) }
    }

    #[inline]
    pub fn peek_byte(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    /// Skips whitespace and comments.
    #[inline]
    pub fn skip_ws(&mut self) {
        let d = self.data;
        let mut p = self.pos;
        loop {
            while p < d.len() && is_ws(d[p]) {
                p += 1;
            }
            if p < d.len() && d[p] == b'%' {
                while p < d.len() && d[p] != b'\n' && d[p] != b'\r' {
                    p += 1;
                }
            } else {
                break;
            }
        }
        self.pos = p;
    }

    /// Parses a number starting at `self.pos` (first byte is a digit, sign or dot).
    /// Returns `None` (position unchanged) when no digits are found.
    #[inline]
    fn number(&mut self) -> Option<Tok> {
        let d = self.data;
        let start = self.pos;
        let mut p = start;
        let mut neg = false;
        // Tolerate repeated signs ("--5", "+-5") like other readers do.
        while p < d.len() && (d[p] == b'-' || d[p] == b'+') {
            if d[p] == b'-' {
                neg = true;
            }
            p += 1;
        }
        let mut mant: u64 = 0;
        let mut digits = 0u32; // significant digits accumulated in `mant`
        let mut dropped = 0i32; // integer digits that did not fit
        let mut any = false;
        while p < d.len() && d[p].is_ascii_digit() {
            any = true;
            if digits < 18 {
                mant = mant * 10 + (d[p] - b'0') as u64;
                if mant != 0 {
                    digits += 1;
                }
            } else {
                dropped += 1;
            }
            p += 1;
        }
        let mut frac = 0i32;
        let mut is_real = false;
        if p < d.len() && d[p] == b'.' {
            is_real = true;
            p += 1;
            while p < d.len() && d[p].is_ascii_digit() {
                any = true;
                if digits < 18 {
                    mant = mant * 10 + (d[p] - b'0') as u64;
                    if mant != 0 {
                        digits += 1;
                    }
                    frac += 1;
                }
                p += 1;
            }
            // Some writers emit garbage like "1.2.3" or "0.-5": swallow the rest of the token.
            while p < d.len() && (d[p] == b'.' || d[p] == b'-' || d[p].is_ascii_digit()) {
                p += 1;
            }
        }
        if !any {
            return None;
        }
        let mut exp10 = dropped - frac;
        // Not PDF, but seen in the wild: exponent notation.
        if p + 1 < d.len() && (d[p] == b'e' || d[p] == b'E') {
            let mut q = p + 1;
            let mut eneg = false;
            if q < d.len() && (d[q] == b'-' || d[q] == b'+') {
                eneg = d[q] == b'-';
                q += 1;
            }
            if q < d.len() && d[q].is_ascii_digit() {
                let mut e: i32 = 0;
                while q < d.len() && d[q].is_ascii_digit() {
                    e = (e * 10 + (d[q] - b'0') as i32).min(100_000);
                    q += 1;
                }
                exp10 += if eneg { -e } else { e };
                is_real = true;
                p = q;
            }
        }
        self.pos = p;
        if !is_real && dropped == 0 {
            let v = mant as i64; // < 10^18, always fits
            return Some(Tok::Int(if neg { -v } else { v }));
        }
        let mut v = mant as f64;
        if exp10 < 0 {
            let e = (-exp10) as usize;
            v = if e < POW10.len() { v / POW10[e] } else { v / 10f64.powi(e.min(400) as i32) };
        } else if exp10 > 0 {
            let e = exp10 as usize;
            v = if e < POW10.len() { v * POW10[e] } else { v * 10f64.powi(e.min(400) as i32) };
        }
        if !v.is_finite() {
            v = f64::MAX;
        }
        Some(Tok::Real(if neg { -v } else { v }))
    }

    /// Next token. Strings are decoded into `arena`.
    pub fn next(&mut self, arena: &mut Vec<u8>) -> Tok {
        self.skip_ws();
        let d = self.data;
        let p = self.pos;
        if p >= d.len() {
            return Tok::Eof;
        }
        let c = d[p];
        match c {
            b'0'..=b'9' | b'+' | b'-' | b'.' => {
                if let Some(t) = self.number() {
                    // A number must be followed by a delimiter or whitespace; otherwise it is a keyword
                    // such as "1.0.0" handled above, or junk like "12abc" which we split leniently.
                    return t;
                }
                self.keyword()
            }
            b'/' => {
                let start = p + 1;
                let mut q = start;
                let mut escaped = false;
                while q < d.len() && is_regular(d[q]) {
                    escaped |= d[q] == b'#';
                    q += 1;
                }
                self.pos = q;
                Tok::Name { start, end: q, escaped }
            }
            b'(' => self.literal_string(arena),
            b'<' => {
                if d.get(p + 1) == Some(&b'<') {
                    self.pos = p + 2;
                    Tok::DictOpen
                } else {
                    self.hex_string(arena)
                }
            }
            b'>' => {
                if d.get(p + 1) == Some(&b'>') {
                    self.pos = p + 2;
                    Tok::DictClose
                } else {
                    // Stray '>' : skip it.
                    self.pos = p + 1;
                    self.next(arena)
                }
            }
            b'[' => {
                self.pos = p + 1;
                Tok::ArrOpen
            }
            b']' => {
                self.pos = p + 1;
                Tok::ArrClose
            }
            b'{' => {
                self.pos = p + 1;
                Tok::BraceOpen
            }
            b'}' => {
                self.pos = p + 1;
                Tok::BraceClose
            }
            b')' => {
                // Unbalanced ')': skip.
                self.pos = p + 1;
                self.next(arena)
            }
            _ => self.keyword(),
        }
    }

    #[inline]
    fn keyword(&mut self) -> Tok {
        let d = self.data;
        let start = self.pos;
        let mut q = start;
        while q < d.len() && is_regular(d[q]) {
            q += 1;
        }
        if q == start {
            // Should not happen (delimiters are handled by the caller), but never stall.
            q = start + 1;
        }
        self.pos = q;
        Tok::Keyword { start, end: q }
    }

    fn literal_string(&mut self, arena: &mut Vec<u8>) -> Tok {
        let d = self.data;
        let mut p = self.pos + 1;
        let start = arena.len();
        let mut depth = 1u32;
        while p < d.len() {
            let c = d[p];
            p += 1;
            match c {
                b'(' => {
                    depth += 1;
                    arena.push(c);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    arena.push(c);
                }
                b'\\' => {
                    if p >= d.len() {
                        break;
                    }
                    let e = d[p];
                    p += 1;
                    match e {
                        b'n' => arena.push(b'\n'),
                        b'r' => arena.push(b'\r'),
                        b't' => arena.push(b'\t'),
                        b'b' => arena.push(8),
                        b'f' => arena.push(12),
                        b'0'..=b'7' => {
                            let mut v = (e - b'0') as u32;
                            for _ in 0..2 {
                                if p < d.len() && (b'0'..=b'7').contains(&d[p]) {
                                    v = v * 8 + (d[p] - b'0') as u32;
                                    p += 1;
                                } else {
                                    break;
                                }
                            }
                            arena.push(v as u8);
                        }
                        b'\r' => {
                            if p < d.len() && d[p] == b'\n' {
                                p += 1;
                            }
                        }
                        b'\n' => {}
                        _ => arena.push(e),
                    }
                }
                b'\r' => {
                    // An end-of-line inside a string reads as a single LF.
                    if p < d.len() && d[p] == b'\n' {
                        p += 1;
                    }
                    arena.push(b'\n');
                }
                _ => arena.push(c),
            }
        }
        self.pos = p;
        Tok::Str { start, end: arena.len() }
    }

    fn hex_string(&mut self, arena: &mut Vec<u8>) -> Tok {
        let d = self.data;
        let mut p = self.pos + 1;
        let start = arena.len();
        let mut hi: Option<u8> = None;
        while p < d.len() {
            let c = d[p];
            p += 1;
            if c == b'>' {
                break;
            }
            if let Some(v) = hex_val(c) {
                match hi.take() {
                    None => hi = Some(v),
                    Some(h) => arena.push(h << 4 | v),
                }
            }
        }
        if let Some(h) = hi {
            arena.push(h << 4);
        }
        self.pos = p;
        Tok::Str { start, end: arena.len() }
    }

    /// Decodes `#xx` escapes of a raw name.
    pub fn decode_name(raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(raw.len());
        let mut i = 0;
        while i < raw.len() {
            if raw[i] == b'#' && i + 2 < raw.len() + 0 {
                if let (Some(h), Some(l)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2])) {
                    out.push(h << 4 | l);
                    i += 3;
                    continue;
                }
            }
            out.push(raw[i]);
            i += 1;
        }
        out
    }

    #[inline]
    pub fn name_of(&self, start: usize, end: usize, escaped: bool) -> Name {
        let raw = &self.data[start..end];
        if escaped { Name(Arc::from(Self::decode_name(raw))) } else { Name(Arc::from(raw)) }
    }
}

/// Maximum nesting of arrays/dictionaries; deeper content parses as `Null`.
pub const MAX_NESTING: u32 = 128;

/// Recursive-descent object parser on top of the lexer.
pub struct Parser<'a> {
    pub lex: Lexer<'a>,
    arena: Vec<u8>,
    /// Total container elements parsed, to bound hostile inputs.
    budget: usize,
}

impl<'a> Parser<'a> {
    pub fn new(data: &'a [u8], pos: usize) -> Parser<'a> {
        Parser { lex: Lexer::at(data, pos), arena: Vec::new(), budget: 50_000_000 }
    }

    #[inline]
    pub fn pos(&self) -> usize {
        self.lex.pos
    }

    pub fn next_tok(&mut self) -> Tok {
        self.arena.clear();
        self.lex.next(&mut self.arena)
    }

    pub fn keyword_bytes(&self, t: Tok) -> &'a [u8] {
        match t {
            Tok::Keyword { start, end } => &self.lex.data[start..end],
            _ => &[],
        }
    }

    /// Parses one object. Returns `None` at end of data or on a token that cannot start an object
    /// (a keyword such as `endobj`, a closing bracket); the offending token is left unconsumed.
    pub fn object(&mut self) -> Option<Object> {
        self.object_depth(0)
    }

    fn object_depth(&mut self, depth: u32) -> Option<Object> {
        let save = self.lex.pos;
        let t = self.next_tok();
        self.from_tok(t, save, depth)
    }

    fn from_tok(&mut self, t: Tok, tok_start: usize, depth: u32) -> Option<Object> {
        match t {
            Tok::Eof => None,
            Tok::Int(i) => {
                // Lookahead for "num gen R".
                if (0..=i64::from(u32::MAX)).contains(&i) {
                    let after = self.lex.pos;
                    let mut la = self.lex.clone();
                    let mut scratch = Vec::new();
                    if let Tok::Int(g) = la.next(&mut scratch) {
                        if (0..=65535).contains(&g) {
                            if let Tok::Keyword { start, end } = la.next(&mut scratch) {
                                if &self.lex.data[start..end] == b"R" {
                                    self.lex.pos = la.pos;
                                    return Some(Object::Ref(ObjRef { num: i as u32, generation: g as u16 }));
                                }
                            }
                        }
                    }
                    self.lex.pos = after;
                }
                Some(Object::Int(i))
            }
            Tok::Real(r) => Some(Object::Real(r)),
            Tok::Name { start, end, escaped } => Some(Object::Name(self.lex.name_of(start, end, escaped))),
            Tok::Str { start, end } => Some(Object::Str(Arc::from(&self.arena[start..end]))),
            Tok::ArrOpen => {
                let mut items = Vec::new();
                if depth >= MAX_NESTING {
                    self.skip_container(Tok::ArrClose);
                    return Some(Object::Null);
                }
                loop {
                    let save = self.lex.pos;
                    let t = self.next_tok();
                    match t {
                        Tok::ArrClose | Tok::Eof => break,
                        Tok::DictClose => continue,
                        Tok::Keyword { start, end } => {
                            let kw = &self.lex.data[start..end];
                            match kw {
                                b"true" => items.push(Object::Bool(true)),
                                b"false" => items.push(Object::Bool(false)),
                                b"null" => items.push(Object::Null),
                                b"endobj" | b"endstream" | b"obj" | b"stream" => {
                                    // Unterminated array: stop before the keyword.
                                    self.lex.pos = save;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        _ => {
                            let after = self.lex.pos;
                            if let Some(o) = self.from_tok(t, save, depth + 1) {
                                items.push(o);
                            } else if self.lex.pos < after {
                                // A stray delimiter: step over it, or the loop would read it again.
                                self.lex.pos = after;
                            }
                        }
                    }
                    if self.budget == 0 {
                        break;
                    }
                    self.budget -= 1;
                }
                Some(Object::Array(Arc::new(items)))
            }
            Tok::DictOpen => {
                if depth >= MAX_NESTING {
                    self.skip_container(Tok::DictClose);
                    return Some(Object::Null);
                }
                let mut entries: Vec<(Name, Object)> = Vec::new();
                loop {
                    let save = self.lex.pos;
                    let t = self.next_tok();
                    match t {
                        Tok::DictClose | Tok::Eof => break,
                        Tok::Name { start, end, escaped } => {
                            let key = self.lex.name_of(start, end, escaped);
                            let vsave = self.lex.pos;
                            let vt = self.next_tok();
                            match vt {
                                Tok::DictClose | Tok::Eof => {
                                    entries.push((key, Object::Null));
                                    break;
                                }
                                Tok::Name { .. } => {
                                    // Could be a name value, or a missing value followed by the next key.
                                    // The spec says values are mandatory, so take it as the value.
                                    let v = self.from_tok(vt, vsave, depth + 1).unwrap_or(Object::Null);
                                    entries.push((key, v));
                                }
                                Tok::Keyword { start, end } => {
                                    let kw = &self.lex.data[start..end];
                                    match kw {
                                        b"true" => entries.push((key, Object::Bool(true))),
                                        b"false" => entries.push((key, Object::Bool(false))),
                                        b"null" => entries.push((key, Object::Null)),
                                        b"endobj" | b"endstream" | b"obj" | b"stream" => {
                                            self.lex.pos = vsave;
                                            break;
                                        }
                                        _ => entries.push((key, Object::Null)),
                                    }
                                }
                                _ => {
                                    let after = self.lex.pos;
                                    let v = self.from_tok(vt, vsave, depth + 1);
                                    if v.is_none() && self.lex.pos < after {
                                        self.lex.pos = after;
                                    }
                                    entries.push((key, v.unwrap_or(Object::Null)));
                                }
                            }
                        }
                        Tok::Keyword { start, end } => {
                            let kw = &self.lex.data[start..end];
                            if matches!(kw, b"endobj" | b"endstream" | b"obj" | b"stream") {
                                self.lex.pos = save;
                                break;
                            }
                        }
                        _ => {
                            // Junk where a key should be: consume a whole object and go on.
                            let after = self.lex.pos;
                            if self.from_tok(t, save, depth + 1).is_none() && self.lex.pos < after {
                                self.lex.pos = after;
                            }
                        }
                    }
                    if self.budget == 0 {
                        break;
                    }
                    self.budget -= 1;
                }
                Some(Object::Dict(Arc::new(Dict::from_entries(entries))))
            }
            Tok::Keyword { start, end } => {
                let kw = &self.lex.data[start..end];
                match kw {
                    b"true" => Some(Object::Bool(true)),
                    b"false" => Some(Object::Bool(false)),
                    b"null" => Some(Object::Null),
                    _ => {
                        self.lex.pos = tok_start;
                        None
                    }
                }
            }
            Tok::ArrClose | Tok::DictClose | Tok::BraceOpen | Tok::BraceClose => {
                self.lex.pos = tok_start;
                None
            }
        }
    }

    /// Skips tokens until the matching close of an already opened container.
    fn skip_container(&mut self, close: Tok) {
        let mut depth = 1u32;
        loop {
            let t = self.next_tok();
            match t {
                Tok::Eof => break,
                Tok::ArrOpen | Tok::DictOpen => depth += 1,
                Tok::ArrClose | Tok::DictClose => {
                    depth -= 1;
                    if depth == 0 {
                        let _ = close;
                        break;
                    }
                }
                _ => {}
            }
        }
    }
}

/// Parses a standalone object from a byte slice.
pub fn parse_object(data: &[u8]) -> Option<Object> {
    Parser::new(data, 0).object()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(s: &str) -> Object {
        parse_object(s.as_bytes()).unwrap()
    }

    #[test]
    fn numbers() {
        assert_eq!(obj("42").as_int(), Some(42));
        assert_eq!(obj("-17").as_int(), Some(-17));
        assert_eq!(obj("+3").as_int(), Some(3));
        assert!(matches!(obj("4."), Object::Real(v) if v == 4.0));
        assert!(matches!(obj(".5"), Object::Real(v) if v == 0.5));
        assert!(matches!(obj("-.002"), Object::Real(v) if v == -0.002));
        assert!(matches!(obj("0.1"), Object::Real(v) if v == 0.1));
        assert!(matches!(obj("123456.789"), Object::Real(v) if v == 123456.789));
        assert!(matches!(obj("1.50000"), Object::Real(v) if v == 1.5));
        assert!(matches!(obj("--5"), Object::Int(-5)));
        assert!(matches!(obj("000012"), Object::Int(12)));
        assert!(matches!(obj("0.000001"), Object::Real(v) if v == 0.000001));
        assert!(matches!(obj("99999999999999999999"), Object::Real(v) if (v - 1e20).abs() < 1e6));
        assert!(matches!(obj("1e3"), Object::Real(v) if v == 1000.0));
    }

    #[test]
    fn containers() {
        let o = obj("<< /A 1 /B [1 2 0 R (x\\051) <4142>] /C << /D /E#20F >> /A 2 >>");
        let d = o.as_dict().unwrap();
        assert_eq!(d.get_int(b"A"), Some(2));
        let b = d.get(b"B").unwrap().as_array().unwrap();
        assert_eq!(b.len(), 4);
        assert_eq!(b[1].as_ref(), Some(ObjRef { num: 2, generation: 0 }));
        assert_eq!(b[2].as_str(), Some(&b"x)"[..]));
        assert_eq!(b[3].as_str(), Some(&b"AB"[..]));
        let c = d.get(b"C").unwrap().as_dict().unwrap();
        assert_eq!(c.get_name(b"D"), Some(&b"E F"[..]));
    }

    #[test]
    fn hostile() {
        // Deep nesting does not overflow the stack.
        let deep = "[".repeat(100_000);
        let _ = parse_object(deep.as_bytes());
        let deep = "<</A".repeat(100_000);
        let _ = parse_object(deep.as_bytes());
        assert!(parse_object(b"").is_none());
        assert!(parse_object(b"endobj").is_none());
        let _ = parse_object(b"(unterminated \\");
        let _ = parse_object(b"<4");
        let _ = parse_object(b"[ 1 2 R 3 0 R");
        let _ = parse_object(b"<< /A >>");
        let _ = parse_object(b"+");
        let _ = parse_object(b"-.");
    }
}
