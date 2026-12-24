//! Tile geometry (Annex B.5 to B.9), packet order (B.12) and packet headers (B.10).

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

use crate::budget::Budget;
use crate::error::Error;
use crate::header::{CBLK_BYPASS, CBLK_TERMALL, Coding, Params, Quant, Siz, Volume};

const MARKER_SOP: [u8; 2] = [0xFF, 0x91];
const MARKER_EPH: [u8; 2] = [0xFF, 0x92];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BandKind {
    Ll,
    Hl,
    Lh,
    Hh,
}

impl BandKind {
    /// Whether the band holds the high-pass samples in the horizontal and vertical directions
    /// (`xob` and `yob` of equation B-15).
    pub fn high_pass(self) -> (bool, bool) {
        match self {
            BandKind::Ll => (false, false),
            BandKind::Hl => (true, false),
            BandKind::Lh => (false, true),
            BandKind::Hh => (true, true),
        }
    }

    /// Log2 of the sub-band gain (Table E.1).
    pub fn log2_gain(self) -> i32 {
        match self {
            BandKind::Ll => 0,
            BandKind::Hl | BandKind::Lh => 1,
            BandKind::Hh => 2,
        }
    }
}

/// `[x0, x1) × [y0, y1)`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Rect {
    pub x0: u64,
    pub y0: u64,
    pub x1: u64,
    pub y1: u64,
}

impl Rect {
    pub fn width(&self) -> usize {
        self.x1.saturating_sub(self.x0) as usize
    }

    pub fn height(&self) -> usize {
        self.y1.saturating_sub(self.y0) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn intersect(&self, other: &Rect) -> Rect {
        Rect {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }

    /// Cell `(cx, cy)` of the grid with cells of `2^ex × 2^ey` anchored at the origin.
    fn grid_cell(cx: u64, cy: u64, ex: u8, ey: u8) -> Rect {
        Rect {
            x0: cx << ex,
            y0: cy << ey,
            x1: (cx + 1) << ex,
            y1: (cy + 1) << ey,
        }
    }

    /// Divide by `2^shift`, rounding up.
    pub fn reduce(&self, shift: u8) -> Rect {
        Rect {
            x0: ceil_shift(self.x0, shift),
            y0: ceil_shift(self.y0, shift),
            x1: ceil_shift(self.x1, shift),
            y1: ceil_shift(self.y1, shift),
        }
    }

    /// Reference grid to component samples (equation B-12).
    pub fn subsample(&self, xrsiz: u8, yrsiz: u8) -> Rect {
        Rect {
            x0: self.x0.div_ceil(u64::from(xrsiz)),
            y0: self.y0.div_ceil(u64::from(yrsiz)),
            x1: self.x1.div_ceil(u64::from(xrsiz)),
            y1: self.y1.div_ceil(u64::from(yrsiz)),
        }
    }
}

/// `ceil(v / 2^shift)` for `v` below 2^33 and `shift` at most 32.
fn ceil_shift(v: u64, shift: u8) -> u64 {
    (v + ((1u64 << shift) - 1)) >> shift
}

/// Coefficients of a sub-band at decomposition level `nb >= 1` (equation B-15).
fn band_rect(tc: &Rect, nb: u8, kind: BandKind) -> Rect {
    let (xo, yo) = kind.high_pass();
    // ceil((v - 2^(nb-1) * o) / 2^nb), without going below zero.
    let coord = |v: u64, o: bool| (v + ((1u64 << nb) - 1) - (u64::from(o) << (nb - 1))) >> nb;
    Rect {
        x0: coord(tc.x0, xo),
        y0: coord(tc.y0, yo),
        x1: coord(tc.x1, xo),
        y1: coord(tc.y1, yo),
    }
}

/// What one packet adds to a code-block, cut where a codeword segment ends.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Chunk<'a> {
    pub data: &'a [u8],
    pub passes: u16,
    /// The coding passes bypass the arithmetic coder.
    pub raw: bool,
    /// The codeword segment ends with this chunk.
    pub ends_segment: bool,
    /// The codestream ended before all the bytes announced.
    pub truncated: bool,
}

#[derive(Debug, Default)]
pub(crate) struct CodeBlock<'a> {
    pub chunks: Vec<Chunk<'a>>,
    passes: u32,
    pub zero_planes: u8,
    lblock: u8,
    included: bool,
}

#[derive(Debug, Default)]
struct PrecinctBand<'a> {
    /// Region of the sub-band that belongs to the precinct.
    rect: Rect,
    /// First code-block, in the code-block grid.
    cbx0: u64,
    cby0: u64,
    cols: usize,
    rows: usize,
    inclusion: TagTree,
    zero_planes: TagTree,
    blocks: Vec<CodeBlock<'a>>,
}

type PrecinctBands<'a> = Vec<PrecinctBand<'a>>;

/// State of a precinct that has received packets.
#[derive(Debug, Default)]
struct Precinct<'a> {
    next_layer: u16,
    /// Created by the first packet that is not empty.
    bands: Option<Box<PrecinctBands<'a>>>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Band {
    pub kind: BandKind,
    /// Decomposition level.
    pub nb: u8,
    /// Index in the quantisation step table.
    pub index: usize,
    pub rect: Rect,
}

#[derive(Debug)]
pub(crate) struct Resolution<'a> {
    pub rect: Rect,
    /// LL, or HL, LH, HH.
    pub bands: Vec<Band>,
    ppx: u8,
    ppy: u8,
    /// First precinct, in the precinct grid.
    px0: u64,
    py0: u64,
    cols: u64,
    rows: u64,
    /// Grows as packets arrive, so an image header alone cannot make it large.
    precincts: Vec<Precinct<'a>>,
}

impl Resolution<'_> {
    fn num_precincts(&self) -> u64 {
        self.cols * self.rows
    }

    /// `None` before the first packet of the precinct.
    fn precinct(&self, index: u64) -> Option<&Precinct<'_>> {
        self.precincts.get(usize::try_from(index).ok()?)
    }

    fn next_layer(&self, precinct: u64) -> u16 {
        self.precinct(precinct).map_or(0, |p| p.next_layer)
    }
}

#[derive(Debug)]
pub(crate) struct TileComponent<'a> {
    pub coding: Arc<Coding>,
    pub quant: Arc<Quant>,
    pub roi_shift: u8,
    xrsiz: u8,
    yrsiz: u8,
    /// `coding.levels + 1` entries.
    pub resolutions: Vec<Resolution<'a>>,
}

/// One code-block with data, placed within its sub-band.
pub(crate) struct PlacedBlock<'t, 'a> {
    pub block: &'t CodeBlock<'a>,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl<'a> TileComponent<'a> {
    /// Visit the code-blocks of sub-band `band` of resolution `res` that have received data.
    pub fn for_each_block<'t>(
        &'t self,
        res: &'t Resolution<'a>,
        band_idx: usize,
        mut visit: impl FnMut(PlacedBlock<'t, 'a>),
    ) {
        let Some(band) = res.bands.get(band_idx) else {
            return;
        };
        let (ex, ey) = self.block_exponents(res);
        let bands = res.precincts.iter().filter_map(|p| p.bands.as_deref());
        for pb in bands.filter_map(|b| b.get(band_idx)) {
            for (row, blocks) in pb.blocks.chunks(pb.cols.max(1)).enumerate() {
                for (col, block) in blocks.iter().enumerate() {
                    if block.chunks.is_empty() {
                        continue;
                    }
                    let cell = Rect::grid_cell(pb.cbx0 + col as u64, pb.cby0 + row as u64, ex, ey)
                        .intersect(&pb.rect);
                    visit(PlacedBlock {
                        block,
                        x: (cell.x0 - band.rect.x0) as usize,
                        y: (cell.y0 - band.rect.y0) as usize,
                        width: cell.width(),
                        height: cell.height(),
                    });
                }
            }
        }
    }

    /// Effective code-block exponents: a code-block never spans precincts (equation B-17).
    fn block_exponents(&self, res: &Resolution<'_>) -> (u8, u8) {
        let (bpx, bpy) = res.band_precinct_exponents();
        (self.coding.xcb.min(bpx), self.coding.ycb.min(bpy))
    }
}

impl<'a> Resolution<'a> {
    /// Precinct exponents in the coordinates of the sub-bands.
    fn band_precinct_exponents(&self) -> (u8, u8) {
        let halved = u8::from(self.bands.len() > 1);
        (
            self.ppx.saturating_sub(halved),
            self.ppy.saturating_sub(halved),
        )
    }

    /// State of a precinct, created on first use. `None` when memory runs out.
    fn precinct_mut(
        &mut self,
        index: u64,
        budget: &mut Budget,
    ) -> Result<&mut Precinct<'a>, Error> {
        const TOO_MANY: Error = Error::LimitExceeded("precinct bookkeeping");
        let index = usize::try_from(index).map_err(|_| TOO_MANY)?;
        if index >= self.precincts.len() {
            let more = index - self.precincts.len() + 1;
            budget.alloc(more.saturating_mul(2 * size_of::<Precinct<'_>>()))?;
            self.precincts.resize_with(index + 1, Precinct::default);
        }
        self.precincts.get_mut(index).ok_or(TOO_MANY)
    }
}

/// Create the code-blocks and tag trees of precinct `index` of a resolution.
fn precinct_bands<'a>(
    bands: &[Band],
    (px, py): (u64, u64),
    (bpx, bpy): (u8, u8),
    (ex, ey): (u8, u8),
    budget: &mut Budget,
) -> Result<Box<PrecinctBands<'a>>, Error> {
    let cell = Rect::grid_cell(px, py, bpx, bpy);
    let mut out = Vec::with_capacity(bands.len());
    for band in bands {
        let rect = band.rect.intersect(&cell);
        if rect.is_empty() {
            out.push(PrecinctBand::default());
            continue;
        }
        let cbx0 = rect.x0 >> ex;
        let cby0 = rect.y0 >> ey;
        let cols = (ceil_shift(rect.x1, ex) - cbx0) as usize;
        let rows = (ceil_shift(rect.y1, ey) - cby0) as usize;
        // Two tag trees of at most 4/3 nodes per leaf (more in degenerate shapes: 2).
        let per_block = size_of::<CodeBlock<'_>>() + 4 * size_of::<TagNode>();
        let count = cols.saturating_mul(rows);
        budget.alloc(count.saturating_mul(per_block))?;
        out.push(PrecinctBand {
            rect,
            cbx0,
            cby0,
            cols,
            rows,
            inclusion: TagTree::new(cols, rows),
            zero_planes: TagTree::new(cols, rows),
            blocks: std::iter::repeat_with(CodeBlock::default)
                .take(count)
                .collect(),
        });
    }
    Ok(Box::new(out))
}

/// Coding parameters and packet state of one tile.
pub(crate) struct Tile<'a> {
    rect: Rect,
    params: Params,
    pub components: Vec<TileComponent<'a>>,
}

impl<'a> Tile<'a> {
    /// `None` when the work budget is spent.
    pub fn new(siz: &Siz, tile_idx: u32, params: Params, budget: &mut Budget) -> Option<Self> {
        let (x0, y0, x1, y1) = siz.tile_bounds(tile_idx);
        let rect = Rect { x0, y0, x1, y1 };
        let resolutions_count: u64 = params.coding.iter().map(|c| u64::from(c.levels) + 1).sum();
        budget.steps(8 * resolutions_count)?;
        let components = siz
            .components
            .iter()
            .zip(params.coding.iter().zip(&params.quant))
            .zip(&params.roi_shift)
            .map(|((info, (coding, quant)), &roi_shift)| {
                let tc = rect.subsample(info.xrsiz, info.yrsiz);
                TileComponent {
                    coding: Arc::clone(coding),
                    quant: Arc::clone(quant),
                    roi_shift,
                    xrsiz: info.xrsiz,
                    yrsiz: info.yrsiz,
                    resolutions: resolutions(&tc, coding),
                }
            })
            .collect();
        Some(Self {
            rect,
            params,
            components,
        })
    }

    pub fn uses_mct(&self) -> bool {
        self.params.global.mct
    }
}

/// Resolution levels of a tile-component (equations B-14 and B-16).
fn resolutions<'a>(tc: &Rect, coding: &Coding) -> Vec<Resolution<'a>> {
    let levels = coding.levels;
    let mut out = Vec::with_capacity(coding.precincts.len());
    for (r, &(ppx, ppy)) in (0..=levels).zip(&coding.precincts) {
        let rect = tc.reduce(levels - r);
        let bands = if r == 0 {
            vec![Band {
                kind: BandKind::Ll,
                nb: levels,
                index: 0,
                rect,
            }]
        } else {
            let nb = levels - r + 1;
            let first = 3 * usize::from(r) - 2;
            [BandKind::Hl, BandKind::Lh, BandKind::Hh]
                .into_iter()
                .enumerate()
                .map(|(i, kind)| Band {
                    kind,
                    nb,
                    index: first + i,
                    rect: band_rect(tc, nb, kind),
                })
                .collect()
        };
        let (px0, py0) = (rect.x0 >> ppx, rect.y0 >> ppy);
        let (cols, rows) = if rect.is_empty() {
            (0, 0)
        } else {
            (
                ceil_shift(rect.x1, ppx) - px0,
                ceil_shift(rect.y1, ppy) - py0,
            )
        };
        out.push(Resolution {
            rect,
            bands,
            ppx,
            ppy,
            px0,
            py0,
            cols,
            rows,
            precincts: Vec::new(),
        });
    }
    out
}

/// Tag tree node: the value found so far, doubled, plus 1 once it is final.
type TagNode = u32;

#[derive(Debug, Default)]
struct TagTree {
    nodes: Vec<TagNode>,
    /// `(first node, nodes per row)` of each level, leaves first.
    levels: Vec<(usize, usize)>,
}

/// Outcome of asking a tag tree whether a leaf is below a threshold.
enum TagAnswer {
    Below(u32),
    /// Every leaf under the node at this level that covers the leaf is at or above the threshold.
    NotBelow {
        level: usize,
    },
}

impl TagTree {
    fn new(cols: usize, rows: usize) -> Self {
        let mut levels = Vec::new();
        let mut total = 0;
        let (mut w, mut h) = (cols, rows);
        while w > 0 && h > 0 {
            levels.push((total, w));
            total += w * h;
            if w == 1 && h == 1 {
                break;
            }
            (w, h) = (w.div_ceil(2), h.div_ceil(2));
        }
        Self {
            nodes: vec![0; total],
            levels,
        }
    }

    /// Decode as much as needed to compare leaf `(x, y)` with `threshold` (Annex B.10.2).
    fn query(
        &mut self,
        x: usize,
        y: usize,
        threshold: u32,
        bits: &mut HeaderBits<'_>,
    ) -> Option<TagAnswer> {
        let mut low = 0;
        for (level, &(first, width)) in self.levels.iter().enumerate().rev() {
            let node = self
                .nodes
                .get_mut(first + (y >> level) * width + (x >> level))?;
            let mut known = *node & 1 != 0;
            let mut value = (*node >> 1).max(low);
            while !known && value < threshold {
                if bits.bit()? == 1 {
                    known = true;
                } else {
                    value += 1;
                }
            }
            *node = (value << 1) | u32::from(known);
            if value >= threshold {
                return Some(TagAnswer::NotBelow { level });
            }
            low = value;
        }
        Some(TagAnswer::Below(low))
    }
}

/// Bit reader for packet headers, with bit un-stuffing (Annex B.10.1).
struct HeaderBits<'a> {
    data: &'a [u8],
    pos: usize,
    current: u8,
    left: u8,
}

impl<'a> HeaderBits<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self {
            data,
            pos,
            current: 0,
            left: 0,
        }
    }

    /// `None` at the end of the data, or on a marker, which no packet header can contain.
    fn bit(&mut self) -> Option<u32> {
        if self.left == 0 {
            let next = *self.data.get(self.pos)?;
            self.left = if self.current == 0xFF { 7 } else { 8 };
            if self.left == 7 && next > 0x7F {
                return None;
            }
            self.current = next;
            self.pos += 1;
        }
        self.left -= 1;
        Some(u32::from(self.current >> self.left) & 1)
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }
        Some(value)
    }

    /// Position after the header: byte aligned, and past the byte stuffed after a final 0xFF.
    fn finish(self) -> usize {
        self.pos + usize::from(self.current == 0xFF)
    }

    /// Number of coding passes (Table B.4).
    fn passes(&mut self) -> Option<u32> {
        if self.bit()? == 0 {
            return Some(1);
        }
        if self.bit()? == 0 {
            return Some(2);
        }
        for (base, bits) in [(3, 2), (6, 5), (37, 7)] {
            let v = self.bits(bits)?;
            if v + 1 < 1 << bits || bits == 7 {
                return Some(base + v);
            }
        }
        None
    }
}

/// Coding pass `pass` of a code-block (0 is the first clean-up pass) bypasses the MQ coder.
fn is_raw_pass(pass: u32, style: u8) -> bool {
    style & CBLK_BYPASS != 0 && pass >= 10 && !pass.is_multiple_of(3)
}

/// The codeword segment ends after `pass` (Table D.9).
fn ends_segment(pass: u32, style: u8) -> bool {
    style & CBLK_TERMALL != 0 || (style & CBLK_BYPASS != 0 && pass >= 9 && pass % 3 != 1)
}

/// Contribution announced by a packet header, before its bytes are taken from the body.
struct Announced {
    band: usize,
    block: usize,
    passes: u16,
    len: usize,
    raw: bool,
    ends_segment: bool,
}

/// Read the part of a packet header that follows the "not empty" bit.
/// `None` means that the header is damaged.
fn read_packet_header(
    bands: &mut PrecinctBands<'_>,
    layer: u16,
    style: u8,
    bits: &mut HeaderBits<'_>,
    budget: &mut Budget,
    announced: &mut Vec<Announced>,
) -> Option<()> {
    let layer = u32::from(layer);
    for (band_idx, band) in bands.iter_mut().enumerate() {
        let mut row = 0;
        while row < band.rows {
            // Tag tree nodes that exclude everything below them are skipped as a whole, so the
            // work is in proportion to the bits read, not to the code-blocks announced.
            let mut skip = usize::BITS;
            let mut col = 0;
            while col < band.cols {
                budget.step()?;
                let block_idx = row * band.cols + col;
                let block = band.blocks.get_mut(block_idx)?;
                if block.included {
                    skip = 0;
                    if bits.bit()? == 0 {
                        col += 1;
                        continue;
                    }
                } else {
                    match band.inclusion.query(col, row, layer + 1, bits)? {
                        TagAnswer::NotBelow { level } => {
                            skip = skip.min(level as u32);
                            col = ((col >> level) + 1) << level;
                            continue;
                        }
                        TagAnswer::Below(_) => {}
                    }
                    skip = 0;
                    // No coefficient has more than 37 + 37 magnitude bits (guard and ROI included).
                    match band.zero_planes.query(col, row, 80, bits)? {
                        TagAnswer::Below(planes) => block.zero_planes = planes as u8,
                        TagAnswer::NotBelow { .. } => return None,
                    }
                    block.included = true;
                    block.lblock = 3;
                }
                read_contribution(block, style, bits, |passes, len, raw, ends_segment| {
                    announced.push(Announced {
                        band: band_idx,
                        block: block_idx,
                        passes,
                        len,
                        raw,
                        ends_segment,
                    });
                })?;
                col += 1;
            }
            row = match skip {
                usize::BITS.. => band.rows,
                level => ((row >> level) + 1) << level,
            };
        }
    }
    Some(())
}

/// Passes and codeword segment lengths of one included code-block (Annex B.10.6 and B.10.7).
fn read_contribution(
    block: &mut CodeBlock<'_>,
    style: u8,
    bits: &mut HeaderBits<'_>,
    mut push: impl FnMut(u16, usize, bool, bool),
) -> Option<()> {
    let mut remaining = bits.passes()?;
    while bits.bit()? == 1 {
        block.lblock += 1;
        if block.lblock > 31 {
            return None;
        }
    }
    while remaining > 0 {
        let first = block.passes;
        let mut count = 0;
        let ends = loop {
            let pass = first + count;
            count += 1;
            if ends_segment(pass, style) {
                break true;
            }
            if count == remaining {
                break false;
            }
        };
        let len_bits = u32::from(block.lblock) + count.ilog2();
        if len_bits > 31 {
            return None;
        }
        let len = bits.bits(len_bits)? as usize;
        push(count as u16, len, is_raw_pass(first, style), ends);
        block.passes = first.saturating_add(count);
        remaining -= count;
    }
    Some(())
}

/// Where the packet headers of a tile are.
pub(crate) enum HeaderSource {
    /// In the tile-part bodies, each before its packet body.
    InBody,
    /// Gathered from PPM or PPT marker segments.
    Packed(Vec<u8>),
}

/// Read the packets of a tile until the data ends, the progression ends, or damage is found.
///
/// Resolutions above `levels - reduce` are parsed but their data is not kept. The only error is a
/// memory limit: whatever was read before damage stays in `tile`.
pub(crate) fn read_packets<'a>(
    tile: &mut Tile<'a>,
    bodies: &[&'a [u8]],
    source: &HeaderSource,
    reduce: u8,
    budget: &mut Budget,
) -> Result<(), Error> {
    let global = tile.params.global;
    let max_levels = tile.components.iter().map(|c| c.coding.levels).max();
    let last_kept = max_levels.unwrap_or(0).saturating_sub(reduce);
    let whole = Volume {
        res_start: 0,
        res_end: 33,
        comp_start: 0,
        comp_end: tile.components.len() as u16,
        layer_end: global.layers,
        progression: global.progression,
    };
    let volumes = match tile.params.volumes.as_slice() {
        [] => vec![whole],
        list => list.to_vec(),
    };
    // With resolution as the outermost loop nothing useful follows the last resolution kept.
    let by_resolution = tile.params.volumes.is_empty() && matches!(global.progression, 1 | 2);

    let mut bodies = bodies.iter().copied();
    let mut body: &'a [u8] = bodies.next().unwrap_or(&[]);
    let mut header_pos = 0;
    let mut announced = Vec::new();

    for volume in volumes {
        let mut order = PacketOrder::new(volume, global.layers);
        while let Some(packet) = order.next(tile, budget) {
            if by_resolution && packet.res > last_kept {
                return Ok(());
            }
            // Packets never span tile-parts.
            while body.is_empty() {
                match bodies.next() {
                    Some(next) => body = next,
                    None if matches!(source, HeaderSource::InBody) => return Ok(()),
                    None => break,
                }
            }
            if body.starts_with(&MARKER_SOP) {
                body = body.get(6..).unwrap_or(&[]);
            }
            let headers = match source {
                HeaderSource::InBody => body,
                HeaderSource::Packed(data) => data,
            };
            let mut bits = HeaderBits::new(headers, header_pos);
            let Some(not_empty) = bits.bit() else {
                return Ok(());
            };

            let Some(tc) = tile.components.get_mut(usize::from(packet.comp)) else {
                return Ok(());
            };
            let keep = packet.res <= tc.coding.levels.saturating_sub(reduce);
            let style = tc.coding.cblk_style;
            let Some(res) = tc.resolutions.get(usize::from(packet.res)) else {
                return Ok(());
            };
            let block_exponents = tc.block_exponents(res);
            let Some(res) = tc.resolutions.get_mut(usize::from(packet.res)) else {
                return Ok(());
            };
            let precinct_pos = (
                res.px0 + packet.precinct % res.cols.max(1),
                res.py0 + packet.precinct / res.cols.max(1),
            );
            let band_exponents = res.band_precinct_exponents();
            let is_new = res
                .precinct(packet.precinct)
                .is_none_or(|p| p.bands.is_none());
            let mut created = None;
            if not_empty == 1 && is_new {
                created = Some(precinct_bands(
                    &res.bands,
                    precinct_pos,
                    band_exponents,
                    block_exponents,
                    budget,
                )?);
            }
            let precinct = res.precinct_mut(packet.precinct, budget)?;
            precinct.next_layer = packet.layer + 1;
            if created.is_some() {
                precinct.bands = created;
            }

            announced.clear();
            if not_empty == 1 {
                let Some(bands) = precinct.bands.as_deref_mut() else {
                    return Ok(());
                };
                let read = read_packet_header(
                    bands,
                    packet.layer,
                    style,
                    &mut bits,
                    budget,
                    &mut announced,
                );
                if read.is_none() {
                    // Everything after a damaged header is out of step.
                    return Ok(());
                }
            }
            let mut pos = bits.finish();
            if headers.get(pos..pos + 2) == Some(&MARKER_EPH) {
                pos += 2;
            }
            match source {
                HeaderSource::InBody => body = body.get(pos..).unwrap_or(&[]),
                HeaderSource::Packed(_) => header_pos = pos,
            }

            for part in &announced {
                let truncated = part.len > body.len();
                let (data, rest) = body.split_at(part.len.min(body.len()));
                body = rest;
                if keep {
                    budget.alloc(2 * size_of::<Chunk<'_>>())?;
                    if let Some(block) = precinct
                        .bands
                        .as_deref_mut()
                        .and_then(|b| b.get_mut(part.band))
                        .and_then(|b| b.blocks.get_mut(part.block))
                    {
                        block.chunks.push(Chunk {
                            data,
                            passes: part.passes,
                            raw: part.raw,
                            ends_segment: part.ends_segment,
                            truncated,
                        });
                    }
                }
                if truncated {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct Packet {
    layer: u16,
    res: u8,
    comp: u16,
    precinct: u64,
}

/// Next precinct of one tile-component resolution in a position-driven progression, ordered as the
/// loops of Annex B.12.1.3 to B.12.1.5 meet it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    y: u64,
    x: u64,
    comp: u16,
    res: u8,
    precinct: u64,
}

impl Position {
    fn of(tile: &Tile<'_>, comp: u16, res: u8, precinct: u64) -> Option<Self> {
        let tc = tile.components.get(usize::from(comp))?;
        let r = tc.resolutions.get(usize::from(res))?;
        if precinct >= r.num_precincts() {
            return None;
        }
        let level = tc.coding.levels - res;
        // Origin of the precinct on the reference grid; the first ones may start before the tile.
        let start = |cell: u64, exp: u8, sub: u8, lo: u64| {
            ((cell << exp << level) * u64::from(sub)).max(lo)
        };
        Some(Self {
            y: start(r.py0 + precinct / r.cols, r.ppy, tc.yrsiz, tile.rect.y0),
            x: start(r.px0 + precinct % r.cols, r.ppx, tc.xrsiz, tile.rect.x0),
            comp,
            res,
            precinct,
        })
    }
}

/// Packets of one progression volume that no earlier volume contained (Annex B.12).
struct PacketOrder {
    volume: Volume,
    layer: u16,
    /// Resolution or component of the loops that are not driven by position.
    res: u8,
    comp: u16,
    precinct: u64,
    heap: BinaryHeap<Reverse<Position>>,
    /// Next group of the outer loop of a position-driven progression.
    group: u16,
    current: Option<Position>,
}

impl PacketOrder {
    fn new(mut volume: Volume, layers: u16) -> Self {
        volume.layer_end = volume.layer_end.min(layers);
        Self {
            volume,
            layer: 0,
            res: volume.res_start,
            comp: volume.comp_start,
            precinct: 0,
            heap: BinaryHeap::new(),
            group: 0,
            current: None,
        }
    }

    /// `None` at the end of the volume or when the work budget is spent.
    fn next(&mut self, tile: &Tile<'_>, budget: &mut Budget) -> Option<Packet> {
        match self.volume.progression {
            0 => self.next_nested(tile, budget, false),
            1 => self.next_nested(tile, budget, true),
            _ => self.next_by_position(tile, budget),
        }
    }

    /// LRCP and, with `res_first`, RLCP.
    fn next_nested(
        &mut self,
        tile: &Tile<'_>,
        budget: &mut Budget,
        res_first: bool,
    ) -> Option<Packet> {
        let v = self.volume;
        loop {
            budget.step()?;
            let resolution = tile
                .components
                .get(usize::from(self.comp))
                .and_then(|tc| tc.resolutions.get(usize::from(self.res)));
            if let Some(res) = resolution
                && self.precinct < res.num_precincts()
            {
                let precinct = self.precinct;
                self.precinct += 1;
                if self.layer >= res.next_layer(precinct) {
                    return Some(Packet {
                        layer: self.layer,
                        res: self.res,
                        comp: self.comp,
                        precinct,
                    });
                }
                continue;
            }
            // Next component, then the two outer loops.
            self.precinct = 0;
            self.comp += 1;
            if self.comp < v.comp_end {
                continue;
            }
            self.comp = v.comp_start;
            if res_first {
                self.layer += 1;
                if self.layer >= v.layer_end {
                    self.layer = 0;
                    self.res += 1;
                    if self.res >= v.res_end {
                        return None;
                    }
                }
            } else {
                self.res += 1;
                if self.res >= v.res_end {
                    self.res = v.res_start;
                    self.layer += 1;
                    if self.layer >= v.layer_end {
                        return None;
                    }
                }
            }
        }
    }

    /// RPCL, PCRL and CPRL: a merge of the precinct sequences of all the tile-component
    /// resolutions in the group, by position on the reference grid.
    fn next_by_position(&mut self, tile: &Tile<'_>, budget: &mut Budget) -> Option<Packet> {
        let v = self.volume;
        loop {
            budget.step()?;
            if let Some(at) = self.current {
                let next_layer = tile
                    .components
                    .get(usize::from(at.comp))
                    .and_then(|tc| tc.resolutions.get(usize::from(at.res)))
                    .map_or(0, |r| r.next_layer(at.precinct));
                if next_layer < v.layer_end {
                    return Some(Packet {
                        layer: next_layer,
                        res: at.res,
                        comp: at.comp,
                        precinct: at.precinct,
                    });
                }
                self.heap
                    .extend(Position::of(tile, at.comp, at.res, at.precinct + 1).map(Reverse));
                self.current = None;
            }
            if let Some(Reverse(at)) = self.heap.pop() {
                self.current = Some(at);
                continue;
            }

            // Start the next resolution (RPCL), component (CPRL), or the only group (PCRL).
            let group = self.group;
            self.group += 1;
            let (resolutions, components) = match v.progression {
                2 if group < u16::from(v.res_end - v.res_start) => {
                    let r = v.res_start + group as u8;
                    (r..r + 1, v.comp_start..v.comp_end)
                }
                3 if group == 0 => (v.res_start..v.res_end, v.comp_start..v.comp_end),
                4 if group < v.comp_end - v.comp_start => {
                    let c = v.comp_start + group;
                    (v.res_start..v.res_end, c..c + 1)
                }
                _ => return None,
            };
            for comp in components {
                for res in resolutions.clone() {
                    budget.step()?;
                    self.heap
                        .extend(Position::of(tile, comp, res, 0).map(Reverse));
                }
            }
        }
    }
}
