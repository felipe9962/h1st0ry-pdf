//! A shorter way to the pixels of an image that is drawn no smaller than it is.
//!
//! Each pixel then takes of two samples across at the most, and of two down. What a row of samples
//! adds up to across is worked out once, for every row of pixels that it has a part in, and a row of
//! pixels is made from one row of those sums, or from two, straight into its place. Every value is
//! multiplied and added in the order in which [`crate::reduce::Reducer`] and [`Painter`] do it, so
//! the pixels are theirs, bit for bit.

use crate::convert::{Format, Linear, Scratch};
use crate::paint::{Canvas, Painter, opaque};
use crate::reduce::{Axis, Grid, Row};
use crate::source::{Role, Samples};
use std::cell::RefCell;
use std::ops::Range;

/// What is needed to draw so the rows of an image under a grid.
pub struct Near {
    /// Values in a sample: one or three.
    nc: usize,
    /// From what the samples of a pixel add up to, to its colour: `l.lo + k * sum`.
    l: Linear,
    k: [f64; 3],
    /// For each pixel across, where in a row of samples the first of its two begins, and what each of
    /// them weighs.
    at: Vec<u32>,
    w: Vec<[f64; 2]>,
    /// The pixels across that do not lie wholly on the image.
    edges: Vec<u32>,
}

/// What a thread keeps from one row of pixels to the next.
#[derive(Default)]
struct Kept {
    /// What two rows of samples add up to across, and which rows they are.
    sums: [Vec<f64>; 2],
    y: [u32; 2],
    tmp: Vec<u8>,
    scratch: Scratch,
}

/// No row of samples.
const NONE: u32 = u32::MAX;

thread_local! {
    static KEPT: RefCell<Kept> = RefCell::new(Kept::default());
}

/// Whether no cell of an axis takes of more than two samples, each with a weight that is a number
/// above nothing: what they add up to is then no less than nothing, whatever the order.
fn fits(axis: &Axis) -> bool {
    let weighs = |w: f64| w > 0.0 && w.is_finite();
    axis.spans.iter().all(|s| s.n == 0 || s.n <= 2 && weighs(s.w0) && (s.n == 1 || weighs(s.w1)))
}

impl Near {
    /// For the colours of `samples` under `grid`, if they can be drawn so: bytes that map linearly to
    /// the colours, and no pixel made of more than two samples either way.
    pub fn new(samples: &Samples<'_>, grid: &Grid) -> Option<Near> {
        let conv = &samples.conv;
        if samples.role != Role::Colour || !conv.narrow() {
            return None;
        }
        let (l, max, nc) = match conv.format() {
            Format::One(l, max) => (l, max, 1),
            Format::Three(l, max) => (l, max, 3),
        };
        let (x, y) = (&grid.x, &grid.y);
        // Two samples are read for every pixel, whether it has them or not.
        if conv.packing.nc != nc || !fits(x) || !fits(y) || x.hi < x.lo + 2 {
            return None;
        }
        let k = l.scale(max * (x.step * y.step));
        if !k.iter().chain(&l.lo).all(|v| v.is_finite()) {
            return None;
        }
        let len = (x.hi - x.lo) as usize * nc;
        let (mut at, mut w) = (Vec::with_capacity(x.spans.len()), Vec::with_capacity(x.spans.len()));
        for s in &x.spans {
            let first = (s.i.saturating_sub(x.lo)) as usize * nc;
            let (a, pair) = match s.n {
                0 => (0, [0.0, 0.0]),
                2 => (first, [s.w0, s.w1]),
                // The one after it weighs nothing; and after the last of the row there is none, so
                // it is the one before that does.
                _ if first + 2 * nc <= len => (first, [s.w0, 0.0]),
                _ => (first - nc, [0.0, s.w0]),
            };
            if a + 2 * nc > len {
                return None;
            }
            at.push(u32::try_from(a).ok()?);
            w.push(pair);
        }
        let edges = (0..x.cov.len()).filter(|&i| x.cov[i] != 1.0).map(|i| i as u32).collect();
        Some(Near { nc, l, k, at, w, edges })
    }

    /// Rows `rows` of the pixels of `p`, which is of `samples` under `grid`, into `out`, as
    /// [`crate::Rows::draw`] leaves them. Says whether it did; if not, `out` holds anything.
    pub fn draw(&self, p: &Painter<'_>, samples: &Samples<'_>, grid: &Grid, rows: Range<usize>, out: &mut [f32]) -> bool {
        let (x, y) = (&grid.x, &grid.y);
        let n = 4 * x.spans.len();
        if n == 0 || out.len() % n != 0 || rows.end > y.spans.len() {
            return false;
        }
        KEPT.with(|kept| {
            let Ok(mut kept) = kept.try_borrow_mut() else { return false };
            let kept = &mut *kept;
            kept.y = [NONE; 2];
            for t in 0..out.len() / n {
                let j = rows.start + t;
                if j >= rows.end {
                    out[t * n..].fill(0.0);
                    break;
                }
                let s = y.spans[j];
                if s.n == 0 {
                    out[t * n..(t + 1) * n].fill(0.0);
                    continue;
                }
                if y.cov[j] != 1.0 {
                    whole_way(p, samples, j, &mut out[t * n..(t + 1) * n]);
                    continue;
                }
                // Rows of pixels inside one row of samples: one after another, and all alike.
                if s.n == 1 && t > 0 && y.spans[j - 1] == s && y.cov[j - 1] == 1.0 {
                    out.copy_within((t - 1) * n..t * n, t * n);
                    continue;
                }
                let Some(qa) = self.have(samples, x, kept, s.i, s.i + 1) else { return false };
                let qb = match s.n {
                    2 => match self.have(samples, x, kept, s.i + 1, s.i) {
                        Some(q) => Some(q),
                        None => return false,
                    },
                    _ => None,
                };
                let (a, b) = (&kept.sums[qa][..], qb.map(|q| &kept.sums[q][..]));
                let w = [s.w0, s.w1];
                let row = &mut out[t * n..(t + 1) * n];
                match self.nc {
                    3 => h1_core::simd::shade3(a, b, w, &self.l.lo, &self.k, row),
                    _ => h1_core::simd::shade1(a, b, w, &self.l.lo, &self.k, row),
                }
                // Those that the image covers in part, the long way.
                for &i in &self.edges {
                    let i = i as usize;
                    let sum: [f64; 3] = std::array::from_fn(|c| {
                        let at = i * self.nc + if self.nc == 1 { 0 } else { c };
                        let v = 0.0 + w[0] * a[at];
                        match b {
                            Some(b) => v + w[1] * b[at],
                            None => v,
                        }
                    });
                    let mut px = opaque(&self.l, self.k, sum, x.cov[i] * y.cov[j]);
                    h1_core::simd::unpremultiply(&mut px);
                    row[4 * i..4 * i + 4].copy_from_slice(&px);
                }
            }
            true
        })
    }

    /// Where the sums across of row `y` of samples are, once made if they were not there: never
    /// where those of row `other` are.
    fn have(&self, samples: &Samples<'_>, x: &Axis, kept: &mut Kept, y: u32, other: u32) -> Option<usize> {
        if let Some(q) = kept.y.iter().position(|&v| v == y) {
            return Some(q);
        }
        let q = (kept.y[0] == other) as usize;
        kept.y[q] = NONE;
        let Kept { sums, tmp, scratch, .. } = kept;
        let raw = samples.row(y, tmp);
        let Row::U8(row) = samples.conv.row(raw, x.lo as usize, x.hi as usize, scratch) else { return None };
        if row.len() != (x.hi - x.lo) as usize * self.nc {
            return None;
        }
        let h = &mut sums[q];
        // One more than there are, for whoever reads or writes four at a time.
        h.resize(self.at.len() * self.nc + 1, 0.0);
        match self.nc {
            3 => h1_core::simd::pairs3(row, &self.at, &self.w, h),
            _ => {
                for ((&at, w), o) in self.at.iter().zip(&self.w).zip(h.iter_mut()) {
                    *o = w[0] * row[at as usize] as f64 + w[1] * row[at as usize + 1] as f64;
                }
            }
        }
        kept.y[q] = y;
        Some(q)
    }
}

/// Row `j` of the pixels the way of every other image, into `out`.
fn whole_way(p: &Painter<'_>, samples: &Samples<'_>, j: usize, out: &mut [f32]) {
    let canvas = Canvas::part(p, j, out).straight(true);
    let mut worker = p.worker(j..j + 1);
    let mut tmp = Vec::new();
    for y in p.needs(j..j + 1) {
        worker.push(y, samples.row(y, &mut tmp), &mut |part| canvas.put(&part));
    }
    worker.finish(&mut |part| canvas.put(&part));
    canvas.blank_rest();
}
