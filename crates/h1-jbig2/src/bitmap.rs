//! Packed bitmaps: the public result type and the decoder's working type.

use crate::Error;
use crate::budget::{Budget, Held, boxed_size};

/// A decoded page: 1 bit per pixel, rows padded to a byte, most significant bit first, bit 1 = black.
///
/// The padding bits at the end of each row are 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bitmap {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `height` rows of `width.div_ceil(8)` bytes.
    pub data: Vec<u8>,
}

/// Combination operators (T.88 7.4.1.5 and 7.4.3.1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CombineOp {
    Or,
    And,
    Xor,
    Xnor,
    Replace,
}

impl CombineOp {
    pub fn from_code(code: u8) -> Result<Self, Error> {
        match code {
            0 => Ok(Self::Or),
            1 => Ok(Self::And),
            2 => Ok(Self::Xor),
            3 => Ok(Self::Xnor),
            4 => Ok(Self::Replace),
            _ => Err(Error::InvalidSegment("unknown combination operator")),
        }
    }
}

/// Memory charged for a bitmap on top of its pixels, so that empty ones are not free.
pub(crate) const PLANE_OVERHEAD: u64 = boxed_size::<Plane>();

/// A bitmap being decoded, charged to the budget. The padding bits of its rows are always 0.
pub(crate) struct Plane {
    width: u32,
    height: u32,
    stride: usize,
    data: Held<u8>,
    _overhead: crate::budget::Charge,
}

impl Plane {
    /// A bitmap with all pixels equal to `fill`.
    pub fn new(width: u32, height: u32, fill: bool, budget: &Budget) -> Result<Self, Error> {
        budget.check_pixels(width, height)?;
        let stride = width.div_ceil(8) as usize;
        let len = stride
            .checked_mul(height as usize)
            .ok_or(Error::LimitExceeded("bitmap size"))?;
        let overhead = budget.hold(PLANE_OVERHEAD)?;
        let mut plane = Self {
            width,
            height,
            stride,
            data: Held::filled(if fill { 0xFF } else { 0 }, len, budget)?,
            _overhead: overhead,
        };
        if fill {
            plane.clear_padding(0);
        }
        Ok(plane)
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn stride(&self) -> usize {
        self.stride
    }

    pub fn budget(&self) -> &Budget {
        self.data.budget()
    }

    /// All rows, `stride` bytes each.
    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    /// Replaces all rows with `data`, which must have the same size.
    pub fn set_data(&mut self, data: &[u8]) {
        for (to, from) in self.data.iter_mut().zip(data) {
            *to = *from;
        }
        self.clear_padding(0);
    }

    /// The bytes of row `y`; empty when the row is outside the bitmap.
    pub fn row(&self, y: i64) -> &[u8] {
        if y < 0 || y >= i64::from(self.height) {
            return &[];
        }
        let start = y as usize * self.stride;
        self.data.get(start..start + self.stride).unwrap_or(&[])
    }

    /// The value of a pixel; 0 outside the bitmap.
    pub fn get(&self, x: i64, y: i64) -> u32 {
        bit_at(self.row(y), x)
    }

    /// Copies row `y - 1` over row `y` (row -1 is all 0).
    pub fn repeat_row(&mut self, y: u32) {
        let start = y as usize * self.stride;
        if y > 0 {
            self.data.copy_within(start - self.stride..start, start);
        }
    }

    /// Drops the rows from `height` on.
    pub fn truncate(&mut self, height: u32) {
        if height < self.height {
            self.height = height;
            self.data.truncate(height as usize * self.stride);
        }
    }

    /// Adds rows of `fill` pixels until the bitmap is `height` rows high.
    pub fn grow(&mut self, height: u32, fill: bool) -> Result<(), Error> {
        if height <= self.height {
            return Ok(());
        }
        let budget = self.data.budget().clone();
        budget.check_pixels(self.width, height)?;
        let len = self
            .stride
            .checked_mul(height as usize)
            .ok_or(Error::LimitExceeded("bitmap size"))?;
        self.data.extend_to(len, if fill { 0xFF } else { 0 })?;
        let old = self.height;
        self.height = height;
        if fill {
            self.clear_padding(old);
        }
        Ok(())
    }

    /// Copies the `width` × `height` rectangle at (`x`, `y`); pixels outside this bitmap are 0.
    pub fn crop(&self, x: i64, y: i64, width: u32, height: u32) -> Result<Self, Error> {
        let mut out = Self::new(width, height, false, self.data.budget())?;
        out.draw(
            self,
            x.saturating_neg(),
            y.saturating_neg(),
            CombineOp::Replace,
        )?;
        Ok(out)
    }

    /// Combines `src` into this bitmap with its top left corner at (`x`, `y`), clipping it.
    pub fn draw(&mut self, src: &Plane, x: i64, y: i64, op: CombineOp) -> Result<(), Error> {
        self.draw_columns(src, 0, src.width, x, y, op)
    }

    /// Like [`Plane::draw`] for the `width` columns of `src` that start at column `src_x`.
    pub fn draw_columns(
        &mut self,
        src: &Plane,
        src_x: u32,
        width: u32,
        x: i64,
        y: i64,
        op: CombineOp,
    ) -> Result<(), Error> {
        let Some(area) = Area::clip(src, src_x, width, x, y, self) else {
            return Ok(());
        };
        self.data.budget().spend(area.work())?;
        self.combine(src, &area, op);
        Ok(())
    }

    /// Like [`Plane::draw`], but draws even if that exhausts the work allowance.
    pub fn draw_anyway(&mut self, src: &Plane, x: i64, y: i64, op: CombineOp) -> Result<(), Error> {
        let Some(area) = Area::clip(src, 0, src.width, x, y, self) else {
            return Ok(());
        };
        let result = self.data.budget().spend(area.work());
        self.combine(src, &area, op);
        result
    }

    fn combine(&mut self, src: &Plane, area: &Area, op: CombineOp) {
        match op {
            CombineOp::Or => self.blit(src, area, |d, s, mask| d | (s & mask)),
            CombineOp::And => self.blit(src, area, |d, s, mask| d & (s | !mask)),
            CombineOp::Xor => self.blit(src, area, |d, s, mask| d ^ (s & mask)),
            CombineOp::Xnor => self.blit(src, area, |d, s, mask| d ^ (!s & mask)),
            CombineOp::Replace => self.blit(src, area, |d, s, mask| (d & !mask) | (s & mask)),
        }
    }

    /// Runs `combine(destination, source, mask)` over the bytes of a clipped, non-empty area.
    fn blit(&mut self, src: &Plane, area: &Area, combine: impl Fn(u8, u8, u8) -> u8) {
        let first = (area.left >> 3) as usize;
        let last = ((area.right - 1) >> 3) as usize;
        let first_mask = 0xFFu8 >> (area.left & 7);
        let last_mask = 0xFFu8 << (7 - ((area.right - 1) & 7));
        // Source column that lands on the most significant bit of the first destination byte. It can
        // be negative; those bits are masked out.
        let start = first as i64 * 8 - area.x + area.source_x;
        let shift = (start & 7) as u32;
        let base = start >> 3;

        for y in area.top..area.bottom {
            let from = src.row(y - area.y);
            let row = y as usize * self.stride;
            let Some(to) = self.data.get_mut(row + first..=row + last) else {
                return;
            };
            let mut high = byte_at(from, base);
            let count = to.len();
            for (i, out) in to.iter_mut().enumerate() {
                let low = byte_at(from, base + i as i64 + 1);
                let value = (((high << 8 | low) << shift) >> 8) as u8;
                high = low;
                let mut mask = 0xFF;
                if i == 0 {
                    mask &= first_mask;
                }
                if i + 1 == count {
                    mask &= last_mask;
                }
                *out = combine(*out, value, mask);
            }
        }
    }

    pub fn into_bitmap(self) -> Bitmap {
        Bitmap {
            width: self.width,
            height: self.height,
            data: self.data.into_vec(),
        }
    }

    fn clear_padding(&mut self, from_row: u32) {
        let used = self.width & 7;
        if used != 0 {
            let mask = 0xFFu8 << (8 - used);
            let stride = self.stride;
            for row in self.data.chunks_exact_mut(stride).skip(from_row as usize) {
                if let Some(byte) = row.last_mut() {
                    *byte &= mask;
                }
            }
        }
    }
}

/// The part of a bitmap that a drawing operation touches, never empty.
struct Area {
    left: i64,
    right: i64,
    top: i64,
    bottom: i64,
    /// First column of the source, and where it goes together with its first row.
    source_x: i64,
    x: i64,
    y: i64,
}

impl Area {
    fn clip(src: &Plane, src_x: u32, width: u32, x: i64, y: i64, to: &Plane) -> Option<Self> {
        let right = x.saturating_add(width.into());
        let bottom = y.saturating_add(src.height.into());
        let area = Self {
            left: x.max(0),
            right: right.min(to.width.into()),
            top: y.max(0),
            bottom: bottom.min(to.height.into()),
            source_x: src_x.into(),
            x,
            y,
        };
        (area.left < area.right && area.top < area.bottom).then_some(area)
    }

    /// The work of combining the area.
    fn work(&self) -> u64 {
        let rows = (self.bottom - self.top) as u64;
        let columns = (self.right - self.left) as u64;
        4 + rows * (2 + columns / 32)
    }
}

fn byte_at(row: &[u8], index: i64) -> u32 {
    // A negative index becomes a huge one, outside any row.
    row.get(index as usize).map_or(0, |&b| u32::from(b))
}

/// Pixel `x` of a packed row; 0 outside the row.
#[inline(always)]
pub(crate) fn bit_at(row: &[u8], x: i64) -> u32 {
    match row.get((x >> 3) as usize) {
        Some(&byte) => u32::from(byte >> (7 - (x & 7))) & 1,
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;
    use crate::test_support::{XorShift, big_budget};

    fn random_plane(width: u32, height: u32, rng: &mut XorShift, budget: &Budget) -> Plane {
        let mut plane = Plane::new(width, height, false, budget).unwrap();
        for byte in plane.data_mut() {
            *byte = rng.next() as u8;
        }
        plane.clear_padding(0);
        plane
    }

    #[test]
    fn filled_bitmaps_have_clean_padding() {
        let budget = big_budget();
        let mut plane = Plane::new(11, 2, true, &budget).unwrap();
        plane.grow(3, true).unwrap();
        plane.grow(4, false).unwrap();
        assert_eq!(
            plane.into_bitmap(),
            Bitmap {
                width: 11,
                height: 4,
                data: vec![0xFF, 0xE0, 0xFF, 0xE0, 0xFF, 0xE0, 0, 0],
            }
        );
    }

    #[test]
    fn draw_matches_a_pixel_by_pixel_model() {
        let budget = big_budget();
        let mut rng = XorShift::new(7);
        for round in 0..4000u32 {
            let dst = random_plane(1 + rng.below(70), 1 + rng.below(6), &mut rng, &budget);
            let src = random_plane(1 + rng.below(70), 1 + rng.below(6), &mut rng, &budget);
            let src_x = rng.below(src.width());
            let width = 1 + rng.below(src.width() - src_x);
            let x = i64::from(rng.below(160)) - 80;
            let y = i64::from(rng.below(16)) - 8;
            let op = CombineOp::from_code((round % 5) as u8).unwrap();
            let mut out = dst.crop(0, 0, dst.width(), dst.height()).unwrap();
            out.draw_columns(&src, src_x, width, x, y, op).unwrap();
            for py in 0..i64::from(dst.height()) {
                for px in 0..i64::from(dst.width()) + 8 {
                    let d = dst.get(px, py);
                    let (sx, sy) = (px - x, py - y);
                    let covered = (0..i64::from(width)).contains(&sx)
                        && (0..i64::from(src.height())).contains(&sy)
                        && px < i64::from(dst.width());
                    let s = src.get(sx + i64::from(src_x), sy);
                    let expected = match (covered, op) {
                        (false, _) => d,
                        (_, CombineOp::Or) => d | s,
                        (_, CombineOp::And) => d & s,
                        (_, CombineOp::Xor) => d ^ s,
                        (_, CombineOp::Xnor) => 1 ^ d ^ s,
                        (_, CombineOp::Replace) => s,
                    };
                    assert_eq!(out.get(px, py), expected, "round {round} at {px},{py}");
                }
            }
        }
    }

    #[test]
    fn draw_far_outside_is_a_no_op() {
        let budget = big_budget();
        let mut plane = Plane::new(8, 1, false, &budget).unwrap();
        let ink = Plane::new(8, 1, true, &budget).unwrap();
        for far in [i64::MIN, i64::MAX, -8, 8] {
            plane.draw(&ink, far, 0, CombineOp::Or).unwrap();
            plane.draw(&ink, 0, far, CombineOp::Or).unwrap();
        }
        assert_eq!(plane.row(0), [0]);
    }

    #[test]
    fn drawing_takes_work_in_proportion_to_the_area() {
        let budget = Budget::new(&Limits {
            max_pixels: 1_000_000,
            max_alloc_bytes: 1_000_000,
            until: None,
        });
        // Leaves about 4 units for each of the million pixels.
        budget.spend(1 << 26).unwrap();
        let mut page = Plane::new(1000, 1000, false, &budget).unwrap();
        let region = Plane::new(1000, 1000, true, &budget).unwrap();
        let mut times = 0;
        while page.draw(&region, 0, 0, CombineOp::Xor).is_ok() {
            times += 1;
        }
        assert!((50..200).contains(&times), "{times}");
        // Nothing more can be drawn, except what must be shown whatever it takes.
        let before = page.get(5, 5);
        assert!(page.draw(&region, 0, 0, CombineOp::Xor).is_err());
        assert_eq!(page.get(5, 5), before);
        assert!(page.draw_anyway(&region, 0, 0, CombineOp::Xor).is_err());
        assert_eq!(page.get(5, 5), before ^ 1);
    }

    #[test]
    fn oversized_bitmaps_are_refused() {
        let budget = big_budget();
        for (w, h) in [(u32::MAX, u32::MAX), (1 << 20, 1 << 20), (1, u32::MAX)] {
            assert!(Plane::new(w, h, false, &budget).is_err());
        }
        assert!(Plane::new(u32::MAX, 0, false, &budget).is_ok());
        assert!(Plane::new(0, u32::MAX, false, &budget).is_ok());
    }
}
