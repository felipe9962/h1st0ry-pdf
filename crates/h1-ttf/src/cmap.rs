//! `cmap` table parsing and O(log n) character-to-glyph lookups.
//!
//! Supports subtable formats 0, 2, 4, 6, 10, 12, and 13 (format 14 is ignored).

use crate::reader::{read_i16, read_u16, read_u32};

#[derive(Debug, Clone, Copy)]
pub(crate) struct CmapCache {
    pub(crate) unicode_offset: Option<usize>,
    pub(crate) mac_roman_offset: Option<usize>,
    pub(crate) symbol_offset: Option<usize>,
}

impl CmapCache {
    pub(crate) fn empty() -> Self {
        Self {
            unicode_offset: None,
            mac_roman_offset: None,
            symbol_offset: None,
        }
    }

    pub(crate) fn scan(cmap: &[u8]) -> Self {
        let count = record_count(cmap);
        let mut best_unicode: Option<(u8, u8, usize)> = None; // (tier, fmt_rank, offset)
        let mut mac_roman = None;
        let mut symbol = None;

        for i in 0..count {
            let rec_off = 4 + i * 8;
            let (Some(platform_id), Some(encoding_id), Some(sub_off)) = (
                read_u16(cmap, rec_off),
                read_u16(cmap, rec_off + 2),
                read_u32(cmap, rec_off + 4),
            ) else {
                break;
            };
            let sub_off = sub_off as usize;
            let Some(sub) = cmap.get(sub_off..) else {
                continue;
            };
            let Some(fmt) = read_u16(sub, 0) else {
                continue;
            };
            if !is_usable_subtable(sub, fmt) {
                continue;
            }

            let tier = unicode_tier(platform_id, encoding_id);
            if tier > 0 {
                let fmt_rank = match fmt {
                    12 | 10 => 3,
                    4 | 6 | 2 => 2,
                    13 => 1,
                    _ => 0,
                };
                let replace = match best_unicode {
                    None => true,
                    Some((bt, bf, _)) => (tier, fmt_rank) > (bt, bf),
                };
                if replace {
                    best_unicode = Some((tier, fmt_rank, sub_off));
                }
            }

            if platform_id == 1 && encoding_id == 0 && mac_roman.is_none() {
                mac_roman = Some(sub_off);
            }
            if platform_id == 3 && encoding_id == 0 && symbol.is_none() {
                symbol = Some(sub_off);
            }
        }

        Self {
            unicode_offset: best_unicode.map(|(_, _, off)| off),
            mac_roman_offset: mac_roman,
            symbol_offset: symbol,
        }
    }
}

#[inline]
fn record_count(cmap: &[u8]) -> usize {
    let Some(declared) = read_u16(cmap, 2) else {
        return 0;
    };
    let max_fit = cmap.len().saturating_sub(4) / 8;
    (declared as usize).min(max_fit)
}

#[inline]
fn unicode_tier(platform_id: u16, encoding_id: u16) -> u8 {
    match (platform_id, encoding_id) {
        (3, 10) => 5,
        (0, 4) => 4,
        (0, 3) => 3,
        (0, _) => 2,
        (3, 1) => 1,
        _ => 0,
    }
}

#[inline]
fn is_usable_subtable(sub: &[u8], fmt: u16) -> bool {
    match fmt {
        0 => sub.len() >= 6,
        2 => sub.len() >= 526,
        4 => read_u16(sub, 6).is_some_and(|sc2| sc2 >= 2) && sub.len() >= 16,
        6 => sub.len() >= 10,
        10 => sub.len() >= 20,
        12 | 13 => read_u32(sub, 12).is_some_and(|n| n > 0) && sub.len() >= 16,
        _ => false,
    }
}

pub(crate) fn list_subtables(cmap: &[u8]) -> Vec<(u16, u16, u16)> {
    let count = record_count(cmap);
    let mut out = Vec::with_capacity(count.min(64));
    for i in 0..count {
        let rec_off = 4 + i * 8;
        let (Some(platform_id), Some(encoding_id), Some(sub_off)) = (
            read_u16(cmap, rec_off),
            read_u16(cmap, rec_off + 2),
            read_u32(cmap, rec_off + 4),
        ) else {
            break;
        };
        if let Some(fmt) = read_u16(cmap, sub_off as usize) {
            out.push((platform_id, encoding_id, fmt));
        }
    }
    out
}

pub(crate) fn lookup_by_platform(
    cmap: &[u8],
    platform_id: u16,
    encoding_id: u16,
    code: u32,
) -> Option<u16> {
    let count = record_count(cmap);
    for i in 0..count {
        let rec_off = 4 + i * 8;
        let pid = read_u16(cmap, rec_off)?;
        let eid = read_u16(cmap, rec_off + 2)?;
        if pid == platform_id && eid == encoding_id {
            let sub_off = read_u32(cmap, rec_off + 4)? as usize;
            if let Some(sub) = cmap.get(sub_off..)
                && let Some(gid) = lookup_subtable(sub, code)
            {
                return Some(gid);
            }
        }
    }
    None
}

pub(crate) fn lookup_at_offset(cmap: &[u8], sub_off: usize, code: u32) -> Option<u16> {
    let sub = cmap.get(sub_off..)?;
    lookup_subtable(sub, code)
}

pub(crate) fn lookup_subtable(sub: &[u8], code: u32) -> Option<u16> {
    let fmt = read_u16(sub, 0)?;
    match fmt {
        0 => lookup_format0(sub, code),
        2 => lookup_format2(sub, code),
        4 => lookup_format4(sub, code),
        6 => lookup_format6(sub, code),
        10 => lookup_format10(sub, code),
        12 => lookup_format12_or_13(sub, code, false),
        13 => lookup_format12_or_13(sub, code, true),
        _ => None,
    }
}

fn lookup_format0(sub: &[u8], code: u32) -> Option<u16> {
    if code > 255 {
        return None;
    }
    let gid = u16::from(*sub.get(6 + code as usize)?);
    (gid != 0).then_some(gid)
}

fn lookup_format2(sub: &[u8], code: u32) -> Option<u16> {
    if code > 0xFFFF || sub.len() < 526 {
        return None;
    }

    let (sh_off, low_byte) = if code <= 0xFF {
        let key = read_u16(sub, 6 + (code as usize) * 2)? as usize;
        if key != 0 {
            return None;
        }
        (518usize, code as u16)
    } else {
        let high = (code >> 8) as usize;
        let low = (code & 0xFF) as u16;
        let key = read_u16(sub, 6 + high * 2)? as usize;
        if key == 0 {
            return None;
        }
        (518usize.checked_add(key)?, low)
    };

    let first_code = read_u16(sub, sh_off)?;
    let entry_count = read_u16(sub, sh_off.checked_add(2)?)?;
    let id_delta = read_i16(sub, sh_off.checked_add(4)?)?;
    let id_range_offset = read_u16(sub, sh_off.checked_add(6)?)? as usize;

    if low_byte < first_code {
        return None;
    }
    let idx = usize::from(low_byte - first_code);
    if idx >= usize::from(entry_count) {
        return None;
    }

    let entry_off = sh_off
        .checked_add(6)?
        .checked_add(id_range_offset)?
        .checked_add(idx.checked_mul(2)?)?;
    let raw_gid = read_u16(sub, entry_off)?;
    if raw_gid == 0 {
        return None;
    }
    let gid = raw_gid.wrapping_add(id_delta as u16);
    (gid != 0).then_some(gid)
}

fn lookup_format4(sub: &[u8], code: u32) -> Option<u16> {
    format4_raw(sub, code).filter(|gid| *gid != 0)
}

/// True when a format 4 subtable at `sub_off` has a real segment (not the closing `0xFFFF` one)
/// that sends `code` to glyph 0 by its delta: the font asks for its first glyph, which is not
/// the same as having no entry for the code.
pub(crate) fn maps_to_first_glyph(cmap: &[u8], sub_off: usize, code: u32) -> bool {
    cmap.get(sub_off..)
        .filter(|sub| read_u16(sub, 0) == Some(4) && code < 0xFFFF)
        .and_then(|sub| format4_raw(sub, code))
        == Some(0)
}

/// Format 4 lookup that keeps glyph 0 apart from "no segment": `Some(0)` only comes from a
/// delta segment covering the code.
fn format4_raw(sub: &[u8], code: u32) -> Option<u16> {
    if code > 0xFFFF {
        return None;
    }
    let c = code as u16;
    let seg_count_x2 = read_u16(sub, 6)? as usize;
    let seg_count = seg_count_x2 / 2;
    if seg_count == 0 {
        return None;
    }

    let seg_bytes = seg_count.checked_mul(2)?;
    let end_codes_off = 14usize;
    let start_codes_off = 16usize.checked_add(seg_bytes)?;
    let id_deltas_off = start_codes_off.checked_add(seg_bytes)?;
    let id_range_offsets_off = id_deltas_off.checked_add(seg_bytes)?;
    let header_end = id_range_offsets_off.checked_add(seg_bytes)?;
    if header_end > sub.len() {
        return None;
    }

    // Binary search for the first segment with endCode >= c.
    let mut lo = 0usize;
    let mut hi = seg_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let end_code = read_u16(sub, end_codes_off + mid * 2)?;
        if end_code < c {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= seg_count {
        return None;
    }

    let end_code = read_u16(sub, end_codes_off + lo * 2)?;
    let start_code = read_u16(sub, start_codes_off + lo * 2)?;
    if c < start_code || c > end_code {
        return None;
    }

    let id_delta = read_i16(sub, id_deltas_off + lo * 2)?;
    let iro_off = id_range_offsets_off + lo * 2;
    let iro = read_u16(sub, iro_off)? as usize;

    if iro == 0 {
        return Some(c.wrapping_add(id_delta as u16));
    }

    let delta_bytes = (usize::from(c) - usize::from(start_code)).checked_mul(2)?;
    let gid_off = iro_off.checked_add(iro)?.checked_add(delta_bytes)?;
    let raw_gid = read_u16(sub, gid_off)?;
    if raw_gid == 0 {
        return None;
    }
    let gid = raw_gid.wrapping_add(id_delta as u16);
    (gid != 0).then_some(gid)
}

fn lookup_format6(sub: &[u8], code: u32) -> Option<u16> {
    if code > 0xFFFF {
        return None;
    }
    let c = code as u16;
    let first_code = read_u16(sub, 6)?;
    let entry_count = read_u16(sub, 8)?;
    if c < first_code {
        return None;
    }
    let idx = usize::from(c - first_code);
    if idx >= usize::from(entry_count) {
        return None;
    }
    let off = 10usize.checked_add(idx.checked_mul(2)?)?;
    let gid = read_u16(sub, off)?;
    (gid != 0).then_some(gid)
}

fn lookup_format10(sub: &[u8], code: u32) -> Option<u16> {
    let start_char = read_u32(sub, 12)?;
    let num_chars = read_u32(sub, 16)?;
    if code < start_char {
        return None;
    }
    let idx = (code - start_char) as usize;
    if idx >= num_chars as usize {
        return None;
    }
    let off = 20usize.checked_add(idx.checked_mul(2)?)?;
    let gid = read_u16(sub, off)?;
    (gid != 0).then_some(gid)
}

fn lookup_format12_or_13(sub: &[u8], code: u32, constant: bool) -> Option<u16> {
    let declared = read_u32(sub, 12)? as usize;
    let max_possible = sub.len().saturating_sub(16) / 12;
    let count = declared.min(max_possible);
    if count == 0 {
        return None;
    }

    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let end_code = read_u32(sub, 16 + mid * 12 + 4)?;
        if end_code < code {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= count {
        return None;
    }

    let base = 16 + lo * 12;
    let start_code = read_u32(sub, base)?;
    let end_code = read_u32(sub, base + 4)?;
    if code < start_code || code > end_code {
        return None;
    }

    let start_gid = read_u32(sub, base + 8)?;
    let gid = if constant {
        start_gid
    } else {
        start_gid.checked_add(code - start_code)?
    };
    if gid == 0 || gid > u32::from(u16::MAX) {
        None
    } else {
        Some(gid as u16)
    }
}
