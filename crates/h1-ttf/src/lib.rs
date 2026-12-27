#![forbid(unsafe_code)]

//! From-scratch TrueType / OpenType (`sfnt` and `ttcf`) parser and unhinted glyph outline
//! extractor for PDF rendering.
//!
//! # Outline convention
//! [`Font::outline`] emits coordinates in font units with the Y axis pointing up. Each contour
//! starts with [`OutlineSink::move_to`], emits all straight and quadratic segments via
//! [`OutlineSink::line_to`] and [`OutlineSink::quad_to`] returning to the contour start point,
//! and finishes with [`OutlineSink::close`]. Degenerate single-point contours are omitted during
//! emission (while retained in the point stream for composite anchor point matching).

mod cmap;
mod fit;
mod glyf;
mod hint;
mod named;
mod post;
mod reader;

use std::fmt;
use std::sync::{Arc, OnceLock};

use cmap::CmapCache;
use glyf::LocaFormat;
use post::PostIndex;
use reader::{read_i16, read_tag, read_u16, read_u32};

const SFNT_TRUETYPE: [u8; 4] = [0x00, 0x01, 0x00, 0x00];
const SFNT_APPLE_TRUE: [u8; 4] = *b"true";
const SFNT_OPENTYPE_CFF: [u8; 4] = *b"OTTO";
/// `magicNumber` of the `head` table.
const HEAD_MAGIC: u32 = 0x5F0F_3CF5;
const SFNT_COLLECTION: [u8; 4] = *b"ttcf";

/// Receiver for unhinted TrueType glyph outlines (in font units, Y up).
pub trait OutlineSink {
    fn move_to(&mut self, x: f32, y: f32);
    fn line_to(&mut self, x: f32, y: f32);
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32);
    fn close(&mut self);
}

/// Errors returned while parsing a font or extracting outlines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Input does not begin with a recognized sfnt or TrueType Collection signature.
    InvalidSignature,
    /// Collection header is malformed or truncated.
    InvalidCollection,
    /// Requested face index is out of range for the file or collection.
    FaceIndexOutOfRange,
    /// Table directory is missing, empty, or truncated before its declared records.
    InvalidTableDirectory,
    /// Font lacks all of `head`, `loca`, and `glyf`.
    MissingRequiredTables,
    /// Outline extraction was requested on a font without `glyf`/`loca` tables (e.g. CFF/OTTO).
    NoGlyfTable,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidSignature => write!(f, "unrecognized sfnt/ttcf signature"),
            Error::InvalidCollection => write!(f, "malformed TrueType Collection header"),
            Error::FaceIndexOutOfRange => write!(f, "font face index out of range"),
            Error::InvalidTableDirectory => write!(f, "missing or truncated sfnt table directory"),
            Error::MissingRequiredTables => {
                write!(f, "font is missing head, loca, and glyf tables")
            }
            Error::NoGlyfTable => write!(f, "font has no glyf/loca outline tables"),
        }
    }
}

impl std::error::Error for Error {}

/// A borrowed TrueType / OpenType font face.
///
/// Construction via [`Font::parse`] is `O(num_tables)` with no heap allocation or per-glyph work.
pub struct Font<'a> {
    data: &'a [u8],
    records: &'a [u8],
    num_tables: usize,
    records_sorted: bool,

    units_per_em: u16,
    num_glyphs: u16,
    ascender: i16,
    descender: i16,
    num_hmetrics: usize,

    loca: Option<&'a [u8]>,
    loca_format: LocaFormat,
    glyf: Option<&'a [u8]>,
    hmtx: Option<&'a [u8]>,
    cmap: Option<&'a [u8]>,
    cmap_cache: CmapCache,
    post: Option<&'a [u8]>,
    post_index: PostIndex<'a>,
    /// The font's programs, run the first time a glyph needs them. `None` inside if they cannot be run.
    programs: OnceLock<Option<Arc<hint::Programs>>>,
}

/// Where a font's tables lie in its bytes and what its header says ([`Font::plan`]). With it the
/// same bytes are read again ([`Font::again`]) without going through the table directory or
/// looking into any table.
#[derive(Clone, Debug)]
pub struct Plan {
    len: usize,
    records: (usize, usize),
    num_tables: usize,
    records_sorted: bool,
    units_per_em: u16,
    num_glyphs: u16,
    ascender: i16,
    descender: i16,
    num_hmetrics: usize,
    loca: Option<(usize, usize)>,
    loca_format: LocaFormat,
    glyf: Option<(usize, usize)>,
    hmtx: Option<(usize, usize)>,
    cmap: Option<(usize, usize)>,
    cmap_cache: CmapCache,
    post: Option<(usize, usize)>,
}

/// What running a font's programs left ([`Font::ran`]), to hand to the same font read again
/// ([`Font::resume`]): it has them run then, and need not run them once more.
#[derive(Clone)]
pub struct Ran(Option<Arc<hint::Programs>>);

impl fmt::Debug for Font<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Font")
            .field("num_tables", &self.num_tables)
            .field("units_per_em", &self.units_per_em)
            .field("num_glyphs", &self.num_glyphs)
            .field("has_glyf", &self.has_glyf())
            .field("ascender", &self.ascender)
            .field("descender", &self.descender)
            .finish()
    }
}

impl<'a> Font<'a> {
    /// Parse a font face from raw sfnt or TrueType Collection bytes.
    ///
    /// `index` selects a face within a `ttcf` collection (`0` for standalone font files).
    pub fn parse(data: &'a [u8], index: u32) -> Result<Font<'a>, Error> {
        let sfnt_offset = resolve_face_offset(data, index)?;
        let sig = read_tag(data, sfnt_offset).ok_or(Error::InvalidSignature)?;
        if sig != SFNT_TRUETYPE && sig != SFNT_APPLE_TRUE && sig != SFNT_OPENTYPE_CFF {
            return Err(Error::InvalidSignature);
        }

        let num_tables = usize::from(read_u16(data, sfnt_offset + 4).ok_or(Error::InvalidTableDirectory)?);
        if num_tables == 0 {
            return Err(Error::InvalidTableDirectory);
        }

        let records_start = sfnt_offset
            .checked_add(12)
            .ok_or(Error::InvalidTableDirectory)?;
        let records_len = num_tables
            .checked_mul(16)
            .ok_or(Error::InvalidTableDirectory)?;
        let records_end = records_start
            .checked_add(records_len)
            .ok_or(Error::InvalidTableDirectory)?;
        let records = data
            .get(records_start..records_end)
            .ok_or(Error::InvalidTableDirectory)?;

        let mut head: Option<&'a [u8]> = None;
        let mut maxp: Option<&'a [u8]> = None;
        let mut loca: Option<&'a [u8]> = None;
        let mut glyf: Option<&'a [u8]> = None;
        let mut hhea: Option<&'a [u8]> = None;
        let mut hmtx: Option<&'a [u8]> = None;
        let mut cmap: Option<&'a [u8]> = None;
        let mut post: Option<&'a [u8]> = None;
        let mut os2: Option<&'a [u8]> = None;

        let mut records_sorted = true;
        let mut prev_tag: Option<[u8; 4]> = None;

        for i in 0..num_tables {
            let off = i * 16;
            let tag = read_tag(records, off).ok_or(Error::InvalidTableDirectory)?;
            if let Some(prev) = prev_tag
                && tag <= prev
            {
                records_sorted = false;
            }
            prev_tag = Some(tag);

            let table_offset = read_u32(records, off + 8).ok_or(Error::InvalidTableDirectory)? as usize;
            let table_len = read_u32(records, off + 12).ok_or(Error::InvalidTableDirectory)? as usize;
            let slice = clamp_table_slice(data, table_offset, table_len);

            match &tag {
                b"head" if head.is_none() => head = slice,
                b"maxp" if maxp.is_none() => maxp = slice,
                b"loca" if loca.is_none() => loca = slice,
                b"glyf" if glyf.is_none() => glyf = slice,
                b"hhea" if hhea.is_none() => hhea = slice,
                b"hmtx" if hmtx.is_none() => hmtx = slice,
                b"cmap" if cmap.is_none() => cmap = slice,
                b"post" if post.is_none() => post = slice,
                b"OS/2" if os2.is_none() => os2 = slice,
                _ => {}
            }
        }

        if head.is_none() && loca.is_none() && glyf.is_none() {
            return Err(Error::MissingRequiredTables);
        }

        // `head`: unitsPerEm (fallback to 1000 only when head is missing/truncated or value is 0).
        let raw_upem = head.and_then(|h| read_u16(h, 18)).unwrap_or(0);
        // A `head` without its magic number, a legal unitsPerEm or a legal loca format is not a `head`: the
        // file is damaged (typically bytes lost in a corrupt stream, so every table past the
        // loss is shifted). Outlines read from it would be garbage, and the caller is better
        // served by a substitute font.
        if let Some(h) = head
            && h.len() >= 54
            && read_u32(h, 12) != Some(HEAD_MAGIC)
            && !(16..=16384).contains(&raw_upem)
            && !matches!(read_i16(h, 50), Some(0 | 1))
        {
            return Err(Error::MissingRequiredTables);
        }
        let units_per_em = if raw_upem == 0 { 1000 } else { raw_upem };
        let head_loca_fmt = head.and_then(|h| read_i16(h, 50));

        // `maxp` and `loca`: resolve loca format and num_glyphs (smaller of maxp and loca).
        let maxp_num_glyphs = maxp.and_then(|m| read_u16(m, 4));
        let (loca_format, num_glyphs) = match (loca, glyf) {
            (Some(loca_bytes), Some(glyf_bytes)) => {
                let fmt = glyf::detect_loca_format(
                    head_loca_fmt,
                    maxp_num_glyphs,
                    loca_bytes,
                    glyf_bytes.len(),
                );
                let loca_n = fmt.num_glyphs(loca_bytes);
                let n = match maxp_num_glyphs {
                    Some(mn) => mn.min(loca_n),
                    None => loca_n,
                };
                (fmt, n)
            }
            (Some(loca_bytes), None) => {
                let fmt = glyf::detect_loca_format(head_loca_fmt, maxp_num_glyphs, loca_bytes, 0);
                let n = maxp_num_glyphs.unwrap_or_else(|| fmt.num_glyphs(loca_bytes));
                (fmt, n)
            }
            (None, _) => {
                let fmt = match head_loca_fmt {
                    Some(0) => LocaFormat::Short,
                    _ => LocaFormat::Long,
                };
                (fmt, maxp_num_glyphs.unwrap_or(0))
            }
        };

        // `hhea` / `OS/2`: ascender, descender, numberOfHMetrics.
        let (ascender, descender) = resolve_vertical_metrics(hhea, os2);
        let num_hmetrics = match hhea.and_then(|h| read_u16(h, 34)) {
            Some(n) => usize::from(n),
            None => hmtx.map_or(0, |t| t.len() / 4),
        };

        let cmap_cache = cmap.map_or_else(CmapCache::empty, CmapCache::scan);

        Ok(Font {
            data,
            records,
            num_tables,
            records_sorted,
            units_per_em,
            num_glyphs,
            ascender,
            descender,
            num_hmetrics,
            loca,
            loca_format,
            glyf,
            hmtx,
            cmap,
            cmap_cache,
            post,
            post_index: PostIndex::new(),
            programs: OnceLock::new(),
        })
    }

    /// Where everything lies, to read these same bytes again with [`Font::again`].
    pub fn plan(&self) -> Plan {
        // Every table is a piece of `data`.
        let at = |part: &[u8]| {
            let from = (part.as_ptr() as usize).wrapping_sub(self.data.as_ptr() as usize);
            (from, from.wrapping_add(part.len()))
        };
        Plan {
            len: self.data.len(),
            records: at(self.records),
            num_tables: self.num_tables,
            records_sorted: self.records_sorted,
            units_per_em: self.units_per_em,
            num_glyphs: self.num_glyphs,
            ascender: self.ascender,
            descender: self.descender,
            num_hmetrics: self.num_hmetrics,
            loca: self.loca.map(at),
            loca_format: self.loca_format,
            glyf: self.glyf.map(at),
            hmtx: self.hmtx.map(at),
            cmap: self.cmap.map(at),
            cmap_cache: self.cmap_cache,
            post: self.post.map(at),
        }
    }

    /// Reads again the bytes that `plan` was made from: the font [`Font::parse`] gave for them,
    /// with nothing looked for. `None` if these cannot be those bytes.
    pub fn again(data: &'a [u8], plan: &Plan) -> Option<Font<'a>> {
        if data.len() != plan.len {
            return None;
        }
        let part = |at: Option<(usize, usize)>| match at {
            Some((a, b)) => data.get(a..b).map(Some),
            None => Some(None),
        };
        Some(Font {
            data,
            records: data.get(plan.records.0..plan.records.1)?,
            num_tables: plan.num_tables,
            records_sorted: plan.records_sorted,
            units_per_em: plan.units_per_em,
            num_glyphs: plan.num_glyphs,
            ascender: plan.ascender,
            descender: plan.descender,
            num_hmetrics: plan.num_hmetrics,
            loca: part(plan.loca)?,
            loca_format: plan.loca_format,
            glyf: part(plan.glyf)?,
            hmtx: part(plan.hmtx)?,
            cmap: part(plan.cmap)?,
            cmap_cache: plan.cmap_cache,
            post: part(plan.post)?,
            post_index: PostIndex::new(),
            programs: OnceLock::new(),
        })
    }

    /// Units per em from `head`, falling back to `1000` only if `head` is missing/truncated or zero.
    #[inline]
    pub fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    /// Number of glyphs in the font (the smaller of `maxp.numGlyphs` and `loca` when both exist).
    #[inline]
    pub fn num_glyphs(&self) -> u16 {
        self.num_glyphs
    }

    /// Raw bytes for an sfnt table by 4-byte tag, clamped to the input slice length.
    pub fn table(&self, tag: &[u8; 4]) -> Option<&'a [u8]> {
        if self.records_sorted {
            let mut lo = 0usize;
            let mut hi = self.num_tables;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let off = mid * 16;
                let rec_tag = read_tag(self.records, off)?;
                if &rec_tag < tag {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if lo < self.num_tables {
                let off = lo * 16;
                if read_tag(self.records, off).as_ref() == Some(tag) {
                    let table_offset = read_u32(self.records, off + 8)? as usize;
                    let table_len = read_u32(self.records, off + 12)? as usize;
                    return clamp_table_slice(self.data, table_offset, table_len);
                }
            }
            None
        } else {
            for i in 0..self.num_tables {
                let off = i * 16;
                if read_tag(self.records, off).as_ref() == Some(tag) {
                    let table_offset = read_u32(self.records, off + 8)? as usize;
                    let table_len = read_u32(self.records, off + 12)? as usize;
                    return clamp_table_slice(self.data, table_offset, table_len);
                }
            }
            None
        }
    }

    /// Returns `true` when both `glyf` and `loca` tables are present.
    #[inline]
    pub fn has_glyf(&self) -> bool {
        self.glyf.is_some() && self.loca.is_some()
    }

    /// Extract the unhinted outline for `glyph` in font units (Y up).
    ///
    /// Returns `Ok(false)` for an empty or out-of-range glyph, `Ok(true)` when contours were
    /// emitted, or `Err(Error::NoGlyfTable)` when the font has no `glyf`/`loca` tables.
    pub fn outline(&self, glyph: u16, sink: &mut dyn OutlineSink) -> Result<bool, Error> {
        let (Some(glyf), Some(loca)) = (self.glyf, self.loca) else {
            return Err(Error::NoGlyfTable);
        };
        let mut plain = glyf::collect(glyf, loca, self.loca_format, self.num_glyphs, glyph);
        // A glyph made of others that says with a program how they go together is drawn the program's way
        // when that is another glyph than the one its record lays.
        let fitted = if plain.programmed { fit::fitted(self, glyf, loca, glyph, &plain) } else { None };
        if fitted.is_none() {
            let start = f64::from(self.start(glyf, loca, glyph));
            if start != 0.0 {
                for point in &mut plain.points {
                    point.x -= start;
                }
            }
        }
        Ok(glyf::emit_outline(fitted.as_ref().unwrap_or(&plain), sink))
    }

    /// Where a glyph starts across, in the units of its outline, going by its own record alone: the left
    /// side of the box the font gives it, less the room the font leaves before it. Zero where the font does
    /// not give both.
    pub(crate) fn own_start(&self, glyph: u16, record: Option<&[u8]>) -> i32 {
        let side = record.filter(|record| read_i16(record, 0).is_some_and(|contours| contours != 0)).and_then(|record| read_i16(record, 2));
        match (side, self.bearing(glyph)) {
            (Some(side), Some(room)) => i32::from(side) - i32::from(room),
            _ => 0,
        }
    }

    /// Where a glyph starts across, in the units of its outline.
    ///
    /// The numbers of an outline are counted from the glyph's start, and in a font made with care that is
    /// where its numbers are zero. A font cut down without it may leave an outline at other numbers than
    /// the box and the room before it say, and then the box and the room are the ones to believe: it is
    /// by them that the font was laid out, and the outline is moved to start where they say. A glyph made
    /// of others may take its start from one of them, the last that says so.
    fn start(&self, glyf: &[u8], loca: &[u8], glyph: u16) -> i32 {
        let mut glyph = glyph;
        for _ in 0..glyf::MAX_COMPOSITE_DEPTH {
            let record = glyf::glyph_slice(glyf, loca, self.loca_format, self.num_glyphs, glyph);
            let made_of_others = record.is_some_and(|record| read_i16(record, 0).is_some_and(|contours| contours < 0));
            let lender = record
                .filter(|_| made_of_others)
                .and_then(|record| glyf::Parts::new(record).take(glyf::MAX_COMPOSITE_COMPONENTS).filter(|part| part.flags & glyf::USE_MY_METRICS != 0).last());
            match lender {
                Some(part) if part.glyph != glyph => glyph = part.glyph,
                _ => return self.own_start(glyph, record),
            }
        }
        0
    }

    /// The font's programs, after the two that run before any glyph's.
    fn programs(&self) -> Option<&hint::Programs> {
        let run = || {
            let table = |tag| self.table(tag).unwrap_or(&[]);
            hint::Programs::new(table(b"fpgm"), table(b"prep"), table(b"cvt "), self.table(b"maxp")?, self.units_per_em).map(Arc::new)
        };
        self.programs.get_or_init(run).as_deref()
    }

    /// What the font's programs left, if they have been run: see [`Ran`].
    pub fn ran(&self) -> Option<Ran> {
        self.programs.get().map(|p| Ran(p.clone()))
    }

    /// Takes the font's programs as run already: `ran` must come from these same bytes read before.
    pub fn resume(&self, ran: &Ran) {
        let _ = self.programs.set(ran.0.clone());
    }

    /// How far up a glyph's column starts and how far down it ends, for a glyph whose outline reaches up to
    /// `top`: from the font's vertical metrics, or from how far its lines reach up and down.
    fn up_and_down(&self, glyph: u16, top: i32) -> (i32, i32) {
        let known = || {
            let (vhea, vmtx) = (self.table(b"vhea")?, self.table(b"vmtx")?);
            let long = usize::from(read_u16(vhea, 34)?).min(vmtx.len() / 4);
            let g = usize::from(glyph);
            let tall = read_u16(vmtx, g.min(long.checked_sub(1)?) * 4)?;
            let bearing = if g < long { read_i16(vmtx, g * 4 + 2)? } else { read_i16(vmtx, long * 4 + (g - long) * 2)? };
            let start = top + i32::from(bearing);
            Some((start, start - i32::from(tall)))
        };
        known().unwrap_or((i32::from(self.ascender), i32::from(self.descender)))
    }

    /// Horizontal advance width from `hmtx`, applying the "last advance repeats" rule.
    pub fn advance_width(&self, glyph: u16) -> u16 {
        let Some(hmtx) = self.hmtx else {
            return 0;
        };
        if self.num_glyphs > 0 && glyph >= self.num_glyphs {
            return 0;
        }
        let avail = self.num_hmetrics.min(hmtx.len() / 4);
        if avail == 0 {
            return 0;
        }
        let idx = usize::from(glyph).min(avail - 1);
        read_u16(hmtx, idx * 4).unwrap_or(0)
    }

    /// Left side bearing from `hmtx`.
    pub fn left_side_bearing(&self, glyph: u16) -> i16 {
        self.bearing(glyph).unwrap_or(0)
    }

    /// The left side bearing `hmtx` holds for a glyph, where it holds one.
    fn bearing(&self, glyph: u16) -> Option<i16> {
        let hmtx = self.hmtx?;
        if self.num_glyphs > 0 && glyph >= self.num_glyphs {
            return None;
        }
        let g = usize::from(glyph);
        let avail = self.num_hmetrics.min(hmtx.len() / 4);
        if avail == 0 {
            return None;
        }
        if g < avail {
            read_i16(hmtx, g * 4 + 2)
        } else if g >= self.num_hmetrics {
            let off = self.num_hmetrics.checked_mul(4).and_then(|base| (g - self.num_hmetrics).checked_mul(2)?.checked_add(base))?;
            read_i16(hmtx, off)
        } else {
            None
        }
    }

    /// Glyph bounding box `[xMin, yMin, xMax, yMax]` from the `glyf` glyph header, if non-empty.
    pub fn glyph_bbox(&self, glyph: u16) -> Option<[i16; 4]> {
        let glyf = self.glyf?;
        let loca = self.loca?;
        glyf::glyph_bbox(glyf, loca, self.loca_format, self.num_glyphs, glyph)
    }

    /// All valid `cmap` subtables as `(platform_id, encoding_id, format)`.
    pub fn cmap_subtables(&self) -> Vec<(u16, u16, u16)> {
        self.cmap.map_or_else(Vec::new, cmap::list_subtables)
    }

    /// Look up a character code in a specific `(platform_id, encoding_id)` `cmap` subtable.
    pub fn glyph_index(&self, platform_id: u16, encoding_id: u16, code: u32) -> Option<u16> {
        let cmap = self.cmap?;
        cmap::lookup_by_platform(cmap, platform_id, encoding_id, code)
    }

    /// Look up a Unicode scalar value using the best available Unicode `cmap` subtable
    /// (`(3, 10)`, `(0, *)`, `(3, 1)`).
    pub fn glyph_for_unicode(&self, ch: u32) -> Option<u16> {
        let cmap = self.cmap?;
        let off = self.cmap_cache.unicode_offset?;
        cmap::lookup_at_offset(cmap, off, ch)
    }

    /// Look up a MacRoman byte code using the `(1, 0)` `cmap` subtable.
    pub fn glyph_for_mac_roman(&self, code: u8) -> Option<u16> {
        let cmap = self.cmap?;
        let off = self.cmap_cache.mac_roman_offset?;
        cmap::lookup_at_offset(cmap, off, u32::from(code))
    }

    /// Look up a symbol font code in the `(3, 0)` `cmap` subtable, trying
    /// `code`, `0xF000 + code`, `0xF100 + code`, and `0xF200 + code` in order.
    pub fn glyph_for_symbol(&self, code: u8) -> Option<u16> {
        let cmap = self.cmap?;
        let off = self.cmap_cache.symbol_offset?;
        let c = u32::from(code);
        cmap::lookup_at_offset(cmap, off, c)
            .or_else(|| cmap::lookup_at_offset(cmap, off, 0xF000 + c))
            .or_else(|| cmap::lookup_at_offset(cmap, off, 0xF100 + c))
            .or_else(|| cmap::lookup_at_offset(cmap, off, 0xF200 + c))
    }

    /// True when the `(3, 0)` subtable explicitly sends `0xF000 + code` (or `code`) to glyph 0.
    pub fn symbol_maps_to_first_glyph(&self, code: u8) -> bool {
        let (Some(cmap), Some(off)) = (self.cmap, self.cmap_cache.symbol_offset) else {
            return false;
        };
        let c = u32::from(code);
        cmap::maps_to_first_glyph(cmap, off, 0xF000 + c) || cmap::maps_to_first_glyph(cmap, off, c)
    }

    /// PostScript glyph name from `post` (formats 1.0, 2.0, 2.5).
    pub fn glyph_name(&self, glyph: u16) -> Option<String> {
        let post = self.post?;
        self.post_index.glyph_name(post, glyph)
    }

    /// Look up a glyph ID by PostScript name from `post` (formats 1.0, 2.0, 2.5).
    ///
    /// Lazily builds an `O(log n)` lookup index on first call for formats 2.0 / 2.5.
    pub fn glyph_by_name(&self, name: &str) -> Option<u16> {
        let post = self.post?;
        self.post_index.glyph_by_name(post, name)
    }

    /// Font ascender from `hhea`, falling back to `OS/2.sTypoAscender`, else `0`.
    #[inline]
    pub fn ascender(&self) -> i16 {
        self.ascender
    }

    /// Font descender from `hhea`, falling back to `OS/2.sTypoDescender`, else `0`.
    #[inline]
    pub fn descender(&self) -> i16 {
        self.descender
    }
}

fn resolve_face_offset(data: &[u8], index: u32) -> Result<usize, Error> {
    let sig = read_tag(data, 0).ok_or(Error::InvalidSignature)?;
    if sig == SFNT_COLLECTION {
        // TTC header: tag (4), majorVersion (2), minorVersion (2), numFonts (4), offsets[numFonts]
        let major = read_u16(data, 4).ok_or(Error::InvalidCollection)?;
        if major == 0 {
            return Err(Error::InvalidCollection);
        }
        let num_fonts = read_u32(data, 8).ok_or(Error::InvalidCollection)?;
        if num_fonts == 0 || index >= num_fonts {
            return Err(Error::FaceIndexOutOfRange);
        }
        let entry_off = (index as usize)
            .checked_mul(4)
            .and_then(|o| o.checked_add(12))
            .ok_or(Error::InvalidCollection)?;
        let face_off = read_u32(data, entry_off).ok_or(Error::InvalidCollection)? as usize;
        if face_off >= data.len() {
            return Err(Error::InvalidCollection);
        }
        // Reject nested collections.
        if read_tag(data, face_off) == Some(SFNT_COLLECTION) {
            return Err(Error::InvalidCollection);
        }
        Ok(face_off)
    } else if index != 0 {
        Err(Error::FaceIndexOutOfRange)
    } else {
        Ok(0)
    }
}

#[inline]
fn clamp_table_slice(data: &[u8], offset: usize, length: usize) -> Option<&[u8]> {
    if offset > data.len() || (offset == data.len() && length > 0) {
        return None;
    }
    let end = offset.saturating_add(length).min(data.len());
    data.get(offset..end)
}

fn resolve_vertical_metrics(hhea: Option<&[u8]>, os2: Option<&[u8]>) -> (i16, i16) {
    if let Some(h) = hhea
        && let (Some(asc), Some(desc)) = (read_i16(h, 4), read_i16(h, 6))
        && (asc != 0 || desc != 0)
    {
        return (asc, desc);
    }
    if let Some(o) = os2
        && let (Some(asc), Some(desc)) = (read_i16(o, 68), read_i16(o, 70))
    {
        return (asc, desc);
    }
    (0, 0)
}
