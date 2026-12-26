//! Sparse coverage masks.
//!
//! A [`Cov`] stores, for a contiguous range of pixel rows, a sorted list of
//! non-overlapping runs. A run is either *solid* (coverage exactly 1) or
//! carries one coverage value per pixel. Everything not covered by a run has
//! coverage 0. Fills, clips and soft masks all travel in this form, so the
//! cost of combining them is proportional to the length of their outlines
//! rather than to their area.

use crate::geom::IRect;

/// Marker stored in [`Run::a`] for a solid run.
pub const SOLID: u32 = u32::MAX;

/// Coverage below this is treated as empty, above `1 - EPS` as solid.
pub const EPS: f32 = 1.0 / 1024.0;

#[derive(Clone, Copy, Debug)]
pub struct Run {
    pub x0: i32,
    /// Exclusive end.
    pub x1: i32,
    /// [`SOLID`], or the offset of this run's values in [`Cov::aa`].
    pub a: u32,
}

/// The coverage of a run handed to a consumer.
#[derive(Clone, Copy)]
pub enum Span<'a> {
    Solid,
    Aa(&'a [f32]),
}

/// Inline capacities for small masks (covers 1-3 px rects and 1-2 px polygons with zero heap
/// allocations).
const INLINE_ROWS: usize = 6; // up to 5 pixel rows
const INLINE_RUNS: usize = 8;
const INLINE_AA: usize = 12;

const ZERO_RUN: Run = Run { x0: 0, x1: 0, a: 0 };

#[derive(Clone, Debug)]
enum Store {
    Inline {
        n_rows: u8,
        n_runs: u8,
        n_aa: u8,
        rows: [u8; INLINE_ROWS],
        runs: [Run; INLINE_RUNS],
        aa: [f32; INLINE_AA],
    },
    Heap {
        rows: Vec<u32>,
        runs: Vec<Run>,
        aa: Vec<f32>,
    },
}

impl Default for Store {
    #[inline]
    fn default() -> Store {
        Store::Inline {
            n_rows: 0,
            n_runs: 0,
            n_aa: 0,
            rows: [0; INLINE_ROWS],
            runs: [ZERO_RUN; INLINE_RUNS],
            aa: [0.0; INLINE_AA],
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Cov {
    /// First row.
    pub y0: i32,
    /// Horizontal extent of all runs (`x0 >= x1` when empty).
    pub x0: i32,
    pub x1: i32,
    store: Store,
}

/// A position inside a mask under construction.
#[inline]
fn push_solid_vecs(runs: &mut Vec<Run>, row_start: usize, bx0: &mut i32, bx1: &mut i32, x0: i32, x1: i32) {
    if runs.len() > row_start {
        let last = runs.last_mut().unwrap();
        if last.a == SOLID && last.x1 == x0 {
            last.x1 = x1;
            *bx1 = (*bx1).max(x1);
            return;
        }
    }
    runs.push(Run { x0, x1, a: SOLID });
    *bx0 = (*bx0).min(x0);
    *bx1 = (*bx1).max(x1);
}

#[inline]
fn push_partial_vecs(runs: &mut Vec<Run>, row_start: usize, bx0: &mut i32, bx1: &mut i32, x0: i32, x1: i32, start: usize) {
    *bx1 = (*bx1).max(x1);
    if runs.len() > row_start {
        let last = runs.last_mut().unwrap();
        if last.a != SOLID && last.x1 == x0 {
            last.x1 = x1;
            return;
        }
    }
    runs.push(Run { x0, x1, a: start as u32 });
    *bx0 = (*bx0).min(x0);
}

/// Makes runs of the values from `start` on, the first for pixel `x0`, dropping the ones that are
/// empty or solid.
fn classify_vecs(runs: &mut Vec<Run>, aa: &mut Vec<f32>, row_start: usize, bx0: &mut i32, bx1: &mut i32, x0: i32, start: usize) {
    let mut keep = start;
    for i in start..aa.len() {
        let (x, v) = (x0 + (i - start) as i32, aa[i]);
        if v >= 1.0 - EPS {
            push_solid_vecs(runs, row_start, bx0, bx1, x, x + 1);
        } else if v > EPS {
            aa[keep] = v;
            push_partial_vecs(runs, row_start, bx0, bx1, x, x + 1, keep);
            keep += 1;
        }
    }
    aa.truncate(keep);
}

/// A sum of changes of coverage that is this near a whole number is that number.
const NEAR: f64 = 1e-9;

/// Calls `f` with every stretch `a..b` of set bits, and clears them.
#[inline]
fn stretches(bits: &mut [u64], mut f: impl FnMut(usize, usize)) {
    // Where a stretch that reaches the end of the word before began.
    let mut open: Option<usize> = None;
    for (i, word) in bits.iter_mut().enumerate() {
        let mut w = std::mem::take(word);
        let base = i * 64;
        if let Some(a) = open {
            if w == !0 {
                continue;
            }
            let ones = w.trailing_ones();
            f(a, base + ones as usize);
            open = None;
            w &= !0u64 << ones;
        }
        while w != 0 {
            let a = w.trailing_zeros();
            let len = (w >> a).trailing_ones();
            if a + len == 64 {
                open = Some(base + a as usize);
                break;
            }
            f(base + a as usize, base + (a + len) as usize);
            w &= !(((1u64 << len) - 1) << a);
        }
    }
    if let Some(a) = open {
        f(a, bits.len() * 64);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Mark {
    runs: usize,
    aa: usize,
    x0: i32,
    x1: i32,
}

impl Cov {
    #[inline]
    pub fn new(y0: i32) -> Cov {
        Cov {
            y0,
            x0: i32::MAX,
            x1: i32::MIN,
            store: Store::Inline {
                n_rows: 1,
                n_runs: 0,
                n_aa: 0,
                rows: [0; INLINE_ROWS],
                runs: [ZERO_RUN; INLINE_RUNS],
                aa: [0.0; INLINE_AA],
            },
        }
    }

    /// An empty mask with room for `rows` rows.
    #[inline]
    pub(crate) fn with_capacity(y0: i32, rows: usize, runs: usize, aa: usize) -> Cov {
        if rows < INLINE_ROWS && runs <= INLINE_RUNS && aa <= INLINE_AA {
            return Cov::new(y0);
        }
        let mut rv = Vec::with_capacity(rows + 1);
        rv.push(0);
        Cov {
            y0,
            x0: i32::MAX,
            x1: i32::MIN,
            store: Store::Heap { rows: rv, runs: Vec::with_capacity(runs), aa: Vec::with_capacity(aa) },
        }
    }

    /// Empties the mask, keeping its memory.
    #[inline]
    pub fn restart(&mut self, y0: i32) {
        self.y0 = y0;
        self.x0 = i32::MAX;
        self.x1 = i32::MIN;
        match &mut self.store {
            Store::Inline { n_rows, n_runs, n_aa, rows, .. } => {
                *n_rows = 1;
                *n_runs = 0;
                *n_aa = 0;
                rows[0] = 0;
            }
            Store::Heap { rows, runs, aa } => {
                rows.clear();
                rows.push(0);
                runs.clear();
                aa.clear();
            }
        }
    }

    /// Moves inline storage to the heap with room for at least the requested extra items.
    #[cold]
    #[inline(never)]
    fn spill(&mut self, extra_rows: usize, extra_runs: usize, extra_aa: usize) {
        if let Store::Inline { n_rows, n_runs, n_aa, rows, runs, aa } = &self.store {
            let (nr, nu, na) = (*n_rows as usize, *n_runs as usize, *n_aa as usize);
            let mut rv = Vec::with_capacity((nr + extra_rows).max(16));
            rv.extend(rows[..nr].iter().map(|&v| v as u32));
            let mut uv = Vec::with_capacity((nu + extra_runs).max(16));
            uv.extend_from_slice(&runs[..nu]);
            let mut av = Vec::with_capacity((na + extra_aa).max(24));
            av.extend_from_slice(&aa[..na]);
            self.store = Store::Heap { rows: rv, runs: uv, aa: av };
        }
    }

    /// A solid rectangle.
    pub fn rect(r: IRect) -> Cov {
        let h = r.height() as usize;
        let mut c = Cov::with_capacity(r.y0, h, if r.x1 > r.x0 { h } else { 0 }, 0);
        if r.x1 > r.x0 {
            for _ in r.y0..r.y1 {
                c.push_solid(r.x0, r.x1);
                c.end_row();
            }
        }
        c
    }

    #[inline]
    pub fn height(&self) -> i32 {
        match &self.store {
            Store::Inline { n_rows, .. } => *n_rows as i32 - 1,
            Store::Heap { rows, .. } => rows.len() as i32 - 1,
        }
    }

    #[inline]
    pub fn y1(&self) -> i32 {
        self.y0 + self.height()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        match &self.store {
            Store::Inline { n_runs, .. } => *n_runs == 0,
            Store::Heap { runs, .. } => runs.is_empty(),
        }
    }

    pub fn bounds(&self) -> IRect {
        if self.is_empty() {
            return IRect { x0: 0, y0: 0, x1: 0, y1: 0 };
        }
        IRect { x0: self.x0, y0: self.y0, x1: self.x1, y1: self.y1() }
    }

    /// Bytes held.
    pub fn bytes(&self) -> usize {
        match &self.store {
            Store::Inline { n_rows, n_runs, n_aa, .. } => {
                *n_rows as usize * 4 + *n_runs as usize * std::mem::size_of::<Run>() + *n_aa as usize * 4
            }
            Store::Heap { rows, runs, aa } => {
                rows.len() * 4 + runs.len() * std::mem::size_of::<Run>() + aa.len() * 4
            }
        }
    }

    #[inline]
    pub fn run_count(&self) -> usize {
        match &self.store {
            Store::Inline { n_runs, .. } => *n_runs as usize,
            Store::Heap { runs, .. } => runs.len(),
        }
    }

    #[inline]
    fn aa_slice(&self) -> &[f32] {
        match &self.store {
            Store::Inline { n_aa, aa, .. } => &aa[..*n_aa as usize],
            Store::Heap { aa, .. } => aa,
        }
    }

    #[inline]
    fn runs_slice(&self) -> &[Run] {
        match &self.store {
            Store::Inline { n_runs, runs, .. } => &runs[..*n_runs as usize],
            Store::Heap { runs, .. } => runs,
        }
    }

    /// Runs of row `y` (empty when out of range).
    #[inline]
    pub fn row(&self, y: i32) -> &[Run] {
        let i = y.wrapping_sub(self.y0);
        match &self.store {
            Store::Inline { n_rows, rows, runs, .. } => {
                if i < 0 || i + 1 >= *n_rows as i32 {
                    return &[];
                }
                let i = i as usize;
                &runs[rows[i] as usize..rows[i + 1] as usize]
            }
            Store::Heap { rows, runs, .. } => {
                if i < 0 || i + 1 >= rows.len() as i32 {
                    return &[];
                }
                let i = i as usize;
                &runs[rows[i] as usize..rows[i + 1] as usize]
            }
        }
    }

    #[inline]
    pub fn span(&self, r: &Run) -> Span<'_> {
        if r.a == SOLID {
            Span::Solid
        } else {
            let aa = self.aa_slice();
            Span::Aa(&aa[r.a as usize..r.a as usize + (r.x1 - r.x0) as usize])
        }
    }

    /// True when no pixel is covered in part.
    #[inline]
    pub fn is_solid(&self) -> bool {
        self.aa_slice().is_empty()
    }

    /// True when the mask is exactly one solid rectangle.
    pub fn as_rect(&self) -> Option<IRect> {
        if self.is_empty() || !self.aa_slice().is_empty() {
            return None;
        }
        let h = self.height() as usize;
        let runs = self.runs_slice();
        if runs.len() != h {
            return None;
        }
        let (x0, x1) = (runs[0].x0, runs[0].x1);
        match &self.store {
            Store::Inline { rows, .. } => {
                for i in 0..h {
                    if rows[i + 1] - rows[i] != 1 {
                        return None;
                    }
                    let r = &runs[i];
                    if r.x0 != x0 || r.x1 != x1 {
                        return None;
                    }
                }
            }
            Store::Heap { rows, .. } => {
                for i in 0..h {
                    if rows[i + 1] - rows[i] != 1 {
                        return None;
                    }
                    let r = &runs[i];
                    if r.x0 != x0 || r.x1 != x1 {
                        return None;
                    }
                }
            }
        }
        Some(IRect { x0, y0: self.y0, x1, y1: self.y1() })
    }

    // ----------------------------------------------------------- building

    /// Appends a solid run to the row being built. Runs must arrive in
    /// increasing x order.
    #[inline]
    pub fn push_solid(&mut self, x0: i32, x1: i32) {
        if x1 <= x0 {
            return;
        }
        if let Store::Heap { rows, runs, .. } = &mut self.store {
            let row_start = *rows.last().unwrap() as usize;
            push_solid_vecs(runs, row_start, &mut self.x0, &mut self.x1, x0, x1);
            return;
        }
        self.push_solid_inline(x0, x1);
    }

    #[inline]
    fn push_solid_inline(&mut self, x0: i32, x1: i32) {
        if let Store::Inline { n_rows, n_runs, rows, runs, .. } = &mut self.store {
            let row_start = rows[*n_rows as usize - 1] as usize;
            let nr = *n_runs as usize;
            if nr > row_start {
                let last = &mut runs[nr - 1];
                if last.a == SOLID && last.x1 == x0 {
                    last.x1 = x1;
                    self.x1 = self.x1.max(x1);
                    return;
                }
            }
            if nr < INLINE_RUNS {
                runs[nr] = Run { x0, x1, a: SOLID };
                *n_runs = (nr + 1) as u8;
                self.x0 = self.x0.min(x0);
                self.x1 = self.x1.max(x1);
                return;
            }
            self.spill(0, 1, 0);
        }
        let Store::Heap { rows, runs, .. } = &mut self.store else { unreachable!() };
        let row_start = *rows.last().unwrap() as usize;
        push_solid_vecs(runs, row_start, &mut self.x0, &mut self.x1, x0, x1);
    }

    /// Appends one pixel of partial coverage.
    #[inline]
    pub fn push_px(&mut self, x: i32, v: f32) {
        if let Store::Inline { n_rows, n_runs, n_aa, rows, runs, aa } = &mut self.store {
            let row_start = rows[*n_rows as usize - 1] as usize;
            let nr = *n_runs as usize;
            let na = *n_aa as usize;
            if nr > row_start {
                let last = &mut runs[nr - 1];
                if last.a != SOLID && last.x1 == x {
                    if na < INLINE_AA {
                        last.x1 = x + 1;
                        aa[na] = v;
                        *n_aa = (na + 1) as u8;
                        self.x1 = self.x1.max(x + 1);
                        return;
                    }
                    self.spill(0, 0, 1);
                    return self.push_px_heap(x, v);
                }
            }
            if nr < INLINE_RUNS && na < INLINE_AA {
                runs[nr] = Run { x0: x, x1: x + 1, a: na as u32 };
                *n_runs = (nr + 1) as u8;
                aa[na] = v;
                *n_aa = (na + 1) as u8;
                self.x0 = self.x0.min(x);
                self.x1 = self.x1.max(x + 1);
                return;
            }
            self.spill(0, 1, 1);
        }
        self.push_px_heap(x, v);
    }

    #[inline]
    fn push_px_heap(&mut self, x: i32, v: f32) {
        let Store::Heap { rows, runs, aa } = &mut self.store else { unreachable!() };
        let row_start = *rows.last().unwrap() as usize;
        if runs.len() > row_start {
            let last = runs.last_mut().unwrap();
            if last.a != SOLID && last.x1 == x {
                last.x1 = x + 1;
                aa.push(v);
                self.x1 = self.x1.max(x + 1);
                return;
            }
        }
        runs.push(Run { x0: x, x1: x + 1, a: aa.len() as u32 });
        aa.push(v);
        self.x0 = self.x0.min(x);
        self.x1 = self.x1.max(x + 1);
    }

    /// Appends a pixel classifying its value as empty, partial or solid.
    #[inline]
    pub fn push_value(&mut self, x: i32, v: f32) {
        if v >= 1.0 - EPS {
            self.push_solid(x, x + 1);
        } else if v > EPS {
            self.push_px(x, v);
        }
    }

    /// Appends a run of constant coverage `v`.
    #[inline]
    pub fn push_const(&mut self, x0: i32, x1: i32, v: f32) {
        if x1 <= x0 || v <= EPS {
            return;
        }
        if v >= 1.0 - EPS {
            self.push_solid(x0, x1);
        } else {
            self.push_const_aa(x0, x1, v);
        }
    }

    #[inline]
    fn push_const_aa(&mut self, x0: i32, x1: i32, v: f32) {
        let n = (x1 - x0) as usize;
        if let Store::Inline { n_rows, n_runs, n_aa, rows, runs, aa } = &mut self.store {
            let row_start = rows[*n_rows as usize - 1] as usize;
            let nr = *n_runs as usize;
            let na = *n_aa as usize;
            if na + n <= INLINE_AA {
                if nr > row_start {
                    let last = &mut runs[nr - 1];
                    if last.a != SOLID && last.x1 == x0 {
                        last.x1 = x1;
                        aa[na..na + n].fill(v);
                        *n_aa = (na + n) as u8;
                        self.x1 = self.x1.max(x1);
                        return;
                    }
                }
                if nr < INLINE_RUNS {
                    runs[nr] = Run { x0, x1, a: na as u32 };
                    *n_runs = (nr + 1) as u8;
                    aa[na..na + n].fill(v);
                    *n_aa = (na + n) as u8;
                    self.x0 = self.x0.min(x0);
                    self.x1 = self.x1.max(x1);
                    return;
                }
            }
            self.spill(0, 1, n);
        }
        self.push_px_heap(x0, v);
        let Store::Heap { runs, aa, .. } = &mut self.store else { unreachable!() };
        aa.resize(aa.len() + n - 1, v);
        if let Some(last) = runs.last_mut() {
            last.x1 = x1;
        }
        self.x1 = self.x1.max(x1);
    }

    /// Appends per-pixel values, classifying each.
    pub fn push_values(&mut self, x0: i32, vals: &[f32]) {
        for (i, &v) in vals.iter().enumerate() {
            self.push_value(x0 + i as i32, v);
        }
    }

    /// Appends pixels from `x0` on whose coverage is the running sum of `deltas`, starting at `c`,
    /// and clears `deltas`. Returns the sum at the end.
    #[inline]
    pub(crate) fn push_deltas(&mut self, x0: i32, deltas: &mut [f64], mut c: f64) -> f64 {
        if deltas.is_empty() {
            return c;
        }
        if let [d] = deltas {
            c += std::mem::take(d);
            self.push_value(x0, c.clamp(0.0, 1.0) as f32);
            return c;
        }
        let Store::Heap { aa, .. } = &mut self.store else {
            return self.push_deltas_inline(x0, deltas, c);
        };
        let start = aa.len();
        let (mut lo, mut hi) = (1.0f32, 0.0f32);
        aa.extend(deltas.iter_mut().map(|d| {
            c += std::mem::take(d);
            let v = c.clamp(0.0, 1.0) as f32;
            lo = if v < lo { v } else { lo };
            hi = if v > hi { v } else { hi };
            v
        }));
        let end = aa.len();
        if lo > EPS && hi < 1.0 - EPS {
            let x1 = x0 + (end - start) as i32;
            self.push_partial_heap(x0, x1, start);
        } else {
            self.classify_heap(x0, start);
        }
        c
    }

    #[cold]
    fn push_deltas_inline(&mut self, x0: i32, deltas: &mut [f64], mut c: f64) -> f64 {
        for (i, d) in deltas.iter_mut().enumerate() {
            c += std::mem::take(d);
            self.push_value(x0 + i as i32, c.clamp(0.0, 1.0) as f32);
        }
        c
    }

    /// Makes the last `x1 - x0` values, from `start` on, a run of partial coverage (Heap only).
    #[inline]
    fn push_partial_heap(&mut self, x0: i32, x1: i32, start: usize) {
        let Store::Heap { rows, runs, .. } = &mut self.store else { unreachable!() };
        let row_start = *rows.last().unwrap() as usize;
        push_partial_vecs(runs, row_start, &mut self.x0, &mut self.x1, x0, x1, start);
    }

    /// Makes runs of the values from `start` on, dropping the ones that are empty or solid (Heap only).
    fn classify_heap(&mut self, x0: i32, start: usize) {
        let Store::Heap { rows, runs, aa } = &mut self.store else { unreachable!() };
        let row_start = *rows.last().unwrap() as usize;
        classify_vecs(runs, aa, row_start, &mut self.x0, &mut self.x1, x0, start);
    }

    /// Appends a row, which is not ended, from what every pixel has more than the one before it:
    /// `acc[i]` for pixel `x0 + i`. It is zero unless `marks` has the bit of the cell set, or of
    /// the cell before it. Pixels from `w` on are left out. Both are cleared.
    pub(crate) fn push_marked(&mut self, x0: i32, w: usize, acc: &mut [f64], marks: &mut [u64]) {
        if matches!(self.store, Store::Inline { .. }) {
            self.spill(0, 16, 24);
        }
        let Store::Heap { rows, runs, aa } = &mut self.store else { unreachable!() };
        let row_start = *rows.last().unwrap() as usize;
        let (mut bx0, mut bx1) = (self.x0, self.x1);
        // Pixels before `x` are done, and `c` is the coverage there.
        let (mut x, mut c) = (0usize, 0.0f64);
        // Where no edge passes, the coverage is what the edges to the left leave: a whole number
        // but for rounding, which is not let travel along the row.
        let even = |runs: &mut Vec<Run>, aa: &mut Vec<f32>, bx0: &mut i32, bx1: &mut i32, c: &mut f64, from: usize, to: usize| {
            let whole = (*c + 0.5) as i64 as f64;
            if (*c - whole).abs() < NEAR {
                *c = whole;
            }
            if to <= from {
                return;
            }
            let v = c.clamp(0.0, 1.0) as f32;
            if v >= 1.0 - EPS {
                push_solid_vecs(runs, row_start, bx0, bx1, x0 + from as i32, x0 + to as i32);
            } else if v > EPS {
                let start = aa.len();
                aa.resize(start + (to - from), v);
                push_partial_vecs(runs, row_start, bx0, bx1, x0 + from as i32, x0 + to as i32, start);
            }
        };
        stretches(marks, |a, b| {
            even(runs, aa, &mut bx0, &mut bx1, &mut c, x, a.min(w));
            let e = b.min(w);
            if a < e {
                let start = aa.len();
                let (mut lo, mut hi) = (1.0f32, 0.0f32);
                aa.extend(acc[a..e].iter_mut().map(|d| {
                    c += std::mem::take(d);
                    let v = c.clamp(0.0, 1.0) as f32;
                    lo = if v < lo { v } else { lo };
                    hi = if v > hi { v } else { hi };
                    v
                }));
                if lo > EPS && hi < 1.0 - EPS {
                    push_partial_vecs(runs, row_start, &mut bx0, &mut bx1, x0 + a as i32, x0 + e as i32, start);
                } else {
                    classify_vecs(runs, aa, row_start, &mut bx0, &mut bx1, x0 + a as i32, start);
                }
            }
            // What lies beyond the right side, and what the last edge leaves for the pixel after it.
            let end = (b + 1).min(acc.len());
            for d in &mut acc[e.max(a).min(end)..end] {
                c += std::mem::take(d);
            }
            x = b;
        });
        even(runs, aa, &mut bx0, &mut bx1, &mut c, x, w);
        (self.x0, self.x1) = (bx0, bx1);
    }

    /// Where the row being built starts, for [`Cov::rewind`].
    #[inline]
    pub(crate) fn mark(&self) -> Mark {
        match &self.store {
            Store::Inline { n_runs, n_aa, .. } => Mark { runs: *n_runs as usize, aa: *n_aa as usize, x0: self.x0, x1: self.x1 },
            Store::Heap { runs, aa, .. } => Mark { runs: runs.len(), aa: aa.len(), x0: self.x0, x1: self.x1 },
        }
    }

    /// Drops what the row being built has received since `m`.
    pub(crate) fn rewind(&mut self, m: Mark) {
        match &mut self.store {
            Store::Inline { n_runs, n_aa, .. } => {
                *n_runs = m.runs as u8;
                *n_aa = m.aa as u8;
            }
            Store::Heap { runs, aa, .. } => {
                runs.truncate(m.runs);
                aa.truncate(m.aa);
            }
        }
        (self.x0, self.x1) = (m.x0, m.x1);
    }

    /// Repeats the last finished row `n` times.
    pub(crate) fn repeat_row(&mut self, n: i32) {
        if n <= 0 {
            return;
        }
        let nu = n as usize;
        if let Store::Inline { n_rows, n_runs, rows, runs, .. } = &mut self.store {
            let k = *n_rows as usize;
            if k < 2 {
                return;
            }
            let (a, b) = (rows[k - 2] as usize, rows[k - 1] as usize);
            let span = b - a;
            if k + nu <= INLINE_ROWS && (*n_runs as usize) + nu * span <= INLINE_RUNS {
                let mut nr = *n_runs as usize;
                let mut kr = k;
                for _ in 0..nu {
                    runs.copy_within(a..b, nr);
                    nr += span;
                    rows[kr] = nr as u8;
                    kr += 1;
                }
                *n_runs = nr as u8;
                *n_rows = kr as u8;
                return;
            }
            self.spill(nu, nu * span, 0);
        }
        let Store::Heap { rows, runs, .. } = &mut self.store else { unreachable!() };
        let k = rows.len();
        if k < 2 {
            return;
        }
        let (a, b) = (rows[k - 2] as usize, rows[k - 1] as usize);
        runs.reserve(nu * (b - a));
        rows.reserve(nu);
        for _ in 0..nu {
            // The copies share the values of the original.
            runs.extend_from_within(a..b);
            rows.push(runs.len() as u32);
        }
    }

    #[inline]
    pub fn end_row(&mut self) {
        if let Store::Heap { rows, runs, .. } = &mut self.store {
            rows.push(runs.len() as u32);
            return;
        }
        self.end_row_inline();
    }

    #[inline]
    fn end_row_inline(&mut self) {
        if let Store::Inline { n_rows, n_runs, rows, .. } = &mut self.store {
            let k = *n_rows as usize;
            if k < INLINE_ROWS {
                rows[k] = *n_runs;
                *n_rows = (k + 1) as u8;
                return;
            }
            self.spill(1, 0, 0);
        }
        let Store::Heap { rows, runs, .. } = &mut self.store else { unreachable!() };
        rows.push(runs.len() as u32);
    }

    /// Adds `n` empty rows.
    pub fn skip_rows(&mut self, n: i32) {
        if n <= 0 {
            return;
        }
        let nu = n as usize;
        if let Store::Inline { n_rows, n_runs, rows, .. } = &mut self.store {
            let k = *n_rows as usize;
            if k + nu <= INLINE_ROWS {
                let v = *n_runs;
                rows[k..k + nu].fill(v);
                *n_rows = (k + nu) as u8;
                return;
            }
            self.spill(nu, 0, 0);
        }
        let Store::Heap { rows, runs, .. } = &mut self.store else { unreachable!() };
        let v = runs.len() as u32;
        rows.resize(rows.len() + nu, v);
    }

    /// Appends the rows of `o`, which must start where this mask ends.
    pub fn append(&mut self, o: &Cov) {
        debug_assert_eq!(o.y0, self.y1());
        let o_h = o.height().max(0) as usize;
        if o_h == 0 {
            return;
        }
        let o_runs = o.runs_slice();
        let o_aa = o.aa_slice();
        if let Store::Inline { n_rows, n_runs, n_aa, .. } = &self.store {
            if (*n_rows as usize) + o_h > INLINE_ROWS
                || (*n_runs as usize) + o_runs.len() > INLINE_RUNS
                || (*n_aa as usize) + o_aa.len() > INLINE_AA
            {
                self.spill(o_h, o_runs.len(), o_aa.len());
            }
        }
        match &mut self.store {
            Store::Inline { n_rows, n_runs, n_aa, rows, runs, aa } => {
                let r0 = *n_runs;
                let a0 = *n_aa as u32;
                let mut kr = *n_rows as usize;
                match &o.store {
                    Store::Inline { n_rows: onr, rows: orows, .. } => {
                        for &r in &orows[1..*onr as usize] {
                            rows[kr] = r + r0;
                            kr += 1;
                        }
                    }
                    Store::Heap { rows: orows, .. } => {
                        for &r in &orows[1..] {
                            rows[kr] = r as u8 + r0;
                            kr += 1;
                        }
                    }
                }
                *n_rows = kr as u8;
                let mut nr = *n_runs as usize;
                for r in o_runs {
                    runs[nr] = Run { x0: r.x0, x1: r.x1, a: if r.a == SOLID { SOLID } else { r.a + a0 } };
                    nr += 1;
                }
                *n_runs = nr as u8;
                let na = *n_aa as usize;
                aa[na..na + o_aa.len()].copy_from_slice(o_aa);
                *n_aa = (na + o_aa.len()) as u8;
            }
            Store::Heap { rows, runs, aa } => {
                let (r0, a0) = (runs.len() as u32, aa.len() as u32);
                match &o.store {
                    Store::Inline { n_rows: onr, rows: orows, .. } => {
                        rows.extend(orows[1..*onr as usize].iter().map(|&r| r as u32 + r0));
                    }
                    Store::Heap { rows: orows, .. } => {
                        rows.extend(orows[1..].iter().map(|&r| r + r0));
                    }
                }
                runs.extend(o_runs.iter().map(|r| Run { x0: r.x0, x1: r.x1, a: if r.a == SOLID { SOLID } else { r.a + a0 } }));
                aa.extend_from_slice(o_aa);
            }
        }
        self.x0 = self.x0.min(o.x0);
        self.x1 = self.x1.max(o.x1);
    }

    /// Drops empty rows at both ends.
    #[inline]
    pub fn trim(&mut self) {
        match &mut self.store {
            Store::Inline { n_rows, n_runs, rows, .. } => {
                let end = *n_runs;
                let mut nr = *n_rows as usize;
                while nr > 1 && rows[nr - 2] == end {
                    nr -= 1;
                }
                let mut lead = 0usize;
                while lead < nr && rows[lead] == 0 {
                    lead += 1;
                }
                if lead > 1 {
                    let k = (lead - 1).min(nr - 1);
                    rows.copy_within(k..nr, 0);
                    nr -= k;
                    self.y0 += k as i32;
                }
                *n_rows = nr as u8;
            }
            Store::Heap { rows, runs, .. } => {
                let end = runs.len() as u32;
                while rows.len() > 1 && rows[rows.len() - 2] == end {
                    rows.pop();
                }
                let lead = rows.iter().take_while(|&&r| r == 0).count();
                if lead > 1 {
                    let k = (lead - 1).min(rows.len() - 1);
                    rows.drain(0..k);
                    self.y0 += k as i32;
                }
            }
        }
    }

    // ------------------------------------------------------- combination

    /// Calls `f(x0, x1, span)` for the product of rows `ra` of `a` and `rb`
    /// of `b`. `tmp` is scratch space for products of two partial runs.
    #[inline]
    pub fn intersect_row(
        a: &Cov,
        ra: &[Run],
        b: &Cov,
        rb: &[Run],
        tmp: &mut Vec<f32>,
        f: &mut dyn FnMut(i32, i32, Span<'_>),
    ) {
        let aa_a = a.aa_slice();
        let aa_b = b.aa_slice();
        let (mut i, mut j) = (0, 0);
        while i < ra.len() && j < rb.len() {
            let (p, q) = (&ra[i], &rb[j]);
            let x0 = p.x0.max(q.x0);
            let x1 = p.x1.min(q.x1);
            if x0 < x1 {
                let n = (x1 - x0) as usize;
                match (p.a == SOLID, q.a == SOLID) {
                    (true, true) => f(x0, x1, Span::Solid),
                    (true, false) => {
                        let o = q.a as usize + (x0 - q.x0) as usize;
                        f(x0, x1, Span::Aa(&aa_b[o..o + n]));
                    }
                    (false, true) => {
                        let o = p.a as usize + (x0 - p.x0) as usize;
                        f(x0, x1, Span::Aa(&aa_a[o..o + n]));
                    }
                    (false, false) => {
                        let oa = p.a as usize + (x0 - p.x0) as usize;
                        let ob = q.a as usize + (x0 - q.x0) as usize;
                        tmp.clear();
                        tmp.extend(aa_a[oa..oa + n].iter().zip(&aa_b[ob..ob + n]).map(|(u, v)| u * v));
                        f(x0, x1, Span::Aa(tmp));
                    }
                }
            }
            if p.x1 <= q.x1 {
                i += 1;
            }
            if q.x1 <= p.x1 {
                j += 1;
            }
        }
    }

    /// The pixel-wise product of two masks.
    pub fn intersect(a: &Cov, b: &Cov) -> Cov {
        let y0 = a.y0.max(b.y0);
        let y1 = a.y1().min(b.y1());
        let mut out = Cov::new(y0);
        let mut tmp = Vec::new();
        for y in y0..y1 {
            let (ra, rb) = (a.row(y), b.row(y));
            if !ra.is_empty() && !rb.is_empty() {
                let o = &mut out;
                Cov::intersect_row(a, ra, b, rb, &mut tmp, &mut |x0, x1, s| match s {
                    Span::Solid => o.push_solid(x0, x1),
                    Span::Aa(v) => o.push_values(x0, v),
                });
            }
            out.end_row();
        }
        out.trim();
        out
    }

    /// [`Cov::intersect`] with every product kept as it is, however small: what painting `a`
    /// through `b` row by row lays, to the last bit.
    pub fn intersect_exact(a: &Cov, b: &Cov) -> Cov {
        let y0 = a.y0.max(b.y0);
        let y1 = a.y1().min(b.y1());
        let mut out = Cov::new(y0);
        let mut tmp = Vec::new();
        for y in y0..y1 {
            let (ra, rb) = (a.row(y), b.row(y));
            if !ra.is_empty() && !rb.is_empty() {
                let o = &mut out;
                Cov::intersect_row(a, ra, b, rb, &mut tmp, &mut |x0, x1, s| match s {
                    Span::Solid => o.push_solid(x0, x1),
                    Span::Aa(v) => v.iter().enumerate().for_each(|(i, &v)| o.push_px(x0 + i as i32, v)),
                });
            }
            out.end_row();
        }
        out.trim();
        out
    }

    /// The product of two masks over rows `y0..y1` alone, with every row kept, empty or not: what
    /// is made so of one stretch of rows after another goes together with [`Cov::append`].
    pub fn intersect_rows(a: &Cov, b: &Cov, y0: i32, y1: i32) -> Cov {
        let mut out = Cov::new(y0);
        let mut tmp = Vec::new();
        for y in y0..y1 {
            let (ra, rb) = (a.row(y), b.row(y));
            if !ra.is_empty() && !rb.is_empty() {
                let o = &mut out;
                Cov::intersect_row(a, ra, b, rb, &mut tmp, &mut |x0, x1, s| match s {
                    Span::Solid => o.push_solid(x0, x1),
                    Span::Aa(v) => o.push_values(x0, v),
                });
            }
            out.end_row();
        }
        out
    }

    /// What is to be painted of `a` for `b`, laid over it afterwards with strength `k`, to hide it
    /// as far as `b` reaches and no further: `a·(1 − b)/(1 − k·b)` pixel by pixel. Rows `y0..y1`
    /// alone, every row kept.
    pub fn under_rows(a: &Cov, b: &Cov, k: f32, y0: i32, y1: i32) -> Cov {
        let mut out = Cov::new(y0);
        let mut tmp: Vec<f32> = Vec::new();
        let (aa_a, aa_b) = (a.aa_slice(), b.aa_slice());
        for y in y0..y1 {
            let (ra, rb) = (a.row(y), b.row(y));
            let mut j = 0;
            for p in ra {
                let keep = |out: &mut Cov, x0: i32, x1: i32| {
                    if x0 >= x1 {
                    } else if p.a == SOLID {
                        out.push_solid(x0, x1);
                    } else {
                        let o = p.a as usize + (x0 - p.x0) as usize;
                        out.push_values(x0, &aa_a[o..o + (x1 - x0) as usize]);
                    }
                };
                while j < rb.len() && rb[j].x1 <= p.x0 {
                    j += 1;
                }
                let (mut x, mut i) = (p.x0, j);
                while x < p.x1 {
                    let Some(q) = rb.get(i).filter(|q| q.x0 < p.x1) else {
                        keep(&mut out, x, p.x1);
                        break;
                    };
                    let (x0, x1) = (q.x0.max(x), q.x1.min(p.x1));
                    keep(&mut out, x, x0);
                    // Under a solid run nothing is left.
                    if q.a != SOLID {
                        let n = (x1 - x0) as usize;
                        let ob = q.a as usize + (x0 - q.x0) as usize;
                        let over = &aa_b[ob..ob + n];
                        tmp.clear();
                        if p.a == SOLID {
                            tmp.extend(over.iter().map(|&v| (1.0 - v) / (1.0 - k * v).max(EPS)));
                        } else {
                            let oa = p.a as usize + (x0 - p.x0) as usize;
                            tmp.extend(aa_a[oa..oa + n].iter().zip(over).map(|(&u, &v)| u * (1.0 - v) / (1.0 - k * v).max(EPS)));
                        }
                        out.push_values(x0, &tmp);
                    }
                    x = x1;
                    i += 1;
                }
            }
            out.end_row();
        }
        out
    }

    /// Restricts the mask to a rectangle.
    pub fn clip_rect(&self, r: IRect) -> Cov {
        if let Some(own) = self.as_rect() {
            return Cov::rect(own.intersect(&r));
        }
        Cov::intersect(self, &Cov::rect(r))
    }

    /// Calls `f(y, x0, x1, span)` for every run.
    pub fn for_each(&self, f: &mut dyn FnMut(i32, i32, i32, Span<'_>)) {
        for i in 0..self.height().max(0) as usize {
            let y = self.y0 + i as i32;
            for r in self.row(y) {
                f(y, r.x0, r.x1, self.span(r));
            }
        }
    }

    /// Coverage of one pixel (slow; for tests and probes).
    pub fn at(&self, x: i32, y: i32) -> f32 {
        for r in self.row(y) {
            if x >= r.x0 && x < r.x1 {
                return match self.span(r) {
                    Span::Solid => 1.0,
                    Span::Aa(v) => v[(x - r.x0) as usize],
                };
            }
        }
        0.0
    }

    /// Sum of all coverage values (the covered area in pixels).
    pub fn area(&self) -> f64 {
        let mut s = 0.0f64;
        for r in self.runs_slice() {
            match self.span(r) {
                Span::Solid => s += (r.x1 - r.x0) as f64,
                Span::Aa(v) => s += v.iter().map(|&x| x as f64).sum::<f64>(),
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_of_changes_is_the_row_of_what_they_add_up_to() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let (mut gaps, mut cut) = (0, 0);
        for case in 0..3000 {
            let w = 1 + (next() * if case % 3 == 0 { 300.0 } else { 70.0 }) as usize;
            // What every pixel is covered by, and two more that are beyond the right side:
            // stretches of nothing, of all, of one value and of many.
            let mut want = vec![0.0f64; w + 2];
            let mut x = 0;
            while x < w + 2 {
                let n = 1 + (next() * 9.0) as usize;
                let kind = (next() * 5.0) as usize;
                let even = (1 + (next() * 255.0) as usize) as f64 / 256.0;
                for v in want.iter_mut().skip(x).take(n) {
                    *v = match kind {
                        0 | 1 => 0.0,
                        2 => 1.0,
                        3 => even,
                        _ => (next() * 257.0) as usize as f64 / 256.0,
                    };
                }
                x += n;
            }
            let mut acc = vec![0.0f64; w + 2];
            let mut marks = vec![0u64; (w + 2).div_ceil(64)];
            let mut before = 0.0;
            for i in 0..w + 2 {
                acc[i] = want[i] - before;
                before = want[i];
                // The cell after one that is marked may hold a change and no mark.
                let after = i > 0 && marks[(i - 1) >> 6] >> ((i - 1) & 63) & 1 != 0;
                if acc[i] != 0.0 && !(after && next() < 0.5) {
                    marks[i >> 6] |= 1 << (i & 63);
                } else if acc[i] != 0.0 {
                    gaps += 1;
                }
            }
            cut += (want[w] != 0.0) as usize;
            let x0 = (next() * 40.0) as i32 - 20;
            let mut c = Cov::new(7);
            if case % 2 == 0 {
                // Rows before it, so that it is not the first of the store.
                c.push_px(x0, 0.5);
                c.end_row();
                c.spill(0, 0, 0);
                c.end_row();
            }
            let y = if case % 2 == 0 { 9 } else { 7 };
            c.push_marked(x0, w, &mut acc, &mut marks);
            c.end_row();
            assert!(acc.iter().all(|&d| d == 0.0) && marks.iter().all(|&m| m == 0), "case {case}: not cleared");
            for i in 0..w {
                assert_eq!(c.at(x0 + i as i32, y), want[i] as f32, "case {case}: pixel {i} of {w}");
            }
            assert_eq!(c.at(x0 - 1, y), 0.0, "case {case}");
            assert_eq!(c.at(x0 + w as i32, y), 0.0, "case {case}: beyond the right side");
            assert_eq!(c.at(x0 + w as i32 + 1, y), 0.0, "case {case}: beyond the right side");
            // No run is empty, none is of nothing, and they are in order and apart.
            let mut end = i32::MIN;
            for r in c.row(y) {
                assert!(r.x0 < r.x1 && r.x0 >= end && r.x0 >= x0 && r.x1 <= x0 + w as i32, "case {case}");
                end = r.x1;
                if let Span::Aa(v) = c.span(r) {
                    assert!(v.iter().all(|&v| v > EPS && v < 1.0 - EPS), "case {case}");
                }
            }
            if let Some(first) = c.row(y).first() {
                assert!(c.x0 <= first.x0 && c.x1 >= end, "case {case}: the bounds");
            }
        }
        assert!(gaps > 1000 && cut > 300, "{gaps} changes with no mark, {cut} rows cut");
    }

    #[test]
    fn rect_and_intersect() {
        let a = Cov::rect(IRect { x0: 0, y0: 0, x1: 10, y1: 10 });
        let b = Cov::rect(IRect { x0: 5, y0: 5, x1: 20, y1: 20 });
        let c = Cov::intersect(&a, &b);
        assert_eq!(c.as_rect(), Some(IRect { x0: 5, y0: 5, x1: 10, y1: 10 }));
        assert_eq!(c.area(), 25.0);
        let mut d = Cov::new(0);
        d.push_px(3, 0.5);
        d.push_solid(4, 8);
        d.push_px(8, 0.25);
        d.end_row();
        let e = Cov::intersect(&d, &d);
        assert_eq!(e.at(3, 0), 0.25);
        assert_eq!(e.at(5, 0), 1.0);
        assert_eq!(e.at(8, 0), 0.0625);
        assert_eq!(e.at(9, 0), 0.0);
    }

    #[test]
    fn what_is_left_under_another() {
        // Row 0: `a` solid over 0..10 and partial at 12; `b` partial at 2, solid over 4..6,
        // partial at 9 and solid over 11..14. Row 1: `a` alone. Row 2: `b` alone.
        let mut a = Cov::new(0);
        a.push_solid(0, 10);
        a.push_px(12, 0.5);
        a.end_row();
        a.push_solid(0, 4);
        a.end_row();
        a.end_row();
        let mut b = Cov::new(0);
        b.push_px(2, 0.5);
        b.push_solid(4, 6);
        b.push_px(9, 0.25);
        b.push_solid(11, 14);
        b.end_row();
        b.end_row();
        b.push_solid(0, 4);
        b.end_row();
        let near = |u: f32, v: f32| (u - v).abs() < 1e-6;
        // Under something that hides nothing itself, `a·(1 − b)` is left.
        let c = Cov::under_rows(&a, &b, 0.0, 0, 3);
        assert_eq!((c.y0, c.height()), (0, 3));
        assert_eq!((c.at(0, 0), c.at(3, 0), c.at(6, 0)), (1.0, 1.0, 1.0));
        assert_eq!((c.at(4, 0), c.at(5, 0), c.at(12, 0), c.at(10, 0)), (0.0, 0.0, 0.0, 0.0));
        assert!(near(c.at(2, 0), 0.5) && near(c.at(9, 0), 0.75));
        assert_eq!((c.at(0, 1), c.at(3, 1), c.at(4, 1)), (1.0, 1.0, 0.0));
        assert_eq!(c.at(1, 2), 0.0);
        // Whatever its strength, what is painted and then covered comes to the same as leaving
        // it out: u·(1 − k·b) = a·(1 − b). At full strength the edges are left whole.
        for k in [0.25, 0.5, 1.0] {
            let h = Cov::under_rows(&a, &b, k, 0, 3);
            for x in 0..14 {
                let (u, v) = (h.at(x, 0), b.at(x, 0));
                assert!(near(u * (1.0 - k * v), a.at(x, 0) * (1.0 - v)), "k = {k}, x = {x}");
            }
            assert!(k < 1.0 || (h.at(2, 0) == 1.0 && h.at(9, 0) == 1.0 && h.at(4, 0) == 0.0));
        }
        // Rows outside either are empty, and the rows asked for are the ones that come back.
        let o = Cov::under_rows(&a, &b, 1.0, 1, 2);
        assert_eq!((o.y0, o.height(), o.at(2, 1)), (1, 1, 1.0));
    }

    #[test]
    fn inline_spill_rewind_repeat_append_and_trim() {
        // Exercise inline storage, spilling to heap across mark/rewind, repeat_row, append, trim,
        // and empty push_deltas.
        let mut c = Cov::new(5);
        assert!(c.is_empty());
        assert_eq!(c.push_deltas(0, &mut [], 0.5), 0.5);
        assert!(c.is_empty());

        // Row 5: empty (trimmed later)
        c.end_row();
        // Row 6: partial + solid + partial (stays inline)
        c.push_px(2, 0.25);
        c.push_solid(3, 6);
        c.push_px(6, 0.75);
        c.end_row();
        // Repeat row 6 twice (rows 7, 8 -> 4 rows, 9 runs -> spills to heap)
        c.repeat_row(2);
        assert_eq!(c.height(), 4);
        assert_eq!(c.at(2, 6), 0.25);
        assert_eq!(c.at(4, 7), 1.0);
        assert_eq!(c.at(6, 8), 0.75);

        // Mark and rewind across an inline-to-heap spill on a fresh Cov.
        let mut m = Cov::new(0);
        m.push_px(0, 0.5);
        m.end_row();
        let mark = m.mark();
        for x in 0..20 {
            m.push_px(x * 2, 0.5);
        }
        m.rewind(mark);
        m.push_solid(1, 4);
        m.end_row();
        assert_eq!(m.at(0, 0), 0.5);
        assert_eq!(m.at(2, 1), 1.0);
        assert_eq!(m.at(10, 1), 0.0);

        // Append inline Cov onto inline Cov, and heap Cov onto inline Cov, plus empty Cov.
        let mut a = Cov::new(0);
        a.push_px(1, 0.5);
        a.end_row();
        let empty = Cov::new(1);
        a.append(&empty);
        let mut b = Cov::new(1);
        b.push_solid(2, 5);
        b.end_row();
        a.append(&b);
        assert_eq!(a.height(), 2);
        assert_eq!(a.at(1, 0), 0.5);
        assert_eq!(a.at(3, 1), 1.0);

        // Trim leading and trailing empty rows on both inline and heap masks.
        c.skip_rows(2);
        c.trim();
        assert_eq!((c.y0, c.height()), (6, 3));
        let mut ti = Cov::new(10);
        ti.skip_rows(2);
        ti.push_px(4, 0.4);
        ti.end_row();
        ti.skip_rows(2);
        ti.trim();
        assert_eq!((ti.y0, ti.height()), (12, 1));
        assert_eq!(ti.at(4, 12), 0.4);
    }
}
