//! CFF (Compact Font Format, Adobe Technical Note #5176) parser.

use std::ops::{Deref, Range};
use std::sync::{Arc, OnceLock};

use crate::tables::{
    EXPERT_CHARSET, EXPERT_ENCODING, EXPERT_SUBSET_CHARSET, STANDARD_ENCODING, STANDARD_STRINGS,
};
use crate::named::Named;
use crate::type2;
use crate::{Error, GlyphMetrics, OutlineSink};

const DEFAULT_FONT_MATRIX: [f32; 6] = [0.001, 0.0, 0.0, 0.001, 0.0, 0.0];
const MAX_DICT_STACK: usize = 128;
const MAX_FD_COUNT: usize = 256;

/// The bytes of a font, kept for as long as the font is: its own; or bytes that are there for
/// as long as the program runs (a face that is part of the program, a file that the system shows
/// in memory); or a part of some that others keep too (the table of an embedded font file).
/// Only the first are a copy: a font of many megabytes is read where it lies.
pub enum Held {
    Own(Vec<u8>),
    Fixed(&'static [u8]),
    Shared(Arc<[u8]>, Range<usize>),
}

impl Deref for Held {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            Held::Own(v) => v,
            Held::Fixed(b) => b,
            Held::Shared(all, part) => all.get(part.clone()).unwrap_or(&[]),
        }
    }
}

/// Parsed CFF font (first font of a CFF FontSet).
///
/// Keeps its raw CFF bytes and lightweight structural indices so parsing does not
/// eagerly interpret charstrings. `CffFont` is `Send + Sync`.
pub struct CffFont {
    pub(crate) data: Held,
    pub(crate) is_cid_keyed: bool,
    top_font_matrix: [f32; 6],
    string_index: IndexRef,
    pub(crate) global_subrs: IndexRef,
    pub(crate) charstrings: IndexRef,
    charset: Charset,
    encoding: Encoding,
    /// Private DICT for non-CID fonts (or fallback).
    pub(crate) private: PrivateDict,
    /// Per-FD font dicts for CID-keyed fonts.
    fd_array: Vec<FontDict>,
    fd_select: FdSelect,
    /// Lazy reverse map: SID/CID -> GID (for Format 0/Expert/ExpertSubset charsets).
    id_to_gid: OnceLock<IdLookup>,
    /// Lazy reverse map: the glyphs by their names (non-CID fonts only).
    name_to_gid: OnceLock<Named>,
}

// Compile-time check that CffFont is Send + Sync.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<CffFont>();
};

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct IndexRef {
    pub(crate) count: u16,
    off_size: u8,
    offsets_start: usize,
    data_start: usize,
}

impl IndexRef {
    fn parse(data: &[u8], offset: usize) -> Result<(Self, usize), Error> {
        let count_bytes = data
            .get(offset..offset.checked_add(2).ok_or(Error::InvalidIndex)?)
            .ok_or(Error::UnexpectedEof)?;
        let count = u16::from_be_bytes([count_bytes[0], count_bytes[1]]);
        if count == 0 {
            return Ok((Self::default(), offset + 2));
        }

        let off_size = *data.get(offset + 2).ok_or(Error::UnexpectedEof)?;
        if !(1..=4).contains(&off_size) {
            return Err(Error::InvalidIndex);
        }

        let offsets_start = offset + 3;
        let offsets_len = (count as usize + 1)
            .checked_mul(off_size as usize)
            .ok_or(Error::InvalidIndex)?;
        let data_start = offsets_start
            .checked_add(offsets_len)
            .ok_or(Error::InvalidIndex)?;
        if data_start > data.len() {
            return Err(Error::UnexpectedEof);
        }

        let index = Self {
            count,
            off_size,
            offsets_start,
            data_start,
        };
        let last_off = index.read_offset(data, count as usize).unwrap_or(1);
        let next = if last_off >= 1 {
            data_start
                .saturating_add(last_off - 1)
                .min(data.len())
        } else {
            data_start
        };
        Ok((index, next))
    }

    fn read_offset(&self, data: &[u8], idx: usize) -> Option<usize> {
        if idx > self.count as usize || self.off_size == 0 {
            return None;
        }
        let pos = self.offsets_start.checked_add(idx.checked_mul(self.off_size as usize)?)?;
        let slice = data.get(pos..pos.checked_add(self.off_size as usize)?)?;
        let mut val = 0usize;
        for &b in slice {
            val = (val << 8) | (b as usize);
        }
        Some(val)
    }

    /// Returns the slice for entry `idx`, or `None` if out of range, zero-offset,
    /// non-monotonic, or out of bounds of `data`.
    pub(crate) fn get<'a>(&self, data: &'a [u8], idx: usize) -> Option<&'a [u8]> {
        if idx >= self.count as usize {
            return None;
        }
        let o1 = self.read_offset(data, idx)?;
        let o2 = self.read_offset(data, idx + 1)?;
        if o1 == 0 || o2 < o1 {
            return None;
        }
        let start = self.data_start.checked_add(o1 - 1)?;
        let end = self.data_start.checked_add(o2 - 1)?;
        data.get(start..end)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PrivateDict {
    pub(crate) default_width_x: f64,
    pub(crate) nominal_width_x: f64,
    pub(crate) local_subrs: IndexRef,
}

#[derive(Debug, Clone)]
struct FontDict {
    font_matrix: Option<[f32; 6]>,
    private: PrivateDict,
}

#[derive(Debug, Clone)]
enum FdSelect {
    None,
    Format0 {
        offset: usize,
        len: usize,
    },
    Format3 {
        ranges_offset: usize,
        n_ranges: usize,
        sentinel: u32,
    },
}

impl FdSelect {
    fn parse(data: &[u8], offset: usize, num_glyphs: u32) -> Self {
        let Some(&format) = data.get(offset) else {
            return FdSelect::None;
        };
        match format {
            0 => {
                let start = offset + 1;
                let avail = data.len().saturating_sub(start).min(num_glyphs as usize);
                FdSelect::Format0 {
                    offset: start,
                    len: avail,
                }
            }
            3 => {
                let Some(nr_bytes) = data.get(offset + 1..offset + 3) else {
                    return FdSelect::None;
                };
                let n_ranges = u16::from_be_bytes([nr_bytes[0], nr_bytes[1]]) as usize;
                let ranges_offset = offset + 3;
                let Some(sentinel_off) = ranges_offset.checked_add(n_ranges.saturating_mul(3))
                else {
                    return FdSelect::None;
                };
                let Some(sent_end) = sentinel_off.checked_add(2) else {
                    return FdSelect::None;
                };
                let Some(sent_bytes) = data.get(sentinel_off..sent_end) else {
                    // Sloppy truncated Format 3: compute how many complete ranges + sentinel fit.
                    let avail = data.len().saturating_sub(ranges_offset);
                    if avail < 5 {
                        return FdSelect::None;
                    }
                    let fit_ranges = (avail - 2) / 3;
                    let s_off = ranges_offset + fit_ranges * 3;
                    let sentinel = u16::from_be_bytes([data[s_off], data[s_off + 1]]) as u32;
                    return FdSelect::Format3 {
                        ranges_offset,
                        n_ranges: fit_ranges,
                        sentinel,
                    };
                };
                let sentinel = u16::from_be_bytes([sent_bytes[0], sent_bytes[1]]) as u32;
                FdSelect::Format3 {
                    ranges_offset,
                    n_ranges,
                    sentinel,
                }
            }
            _ => FdSelect::None,
        }
    }

    fn select(&self, data: &[u8], glyph: u32) -> Option<usize> {
        match *self {
            FdSelect::None => None,
            FdSelect::Format0 { offset, len } => {
                let idx = glyph as usize;
                if idx < len {
                    data.get(offset + idx).map(|&b| b as usize)
                } else {
                    None
                }
            }
            FdSelect::Format3 {
                ranges_offset,
                n_ranges,
                sentinel,
            } => {
                if n_ranges == 0 || glyph >= sentinel {
                    return None;
                }
                let mut lo = 0usize;
                let mut hi = n_ranges;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let p = ranges_offset + mid * 3;
                    let first = u16::from_be_bytes([data[p], data[p + 1]]) as u32;
                    if first <= glyph {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if lo == 0 {
                    return None;
                }
                let p = ranges_offset + (lo - 1) * 3;
                Some(data[p + 2] as usize)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CharsetRange {
    first_gid: u32,
    first_id: u16,
    count: u32,
}

#[derive(Debug, Clone)]
enum Charset {
    IsoAdobe,
    Expert,
    ExpertSubset,
    Format0 { offset: usize, count: u32 },
    Ranges(Vec<CharsetRange>),
}

impl Charset {
    fn parse(data: &[u8], offset: usize, num_glyphs: u32) -> Self {
        match offset {
            0 => return Charset::IsoAdobe,
            1 => return Charset::Expert,
            2 => return Charset::ExpertSubset,
            _ => {}
        }
        let max_entries = num_glyphs.saturating_sub(1);
        if max_entries == 0 {
            return Charset::Ranges(Vec::new());
        }
        let Some(&format) = data.get(offset) else {
            return Charset::Ranges(Vec::new());
        };
        let mut pos = offset + 1;
        match format {
            0 => {
                let avail_pairs = data.len().saturating_sub(pos) / 2;
                let count = (avail_pairs as u32).min(max_entries);
                Charset::Format0 { offset: pos, count }
            }
            1 => {
                let mut ranges = Vec::new();
                let mut gid = 1u32;
                while gid - 1 < max_entries {
                    let Some(chunk) = data.get(pos..pos + 3) else {
                        break;
                    };
                    pos += 3;
                    let first_id = u16::from_be_bytes([chunk[0], chunk[1]]);
                    let n_left = chunk[2] as u32;
                    let remaining = max_entries - (gid - 1);
                    let count = (n_left + 1).min(remaining);
                    ranges.push(CharsetRange {
                        first_gid: gid,
                        first_id,
                        count,
                    });
                    gid += count;
                }
                Charset::Ranges(ranges)
            }
            2 => {
                let mut ranges = Vec::new();
                let mut gid = 1u32;
                while gid - 1 < max_entries {
                    let Some(chunk) = data.get(pos..pos + 4) else {
                        break;
                    };
                    pos += 4;
                    let first_id = u16::from_be_bytes([chunk[0], chunk[1]]);
                    let n_left = u16::from_be_bytes([chunk[2], chunk[3]]) as u32;
                    let remaining = max_entries - (gid - 1);
                    let count = (n_left + 1).min(remaining);
                    ranges.push(CharsetRange {
                        first_gid: gid,
                        first_id,
                        count,
                    });
                    gid += count;
                }
                Charset::Ranges(ranges)
            }
            _ => Charset::Ranges(Vec::new()),
        }
    }

    fn id_of_glyph(&self, data: &[u8], glyph: u32, num_glyphs: u32) -> Option<u16> {
        if glyph >= num_glyphs {
            return None;
        }
        if glyph == 0 {
            return Some(0);
        }
        match self {
            Charset::IsoAdobe => {
                if glyph <= 228 {
                    Some(glyph as u16)
                } else {
                    None
                }
            }
            Charset::Expert => EXPERT_CHARSET.get((glyph - 1) as usize).copied(),
            Charset::ExpertSubset => EXPERT_SUBSET_CHARSET.get((glyph - 1) as usize).copied(),
            Charset::Format0 { offset, count } => {
                let idx = glyph - 1;
                if idx >= *count {
                    return None;
                }
                let p = offset + (idx as usize) * 2;
                let bytes = data.get(p..p + 2)?;
                Some(u16::from_be_bytes([bytes[0], bytes[1]]))
            }
            Charset::Ranges(ranges) => {
                let pos = ranges.partition_point(|r| r.first_gid <= glyph);
                if pos == 0 {
                    return None;
                }
                let r = &ranges[pos - 1];
                let delta = glyph - r.first_gid;
                if delta < r.count {
                    u16::try_from(r.first_id as u32 + delta).ok()
                } else {
                    None
                }
            }
        }
    }
}

enum IdLookup {
    /// Sorted by `(id, gid)`.
    Pairs(Vec<(u16, u32)>),
    /// Non-overlapping ranges sorted by `(first_id, first_gid)`.
    DisjointRanges(Vec<CharsetRange>),
    /// Fallback for overlapping malformed ranges: scan original `Charset::Ranges`.
    OverlappingRanges,
}

#[derive(Debug, Clone)]
enum Encoding {
    Standard,
    Expert,
    Custom {
        direct: Box<[Option<u32>; 256]>,
        supplements: Vec<(u8, u16)>,
    },
}

impl Encoding {
    fn parse(data: &[u8], offset: usize, num_glyphs: u32) -> Self {
        match offset {
            0 => return Encoding::Standard,
            1 => return Encoding::Expert,
            _ => {}
        }
        let Some(&raw_format) = data.get(offset) else {
            return Encoding::Standard;
        };
        let format = raw_format & 0x7F;
        let has_supplements = (raw_format & 0x80) != 0;
        let mut direct = Box::new([None; 256]);
        let mut pos = offset + 1;

        match format {
            0 => {
                let Some(&n_codes) = data.get(pos) else {
                    return Encoding::Custom {
                        direct,
                        supplements: Vec::new(),
                    };
                };
                pos += 1;
                for i in 0..(n_codes as usize) {
                    let Some(&code) = data.get(pos) else {
                        break;
                    };
                    pos += 1;
                    let gid = (i as u32) + 1;
                    if gid < num_glyphs && direct[code as usize].is_none() {
                        direct[code as usize] = Some(gid);
                    }
                }
            }
            1 => {
                let Some(&n_ranges) = data.get(pos) else {
                    return Encoding::Custom {
                        direct,
                        supplements: Vec::new(),
                    };
                };
                pos += 1;
                let mut gid = 1u32;
                for _ in 0..(n_ranges as usize) {
                    let Some(pair) = data.get(pos..pos + 2) else {
                        break;
                    };
                    pos += 2;
                    let first = pair[0] as u16;
                    let n_left = pair[1] as u16;
                    for j in 0..=n_left {
                        let code = first + j;
                        if code <= 255 && gid < num_glyphs && direct[code as usize].is_none() {
                            direct[code as usize] = Some(gid);
                        }
                        gid = gid.saturating_add(1);
                    }
                }
            }
            _ => {
                return Encoding::Custom {
                    direct,
                    supplements: Vec::new(),
                };
            }
        }

        let mut supplements = Vec::new();
        if has_supplements
            && let Some(&n_sups) = data.get(pos)
        {
            pos += 1;
            supplements.reserve((n_sups as usize).min(data.len().saturating_sub(pos) / 3));
            for _ in 0..(n_sups as usize) {
                let Some(entry) = data.get(pos..pos + 3) else {
                    break;
                };
                pos += 3;
                let code = entry[0];
                let sid = u16::from_be_bytes([entry[1], entry[2]]);
                supplements.push((code, sid));
            }
        }

        Encoding::Custom {
            direct,
            supplements,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum DictNum {
    Int(i32),
    Real(f64),
}

impl DictNum {
    fn as_f64(self) -> f64 {
        match self {
            DictNum::Int(v) => f64::from(v),
            DictNum::Real(v) => v,
        }
    }

    fn as_f32(self) -> f32 {
        self.as_f64() as f32
    }

    fn as_i32(self) -> i32 {
        match self {
            DictNum::Int(v) => v,
            DictNum::Real(v) => v as i32,
        }
    }

    fn as_usize(self) -> Option<usize> {
        let v = self.as_i32();
        usize::try_from(v).ok()
    }
}

fn parse_bcd_real(bytes: &[u8], pos: &mut usize) -> f64 {
    let mut buf = [0u8; 64];
    let mut len = 0usize;
    let mut overflowed = false;
    let mut consumed = 0usize;

    let push_byte = |b: u8, buf: &mut [u8; 64], len: &mut usize, overflowed: &mut bool| {
        if *len < buf.len() {
            buf[*len] = b;
            *len += 1;
        } else {
            *overflowed = true;
        }
    };

    'outer: while *pos < bytes.len() && consumed < 128 {
        let byte = bytes[*pos];
        *pos += 1;
        consumed += 1;
        for nibble in [byte >> 4, byte & 0x0F] {
            match nibble {
                0..=9 => push_byte(b'0' + nibble, &mut buf, &mut len, &mut overflowed),
                0xA => push_byte(b'.', &mut buf, &mut len, &mut overflowed),
                0xB => push_byte(b'E', &mut buf, &mut len, &mut overflowed),
                0xC => {
                    push_byte(b'E', &mut buf, &mut len, &mut overflowed);
                    push_byte(b'-', &mut buf, &mut len, &mut overflowed);
                }
                0xE => push_byte(b'-', &mut buf, &mut len, &mut overflowed),
                0xF => break 'outer,
                _ => {
                    overflowed = true;
                    break 'outer;
                }
            }
        }
    }

    if overflowed || len == 0 {
        return 0.0;
    }
    match std::str::from_utf8(&buf[..len])
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
    {
        Some(v) if v.is_finite() => v,
        _ => 0.0,
    }
}

fn parse_dict(
    bytes: &[u8],
    strict: bool,
    mut on_op: impl FnMut(u16, &[DictNum]) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut stack = Vec::with_capacity(16);
    let mut pos = 0usize;
    while pos < bytes.len() {
        let b0 = bytes[pos];
        pos += 1;
        match b0 {
            0..=21 => {
                let op = if b0 == 12 {
                    let Some(&b1) = bytes.get(pos) else {
                        if strict {
                            return Err(Error::InvalidDict);
                        }
                        break;
                    };
                    pos += 1;
                    0x0C00 | (b1 as u16)
                } else {
                    b0 as u16
                };
                on_op(op, &stack)?;
                stack.clear();
            }
            28 => {
                let Some(b) = bytes.get(pos..pos + 2) else {
                    if strict {
                        return Err(Error::InvalidDict);
                    }
                    break;
                };
                pos += 2;
                let v = i16::from_be_bytes([b[0], b[1]]) as i32;
                if stack.len() < MAX_DICT_STACK {
                    stack.push(DictNum::Int(v));
                }
            }
            29 => {
                let Some(b) = bytes.get(pos..pos + 4) else {
                    if strict {
                        return Err(Error::InvalidDict);
                    }
                    break;
                };
                pos += 4;
                let v = i32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                if stack.len() < MAX_DICT_STACK {
                    stack.push(DictNum::Int(v));
                }
            }
            30 => {
                let v = parse_bcd_real(bytes, &mut pos);
                if stack.len() < MAX_DICT_STACK {
                    stack.push(DictNum::Real(v));
                }
            }
            32..=246 => {
                let v = (b0 as i32) - 139;
                if stack.len() < MAX_DICT_STACK {
                    stack.push(DictNum::Int(v));
                }
            }
            247..=250 => {
                let Some(&b1) = bytes.get(pos) else {
                    if strict {
                        return Err(Error::InvalidDict);
                    }
                    break;
                };
                pos += 1;
                let v = ((b0 as i32) - 247) * 256 + (b1 as i32) + 108;
                if stack.len() < MAX_DICT_STACK {
                    stack.push(DictNum::Int(v));
                }
            }
            251..=254 => {
                let Some(&b1) = bytes.get(pos) else {
                    if strict {
                        return Err(Error::InvalidDict);
                    }
                    break;
                };
                pos += 1;
                let v = -((b0 as i32) - 251) * 256 - (b1 as i32) - 108;
                if stack.len() < MAX_DICT_STACK {
                    stack.push(DictNum::Int(v));
                }
            }
            _ => {
                if strict {
                    return Err(Error::InvalidDict);
                }
                break;
            }
        }
    }
    Ok(())
}

fn parse_private_dict(data: &[u8], offset: usize, size: usize) -> PrivateDict {
    let mut priv_dict = PrivateDict::default();
    if size == 0 || offset >= data.len() {
        return priv_dict;
    }
    let end = offset.saturating_add(size).min(data.len());
    let dict_bytes = &data[offset..end];
    let mut subrs_rel: Option<usize> = None;

    let _ = parse_dict(dict_bytes, false, |op, args| {
        match op {
            19 => {
                if let Some(rel) = args.first().and_then(|v| v.as_usize()) {
                    subrs_rel = Some(rel);
                }
            }
            20 => {
                if let Some(v) = args.first() {
                    let w = v.as_f64();
                    if w.is_finite() {
                        priv_dict.default_width_x = w;
                    }
                }
            }
            21 => {
                if let Some(v) = args.first() {
                    let w = v.as_f64();
                    if w.is_finite() {
                        priv_dict.nominal_width_x = w;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    });

    if let Some(rel) = subrs_rel
        && let Some(abs) = offset.checked_add(rel)
        && abs < data.len()
        && let Ok((idx, _)) = IndexRef::parse(data, abs)
    {
        priv_dict.local_subrs = idx;
    }
    priv_dict
}

fn parse_matrix(args: &[DictNum]) -> Option<[f32; 6]> {
    if args.len() < 6 {
        return None;
    }
    let m = [
        args[0].as_f32(),
        args[1].as_f32(),
        args[2].as_f32(),
        args[3].as_f32(),
        args[4].as_f32(),
        args[5].as_f32(),
    ];
    if m.iter().all(|v| v.is_finite()) {
        Some(m)
    } else {
        None
    }
}

fn concat_matrix(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    let [a0, a1, a2, a3, a4, a5] = a.map(f64::from);
    let [b0, b1, b2, b3, b4, b5] = b.map(f64::from);
    let raw = [
        (a0 * b0 + a1 * b2) as f32,
        (a0 * b1 + a1 * b3) as f32,
        (a2 * b0 + a3 * b2) as f32,
        (a2 * b1 + a3 * b3) as f32,
        (a4 * b0 + a5 * b2 + b4) as f32,
        (a4 * b1 + a5 * b3 + b5) as f32,
    ];
    raw.map(|v| if v.is_finite() { v } else { 0.0 })
}

impl CffFont {
    /// Parses the first font of a CFF FontSet, and keeps a copy of its bytes.
    pub fn parse(data: &[u8]) -> Result<CffFont, Error> {
        let mut font = CffFont::read(data)?;
        font.data = Held::Own(data.to_vec());
        Ok(font)
    }

    /// Parses the first font of a CFF FontSet, and keeps the bytes as they are held: none is copied.
    /// The bytes come back if they are no font.
    pub fn parse_held(held: Held) -> Result<CffFont, (Error, Held)> {
        match CffFont::read(&held) {
            Ok(mut font) => {
                font.data = held;
                Ok(font)
            }
            Err(e) => Err((e, held)),
        }
    }

    /// The bytes of the font, as it kept them.
    pub fn into_held(self) -> Held {
        self.data
    }

    /// The font that `data` is, still without its bytes: whoever calls gives it them.
    fn read(data: &[u8]) -> Result<CffFont, Error> {
        if data.len() < 4 {
            return Err(Error::UnexpectedEof);
        }
        let major = data[0];
        let _minor = data[1];
        let hdr_size = data[2] as usize;
        let _off_size = data[3];
        if major != 1 || hdr_size < 4 || hdr_size > data.len() {
            return Err(Error::InvalidHeader);
        }

        // 1. Name INDEX
        let (name_index, pos) = IndexRef::parse(data, hdr_size)?;
        if name_index.count == 0 {
            return Err(Error::InvalidFormat("empty Name INDEX"));
        }

        // 2. Top DICT INDEX
        let (top_dict_index, pos) = IndexRef::parse(data, pos)?;
        let top_dict_bytes = top_dict_index
            .get(data, 0)
            .ok_or(Error::InvalidFormat("missing Top DICT"))?;

        // 3. String INDEX
        let (string_index, pos) = if pos < data.len() {
            IndexRef::parse(data, pos)?
        } else {
            (IndexRef::default(), pos)
        };

        // 4. Global Subr INDEX
        let global_subrs = if pos < data.len() {
            IndexRef::parse(data, pos).map(|(idx, _)| idx).unwrap_or_default()
        } else {
            IndexRef::default()
        };

        // Parse Top DICT
        let mut is_cid_keyed = false;
        let mut top_font_matrix = DEFAULT_FONT_MATRIX;
        let mut charset_offset: usize = 0;
        let mut encoding_offset: usize = 0;
        let mut charstrings_offset: Option<usize> = None;
        let mut private_spec: Option<(usize, usize)> = None;
        let mut fd_array_offset: Option<usize> = None;
        let mut fd_select_offset: Option<usize> = None;
        let mut charstring_type: i32 = 2;

        parse_dict(top_dict_bytes, true, |op, args| {
            match op {
                0x0C1E => {
                    // 12 30: ROS
                    if args.len() >= 3 {
                        is_cid_keyed = true;
                    }
                }
                0x0C07 => {
                    // 12 7: FontMatrix
                    if let Some(m) = parse_matrix(args) {
                        top_font_matrix = m;
                    }
                }
                0x0C06 => {
                    // 12 6: CharstringType
                    if let Some(v) = args.first() {
                        charstring_type = v.as_i32();
                    }
                }
                15 => {
                    if let Some(off) = args.first().and_then(|v| v.as_usize()) {
                        charset_offset = off;
                    }
                }
                16 => {
                    if let Some(off) = args.first().and_then(|v| v.as_usize()) {
                        encoding_offset = off;
                    }
                }
                17 => {
                    if let Some(off) = args.first().and_then(|v| v.as_usize()) {
                        charstrings_offset = Some(off);
                    }
                }
                18 => {
                    if args.len() >= 2
                        && let (Some(size), Some(off)) = (args[0].as_usize(), args[1].as_usize())
                    {
                        private_spec = Some((size, off));
                    }
                }
                0x0C24 => {
                    // 12 36: FDArray
                    if let Some(off) = args.first().and_then(|v| v.as_usize()) {
                        fd_array_offset = Some(off);
                    }
                }
                0x0C25 => {
                    // 12 37: FDSelect
                    if let Some(off) = args.first().and_then(|v| v.as_usize()) {
                        fd_select_offset = Some(off);
                    }
                }
                _ => {}
            }
            Ok(())
        })?;

        if charstring_type != 2 {
            return Err(Error::UnsupportedFeature("non-Type 2 CFF charstrings"));
        }

        let cs_off = charstrings_offset.ok_or(Error::InvalidFormat("missing CharStrings"))?;
        let (charstrings, _) = IndexRef::parse(data, cs_off)?;
        let num_glyphs = charstrings.count as u32;

        let charset = Charset::parse(data, charset_offset, num_glyphs);
        let encoding = if is_cid_keyed {
            Encoding::Standard
        } else {
            Encoding::parse(data, encoding_offset, num_glyphs)
        };

        let private = match private_spec {
            Some((size, off)) => parse_private_dict(data, off, size),
            None => PrivateDict::default(),
        };

        let mut fd_array = Vec::new();
        let fd_select = if is_cid_keyed {
            if let Some(fda_off) = fd_array_offset
                && let Ok((fda_idx, _)) = IndexRef::parse(data, fda_off)
            {
                let count = (fda_idx.count as usize).min(MAX_FD_COUNT);
                fd_array.reserve(count);
                for i in 0..count {
                    let mut fd_matrix = None;
                    let mut fd_priv_spec = None;
                    if let Some(fd_bytes) = fda_idx.get(data, i) {
                        let _ = parse_dict(fd_bytes, false, |op, args| {
                            match op {
                                0x0C07 => {
                                    if let Some(m) = parse_matrix(args) {
                                        fd_matrix = Some(m);
                                    }
                                }
                                18 => {
                                    if args.len() >= 2
                                        && let (Some(sz), Some(off)) =
                                            (args[0].as_usize(), args[1].as_usize())
                                    {
                                        fd_priv_spec = Some((sz, off));
                                    }
                                }
                                _ => {}
                            }
                            Ok(())
                        });
                    }
                    let fd_priv = match fd_priv_spec {
                        Some((sz, off)) => parse_private_dict(data, off, sz),
                        None => PrivateDict::default(),
                    };
                    fd_array.push(FontDict {
                        font_matrix: fd_matrix,
                        private: fd_priv,
                    });
                }
            }
            match fd_select_offset {
                Some(fds_off) => FdSelect::parse(data, fds_off, num_glyphs),
                None => FdSelect::None,
            }
        } else {
            FdSelect::None
        };

        Ok(CffFont {
            data: Held::Fixed(&[]),
            is_cid_keyed,
            top_font_matrix,
            string_index,
            global_subrs,
            charstrings,
            charset,
            encoding,
            private,
            fd_array,
            fd_select,
            id_to_gid: OnceLock::new(),
            name_to_gid: OnceLock::new(),
        })
    }

    /// Number of glyphs in the font (size of CharStrings INDEX).
    pub fn num_glyphs(&self) -> u32 {
        self.charstrings.count as u32
    }

    /// Returns `true` if this font is CID-keyed (Top DICT contains `ROS`).
    pub fn is_cid_keyed(&self) -> bool {
        self.is_cid_keyed
    }

    /// Top DICT `FontMatrix` (defaults to `[0.001, 0, 0, 0.001, 0, 0]`).
    pub fn font_matrix(&self) -> [f32; 6] {
        self.top_font_matrix
    }

    /// Effective `FontMatrix` for a specific glyph.
    ///
    /// For CID-keyed fonts, if the glyph's FDArray entry specifies a `FontMatrix`,
    /// it is concatenated before the Top DICT's `FontMatrix`.
    pub fn font_matrix_for_glyph(&self, glyph: u32) -> [f32; 6] {
        if self.is_cid_keyed
            && let Some(fd_idx) = self.fd_select.select(&self.data, glyph)
            && let Some(fd) = self.fd_array.get(fd_idx)
            && let Some(fd_mat) = fd.font_matrix
        {
            return concat_matrix(fd_mat, self.top_font_matrix);
        }
        self.top_font_matrix
    }

    fn string_by_sid(&self, sid: u16) -> Option<&[u8]> {
        let idx = sid as usize;
        if idx < STANDARD_STRINGS.len() {
            Some(STANDARD_STRINGS[idx].as_bytes())
        } else {
            self.string_index
                .get(&self.data, idx - STANDARD_STRINGS.len())
        }
    }

    /// The name of a glyph as the font has it written, for a name-keyed font.
    pub fn glyph_name_bytes(&self, glyph: u32) -> Option<&[u8]> {
        if self.is_cid_keyed {
            return None;
        }
        let sid = self.charset.id_of_glyph(&self.data, glyph, self.num_glyphs())?;
        self.string_by_sid(sid)
    }

    /// Glyph name for a name-keyed CFF font (charset SID -> standard or custom string).
    /// Returns `None` for CID-keyed fonts or out-of-range glyph IDs.
    pub fn glyph_name(&self, glyph: u32) -> Option<String> {
        let bytes = self.glyph_name_bytes(glyph)?;
        Some(String::from_utf8_lossy(bytes).into_owned())
    }

    /// Looks up a glyph ID by PostScript name (name-keyed fonts only).
    pub fn glyph_by_name(&self, name: &str) -> Option<u32> {
        if self.is_cid_keyed || self.num_glyphs() == 0 {
            return None;
        }
        let named = self.name_to_gid.get_or_init(|| Named::new(self.num_glyphs(), |g| self.glyph_name_bytes(g)));
        named.find(name.as_bytes(), |g| self.glyph_name_bytes(g))
    }

    fn glyph_by_id(&self, id: u16) -> Option<u32> {
        let n = self.num_glyphs();
        if n == 0 {
            return None;
        }
        if id == 0 {
            return Some(0);
        }
        if let Charset::IsoAdobe = self.charset {
            let gid = id as u32;
            return if gid <= 228 && gid < n { Some(gid) } else { None };
        }
        let lookup = self.id_to_gid.get_or_init(|| self.build_id_lookup());
        match lookup {
            IdLookup::Pairs(pairs) => {
                let pos = pairs.partition_point(|&(k, _)| k < id);
                if let Some(&(k, gid)) = pairs.get(pos)
                    && k == id
                {
                    return Some(gid);
                }
                None
            }
            IdLookup::DisjointRanges(ranges) => {
                let pos = ranges.partition_point(|r| r.first_id <= id);
                if pos == 0 {
                    return None;
                }
                let r = &ranges[pos - 1];
                let delta = (id as u32) - (r.first_id as u32);
                if delta < r.count {
                    Some(r.first_gid + delta)
                } else {
                    None
                }
            }
            IdLookup::OverlappingRanges => {
                if let Charset::Ranges(ranges) = &self.charset {
                    for r in ranges {
                        if id >= r.first_id {
                            let delta = (id as u32) - (r.first_id as u32);
                            if delta < r.count {
                                return Some(r.first_gid + delta);
                            }
                        }
                    }
                }
                None
            }
        }
    }

    fn build_id_lookup(&self) -> IdLookup {
        let n = self.num_glyphs();
        match &self.charset {
            Charset::IsoAdobe => IdLookup::Pairs(Vec::new()),
            Charset::Expert => {
                let limit = (n.saturating_sub(1) as usize).min(EXPERT_CHARSET.len());
                let mut pairs: Vec<(u16, u32)> = (0..limit)
                    .map(|i| (EXPERT_CHARSET[i], (i as u32) + 1))
                    .collect();
                pairs.sort_unstable();
                IdLookup::Pairs(pairs)
            }
            Charset::ExpertSubset => {
                let limit = (n.saturating_sub(1) as usize).min(EXPERT_SUBSET_CHARSET.len());
                let mut pairs: Vec<(u16, u32)> = (0..limit)
                    .map(|i| (EXPERT_SUBSET_CHARSET[i], (i as u32) + 1))
                    .collect();
                pairs.sort_unstable();
                IdLookup::Pairs(pairs)
            }
            Charset::Format0 { offset, count } => {
                let mut pairs = Vec::with_capacity(*count as usize);
                for i in 0..*count {
                    let p = offset + (i as usize) * 2;
                    if let Some(b) = self.data.get(p..p + 2) {
                        pairs.push((u16::from_be_bytes([b[0], b[1]]), i + 1));
                    }
                }
                pairs.sort_unstable();
                IdLookup::Pairs(pairs)
            }
            Charset::Ranges(ranges) => {
                let mut sorted = ranges.clone();
                sorted.sort_unstable_by_key(|r| (r.first_id, r.first_gid));
                let mut disjoint = true;
                for w in sorted.windows(2) {
                    let prev_end = (w[0].first_id as u32) + w[0].count;
                    if prev_end > (w[1].first_id as u32) {
                        disjoint = false;
                        break;
                    }
                }
                if disjoint {
                    IdLookup::DisjointRanges(sorted)
                } else {
                    IdLookup::OverlappingRanges
                }
            }
        }
    }

    /// Maps a CID to its glyph ID (CID-keyed fonts only; returns `None` for non-CID fonts).
    pub fn glyph_by_cid(&self, cid: u32) -> Option<u32> {
        if !self.is_cid_keyed {
            return None;
        }
        let cid16 = u16::try_from(cid).ok()?;
        self.glyph_by_id(cid16)
    }

    /// Maps a glyph ID to its CID (CID-keyed fonts only; returns `None` for non-CID fonts).
    pub fn cid_of_glyph(&self, glyph: u32) -> Option<u32> {
        if !self.is_cid_keyed {
            return None;
        }
        self.charset
            .id_of_glyph(&self.data, glyph, self.num_glyphs())
            .map(u32::from)
    }

    /// Maps a built-in 8-bit character code to a glyph ID (non-CID fonts only).
    pub fn glyph_by_code(&self, code: u8) -> Option<u32> {
        if self.is_cid_keyed {
            return None;
        }
        match &self.encoding {
            Encoding::Standard => {
                let sid = STANDARD_ENCODING[code as usize];
                if sid == 0 {
                    None
                } else {
                    self.glyph_by_id(sid)
                }
            }
            Encoding::Expert => {
                let sid = EXPERT_ENCODING[code as usize];
                if sid == 0 {
                    None
                } else {
                    self.glyph_by_id(sid)
                }
            }
            Encoding::Custom {
                direct,
                supplements,
            } => {
                for &(c, sid) in supplements.iter().rev() {
                    if c == code
                        && let Some(gid) = self.glyph_by_id(sid)
                    {
                        return Some(gid);
                    }
                }
                direct[code as usize]
            }
        }
    }

    pub(crate) fn private_for_glyph(&self, glyph: u32) -> &PrivateDict {
        if self.is_cid_keyed {
            if let Some(fd_idx) = self.fd_select.select(&self.data, glyph)
                && let Some(fd) = self.fd_array.get(fd_idx)
            {
                return &fd.private;
            }
            if let Some(fd0) = self.fd_array.first() {
                return &fd0.private;
            }
        }
        &self.private
    }

    /// Executes the Type 2 charstring for `glyph`, emitting its outline in glyph space (y-up)
    /// into `sink`.
    pub fn outline(&self, glyph: u32, sink: &mut dyn OutlineSink) -> Result<GlyphMetrics, Error> {
        if glyph >= self.num_glyphs() {
            return Err(Error::InvalidGlyphId);
        }
        type2::eval_glyph(self, glyph, sink)
    }
}
