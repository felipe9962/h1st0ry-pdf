//! Document layer: cross-reference data, object loading, object streams, stream decoding,
//! damaged-file recovery and the page tree.
//!
//! Everything is lazy. Cross-reference sections are indexed in place (the classic table straight
//! from the file, xref streams from their decoded bytes), objects are parsed on demand and the page
//! tree is walked iteratively without materialising it, so documents with millions of objects or a
//! page tree a million levels deep open instantly and never recurse.

use crate::error::{Error, Result};
use crate::filters::{self, PredictorParams};
use crate::geom::Rect;
use crate::inflate;
use crate::lexer::{Lexer, Parser, Tok, is_ws};
use crate::object::{Dict, Name, ObjRef, Object, Stream, StreamData};
use crate::sys::FileData;
use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

// ---------------------------------------------------------------------------------------------
// Small utilities
// ---------------------------------------------------------------------------------------------

/// Hasher for small integer keys.
#[derive(Default, Clone, Copy)]
pub struct IntHasher(u64);
impl Hasher for IntHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    fn write_u32(&mut self, v: u32) {
        self.0 = (v as u64 ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(0xff51_afd7_ed55_8ccd);
        self.0 ^= self.0 >> 32;
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = (v ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(0xff51_afd7_ed55_8ccd);
        self.0 ^= self.0 >> 32;
    }
    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }
}
pub type IntMap<K, V> = HashMap<K, V, BuildHasherDefault<IntHasher>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// First occurrence of `needle` in `hay`.
pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = 0;
    while i <= last {
        match hay[i..=last].iter().position(|&b| b == first) {
            None => return None,
            Some(p) => {
                i += p;
                if &hay[i..i + needle.len()] == needle {
                    return Some(i);
                }
                i += 1;
            }
        }
    }
    None
}

/// Last occurrence of `needle` in `hay`.
pub fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let mut i = hay.len() - needle.len();
    loop {
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

// ---------------------------------------------------------------------------------------------
// Cross-reference data
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XEntry {
    Free,
    /// Byte offset from the start of the PDF header.
    Offset(usize),
    InStream {
        stm: u32,
        idx: u32,
    },
}

enum Section {
    /// 20-byte entries read straight from the file.
    Classic { first: u32, count: u32, pos: usize },
    /// Rows of a decoded cross-reference stream.
    Stream { first: u32, count: u32, w: [usize; 3], data: Arc<Vec<u8>>, off: usize },
    Table { first: u32, entries: Vec<XEntry> },
}

#[inline]
fn be(bytes: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in bytes {
        v = v << 8 | b as u64;
    }
    v
}

impl Section {
    fn range(&self) -> (u32, u32) {
        match self {
            Section::Classic { first, count, .. } | Section::Stream { first, count, .. } => (*first, *count),
            Section::Table { first, entries } => (*first, entries.len() as u32),
        }
    }

    #[inline]
    fn get(&self, num: u32, file: &[u8]) -> XEntry {
        match self {
            Section::Classic { first, count, pos } => {
                if num < *first || num - *first >= *count {
                    return XEntry::Free;
                }
                let p = *pos + (num - *first) as usize * 20;
                let Some(e) = file.get(p..p + 18) else { return XEntry::Free };
                if e[17] != b'n' {
                    return XEntry::Free;
                }
                let mut off = 0usize;
                for &c in &e[..10] {
                    if !c.is_ascii_digit() {
                        return XEntry::Free;
                    }
                    off = off * 10 + (c - b'0') as usize;
                }
                if off == 0 { XEntry::Free } else { XEntry::Offset(off) }
            }
            Section::Stream { first, count, w, data, off } => {
                if num < *first || num - *first >= *count {
                    return XEntry::Free;
                }
                let rl = w[0] + w[1] + w[2];
                let p = *off + (num - *first) as usize * rl;
                let Some(row) = data.get(p..p + rl) else { return XEntry::Free };
                let t = if w[0] == 0 { 1 } else { be(&row[..w[0]]) };
                let f2 = be(&row[w[0]..w[0] + w[1]]);
                let f3 = be(&row[w[0] + w[1]..]);
                match t {
                    1 if f2 != 0 => XEntry::Offset(f2 as usize),
                    2 => XEntry::InStream { stm: f2 as u32, idx: f3 as u32 },
                    _ => XEntry::Free,
                }
            }
            Section::Table { first, entries } => {
                if num < *first {
                    return XEntry::Free;
                }
                entries.get((num - *first) as usize).copied().unwrap_or(XEntry::Free)
            }
        }
    }
}

#[derive(Default)]
struct Xref {
    /// Newest first.
    sections: Vec<Section>,
    /// The entries of all of them, once there were too many to look through and too few for the
    /// numbers they go up to.
    sparse: Option<IntMap<u32, XEntry>>,
    /// One past the largest object number described.
    size: u32,
    /// How many entries there are.
    total: usize,
    /// Bytes the cross-reference streams decode to, which are kept.
    decoded: usize,
}

/// Sections from which they are made into one.
const MANY_SECTIONS: usize = 24;
/// The most entries that are held apart from the file, and the most sections that are looked through
/// when there are more.
const MAX_ENTRIES: usize = 1 << 25;
const MAX_SECTIONS: usize = 1024;

impl Xref {
    /// Makes many small sections into one table where newer entries win. Returns false if there is too
    /// much of everything for that.
    fn flatten(&mut self, file: &[u8]) -> bool {
        for s in &self.sections {
            let (first, count) = s.range();
            self.size = self.size.max(first.saturating_add(count));
            self.total = self.total.saturating_add(count as usize);
        }
        if self.sections.len() <= MANY_SECTIONS {
            return true;
        }
        if self.total > MAX_ENTRIES {
            return self.sections.len() <= MAX_SECTIONS;
        }
        // Numbers may be anything: a table with a place for each is not always at hand.
        let size = self.size as usize;
        if size <= (2 * self.total + (1 << 16)).min(MAX_ENTRIES) {
            let mut entries = vec![XEntry::Free; size];
            self.each(file, |n, e| entries[n as usize] = e);
            self.sections = vec![Section::Table { first: 0, entries }];
        } else {
            let mut entries = IntMap::default();
            self.each(file, |n, e| {
                entries.insert(n, e);
            });
            self.sections.clear();
            self.sparse = Some(entries);
        }
        true
    }

    /// Gives every entry in use to `f`, those of older sections first.
    fn each(&self, file: &[u8], mut f: impl FnMut(u32, XEntry)) {
        for s in self.sections.iter().rev() {
            let (first, count) = s.range();
            for n in first..first.saturating_add(count) {
                let e = s.get(n, file);
                if e != XEntry::Free {
                    f(n, e);
                }
            }
        }
        for (&n, &e) in self.sparse.iter().flatten() {
            f(n, e);
        }
    }

    #[inline]
    fn get(&self, num: u32, file: &[u8]) -> XEntry {
        if let Some(t) = &self.sparse {
            return t.get(&num).copied().unwrap_or(XEntry::Free);
        }
        for s in &self.sections {
            let e = s.get(num, file);
            if e != XEntry::Free {
                return e;
            }
        }
        XEntry::Free
    }
}

/// Result of a whole-file scan when the cross-reference data is missing or wrong.
struct Repair {
    top: IntMap<u32, usize>,
    in_stm: IntMap<u32, (u32, u32)>,
    trailer: Dict,
    size: u32,
}

// ---------------------------------------------------------------------------------------------
// Encryption
// ---------------------------------------------------------------------------------------------

pub struct Crypt {
    dec: h1_crypt::Decryptor,
    encrypt_metadata: bool,
    /// Object number of the encryption dictionary (its strings are never encrypted).
    dict_num: u32,
}

// ---------------------------------------------------------------------------------------------
// Object streams
// ---------------------------------------------------------------------------------------------

pub struct ObjStm {
    data: Vec<u8>,
    first: usize,
    /// (object number, offset relative to `first`).
    index: Vec<(u32, u32)>,
}

impl ObjStm {
    fn parse(data: Vec<u8>, n: usize, first: usize) -> ObjStm {
        let first = first.min(data.len());
        let mut index = Vec::with_capacity(n.min(data.len() / 2 + 1));
        let mut lex = Lexer::new(&data[..first]);
        let mut arena = Vec::new();
        for _ in 0..n {
            let (Tok::Int(num), Tok::Int(off)) = (lex.next(&mut arena), lex.next(&mut arena)) else { break };
            if num < 0 || off < 0 || num > u32::MAX as i64 || off > u32::MAX as i64 {
                break;
            }
            index.push((num as u32, off as u32));
        }
        ObjStm { data, first, index }
    }

    /// Start of the object `num` (expected at position `idx`) inside `data`.
    fn locate(&self, num: u32, idx: u32) -> Option<usize> {
        let e = match self.index.get(idx as usize) {
            Some(e) if e.0 == num => *e,
            _ => *self.index.iter().find(|e| e.0 == num)?,
        };
        let p = self.first + e.1 as usize;
        if p < self.data.len() { Some(p) } else { None }
    }
}

/// Raw bytes of an object body (positioned right after `obj`, or at the object inside its stream).
pub(crate) enum Raw<'a> {
    File(&'a [u8], usize),
    Stm(Arc<ObjStm>, usize),
}

impl Raw<'_> {
    #[inline]
    fn bytes(&self) -> (&[u8], usize) {
        match self {
            Raw::File(d, p) => (d, *p),
            Raw::Stm(s, p) => (&s.data, *p),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Indirect object parsing
// ---------------------------------------------------------------------------------------------

fn skip_stream_eol(data: &[u8], mut s: usize) -> usize {
    // Tolerate blanks between the keyword and the end of line.
    let mut t = s;
    while t < data.len() && (data[t] == b' ' || data[t] == b'\t') {
        t += 1;
    }
    if t < data.len() && (data[t] == b'\r' || data[t] == b'\n') {
        s = t;
    }
    if s < data.len() && data[s] == b'\r' {
        s += 1;
        if s < data.len() && data[s] == b'\n' {
            s += 1;
        }
    } else if s < data.len() && data[s] == b'\n' {
        s += 1;
    }
    s
}

fn ends_stream_at(data: &[u8], mut p: usize) -> bool {
    let limit = (p + 64).min(data.len());
    while p < limit && is_ws(data[p]) {
        p += 1;
    }
    data[p.min(data.len())..].starts_with(b"endstream") || data[p.min(data.len())..].starts_with(b"endobj")
}

/// Bounds what is read of objects that have no end. A string that is never closed takes the rest of
/// the file, and a file may hold hundreds of thousands of them: once they have cost many times the
/// size of the file, each one is given only a few bytes more.
struct Meter {
    /// Bytes read so far of objects that went on to the end of the data.
    spent: AtomicUsize,
}

impl Meter {
    const FREE: usize = 16 << 20;
    const LEAST: usize = 1024;

    const fn new() -> Meter {
        Meter { spent: AtomicUsize::new(0) }
    }

    /// As much of `data` as an object at `pos` may take.
    fn view<'a>(&self, data: &'a [u8], pos: usize) -> &'a [u8] {
        let spent = self.spent.load(Ordering::Relaxed);
        if spent == 0 {
            return data;
        }
        let left = (Meter::FREE + 4 * data.len()).saturating_sub(spent).max(Meter::LEAST);
        &data[..pos.saturating_add(left).min(data.len())]
    }

    /// Takes note of an object at `pos` whose reading ended at `end` of what [`Meter::view`] gave.
    #[inline]
    fn note(&self, view: &[u8], pos: usize, end: usize) {
        if end >= view.len() {
            self.spent.fetch_add(end.saturating_sub(pos), Ordering::Relaxed);
        }
    }
}

/// Parses `num gen obj ... [stream]` at `pos`. `resolve_len` supplies indirect /Length values.
fn parse_indirect(
    data: &[u8],
    meter: &Meter,
    pos: usize,
    expect: Option<u32>,
    resolve_len: &dyn Fn(ObjRef) -> Option<i64>,
) -> Option<(ObjRef, Object)> {
    if pos >= data.len() {
        return None;
    }
    let view = meter.view(data, pos);
    let mut p = Parser::new(view, pos);
    let Tok::Int(n) = p.next_tok() else { return None };
    let Tok::Int(g) = p.next_tok() else { return None };
    let t = p.next_tok();
    if p.keyword_bytes(t) != b"obj" {
        return None;
    }
    if n < 0 || n > u32::MAX as i64 {
        return None;
    }
    if let Some(e) = expect {
        if e as i64 != n {
            return None;
        }
    }
    let id = ObjRef { num: n as u32, generation: g.clamp(0, 65535) as u16 };
    let obj = p.object().unwrap_or(Object::Null);
    meter.note(view, pos, p.pos());
    if let Object::Dict(d) = &obj {
        let save = p.pos();
        let t = p.next_tok();
        if p.keyword_bytes(t) == b"stream" {
            let s = skip_stream_eol(data, p.pos());
            let len = match d.get(b"Length") {
                Some(Object::Ref(r)) => resolve_len(*r),
                Some(o) => o.as_int(),
                None => None,
            };
            let mut end = None;
            if let Some(l) = len {
                if l >= 0 && (l as u64) <= (data.len() - s) as u64 && ends_stream_at(data, s + l as usize) {
                    end = Some(s + l as usize);
                }
            }
            let end = end.unwrap_or_else(|| {
                let view = meter.view(data, s);
                let rest = view.get(s..).unwrap_or_default();
                let mut e = match find(rest, b"endstream").or_else(|| find(rest, b"endobj")) {
                    Some(q) => s + q,
                    None => {
                        meter.note(view, s, view.len());
                        view.len().max(s)
                    }
                };
                // One end-of-line before the keyword belongs to the syntax, not to the data.
                if e > s && data[e - 1] == b'\n' {
                    e -= 1;
                }
                if e > s && data[e - 1] == b'\r' {
                    e -= 1;
                }
                e
            });
            let st = Stream { dict: (**d).clone(), data: StreamData::File { offset: s, len: end - s }, id };
            return Some((id, Object::Stream(Arc::new(st))));
        }
        p.lex.pos = save;
    }
    Some((id, obj))
}

// ---------------------------------------------------------------------------------------------
// Stream decoding (independent of the document so that recovery can use it)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFilter {
    Dct,
    CcittFax,
    Jbig2,
    Jpx,
}

pub struct Decoded<'a> {
    pub data: Cow<'a, [u8]>,
    /// Set when decoding stopped in front of an image codec; holds its parameters.
    pub image: Option<(ImageFilter, Option<Arc<Dict>>)>,
    /// False when some filter reported damaged or truncated data.
    pub ok: bool,
}

struct Ctx<'a> {
    file: &'a [u8],
    crypt: Option<&'a Crypt>,
    resolve: &'a dyn Fn(&Object) -> Object,
}

fn as_dict_arc(o: &Object) -> Option<Arc<Dict>> {
    match o {
        Object::Dict(d) => Some(d.clone()),
        Object::Stream(s) => Some(Arc::new(s.dict.clone())),
        _ => None,
    }
}

impl Ctx<'_> {
    fn filters(&self, dict: &Dict) -> Vec<(Name, Option<Arc<Dict>>)> {
        let f = match dict.get(b"Filter").or_else(|| dict.get(b"F")) {
            Some(o) => (self.resolve)(o),
            None => return Vec::new(),
        };
        let p = match dict.get(b"DecodeParms").or_else(|| dict.get(b"DP")) {
            Some(o) => (self.resolve)(o),
            None => Object::Null,
        };
        let mut out = Vec::new();
        match &f {
            Object::Name(n) => {
                let parms = match &p {
                    Object::Array(a) => a.first().map(|o| (self.resolve)(o)).and_then(|o| as_dict_arc(&o)),
                    other => as_dict_arc(other),
                };
                out.push((n.clone(), parms));
            }
            Object::Array(a) => {
                for (i, fo) in a.iter().enumerate().take(32) {
                    if let Object::Name(n) = (self.resolve)(fo) {
                        let parms = match &p {
                            Object::Array(pa) => pa.get(i).map(|o| (self.resolve)(o)).and_then(|o| as_dict_arc(&o)),
                            // A lone dictionary next to a one-element filter array is common.
                            other if a.len() == 1 => as_dict_arc(other),
                            _ => None,
                        };
                        out.push((n, parms));
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn int(&self, d: &Dict, key: &[u8], default: i64) -> i64 {
        d.get(key).map(|o| (self.resolve)(o)).and_then(|o| o.as_int()).unwrap_or(default)
    }

    fn predictor(&self, parms: &Option<Arc<Dict>>) -> PredictorParams {
        let Some(d) = parms else { return PredictorParams::default() };
        PredictorParams {
            predictor: self.int(d, b"Predictor", 1).clamp(0, 255) as u32,
            colors: self.int(d, b"Colors", 1).clamp(0, 1 << 16) as u32,
            bpc: self.int(d, b"BitsPerComponent", 8).clamp(0, 64) as u32,
            columns: self.int(d, b"Columns", 1).clamp(0, u32::MAX as i64) as u32,
        }
    }

    /// Raw bytes of a stream with encryption removed.
    fn raw<'b>(&'b self, s: &'b Stream) -> Cow<'b, [u8]> {
        let raw: &[u8] = match &s.data {
            StreamData::File { offset, len } => {
                let a = (*offset).min(self.file.len());
                let b = (a + *len).min(self.file.len());
                &self.file[a..b]
            }
            StreamData::Owned(v) => return Cow::Borrowed(&v[..]),
        };
        let Some(c) = self.crypt else { return Cow::Borrowed(raw) };
        if s.id.num == 0 || s.dict.get(b"Type").is_some_and(|t| t.is_name(b"XRef")) {
            return Cow::Borrowed(raw);
        }
        if !c.encrypt_metadata && s.dict.get(b"Type").is_some_and(|t| t.is_name(b"Metadata")) {
            return Cow::Borrowed(raw);
        }
        // An explicit /Crypt filter naming /Identity leaves the stream in the clear.
        for (n, parms) in self.filters(&s.dict) {
            if n.as_bytes() == b"Crypt" {
                let name = parms.as_ref().and_then(|d| d.get_name(b"Name").map(|n| n.to_vec()));
                if name.is_none() || name.as_deref() == Some(b"Identity") {
                    return Cow::Borrowed(raw);
                }
            }
        }
        Cow::Owned(c.dec.decrypt_stream(s.id.num, s.id.generation, raw))
    }

    /// What a Brotli stream may copy from before its own bytes: the stream at /D of its parameters.
    fn brotli_prefix(&self, parms: &Option<Arc<Dict>>, max: usize, depth: usize) -> Vec<u8> {
        let Some(d) = parms.as_ref().and_then(|p| p.get(b"D")) else { return Vec::new() };
        match (self.resolve)(d) {
            // A dictionary may be compressed with one of its own, and that is as far as it goes.
            Object::Stream(s) if depth < 2 => self.decode_at(&s, depth + 1, max).data.into_owned(),
            _ => Vec::new(),
        }
    }

    fn brotli(&self, data: &[u8], parms: &Option<Arc<Dict>>, max: usize, depth: usize) -> (Vec<u8>, bool) {
        let prefix = self.brotli_prefix(parms, max, depth);
        let out = h1_brotli::decode_with_prefix(data, &prefix, max);
        (out.bytes, out.complete)
    }

    fn decode<'b>(&'b self, s: &'b Stream) -> Decoded<'b> {
        self.decode_at(s, 0, filters::MAX_DECODED)
    }

    fn decode_max<'b>(&'b self, s: &'b Stream, max: usize) -> Decoded<'b> {
        self.decode_at(s, 0, max)
    }

    fn decode_at<'b>(&'b self, s: &'b Stream, depth: usize, max: usize) -> Decoded<'b> {
        self.decode_some(s, depth, max, usize::MAX)
    }

    /// The stream with the first `upto` of its filters undone.
    fn decode_some<'b>(&'b self, s: &'b Stream, depth: usize, max: usize, upto: usize) -> Decoded<'b> {
        let mut data = self.raw(s);
        let mut ok = true;
        // What all the filters may give between them: one after another, each could give as much as
        // the last is allowed, and a chain of them would take that many times as long.
        let mut left = filters::MAX_DECODED;
        for (name, parms) in self.filters(&s.dict).into_iter().take(upto) {
            let n = name.as_bytes();
            let image = match n {
                b"DCTDecode" | b"DCT" => Some(ImageFilter::Dct),
                b"CCITTFaxDecode" | b"CCF" => Some(ImageFilter::CcittFax),
                b"JBIG2Decode" => Some(ImageFilter::Jbig2),
                b"JPXDecode" => Some(ImageFilter::Jpx),
                _ => None,
            };
            if let Some(f) = image {
                return Decoded { data, image: Some((f, parms)), ok };
            }
            let mut capped = false;
            let most = max.min(left);
            let out: Vec<u8> = match n {
                b"FlateDecode" | b"Fl" => {
                    let (v, good) = inflate::inflate(&data, true, 0, most);
                    ok &= good;
                    capped = !good && v.len() >= most;
                    filters::unpredict(v, &self.predictor(&parms))
                }
                b"LZWDecode" | b"LZW" => {
                    let early = parms.as_ref().map(|d| self.int(d, b"EarlyChange", 1) != 0).unwrap_or(true);
                    let v = filters::lzw(&data, early, most);
                    capped = v.len() >= most;
                    filters::unpredict(v, &self.predictor(&parms))
                }
                b"BrotliDecode" | b"Br" => {
                    let (v, good) = self.brotli(&data, &parms, most, depth);
                    ok &= good;
                    capped = !good && v.len() >= most;
                    filters::unpredict(v, &self.predictor(&parms))
                }
                b"ASCII85Decode" | b"A85" => filters::ascii85(&data),
                b"ASCIIHexDecode" | b"AHx" => filters::ascii_hex(&data),
                b"RunLengthDecode" | b"RL" => {
                    let v = filters::run_length(&data, most);
                    if v.len() >= most {
                        ok = false;
                        capped = true;
                    }
                    v
                }
                b"Crypt" => continue,
                _ => {
                    ok = false;
                    continue;
                }
            };
            left = left.saturating_sub(out.len());
            data = Cow::Owned(out);
            if capped {
                break;
            }
        }
        Decoded { data, image: None, ok }
    }
}

// ---------------------------------------------------------------------------------------------
// Page tree
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct PageInfo {
    pub index: usize,
    pub id: ObjRef,
    pub dict: Arc<Dict>,
    /// Resolved resource dictionary (own or inherited).
    pub resources: Option<Arc<Dict>>,
    pub media_box: Rect,
    pub crop_box: Rect,
    /// Clockwise rotation: 0, 90, 180 or 270.
    pub rotate: i32,
    pub user_unit: f64,
}

#[derive(Clone, Default)]
struct Attrs {
    media_box: Option<Object>,
    crop_box: Option<Object>,
    rotate: Option<Object>,
    resources: Option<Object>,
}

#[derive(Clone, Copy)]
struct Frame {
    num: u32,
    first: u64,
    count: u64,
}

#[derive(Default)]
struct Walk {
    /// The nodes from the root to the last page looked for.
    stack: Vec<Frame>,
    /// Those same nodes.
    on_path: IntMap<u32, ()>,
    /// (depth of the defining node in `stack`, attributes in effect from there on).
    attrs: Vec<(usize, Attrs)>,
    kids_cache: IntMap<u32, Arc<Vec<u32>>>,
}

impl Walk {
    /// Goes down to a node; says `false` if the path goes through it already.
    fn push(&mut self, f: Frame) -> bool {
        self.stack.push(f);
        self.on_path.insert(f.num, ()).is_none()
    }

    fn pop(&mut self) {
        if let Some(f) = self.stack.pop() {
            self.on_path.remove(&f.num);
        }
    }

    fn clear(&mut self) {
        self.stack.clear();
        self.on_path.clear();
    }
}

const K_KIDS: usize = 0;
const K_COUNT: usize = 1;
const K_TYPE: usize = 2;
const K_MEDIABOX: usize = 3;
const K_CROPBOX: usize = 4;
const K_ROTATE: usize = 5;
const K_RESOURCES: usize = 6;
const NODE_KEYS: [&[u8]; 7] = [b"Kids", b"Count", b"Type", b"MediaBox", b"CropBox", b"Rotate", b"Resources"];
const ABSENT: usize = usize::MAX;

/// Skips one value (scalar, reference, array or dictionary).
fn skip_value(lex: &mut Lexer<'_>, arena: &mut Vec<u8>) {
    arena.clear();
    match lex.next(arena) {
        Tok::ArrOpen | Tok::DictOpen => {
            let mut depth = 1u32;
            while depth > 0 {
                arena.clear();
                match lex.next(arena) {
                    Tok::ArrOpen | Tok::DictOpen => depth += 1,
                    Tok::ArrClose | Tok::DictClose => depth -= 1,
                    Tok::Eof => return,
                    _ => {}
                }
            }
        }
        Tok::Int(_) => {
            let save = lex.pos;
            if let Tok::Int(_) = lex.next(arena) {
                if let Tok::Keyword { start, end } = lex.next(arena) {
                    if &lex.data[start..end] == b"R" {
                        return;
                    }
                }
            }
            lex.pos = save;
        }
        _ => {}
    }
}

/// Finds the value positions of `keys` in the dictionary at `pos` without building objects. Returns
/// where it ends, if there is a dictionary.
fn scan_dict(bytes: &[u8], pos: usize, keys: &[&[u8]], out: &mut [usize]) -> Option<usize> {
    out.fill(ABSENT);
    let mut lex = Lexer::at(bytes, pos);
    let mut arena = Vec::new();
    if lex.next(&mut arena) != Tok::DictOpen {
        return None;
    }
    loop {
        arena.clear();
        match lex.next(&mut arena) {
            Tok::Name { start, end, escaped } => {
                let raw = &bytes[start..end];
                let decoded;
                let key: &[u8] = if escaped {
                    decoded = Lexer::decode_name(raw);
                    &decoded
                } else {
                    raw
                };
                for (i, k) in keys.iter().enumerate() {
                    if *k == key {
                        lex.skip_ws();
                        out[i] = lex.pos;
                        break;
                    }
                }
                skip_value(&mut lex, &mut arena);
            }
            Tok::DictClose | Tok::Eof => return Some(lex.pos),
            Tok::Keyword { start, end } => {
                if matches!(&bytes[start..end], b"endobj" | b"stream" | b"obj") {
                    return Some(lex.pos);
                }
            }
            _ => {}
        }
    }
}

struct NodeScan<'a> {
    raw: Raw<'a>,
    v: [usize; 7],
}

impl NodeScan<'_> {
    fn value(&self, k: usize) -> Option<Object> {
        if self.v[k] == ABSENT {
            return None;
        }
        let (bytes, _) = self.raw.bytes();
        Parser::new(bytes, self.v[k]).object()
    }
    fn is_node(&self) -> bool {
        self.v[K_KIDS] != ABSENT || self.value(K_TYPE).is_some_and(|t| t.is_name(b"Pages"))
    }
}

// ---------------------------------------------------------------------------------------------
// Document
// ---------------------------------------------------------------------------------------------

const CACHE_SHARDS: usize = 64;
const STM_CACHE_BUDGET: usize = 6 << 30;
/// Upper bound for a decoded object stream, and for all the cross-reference streams of a file.
const MAX_META_STREAM: usize = 256 << 20;

pub struct Document {
    data: FileData,
    /// Offset of the `%PDF-` header; all cross-reference offsets are relative to it.
    start: usize,
    xref: Xref,
    repair: OnceLock<Repair>,
    /// True when the regular cross-reference data was unusable from the start.
    repair_only: bool,
    trailer: Dict,
    root: Arc<Dict>,
    crypt: Option<Crypt>,
    cache: Vec<Mutex<IntMap<u32, Object>>>,
    stms: Vec<RwLock<IntMap<u32, Option<Arc<ObjStm>>>>>,
    stm_bytes: AtomicUsize,
    stms_prefetched: OnceLock<()>,
    page_count: usize,
    walk: Mutex<Walk>,
    meter: Meter,
}

impl Document {
    pub fn open(path: &std::path::Path) -> Result<Document> {
        Document::open_with_password(path, b"")
    }

    /// Opens an encrypted document. The password may be the user's or the owner's; an error for which
    /// [`Document::is_password_error`] holds means that it is neither.
    pub fn open_with_password(path: &std::path::Path, password: &[u8]) -> Result<Document> {
        Document::from_data_with_password(FileData::open(path)?, password)
    }

    pub fn from_bytes(v: Vec<u8>) -> Result<Document> {
        Document::from_bytes_with_password(v, b"")
    }

    pub fn from_bytes_with_password(v: Vec<u8>, password: &[u8]) -> Result<Document> {
        Document::from_data_with_password(FileData::from_vec(v), password)
    }

    pub fn from_data(data: FileData) -> Result<Document> {
        Document::from_data_with_password(data, b"")
    }

    pub fn from_data_with_password(data: FileData, password: &[u8]) -> Result<Document> {
        if data.len() < 8 {
            return Err(Error::new("file too short to be a PDF"));
        }
        let head = &data[..data.len().min(1024)];
        let start = find(head, b"%PDF-").unwrap_or(0);
        let mut doc = Document {
            data,
            start,
            xref: Xref::default(),
            repair: OnceLock::new(),
            repair_only: false,
            trailer: Dict::new(),
            root: Arc::new(Dict::new()),
            crypt: None,
            cache: (0..CACHE_SHARDS).map(|_| Mutex::new(IntMap::default())).collect(),
            stms: (0..CACHE_SHARDS).map(|_| RwLock::new(IntMap::default())).collect(),
            stm_bytes: AtomicUsize::new(0),
            stms_prefetched: OnceLock::new(),
            page_count: 0,
            walk: Mutex::new(Walk::default()),
            meter: Meter::new(),
        };
        let regular = doc.read_xref_chain();
        let mut good = false;
        if let Some((xref, trailer)) = regular {
            doc.xref = xref;
            doc.trailer = trailer;
            good = doc.setup_root(password).is_ok();
        }
        if !good {
            doc.xref = Xref::default();
            doc.repair_only = true;
            doc.crypt = None;
            doc.clear_caches();
            let rep = doc.build_repair();
            doc.trailer = rep.trailer.clone();
            let _ = doc.repair.set(rep);
            doc.setup_root(password)?;
        }
        doc.page_count = doc.compute_page_count();
        Ok(doc)
    }

    /// True when opening failed only because the password is missing or wrong.
    pub fn is_password_error(err: &Error) -> bool {
        err.msg.contains("incorrect PDF password")
    }

    fn clear_caches(&self) {
        for s in &self.cache {
            lock(s).clear();
        }
        for s in &self.stms {
            s.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    fn setup_root(&mut self, password: &[u8]) -> Result<()> {
        self.setup_crypt(password)?;
        let root = self.trailer.get(b"Root").cloned().unwrap_or(Object::Null);
        let root = self.resolve(&root);
        let Some(d) = as_dict_arc(&root) else { return Err(Error::new("no document catalog")) };
        if self.resolve_key(&d, b"Pages").as_dict().is_none() {
            return Err(Error::new("catalog without page tree"));
        }
        self.root = d;
        Ok(())
    }

    fn setup_crypt(&mut self, password: &[u8]) -> Result<()> {
        self.crypt = None;
        let Some(enc) = self.trailer.get(b"Encrypt").cloned() else { return Ok(()) };
        let dict_num = enc.as_ref().map(|r| r.num).unwrap_or(0);
        let enc = self.resolve(&enc);
        let Some(d) = enc.as_dict() else { return Ok(()) };
        let geti = |k: &[u8], def: i64| self.resolve_key(d, k).as_int().unwrap_or(def);
        let gets = |k: &[u8]| self.resolve_key(d, k).as_str().map(|s| s.to_vec()).unwrap_or_default();
        if let Some(f) = self.resolve_key(d, b"Filter").as_name() {
            if f != b"Standard" {
                return Err(Error::new("unsupported security handler"));
            }
        }
        let v = geti(b"V", 0) as i32;
        let r = geti(b"R", 2) as i32;
        let method_of = |key: &[u8]| -> h1_crypt::Method {
            if v < 4 {
                return h1_crypt::Method::Rc4;
            }
            let name = self.resolve_key(d, key);
            let name = name.as_name().unwrap_or(b"Identity");
            if name == b"Identity" {
                return h1_crypt::Method::Identity;
            }
            let cf = self.resolve_key(d, b"CF");
            let f = cf.as_dict().map(|c| self.resolve_key(c, name)).unwrap_or(Object::Null);
            let cfm = f.as_dict().map(|c| self.resolve_key(c, b"CFM")).unwrap_or(Object::Null);
            match cfm.as_name() {
                Some(b"V2") => h1_crypt::Method::Rc4,
                Some(b"AESV2") => h1_crypt::Method::AesV2,
                Some(b"AESV3") => h1_crypt::Method::AesV3,
                Some(b"None") => h1_crypt::Method::Identity,
                _ => {
                    if v >= 5 {
                        h1_crypt::Method::AesV3
                    } else {
                        h1_crypt::Method::Rc4
                    }
                }
            }
        };
        let id0 = match self.trailer.get(b"ID").map(|o| self.resolve(o)) {
            Some(Object::Array(a)) => a.first().map(|o| self.resolve(o)).and_then(|o| o.as_str().map(|s| s.to_vec())),
            _ => None,
        }
        .unwrap_or_default();
        let (o, u, oe, ue, perms) = (gets(b"O"), gets(b"U"), gets(b"OE"), gets(b"UE"), gets(b"Perms"));
        let encrypt_metadata = self.resolve_key(d, b"EncryptMetadata").as_bool().unwrap_or(true);
        let mut length_bits = geti(b"Length", 40) as i32;
        if v >= 4 {
            // The key length of crypt filters lives in the filter dictionary; 128 is the only V4 value.
            let cf = self.resolve_key(d, b"CF");
            let stmf = self.resolve_key(d, b"StmF");
            if let (Some(c), Some(n)) = (cf.as_dict(), stmf.as_name()) {
                if let Some(l) = self.resolve_key(c, n).as_dict().and_then(|f| self.resolve_key(f, b"Length").as_int()) {
                    length_bits = l as i32;
                } else if v == 4 {
                    length_bits = 128;
                }
            }
        }
        let params = h1_crypt::EncryptParams {
            v,
            r,
            length_bits,
            o: &o,
            u: &u,
            oe: &oe,
            ue: &ue,
            perms: &perms,
            p: geti(b"P", 0) as i32,
            encrypt_metadata,
            file_id: &id0,
            stream_method: method_of(b"StmF"),
            string_method: method_of(b"StrF"),
        };
        match h1_crypt::Decryptor::new(&params, password) {
            Ok(dec) => {
                self.crypt = Some(Crypt { dec, encrypt_metadata, dict_num });
                // Objects loaded so far were read without decryption.
                self.clear_caches();
                Ok(())
            }
            // Only embedded files are locked (their filter is /EFF): the pages are in the clear
            // and need no password.
            Err(_) if matches!((params.stream_method, params.string_method), (h1_crypt::Method::Identity, h1_crypt::Method::Identity)) => Ok(()),
            Err(e) => Err(Error::new(format!("encrypted document: {e}"))),
        }
    }

    // ----- cross-reference reading -----

    fn read_xref_chain(&self) -> Option<(Xref, Dict)> {
        let data: &[u8] = &self.data;
        let tail_from = data.len().saturating_sub(2048);
        let sx = rfind(&data[tail_from..], b"startxref")? + tail_from;
        let mut lex = Lexer::at(data, sx + 9);
        let mut arena = Vec::new();
        let Tok::Int(pos) = lex.next(&mut arena) else { return None };
        if pos < 0 {
            return None;
        }
        let mut xref = Xref::default();
        let mut trailer: Option<Dict> = None;
        let mut queue: Vec<usize> = vec![self.start.checked_add(pos as usize)?];
        let mut seen: Vec<usize> = Vec::new();
        while let Some(p) = queue.pop() {
            if seen.contains(&p) || seen.len() > 8192 {
                continue;
            }
            seen.push(p);
            let t = self.read_xref_section(p, &mut xref)?;
            // Order of consultation: this section, its hybrid stream, then older sections.
            if let Some(prev) = t.get(b"Prev").and_then(|o| o.as_int()) {
                if prev > 0 {
                    queue.push(self.start + prev as usize);
                }
            }
            if let Some(xs) = t.get(b"XRefStm").and_then(|o| o.as_int()) {
                if xs > 0 {
                    queue.push(self.start + xs as usize);
                }
            }
            match &mut trailer {
                None => trailer = Some(t),
                Some(main) => {
                    for (k, v) in t.iter() {
                        if !main.contains(k.as_bytes()) && matches!(k.as_bytes(), b"Root" | b"Encrypt" | b"ID" | b"Info") {
                            main.insert(k.as_bytes(), v.clone());
                        }
                    }
                }
            }
        }
        let trailer = trailer?;
        xref.flatten(data).then_some((xref, trailer))
    }

    /// Reads one classic table (all its subsections) or one cross-reference stream.
    fn read_xref_section(&self, pos: usize, xref: &mut Xref) -> Option<Dict> {
        let data: &[u8] = &self.data;
        if pos >= data.len() {
            return None;
        }
        let mut lex = Lexer::at(data, pos);
        let mut arena = Vec::new();
        lex.skip_ws();
        if data[lex.pos..].starts_with(b"xref") {
            lex.pos += 4;
            // Sanity limit on declared entries: every entry needs bytes in the file.
            let max_entries = data.len() / 10 + 16;
            loop {
                arena.clear();
                match lex.next(&mut arena) {
                    Tok::Int(first) => {
                        let Tok::Int(count) = lex.next(&mut arena) else { return None };
                        if first < 0 || count < 0 || first > u32::MAX as i64 || count as usize > max_entries {
                            return None;
                        }
                        lex.skip_ws();
                        let p = lex.pos;
                        let n = count as usize;
                        let fixed = |q: usize| -> bool {
                            data.get(q..q + 18).is_some_and(|e| {
                                e[..10].iter().all(|c| c.is_ascii_digit())
                                    && e[10] == b' '
                                    && e[16] == b' '
                                    && (e[17] == b'n' || e[17] == b'f')
                            })
                        };
                        let end = p + n * 20;
                        let after_ok = {
                            let mut q = end.min(data.len());
                            while q < data.len() && is_ws(data[q]) {
                                q += 1;
                            }
                            q >= data.len() || data[q].is_ascii_digit() || data[q..].starts_with(b"trailer")
                        };
                        if n == 0 {
                            continue;
                        }
                        if end <= data.len() && fixed(p) && fixed(p + (n - 1) * 20) && after_ok {
                            xref.sections.push(Section::Classic { first: first as u32, count: n as u32, pos: p });
                            lex.pos = end;
                        } else {
                            // Irregular entry layout: read token by token.
                            // There may be none of them, however many it says.
                            let mut entries = Vec::new();
                            for _ in 0..n {
                                let s2 = lex.pos;
                                let (Tok::Int(off), Tok::Int(_)) = (lex.next(&mut arena), lex.next(&mut arena)) else {
                                    lex.pos = s2;
                                    break;
                                };
                                let Tok::Keyword { start, end } = lex.next(&mut arena) else {
                                    lex.pos = s2;
                                    break;
                                };
                                match &data[start..end] {
                                    b"n" if off > 0 => entries.push(XEntry::Offset(off as usize)),
                                    b"n" | b"f" => entries.push(XEntry::Free),
                                    _ => {
                                        lex.pos = s2;
                                        break;
                                    }
                                }
                            }
                            xref.sections.push(Section::Table { first: first as u32, entries });
                        }
                    }
                    Tok::Keyword { start, end } if &data[start..end] == b"trailer" => break,
                    _ => return None,
                }
            }
            let mut p = Parser::new(data, lex.pos);
            let t = p.object()?;
            return t.as_dict().cloned();
        }
        // Cross-reference stream.
        let (_, obj) = parse_indirect(data, &self.meter, pos, None, &|_| None)?;
        let s = obj.as_stream()?.clone();
        if !s.dict.get(b"Type").is_some_and(|t| t.is_name(b"XRef")) && !s.dict.contains(b"W") {
            return None;
        }
        let ctx = Ctx { file: data, crypt: None, resolve: &|o: &Object| o.clone() };
        let left = MAX_META_STREAM - xref.decoded;
        let dec = ctx.decode_max(&s, left);
        if dec.data.len() >= left {
            return None;
        }
        let bytes = Arc::new(dec.data.into_owned());
        xref.decoded += bytes.len();
        let w: Vec<usize> = s.dict.get(b"W")?.as_array()?.iter().map(|o| o.as_int().unwrap_or(0).clamp(0, 8) as usize).collect();
        if w.len() < 3 {
            return None;
        }
        let w = [w[0], w[1], w[2]];
        let rl = w[0] + w[1] + w[2];
        if rl == 0 {
            return None;
        }
        let size = s.dict.get_int(b"Size").unwrap_or(0).clamp(0, u32::MAX as i64);
        let index: Vec<i64> = match s.dict.get(b"Index").and_then(|o| o.as_array()) {
            Some(a) => a.iter().map(|o| o.as_int().unwrap_or(0)).collect(),
            None => vec![0, size],
        };
        let mut off = 0usize;
        for pair in index.chunks(2) {
            if pair.len() < 2 || pair[0] < 0 || pair[1] <= 0 || pair[0] > u32::MAX as i64 {
                continue;
            }
            let avail = (bytes.len().saturating_sub(off)) / rl;
            let count = (pair[1] as u64).min(avail as u64) as usize;
            if count == 0 {
                break;
            }
            xref.sections.push(Section::Stream { first: pair[0] as u32, count: count as u32, w, data: bytes.clone(), off });
            off += count * rl;
        }
        Some(s.dict.clone())
    }

    // ----- recovery -----

    /// Scans the whole file for `num gen obj` and rebuilds an object index from it.
    fn build_repair(&self) -> Repair {
        let data: &[u8] = &self.data;
        let mut top: IntMap<u32, usize> = IntMap::default();
        let mut order: Vec<(u32, usize)> = Vec::new();
        let mut i = 0usize;
        while let Some(p) = find(&data[i..], b"obj") {
            let at = i + p;
            i = at + 3;
            if at < 4 || (at + 3 < data.len() && crate::lexer::is_regular(data[at + 3])) {
                continue;
            }
            // Walk backwards over "<num> <gen> ".
            let mut q = at;
            let ws0 = q;
            while q > 0 && is_ws(data[q - 1]) {
                q -= 1;
            }
            let gen_end = q;
            while q > 0 && data[q - 1].is_ascii_digit() {
                q -= 1;
            }
            if q == gen_end || gen_end - q > 5 {
                continue;
            }
            let _ = ws0;
            let ws1 = q;
            while q > 0 && is_ws(data[q - 1]) {
                q -= 1;
            }
            if q == ws1 {
                continue;
            }
            let num_end = q;
            while q > 0 && data[q - 1].is_ascii_digit() {
                q -= 1;
            }
            if q == num_end || num_end - q > 10 {
                continue;
            }
            let Ok(num) = std::str::from_utf8(&data[q..num_end]).unwrap_or("x").parse::<u32>() else { continue };
            top.insert(num, q);
            order.push((num, q));
        }
        let mut trailer = Dict::new();
        // Classic trailers, oldest first so the newest wins.
        let mut j = 0usize;
        while let Some(p) = find(&data[j..], b"trailer") {
            let at = j + p;
            j = at + 7;
            let view = self.meter.view(data, at + 7);
            let mut parser = Parser::new(view, at + 7);
            let found = parser.object();
            self.meter.note(view, at + 7, parser.pos());
            if let Some(o) = found {
                if let Some(d) = o.as_dict() {
                    for (k, v) in d.iter() {
                        trailer.insert(k.as_bytes(), v.clone());
                    }
                }
            }
        }
        // Object streams and cross-reference stream dictionaries.
        let resolve_len = |r: ObjRef| -> Option<i64> {
            let pos = *top.get(&r.num)?;
            parse_indirect(data, &self.meter, pos, Some(r.num), &|_| None)?.1.as_int()
        };
        // Streams do not overlap: read twice, as they are here, they add up to twice the file. In a
        // file where many of them go on to one same end they would add up to its square.
        let mut read = 0usize;
        let mut parse = |num: u32, pos: usize| -> Option<Object> {
            if read > Meter::FREE + 4 * data.len() {
                return None;
            }
            let (_, obj) = parse_indirect(data, &self.meter, pos, Some(num), &resolve_len)?;
            if let Some(StreamData::File { len, .. }) = obj.as_stream().map(|s| &s.data) {
                read += len;
            }
            Some(obj)
        };
        let mut in_stm: IntMap<u32, (u32, u32)> = IntMap::default();
        let mut catalog: Option<u32> = None;
        let mut encrypt_seen = trailer.contains(b"Encrypt");
        let mut stream_objs: Vec<(u32, usize)> = Vec::new();
        for &(num, pos) in &order {
            if top.get(&num) != Some(&pos) {
                continue; // superseded by a later definition
            }
            // Cheap pre-filter on the first bytes of the object.
            let window = &data[pos..(pos + 512).min(data.len())];
            let interesting = find(window, b"ObjStm").is_some() || find(window, b"XRef").is_some();
            let is_catalog = find(window, b"Catalog").is_some();
            if !interesting && !is_catalog {
                continue;
            }
            let Some(obj) = parse(num, pos) else { continue };
            let Some(d) = obj.as_dict() else { continue };
            match d.get_name(b"Type") {
                // A catalog with its page tree beats one without, wherever each sits in the file.
                Some(b"Catalog") if d.contains(b"Pages") || catalog.is_none() => catalog = Some(num),
                Some(b"Catalog") => {}
                Some(b"XRef") => {
                    for (k, v) in d.iter() {
                        if matches!(k.as_bytes(), b"Root" | b"Info" | b"ID" | b"Encrypt") {
                            trailer.insert(k.as_bytes(), v.clone());
                            encrypt_seen |= k.as_bytes() == b"Encrypt";
                        }
                    }
                }
                Some(b"ObjStm") => stream_objs.push((num, pos)),
                _ => {}
            }
        }
        if !encrypt_seen {
            // Unencrypted: object streams can be indexed right away.
            let resolve = |o: &Object| -> Object {
                match o {
                    Object::Ref(r) => top
                        .get(&r.num)
                        .and_then(|&p| parse_indirect(data, &self.meter, p, Some(r.num), &|_| None))
                        .map(|x| x.1)
                        .unwrap_or(Object::Null),
                    other => other.clone(),
                }
            };
            let ctx = Ctx { file: data, crypt: None, resolve: &resolve };
            for &(num, pos) in &stream_objs {
                let Some(obj) = parse(num, pos) else { continue };
                let Some(s) = obj.as_stream() else { continue };
                let n = s.dict.get_int(b"N").unwrap_or(0).clamp(0, 1 << 24) as usize;
                let first = s.dict.get_int(b"First").unwrap_or(0).max(0) as usize;
                let dec = ctx.decode_max(s, MAX_META_STREAM);
                let stm = ObjStm::parse(dec.data.into_owned(), n, first);
                for (idx, e) in stm.index.iter().enumerate() {
                    if !top.contains_key(&e.0) {
                        in_stm.insert(e.0, (num, idx as u32));
                    }
                }
            }
        }
        // Files are seen whose /Root names something that is not the catalog: the one found in the file
        // takes its place, unless the named object may still be one (it sits in an object stream, or
        // is a dictionary with a page tree).
        let named = match trailer.get(b"Root") {
            Some(Object::Ref(r)) => match top.get(&r.num) {
                Some(&p) => parse_indirect(data, &self.meter, p, Some(r.num), &|_| None)
                    .is_some_and(|(_, o)| o.as_dict().is_some_and(|d| d.contains(b"Pages"))),
                None => encrypt_seen || in_stm.contains_key(&r.num),
            },
            _ => false,
        };
        if !named {
            if let Some(c) = catalog {
                trailer.insert(b"Root", Object::Ref(ObjRef { num: c, generation: 0 }));
            }
        }
        let size = top.keys().chain(in_stm.keys()).copied().max().unwrap_or(0).saturating_add(1);
        // Offsets in `top` are absolute; `entry` adds `start`, so store them relative.
        let start = self.start;
        let top = top.into_iter().map(|(k, v)| (k, v.wrapping_sub(start))).collect();
        Repair { top, in_stm, trailer, size }
    }

    fn repaired_entry(&self, num: u32, build: bool) -> XEntry {
        let rep = if build { Some(self.repair.get_or_init(|| self.build_repair())) } else { self.repair.get() };
        let Some(rep) = rep else { return XEntry::Free };
        if let Some(&off) = rep.top.get(&num) {
            return XEntry::Offset(off);
        }
        if let Some(&(stm, idx)) = rep.in_stm.get(&num) {
            return XEntry::InStream { stm, idx };
        }
        XEntry::Free
    }

    // ----- object access -----

    /// The most objects the document may have, whatever the numbers they go up to: those that are
    /// described, and those that fit in the file.
    fn object_limit(&self) -> usize {
        let described = self.xref.total.max(self.repair.get().map_or(0, |r| r.top.len() + r.in_stm.len()));
        (self.xref_size() as usize).min(described.saturating_add(self.data.len() / 8))
    }

    /// Number of object slots described by the cross-reference data.
    pub fn xref_size(&self) -> u32 {
        self.xref.size.max(self.repair.get().map(|r| r.size).unwrap_or(0))
    }

    #[inline]
    fn entry(&self, num: u32) -> XEntry {
        if self.repair_only {
            return self.repaired_entry(num, false);
        }
        let e = self.xref.get(num, &self.data);
        if e == XEntry::Free { self.repaired_entry(num, false) } else { e }
    }

    fn cached(&self, num: u32) -> Option<Object> {
        lock(&self.cache[num as usize % CACHE_SHARDS]).get(&num).cloned()
    }

    fn load(&self, num: u32, depth: u32) -> Object {
        if depth > 24 {
            return Object::Null;
        }
        let len_of = |r: ObjRef| -> Option<i64> { self.get_depth(r, depth + 1).as_int() };
        match self.entry(num) {
            XEntry::Offset(off) => {
                let pos = self.start.wrapping_add(off);
                if let Some((id, obj)) = parse_indirect(&self.data, &self.meter, pos, Some(num), &len_of) {
                    return self.decrypt_object(obj, id);
                }
                // The cross-reference data lies: fall back to a scan of the file.
                if !self.repair_only {
                    if let XEntry::Offset(off2) = self.repaired_entry(num, true) {
                        if off2 != off {
                            if let Some((id, obj)) =
                                parse_indirect(&self.data, &self.meter, self.start.wrapping_add(off2), Some(num), &len_of)
                            {
                                return self.decrypt_object(obj, id);
                            }
                        }
                    }
                }
                Object::Null
            }
            XEntry::InStream { stm, idx } => {
                let Some(s) = self.objstm(stm, depth) else { return Object::Null };
                let Some(p) = s.locate(num, idx) else { return Object::Null };
                let view = self.meter.view(&s.data, p);
                let mut parser = Parser::new(view, p);
                let obj = parser.object().unwrap_or(Object::Null);
                self.meter.note(view, p, parser.pos());
                obj
            }
            XEntry::Free => Object::Null,
        }
    }

    fn get_depth(&self, r: ObjRef, depth: u32) -> Object {
        if let Some(o) = self.cached(r.num) {
            return o;
        }
        let o = self.load(r.num, depth);
        let mut shard = lock(&self.cache[r.num as usize % CACHE_SHARDS]);
        if shard.len() > 200_000 {
            shard.clear();
        }
        shard.insert(r.num, o.clone());
        o
    }

    /// The object a reference points to (`Null` when missing). Cached.
    pub fn get(&self, r: ObjRef) -> Object {
        self.get_depth(r, 0)
    }

    /// Follows references until a direct object is reached.
    pub fn resolve(&self, o: &Object) -> Object {
        let mut cur = match o {
            Object::Ref(r) => self.get(*r),
            other => return other.clone(),
        };
        for _ in 0..32 {
            match cur {
                Object::Ref(r) => cur = self.get(r),
                other => return other,
            }
        }
        Object::Null
    }

    /// Resolved dictionary entry (`Null` when absent).
    pub fn resolve_key(&self, d: &Dict, key: &[u8]) -> Object {
        match d.get(key) {
            Some(o) => self.resolve(o),
            None => Object::Null,
        }
    }

    pub fn key_int(&self, d: &Dict, key: &[u8]) -> Option<i64> {
        self.resolve_key(d, key).as_int()
    }
    pub fn key_num(&self, d: &Dict, key: &[u8]) -> Option<f64> {
        self.resolve_key(d, key).as_num()
    }
    pub fn key_dict(&self, d: &Dict, key: &[u8]) -> Option<Arc<Dict>> {
        as_dict_arc(&self.resolve_key(d, key))
    }
    /// Resolved array of numbers.
    pub fn key_nums(&self, d: &Dict, key: &[u8]) -> Option<Vec<f64>> {
        self.nums(&self.resolve_key(d, key))
    }
    pub fn nums(&self, o: &Object) -> Option<Vec<f64>> {
        let o = self.resolve(o);
        let a = o.as_array()?;
        Some(a.iter().map(|x| self.resolve(x).as_num().unwrap_or(0.0)).collect())
    }

    pub fn trailer(&self) -> &Dict {
        &self.trailer
    }
    pub fn catalog(&self) -> &Arc<Dict> {
        &self.root
    }
    pub fn file(&self) -> &[u8] {
        &self.data
    }
    pub fn header_offset(&self) -> usize {
        self.start
    }
    pub fn is_encrypted(&self) -> bool {
        self.crypt.is_some()
    }

    fn decrypt_object(&self, obj: Object, id: ObjRef) -> Object {
        let Some(c) = &self.crypt else { return obj };
        if id.num == c.dict_num {
            return obj;
        }
        fn walk(o: &Object, c: &Crypt, id: ObjRef, depth: u32) -> Object {
            if depth > 64 {
                return o.clone();
            }
            match o {
                Object::Str(s) => Object::Str(Arc::from(c.dec.decrypt_string(id.num, id.generation, s))),
                Object::Array(a) => Object::Array(Arc::new(a.iter().map(|x| walk(x, c, id, depth + 1)).collect())),
                Object::Dict(d) => Object::Dict(Arc::new(walk_dict(d, c, id, depth))),
                other => other.clone(),
            }
        }
        fn walk_dict(d: &Dict, c: &Crypt, id: ObjRef, depth: u32) -> Dict {
            Dict::from_entries(d.iter().map(|(k, v)| (k.clone(), walk(v, c, id, depth + 1))).collect())
        }
        match &obj {
            Object::Stream(s) => {
                if s.dict.get(b"Type").is_some_and(|t| t.is_name(b"XRef")) {
                    return obj;
                }
                Object::Stream(Arc::new(Stream { dict: walk_dict(&s.dict, c, id, 0), data: s.data.clone(), id: s.id }))
            }
            Object::Str(_) | Object::Array(_) | Object::Dict(_) => walk(&obj, c, id, 0),
            _ => obj,
        }
    }

    // ----- streams -----

    fn ctx<'a>(&'a self, resolve: &'a dyn Fn(&Object) -> Object) -> Ctx<'a> {
        Ctx { file: &self.data, crypt: self.crypt.as_ref(), resolve }
    }

    /// Decodes a stream through its filter chain, stopping in front of image codecs.
    pub fn decode_stream<'a>(&'a self, s: &'a Stream) -> Decoded<'a> {
        self.decode_stream_max(s, filters::MAX_DECODED)
    }

    /// Like [`Document::decode_stream`], capping each filter stage at `max` bytes.
    pub fn decode_stream_max<'a>(&'a self, s: &'a Stream, max: usize) -> Decoded<'a> {
        let resolve = |o: &Object| self.resolve(o);
        let ctx = self.ctx(&resolve);
        let d = ctx.decode_max(s, max);
        Decoded { data: Cow::Owned(d.data.into_owned()), image: d.image, ok: d.ok }
    }

    /// Fully decoded bytes of a non-image stream.
    pub fn stream_bytes(&self, s: &Stream) -> Vec<u8> {
        let resolve = |o: &Object| self.resolve(o);
        let ctx = self.ctx(&resolve);
        ctx.decode(s).data.into_owned()
    }

    /// Raw (still filtered) bytes with encryption removed, plus the filter chain.
    pub fn stream_raw<'a>(&'a self, s: &'a Stream) -> (Cow<'a, [u8]>, Vec<(Name, Option<Arc<Dict>>)>) {
        let resolve = |o: &Object| self.resolve(o);
        let ctx = self.ctx(&resolve);
        let filters = ctx.filters(&s.dict);
        let raw = ctx.raw(s);
        (Cow::Owned(raw.into_owned()), filters)
    }

    /// Like `stream_raw` but borrows straight from the file when no decryption is needed.
    pub fn stream_file_slice<'a>(&'a self, s: &Stream) -> Option<&'a [u8]> {
        if self.crypt.is_some() {
            return None;
        }
        match &s.data {
            StreamData::File { offset, len } => {
                let a = (*offset).min(self.data.len());
                let b = (a + *len).min(self.data.len());
                Some(&self.data[a..b])
            }
            StreamData::Owned(_) => None,
        }
    }

    pub fn filter_chain(&self, d: &Dict) -> Vec<(Name, Option<Arc<Dict>>)> {
        let resolve = |o: &Object| self.resolve(o);
        self.ctx(&resolve).filters(d)
    }

    /// The bytes of a Brotli stream, `max` at most, before any predictor is undone.
    pub fn brotli(&self, data: &[u8], parms: &Option<Arc<Dict>>, max: usize) -> Vec<u8> {
        let resolve = |o: &Object| self.resolve(o);
        self.ctx(&resolve).brotli(data, parms, max, 0).0
    }

    pub fn predictor_params(&self, parms: &Option<Arc<Dict>>) -> PredictorParams {
        let resolve = |o: &Object| self.resolve(o);
        self.ctx(&resolve).predictor(parms)
    }

    // ----- object streams -----

    fn objstm(&self, num: u32, depth: u32) -> Option<Arc<ObjStm>> {
        let shard = &self.stms[num as usize % CACHE_SHARDS];
        if let Some(s) = shard.read().unwrap_or_else(|e| e.into_inner()).get(&num) {
            return s.clone();
        }
        let loaded = self.load_objstm(num, depth);
        if let Some(s) = &loaded {
            if self.stm_bytes.fetch_add(s.data.len(), Ordering::Relaxed) > STM_CACHE_BUDGET {
                // Over budget: start over rather than grow without bound.
                self.forget_object_streams();
            }
        }
        shard.write().unwrap_or_else(|e| e.into_inner()).insert(num, loaded.clone());
        loaded
    }

    /// Lets go of the object streams that are kept decoded, for whoever is short of memory: one
    /// that is asked for again is decoded again.
    pub fn forget_object_streams(&self) {
        self.stm_bytes.store(0, Ordering::Relaxed);
        for s in &self.stms {
            s.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    fn load_objstm(&self, num: u32, depth: u32) -> Option<Arc<ObjStm>> {
        if depth > 24 {
            return None;
        }
        // The container itself must be a plain object.
        let XEntry::Offset(off) = self.entry(num) else { return None };
        let len_of = |r: ObjRef| -> Option<i64> { self.get_depth(r, depth + 1).as_int() };
        let (id, obj) = parse_indirect(&self.data, &self.meter, self.start.wrapping_add(off), Some(num), &len_of)?;
        let obj = self.decrypt_object(obj, id);
        let s = obj.as_stream()?;
        let resolve = |o: &Object| -> Object {
            match o {
                Object::Ref(r) => self.get_depth(*r, depth + 1),
                other => other.clone(),
            }
        };
        let n = resolve(s.dict.get(b"N")?).as_int()?.clamp(0, 1 << 24) as usize;
        let first = resolve(s.dict.get(b"First")?).as_int()?.max(0) as usize;
        let ctx = self.ctx(&resolve);
        let data = ctx.decode_max(s, MAX_META_STREAM).data.into_owned();
        Some(Arc::new(ObjStm::parse(data, n, first)))
    }

    /// Decodes every object stream of the document in parallel (once).
    fn prefetch_objstms(&self) {
        self.stms_prefetched.get_or_init(|| {
            if self.xref.size == 0 || self.repair_only {
                return;
            }
            let mut marks: IntMap<u32, ()> = IntMap::default();
            let mut list: Vec<u32> = Vec::new();
            self.xref.each(&self.data, |_, e| {
                if let XEntry::InStream { stm, .. } = e
                    && marks.insert(stm, ()).is_none()
                {
                    list.push(stm);
                }
            });
            // Only worth it when the decoded data comfortably fits the cache budget.
            let mut total = 0usize;
            for &s in &list {
                if let XEntry::Offset(_) = self.entry(s) {
                    total += 1;
                }
            }
            if total == 0 || self.data.len() > STM_CACHE_BUDGET / 8 {
                return;
            }
            crate::sys::pool().run(list.len(), |i| {
                let _ = self.objstm(list[i], 0);
            });
        });
    }

    fn raw(&self, num: u32) -> Option<Raw<'_>> {
        let check = |off: usize| -> Option<usize> {
            let pos = self.start.wrapping_add(off);
            if pos >= self.data.len() {
                return None;
            }
            let mut lex = Lexer::at(&self.data, pos);
            let mut arena = Vec::new();
            let Tok::Int(n) = lex.next(&mut arena) else { return None };
            let Tok::Int(_) = lex.next(&mut arena) else { return None };
            let Tok::Keyword { start, end } = lex.next(&mut arena) else { return None };
            if n != num as i64 || &self.data[start..end] != b"obj" {
                return None;
            }
            Some(lex.pos)
        };
        match self.entry(num) {
            XEntry::Offset(off) => {
                if let Some(p) = check(off) {
                    return Some(Raw::File(&self.data, p));
                }
                if !self.repair_only {
                    if let XEntry::Offset(off2) = self.repaired_entry(num, true) {
                        if let Some(p) = check(off2) {
                            return Some(Raw::File(&self.data, p));
                        }
                    }
                }
                None
            }
            XEntry::InStream { stm, idx } => {
                let s = self.objstm(stm, 0)?;
                let p = s.locate(num, idx)?;
                Some(Raw::Stm(s, p))
            }
            XEntry::Free => None,
        }
    }

    // ----- page tree -----

    pub fn page_count(&self) -> usize {
        self.page_count
    }

    fn scan_node(&self, num: u32) -> Option<NodeScan<'_>> {
        // Encrypted documents keep strings inside page nodes encrypted in place; the keys read here
        // are never strings, so the raw view stays valid.
        let raw = self.raw(num)?;
        let mut v = [ABSENT; 7];
        {
            let (bytes, pos) = raw.bytes();
            let view = self.meter.view(bytes, pos);
            self.meter.note(view, pos, scan_dict(view, pos, &NODE_KEYS, &mut v)?);
        }
        Some(NodeScan { raw, v })
    }

    fn node_count(&self, n: &NodeScan<'_>) -> u64 {
        if !n.is_node() {
            return 1;
        }
        match n.value(K_COUNT).map(|o| self.resolve(&o)).and_then(|o| o.as_int()) {
            Some(c) if c > 0 => c as u64,
            _ => 0,
        }
    }

    fn node_kids(&self, walk: &mut Walk, num: u32, n: &NodeScan<'_>) -> Arc<Vec<u32>> {
        if let Some(k) = walk.kids_cache.get(&num) {
            return k.clone();
        }
        let kids: Vec<u32> = match n.value(K_KIDS).map(|o| self.resolve(&o)) {
            Some(Object::Array(a)) => a.iter().filter_map(|o| o.as_ref().map(|r| r.num)).collect(),
            _ => Vec::new(),
        };
        let kids = Arc::new(kids);
        if kids.len() > 16 {
            if walk.kids_cache.len() >= 64 {
                walk.kids_cache.clear();
            }
            walk.kids_cache.insert(num, kids.clone());
        }
        kids
    }

    fn compute_page_count(&self) -> usize {
        let pages = self.resolve_key(&self.root, b"Pages");
        let limit = self.object_limit().max(1);
        if let Some(c) = pages.as_dict().and_then(|d| self.key_int(d, b"Count")) {
            if c > 0 && c as usize <= limit {
                return c as usize;
            }
        }
        // Missing or absurd /Count: count leaves, iteratively, guarding against cycles.
        let Some(Object::Ref(root)) = self.root.get(b"Pages").cloned() else {
            return if pages.as_dict().is_some() { 1 } else { 0 };
        };
        let mut seen: IntMap<u32, ()> = IntMap::default();
        let mut stack = vec![root.num];
        let mut count = 0usize;
        // The kids of all nodes. In a tree they are no more than the objects: lists that go on far
        // beyond that are shared, and there may be one for each node.
        let mut listed = 0usize;
        while let Some(n) = stack.pop() {
            if seen.insert(n, ()).is_some() || seen.len() > limit + 16 {
                continue;
            }
            let Some(scan) = self.scan_node(n) else { continue };
            if !scan.is_node() {
                count += 1;
                continue;
            }
            if listed > 4 * limit {
                continue;
            }
            if let Some(Object::Array(a)) = scan.value(K_KIDS).map(|o| self.resolve(&o)) {
                listed += a.len();
                for k in a.iter().rev() {
                    if let Some(r) = k.as_ref() {
                        stack.push(r.num);
                    }
                }
            }
        }
        count
    }

    fn merged_attrs(&self, base: &Attrs, n: &NodeScan<'_>) -> Option<Attrs> {
        if n.v[K_MEDIABOX] == ABSENT && n.v[K_CROPBOX] == ABSENT && n.v[K_ROTATE] == ABSENT && n.v[K_RESOURCES] == ABSENT {
            return None;
        }
        let mut a = base.clone();
        if let Some(o) = n.value(K_MEDIABOX) {
            a.media_box = Some(o);
        }
        if let Some(o) = n.value(K_CROPBOX) {
            a.crop_box = Some(o);
        }
        if let Some(o) = n.value(K_ROTATE) {
            a.rotate = Some(o);
        }
        if let Some(o) = n.value(K_RESOURCES) {
            a.resources = Some(o);
        }
        Some(a)
    }

    /// Finds the page with the given zero-based index.
    pub fn page(&self, index: usize) -> Result<PageInfo> {
        if index >= self.page_count {
            return Err(Error::new(format!("page {} out of range", index + 1)));
        }
        let t = index as u64;
        let mut walk = lock(&self.walk);
        let walk = &mut *walk;
        if walk.stack.is_empty() {
            let Some(Object::Ref(root)) = self.root.get(b"Pages").cloned() else {
                return Err(Error::new("page tree root is not an indirect object"));
            };
            walk.push(Frame { num: root.num, first: 0, count: self.page_count as u64 });
            walk.attrs.clear();
            if let Some(scan) = self.scan_node(root.num) {
                if let Some(a) = self.merged_attrs(&Attrs::default(), &scan) {
                    walk.attrs.push((0, a));
                }
                if !scan.is_node() {
                    // The "tree" is a single page.
                    walk.clear();
                    return self.page_info(index, root.num, &Attrs::default());
                }
            }
        }
        // Reuse the path of the previous lookup as far as it still contains the target.
        while walk.stack.len() > 1 {
            let top = walk.stack[walk.stack.len() - 1];
            if top.first <= t && t < top.first + top.count {
                break;
            }
            walk.pop();
        }
        while walk.attrs.last().is_some_and(|a| a.0 >= walk.stack.len()) {
            walk.attrs.pop();
        }
        let mut pending: Option<NodeScan<'_>> = None;
        loop {
            if walk.stack.len() == 64 {
                // A very deep tree touches most object streams: decode them all at once.
                self.prefetch_objstms();
            }
            let top = walk.stack[walk.stack.len() - 1];
            let scan = match pending.take() {
                Some(s) => s,
                None => match self.scan_node(top.num) {
                    Some(s) => s,
                    None => {
                        walk.clear();
                        return Err(Error::new("damaged page tree node"));
                    }
                },
            };
            let kids = self.node_kids(walk, top.num, &scan);
            drop(scan);
            let nk = kids.len();
            let base = walk.attrs.last().map(|a| a.1.clone()).unwrap_or_default();
            // (kid number, first page index, page count, scan)
            let mut chosen: Option<(u32, u64, u64, NodeScan<'_>)> = None;
            if nk as u64 == top.count && nk > 0 {
                // As many kids as pages: every kid should be a leaf; index directly.
                let k = kids[(t - top.first) as usize];
                if let Some(s) = self.scan_node(k) {
                    if !s.is_node() {
                        chosen = Some((k, t, 1, s));
                    }
                }
            }
            if chosen.is_none() && nk >= 2 && nk <= 64 && (t - top.first) * 2 >= top.count {
                // Target in the upper half: count from the last kid backwards.
                let mut end = top.first + top.count;
                for &k in kids.iter().rev() {
                    let Some(s) = self.scan_node(k) else { break };
                    let c = self.node_count(&s);
                    let Some(start) = end.checked_sub(c) else { break };
                    if start < top.first {
                        break;
                    }
                    if t >= start {
                        if t < end {
                            chosen = Some((k, start, c, s));
                        }
                        break;
                    }
                    end = start;
                }
            }
            if chosen.is_none() {
                let mut acc = top.first;
                for &k in kids.iter() {
                    let Some(s) = self.scan_node(k) else { continue };
                    let c = self.node_count(&s);
                    if t < acc + c {
                        chosen = Some((k, acc, c, s));
                        break;
                    }
                    acc += c;
                }
            }
            let Some((k, first, count, s)) = chosen else {
                walk.clear();
                return Err(Error::new(format!("page {} not found in the page tree", index + 1)));
            };
            if !s.is_node() {
                return self.page_info(index, k, &base);
            }
            let depth = walk.stack.len();
            if let Some(a) = self.merged_attrs(&base, &s) {
                walk.attrs.push((depth, a));
            }
            if !walk.push(Frame { num: k, first, count }) {
                walk.clear();
                return Err(Error::new("page tree has a cycle"));
            }
            pending = Some(s);
        }
    }

    /// Gives every page in order to `f`, until it says no. Asking [`Document::page`] for them one by
    /// one goes through the list of kids each time, which takes minutes in a tree with all its pages
    /// under the root. Returns how many pages are done with: from there on the tree does not add up,
    /// and `page` has its own way with those.
    pub fn each_page(&self, mut f: impl FnMut(Result<PageInfo>) -> bool) -> usize {
        struct Level {
            /// Kids not visited yet, the next one last, with the pages under each and whether it is a node.
            kids: Vec<(u32, u64, bool)>,
            attrs: Attrs,
        }
        let level = |num: u32, count: u64, above: &Attrs| -> Option<Level> {
            let scan = self.scan_node(num).filter(|s| s.is_node())?;
            let Some(Object::Array(a)) = scan.value(K_KIDS).map(|o| self.resolve(&o)) else { return None };
            let mut kids = Vec::with_capacity(a.len());
            let mut sum = 0u64;
            for r in a.iter().rev().filter_map(|o| o.as_ref()) {
                let s = self.scan_node(r.num)?;
                let n = self.node_count(&s);
                sum = sum.checked_add(n)?;
                kids.push((r.num, n, s.is_node()));
            }
            // The conditions under which `page` finds the same ones whichever way it looks.
            let sound = sum == count && (kids.len() as u64 != count || kids.iter().all(|k| !k.2));
            let attrs = self.merged_attrs(above, &scan).unwrap_or_else(|| above.clone());
            sound.then_some(Level { kids, attrs })
        };
        let root = match self.root.get(b"Pages") {
            Some(Object::Ref(r)) => level(r.num, self.page_count as u64, &Attrs::default()),
            _ => None,
        };
        let mut path: Vec<Level> = root.into_iter().collect();
        let mut index = 0;
        while let Some(top) = path.last_mut() {
            let Some((num, count, node)) = top.kids.pop() else {
                path.pop();
                continue;
            };
            if !node {
                let page = self.page_info(index, num, &top.attrs);
                index += 1;
                if !f(page) {
                    break;
                }
            } else if count > 0 {
                let below = if path.len() < 256 { path.last().and_then(|top| level(num, count, &top.attrs)) } else { None };
                match below {
                    Some(l) => path.push(l),
                    None => break,
                }
            }
        }
        index
    }

    fn rect_of(&self, o: &Option<Object>) -> Option<Rect> {
        let v = self.nums(o.as_ref()?)?;
        if v.len() < 4 || !v[..4].iter().all(|x| x.is_finite()) {
            return None;
        }
        let r = Rect::from_corners(v[0], v[1], v[2], v[3]);
        if r.width() <= 0.0 || r.height() <= 0.0 { None } else { Some(r) }
    }

    fn page_info(&self, index: usize, num: u32, inherited: &Attrs) -> Result<PageInfo> {
        let id = ObjRef { num, generation: 0 };
        let obj = self.get(id);
        let Some(dict) = as_dict_arc(&obj) else { return Err(Error::new("page object is not a dictionary")) };
        let pick = |key: &[u8], inh: &Option<Object>| -> Option<Object> { dict.get(key).cloned().or_else(|| inh.clone()) };
        let media_box = self.rect_of(&pick(b"MediaBox", &inherited.media_box)).unwrap_or(Rect::new(0.0, 0.0, 612.0, 792.0));
        let crop_box = match self.rect_of(&pick(b"CropBox", &inherited.crop_box)) {
            Some(c) => {
                let i = c.intersect(&media_box);
                if i.is_empty() || i.width() <= 0.0 || i.height() <= 0.0 { media_box } else { i }
            }
            None => media_box,
        };
        let rotate = pick(b"Rotate", &inherited.rotate).map(|o| self.resolve(&o)).and_then(|o| o.as_num()).unwrap_or(0.0);
        let rotate = if rotate.is_finite() { ((rotate / 90.0).round() as i64).rem_euclid(4) as i32 * 90 } else { 0 };
        let user_unit = match self.key_num(&dict, b"UserUnit") {
            Some(u) if u.is_finite() && u > 0.0 => u,
            _ => 1.0,
        };
        let resources = pick(b"Resources", &inherited.resources).map(|o| self.resolve(&o)).and_then(|o| as_dict_arc(&o));
        Ok(PageInfo { index, id, dict, resources, media_box, crop_box, rotate, user_unit })
    }

    /// Concatenated, decoded content streams of a page.
    pub fn page_content(&self, page: &PageInfo) -> Vec<u8> {
        self.page_content_within(page, usize::MAX).unwrap_or_default()
    }

    /// [`Document::page_content`], or nothing when the streams before the last come to more than
    /// `most` bytes between them. A page may name the same stream thousands of times, and a few
    /// kilobytes of file inflate into megabytes: such content is read stream by stream
    /// ([`Document::page_content_streams`]), never held whole.
    pub fn page_content_within(&self, page: &PageInfo, most: usize) -> Option<Vec<u8>> {
        let c = self.resolve_key(&page.dict, b"Contents");
        match &c {
            Object::Stream(s) => Some(self.stream_bytes(s)),
            Object::Array(a) => {
                let mut out = Vec::new();
                for o in a.iter() {
                    if let Object::Stream(s) = self.resolve(o) {
                        if out.len() > most {
                            return None;
                        }
                        out.extend_from_slice(&self.stream_bytes(&s));
                        out.push(b'\n');
                    }
                }
                Some(out)
            }
            _ => Some(Vec::new()),
        }
    }

    /// The content streams of a page, in order. [`Document::page_content`] is what they hold, each
    /// followed by a line feed when there are several.
    pub fn page_content_streams(&self, page: &PageInfo) -> Vec<Arc<Stream>> {
        match self.resolve_key(&page.dict, b"Contents") {
            Object::Stream(s) => vec![s],
            Object::Array(a) => a
                .iter()
                .filter_map(|o| match self.resolve(o) {
                    Object::Stream(s) => Some(s),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Tells the system that the bytes a stream takes in the file are about to be read (see
    /// [`FileData::soon`]).
    pub fn soon(&self, s: &Stream) {
        if let StreamData::File { offset, len } = &s.data {
            self.data.soon(*offset, offset.saturating_add(*len));
        }
    }

    /// How many bytes a stream takes in the file, as they are there: known without decoding it.
    pub fn encoded_len(&self, s: &Stream) -> usize {
        match &s.data {
            StreamData::File { offset, len } => (*len).min(self.data.len().saturating_sub(*offset)),
            StreamData::Owned(v) => v.len(),
        }
    }

    /// The bytes of a stream that are in the file as [`Document::stream_bytes`] returns them: no
    /// filter, and nothing to decrypt.
    pub fn stored(&self, s: &Stream) -> Option<&[u8]> {
        let StreamData::File { offset, len } = &s.data else { return None };
        let resolve = |o: &Object| self.resolve(o);
        let ctx = self.ctx(&resolve);
        if !ctx.filters(&s.dict).is_empty() || matches!(ctx.raw(s), Cow::Owned(_)) {
            return None;
        }
        let a = (*offset).min(self.data.len());
        let b = (a + *len).min(self.data.len());
        Some(&self.data[a..b])
    }

    /// The compressed bytes of a stream whose last filter is Flate, with no predictor: inflating them
    /// gives what [`Document::stream_bytes`] returns. The filters before that one, if there are any,
    /// are undone here.
    pub fn deflated<'a>(&'a self, s: &'a Stream) -> Option<Cow<'a, [u8]>> {
        let resolve = |o: &Object| self.resolve(o);
        let ctx = self.ctx(&resolve);
        let filters = ctx.filters(&s.dict);
        let ((name, parms), before) = filters.split_last()?;
        if !matches!(name.as_bytes(), b"FlateDecode" | b"Fl") {
            return None;
        }
        let p = ctx.predictor(parms);
        if p.checked().is_some_and(|p| p.predictor > 1) {
            return None;
        }
        if !before.is_empty() {
            let d = ctx.decode_some(s, 0, filters::MAX_DECODED, before.len());
            return (d.ok && d.image.is_none()).then(|| Cow::Owned(d.data.into_owned()));
        }
        // What is not decrypted is borrowed from the file or from the stream itself.
        match ctx.raw(s) {
            Cow::Owned(v) => Some(Cow::Owned(v)),
            Cow::Borrowed(_) => Some(Cow::Borrowed(match &s.data {
                StreamData::File { offset, len } => {
                    let a = (*offset).min(self.data.len());
                    let b = (a + *len).min(self.data.len());
                    &self.data[a..b]
                }
                StreamData::Owned(v) => &v[..],
            })),
        }
    }
}
