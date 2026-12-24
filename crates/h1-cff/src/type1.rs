//! PostScript Type 1 font parser (PFB, PFA, and raw PDF `/FontFile` streams).

use std::collections::HashMap;

use crate::tables::standard_encoding_name;
use crate::type1_cs;
use crate::{Error, GlyphMetrics, OutlineSink};

const DEFAULT_FONT_MATRIX: [f32; 6] = [0.001, 0.0, 0.0, 0.001, 0.0, 0.0];
const EEXEC_KEY: u16 = 55665;
const CIPHER_C1: u16 = 52845;
const CIPHER_C2: u16 = 22719;

/// Parsed PostScript Type 1 font.
///
/// Supports PFB (0x80 segment headers), PFA (ASCII hex eexec), and raw PDF `/FontFile`
/// streams (cleartext + binary/hex eexec + optional trailer). `Type1Font` is `Send + Sync`.
pub struct Type1Font {
    font_matrix: [f32; 6],
    encoding: Type1Encoding,
    pub(crate) len_iv: i32,
    pub(crate) eexec_data: Vec<u8>,
    pub(crate) subrs: HashMap<u32, (usize, usize)>,
    pub(crate) charstrings: HashMap<String, (usize, usize)>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Type1Font>();
};

enum Type1Encoding {
    Standard,
    Custom(Box<[Option<String>; 256]>),
}

#[inline]
fn is_ps_whitespace(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

#[inline]
fn is_ps_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn decrypt_t1(ciphertext: &[u8], initial_key: u16, skip: usize) -> Vec<u8> {
    if ciphertext.len() <= skip {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(ciphertext.len() - skip);
    let mut r = initial_key;
    for (i, &c) in ciphertext.iter().enumerate() {
        let plain = c ^ ((r >> 8) as u8);
        r = (c as u16)
            .wrapping_add(r)
            .wrapping_mul(CIPHER_C1)
            .wrapping_add(CIPHER_C2);
        if i >= skip {
            out.push(plain);
        }
    }
    out
}

fn decrypt_eexec_hex(hex_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(hex_bytes.len() / 2);
    let mut r = EEXEC_KEY;
    let mut high: Option<u8> = None;
    let mut count = 0usize;

    for &b in hex_bytes {
        if is_ps_whitespace(b) {
            continue;
        }
        let Some(nib) = hex_nibble(b) else {
            break;
        };
        if let Some(hi) = high.take() {
            let c = (hi << 4) | nib;
            let plain = c ^ ((r >> 8) as u8);
            r = (c as u16)
                .wrapping_add(r)
                .wrapping_mul(CIPHER_C1)
                .wrapping_add(CIPHER_C2);
            if count >= 4 {
                out.push(plain);
            }
            count += 1;
        } else {
            high = Some(nib);
        }
    }
    out
}

fn looks_like_hex_eexec(slice: &[u8]) -> bool {
    // Per Adobe Type 1 Black Book Section 7.2: in binary eexec, at least one of the first 4 bytes
    // must NOT be an ASCII hex digit or whitespace. Check the first 8 non-whitespace bytes.
    let mut hex_count = 0usize;
    for &b in slice.iter().take(64) {
        if is_ps_whitespace(b) {
            continue;
        }
        if hex_nibble(b).is_some() {
            hex_count += 1;
            if hex_count >= 8 {
                return true;
            }
        } else {
            return false;
        }
    }
    hex_count >= 8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    LiteralName(&'a [u8]),
    Ident(&'a [u8]),
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    String,
    HexString,
}

struct PsScanner<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> PsScanner<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn skip_ws_and_comments(&mut self) {
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            if is_ps_whitespace(b) {
                self.pos += 1;
            } else if b == b'%' {
                self.pos += 1;
                while self.pos < self.data.len()
                    && self.data[self.pos] != b'\n'
                    && self.data[self.pos] != b'\r'
                {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn next_token(&mut self) -> Option<Token<'a>> {
        self.skip_ws_and_comments();
        let &b = self.data.get(self.pos)?;
        match b {
            b'[' => {
                self.pos += 1;
                Some(Token::LBracket)
            }
            b']' => {
                self.pos += 1;
                Some(Token::RBracket)
            }
            b'{' => {
                self.pos += 1;
                Some(Token::LBrace)
            }
            b'}' => {
                self.pos += 1;
                Some(Token::RBrace)
            }
            b'(' => {
                self.pos += 1;
                let mut depth = 1usize;
                while self.pos < self.data.len() && depth > 0 {
                    match self.data[self.pos] {
                        b'\\' => {
                            self.pos = self.pos.saturating_add(2).min(self.data.len());
                        }
                        b'(' => {
                            depth += 1;
                            self.pos += 1;
                        }
                        b')' => {
                            depth -= 1;
                            self.pos += 1;
                        }
                        _ => self.pos += 1,
                    }
                }
                Some(Token::String)
            }
            b'<' => {
                self.pos += 1;
                if self.data.get(self.pos) == Some(&b'<') {
                    self.pos += 1;
                    return Some(Token::Ident(b"<<"));
                }
                while self.pos < self.data.len() && self.data[self.pos] != b'>' {
                    self.pos += 1;
                }
                if self.pos < self.data.len() {
                    self.pos += 1;
                }
                Some(Token::HexString)
            }
            b'>' => {
                self.pos += 1;
                if self.data.get(self.pos) == Some(&b'>') {
                    self.pos += 1;
                    return Some(Token::Ident(b">>"));
                }
                Some(Token::Ident(b">"))
            }
            b')' => {
                self.pos += 1;
                Some(Token::Ident(b")"))
            }
            b'/' => {
                self.pos += 1;
                let start = self.pos;
                while self.pos < self.data.len() {
                    let ch = self.data[self.pos];
                    if is_ps_whitespace(ch) || is_ps_delimiter(ch) {
                        break;
                    }
                    self.pos += 1;
                }
                Some(Token::LiteralName(&self.data[start..self.pos]))
            }
            _ => {
                let start = self.pos;
                while self.pos < self.data.len() {
                    let ch = self.data[self.pos];
                    if is_ps_whitespace(ch) || is_ps_delimiter(ch) {
                        break;
                    }
                    self.pos += 1;
                }
                Some(Token::Ident(&self.data[start..self.pos]))
            }
        }
    }

    /// Consumes the single terminating whitespace byte after an `RD` / `-|` / `readstring`
    /// token and returns the byte range of the following `len` raw binary bytes.
    fn read_binary(&mut self, len: usize) -> Option<(usize, usize)> {
        if let Some(&b) = self.data.get(self.pos)
            && is_ps_whitespace(b)
        {
            self.pos += 1;
        }
        let start = self.pos;
        let end = start.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        self.pos = end;
        Some((start, end))
    }
}

fn parse_ps_int(bytes: &[u8]) -> Option<i64> {
    std::str::from_utf8(bytes).ok()?.parse::<i64>().ok()
}

fn parse_ps_f32(bytes: &[u8]) -> Option<f32> {
    let v = std::str::from_utf8(bytes).ok()?.parse::<f64>().ok()?;
    if v.is_finite() {
        let f = v as f32;
        if f.is_finite() {
            return Some(f);
        }
    }
    None
}

struct CleartextInfo {
    font_matrix: [f32; 6],
    encoding: Type1Encoding,
    eexec_end: Option<usize>,
}

fn parse_cleartext(data: &[u8]) -> Result<CleartextInfo, Error> {
    let mut font_matrix = DEFAULT_FONT_MATRIX;
    let mut encoding = Type1Encoding::Standard;
    let mut eexec_end = None;
    let mut scanner = PsScanner::new(data);

    while let Some(tok) = scanner.next_token() {
        match tok {
            Token::Ident(b"eexec") => {
                eexec_end = Some(scanner.pos);
                break;
            }
            Token::LiteralName(b"FontType") => {
                if let Some(Token::Ident(num)) = scanner.next_token()
                    && let Some(ft) = parse_ps_int(num)
                    && ft != 1
                {
                    return Err(Error::UnsupportedFeature("non-Type 1 FontType"));
                }
            }
            Token::LiteralName(b"WeightVector" | b"Blend") => {
                return Err(Error::UnsupportedFeature("Multiple Master Type 1 font"));
            }
            Token::LiteralName(b"FontMatrix") => {
                if let Some(open) = scanner.next_token()
                    && matches!(open, Token::LBracket | Token::LBrace)
                {
                    let mut vals = [0.0f32; 6];
                    let mut count = 0usize;
                    while let Some(t) = scanner.next_token() {
                        match t {
                            Token::RBracket | Token::RBrace => break,
                            Token::Ident(num) => {
                                if count < 6
                                    && let Some(f) = parse_ps_f32(num)
                                {
                                    vals[count] = f;
                                    count += 1;
                                }
                            }
                            _ => {}
                        }
                    }
                    if count == 6 {
                        font_matrix = vals;
                    }
                }
            }
            Token::LiteralName(b"Encoding") => {
                if let Some(next) = scanner.next_token() {
                    match next {
                        Token::Ident(b"StandardEncoding") => {
                            encoding = Type1Encoding::Standard;
                        }
                        Token::LBracket => {
                            let mut arr: Box<[Option<String>; 256]> =
                                Box::new(std::array::from_fn(|_| None));
                            let mut idx = 0usize;
                            while let Some(t) = scanner.next_token() {
                                match t {
                                    Token::RBracket => break,
                                    Token::LiteralName(name) if idx < 256 => {
                                        if name != b".notdef" {
                                            arr[idx] =
                                                Some(String::from_utf8_lossy(name).into_owned());
                                        }
                                        idx += 1;
                                    }
                                    _ => {}
                                }
                            }
                            encoding = Type1Encoding::Custom(arr);
                        }
                        _ => {
                            // Typical `256 array 0 1 255 {1 index exch /.notdef put} for dup N /name put ... readonly def`
                            let mut arr: Box<[Option<String>; 256]> =
                                Box::new(std::array::from_fn(|_| None));
                            let mut brace_depth = 0usize;
                            while let Some(t) = scanner.next_token() {
                                match t {
                                    Token::LBrace => brace_depth += 1,
                                    Token::RBrace => brace_depth = brace_depth.saturating_sub(1),
                                    Token::Ident(b"def" | b"readonly") if brace_depth == 0 => {
                                        break;
                                    }
                                    Token::Ident(b"eexec") if brace_depth == 0 => {
                                        eexec_end = Some(scanner.pos);
                                        break;
                                    }
                                    Token::Ident(b"dup") if brace_depth == 0 => {
                                        let code_tok = scanner.next_token();
                                        let name_tok = scanner.next_token();
                                        if let (
                                            Some(Token::Ident(code_b)),
                                            Some(Token::LiteralName(name_b)),
                                        ) = (code_tok, name_tok)
                                            && let Some(code) = parse_ps_int(code_b)
                                            && (0..=255).contains(&code)
                                        {
                                            if name_b == b".notdef" {
                                                arr[code as usize] = None;
                                            } else {
                                                arr[code as usize] = Some(
                                                    String::from_utf8_lossy(name_b).into_owned(),
                                                );
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            encoding = Type1Encoding::Custom(arr);
                            if eexec_end.is_some() {
                                break;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Ok(CleartextInfo {
        font_matrix,
        encoding,
        eexec_end,
    })
}

fn read_rd_binary(scanner: &mut PsScanner<'_>, len: usize) -> Option<(usize, usize)> {
    let rd_tok = scanner.next_token()?;
    if let Token::Ident(b"string") = rd_tok {
        // Inline `string currentfile exch readstring` form
        for _ in 0..8 {
            match scanner.next_token()? {
                Token::Ident(b"readstring") => break,
                _ => continue,
            }
        }
    }
    scanner.read_binary(len)
}

struct EexecParsed {
    len_iv: i32,
    subrs: HashMap<u32, (usize, usize)>,
    charstrings: HashMap<String, (usize, usize)>,
}

fn parse_eexec_body(eexec_data: &[u8]) -> Result<EexecParsed, Error> {
    let mut len_iv: i32 = 4;
    let mut subrs: HashMap<u32, (usize, usize)> = HashMap::new();
    let mut charstrings: HashMap<String, (usize, usize)> = HashMap::new();
    let mut scanner = PsScanner::new(eexec_data);
    let mut pending: Option<Token<'_>> = None;

    while let Some(tok) = pending.take().or_else(|| scanner.next_token()) {
        match tok {
            Token::LiteralName(b"WeightVector" | b"Blend") => {
                return Err(Error::UnsupportedFeature("Multiple Master Type 1 font"));
            }
            Token::LiteralName(b"lenIV") => {
                if let Some(Token::Ident(num)) = scanner.next_token()
                    && let Some(v) = parse_ps_int(num)
                {
                    len_iv = v.clamp(-1, 1024) as i32;
                }
            }
            Token::LiteralName(b"Subrs") => {
                // Skip `<count> array`
                let mut found_array = false;
                for _ in 0..8 {
                    match scanner.next_token() {
                        Some(Token::Ident(b"array")) => {
                            found_array = true;
                            break;
                        }
                        Some(t @ Token::LiteralName(_)) => {
                            pending = Some(t);
                            break;
                        }
                        None => break,
                        _ => {}
                    }
                }
                if !found_array {
                    continue;
                }
                while let Some(t) = scanner.next_token() {
                    match t {
                        Token::Ident(b"dup") => {
                            let idx_tok = scanner.next_token();
                            let len_tok = scanner.next_token();
                            if let (Some(Token::Ident(idx_b)), Some(Token::Ident(len_b))) =
                                (idx_tok, len_tok)
                                && let (Some(idx), Some(len)) =
                                    (parse_ps_int(idx_b), parse_ps_int(len_b))
                                && let (Ok(idx_u32), Ok(len_usize)) =
                                    (u32::try_from(idx), usize::try_from(len))
                            {
                                let Some(range) = read_rd_binary(&mut scanner, len_usize) else {
                                    break;
                                };
                                // "Hires" fonts define the array twice (high
                                // resolution first, then a stub version for
                                // old devices): the first definition wins.
                                subrs.entry(idx_u32).or_insert(range);
                            }
                        }
                        Token::Ident(b"ND" | b"|-" | b"def" | b"closefile") => break,
                        t @ Token::LiteralName(_) => {
                            pending = Some(t);
                            break;
                        }
                        _ => {}
                    }
                }
            }
            Token::LiteralName(b"CharStrings") => {
                // Skip `<count> dict dup begin`
                let mut found_begin = false;
                for _ in 0..16 {
                    match scanner.next_token() {
                        Some(Token::Ident(b"begin")) => {
                            found_begin = true;
                            break;
                        }
                        None => break,
                        _ => {}
                    }
                }
                if !found_begin {
                    continue;
                }
                while let Some(t) = scanner.next_token() {
                    match t {
                        Token::LiteralName(name_bytes) => {
                            let Some(Token::Ident(len_b)) = scanner.next_token() else {
                                break;
                            };
                            let Some(len) = parse_ps_int(len_b).and_then(|v| usize::try_from(v).ok())
                            else {
                                continue;
                            };
                            let Some(range) = read_rd_binary(&mut scanner, len) else {
                                break;
                            };
                            let name = String::from_utf8_lossy(name_bytes).into_owned();
                            charstrings.insert(name, range);
                        }
                        Token::Ident(b"end" | b"closefile") => break,
                        _ => {}
                    }
                }
            }
            Token::Ident(b"closefile") if !charstrings.is_empty() => break,
            _ => {}
        }
    }

    Ok(EexecParsed {
        len_iv,
        subrs,
        charstrings,
    })
}

fn unpack_pfb(data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut ascii_pre = Vec::new();
    let mut binary = Vec::new();
    let mut seen_binary = false;
    let mut pos = 0usize;

    while pos < data.len() {
        if data[pos] != 0x80 {
            break;
        }
        let Some(&seg_type) = data.get(pos + 1) else {
            break;
        };
        if seg_type == 3 {
            break;
        }
        if seg_type != 1 && seg_type != 2 {
            break;
        }
        let Some(len_bytes) = data.get(pos + 2..pos + 6) else {
            break;
        };
        let seg_len = u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]])
            as usize;
        let start = pos + 6;
        if start > data.len() {
            break;
        }
        let end = start.saturating_add(seg_len).min(data.len());
        let chunk = &data[start..end];
        if seg_type == 1 {
            if !seen_binary {
                ascii_pre.extend_from_slice(chunk);
            }
        } else {
            seen_binary = true;
            binary.extend_from_slice(chunk);
        }
        pos = end;
    }

    (ascii_pre, binary)
}

fn try_decrypt_and_parse(raw_eexec: &[u8], force_binary: bool) -> Result<Option<(Vec<u8>, EexecParsed)>, Error> {
    if raw_eexec.len() <= 4 {
        return Ok(None);
    }
    let hex_first = !force_binary && looks_like_hex_eexec(raw_eexec);
    let first_buf = if hex_first {
        decrypt_eexec_hex(raw_eexec)
    } else {
        decrypt_t1(raw_eexec, EEXEC_KEY, 4)
    };
    let parsed = parse_eexec_body(&first_buf)?;
    if !parsed.charstrings.is_empty() {
        return Ok(Some((first_buf, parsed)));
    }

    // Fallback to the opposite mode (e.g. rare binary eexec whose first bytes look like hex,
    // or ASCII hex inside a PFB binary segment).
    let second_buf = if hex_first {
        decrypt_t1(raw_eexec, EEXEC_KEY, 4)
    } else {
        decrypt_eexec_hex(raw_eexec)
    };
    let parsed2 = parse_eexec_body(&second_buf)?;
    if !parsed2.charstrings.is_empty() {
        return Ok(Some((second_buf, parsed2)));
    }

    Ok(None)
}

impl Type1Font {
    /// Parses a Type 1 font from PFB, PFA, or a raw PDF `/FontFile` stream.
    ///
    /// `length1` and `length2` are the optional PDF `/Length1` and `/Length2` hints.
    pub fn parse(
        data: &[u8],
        length1: Option<usize>,
        length2: Option<usize>,
    ) -> Result<Type1Font, Error> {
        if data.len() < 8 {
            return Err(Error::UnexpectedEof);
        }

        // Case 1: PFB container (`0x80` followed by segment type 1/2/3).
        if data[0] == 0x80 && matches!(data[1], 1..=3) {
            let (ascii_pre, binary) = unpack_pfb(data);
            if !binary.is_empty() {
                let clear = parse_cleartext(&ascii_pre)?;
                if let Some((eexec_data, parsed)) = try_decrypt_and_parse(&binary, true)? {
                    return Ok(Type1Font {
                        font_matrix: clear.font_matrix,
                        encoding: clear.encoding,
                        len_iv: parsed.len_iv,
                        eexec_data,
                        subrs: parsed.subrs,
                        charstrings: parsed.charstrings,
                    });
                }
                return Err(Error::InvalidFormat("failed to parse PFB eexec section"));
            }
            // PFB containing only ASCII segments (PFA wrapped in PFB)
            return Self::parse_raw(&ascii_pre, None, None);
        }

        // Case 2: PFA or raw PDF `/FontFile` stream
        Self::parse_raw(data, length1, length2)
    }

    fn parse_raw(
        data: &[u8],
        length1: Option<usize>,
        length2: Option<usize>,
    ) -> Result<Type1Font, Error> {
        let clear = parse_cleartext(data)?;

        let Some(eexec_end) = clear.eexec_end else {
            // Unencrypted Type 1 font? Try parsing CharStrings directly in cleartext.
            let parsed = parse_eexec_body(data)?;
            if !parsed.charstrings.is_empty() {
                return Ok(Type1Font {
                    font_matrix: clear.font_matrix,
                    encoding: clear.encoding,
                    len_iv: parsed.len_iv,
                    eexec_data: data.to_vec(),
                    subrs: parsed.subrs,
                    charstrings: parsed.charstrings,
                });
            }
            return Err(Error::InvalidFormat("missing eexec operator"));
        };

        // Compute candidate starting offsets for the encrypted stream after `eexec`.
        let mut starts = Vec::with_capacity(4);
        if let Some(l1) = length1
            && l1 >= eexec_end
            && l1 <= data.len()
            && l1 - eexec_end <= 16
            && data[eexec_end..l1].iter().all(|&b| is_ps_whitespace(b))
        {
            starts.push(l1);
        }

        // Default PostScript single separator (`\r\n` or single whitespace byte)
        let default_start = if data.get(eexec_end..eexec_end + 2) == Some(b"\r\n") {
            eexec_end + 2
        } else if data.get(eexec_end).is_some_and(|&b| is_ps_whitespace(b)) {
            eexec_end + 1
        } else {
            eexec_end
        };
        if !starts.contains(&default_start) {
            starts.push(default_start);
        }

        // Sloppy PDF fallback: skip up to 4 extra whitespace bytes after `eexec`
        let mut ws_pos = default_start;
        for _ in 0..4 {
            if let Some(&b) = data.get(ws_pos)
                && is_ps_whitespace(b)
            {
                ws_pos += 1;
                if !starts.contains(&ws_pos) {
                    starts.push(ws_pos);
                }
            } else {
                break;
            }
        }

        for start in starts {
            if start >= data.len() {
                continue;
            }
            // Try bounded by `length2` first when provided and in range, then full tail.
            if let Some(l2) = length2
                && l2 > 4
                && let Some(end) = start.checked_add(l2)
                && end < data.len()
                && let Some((eexec_data, parsed)) = try_decrypt_and_parse(&data[start..end], false)?
            {
                return Ok(Type1Font {
                    font_matrix: clear.font_matrix,
                    encoding: clear.encoding,
                    len_iv: parsed.len_iv,
                    eexec_data,
                    subrs: parsed.subrs,
                    charstrings: parsed.charstrings,
                });
            }

            if let Some((eexec_data, parsed)) = try_decrypt_and_parse(&data[start..], false)? {
                return Ok(Type1Font {
                    font_matrix: clear.font_matrix,
                    encoding: clear.encoding,
                    len_iv: parsed.len_iv,
                    eexec_data,
                    subrs: parsed.subrs,
                    charstrings: parsed.charstrings,
                });
            }
        }

        Err(Error::InvalidFormat("no CharStrings found in Type 1 eexec"))
    }

    /// Font's `/FontMatrix` (defaults to `[0.001, 0, 0, 0.001, 0, 0]`).
    pub fn font_matrix(&self) -> [f32; 6] {
        self.font_matrix
    }

    /// All glyph names defined in `/CharStrings`.
    pub fn glyph_names(&self) -> Vec<String> {
        self.charstrings.keys().cloned().collect()
    }

    /// Built-in `/Encoding`: returns the glyph name for `code` (or `None` if unencoded / `.notdef`).
    pub fn encoding_name(&self, code: u8) -> Option<&str> {
        match &self.encoding {
            Type1Encoding::Standard => standard_encoding_name(code),
            Type1Encoding::Custom(arr) => arr[code as usize].as_deref(),
        }
    }

    /// Returns `true` if `/CharStrings` defines a glyph with `name`.
    pub fn has_glyph(&self, name: &str) -> bool {
        self.charstrings.contains_key(name)
    }

    /// Executes the Type 1 charstring for `name`, emitting its outline in glyph space (y-up)
    /// into `sink`.
    pub fn outline(&self, name: &str, sink: &mut dyn OutlineSink) -> Result<GlyphMetrics, Error> {
        if !self.charstrings.contains_key(name) {
            return Err(Error::GlyphNotFound);
        }
        type1_cs::eval_glyph(self, name, sink)
    }
}
