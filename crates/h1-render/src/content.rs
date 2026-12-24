//! Content stream tokenizer.
//!
//! Operands are pushed on a stack until an operator keyword turns up.
//! Numbers, which make up nearly all of a content stream, take a fast path
//! of their own; names, strings, arrays and dictionaries go through the
//! general object parser.

use h1_core::lexer::{Parser, is_delim, is_ws};
use h1_core::object::{Dict, Object};

/// Operands beyond this are dropped from the bottom of the stack: no
/// operator takes more, and hostile streams may never use an operator.
const MAX_OPERANDS: usize = 4096;

pub struct ContentLexer<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

static POW10: [f64; 20] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19,
];

impl<'a> ContentLexer<'a> {
    pub fn new(data: &'a [u8]) -> ContentLexer<'a> {
        ContentLexer { data, pos: 0 }
    }

    #[inline]
    fn skip_ws(&mut self) {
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

    /// Parses a number starting at `self.pos` (which holds a digit, sign or
    /// dot). Always advances past the whole token.
    #[inline]
    fn number(&mut self) -> Object {
        let d = self.data;
        let mut p = self.pos;
        let mut neg = false;
        while p < d.len() && (d[p] == b'-' || d[p] == b'+') {
            if d[p] == b'-' {
                neg = !neg;
            }
            p += 1;
        }
        let mut int: u64 = 0;
        let mut digits = 0u32;
        let mut overflow = 0i32;
        while p < d.len() && d[p].is_ascii_digit() {
            if digits < 18 {
                int = int * 10 + (d[p] - b'0') as u64;
                digits += 1;
            } else {
                overflow += 1;
            }
            p += 1;
        }
        let mut real = false;
        let mut frac_digits = 0usize;
        if p < d.len() && d[p] == b'.' {
            real = true;
            p += 1;
            while p < d.len() && d[p].is_ascii_digit() {
                if digits < 18 {
                    int = int * 10 + (d[p] - b'0') as u64;
                    digits += 1;
                    frac_digits += 1;
                }
                p += 1;
            }
        }
        // Whatever is glued to the number ("1.5.3", "12abc", "3-4") is dropped.
        while p < d.len() && !is_ws(d[p]) && !is_delim(d[p]) {
            p += 1;
        }
        self.pos = p;
        if !real && overflow == 0 {
            let v = int as i64;
            return Object::Int(if neg { -v } else { v });
        }
        let mut v = int as f64;
        if frac_digits > 0 {
            v /= POW10[frac_digits];
        }
        // Zero times a power of ten that is infinite would be no number.
        if overflow > 0 && int > 0 {
            v *= 10f64.powi(overflow);
        }
        Object::Real(if neg { -v } else { v })
    }

    /// Reads operands onto `stack` until an operator; returns its keyword,
    /// or `None` at the end of the data.
    pub fn next_op(&mut self, stack: &mut Vec<Object>) -> Option<&'a [u8]> {
        let d = self.data;
        loop {
            self.skip_ws();
            if self.pos >= d.len() {
                return None;
            }
            let c = d[self.pos];
            match c {
                b'0'..=b'9' | b'-' | b'+' | b'.' => {
                    let n = self.number();
                    stack.push(n);
                }
                b'/' | b'(' | b'<' | b'[' => {
                    let mut p = Parser::new(d, self.pos);
                    let o = p.object();
                    let np = p.pos();
                    // Always make progress, whatever the parser thought.
                    self.pos = if np > self.pos { np } else { self.pos + 1 };
                    if let Some(o) = o {
                        stack.push(o);
                    }
                }
                b')' | b'>' | b']' | b'{' | b'}' => {
                    self.pos += 1;
                }
                _ => {
                    let start = self.pos;
                    let mut p = start;
                    while p < d.len() && !is_ws(d[p]) && !is_delim(d[p]) {
                        p += 1;
                    }
                    if p == start {
                        self.pos += 1;
                        continue;
                    }
                    self.pos = p;
                    let kw = &d[start..p];
                    match kw {
                        b"true" => stack.push(Object::Bool(true)),
                        b"false" => stack.push(Object::Bool(false)),
                        b"null" => stack.push(Object::Null),
                        _ => return Some(kw),
                    }
                }
            }
            if stack.len() > MAX_OPERANDS {
                stack.drain(0..MAX_OPERANDS / 2);
            }
        }
    }

    /// After `BI`: reads the inline image dictionary up to and including `ID`.
    pub fn inline_dict(&mut self) -> Dict {
        let d = self.data;
        let mut entries = Vec::new();
        loop {
            self.skip_ws();
            if self.pos >= d.len() {
                break;
            }
            if d[self.pos] == b'/' {
                let mut p = Parser::new(d, self.pos);
                let key = p.object();
                let np = p.pos();
                self.pos = if np > self.pos { np } else { self.pos + 1 };
                self.skip_ws();
                if self.pos >= d.len() {
                    break;
                }
                let c = d[self.pos];
                let val = if c.is_ascii_digit() || c == b'-' || c == b'+' || c == b'.' {
                    Some(self.number())
                } else if matches!(c, b'/' | b'(' | b'<' | b'[') {
                    let mut p = Parser::new(d, self.pos);
                    let v = p.object();
                    let np = p.pos();
                    self.pos = if np > self.pos { np } else { self.pos + 1 };
                    v
                } else {
                    let start = self.pos;
                    while self.pos < d.len() && !is_ws(d[self.pos]) && !is_delim(d[self.pos]) {
                        self.pos += 1;
                    }
                    match &d[start..self.pos] {
                        b"true" => Some(Object::Bool(true)),
                        b"false" => Some(Object::Bool(false)),
                        b"ID" => {
                            // A key without a value right before the data.
                            self.pos = start;
                            None
                        }
                        _ => Some(Object::Null),
                    }
                };
                if let (Some(Object::Name(k)), Some(v)) = (key, val) {
                    entries.push((k, v));
                }
            } else {
                let start = self.pos;
                while self.pos < d.len() && !is_ws(d[self.pos]) && !is_delim(d[self.pos]) {
                    self.pos += 1;
                }
                if &d[start..self.pos] == b"ID" {
                    // One white-space character separates ID from the data.
                    if self.pos < d.len() && is_ws(d[self.pos]) {
                        if d[self.pos] == b'\r' && self.pos + 1 < d.len() && d[self.pos + 1] == b'\n' {
                            self.pos += 1;
                        }
                        self.pos += 1;
                    }
                    break;
                }
                if self.pos == start {
                    self.pos += 1;
                }
            }
            if entries.len() > 256 {
                break;
            }
        }
        Dict::from_entries(entries)
    }

    /// The inline image data, from the current position to its `EI`.
    /// `exact` is the data length when it can be known (unfiltered images).
    pub fn inline_data(&mut self, exact: Option<usize>) -> &'a [u8] {
        let d = self.data;
        let start = self.pos.min(d.len());
        if let Some(n) = exact {
            let end = start.saturating_add(n);
            if end <= d.len() {
                // Accept the computed length when an EI follows closely.
                let mut p = end;
                while p < d.len() && p < end + 8 && is_ws(d[p]) {
                    p += 1;
                }
                if p + 1 < d.len() && d[p] == b'E' && d[p + 1] == b'I' {
                    self.pos = p + 2;
                    return &d[start..end];
                }
            }
        }
        let mut p = start;
        while p + 1 < d.len() {
            if d[p] == b'E' && d[p + 1] == b'I' && (p == start || is_ws(d[p - 1])) && (p + 2 >= d.len() || is_ws(d[p + 2]) || is_delim(d[p + 2])) {
                // What follows must look like content, not like more binary data.
                let tail = &d[p + 2..(p + 2 + 24).min(d.len())];
                if tail.iter().all(|&b| b == b'\n' || b == b'\r' || b == b'\t' || (32..127).contains(&b)) {
                    let mut end = p;
                    if end > start && is_ws(d[end - 1]) {
                        end -= 1;
                    }
                    self.pos = p + 2;
                    return &d[start..end];
                }
            }
            p += 1;
        }
        self.pos = d.len();
        &d[start..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(src: &[u8]) -> Vec<(Vec<Object>, Vec<u8>)> {
        let mut lx = ContentLexer::new(src);
        let mut out = Vec::new();
        let mut st = Vec::new();
        while let Some(op) = lx.next_op(&mut st) {
            out.push((std::mem::take(&mut st), op.to_vec()));
        }
        out
    }

    #[test]
    fn numbers_and_operators() {
        let r = ops(b"1 0 0 -1.5 .25 +3 cm % c\n/F1 12 Tf (a\\)b) Tj [1 2] 0 d 5.e re--3 w 1.2.3 w");
        assert_eq!(r[0].1, b"cm");
        let n: Vec<f64> = r[0].0.iter().map(|o| o.as_num().unwrap()).collect();
        assert_eq!(n, vec![1.0, 0.0, 0.0, -1.5, 0.25, 3.0]);
        assert_eq!(r[1].1, b"Tf");
        assert_eq!(r[1].0[0].as_name().unwrap(), b"F1");
        assert_eq!(r[2].0[0].as_str().unwrap(), b"a)b");
        assert_eq!(r[3].1, b"d");
        assert_eq!(r[3].0[0].as_array().unwrap().len(), 2);
        assert_eq!(r[4].1, b"re--3");
        assert_eq!(r[5].1, b"w");
        assert_eq!(r[6].0[0].as_num().unwrap(), 1.2);
    }

    #[test]
    fn inline_image() {
        let src = b"q BI /W 2 /H 1 /BPC 8 /CS /G ID \x01\x02 EI Q";
        let mut lx = ContentLexer::new(src);
        let mut st = Vec::new();
        assert_eq!(lx.next_op(&mut st).unwrap(), b"q");
        assert_eq!(lx.next_op(&mut st).unwrap(), b"BI");
        let d = lx.inline_dict();
        assert_eq!(d.get_int(b"W"), Some(2));
        assert_eq!(d.get_name(b"CS"), Some(&b"G"[..]));
        assert_eq!(lx.inline_data(Some(2)), b"\x01\x02");
        assert_eq!(lx.next_op(&mut st).unwrap(), b"Q");
    }
}
