//! Scanline rasteriser producing sparse coverage ([`Cov`]).
//!
//! Outlines are split into y-monotone chains. Every pixel row is cut into
//! horizontal bands at the heights where a chain starts or ends, so that the
//! set of chains is constant inside a band; there they are sorted by x and
//! swept from left to right while tracking the winding number. Only chains
//! across which the fill rule changes from outside to inside (or back) bound
//! the filled region, and for exactly those the area they leave to their
//! right is accumulated analytically, pixel by pixel. The result is the exact
//! area coverage whenever chains do not cross inside a band, including for
//! overlapping and self-intersecting outlines, which a plain signed-area
//! accumulator would count twice. Bands with crossings are halved a few
//! times; rows with very many chain ends are sampled on uniform bands.
//!
//! Three shortcuts give the same result with less work: rows whose chains can
//! be shown not to cross are painted in one pass ([`sweep`]), and a shape that
//! is a rectangle or a simple polygon of a few pixels is never cut into chains
//! at all ([`small`]).

use crate::cov::Cov;
use crate::geom::IRect;

mod area;
mod bands;
mod direct;
mod letters;
mod small;
mod sweep;

#[cfg(test)]
mod reference;
#[cfg(test)]
mod tests;

pub(crate) use letters::{Letter, sort_out};
pub use sweep::Scratch;
use sweep::{Chain, Ctx, REACH};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FillRule {
    NonZero,
    EvenOdd,
}

/// A contour that can be painted without cutting it into chains.
#[derive(Clone, Copy, Default)]
enum Held {
    #[default]
    None,
    /// Corners of an axis-aligned rectangle (which may reach beyond the clip) and its pixel box.
    Rect([f64; 4], IRect),
    /// A simple polygon contained inside a single pixel `(x, y)` with exact coverage `v`.
    Pixel(IRect, f32),
    /// A polygon of a few pixels that does not cross itself, the sign of its area, its area, and
    /// its pixel box.
    Star(f64, f64, IRect),
}

#[derive(Default)]
pub struct Raster {
    clip: IRect,
    /// Points of all chains.
    pts: Vec<[f64; 2]>,
    chains: Vec<Chain>,
    contour: Vec<[f64; 2]>,
    /// Set while the closed contour in `contour`, the first one of the shape, waits there for what
    /// comes next: if nothing does, it is painted directly.
    held: Held,
    run: Vec<[f64; 2]>,
    work: Scratch,
    order: Vec<u32>,
    sorted: Vec<Chain>,
    reach: Vec<f64>,
    /// Box of all chains: x0, y0, x1, y1.
    bbox: [f64; 4],
    /// A chain beyond the right edge of the clip was dropped: the shape may reach that edge.
    open: bool,
    /// Extra vertical resolution requested by the caller (bands per row for
    /// rows with more than two chains); 0 selects automatically.
    pub bands: u32,
}

const EMPTY_BOX: [f64; 4] = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];

/// Appends a chain point, merging runs of points along one vertical line.
#[inline]
fn push_point(pts: &mut Vec<[f64; 2]>, start: usize, q: [f64; 2]) {
    let n = pts.len();
    if n - start >= 2 && pts[n - 1][0] == q[0] && pts[n - 2][0] == q[0] {
        pts[n - 1] = q;
    } else {
        pts.push(q);
    }
}

/// Grows a box to hold some points. False if one of them is not finite.
#[inline]
fn add_points(b: &mut [f64; 4], pts: &[[f64; 2]]) -> bool {
    let [mut x0, mut y0, mut x1, mut y1] = *b;
    let mut finite = true;
    for p in pts {
        finite &= (p[0].abs() < f64::INFINITY) & (p[1].abs() < f64::INFINITY);
        x0 = if p[0] < x0 { p[0] } else { x0 };
        y0 = if p[1] < y0 { p[1] } else { y0 };
        x1 = if p[0] > x1 { p[0] } else { x1 };
        y1 = if p[1] > y1 { p[1] } else { y1 };
    }
    *b = [x0, y0, x1, y1];
    finite
}

#[inline]
fn floor(x: f64) -> i32 {
    let i = x as i32;
    i.saturating_sub((x < i as f64) as i32)
}

#[inline]
fn ceil(x: f64) -> i32 {
    let i = x as i32;
    i.saturating_add((x > i as f64) as i32)
}

/// The pixels of `clip` that a box touches; it may be empty.
#[inline]
fn pixels(b: &[f64; 4], clip: IRect) -> IRect {
    IRect { x0: clip.x0.max(floor(b[0])), y0: clip.y0.max(floor(b[1])), x1: clip.x1.min(ceil(b[2])), y1: clip.y1.min(ceil(b[3])) }
}

/// Units of the sort key per pixel in a shape `width` pixels wide: fixed point with as many
/// fractional bits as fit.
fn key_scale(width: i32) -> f64 {
    let bits = 64 - (width as u64 + 4).leading_zeros();
    (1u64 << (31u32.saturating_sub(bits)).min(20)) as f64
}

impl Raster {
    pub fn new() -> Raster {
        Raster::default()
    }

    /// Starts a new shape. Coverage is produced for the pixels of `clip`.
    pub fn begin(&mut self, clip: IRect) {
        self.clip = clip;
        self.contour.clear();
        self.held = Held::None;
        self.reset();
    }

    fn reset(&mut self) {
        self.open = false;
        self.pts.clear();
        self.chains.clear();
        self.bbox = EMPTY_BOX;
    }

    pub fn clip(&self) -> IRect {
        self.clip
    }

    /// The contour being built, for appending points to it.
    #[inline]
    pub(crate) fn points(&mut self) -> &mut Vec<[f64; 2]> {
        if !matches!(self.held, Held::None) {
            self.settle();
        }
        &mut self.contour
    }

    #[inline]
    pub fn move_to(&mut self, x: f64, y: f64) {
        self.close();
        self.points().push([x, y]);
    }

    #[inline]
    pub fn line_to(&mut self, x: f64, y: f64) {
        self.points().push([x, y]);
    }

    /// Adds a whole closed polygon.
    pub fn polygon(&mut self, pts: &[[f64; 2]]) {
        self.close();
        self.points().extend_from_slice(pts);
        self.close();
    }

    /// Closes the current contour (contours are always closed for filling).
    pub fn close(&mut self) {
        if !matches!(self.held, Held::None) {
            return;
        }
        let n = self.contour.len();
        if n >= 3 {
            if n <= small::MAX_POINTS && self.chains.is_empty() && !self.open {
                self.held = self.hold();
                if !matches!(self.held, Held::None) {
                    return;
                }
            }
            self.flush_contour();
        }
        self.contour.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.chains.is_empty() && self.contour.len() < 3
    }

    /// Finds out whether the contour can be painted directly and stores its box if so.
    #[inline]
    fn hold(&mut self) -> Held {
        while self.contour.len() > 1 && self.contour.last() == self.contour.first() {
            self.contour.pop();
        }
        let (p, clip) = (&self.contour[..], self.clip);
        if p.len() == 4 && small::is_rect(p) {
            let (a, c) = (p[0], p[2]);
            if (a[0].abs() < f64::INFINITY) & (a[1].abs() < f64::INFINITY) & (c[0].abs() < f64::INFINITY) & (c[1].abs() < f64::INFINITY) {
                let b = [
                    if a[0] < c[0] { a[0] } else { c[0] },
                    if a[1] < c[1] { a[1] } else { c[1] },
                    if a[0] > c[0] { a[0] } else { c[0] },
                    if a[1] > c[1] { a[1] } else { c[1] },
                ];
                let px = pixels(&b, clip);
                if !px.is_empty() && b[1] != b[3] {
                    self.bbox = b;
                    return Held::Rect(b, px);
                }
            }
            return Held::None;
        }
        if p.len() < 3 {
            return Held::None;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        let (mut sx, mut sy) = (0.0, 0.0);
        let mut finite = true;
        for q in p {
            finite &= (q[0].abs() < f64::INFINITY) & (q[1].abs() < f64::INFINITY);
            x0 = if q[0] < x0 { q[0] } else { x0 };
            y0 = if q[1] < y0 { q[1] } else { y0 };
            x1 = if q[0] > x1 { q[0] } else { x1 };
            y1 = if q[1] > y1 { q[1] } else { y1 };
            sx += q[0];
            sy += q[1];
        }
        let b = [x0, y0, x1, y1];
        if !finite {
            return Held::None;
        }
        let px = pixels(&b, clip);
        if px.is_empty() || y0 == y1 {
            return Held::None;
        }
        if small::fits(px) && x0 >= clip.x0 as f64 && y0 >= clip.y0 as f64 && x1 <= clip.x1 as f64 && y1 <= clip.y1 as f64 {
            if let Some((sign, area)) = small::star(p, sx, sy) {
                self.bbox = b;
                if px.width() == 1 && px.height() == 1 {
                    return Held::Pixel(px, area.clamp(0.0, 1.0) as f32);
                }
                return Held::Star(sign, area, px);
            }
        }
        Held::None
    }

    /// Cuts a contour that was held back into chains after all.
    #[cold]
    fn settle(&mut self) {
        self.held = Held::None;
        self.bbox = EMPTY_BOX;
        self.flush_contour();
        self.contour.clear();
    }

    /// Cuts the contour into chains.
    fn flush_contour(&mut self) {
        let mut c = std::mem::take(&mut self.contour);
        while c.len() > 1 && c.last() == c.first() {
            c.pop();
        }
        if c.len() >= 3 && !self.clip.is_empty() {
            self.cut(&mut c);
        }
        self.contour = c;
    }

    fn cut(&mut self, c: &mut Vec<[f64; 2]>) {
        let n = c.len();
        let clip = self.clip;
        let (cx0, cy0, cx1, cy1) = (clip.x0 as f64, clip.y0 as f64, clip.x1 as f64, clip.y1 as f64);
        let mut b = EMPTY_BOX;
        if !add_points(&mut b, c) || b[3] <= cy0 || b[1] >= cy1 || b[0] >= cx1 || b[1] == b[3] {
            return;
        }
        // Chains start where the direction changes; flat segments have none. Find the first such
        // point and make the contour run from there to the same point again without wrapping.
        let down = |a: [f64; 2], b: [f64; 2]| if a[1] == b[1] { None } else { Some(b[1] > a[1]) };
        let mut prev = down(c[n - 1], c[0]);
        for i in (0..n - 1).rev() {
            if prev.is_some() {
                break;
            }
            prev = down(c[i], c[i + 1]);
        }
        let first = c.windows(2).position(|w| w[0][1] != w[1][1] && down(w[0], w[1]) != prev).unwrap_or(n - 1);
        c.extend_from_within(..=first);
        let end = first + n;
        let inside = b[0] >= cx0 - 1.0 && b[1] >= cy0 && b[2] <= cx1 && b[3] <= cy1;
        if inside {
            if self.pts.len().saturating_add(n).saturating_add(n / 2) >= u32::MAX as usize {
                return;
            }
            if n >= 8192 {
                self.pts.reserve(n + n / 2);
                self.chains.reserve(n / 2 + 2);
            }
        }
        let start = self.pts.len();
        let vertical = n < 8192 && c.windows(2).fold(false, |v, w| v | (w[0][0] == w[1][0]));
        // Points in the middle of flat stretches belong to no chain.
        let mut dropped = false;
        let mut i = first;
        let cs = &c[..=end];
        while i < end {
            let down = cs[i + 1][1] > cs[i][1];
            let rest = cs[i + 1..].windows(2);
            let more = if down { rest.take_while(|w| w[1][1] >= w[0][1]).count() } else { rest.take_while(|w| w[1][1] <= w[0][1]).count() };
            let next = i + 1 + more;
            let mut last = next;
            while cs[last - 1][1] == cs[last][1] {
                last -= 1;
            }
            dropped |= next - last > 1;
            let run = &cs[i..=last];
            if inside {
                let cstart = self.pts.len() as u32;
                if run.len() == 2 {
                    let (a, b) = if down { (run[0], run[1]) } else { (run[1], run[0]) };
                    self.pts.push(a);
                    self.pts.push(b);
                    self.chains.push(Chain { top: a[1], bot: b[1], start: cstart, end: cstart + 1, up: !down });
                } else {
                    if vertical || (n >= 8192 && run.windows(2).any(|w| w[0][0] == w[1][0])) {
                        let mut add = |&q| push_point(&mut self.pts, cstart as usize, q);
                        if down { run.iter().for_each(&mut add) } else { run.iter().rev().for_each(&mut add) }
                    } else if down {
                        self.pts.extend_from_slice(run);
                    } else {
                        self.pts.extend(run.iter().rev());
                    }
                    let (top, bot) = if down { (run[0][1], run[run.len() - 1][1]) } else { (run[run.len() - 1][1], run[0][1]) };
                    self.chains.push(Chain { top, bot, start: cstart, end: self.pts.len() as u32 - 1, up: !down });
                }
            } else {
                self.emit_run(run, !down);
            }
            i = next;
        }
        if inside {
            if dropped {
                add_points(&mut self.bbox, &self.pts[start..]);
            } else {
                add_points(&mut self.bbox, &[[b[0], b[1]], [b[2], b[3]]]);
            }
        }
    }

    /// Stores one monotone run as a chain, clipped.
    fn emit_run(&mut self, src: &[[f64; 2]], up: bool) {
        let x_at = |p: [f64; 2], q: [f64; 2], y: f64| {
            if p[0] == q[0] {
                return p[0];
            }
            let dy = q[1] - p[1];
            let x = p[0] + (y - p[1]) * (q[0] - p[0]) / dy;
            if x.is_finite() {
                return x;
            }
            // Coordinates so large that something overflowed. Avoid scaling subnormal `dy` to 0.
            let t = if dy.is_finite() && dy > 0.0 {
                ((y - p[1]) / dy).clamp(0.0, 1.0)
            } else {
                let dy2 = 0.5 * q[1] - 0.5 * p[1];
                if dy2 > 0.0 { ((0.5 * y - 0.5 * p[1]) / dy2).clamp(0.0, 1.0) } else { 0.5 }
            };
            let t = if t.is_finite() { t } else { 0.5 };
            let x = p[0] * (1.0 - t) + q[0] * t;
            if x.is_finite() { x } else if x.is_sign_positive() { f64::MAX } else { f64::MIN }
        };
        let run = &mut self.run;
        run.clear();
        if up {
            run.extend(src.iter().rev());
        } else {
            run.extend_from_slice(src);
        }
        let (cy0, cy1) = (self.clip.y0 as f64, self.clip.y1 as f64);
        let cx1 = self.clip.x1 as f64;
        // Drop everything outside the clip rows.
        let mut b = run.len() - 1;
        if run[b][1] <= cy0 || run[0][1] >= cy1 {
            return;
        }
        let a = run.partition_point(|p| p[1] <= cy0).saturating_sub(1);
        if run[b][1] >= cy1 {
            b = run.partition_point(|p| p[1] < cy1);
        }
        let orig_a = run[a];
        if run[a][1] < cy0 {
            run[a] = [x_at(orig_a, run[a + 1], cy0), cy0];
        }
        if run[b][1] > cy1 {
            let prev_b = if b == a + 1 { orig_a } else { run[b - 1] };
            run[b] = [x_at(prev_b, run[b], cy1), cy1];
        }
        let run = &run[a..=b];
        if run.iter().all(|q| q[0] >= cx1) {
            // Whatever it closed on the right now reaches the edge of the clip.
            self.open = true;
            return;
        }
        if self.pts.len().saturating_add(run.len().saturating_mul(3)) >= u32::MAX as usize {
            return;
        }
        // Clip horizontally one pixel outside the clip: what lies beyond is folded onto a
        // vertical line there, which leaves the same area to its right inside the clip and
        // keeps every sort key in range.
        let (xl, xr) = (self.clip.x0 as f64 - 1.0, cx1 + 1.0);
        let mut start = self.pts.len();
        let pts = &mut self.pts;
        pts.push([run[0][0].clamp(xl, xr), run[0][1]]);
        for w in run.windows(2) {
            let (p, q) = (w[0], w[1]);
            let dx = q[0] - p[0];
            if dx != 0.0 && q[1] > p[1] {
                // Crossings of the two limits, in the order the segment meets them.
                let (first_x, second_x) = if dx > 0.0 { (xl, xr) } else { (xr, xl) };
                for lim in [first_x, second_x] {
                    if (p[0] < lim) != (q[0] < lim) && p[0] != lim && q[0] != lim {
                        let t = if dx.is_finite() {
                            (lim - p[0]) / dx
                        } else {
                            let dx2 = 0.5 * q[0] - 0.5 * p[0];
                            if dx2 != 0.0 { (0.5 * lim - 0.5 * p[0]) / dx2 } else { 0.5 }
                        };
                        let y = p[1] + t * (q[1] - p[1]);
                        let y = if y.is_finite() { y.clamp(p[1], q[1]) } else { p[1] };
                        push_point(pts, start, [lim, y]);
                    }
                }
            }
            push_point(pts, start, [q[0].clamp(xl, xr), q[1]]);
        }
        // Trim any horizontal stretches created at the ends by extreme-coordinate clamping.
        while pts.len() - start >= 2 && pts[pts.len() - 1][1] == pts[pts.len() - 2][1] {
            pts.pop();
        }
        let mut lead = start;
        while pts.len() - lead >= 2 && pts[lead][1] == pts[lead + 1][1] {
            lead += 1;
        }
        if lead > start {
            pts.copy_within(lead.., start);
            pts.truncate(pts.len() - (lead - start));
        }
        let (top, bot) = (pts[start][1], pts[pts.len() - 1][1]);
        if pts.len() - start < 2 || bot <= top {
            pts.truncate(start);
            return;
        }
        let _ = &mut start;
        add_points(&mut self.bbox, &pts[start..]);
        self.chains.push(Chain { top, bot, start: start as u32, end: pts.len() as u32 - 1, up });
    }

    /// Sorts the chains for a sweep. Returns the box of the shape unless it is empty.
    fn prepare(&mut self) -> Option<IRect> {
        if self.chains.is_empty() || self.clip.is_empty() {
            return None;
        }
        // Only the box of the outline needs rows and columns: beyond it there is no coverage.
        let mut b = pixels(&self.bbox, self.clip);
        if self.open {
            b.x1 = self.clip.x1;
        }
        if b.is_empty() {
            return None;
        }
        let chains = &mut self.chains;
        if chains.len() <= 20 {
            chains.sort_by(|a, b| a.top.total_cmp(&b.top));
        } else if !chains.is_sorted_by(|a, b| a.top <= b.top) {
            let h = b.height() as usize;
            if chains.len() >= 1024 && h <= 8192 {
                // Counting sort by integer row (clamped to 0..=h) then sort each non-trivial row
                // bucket so `chains` has exact `top.total_cmp` order in O(N) time.
                let n_rows = h + 1;
                self.order.clear();
                self.order.resize(n_rows, 0);
                let y0f = b.y0 as f64;
                for c in chains.iter() {
                    let r = ((c.top - y0f).floor() as i32).clamp(0, h as i32) as usize;
                    self.order[r] += 1;
                }
                let mut sum = 0u32;
                for cnt in &mut self.order {
                    let v = *cnt;
                    *cnt = sum;
                    sum += v;
                }
                self.sorted.resize(chains.len(), Chain { top: 0.0, bot: 0.0, start: 0, end: 0, up: false });
                for &c in chains.iter() {
                    let r = ((c.top - y0f).floor() as i32).clamp(0, h as i32) as usize;
                    let pos = self.order[r] as usize;
                    self.sorted[pos] = c;
                    self.order[r] = (pos + 1) as u32;
                }
                // For huge shapes handled by row-chunked SSAA, integer-row bucket order is already
                // exact for row-boundary partitioning. Smaller shapes (or explicit bands / wide
                // clips) keep exact `top` order.
                let use_ssaa = self.bands == 0 && (b.width() as usize) <= bands::SSAA_MAX_W && chains.len() > bands::SSAA_HUGE_SHAPE;
                if !use_ssaa {
                    let mut start = 0usize;
                    for &end in &self.order {
                        let end = end as usize;
                        if end - start > 1 {
                            self.sorted[start..end].sort_unstable_by(|a, b| a.top.total_cmp(&b.top));
                        }
                        start = end;
                    }
                }
                std::mem::swap(chains, &mut self.sorted);
            } else {
                self.order.clear();
                self.order.extend(0..chains.len() as u32);
                self.order.sort_unstable_by(|&a, &b| chains[a as usize].top.total_cmp(&chains[b as usize].top));
                self.sorted.clear();
                self.sorted.extend(self.order.iter().map(|&i| chains[i as usize]));
                std::mem::swap(chains, &mut self.sorted);
            }
        }
        self.reach.clear();
        if chains.len() > REACH {
            self.reach.extend(chains.chunks(REACH).map(|c| c.iter().fold(f64::NEG_INFINITY, |m, c| m.max(c.bot))));
        }
        Some(b)
    }

    /// Rasterises everything added since [`Raster::begin`].
    pub fn finish(&mut self, rule: FillRule) -> Cov {
        self.close();
        if self.bands != 0 {
            self.points();
        }
        let mut out = match self.held {
            Held::Rect(r, b) => small::rect_cov(&r, b, b.y0, b.y1),
            Held::Pixel(b, v) => small::pixel_cov(b.x0, b.y0, v),
            Held::Star(sign, area, b) => small::star_cov(&self.contour, b, sign, area),
            Held::None => {
                let Some(b) = self.prepare() else { return Cov::new(self.clip.y0) };
                let cx = Ctx {
                    pts: &self.pts,
                    chains: &self.chains,
                    reach: &self.reach,
                    clip: b,
                    even_odd: rule == FillRule::EvenOdd,
                    bands: self.bands,
                    scale: key_scale(b.width()),
                };
                let rows = b.height() as usize;
                if cx.pts.len() >= PAR_MIN_POINTS && rows >= 2 * PAR_ROWS && crate::sys::pool().threads() > 1 {
                    parallel(&cx, b)
                } else {
                    sweep::rows(&cx, &mut self.work, b.y0, b.y1);
                    self.work.out.trim();
                    return self.work.take();
                }
            }
        };
        out.trim();
        out
    }

    /// Takes everything added since [`Raster::begin`] as a shape that can be rasterised later, a few
    /// rows at a time and from any thread. `None` when nothing would be painted.
    pub fn finish_shape(&mut self, rule: FillRule) -> Option<Shape> {
        self.close();
        if self.bands != 0 {
            self.points();
        }
        let held = match self.held {
            Held::Rect(r, b) => Some((b, Body::Rect(r))),
            Held::Pixel(b, v) => {
                let mut cells = [0.0; SHAPE_CELLS];
                cells[0] = v;
                Some((b, Body::Cells(cells)))
            }
            Held::Star(sign, area, b) if (b.width() * b.height()) as usize <= SHAPE_CELLS => {
                let mut cells = [0.0; SHAPE_CELLS];
                small::star_values(&self.contour, b, sign, area, &mut cells);
                Some((b, Body::Cells(cells)))
            }
            _ => None,
        };
        if let Some((b, body)) = held {
            self.held = Held::None;
            self.contour.clear();
            self.reset();
            return Some(Shape { clip: b, body, lone: false });
        }
        self.points();
        let clip = self.prepare()?;
        // The buffers stay for the next shape unless they are so large that copying costs more.
        fn take<T: Copy>(v: &mut Vec<T>) -> Vec<T> {
            if size_of_val(&v[..]) < 1 << 20 { v.to_vec() } else { std::mem::take(v) }
        }
        let shape = Shape {
            clip,
            lone: false,
            body: Body::Outline {
                pts: take(&mut self.pts),
                chains: take(&mut self.chains),
                reach: take(&mut self.reach),
                even_odd: rule == FillRule::EvenOdd,
                bands: self.bands,
                scale: key_scale(clip.width()),
            },
        };
        self.reset();
        Some(shape)
    }

    /// Like [`Raster::finish_shape`], but keeps exact outline geometry even for tiny shapes instead
    /// of collapsing them to per-pixel coverage cells.
    pub fn finish_outline(&mut self, rule: FillRule) -> Option<Shape> {
        self.close();
        if self.bands != 0 {
            self.points();
        }
        if let Held::Rect(r, b) = self.held {
            self.held = Held::None;
            self.contour.clear();
            self.reset();
            return Some(Shape { clip: b, body: Body::Rect(r), lone: false });
        }
        self.points();
        let clip = self.prepare()?;
        fn take<T: Copy>(v: &mut Vec<T>) -> Vec<T> {
            if size_of_val(&v[..]) < 1 << 20 { v.to_vec() } else { std::mem::take(v) }
        }
        let shape = Shape {
            clip,
            body: Body::Outline {
                pts: take(&mut self.pts),
                chains: take(&mut self.chains),
                reach: take(&mut self.reach),
                even_odd: rule == FillRule::EvenOdd,
                bands: self.bands,
                scale: key_scale(clip.width()),
            },
            lone: false,
        };
        self.reset();
        Some(shape)
    }
}

/// Rasterises a large shape on several threads.
fn parallel(cx: &Ctx, b: IRect) -> Cov {
    thread_local! {
        static WORK: std::cell::RefCell<Scratch> = std::cell::RefCell::new(Scratch::default());
    }
    // The rows of each part, and whether they are all the same as its first (see [`sweep::upright`]):
    // that one is made and the others are it again, however many they are.
    let mut jobs: Vec<(i32, i32, bool)> = Vec::with_capacity((b.height() as usize).div_ceil(PAR_ROWS));
    // Parts that go without asking whether their rows are the same, and how many the next time
    // they are not adds.
    let (mut wait, mut pause) = (0u32, 1u32);
    let mut y = b.y0;
    while y < b.y1 {
        if wait == 0 {
            let same = sweep::upright(cx, y, b.y1);
            if same >= 2 {
                jobs.push((y, y + same, true));
                y += same;
                pause = 1;
                continue;
            }
            wait = pause;
            pause = (2 * pause).min(32);
        }
        wait -= 1;
        let end = (y + PAR_ROWS as i32).min(b.y1);
        jobs.push((y, end, false));
        y = end;
    }
    let parts: Vec<std::sync::Mutex<Option<Cov>>> = jobs.iter().map(|_| std::sync::Mutex::new(None)).collect();
    crate::sys::pool().run(jobs.len(), |i| {
        WORK.with(|cell| {
            let mut ws = cell.borrow_mut();
            let (y0, y1, same) = jobs[i];
            if same {
                sweep::rows(cx, &mut ws, y0, y0 + 1);
                ws.out.repeat_row(y1 - y0 - 1);
            } else {
                sweep::rows(cx, &mut ws, y0, y1);
            }
            *parts[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(std::mem::take(&mut ws.out));
        });
    });
    let mut out = Cov::new(b.y0);
    for (p, (y0, y1, _)) in parts.into_iter().zip(&jobs) {
        match p.into_inner().unwrap_or_else(|e| e.into_inner()) {
            Some(c) => out.append(&c),
            None => out.skip_rows(y1 - y0),
        }
    }
    out
}

/// An outline ready to be rasterised.
pub struct Shape {
    clip: IRect,
    body: Body,
    /// Nothing is expected to have a border in common with it, as with letters.
    pub lone: bool,
}

/// Most pixels a shape stores as they are.
const SHAPE_CELLS: usize = 16;

enum Body {
    Outline { pts: Vec<[f64; 2]>, chains: Vec<Chain>, reach: Vec<f64>, even_odd: bool, bands: u32, scale: f64 },
    /// Corners of an axis-aligned rectangle.
    Rect([f64; 4]),
    /// The coverage of every pixel of the box.
    Cells([f32; SHAPE_CELLS]),
    /// Letters that add up, and the shape of what was left for the sweep, which has nothing in
    /// common with them.
    Letters(Box<(Box<[Letter]>, Option<Shape>)>),
}

impl std::fmt::Debug for Shape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shape").field("clip", &self.clip).field("bytes", &self.bytes()).finish_non_exhaustive()
    }
}

impl Shape {
    /// The shape of `letters`, which have nothing in common with one another nor with `rest`, and
    /// of `rest` with them, within the pixels of `lim`. `None` when nothing would be painted.
    pub(crate) fn of_letters(letters: Vec<Letter>, rest: Option<Shape>, lim: IRect) -> Option<Shape> {
        if letters.is_empty() {
            return rest;
        }
        let mut clip = rest.as_ref().map_or(IRect::EMPTY, |s| s.clip);
        for l in &letters {
            let b = l.b.intersect(&lim);
            if !b.is_empty() {
                clip = if clip.is_empty() { b } else { IRect { x0: clip.x0.min(b.x0), y0: clip.y0.min(b.y0), x1: clip.x1.max(b.x1), y1: clip.y1.max(b.y1) } };
            }
        }
        if clip.is_empty() {
            return None;
        }
        Some(Shape { clip, body: Body::Letters(Box::new((letters.into_boxed_slice(), rest))), lone: false })
    }

    /// The pixels the shape can touch.
    /// Whether it is letters that are each painted by itself.
    #[cfg(test)]
    pub(crate) fn is_letters(&self) -> bool {
        matches!(self.body, Body::Letters(_))
    }

    pub fn bounds(&self) -> IRect {
        self.clip
    }

    /// Bytes held.
    pub fn bytes(&self) -> usize {
        size_of::<Shape>()
            + match &self.body {
                Body::Outline { pts, chains, reach, .. } => size_of_val(&pts[..]) + size_of_val(&chains[..]) + size_of_val(&reach[..]),
                Body::Letters(l) => size_of_val(&**l) + size_of_val(&l.0[..]) + l.1.as_ref().map_or(0, |s| s.bytes() - size_of::<Shape>()),
                _ => 0,
            }
    }

    /// Corners `[x0, y0, x1, y1]` if this shape is an axis-aligned rectangle.
    pub fn as_rect(&self) -> Option<[f64; 4]> {
        match &self.body {
            Body::Rect(r) => Some(*r),
            _ => None,
        }
    }

    /// Visits every directed edge `(p, q)` of an outline shape overlapping rows `y0..y1`,
    /// returning its fill rule. Returns `None` for non-outline shapes.
    pub fn each_edge(&self, y0: i32, y1: i32, f: &mut dyn FnMut([f64; 2], [f64; 2])) -> Option<FillRule> {
        let Body::Outline { pts, chains, reach, even_odd, .. } = &self.body else { return None };
        let (y0f, y1f) = (y0 as f64, y1 as f64);
        let mut visit = |c: &Chain| {
            let (start, end) = (c.start as usize, c.end as usize);
            let mut i = start;
            if c.top < y0f && end > start + 1 {
                i += pts[start + 1..end].partition_point(|p| p[1] <= y0f);
            }
            while i < end {
                let p = pts[i];
                if p[1] >= y1f {
                    break;
                }
                let q = pts[i + 1];
                if c.up { f(q, p) } else { f(p, q) }
                i += 1;
            }
        };
        let next = chains.partition_point(|c| c.top < y0f);
        for (bi, block) in chains[..next].chunks(REACH).enumerate() {
            if reach.get(bi).is_none_or(|&r| r > y0f) {
                for c in block {
                    if c.bot > y0f {
                        visit(c);
                    }
                }
            }
        }
        for c in &chains[next..] {
            if c.top >= y1f {
                break;
            }
            visit(c);
        }
        Some(if *even_odd { FillRule::EvenOdd } else { FillRule::NonZero })
    }

    /// Coverage of rows `y0..y1`, which must lie inside [`Shape::bounds`].
    pub fn rows(&self, ws: &mut Scratch, y0: i32, y1: i32) -> Cov {
        let b = self.clip;
        let (y0, y1) = (y0.max(b.y0), y1.min(b.y1));
        if y0 >= y1 {
            return Cov::new(y0);
        }
        match &self.body {
            Body::Outline { pts, chains, reach, even_odd, bands, scale } => {
                let cx = Ctx { pts, chains, reach, clip: b, even_odd: *even_odd, bands: *bands, scale: *scale };
                sweep::rows(&cx, ws, y0, y1);
                ws.take()
            }
            Body::Letters(l) => {
                let rest = l.1.as_ref().map(|s| s.rows(ws, y0, y1));
                letters::rows(&l.0, rest.as_ref(), b, ws, y0, y1);
                ws.take()
            }
            Body::Rect(r) => small::rect_cov(r, b, y0, y1),
            Body::Cells(v) => {
                let w = b.width() as usize;
                small::cells_cov(&v[(y0 - b.y0) as usize * w..(y1 - b.y0) as usize * w], w, b.x0, y0)
            }
        }
    }
}

/// Shapes with at least this many points are rasterised by several threads.
const PAR_MIN_POINTS: usize = 40_000;
/// Rows per parallel piece.
const PAR_ROWS: usize = 16;
