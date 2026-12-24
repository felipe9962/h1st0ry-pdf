//! The generic region decoding procedure with arithmetic coding (T.88 6.2.5).

use crate::Error;
use crate::arith::{Context, MqDecoder};
use crate::bitmap::Plane;
use crate::budget::{Budget, Held};

/// Parameters shared by all the bitmaps that a segment codes with this procedure.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GenericParams {
    /// GBTEMPLATE, 0 to 3.
    pub template: u8,
    /// TPGDON: rows equal to the one above are coded with a single decision.
    pub typical: bool,
    /// Positions of the adaptive pixels; templates other than 0 only use the first.
    pub at: [(i8, i8); 4],
}

/// The template pixels as three runs, one per row, and their place in the context.
struct Template {
    /// Rows y-2, y-1 and y.
    runs: [Run; 3],
    /// Bit in the context and nominal position of each adaptive pixel.
    adaptive: &'static [(u32, (i8, i8))],
    /// Context of the "row is typical" decision (Figures 8 to 11).
    typical_context: usize,
    /// Number of context bits.
    bits: u32,
}

/// `count` pixels up to column x + `right`, the last of which is bit `shift` of the context.
struct Run {
    right: u32,
    count: u32,
    shift: u32,
}

const fn run(right: u32, count: u32, shift: u32) -> Run {
    Run {
        right,
        count,
        shift,
    }
}

/// Figures 3 to 6, with the adaptive pixels in their nominal position. The run of the row being
/// decoded ends at column x - 1.
static TEMPLATES: [Template; 4] = [
    Template {
        runs: [run(2, 5, 11), run(3, 7, 4), run(0, 4, 0)],
        adaptive: &[(4, (3, -1)), (10, (-3, -1)), (11, (2, -2)), (15, (-2, -2))],
        typical_context: 0x9B25,
        bits: 16,
    },
    Template {
        runs: [run(2, 4, 9), run(3, 6, 3), run(0, 3, 0)],
        adaptive: &[(3, (3, -1))],
        typical_context: 0x0795,
        bits: 13,
    },
    Template {
        runs: [run(1, 3, 7), run(2, 5, 2), run(0, 2, 0)],
        adaptive: &[(2, (2, -1))],
        typical_context: 0x00E5,
        bits: 10,
    },
    Template {
        runs: [run(0, 0, 0), run(2, 6, 4), run(0, 4, 0)],
        adaptive: &[(4, (2, -1))],
        typical_context: 0x0195,
        bits: 10,
    },
];

/// The adaptive contexts of the procedure, which outlive a single bitmap.
pub(crate) struct GenericContexts {
    template: u8,
    contexts: Held<Context>,
}

impl GenericContexts {
    /// All contexts in their initial state.
    pub fn new(template: u8, budget: &Budget) -> Result<Self, Error> {
        let size = 1 << TEMPLATES[usize::from(template & 3)].bits;
        Ok(Self {
            template: template & 3,
            contexts: Held::filled(Context::default(), size, budget)?,
        })
    }

    pub fn try_clone(&self) -> Result<Self, Error> {
        Ok(Self {
            template: self.template,
            contexts: self.contexts.try_clone()?,
        })
    }
}

/// Decodes a bitmap into `out`, which must be all 0. The pixels set in `skip` are not coded and stay 0.
///
/// `contexts` must be for the template of `params`. If the data is damaged, `out` is cut down to the
/// rows that were decoded.
pub(crate) fn decode(
    mq: &mut MqDecoder<'_>,
    params: &GenericParams,
    skip: Option<&Plane>,
    contexts: &mut GenericContexts,
    out: &mut Plane,
) -> Result<(), Error> {
    if contexts.template != params.template {
        return Err(Error::InvalidSegment(
            "contexts of another generic template",
        ));
    }
    if out.width() == 0 {
        return Ok(());
    }
    let mut row = 0;
    let contexts = &mut contexts.contexts;
    let result = match params.template {
        0 => decode_rows::<0>(mq, params, skip, contexts, out, &mut row),
        1 => decode_rows::<1>(mq, params, skip, contexts, out, &mut row),
        2 => decode_rows::<2>(mq, params, skip, contexts, out, &mut row),
        _ => decode_rows::<3>(mq, params, skip, contexts, out, &mut row),
    };
    if result.is_err() {
        out.truncate(row);
    }
    result
}

fn decode_rows<const T: usize>(
    mq: &mut MqDecoder<'_>,
    params: &GenericParams,
    skip: Option<&Plane>,
    contexts: &mut [Context],
    out: &mut Plane,
    row: &mut u32,
) -> Result<(), Error> {
    let template = const { &TEMPLATES[T] };
    let (width, stride) = (out.width(), out.stride());
    let budget = out.budget().clone();

    // Adaptive pixels away from their nominal position are taken from wherever they are.
    let mut moved: [Option<MovedPixel>; 4] = [None; 4];
    let mut fixed_bits = usize::MAX;
    for ((&(bit, nominal), &(dx, dy)), moved) in
        template.adaptive.iter().zip(&params.at).zip(&mut moved)
    {
        if (dx, dy) != nominal {
            fixed_bits &= !(1 << bit);
            // Positions that are not decoded yet read as 0.
            if dy < 0 || dy == 0 && dx < 0 {
                *moved = Some(MovedPixel { bit, dx, dy });
            }
        }
    }
    let simple = fixed_bits == usize::MAX && skip.is_none();

    let mut typical = 0;
    while *row < out.height() {
        let y = *row;
        if params.typical {
            typical ^= mq.decode(&mut contexts[template.typical_context]);
        }
        if typical == 1 {
            budget.spend(4 + stride as u64 / 64)?;
            out.repeat_row(y);
        } else {
            budget.spend(if simple {
                4 + u64::from(width)
            } else {
                8 + 2 * u64::from(width)
            })?;
            let (above, rest) = out.data_mut().split_at_mut(y as usize * stride);
            let current = &mut rest[..stride];
            let (above2, above1) = {
                let start1 = above.len().saturating_sub(stride);
                let (head, above1) = above.split_at(start1);
                (&head[head.len().saturating_sub(stride)..], above1)
            };
            if simple {
                decode_row::<T>(mq, contexts, above2, above1, current, width);
            } else {
                let line = GeneralRow {
                    fixed_bits,
                    moved: moved.map(|pixel| pixel.map(|pixel| pixel.source(above, stride))),
                    skip: skip.map_or(&[], |skip| skip.row(y.into())),
                };
                line.decode::<T>(mq, contexts, above2, above1, current, width);
            }
        }
        if mq.exhausted() {
            return Err(Error::UnexpectedEof);
        }
        *row += 1;
    }
    Ok(())
}

/// The bytes `i - 1`, `i` and `i + 1` of a row.
#[inline(always)]
fn window(row: &[u8], i: usize) -> u32 {
    let byte = |i: usize| row.get(i).map_or(0, |&b| u32::from(b));
    byte(i.wrapping_sub(1)) << 16 | byte(i) << 8 | byte(i + 1)
}

/// The part of the context that comes from a row above, for pixel `k` of the byte in the middle of
/// `window`.
#[inline(always)]
fn from_above(run: &Run, window: u32, k: u32) -> usize {
    let bits = window >> (15 - k - run.right) & ((1 << run.count) - 1);
    (bits as usize) << run.shift
}

/// Decodes a row with all the adaptive pixels in their nominal position.
#[inline(always)]
fn decode_row<const T: usize>(
    mq: &mut MqDecoder<'_>,
    contexts: &mut [Context],
    above2: &[u8],
    above1: &[u8],
    current: &mut [u8],
    width: u32,
) {
    let [run2, run1, run0] = const { &TEMPLATES[T].runs };
    let mask = const { (1usize << TEMPLATES[T].bits) - 1 };
    // Checking the length once lets the compiler drop the checks inside the loop.
    let contexts = &mut contexts[..=mask];
    let mut left = 0usize;
    let mut columns = width;
    for (i, out) in current.iter_mut().enumerate() {
        let window2 = window(above2, i);
        let window1 = window(above1, i);
        let count = columns.min(8);
        for k in 0..count {
            let cx = from_above(run2, window2, k)
                | from_above(run1, window1, k)
                | left & ((1 << run0.count) - 1);
            left = left << 1 | mq.decode(&mut contexts[cx & mask]) as usize;
        }
        *out = (left << (8 - count)) as u8;
        columns -= count;
    }
}

/// An adaptive pixel that is not where [`TEMPLATES`] has it.
#[derive(Clone, Copy)]
struct MovedPixel {
    /// Its bit in the context.
    bit: u32,
    dx: i8,
    dy: i8,
}

impl MovedPixel {
    /// Where to find the pixel while decoding the row that follows the rows `above`.
    fn source(self, above: &[u8], stride: usize) -> Source<'_> {
        if self.dy == 0 {
            return Source::Left {
                bit: self.bit,
                distance: u32::from(self.dx.unsigned_abs()) - 1,
            };
        }
        let rows = usize::from(self.dy.unsigned_abs());
        let start = above.len().checked_sub(rows * stride);
        Source::Above {
            bit: self.bit,
            row: start.map_or(&[], |start| &above[start..start + stride]),
            dx: self.dx.into(),
        }
    }
}

/// Where the value of a moved adaptive pixel comes from.
#[derive(Clone, Copy)]
enum Source<'a> {
    /// A row above, empty if it is outside the bitmap.
    Above { bit: u32, row: &'a [u8], dx: isize },
    /// The current row, with `distance` pixels in between.
    Left { bit: u32, distance: u32 },
}

/// What is special about a row that [`decode_row`] cannot decode.
struct GeneralRow<'a> {
    /// The context bits that come from the nominal template.
    fixed_bits: usize,
    moved: [Option<Source<'a>>; 4],
    /// The pixels that are not coded; empty if all are.
    skip: &'a [u8],
}

impl GeneralRow<'_> {
    fn decode<const T: usize>(
        &self,
        mq: &mut MqDecoder<'_>,
        contexts: &mut [Context],
        above2: &[u8],
        above1: &[u8],
        current: &mut [u8],
        width: u32,
    ) {
        let [run2, run1, run0] = const { &TEMPLATES[T].runs };
        // The last 128 pixels, as many as an adaptive pixel can look back.
        let mut left = 0u128;
        let mut columns = width;
        for (i, out) in current.iter_mut().enumerate() {
            let window2 = window(above2, i);
            let window1 = window(above1, i);
            let skip = self.skip.get(i).copied().unwrap_or(0);
            // For each moved pixel above, its values for the 8 pixels of this byte.
            let moved = self.moved.map(|source| match source {
                Some(Source::Above { row, dx, .. }) => {
                    let start = (i as isize) * 8 + dx;
                    let byte = |i: isize| row.get(i as usize).map_or(0, |&b| u32::from(b));
                    let pair = byte(start >> 3) << 8 | byte((start >> 3) + 1);
                    pair >> (8 - (start & 7)) & 0xFF
                }
                _ => 0,
            });
            let count = columns.min(8);
            for k in 0..count {
                if skip << k & 0x80 != 0 {
                    left <<= 1;
                    continue;
                }
                let mut cx = from_above(run2, window2, k)
                    | from_above(run1, window1, k)
                    | left as usize & ((1 << run0.count) - 1);
                cx &= self.fixed_bits;
                for (source, values) in self.moved.iter().zip(&moved) {
                    match *source {
                        Some(Source::Above { bit, .. }) => {
                            cx |= ((values >> (7 - k) & 1) as usize) << bit;
                        }
                        Some(Source::Left { bit, distance }) => {
                            cx |= ((left >> distance & 1) as usize) << bit;
                        }
                        None => {}
                    }
                }
                left = left << 1 | u128::from(mq.decode(&mut contexts[cx]));
            }
            *out = ((left as u32) << (8 - count)) as u8;
            columns -= count;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{GenericEncoder, Image, MqEncoder, XorShift, big_budget, nominal_at};

    fn params(template: u8, at: &[(i8, i8)], typical: bool) -> GenericParams {
        let mut positions = [(0, 0); 4];
        positions[..at.len()].copy_from_slice(at);
        GenericParams {
            template,
            typical,
            at: positions,
        }
    }

    /// Codes a few images with shared contexts and checks that they come back.
    fn check(template: u8, at: &[(i8, i8)], typical: bool, use_skip: bool, seed: u64) {
        let budget = big_budget();
        let mut rng = XorShift::new(seed);
        let mut encoder = GenericEncoder::new(template, at, typical);
        let mut mq = MqEncoder::new();
        let mut images = Vec::new();
        for (w, h) in [(1, 9), (7, 5), (8, 8), (9, 1), (33, 20), (200, 40), (0, 3)] {
            let mut image = Image::random(w, h, &mut rng);
            let skip = use_skip.then(|| Image::random(w, h, &mut rng));
            if let Some(skip) = &skip {
                image = Image::from_fn(w, h, |x, y| image.get(x, y) == 1 && skip.get(x, y) == 0);
            }
            if w > 0 {
                encoder.encode(&mut mq, &image, skip.as_ref());
            }
            images.push((image, skip));
        }
        let coded = mq.finish();
        let mut mq = MqDecoder::new(&coded, false);
        let params = params(template, at, typical);
        let mut contexts = GenericContexts::new(template, &budget).unwrap();
        for (image, skip) in images {
            let skip = skip.map(|skip| skip.to_plane(&budget));
            let (w, h) = (image.width as u32, image.height as u32);
            let mut plane = Plane::new(w, h, false, &budget).unwrap();
            decode(&mut mq, &params, skip.as_ref(), &mut contexts, &mut plane).unwrap();
            assert_eq!(
                Image::from_plane(&plane),
                image,
                "template {template}, adaptive pixels {at:?}"
            );
        }
    }

    #[test]
    fn nominal_templates_round_trip() {
        for template in 0..4 {
            for typical in [false, true] {
                check(template, &nominal_at(template), typical, false, 5);
                check(template, &nominal_at(template), typical, true, 6);
            }
        }
    }

    #[test]
    fn moved_adaptive_pixels_round_trip() {
        let mut rng = XorShift::new(17);
        for round in 0..200 {
            let template = round % 4;
            let mut at = nominal_at(template);
            for position in &mut at {
                if rng.below(4) > 0 {
                    let (reach, side) = [(4, 6), (129, 128)][rng.below(2) as usize];
                    let dy = -(rng.below(reach) as i32);
                    let dx = match dy {
                        0 => -1 - rng.below(side) as i32,
                        _ => rng.below(256) as i32 - 128,
                    };
                    *position = (dx as i8, dy as i8);
                }
            }
            check(template, &at, round % 3 == 0, round % 5 == 0, round.into());
        }
    }

    #[test]
    fn truncated_data_keeps_the_rows_before_the_cut() {
        let budget = big_budget();
        let image = Image::random(64, 64, &mut XorShift::new(8));
        let mut mq = MqEncoder::new();
        GenericEncoder::new(0, &nominal_at(0), false).encode(&mut mq, &image, None);
        let coded = mq.finish();
        let mut mq = MqDecoder::new(&coded[..coded.len() / 2], true);
        let mut contexts = GenericContexts::new(0, &budget).unwrap();
        let mut plane = Plane::new(64, 64, false, &budget).unwrap();
        let params = params(0, &nominal_at(0), false);
        let result = decode(&mut mq, &params, None, &mut contexts, &mut plane);
        assert_eq!(result, Err(Error::UnexpectedEof));
        assert!((10..60).contains(&plane.height()), "{}", plane.height());
        for y in 0..i64::from(plane.height()) - 3 {
            for x in 0..64 {
                assert_eq!(plane.get(x, y), image.get(x, y));
            }
        }
    }

    /// Adaptive pixels in places the standard forbids must not break anything.
    #[test]
    fn invalid_adaptive_positions_read_as_white() {
        let budget = big_budget();
        for at in [(0, 0), (5, 0), (127, 127), (-128, 1)] {
            let mut contexts = GenericContexts::new(0, &budget).unwrap();
            let mut plane = Plane::new(20, 20, false, &budget).unwrap();
            let mut mq = MqDecoder::new(&[0x12, 0x34, 0x56, 0x78], false);
            decode(
                &mut mq,
                &params(0, &[at; 4], true),
                None,
                &mut contexts,
                &mut plane,
            )
            .unwrap();
        }
    }
}
