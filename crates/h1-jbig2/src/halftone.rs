//! Pattern dictionaries (T.88 6.7 and 7.4.4) and halftone regions (6.6, 7.4.5 and Annex C).

use crate::Error;
use crate::arith::MqDecoder;
use crate::bitmap::{CombineOp, Plane};
use crate::bits::{BitReader, ByteReader};
use crate::budget::{Budget, Held};
use crate::generic::{self, GenericContexts, GenericParams};
use crate::mmr;
use crate::text_region::id_bits;

/// The patterns of a dictionary, side by side in a single bitmap.
pub(crate) struct PatternDict {
    bitmap: Plane,
    width: u32,
    /// Number of patterns, at least 1.
    count: u32,
}

impl PatternDict {
    /// Decodes a pattern dictionary segment.
    pub fn decode(data: &[u8], truncated: bool, budget: &Budget) -> Result<Self, Error> {
        let mut fields = ByteReader::new(data);
        let flags = fields.u8()?;
        let width = fields.u8()?;
        let height = fields.u8()?;
        let last = fields.u32()?;
        if width == 0 || height == 0 {
            return Err(Error::InvalidSegment("empty patterns"));
        }
        let total_width = u32::try_from((u64::from(last) + 1) * u64::from(width))
            .map_err(|_| Error::LimitExceeded("pattern dictionary size"))?;
        let mut bitmap = Plane::new(total_width, height.into(), false, budget)?;
        let mut coder = BitmapCoder::new(fields.rest(), truncated, flags, budget)?;
        // Table 27. A position beyond the reach of an adaptive pixel wraps, as its field would.
        coder.params.at[0] = (width.wrapping_neg() as i8, 0);
        coder.decode(None, &mut bitmap)?;
        Ok(Self {
            bitmap,
            width: width.into(),
            count: last + 1,
        })
    }
}

/// Decodes the bitmaps of a segment one after the other, either with MMR or arithmetic coding.
struct BitmapCoder<'a> {
    source: Source<'a>,
    params: GenericParams,
}

enum Source<'a> {
    Mmr(BitReader<'a>),
    Arithmetic(MqDecoder<'a>, GenericContexts),
}

impl<'a> BitmapCoder<'a> {
    /// `flags` has the coding in bit 0 and the template in bits 1 and 2.
    fn new(data: &'a [u8], truncated: bool, flags: u8, budget: &Budget) -> Result<Self, Error> {
        let template = flags >> 1 & 3;
        Ok(Self {
            source: if flags & 1 != 0 {
                Source::Mmr(BitReader::new(data))
            } else {
                Source::Arithmetic(
                    MqDecoder::new(data, truncated),
                    GenericContexts::new(template, budget)?,
                )
            },
            // The adaptive pixels of Table C.4.
            params: GenericParams {
                template,
                typical: false,
                at: [
                    (if template <= 1 { 3 } else { 2 }, -1),
                    (-3, -1),
                    (2, -2),
                    (-2, -2),
                ],
            },
        })
    }

    fn decode(&mut self, skip: Option<&Plane>, out: &mut Plane) -> Result<(), Error> {
        match &mut self.source {
            Source::Mmr(bits) => mmr::decode(bits, out),
            Source::Arithmetic(mq, contexts) => {
                generic::decode(mq, &self.params, skip, contexts, out)
            }
        }
    }
}

/// The data of a halftone region segment, after the region information field.
pub(crate) struct HalftoneSegment<'a> {
    flags: u8,
    op: CombineOp,
    grid: Grid,
    data: &'a [u8],
    truncated: bool,
}

/// The halftone grid: HGW, HGH, HGX, HGY, HRX and HRY.
struct Grid {
    width: u32,
    height: u32,
    x: i64,
    y: i64,
    step_x: i64,
    step_y: i64,
}

impl Grid {
    /// Position of the pattern of a cell in the region.
    fn position(&self, column: u32, row: u32) -> (i64, i64) {
        let (m, n) = (i64::from(row), i64::from(column));
        (
            (self.x + m * self.step_y + n * self.step_x) >> 8,
            (self.y + m * self.step_x - n * self.step_y) >> 8,
        )
    }
}

impl<'a> HalftoneSegment<'a> {
    /// Reads the fields of 7.4.5.1.
    pub fn parse(mut fields: ByteReader<'a>, truncated: bool) -> Result<Self, Error> {
        let flags = fields.u8()?;
        Ok(Self {
            flags,
            op: CombineOp::from_code(flags >> 4 & 7)?,
            grid: Grid {
                width: fields.u32()?,
                height: fields.u32()?,
                x: fields.i32()?.into(),
                y: fields.i32()?.into(),
                step_x: fields.u16()?.into(),
                step_y: fields.u16()?.into(),
            },
            data: fields.rest(),
            truncated,
        })
    }

    /// HDEFPIXEL, the colour that the bitmap starts with.
    pub fn background(&self) -> bool {
        self.flags & 0x80 != 0
    }

    /// Decodes the region into `out`, which must have the background colour.
    pub fn decode(&self, patterns: &PatternDict, out: &mut Plane) -> Result<(), Error> {
        let grid = &self.grid;
        let budget = &out.budget().clone();
        budget.check_pixels(grid.width, grid.height)?;
        if grid.width == 0 || grid.height == 0 {
            return Ok(());
        }
        let mmr = self.flags & 1 != 0;
        let skip = if self.flags & 8 != 0 && !mmr {
            Some(self.skip_mask(patterns, out)?)
        } else {
            None
        };

        // Bit planes of the gray values, most significant first (C.5). If the data is damaged the
        // planes that are missing count as 0.
        let mut coder = BitmapCoder::new(self.data, self.truncated, self.flags, budget)?;
        let mut planes = Held::new(budget);
        let mut result = Ok(());
        for _ in 0..id_bits(patterns.count as usize) {
            let mut plane = Plane::new(grid.width, grid.height, false, budget)?;
            result = coder.decode(skip.as_ref(), &mut plane);
            if result.is_err() && planes.is_empty() {
                return result;
            }
            planes.push(plane)?;
            if result.is_err() {
                break;
            }
        }
        let missing = id_bits(patterns.count as usize) - planes.len() as u32;

        for row in 0..grid.height {
            budget.spend(u64::from(grid.width) * (2 + planes.len() as u64))?;
            for column in 0..grid.width {
                let mut gray = 0;
                let mut bit = 0;
                for plane in planes.iter() {
                    // Undo the Gray coding.
                    bit ^= plane.get(column.into(), row.into());
                    gray = gray << 1 | bit;
                }
                let index = (gray << missing).min(patterns.count - 1);
                let (x, y) = grid.position(column, row);
                let from = index * patterns.width;
                out.draw_columns(&patterns.bitmap, from, patterns.width, x, y, self.op)?;
            }
        }
        result
    }

    /// HSKIP: the cells whose pattern falls completely outside the region (6.6.5.1).
    fn skip_mask(&self, patterns: &PatternDict, out: &Plane) -> Result<Plane, Error> {
        let grid = &self.grid;
        let mut mask = Plane::new(grid.width, grid.height, false, out.budget())?;
        let stride = mask.stride();
        for (row, bytes) in (0..grid.height).zip(mask.data_mut().chunks_exact_mut(stride)) {
            out.budget().spend(grid.width.into())?;
            for column in 0..grid.width {
                let (x, y) = grid.position(column, row);
                if x + i64::from(patterns.width) <= 0
                    || x >= i64::from(out.width())
                    || y + i64::from(patterns.bitmap.height()) <= 0
                    || y >= i64::from(out.height())
                {
                    bytes[(column / 8) as usize] |= 0x80 >> (column % 8);
                }
            }
        }
        Ok(mask)
    }
}
