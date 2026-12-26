//! `loca` and `glyf` table parsing and unhinted quadratic outline extraction.

use crate::OutlineSink;
use crate::reader::{Cursor, f2dot14_to_f64, read_i16, read_u16, read_u32};

pub(crate) const MAX_COMPOSITE_DEPTH: usize = 32;
pub(crate) const MAX_COMPOSITE_COMPONENTS: usize = 1024;
pub(crate) const MAX_TOTAL_POINTS: usize = 65_536;

// Simple glyph point flags
const ON_CURVE_POINT: u8 = 0x01;
const X_SHORT_VECTOR: u8 = 0x02;
const Y_SHORT_VECTOR: u8 = 0x04;
const REPEAT_FLAG: u8 = 0x08;
const X_IS_SAME_OR_POSITIVE_SHORT: u8 = 0x10;
const Y_IS_SAME_OR_POSITIVE_SHORT: u8 = 0x20;

// Composite glyph component flags
const ARG_1_AND_2_ARE_WORDS: u16 = 0x0001;
const ARGS_ARE_XY_VALUES: u16 = 0x0002;
const WE_HAVE_A_SCALE: u16 = 0x0008;
const MORE_COMPONENTS: u16 = 0x0020;
const WE_HAVE_AN_X_AND_Y_SCALE: u16 = 0x0040;
const WE_HAVE_A_TWO_BY_TWO: u16 = 0x0080;
pub(crate) const WE_HAVE_INSTRUCTIONS: u16 = 0x0100;
pub(crate) const USE_MY_METRICS: u16 = 0x0200;
const SCALED_COMPONENT_OFFSET: u16 = 0x0800;
const UNSCALED_COMPONENT_OFFSET: u16 = 0x1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocaFormat {
    Short,
    Long,
}

impl LocaFormat {
    #[inline]
    pub(crate) fn entry_size(self) -> usize {
        match self {
            LocaFormat::Short => 2,
            LocaFormat::Long => 4,
        }
    }

    #[inline]
    pub(crate) fn num_glyphs(self, loca: &[u8]) -> u16 {
        let entries = loca.len() / self.entry_size();
        entries.saturating_sub(1).min(u16::MAX as usize) as u16
    }
}

#[inline]
fn read_loca_offset(loca: &[u8], fmt: LocaFormat, index: usize) -> Option<usize> {
    match fmt {
        LocaFormat::Short => {
            let off = index.checked_mul(2)?;
            let val = read_u16(loca, off)? as usize;
            Some(val * 2)
        }
        LocaFormat::Long => {
            let off = index.checked_mul(4)?;
            Some(read_u32(loca, off)? as usize)
        }
    }
}

/// O(1) spot-check whether `loca` entries interpreted as `fmt` are monotonic and in-bounds of `glyf`.
fn loca_looks_valid(loca: &[u8], fmt: LocaFormat, glyf_len: usize, min_glyphs: usize) -> bool {
    let entries = loca.len() / fmt.entry_size();
    if entries < min_glyphs.saturating_add(1) {
        return false;
    }
    let sample = entries.min(16);
    let mut prev = 0usize;
    for i in 0..sample {
        let Some(off) = read_loca_offset(loca, fmt, i) else {
            return false;
        };
        if off > glyf_len || (i > 0 && off < prev) {
            return false;
        }
        prev = off;
    }
    let Some(last) = read_loca_offset(loca, fmt, entries - 1) else {
        return false;
    };
    last <= glyf_len && last >= prev
}

/// Determine `loca` offset format, auto-correcting wrong `head.indexToLocFormat` when unambiguous.
pub(crate) fn detect_loca_format(
    head_fmt: Option<i16>,
    maxp_num_glyphs: Option<u16>,
    loca: &[u8],
    glyf_len: usize,
) -> LocaFormat {
    if let Some(n) = maxp_num_glyphs {
        let entries = n as usize + 1;
        let short_len = entries * 2;
        let long_len = entries * 4;
        let min_g = usize::from(n > 0);
        let short_ok = loca_looks_valid(loca, LocaFormat::Short, glyf_len, min_g);
        let long_ok = loca_looks_valid(loca, LocaFormat::Long, glyf_len, min_g);

        match head_fmt {
            Some(0) => {
                if loca.len() == short_len {
                    return LocaFormat::Short;
                }
                if loca.len() == long_len && (long_ok || !short_ok) {
                    return LocaFormat::Long;
                }
                if !short_ok && long_ok && loca.len() >= long_len {
                    return LocaFormat::Long;
                }
                return LocaFormat::Short;
            }
            Some(1) => {
                if loca.len() == long_len {
                    return LocaFormat::Long;
                }
                if loca.len() == short_len && (short_ok || !long_ok) {
                    return LocaFormat::Short;
                }
                if !long_ok && short_ok && loca.len() < long_len {
                    return LocaFormat::Short;
                }
                return LocaFormat::Long;
            }
            _ => {
                if loca.len() == long_len && (long_ok || !short_ok) {
                    return LocaFormat::Long;
                }
                if loca.len() == short_len && (short_ok || !long_ok) {
                    return LocaFormat::Short;
                }
                if long_ok && !short_ok {
                    return LocaFormat::Long;
                }
                if short_ok && !long_ok {
                    return LocaFormat::Short;
                }
                return if glyf_len > 131_070 || loca.len().is_multiple_of(4) {
                    LocaFormat::Long
                } else {
                    LocaFormat::Short
                };
            }
        }
    }

    match head_fmt {
        Some(0) => LocaFormat::Short,
        Some(1) => LocaFormat::Long,
        _ => {
            let short_ok = loca_looks_valid(loca, LocaFormat::Short, glyf_len, 1);
            let long_ok = loca_looks_valid(loca, LocaFormat::Long, glyf_len, 1);
            if long_ok && !short_ok {
                LocaFormat::Long
            } else if short_ok && !long_ok {
                LocaFormat::Short
            } else if glyf_len > 131_070 {
                LocaFormat::Long
            } else {
                LocaFormat::Short
            }
        }
    }
}

/// Return the raw `glyf` bytes for `glyph`, or `None` if empty or invalid/out-of-bounds.
pub(crate) fn glyph_slice<'a>(
    glyf: &'a [u8],
    loca: &[u8],
    fmt: LocaFormat,
    num_glyphs: u16,
    glyph: u16,
) -> Option<&'a [u8]> {
    if glyph >= num_glyphs {
        return None;
    }
    let idx = glyph as usize;
    let start = read_loca_offset(loca, fmt, idx)?;
    let mut end = read_loca_offset(loca, fmt, idx + 1)?;
    if end < start {
        // The table is not sorted (some subsetters store the glyphs in another order): the
        // glyph runs to the nearest offset after its own, or to the end of the data.
        end = (0..=usize::from(num_glyphs))
            .filter_map(|i| read_loca_offset(loca, fmt, i))
            .filter(|o| *o > start)
            .min()
            .unwrap_or(glyf.len());
    }
    let end = end.min(glyf.len());
    if start >= end {
        return None;
    }
    glyf.get(start..end)
}

pub(crate) fn glyph_bbox(
    glyf: &[u8],
    loca: &[u8],
    fmt: LocaFormat,
    num_glyphs: u16,
    glyph: u16,
) -> Option<[i16; 4]> {
    let slice = glyph_slice(glyf, loca, fmt, num_glyphs, glyph)?;
    if slice.len() < 10 {
        return None;
    }
    let num_contours = read_i16(slice, 0)?;
    if num_contours == 0 {
        return None;
    }
    Some([
        read_i16(slice, 2)?,
        read_i16(slice, 4)?,
        read_i16(slice, 6)?,
        read_i16(slice, 8)?,
    ])
}

#[derive(Clone, Copy)]
pub(crate) struct Point {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) on_curve: bool,
}

#[derive(Default)]
pub(crate) struct GlyphBuilder {
    pub(crate) points: Vec<Point>,
    pub(crate) contour_ends: Vec<usize>,
    /// The glyph is made of others and says, with a program of its own, how they go together.
    pub(crate) programmed: bool,
}

pub(crate) struct OutlineBudget {
    pub(crate) components_left: usize,
    pub(crate) points_left: usize,
    pub(crate) visited: Vec<u16>,
}

impl OutlineBudget {
    pub(crate) fn new() -> OutlineBudget {
        OutlineBudget {
            components_left: MAX_COMPOSITE_COMPONENTS,
            points_left: MAX_TOTAL_POINTS,
            visited: Vec::with_capacity(8),
        }
    }
}

/// Collect the unhinted outline of `glyph`, as its points and where its contours end.
pub(crate) fn collect(glyf: &[u8], loca: &[u8], fmt: LocaFormat, num_glyphs: u16, glyph: u16) -> GlyphBuilder {
    let mut builder = GlyphBuilder::default();
    collect_glyph(glyf, loca, fmt, num_glyphs, glyph, &mut builder, &mut OutlineBudget::new());
    builder
}

fn collect_glyph(
    glyf: &[u8],
    loca: &[u8],
    fmt: LocaFormat,
    num_glyphs: u16,
    glyph: u16,
    out: &mut GlyphBuilder,
    budget: &mut OutlineBudget,
) {
    if budget.visited.len() >= MAX_COMPOSITE_DEPTH || budget.visited.contains(&glyph) {
        return;
    }
    let Some(slice) = glyph_slice(glyf, loca, fmt, num_glyphs, glyph) else {
        return;
    };
    let Some(num_contours) = read_i16(slice, 0) else {
        return;
    };
    if num_contours == 0 {
        return;
    }

    budget.visited.push(glyph);
    if num_contours > 0 {
        decode_simple_glyph(slice, num_contours as usize, out, budget);
    } else {
        decode_composite_glyph(glyf, loca, fmt, num_glyphs, slice, out, budget);
    }
    budget.visited.pop();
}

pub(crate) fn decode_simple_glyph(
    slice: &[u8],
    num_contours: usize,
    out: &mut GlyphBuilder,
    budget: &mut OutlineBudget,
) {
    let Some(end_pts_bytes) = num_contours.checked_mul(2) else {
        return;
    };
    let Some(instr_len_off) = 10usize.checked_add(end_pts_bytes) else {
        return;
    };
    let Some(instr_len) = read_u16(slice, instr_len_off) else {
        return;
    };
    let Some(data_start) = instr_len_off
        .checked_add(2)
        .and_then(|o| o.checked_add(instr_len as usize))
    else {
        return;
    };
    if data_start > slice.len() {
        return;
    }

    let Some(last_end_pt) = read_u16(slice, 10 + (num_contours - 1) * 2) else {
        return;
    };
    let num_points = last_end_pt as usize + 1;
    if num_points > budget.points_left {
        return;
    }

    let mut cursor = Cursor::with_offset(slice, data_start);

    // Decode RLE flags. Start with a small capacity bounded by remaining bytes to prevent
    // attacker-controlled allocation from tiny truncated glyphs.
    let initial_cap = num_points
        .min(cursor.remaining().saturating_mul(2))
        .min(256);
    let mut flags = Vec::with_capacity(initial_cap);
    while flags.len() < num_points {
        let Some(flag) = cursor.read_u8() else {
            return;
        };
        flags.push(flag);
        if (flag & REPEAT_FLAG) != 0 {
            let Some(repeat) = cursor.read_u8() else {
                return;
            };
            let count = (repeat as usize).min(num_points - flags.len());
            flags.resize(flags.len() + count, flag);
        }
    }

    // Decode X coordinates (accumulated in i64 so overflow is impossible).
    let mut xs = Vec::with_capacity(num_points);
    let mut x = 0i64;
    for &flag in &flags {
        let short = (flag & X_SHORT_VECTOR) != 0;
        let same_or_pos = (flag & X_IS_SAME_OR_POSITIVE_SHORT) != 0;
        let dx: i64 = match (short, same_or_pos) {
            (true, true) => {
                let Some(v) = cursor.read_u8() else { return };
                i64::from(v)
            }
            (true, false) => {
                let Some(v) = cursor.read_u8() else { return };
                -i64::from(v)
            }
            (false, true) => 0,
            (false, false) => {
                let Some(v) = cursor.read_i16() else { return };
                i64::from(v)
            }
        };
        x += dx;
        xs.push(x);
    }

    // Decode Y coordinates. If truncated mid-Y, retain any complete contours.
    let base_pt = out.points.len();
    out.points.reserve(num_points.min(cursor.remaining().saturating_add(num_points / 2)));
    let mut y = 0i64;
    let mut complete_points = 0usize;
    for (&flag, &px) in flags.iter().zip(xs.iter()) {
        let short = (flag & Y_SHORT_VECTOR) != 0;
        let same_or_pos = (flag & Y_IS_SAME_OR_POSITIVE_SHORT) != 0;
        let dy: i64 = match (short, same_or_pos) {
            (true, true) => {
                let Some(v) = cursor.read_u8() else { break };
                i64::from(v)
            }
            (true, false) => {
                let Some(v) = cursor.read_u8() else { break };
                -i64::from(v)
            }
            (false, true) => 0,
            (false, false) => {
                let Some(v) = cursor.read_i16() else { break };
                i64::from(v)
            }
        };
        y += dy;
        out.points.push(Point {
            x: px as f64,
            y: y as f64,
            on_curve: (flag & ON_CURVE_POINT) != 0,
        });
        complete_points += 1;
    }

    budget.points_left = budget.points_left.saturating_sub(complete_points);

    let mut prev_end: Option<usize> = None;
    for c in 0..num_contours {
        let Some(end_pt) = read_u16(slice, 10 + c * 2) else {
            break;
        };
        let end_pt = end_pt as usize;
        if end_pt >= complete_points {
            break;
        }
        if prev_end.is_some_and(|pe| end_pt <= pe) {
            continue;
        }
        out.contour_ends.push(base_pt + end_pt);
        prev_end = Some(end_pt);
    }

    // Trim any trailing points belonging to an incomplete final contour.
    let kept = prev_end.map_or(0, |pe| pe + 1);
    out.points.truncate(base_pt + kept);
}

/// One of the glyphs another is made of, and how it is laid.
pub(crate) struct Part {
    pub(crate) flags: u16,
    pub(crate) glyph: u16,
    /// The two values that say where it goes, read as lengths and as the numbers of two points.
    pub(crate) lengths: [i32; 2],
    pub(crate) points: [usize; 2],
    /// `[x', y'] = [a*x + c*y, b*x + d*y]`, as `[a, b, c, d]`.
    pub(crate) by: [f64; 4],
}

impl Part {
    /// Where the part goes: by the lengths its record gives, or so that one of its points (`mine`) lands on
    /// one of those laid before it (`theirs`).
    pub(crate) fn offset(&self, theirs: Option<(f64, f64)>, mine: Option<(f64, f64)>) -> (f64, f64) {
        let [a, b, c, d] = self.by;
        if (self.flags & ARGS_ARE_XY_VALUES) != 0 {
            let dx = f64::from(self.lengths[0]);
            let dy = f64::from(self.lengths[1]);
            let scaled = (self.flags & SCALED_COMPONENT_OFFSET) != 0 && (self.flags & UNSCALED_COMPONENT_OFFSET) == 0;
            if scaled { (a * dx + c * dy, b * dx + d * dy) } else { (dx, dy) }
        } else if let (Some(theirs), Some(mine)) = (theirs, mine) {
            (theirs.0 - mine.0, theirs.1 - mine.1)
        } else {
            (0.0, 0.0)
        }
    }
}

/// The parts of a glyph made of others, in the order its record gives them.
pub(crate) struct Parts<'a> {
    cursor: Cursor<'a>,
    more: bool,
    /// The record was read to its last part, and not cut short.
    pub(crate) whole: bool,
}

impl<'a> Parts<'a> {
    pub(crate) fn new(slice: &'a [u8]) -> Parts<'a> {
        Parts { cursor: Cursor::with_offset(slice, 10), more: true, whole: false }
    }

    /// How much of the record comes after the parts read so far.
    pub(crate) fn rest(&self) -> usize {
        self.cursor.remaining()
    }
}

impl Iterator for Parts<'_> {
    type Item = Part;

    fn next(&mut self) -> Option<Part> {
        if !std::mem::take(&mut self.more) {
            return None;
        }
        let cursor = &mut self.cursor;
        let flags = cursor.read_u16()?;
        let glyph = cursor.read_u16()?;
        let (lengths, points) = if (flags & ARG_1_AND_2_ARE_WORDS) != 0 {
            let (a1, a2) = (cursor.read_u16()?, cursor.read_u16()?);
            ([a1 as i16 as i32, a2 as i16 as i32], [a1 as usize, a2 as usize])
        } else {
            let (a1, a2) = (cursor.read_u8()?, cursor.read_u8()?);
            ([a1 as i8 as i32, a2 as i8 as i32], [a1 as usize, a2 as usize])
        };

        let (mut a, mut b, mut c, mut d) = (1.0f64, 0.0f64, 0.0f64, 1.0f64);
        if (flags & WE_HAVE_A_SCALE) != 0 {
            let sf = f2dot14_to_f64(cursor.read_i16()?);
            a = sf;
            d = sf;
        } else if (flags & WE_HAVE_AN_X_AND_Y_SCALE) != 0 {
            let (sx, sy) = (cursor.read_i16()?, cursor.read_i16()?);
            a = f2dot14_to_f64(sx);
            d = f2dot14_to_f64(sy);
        } else if (flags & WE_HAVE_A_TWO_BY_TWO) != 0 {
            let (xscale, scale01, scale10, yscale) =
                (cursor.read_i16()?, cursor.read_i16()?, cursor.read_i16()?, cursor.read_i16()?);
            a = f2dot14_to_f64(xscale);
            b = f2dot14_to_f64(scale01);
            c = f2dot14_to_f64(scale10);
            d = f2dot14_to_f64(yscale);
        }
        self.more = (flags & MORE_COMPONENTS) != 0;
        self.whole = !self.more;
        Some(Part { flags, glyph, lengths, points, by: [a, b, c, d] })
    }
}

fn decode_composite_glyph(
    glyf: &[u8],
    loca: &[u8],
    fmt: LocaFormat,
    num_glyphs: u16,
    slice: &[u8],
    out: &mut GlyphBuilder,
    budget: &mut OutlineBudget,
) {
    let mut parts = Parts::new(slice);

    loop {
        if budget.components_left == 0 {
            break;
        }
        let Some(part) = parts.next() else {
            break;
        };
        budget.components_left -= 1;
        out.programmed |= (part.flags & WE_HAVE_INSTRUCTIONS) != 0;
        let [a, b, c, d] = part.by;

        // Collect the component into its own local builder so nested point-matching
        // indices are resolved relative to that component's own point stream.
        let mut child = GlyphBuilder::default();
        collect_glyph(glyf, loca, fmt, num_glyphs, part.glyph, &mut child, budget);
        out.programmed |= child.programmed;

        if !child.points.is_empty() {
            // Apply linear 2x2 transform: [x', y'] = [a*x + c*y, b*x + d*y].
            for p in &mut child.points {
                let nx = a * p.x + c * p.y;
                let ny = b * p.x + d * p.y;
                p.x = nx;
                p.y = ny;
            }

            // Compute translation: either XY offset (scaled or unscaled) or anchor point match.
            let (tx, ty) = part.offset(
                out.points.get(part.points[0]).map(|p| (p.x, p.y)),
                child.points.get(part.points[1]).map(|p| (p.x, p.y)),
            );

            let base = out.points.len();
            out.points.reserve(child.points.len());
            for mut p in child.points {
                p.x += tx;
                p.y += ty;
                out.points.push(p);
            }
            out.contour_ends.reserve(child.contour_ends.len());
            for end in child.contour_ends {
                out.contour_ends.push(base + end);
            }
        }
    }
}

pub(crate) fn emit_outline(builder: &GlyphBuilder, sink: &mut dyn OutlineSink) -> bool {
    let mut emitted_any = false;
    let mut start_idx = 0usize;

    for &end_idx in &builder.contour_ends {
        if end_idx >= builder.points.len() || end_idx < start_idx {
            continue;
        }
        let pts = &builder.points[start_idx..=end_idx];
        start_idx = end_idx + 1;

        // Skip degenerate 1-point contours (often left by font editors as anchor points).
        if pts.len() < 2 {
            continue;
        }
        if !pts
            .iter()
            .all(|p| (p.x as f32).is_finite() && (p.y as f32).is_finite())
        {
            continue;
        }

        let first = pts[0];
        let last = pts[pts.len() - 1];
        let (start, walk): ((f64, f64), &[Point]) = if first.on_curve {
            ((first.x, first.y), &pts[1..])
        } else if last.on_curve {
            ((last.x, last.y), &pts[..pts.len() - 1])
        } else {
            (((last.x + first.x) * 0.5, (last.y + first.y) * 0.5), pts)
        };

        let sx = start.0 as f32;
        let sy = start.1 as f32;
        if !sx.is_finite() || !sy.is_finite() {
            continue;
        }

        sink.move_to(sx, sy);
        let mut prev_off: Option<(f64, f64)> = None;
        let mut cur = start;

        for p in walk {
            if p.on_curve {
                if let Some((cx, cy)) = prev_off.take() {
                    sink.quad_to(cx as f32, cy as f32, p.x as f32, p.y as f32);
                } else {
                    sink.line_to(p.x as f32, p.y as f32);
                }
                cur = (p.x, p.y);
            } else {
                if let Some((cx, cy)) = prev_off {
                    let mx = (cx + p.x) * 0.5;
                    let my = (cy + p.y) * 0.5;
                    sink.quad_to(cx as f32, cy as f32, mx as f32, my as f32);
                    cur = (mx, my);
                }
                prev_off = Some((p.x, p.y));
            }
        }

        if let Some((cx, cy)) = prev_off {
            sink.quad_to(cx as f32, cy as f32, sx, sy);
        } else if cur != start {
            sink.line_to(sx, sy);
        }

        sink.close();
        emitted_any = true;
    }

    emitted_any
}
