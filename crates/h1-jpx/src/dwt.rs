//! Tile-component reconstruction: dequantisation (ITU-T T.800 Annex E) and the inverse discrete
//! wavelet transform (Annex F).

use std::sync::{Mutex, PoisonError};

use crate::budget::{Budget, filled};
use crate::error::Error;
use crate::header::Transform;
use crate::packet::{PlacedBlock, Rect, TileComponent};
use crate::parallel::for_each;
use crate::t1::{BlockParams, Workspace};

// Lifting parameters of the 9-7 filter (Table F.4).
const ALPHA: f32 = -1.586_134_3;
const BETA: f32 = -0.052_980_12;
const GAMMA: f32 = 0.882_911_1;
const DELTA: f32 = 0.443_506_85;
const K: f32 = 1.230_174_1;

/// Samples to decode that are worth the start of one more thread.
const SAMPLES_PER_THREAD: usize = 1 << 15;

/// Columns transformed together in the vertical direction.
const STRIP: usize = 16;

/// Numeric type of wavelet coefficients, tied to the filter that produces it.
pub(crate) trait Sample: Copy + Default + Send + Sync {
    /// Lifting steps in decoding order. Even ones update the low-pass samples from the high-pass
    /// ones, odd ones the other way round.
    const STEPS: usize;
    const SCALES: bool;
    fn lift(step: usize, target: Self, before: Self, after: Self) -> Self;
    /// Gains applied before the lifting steps.
    fn scale_low(self) -> Self;
    fn scale_high(self) -> Self;
    /// A signal of one sample at an odd position.
    fn halve(self) -> Self;
    /// Coefficient from twice its quantised magnitude, half a quantisation step, and its sign.
    fn from_code(twice: u64, negative: bool, half_step: f32) -> Self;
}

macro_rules! reversible {
    ($t:ty) => {
        impl Sample for $t {
            const STEPS: usize = 2;
            const SCALES: bool = false;

            #[inline(always)]
            fn lift(step: usize, target: Self, before: Self, after: Self) -> Self {
                let sum = before.wrapping_add(after);
                match step {
                    0 => target.wrapping_sub(sum.wrapping_add(2) >> 2),
                    _ => target.wrapping_add(sum >> 1),
                }
            }

            #[inline(always)]
            fn scale_low(self) -> Self {
                self
            }

            #[inline(always)]
            fn scale_high(self) -> Self {
                self
            }

            fn halve(self) -> Self {
                self / 2
            }

            #[inline(always)]
            fn from_code(twice: u64, negative: bool, _: f32) -> Self {
                let magnitude = (twice >> 1) as Self;
                if negative {
                    magnitude.wrapping_neg()
                } else {
                    magnitude
                }
            }
        }
    };
}

reversible!(i32);
reversible!(i64);

impl Sample for f32 {
    const STEPS: usize = 4;
    const SCALES: bool = true;

    #[inline(always)]
    fn lift(step: usize, target: Self, before: Self, after: Self) -> Self {
        let factor = match step {
            0 => DELTA,
            1 => GAMMA,
            2 => BETA,
            _ => ALPHA,
        };
        target - factor * (before + after)
    }

    #[inline(always)]
    fn scale_low(self) -> Self {
        self * K
    }

    #[inline(always)]
    fn scale_high(self) -> Self {
        self * (1.0 / K)
    }

    fn halve(self) -> Self {
        self * 0.5
    }

    #[inline(always)]
    fn from_code(twice: u64, negative: bool, half_step: f32) -> Self {
        let magnitude = twice as f32 * half_step;
        if negative { -magnitude } else { magnitude }
    }
}

/// Samples of a component in one tile, before the level shift.
#[derive(Debug)]
pub(crate) enum Samples {
    Int(Vec<i32>),
    /// For components too deep for 32-bit arithmetic.
    Long(Vec<i64>),
    Real(Vec<f32>),
}

impl Samples {
    fn zeroed(kind: SampleKind, len: usize) -> Result<Self, Error> {
        Ok(match kind {
            SampleKind::Int => Self::Int(filled(0, len)?),
            SampleKind::Long => Self::Long(filled(0, len)?),
            SampleKind::Real => Self::Real(filled(0.0, len)?),
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum SampleKind {
    Int,
    Long,
    Real,
}

/// A decoded tile-component: `rect` in the coordinates of the component at the reduced resolution,
/// samples row by row without padding.
#[derive(Debug)]
pub(crate) struct Plane {
    pub rect: Rect,
    pub samples: Samples,
}

/// A tile-component to be decoded: its state, and the bit depth of the component.
#[derive(Clone, Copy)]
pub(crate) struct Source<'t, 'a> {
    pub component: &'t TileComponent<'a>,
    pub bits: u8,
}

struct Job<'t, 'a> {
    plane: usize,
    placed: PlacedBlock<'t, 'a>,
    /// Position of the code-block in the plane.
    at: usize,
    stride: usize,
    params: BlockParams,
    half_step: f32,
}

/// Decode tile-components at `1 / 2^reduce` of their size, using up to `threads` threads.
///
/// `reduce` must not exceed the decomposition levels of any of them.
pub(crate) fn reconstruct(
    sources: &[Source<'_, '_>],
    reduce: u8,
    threads: usize,
    budget: &mut Budget,
) -> Result<Vec<Plane>, Error> {
    // The components of one tile use the same arithmetic, so that they can be combined.
    let deep = sources.iter().any(|s| s.bits > 20);
    let mut planes = Vec::with_capacity(sources.len());
    let mut jobs = Vec::new();
    let mut total = 0usize;
    for (index, source) in sources.iter().enumerate() {
        let tc = source.component;
        let kept = tc.coding.levels.saturating_sub(reduce);
        let rect = tc
            .resolutions
            .get(usize::from(kept))
            .map(|r| r.rect)
            .unwrap_or_default();
        let kind = match tc.coding.transform {
            Transform::Irreversible97 => SampleKind::Real,
            Transform::Reversible53 if deep => SampleKind::Long,
            Transform::Reversible53 => SampleKind::Int,
        };
        let len = rect
            .width()
            .checked_mul(rect.height())
            .ok_or(Error::LimitExceeded("tile size"))?;
        budget.alloc(len.saturating_mul(match kind {
            SampleKind::Long => 8,
            _ => 4,
        }))?;
        total = total.saturating_add(len);
        collect_jobs(source, index, usize::from(kept), rect.width(), &mut jobs);
        planes.push(Mutex::new(Plane {
            rect,
            samples: Samples::zeroed(kind, len)?,
        }));
    }
    budget.alloc(jobs.len().saturating_mul(2 * size_of::<Job<'_, '_>>()))?;

    let mut coded = vec![false; planes.len()];
    for job in &jobs {
        if let Some(c) = coded.get_mut(job.plane) {
            *c = true;
        }
    }

    let threads = threads.min(total / SAMPLES_PER_THREAD + 1);
    for_each(jobs.len(), threads, Scratch::default, |scratch, i| {
        if let Some(job) = jobs.get(i)
            && let Some(plane) = planes.get(job.plane)
        {
            scratch.run(job, plane);
        }
    });

    for_each(
        planes.len(),
        threads,
        || (),
        |(), i| {
            if coded.get(i) == Some(&true)
                && let (Some(source), Some(plane)) = (sources.get(i), planes.get(i))
            {
                let mut plane = plane.lock().unwrap_or_else(PoisonError::into_inner);
                let sizes: Vec<Rect> = source
                    .component
                    .resolutions
                    .iter()
                    .take(usize::from(source.component.coding.levels.saturating_sub(reduce)) + 1)
                    .map(|r| r.rect)
                    .collect();
                match &mut plane.samples {
                    Samples::Int(v) => inverse_2d(v, &sizes),
                    Samples::Long(v) => inverse_2d(v, &sizes),
                    Samples::Real(v) => inverse_2d(v, &sizes),
                }
            }
        },
    );

    Ok(planes
        .into_iter()
        .map(|p| p.into_inner().unwrap_or_else(PoisonError::into_inner))
        .collect())
}

/// List the code-blocks that hold data for resolutions up to `kept`, placed so that each sub-band
/// lies in the plane where the inverse transform of its level expects it: low-pass before high-pass
/// in both directions.
fn collect_jobs<'t, 'a>(
    source: &Source<'t, 'a>,
    plane: usize,
    kept: usize,
    stride: usize,
    jobs: &mut Vec<Job<'t, 'a>>,
) {
    let tc = source.component;
    let mut lower = Rect::default();
    for res in tc.resolutions.iter().take(kept + 1) {
        for (b, band) in res.bands.iter().enumerate() {
            let (high_x, high_y) = band.kind.high_pass();
            let x0 = if high_x { lower.width() } else { 0 };
            let y0 = if high_y { lower.height() } else { 0 };
            let (exponent, mantissa) = tc.quant.step(band.index, tc.coding.levels, band.nb);
            let planes = (i32::from(tc.quant.guard_bits) + exponent - 1).max(0) as u32;
            // Equation E-3, halved.
            let range = i32::from(source.bits) + band.kind.log2_gain();
            let half_step = (1.0 + f32::from(mantissa) / 2048.0) * 2f32.powi(range - exponent - 1);
            tc.for_each_block(res, b, |placed| {
                jobs.push(Job {
                    plane,
                    at: (y0 + placed.y) * stride + x0 + placed.x,
                    stride,
                    placed,
                    params: BlockParams {
                        kind: band.kind,
                        style: tc.coding.cblk_style,
                        planes,
                        roi_shift: u32::from(tc.roi_shift),
                    },
                    half_step,
                });
            });
        }
        lower = res.rect;
    }
}

/// Buffers of one worker thread.
#[derive(Default)]
struct Scratch {
    t1: Workspace,
    int: Vec<i32>,
    long: Vec<i64>,
    real: Vec<f32>,
}

impl Scratch {
    fn run(&mut self, job: &Job<'_, '_>, plane: &Mutex<Plane>) {
        fn copy<T: Sample>(from: &[T], width: usize, to: &mut [T], job: &Job<'_, '_>) {
            let rows = to.get_mut(job.at..).unwrap_or(&mut []);
            for (from, to) in from
                .chunks_exact(width.max(1))
                .zip(rows.chunks_mut(job.stride.max(1)))
            {
                if let Some(to) = to.get_mut(..from.len()) {
                    to.copy_from_slice(from);
                }
            }
        }

        let size = (job.placed.width, job.placed.height);
        let block = job.placed.block;
        let (params, half_step) = (job.params, job.half_step);
        // Decide on the type without holding the lock while decoding.
        let lock = || plane.lock().unwrap_or_else(PoisonError::into_inner);
        let kind = match lock().samples {
            Samples::Int(_) => SampleKind::Int,
            Samples::Long(_) => SampleKind::Long,
            Samples::Real(_) => SampleKind::Real,
        };
        match kind {
            SampleKind::Int => {
                self.t1
                    .decode(block, size, params, half_step, &mut self.int);
                if let Samples::Int(to) = &mut lock().samples {
                    copy(&self.int, size.0, to, job);
                }
            }
            SampleKind::Long => {
                self.t1
                    .decode(block, size, params, half_step, &mut self.long);
                if let Samples::Long(to) = &mut lock().samples {
                    copy(&self.long, size.0, to, job);
                }
            }
            SampleKind::Real => {
                self.t1
                    .decode(block, size, params, half_step, &mut self.real);
                if let Samples::Real(to) = &mut lock().samples {
                    copy(&self.real, size.0, to, job);
                }
            }
        }
    }
}

/// Undo the decomposition of a plane whose resolutions have the given `sizes`, smallest first.
fn inverse_2d<T: Sample>(plane: &mut [T], sizes: &[Rect]) {
    let Some(stride) = sizes.last().map(Rect::width).filter(|&w| w > 0) else {
        return;
    };
    for pair in sizes.windows(2) {
        if let [lower, full] = pair
            && !full.is_empty()
        {
            let columns = lower.width().min(full.width());
            horizontal(plane, stride, full, columns);
            let rows = lower.height().min(full.height());
            vertical(plane, stride, full, rows);
        }
    }
}

/// Synthesis of the rows of `area`, whose first `split` columns are low-pass.
fn horizontal<T: Sample>(plane: &mut [T], stride: usize, area: &Rect, split: usize) {
    let low_first = area.x0.is_multiple_of(2);
    let mut low = Vec::new();
    let mut high = Vec::new();
    for row in plane.chunks_mut(stride).take(area.height()) {
        let Some(row) = row.get_mut(..area.width()) else {
            break;
        };
        let (l, h) = row.split_at(split);
        load(&mut low, l.iter().map(|&v| [v]));
        load(&mut high, h.iter().map(|&v| [v]));
        inverse_1d(&mut low, &mut high, low_first);
        let (first, second) = in_order(&low, &high, low_first);
        let (pairs, rest) = row.as_chunks_mut();
        for ((to, &[a]), &[b]) in pairs.iter_mut().zip(first).zip(second) {
            *to = [a, b];
        }
        if let ([to], Some(&[last])) = (rest, first.last()) {
            *to = last;
        }
    }
}

/// Synthesis of the columns of `area`, whose first `split` rows are low-pass.
fn vertical<T: Sample>(plane: &mut [T], stride: usize, area: &Rect, split: usize) {
    let low_first = area.y0.is_multiple_of(2);
    let (width, height) = (area.width(), area.height());
    let mut low = Vec::new();
    let mut high = Vec::new();
    for x in (0..width).step_by(STRIP) {
        let end = (x + STRIP).min(width);
        let strip = |row: &[T]| {
            let mut lanes = [T::default(); STRIP];
            if let Some(from) = row.get(x..end) {
                for (lane, &v) in lanes.iter_mut().zip(from) {
                    *lane = v;
                }
            }
            lanes
        };
        load(&mut low, plane.chunks(stride).take(split).map(strip));
        let rows = plane.chunks(stride).take(height);
        load(&mut high, rows.skip(split).map(strip));
        inverse_1d(&mut low, &mut high, low_first);
        let (first, second) = in_order(&low, &high, low_first);
        for (y, row) in plane.chunks_mut(stride).take(height).enumerate() {
            let from = if y % 2 == 0 { first } else { second };
            if let (Some(to), Some(lanes)) = (row.get_mut(x..end), from.get(y / 2)) {
                for (to, &v) in to.iter_mut().zip(lanes) {
                    *to = v;
                }
            }
        }
    }
}

fn load<T>(to: &mut Vec<T>, from: impl Iterator<Item = T>) {
    to.clear();
    to.extend(from);
}

/// The two halves of a signal, the one that holds its first sample first.
fn in_order<'t, T>(low: &'t [T], high: &'t [T], low_first: bool) -> (&'t [T], &'t [T]) {
    if low_first { (low, high) } else { (high, low) }
}

/// One-dimensional synthesis (Annex F.3.6 to F.3.8) of `N` signals side by side, in place: `low`
/// and `high` become the samples at even and odd positions. `low_first` tells whether the signals
/// start at an even position.
fn inverse_1d<T: Sample, const N: usize>(low: &mut [[T; N]], high: &mut [[T; N]], low_first: bool) {
    if low.len() + high.len() == 1 {
        for lanes in high {
            *lanes = lanes.map(T::halve);
        }
        return;
    }
    if T::SCALES {
        for lanes in low.iter_mut() {
            *lanes = lanes.map(T::scale_low);
        }
        for lanes in high.iter_mut() {
            *lanes = lanes.map(T::scale_high);
        }
    }
    for step in 0..T::STEPS {
        if step % 2 == 0 {
            lift(step, low, high, low_first);
        } else {
            lift(step, high, low, !low_first);
        }
    }
}

/// One lifting step: update each sample of `target` from the samples of `other` on both sides,
/// with symmetric extension at the ends. `target_first` tells which of the two starts the signal.
#[inline(always)]
fn lift<T: Sample, const N: usize>(
    step: usize,
    target: &mut [[T; N]],
    other: &[[T; N]],
    target_first: bool,
) {
    let apply = |to: &mut [T; N], before: &[T; N], after: &[T; N]| {
        for ((to, &before), &after) in to.iter_mut().zip(before).zip(after) {
            *to = T::lift(step, *to, before, after);
        }
    };
    let (Some(first), Some(last)) = (other.first(), other.last()) else {
        return;
    };
    let (start, rest) = target.split_at_mut(usize::from(target_first).min(target.len()));
    if let Some(to) = start.first_mut() {
        apply(to, first, first);
    }
    let inner = rest.len().min(other.len() - 1);
    let (inner, tail) = rest.split_at_mut(inner);
    for ((to, before), after) in inner.iter_mut().zip(other).zip(&other[1..]) {
        apply(to, before, after);
    }
    if let Some(to) = tail.first_mut() {
        apply(to, last, last);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Analysis by the definition of Annex F.4.8, on a signal extended without optimisation.
    fn forward_53(x: &[i64], start: usize) -> (Vec<i64>, Vec<i64>) {
        let n = x.len() as i64;
        let at = |v: &[i64], i: i64| {
            let mut i = i;
            while i < 0 || i >= n {
                i = if i < 0 { -i } else { 2 * (n - 1) - i };
            }
            v[i as usize]
        };
        if n == 1 {
            return if start.is_multiple_of(2) {
                (x.to_vec(), vec![])
            } else {
                (vec![], vec![2 * x[0]])
            };
        }
        let mut y = x.to_vec();
        let odd = |i: i64| (i as usize + start) % 2 == 1;
        for i in (0..n).filter(|&i| odd(i)) {
            y[i as usize] = x[i as usize] - ((at(x, i - 1) + at(x, i + 1)) >> 1);
        }
        let high = y.clone();
        for i in (0..n).filter(|&i| !odd(i)) {
            y[i as usize] = x[i as usize] + ((at(&high, i - 1) + at(&high, i + 1) + 2) >> 2);
        }
        let (high, low): (Vec<i64>, Vec<i64>) = (0..n).partition(|&i| odd(i));
        let pick = |indices: Vec<i64>| indices.into_iter().map(|i| y[i as usize]).collect();
        (pick(low), pick(high))
    }

    #[test]
    fn reversible_synthesis_undoes_the_analysis() {
        let mut state = 0x1234_5678_9ABC_DEFFu64;
        for len in 1..40 {
            for start in 0..2 {
                let x: Vec<i64> = (0..len)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        (state % 65536) as i64 - 32768
                    })
                    .collect();
                let (low, high) = forward_53(&x, start);
                let mut low: Vec<[i32; 1]> = low.iter().map(|&v| [v as i32]).collect();
                let mut high: Vec<[i32; 1]> = high.iter().map(|&v| [v as i32]).collect();
                inverse_1d(&mut low, &mut high, start == 0);
                let (first, second) = in_order(&low, &high, start == 0);
                let mut out = vec![0; len];
                for (i, [v]) in first.iter().enumerate() {
                    out[2 * i] = i64::from(*v);
                }
                for (i, [v]) in second.iter().enumerate() {
                    out[2 * i + 1] = i64::from(*v);
                }
                assert_eq!(out, x, "length {len}, start {start}");
            }
        }
    }

    /// A constant signal has a constant low-pass band and an empty high-pass band.
    #[test]
    fn irreversible_synthesis_has_unit_dc_gain() {
        for len in 2..20usize {
            for low_first in [true, false] {
                let lows = if low_first { len.div_ceil(2) } else { len / 2 };
                let mut low = vec![[100.0f32]; lows];
                let mut high = vec![[0.0f32]; len - lows];
                inverse_1d(&mut low, &mut high, low_first);
                for [v] in low.iter().chain(&high) {
                    assert!((v - 100.0).abs() < 0.01, "length {len}: {v}");
                }
            }
        }
    }
}
