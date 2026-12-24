//! Tier-1 decoding of code-blocks: the bit-plane coding passes of ITU-T T.800 Annex D.
//!
//! Coefficients are visited in stripes of four rows, column by column. The state of the four
//! coefficients of a stripe column is kept in one flag word, together with a copy of what the
//! contexts need to know about their neighbours:
//!
//! * bits 0..18: significance of the 3 × 6 neighbourhood, row by row from the row above the stripe,
//!   each row as left, own, right column;
//! * bits 18..24: sign of the own column, from the row above the stripe to the row below it;
//! * bits 24..28: the coefficient has been refined at least once;
//! * bits 28..32: the coefficient was coded in the significance pass of this bit-plane.

use crate::dwt::Sample;
use crate::header::{CBLK_RESET, CBLK_SEGSYM, CBLK_VSC};
use crate::mq::{Context, Mq, RawBits, SENTINEL, context};
use crate::packet::{BandKind, CodeBlock};

/// Bytes that a codeword segment may be decoded beyond its end. Encoders drop trailing 1 bits, and
/// passes that find nothing new can do with little else; more than this is noise, and would let a
/// few bytes of a hostile file keep the decoder busy.
const MAX_OVERRUN: usize = 1024;

const CTX_RUN: usize = 17;
const CTX_UNIFORM: usize = 18;

/// Initial states (Table D.7). The size lets a 5-bit index go unchecked.
const INITIAL_CONTEXTS: [Context; 32] = {
    let mut table = [context(0); 32];
    table[0] = context(4);
    table[CTX_RUN] = context(3);
    table[CTX_UNIFORM] = context(46);
    table
};

/// Significance contexts (Table D.1) by the 3 × 3 significance pattern, for LL and LH bands, HL
/// bands, and HH bands.
static ZERO_CODING: [[u8; 512]; 3] = {
    let mut table = [[0; 512]; 3];
    let mut f = 0;
    while f < 512 {
        let d = (f & 1) + (f >> 2 & 1) + (f >> 6 & 1) + (f >> 8 & 1);
        let h = (f >> 3 & 1) + (f >> 5 & 1);
        let v = (f >> 1 & 1) + (f >> 7 & 1);
        table[0][f] = primary_context(h, v, d);
        table[1][f] = primary_context(v, h, d);
        table[2][f] = match (d, h + v) {
            (0, hv) => {
                if hv >= 2 {
                    2
                } else {
                    hv as u8
                }
            }
            (1, 0) => 3,
            (1, 1) => 4,
            (1, _) => 5,
            (2, 0) => 6,
            (2, _) => 7,
            _ => 8,
        };
        f += 1;
    }
    table
};

const fn primary_context(h: usize, v: usize, d: usize) -> u8 {
    match (h, v, d) {
        (2, _, _) => 8,
        (1, 0, 0) => 5,
        (1, 0, _) => 6,
        (1, _, _) => 7,
        (_, 2, _) => 4,
        (_, 1, _) => 3,
        (_, _, 0) => 0,
        (_, _, 1) => 1,
        _ => 2,
    }
}

/// Sign contexts (Tables D.2 and D.3), with the XOR bit in bit 7. The index holds, for the north,
/// west, east and south neighbours in this order, a sign bit and a significance bit.
static SIGN_CODING: [u8; 256] = {
    const fn contribution(key: usize, neighbour: usize) -> i32 {
        match key >> (2 * neighbour) & 3 {
            2 => 1,
            3 => -1,
            _ => 0,
        }
    }
    let mut table = [0; 256];
    let mut key = 0;
    while key < 256 {
        let v = contribution(key, 0) + contribution(key, 3);
        let h = contribution(key, 1) + contribution(key, 2);
        let (h, v) = (h.signum(), v.signum());
        let flip = h < 0 || (h == 0 && v < 0);
        let v = if flip { -v } else { v };
        let ctx = match (h, v) {
            (0, 0) => 9,
            (0, _) => 10,
            (_, -1) => 11,
            (_, 0) => 12,
            _ => 13,
        };
        table[key] = ctx | (flip as u8) << 7;
        key += 1;
    }
    table
};

const SIGNIFICANCE: u32 = 0x3FFFF;
const VISITED: u32 = 0xF << 28;
/// The eight neighbours in a 3 × 3 pattern.
const NEIGHBOURS: u32 = 0x1EF;

// A set of rows of a stripe column is a word with the bit of row `r` at position `3 * r`, the
// distance between rows in the significance bits. `at` stands for `3 * r` below.

/// The rows of a stripe with `count` rows.
fn first_rows(count: usize) -> u32 {
    0o1111 >> (3 * (4 - count.min(4)))
}

/// Rows whose coefficient is significant.
#[inline(always)]
fn significant_rows(f: u32) -> u32 {
    f >> 4 & 0o1111
}

/// Rows whose coefficient or one of its neighbours is significant.
#[inline(always)]
fn active_rows(f: u32) -> u32 {
    let any = f | f >> 1 | f >> 2;
    (any | any >> 3 | any >> 6) & 0o1111
}

/// Rows coded in the significance pass.
#[inline(always)]
fn visited_rows(f: u32) -> u32 {
    let v = f >> 28;
    (v & 1) | (v & 2) << 2 | (v & 4) << 4 | (v & 8) << 6
}

/// Take the first row out of the set: `3 * row`.
#[inline(always)]
fn pop_row(rows: &mut u32) -> Option<u32> {
    let at = rows.trailing_zeros();
    *rows &= rows.wrapping_sub(1);
    (at < 12).then_some(at)
}

/// Coefficient being decoded: sign in the top bit, then twice the magnitude including half of the
/// last bit-plane decoded, so that a partly decoded value is the middle of its interval.
pub(crate) trait Word: Copy + Default {
    /// First bit-plane that fits.
    const MAX_PLANE: u32;
    fn new(plane: u32, negative: u32) -> Self;
    fn refine(self, plane: u32, bit: u32) -> Self;
    /// `(twice the magnitude, negative)`.
    fn split(self) -> (u64, bool);
}

macro_rules! word {
    ($t:ty) => {
        impl Word for $t {
            const MAX_PLANE: u32 = <$t>::BITS - 3;

            #[inline(always)]
            fn new(plane: u32, negative: u32) -> Self {
                (3 << plane) | (negative as $t) << (<$t>::BITS - 1)
            }

            #[inline(always)]
            fn refine(self, plane: u32, bit: u32) -> Self {
                // The half that was assumed becomes the bit decoded, followed by a new half.
                (self ^ ((bit ^ 1) as $t) << (plane + 1)) | 1 << plane
            }

            #[inline(always)]
            fn split(self) -> (u64, bool) {
                let sign: $t = 1 << (<$t>::BITS - 1);
                (u64::from(self & !sign), self & sign != 0)
            }
        }
    };
}

word!(u32);
word!(u64);

/// Reusable buffers for decoding code-blocks.
#[derive(Default)]
pub(crate) struct Workspace {
    flags: Vec<u32>,
    narrow: Vec<u32>,
    wide: Vec<u64>,
    segment: Vec<u8>,
}

/// What Tier-1 has to know about the sub-band of a code-block.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlockParams {
    pub kind: BandKind,
    pub style: u8,
    /// `Mb`: magnitude bit-planes of the sub-band, without ROI up-shift.
    pub planes: u32,
    pub roi_shift: u32,
}

impl Workspace {
    /// Decode a code-block into `out`, row by row. `out` is left empty when nothing was decoded.
    ///
    /// `half_step` is half the quantisation step; reversible samples ignore it.
    pub fn decode<T: Sample>(
        &mut self,
        block: &CodeBlock<'_>,
        (width, height): (usize, usize),
        params: BlockParams,
        half_step: f32,
        out: &mut Vec<T>,
    ) {
        out.clear();
        let total = params.planes + params.roi_shift;
        let planes = total.saturating_sub(u32::from(block.zero_planes));
        if planes == 0 || width == 0 || height == 0 {
            return;
        }
        let shape = Shape {
            width,
            height,
            planes,
            half_step,
        };
        let buffers = (&mut self.flags, &mut self.segment);
        if planes - 1 <= u32::MAX_PLANE {
            decode_block(&mut self.narrow, buffers, block, shape, params, out);
        } else if planes - 1 <= u64::MAX_PLANE {
            decode_block(&mut self.wide, buffers, block, shape, params, out);
        }
        // More than 62 bit-planes cannot come from an image of at most 38 bits.
    }
}

#[derive(Clone, Copy)]
struct Shape {
    width: usize,
    height: usize,
    /// Bit-planes that are coded, at least 1.
    planes: u32,
    half_step: f32,
}

fn decode_block<W: Word, T: Sample>(
    data: &mut Vec<W>,
    (flags, segment): (&mut Vec<u32>, &mut Vec<u8>),
    block: &CodeBlock<'_>,
    shape: Shape,
    params: BlockParams,
    out: &mut Vec<T>,
) {
    let Shape {
        width,
        height,
        planes,
        half_step,
    } = shape;
    let stripes = height.div_ceil(4);
    data.clear();
    data.resize(stripes * width * 4, W::default());
    // One word of border on every side.
    flags.clear();
    flags.resize((stripes + 2) * (width + 2), 0);

    let mut coder = Passes {
        flags,
        data,
        width,
        height,
        contexts: INITIAL_CONTEXTS,
        zero_coding: match params.kind {
            BandKind::Ll | BandKind::Lh => &ZERO_CODING[0],
            BandKind::Hl => &ZERO_CODING[1],
            BandKind::Hh => &ZERO_CODING[2],
        },
        causal: params.style & CBLK_VSC != 0,
    };

    // Pass 0 is the clean-up of the first bit-plane; three passes follow for each other plane.
    let max_passes = 3 * planes - 2;
    let mut pass = 0;
    let mut chunks = block.chunks.iter().peekable();
    'segments: while let Some(first) = chunks.peek() {
        let raw = first.raw;
        // Gather the codeword segment, which layers may have split.
        segment.clear();
        let mut passes = 0;
        let mut truncated = false;
        for chunk in chunks.by_ref() {
            segment.extend_from_slice(chunk.data);
            passes += u32::from(chunk.passes);
            truncated = chunk.truncated;
            if chunk.ends_segment {
                break;
            }
        }
        let len = segment.len();
        segment.extend_from_slice(&SENTINEL);
        let mut mq = Mq::new(segment);
        let mut bits = RawBits::new();
        for _ in 0..passes {
            if pass >= max_passes {
                break 'segments;
            }
            let raw_data = segment.get(..len).unwrap_or(&[]);
            let overrun = if raw {
                bits.overrun(raw_data)
            } else {
                mq.overrun()
            };
            // Of a segment whose end is missing, everything beyond the data would be noise.
            if overrun > if truncated { 0 } else { MAX_OVERRUN } {
                break 'segments;
            }
            let plane = planes - 1 - pass.div_ceil(3);
            match (pass % 3, raw) {
                (1, false) => coder.significance(
                    plane,
                    &mut MqBits {
                        mq: &mut mq,
                        data: segment,
                    },
                ),
                (1, true) => coder.significance(
                    plane,
                    &mut Raw {
                        bits: &mut bits,
                        data: raw_data,
                    },
                ),
                (2, false) => coder.refinement(
                    plane,
                    &mut MqBits {
                        mq: &mut mq,
                        data: segment,
                    },
                ),
                (2, true) => coder.refinement(
                    plane,
                    &mut Raw {
                        bits: &mut bits,
                        data: raw_data,
                    },
                ),
                _ => {
                    coder.cleanup(plane, &mut mq, segment);
                    if params.style & CBLK_SEGSYM != 0 {
                        // 1010, to detect errors; there is nothing better to do on a mismatch.
                        for _ in 0..4 {
                            mq.decode(segment, &mut coder.contexts[CTX_UNIFORM]);
                        }
                    }
                }
            }
            pass += 1;
            if params.style & CBLK_RESET != 0 {
                coder.contexts = INITIAL_CONTEXTS;
            }
        }
    }
    if pass == 0 {
        return;
    }

    let last_plane = planes - 1 - (pass + 1) / 3;
    let shift = params.roi_shift;
    out.reserve(width * height);
    for (s, stripe) in data.chunks_exact(4 * width).enumerate() {
        for i in 0..4.min(height - 4 * s) {
            out.extend(stripe.iter().skip(i).step_by(4).map(|w| {
                let (mut magnitude, negative) = w.split();
                // Max-shift region of interest (Annex H.1): larger than any background value.
                if shift > 0 && magnitude >> (shift + 1) != 0 {
                    magnitude >>= shift;
                    if last_plane < shift {
                        magnitude |= 1;
                    }
                }
                T::from_code(magnitude, negative, half_step)
            }));
        }
    }
}

/// Source of decisions for the passes that exist in both coding modes.
trait Decisions {
    type Local: Copy;
    fn load(&self) -> Self::Local;
    fn store(&mut self, local: Self::Local);
    fn data(&self) -> &[u8];
    fn decision(local: &mut Self::Local, data: &[u8], cx: &mut Context) -> u32;
    /// Decode a sign, given the context and XOR bit of [`SIGN_CODING`].
    fn sign(local: &mut Self::Local, data: &[u8], contexts: &mut [Context; 32], sc: u8) -> u32;
}

struct MqBits<'a> {
    mq: &'a mut Mq,
    data: &'a [u8],
}

impl Decisions for MqBits<'_> {
    type Local = Mq;

    fn load(&self) -> Mq {
        *self.mq
    }

    fn store(&mut self, local: Mq) {
        *self.mq = local;
    }

    fn data(&self) -> &[u8] {
        self.data
    }

    #[inline(always)]
    fn decision(local: &mut Mq, data: &[u8], cx: &mut Context) -> u32 {
        local.decode(data, cx)
    }

    #[inline(always)]
    fn sign(local: &mut Mq, data: &[u8], contexts: &mut [Context; 32], sc: u8) -> u32 {
        local.decode(data, &mut contexts[usize::from(sc & 0x1F)]) ^ u32::from(sc >> 7)
    }
}

struct Raw<'a> {
    bits: &'a mut RawBits,
    data: &'a [u8],
}

impl Decisions for Raw<'_> {
    type Local = RawBits;

    fn load(&self) -> RawBits {
        *self.bits
    }

    fn store(&mut self, local: RawBits) {
        *self.bits = local;
    }

    fn data(&self) -> &[u8] {
        self.data
    }

    #[inline(always)]
    fn decision(local: &mut RawBits, data: &[u8], _: &mut Context) -> u32 {
        local.bit(data)
    }

    #[inline(always)]
    fn sign(local: &mut RawBits, data: &[u8], _: &mut [Context; 32], _: u8) -> u32 {
        local.bit(data)
    }
}

struct Passes<'a, W> {
    flags: &'a mut [u32],
    /// `width` columns of 4 coefficients for each stripe.
    data: &'a mut [W],
    width: usize,
    height: usize,
    contexts: [Context; 32],
    zero_coding: &'static [u8; 512],
    causal: bool,
}

/// Flag words of a stripe and of the stripes around it, each of `width + 2` words.
struct StripeFlags<'a> {
    north: &'a mut [u32],
    own: &'a mut [u32],
    south: &'a mut [u32],
}

impl StripeFlags<'_> {
    /// Context and XOR bit for the sign of the coefficient at row `at / 3` of column `x`, whose
    /// flag word is `f`.
    #[inline(always)]
    fn sign_coding(&self, x: usize, at: u32, f: u32) -> u8 {
        let row = at / 3;
        let west = self.own[x] >> (19 + row) & 1;
        let east = self.own[x + 2] >> (19 + row) & 1;
        let north = f >> (18 + row) & 1;
        let south = f >> (20 + row) & 1;
        let key = (f >> at & 0b1010_1010) | north | west << 2 | east << 4 | south << 6;
        SIGN_CODING[(key & 0xFF) as usize]
    }

    /// Record that the coefficient at row `at / 3` of column `x` became significant, `f` being the
    /// flag word of the column, which the caller stores.
    #[inline(always)]
    fn set_significant(&mut self, x: usize, at: u32, negative: u32, causal: bool, f: &mut u32) {
        *f |= 1 << (4 + at) | negative << (19 + at / 3);
        self.own[x] |= 1 << (5 + at);
        self.own[x + 2] |= 1 << (3 + at);
        if at == 0 && !causal {
            self.north[x] |= 1 << 17;
            self.north[x + 1] |= 1 << 16 | negative << 23;
            self.north[x + 2] |= 1 << 15;
        }
        if at == 9 {
            self.south[x] |= 1 << 2;
            self.south[x + 1] |= 1 << 1 | negative << 18;
            self.south[x + 2] |= 1;
        }
    }
}

impl<W: Word> Passes<'_, W> {
    /// Call `f(flags, columns, rows, contexts)` for each stripe, `rows` being those that it has.
    #[inline(always)]
    fn for_each_stripe(
        &mut self,
        mut f: impl FnMut(StripeFlags<'_>, &mut [[W; 4]], u32, &mut [Context; 32]),
    ) {
        let stride = self.width + 2;
        let (columns, _) = self.data.as_chunks_mut();
        for (s, columns) in columns.chunks_exact_mut(self.width).enumerate() {
            let around = &mut self.flags[s * stride..][..3 * stride];
            let (north, rest) = around.split_at_mut(stride);
            let (own, south) = rest.split_at_mut(stride);
            let rows = first_rows(self.height - 4 * s);
            let flags = StripeFlags { north, own, south };
            f(flags, columns, rows, &mut self.contexts);
        }
    }

    /// Significance propagation pass (Annex D.3.1).
    fn significance<D: Decisions>(&mut self, plane: u32, source: &mut D) {
        let (causal, zero_coding) = (self.causal, self.zero_coding);
        let mut local = source.load();
        let bytes = source.data();
        self.for_each_stripe(|mut flags, columns, rows, contexts| {
            for (x, column) in columns.iter_mut().enumerate() {
                let mut f = flags.own[x + 1];
                if f & SIGNIFICANCE == 0 {
                    continue;
                }
                let mut todo = active_rows(f) & !significant_rows(f) & rows;
                while let Some(at) = pop_row(&mut todo) {
                    let row = at / 3;
                    let zc = zero_coding[(f >> at & 0x1FF) as usize];
                    let cx = &mut contexts[usize::from(zc & 0x1F)];
                    if D::decision(&mut local, bytes, cx) == 1 {
                        let sc = flags.sign_coding(x, at, f);
                        let negative = D::sign(&mut local, bytes, contexts, sc);
                        column[(row & 3) as usize] = W::new(plane, negative);
                        flags.set_significant(x, at, negative, causal, &mut f);
                        // The row below has got a significant neighbour.
                        todo |= 8 << at & !significant_rows(f) & rows;
                    }
                    f |= 1 << (28 + row);
                }
                flags.own[x + 1] = f;
            }
        });
        source.store(local);
    }

    /// Magnitude refinement pass (Annex D.3.3).
    fn refinement<D: Decisions>(&mut self, plane: u32, source: &mut D) {
        let mut local = source.load();
        let bytes = source.data();
        self.for_each_stripe(|flags, columns, _, contexts| {
            let words = flags.own.iter_mut().skip(1);
            for (word, column) in words.zip(columns) {
                let mut f = *word;
                let mut todo = significant_rows(f) & !visited_rows(f);
                if todo == 0 {
                    continue;
                }
                while let Some(at) = pop_row(&mut todo) {
                    let row = at / 3;
                    let refined = 1 << (24 + row);
                    let ctx = if f & refined != 0 {
                        16
                    } else {
                        14 + usize::from(f >> at & NEIGHBOURS != 0)
                    };
                    let bit = D::decision(&mut local, bytes, &mut contexts[ctx]);
                    let value = &mut column[(row & 3) as usize];
                    *value = value.refine(plane, bit);
                    f |= refined;
                }
                *word = f;
            }
        });
        source.store(local);
    }

    /// Clean-up pass (Annex D.3.4), which always uses the arithmetic coder.
    fn cleanup(&mut self, plane: u32, source: &mut Mq, bytes: &[u8]) {
        let (causal, zero_coding) = (self.causal, self.zero_coding);
        let mut mq = *source;
        self.for_each_stripe(|mut flags, columns, rows, contexts| {
            for (x, column) in columns.iter_mut().enumerate() {
                let mut f = flags.own[x + 1];
                let mut todo = !(significant_rows(f) | visited_rows(f)) & rows;
                // Set when the run-length mode has already told that the first row left becomes
                // significant.
                let mut known = false;
                if f == 0 && rows == first_rows(4) {
                    if mq.decode(bytes, &mut contexts[CTX_RUN]) == 0 {
                        continue;
                    }
                    let high = mq.decode(bytes, &mut contexts[CTX_UNIFORM]);
                    let low = mq.decode(bytes, &mut contexts[CTX_UNIFORM]);
                    todo &= !0 << (3 * (high << 1 | low));
                    known = true;
                }
                while let Some(at) = pop_row(&mut todo) {
                    if !std::mem::take(&mut known) {
                        let zc = zero_coding[(f >> at & 0x1FF) as usize];
                        if mq.decode(bytes, &mut contexts[usize::from(zc & 0x1F)]) == 0 {
                            continue;
                        }
                    }
                    let sc = flags.sign_coding(x, at, f);
                    let negative = MqBits::sign(&mut mq, bytes, contexts, sc);
                    column[((at / 3) & 3) as usize] = W::new(plane, negative);
                    flags.set_significant(x, at, negative, causal, &mut f);
                }
                flags.own[x + 1] = f & !VISITED;
            }
        });
        *source = mq;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::Budget;
    use crate::header::{parse_main_header, scan_tile_parts, tile_params};
    use crate::packet::{HeaderSource, Tile, read_packets};

    /// No encoder at hand writes more bit-planes than 32-bit words hold. But coding passes do not
    /// depend on how high the first bit-plane is, so the same block with 32 more planes to come has
    /// the same coefficients, 32 bits further up.
    #[test]
    fn wide_words_decode_like_narrow_ones() {
        let file = include_bytes!("../tests/data/style_all_layers.j2k");
        let (main, tiles) = parse_main_header(file).unwrap();
        let parts = scan_tile_parts(file, tiles, &main);
        let mut budget = Budget::new(1 << 26, file.len());
        let params = tile_params(&main.params, &parts.iter().collect::<Vec<_>>());
        let mut tile = Tile::new(&main.siz, 0, params, &mut budget).unwrap();
        let bodies: Vec<&[u8]> = parts.iter().map(|p| p.body).collect();
        read_packets(&mut tile, &bodies, &HeaderSource::InBody, 0, &mut budget).unwrap();

        let mut workspace = Workspace::default();
        let mut nonzero = 0;
        for component in &tile.components {
            for resolution in &component.resolutions {
                for (b, band) in resolution.bands.iter().enumerate() {
                    component.for_each_block(resolution, b, |placed| {
                        let mut decode = |planes| {
                            let params = BlockParams {
                                kind: band.kind,
                                style: component.coding.cblk_style,
                                planes,
                                roi_shift: 0,
                            };
                            let mut out: Vec<i64> = Vec::new();
                            let size = (placed.width, placed.height);
                            workspace.decode(placed.block, size, params, 0.0, &mut out);
                            out
                        };
                        let (narrow, wide) = (decode(12), decode(12 + 32));
                        assert_eq!(narrow.len(), wide.len());
                        for (&n, &w) in narrow.iter().zip(&wide) {
                            // Unlike the narrow ones, the wide values are not known to the last bit,
                            // and lie in the middle of what is left.
                            let magnitude = w.unsigned_abs();
                            assert_eq!(magnitude >> 32, n.unsigned_abs());
                            assert_eq!(n.signum(), w.signum());
                            nonzero += usize::from(n != 0);
                        }
                    });
                }
            }
        }
        assert!(nonzero > 10_000, "{nonzero}");
    }
}
