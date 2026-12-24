//! The generic refinement region decoding procedure (T.88 6.3).

use crate::Error;
use crate::arith::{Context, MqDecoder};
use crate::bitmap::{Plane, bit_at};
use crate::budget::{Budget, Held};

/// Parameters shared by all the bitmaps that a segment codes with this procedure.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RefinementParams {
    /// GRTEMPLATE, 0 or 1.
    pub template: u8,
    /// TPGRON: pixels in flat areas of the reference are not coded in the rows that say so.
    pub typical: bool,
    /// Adaptive pixels of template 0: one in the bitmap being decoded, one in the reference.
    pub at: [(i8, i8); 2],
}

/// The bitmap being refined and its offset relative to the one being decoded. The offsets are sums of
/// a few 33-bit numbers at most, so the arithmetic on them cannot overflow.
#[derive(Clone, Copy)]
pub(crate) struct Reference<'a> {
    pub bitmap: &'a Plane,
    pub dx: i64,
    pub dy: i64,
}

/// The nominal position of both adaptive pixels.
const NOMINAL: (i8, i8) = (-1, -1);

/// The adaptive contexts of the procedure, which outlive a single bitmap.
pub(crate) struct RefinementContexts {
    template: u8,
    contexts: Held<Context>,
}

impl RefinementContexts {
    /// All contexts in their initial state.
    pub fn new(template: u8, budget: &Budget) -> Result<Self, Error> {
        let bits = if template == 0 { 13 } else { 10 };
        Ok(Self {
            template,
            contexts: Held::filled(Context::default(), 1 << bits, budget)?,
        })
    }

    pub fn try_clone(&self) -> Result<Self, Error> {
        Ok(Self {
            template: self.template,
            contexts: self.contexts.try_clone()?,
        })
    }
}

/// Decodes a bitmap into `out`, which must be all 0.
///
/// `contexts` must be for the template of `params`. If the data is damaged, `out` is cut down to the
/// rows that were decoded.
pub(crate) fn decode(
    mq: &mut MqDecoder<'_>,
    params: &RefinementParams,
    reference: Reference<'_>,
    contexts: &mut RefinementContexts,
    out: &mut Plane,
) -> Result<(), Error> {
    if contexts.template != params.template {
        return Err(Error::InvalidSegment(
            "contexts of another refinement template",
        ));
    }
    if out.width() == 0 {
        return Ok(());
    }
    let mut row = 0;
    let result = decode_rows(mq, params, reference, &mut contexts.contexts, out, &mut row);
    if result.is_err() {
        out.truncate(row);
    }
    result
}

/// Three neighbouring pixels of a row, moving right with the pixel being decoded: bit 1 is the pixel
/// in the same column.
struct Trio<'a> {
    row: &'a [u8],
    /// Column of the next pixel to bring in.
    next: i64,
    bits: usize,
}

impl<'a> Trio<'a> {
    /// The window for column `x`, about to move into place.
    fn before(row: &'a [u8], x: i64) -> Self {
        let bits = bit_at(row, x - 1) << 1 | bit_at(row, x);
        Self {
            row,
            next: x + 1,
            bits: bits as usize,
        }
    }

    fn advance(&mut self) -> usize {
        self.bits = (self.bits << 1 | bit_at(self.row, self.next) as usize) & 7;
        self.next += 1;
        self.bits
    }
}

fn decode_rows(
    mq: &mut MqDecoder<'_>,
    params: &RefinementParams,
    reference: Reference<'_>,
    contexts: &mut [Context],
    out: &mut Plane,
    row: &mut u32,
) -> Result<(), Error> {
    let first_template = params.template == 0;
    // Figures 14 and 15: only the reference pixel in the same place is set.
    let typical_context = if first_template { 0x0010 } else { 0x0008 };
    let moved = |at: (i8, i8)| {
        (first_template && at != NOMINAL).then_some((i64::from(at.0), i64::from(at.1)))
    };
    let (moved_out, moved_reference) = (moved(params.at[0]), moved(params.at[1]));
    let (width, stride) = (out.width(), out.stride());
    let budget = out.budget().clone();
    let start = -reference.dx;

    let mut typical = 0;
    while *row < out.height() {
        let y = i64::from(*row);
        budget.spend(8 + 2 * u64::from(width))?;
        if params.typical {
            typical ^= mq.decode(&mut contexts[typical_context]);
        }

        let referred = |dy: i64| reference.bitmap.row(y - reference.dy + dy);
        let (above, rest) = out.data_mut().split_at_mut(*row as usize * stride);
        let current = &mut rest[..stride];
        // The row that a moved adaptive pixel of the output is in, if it is above this one.
        let moved_row = moved_out.map_or(&[][..], |(_, dy)| {
            let start = (y + dy).wrapping_mul(stride as i64) as usize;
            above.get(start..start.wrapping_add(stride)).unwrap_or(&[])
        });
        let mut done = Trio::before(&above[above.len().saturating_sub(stride)..], 0);
        let mut top = Trio::before(referred(-1), start);
        let mut middle = Trio::before(referred(0), start);
        let mut bottom = Trio::before(referred(1), start);
        let moved_reference = moved_reference.map(|(dx, dy)| (start + dx, referred(dy)));

        let mut left = 0;
        for x in 0..width {
            let done = done.advance();
            let top = top.advance();
            let middle = middle.advance();
            let bottom = bottom.advance();
            let pixel = if typical == 1 && top == middle && middle == bottom && matches!(top, 0 | 7)
            {
                top & 1
            } else {
                let cx = if first_template {
                    let mut cx = done << 10 | left << 9 | top << 6 | middle << 3 | bottom;
                    if let Some((dx, dy)) = moved_out {
                        let row = if dy == 0 { &*current } else { moved_row };
                        let pixel = bit_at(row, i64::from(x) + dx) as usize;
                        cx = cx & !(1 << 12) | pixel << 12;
                    }
                    if let Some((start, row)) = moved_reference {
                        let pixel = bit_at(row, start + i64::from(x)) as usize;
                        cx = cx & !(1 << 8) | pixel << 8;
                    }
                    cx
                } else {
                    done << 7 | left << 6 | (top >> 1 & 1) << 5 | middle << 2 | bottom & 3
                };
                mq.decode(&mut contexts[cx]) as usize
            };
            if pixel == 1 {
                current[(x / 8) as usize] |= 0x80 >> (x % 8);
            }
            left = pixel;
        }
        if mq.exhausted() {
            return Err(Error::UnexpectedEof);
        }
        *row += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Image, MqEncoder, RefinementEncoder, XorShift, big_budget};

    fn check(params: &RefinementParams, seed: u64) {
        let budget = big_budget();
        let mut rng = XorShift::new(seed);
        let mut encoder = RefinementEncoder::new(params.template, &params.at, params.typical);
        let mut mq = MqEncoder::new();
        let mut cases = Vec::new();
        for (w, h, offset) in [
            (1, 4, (0, 0)),
            (30, 20, (0, 0)),
            (17, 30, (-3, 2)),
            (64, 9, (5, -4)),
            (12, 12, (100, 100)),
        ] {
            let reference = Image::random(w + 2, h - 1, &mut rng);
            // The reference in its place, with some noise.
            let image = Image::from_fn(w, h, |x, y| {
                (reference.get(x - offset.0, y - offset.1) == 1) ^ (rng.below(12) == 0)
            });
            encoder.encode(&mut mq, &image, &reference, offset);
            cases.push((image, reference, offset));
        }
        let coded = mq.finish();
        let mut mq = MqDecoder::new(&coded, false);
        let mut contexts = RefinementContexts::new(params.template, &budget).unwrap();
        for (image, reference, (dx, dy)) in cases {
            let bitmap = &reference.to_plane(&budget);
            let (w, h) = (image.width as u32, image.height as u32);
            let mut plane = Plane::new(w, h, false, &budget).unwrap();
            let reference = Reference { bitmap, dx, dy };
            decode(&mut mq, params, reference, &mut contexts, &mut plane).unwrap();
            assert_eq!(Image::from_plane(&plane), image, "{params:?}");
        }
    }

    #[test]
    fn round_trips() {
        for template in [0, 1] {
            for typical in [false, true] {
                let params = RefinementParams {
                    template,
                    typical,
                    at: [NOMINAL; 2],
                };
                check(&params, 31);
            }
        }
    }

    #[test]
    fn moved_adaptive_pixels_round_trip() {
        let mut rng = XorShift::new(4);
        for round in 0..60u32 {
            let mut at = [NOMINAL; 2];
            if round % 3 != 0 {
                let dy = -(rng.below(4) as i8);
                let dx = match dy {
                    0 => -1 - rng.below(9) as i8,
                    _ => rng.below(20) as i8 - 10,
                };
                at[0] = (dx, dy);
            }
            if round % 3 != 1 {
                at[1] = (rng.below(20) as i8 - 10, rng.below(20) as i8 - 10);
            }
            let params = RefinementParams {
                template: 0,
                typical: round % 2 == 0,
                at,
            };
            check(&params, round.into());
        }
    }

    #[test]
    fn far_references_read_as_white() {
        let budget = big_budget();
        let bitmap = &Plane::new(8, 8, true, &budget).unwrap();
        for d in [-1 << 40, 1 << 40] {
            let params = RefinementParams {
                template: 0,
                typical: true,
                at: [(127, 127), (-128, -128)],
            };
            let mut contexts = RefinementContexts::new(0, &budget).unwrap();
            let mut plane = Plane::new(20, 20, false, &budget).unwrap();
            let mut mq = MqDecoder::new(&[0x12, 0x34, 0x56, 0x78], false);
            let reference = Reference {
                bitmap,
                dx: d,
                dy: d,
            };
            decode(&mut mq, &params, reference, &mut contexts, &mut plane).unwrap();
        }
    }
}
