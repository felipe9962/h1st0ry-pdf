//! Exact area resampling of rows of samples.
//!
//! An output pixel is the integral of the image over a rectangle of samples. The rows that lie wholly
//! inside it are added column by column in integers, which vectorises well, and the columns are added up
//! once per output row; only the samples cut by the border of the rectangle need a weight.

/// Samples that one output cell covers along one axis: `n` of them from `i`, all with weight 1 but for
/// the first (`w0`) and, when there are several, the last (`w1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub i: u32,
    pub n: u32,
    pub w0: f64,
    pub w1: f64,
}

/// One axis of the output grid laid over the samples.
#[derive(Clone, Debug)]
pub struct Axis {
    pub spans: Vec<Span>,
    /// For a cell of three samples at the most, the weights of the two after its first, zero for
    /// one that it has not: with three the one in the middle is whole.
    pub near: Vec<[f64; 2]>,
    /// Fraction of each cell that lies on the image.
    pub cov: Vec<f64>,
    /// Samples that some cell needs.
    pub lo: u32,
    pub hi: u32,
    /// Size of a cell, in samples.
    pub step: f64,
}

/// Edges closer than this to a sample border are on it.
const SNAP: f64 = 1e-9;

/// Edge `i` of `n` equal cells between `a` and `b`.
pub fn edge(a: f64, b: f64, i: usize, n: usize) -> f64 {
    let v = if i == n { b } else { a + (b - a) * (i as f64 / n as f64) };
    let r = v.round();
    if (v - r).abs() <= SNAP * ((b - a) / n as f64).min(1.0) { r } else { v }
}

impl Axis {
    /// `n` cells between sample coordinates `a < b`; there is image between 0 and `extent`, which may
    /// end inside a sample. Sample `i` begins at `i - shift`, and the last one reaches the end.
    pub fn new(a: f64, b: f64, n: usize, extent: f64, shift: f64) -> Axis {
        let step = (b - a) / n as f64;
        let end = extent.ceil() as u32;
        let mut axis =
            Axis { spans: Vec::with_capacity(n), near: Vec::new(), cov: Vec::with_capacity(n), lo: u32::MAX, hi: 0, step };
        let mut e0 = edge(a, b, 0, n);
        for k in 0..n {
            let e1 = edge(a, b, k + 1, n);
            let (u0, u1) = (e0.max(0.0), e1.min(extent));
            if u1 <= u0 {
                let i = if e1 <= 0.0 { 0 } else { end };
                axis.spans.push(Span { i, n: 0, w0: 0.0, w1: 0.0 });
                axis.cov.push(0.0);
            } else {
                let (v0, v1) = (u0 + shift, u1 + shift);
                let first = v0.floor().min(end as f64 - 1.0);
                let last = v1.ceil().min(end as f64);
                let n = (last - first) as u32;
                let s = if n == 1 {
                    // A cell inside one sample, and wholly on the image, takes of it what a cell
                    // measures: all of them the same, as they are, and not each what is left of
                    // taking one of its edges from the other.
                    let whole = e0 >= 0.0 && e1 <= extent;
                    Span { i: first as u32, n, w0: if whole { step } else { v1 - v0 }, w1: 0.0 }
                } else {
                    Span { i: first as u32, n, w0: first + 1.0 - v0, w1: v1 - (last - 1.0) }
                };
                axis.lo = axis.lo.min(s.i);
                axis.hi = axis.hi.max(s.i + n);
                axis.cov.push(if e0 >= 0.0 && e1 <= extent { 1.0 } else { ((u1 - u0) / step).min(1.0) });
                axis.spans.push(s);
            }
            e0 = e1;
        }
        if axis.hi == 0 {
            axis.lo = 0;
        }
        axis.near = axis.spans.iter().map(|s| if s.n == 3 { [1.0, s.w1] } else { [s.w1, 0.0] }).collect();
        axis
    }

    /// Cells that touch samples `a..b`.
    pub fn cells(&self, a: u32, b: u32) -> std::ops::Range<usize> {
        let lo = self.spans.partition_point(|s| s.i + s.n <= a);
        let hi = self.spans.partition_point(|s| s.i < b);
        lo..hi.max(lo)
    }
}

/// The output grid over the samples.
#[derive(Clone, Debug)]
pub struct Grid {
    pub x: Axis,
    pub y: Axis,
}

/// A row of samples, from column `Grid::x.lo` on, interleaved.
#[derive(Clone, Copy)]
pub enum Row<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
}

trait Elem: Copy {
    /// Sums of up to 65536 of them fit in 32 bits.
    const NARROW: bool;
    fn get(self) -> u32;
}
impl Elem for u8 {
    const NARROW: bool = true;
    #[inline(always)]
    fn get(self) -> u32 {
        self as u32
    }
}
impl Elem for u16 {
    const NARROW: bool = true;
    #[inline(always)]
    fn get(self) -> u32 {
        self as u32
    }
}
impl Elem for u32 {
    const NARROW: bool = false;
    #[inline(always)]
    fn get(self) -> u32 {
        self
    }
}

#[inline]
fn sum_px<T: Elem, const NC: usize>(px: &[T]) -> [u64; NC] {
    let mut s = [0u64; NC];
    if T::NARROW {
        for part in px.chunks(65536 * NC) {
            let mut t = [0u32; NC];
            for p in part.as_chunks::<NC>().0 {
                for c in 0..NC {
                    t[c] += p[c].get();
                }
            }
            for c in 0..NC {
                s[c] += t[c] as u64;
            }
        }
    } else {
        for p in px.as_chunks::<NC>().0 {
            for c in 0..NC {
                s[c] += p[c].get() as u64;
            }
        }
    }
    s
}

/// Weighted sums of a row over the cells of the horizontal axis.
fn sum_row<T: Elem, const NC: usize>(row: &[T], x: &Axis, out: &mut [f64], add: bool) {
    let lo = x.lo as usize;
    // Values worked out at once: those of a sample, and with three of them the one after, which
    // is left out.
    let lanes = if NC == 1 { 1 } else { 4 };
    for ((s, near), o) in x.spans.iter().zip(&x.near).zip(out.as_chunks_mut::<NC>().0) {
        let mut v = [0.0f64; NC];
        let at = (s.i as usize).wrapping_sub(lo).wrapping_mul(NC);
        let few = T::NARROW && (1..=3).contains(&s.n);
        if few && let Some(px) = row.get(at..at.wrapping_add(2 * NC + lanes)) {
            // Three samples at the most, and three to read: one that the cell has not weighs
            // nothing, and what is added is what the cell adds, in its order.
            let mut t = [0.0f64; 4];
            for c in 0..lanes {
                t[c] = (s.w0 * px[c].get() as f64 + near[0] * px[NC + c].get() as f64) + near[1] * px[2 * NC + c].get() as f64;
            }
            v.copy_from_slice(&t[..NC]);
        } else if s.n > 0 {
            let n = s.n as usize;
            let px = &row[(s.i as usize - lo) * NC..][..n * NC];
            if n > 2 {
                let mid = sum_px::<T, NC>(&px[NC..(n - 1) * NC]);
                for c in 0..NC {
                    v[c] = mid[c] as f64;
                }
            }
            for c in 0..NC {
                v[c] += s.w0 * px[c].get() as f64;
            }
            if n > 1 {
                for c in 0..NC {
                    v[c] += s.w1 * px[(n - 1) * NC + c].get() as f64;
                }
            }
        }
        for c in 0..NC {
            o[c] = if add { o[c] + v[c] } else { v[c] };
        }
    }
}

fn sum_any<T: Elem>(row: &[T], nc: usize, x: &Axis, out: &mut [f64], add: bool) {
    match nc {
        1 => sum_row::<T, 1>(row, x, out, add),
        3 => sum_row::<T, 3>(row, x, out, add),
        _ => sum_row::<T, 4>(row, x, out, add),
    }
}

/// Sums waiting for the end of an output row.
pub struct Partial {
    pub j: usize,
    /// `nc` sums per output pixel.
    pub sums: Vec<f64>,
    /// Rows added, by weight.
    pub rows: f64,
    /// The last row of the image that it needs has been added, and so has the first.
    pub first: bool,
    pub last: bool,
    /// Output rows after `j` that are this one over again: made of the same, in the same measure.
    pub again: usize,
}

/// Adds up rows given in order, and hands over the output rows as they are completed.
pub struct Reducer<'g> {
    g: &'g Grid,
    nc: usize,
    /// Current output row, and the end of those of interest.
    j: usize,
    end: usize,
    sums: Vec<f64>,
    rows: f64,
    first: bool,
    /// Columns of whole rows not added to `sums` yet.
    col8: Vec<u16>,
    col16: Vec<u32>,
    in_cols: u32,
    /// Horizontal sums of the row being added, if there.
    row: Vec<f64>,
}

/// Above this many values a row is added up at once: the columns would not stay in any cache.
const MAX_COLUMNS: usize = 1 << 24;

impl<'g> Reducer<'g> {
    /// For output rows `cells`, with `nc` (1, 3 or 4) channels.
    pub fn new(g: &'g Grid, nc: usize, cells: std::ops::Range<usize>) -> Reducer<'g> {
        Reducer {
            g,
            nc,
            j: cells.start,
            end: cells.end.min(g.y.spans.len()),
            sums: vec![0.0; g.x.spans.len() * nc],
            rows: 0.0,
            first: false,
            col8: Vec::new(),
            col16: Vec::new(),
            in_cols: 0,
            row: Vec::new(),
        }
    }

    /// Adds row `y`. Rows must come in increasing order.
    pub fn push(&mut self, y: u32, row: Row<'_>, emit: &mut dyn FnMut(Partial)) {
        let mut summed = false;
        while self.j < self.end {
            let s = self.g.y.spans[self.j];
            if s.i + s.n <= y {
                self.close(false, 0, emit);
                continue;
            }
            if s.i > y {
                break;
            }
            let k = y - s.i;
            let w = if k == 0 {
                s.w0
            } else if k + 1 == s.n {
                s.w1
            } else {
                1.0
            };
            self.first |= k == 0;
            self.rows += w;
            let len = (self.g.x.hi - self.g.x.lo) as usize * self.nc;
            if w == 1.0 && s.n > 2 && len <= MAX_COLUMNS {
                self.add_columns(row, len);
            } else {
                if !summed {
                    summed = true;
                    self.row.resize(self.sums.len(), 0.0);
                    match row {
                        Row::U8(r) => sum_any(r, self.nc, &self.g.x, &mut self.row, false),
                        Row::U16(r) => sum_any(r, self.nc, &self.g.x, &mut self.row, false),
                    }
                }
                for (a, &b) in self.sums.iter_mut().zip(&self.row) {
                    *a += w * b;
                }
            }
            if k + 1 < s.n {
                break;
            }
            // An image enlarged has rows of pixels inside one row of samples: one after another,
            // and all alike.
            let again = if s.n == 1 { self.alike() } else { 0 };
            self.close(true, again, emit);
        }
    }

    /// How many output rows after the current one take the same of the same samples, and cover
    /// as much.
    fn alike(&self) -> usize {
        let y = &self.g.y;
        let (s, cov) = (y.spans[self.j], y.cov[self.j]);
        (self.j + 1..self.end).take_while(|&t| y.spans[t] == s && y.cov[t] == cov).count()
    }

    fn add_columns(&mut self, row: Row<'_>, len: usize) {
        match row {
            Row::U8(r) => {
                self.col8.resize(len, 0);
                for (a, &b) in self.col8.iter_mut().zip(r) {
                    *a += b as u16;
                }
                self.in_cols += 1;
                if self.in_cols == 257 {
                    self.flush();
                }
            }
            Row::U16(r) => {
                self.col16.resize(len, 0);
                for (a, &b) in self.col16.iter_mut().zip(r) {
                    *a += b as u32;
                }
                self.in_cols += 1;
                if self.in_cols == 65537 {
                    self.flush();
                }
            }
        }
    }

    fn flush(&mut self) {
        if self.in_cols == 0 {
            return;
        }
        self.in_cols = 0;
        if !self.col8.is_empty() {
            sum_any(&self.col8, self.nc, &self.g.x, &mut self.sums, true);
            self.col8.fill(0);
        }
        if !self.col16.is_empty() {
            sum_any(&self.col16, self.nc, &self.g.x, &mut self.sums, true);
            self.col16.fill(0);
        }
    }

    /// Hands over the current output row, if anything was added to it, for itself and for the `again`
    /// after it that are the same, and goes on to the next.
    fn close(&mut self, last: bool, again: usize, emit: &mut dyn FnMut(Partial)) {
        self.flush();
        if self.rows > 0.0 {
            let n = self.sums.len();
            let sums = std::mem::replace(&mut self.sums, vec![0.0; n]);
            emit(Partial { j: self.j, sums, rows: self.rows, first: self.first, last, again });
        }
        self.rows = 0.0;
        self.first = false;
        self.j += 1 + again;
    }

    /// No more rows: hands over what is left.
    pub fn finish(&mut self, emit: &mut dyn FnMut(Partial)) {
        if self.j < self.end {
            self.close(false, 0, emit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axis_spans() {
        // Two samples and a half per cell.
        let a = Axis::new(0.0, 10.0, 4, 10.0, 0.0);
        assert_eq!(a.spans[0], Span { i: 0, n: 3, w0: 1.0, w1: 0.5 });
        assert_eq!(a.spans[1], Span { i: 2, n: 3, w0: 0.5, w1: 1.0 });
        assert_eq!(a.cov, [1.0; 4]);
        assert_eq!((a.lo, a.hi), (0, 10));
        // Beyond both ends.
        let a = Axis::new(-3.0, 5.0, 4, 2.0, 0.0);
        assert_eq!(a.spans.iter().map(|s| s.n).collect::<Vec<_>>(), [0, 1, 1, 0]);
        assert_eq!(a.cov, [0.0, 0.5, 0.5, 0.0]);
        assert_eq!((a.spans[0].i, a.spans[3].i), (0, 2));
        // Enlarged: cells inside one sample.
        let a = Axis::new(1.0, 2.0, 5, 3.0, 0.0);
        assert!(a.spans.iter().all(|s| s.i == 1 && s.n == 1 && (s.w0 - 0.2).abs() < 1e-12));
        assert_eq!(a.cells(1, 2), 0..5);
        assert_eq!(a.cells(2, 3), 5..5);
        // Wholly outside.
        let a = Axis::new(20.0, 30.0, 3, 10.0, 0.0);
        assert_eq!((a.lo, a.hi), (0, 0));
        // The last sample is cut.
        let a = Axis::new(0.0, 4.0, 2, 3.5, 0.0);
        assert_eq!(a.spans[1], Span { i: 2, n: 2, w0: 1.0, w1: 0.5 });
        assert_eq!(a.cov, [1.0, 0.75]);
    }

    #[test]
    fn weights_add_up() {
        for (a, b, n) in [(0.0, 46341.0, 1008), (0.3, 977.7, 13), (-5.5, 1200.0, 77)] {
            let ax = Axis::new(a, b, n, 46341.0, 0.0);
            let total: f64 = ax.spans.iter().map(|s| if s.n < 2 { s.w0 } else { s.w0 + s.w1 + (s.n - 2) as f64 }).sum();
            assert!((total - (b - f64::max(a, 0.0))).abs() < 1e-6, "{total}");
        }
    }

    /// Columns wide enough and rows many enough to need every accumulator to be emptied in time.
    #[test]
    fn no_overflow() {
        let g = Grid { x: Axis::new(0.0, 70000.0, 1, 70000.0, 0.0), y: Axis::new(0.0, 700.0, 1, 700.0, 0.0) };
        let row = vec![255u8; 70000];
        let mut r = Reducer::new(&g, 1, 0..1);
        let mut got = Vec::new();
        for y in 0..700 {
            r.push(y, Row::U8(&row), &mut |p| got.push(p));
        }
        r.finish(&mut |p| got.push(p));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sums[0], 255.0 * 70000.0 * 700.0);
        assert!(got[0].first && got[0].last && got[0].rows == 700.0);
        let g = Grid { x: Axis::new(0.0, 3.0, 1, 3.0, 0.0), y: Axis::new(0.0, 70000.0, 1, 70000.0, 0.0) };
        let row = [65535u16; 3];
        let mut r = Reducer::new(&g, 1, 0..1);
        let mut sum = 0.0;
        for y in 0..70000 {
            r.push(y, Row::U16(&row), &mut |p| sum += p.sums[0]);
        }
        r.finish(&mut |p| sum += p.sums[0]);
        assert_eq!(sum, 65535.0 * 3.0 * 70000.0);
    }
}
