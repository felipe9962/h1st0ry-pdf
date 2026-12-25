//! The rasteriser and the flattening as they were before they were made fast: one thread, no
//! shortcuts. The tests hold the current ones against them.

use super::FillRule;
use crate::cov::Cov;
use crate::geom::{IRect, Matrix, Point, Rect};
use crate::path::{Path, TOLERANCE, Verb};

#[derive(Clone, Copy)]
struct Chain {
    /// First point; points are stored with y ascending.
    start: u32,
    /// Last point (inclusive).
    end: u32,
    /// +1 if the outline runs downwards (y increasing) along this chain.
    dir: i32,
}

#[derive(Clone, Copy)]
struct Active {
    chain: u32,
    /// Index of the first point whose following segment ends below the
    /// current band top.
    cur: u32,
}

#[derive(Default)]
pub struct Raster {
    clip: IRect,
    pts: Vec<[f64; 2]>,
    chains: Vec<Chain>,
    contour: Vec<[f64; 2]>,
    run: Vec<[f64; 2]>,
    order: Vec<u32>,
    /// A chain beyond the right edge of the clip was dropped: the shape may reach that edge.
    open: bool,
    /// Extra vertical resolution requested by the caller (bands per row for
    /// rows with more than two chains); 0 selects automatically.
    pub bands: u32,
}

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

#[inline]
fn x_at(p0: [f64; 2], p1: [f64; 2], y: f64) -> f64 {
    let dy = p1[1] - p0[1];
    if dy <= 0.0 {
        return p0[0];
    }
    p0[0] + (y - p0[1]) * (p1[0] - p0[0]) / dy
}

impl Raster {
    pub fn new() -> Raster {
        Raster::default()
    }

    /// Starts a new shape. Coverage is produced for the pixels of `clip`.
    pub fn begin(&mut self, clip: IRect) {
        self.clip = clip;
        self.open = false;
        self.pts.clear();
        self.chains.clear();
        self.contour.clear();
    }

    #[inline]
    pub fn move_to(&mut self, x: f64, y: f64) {
        self.close();
        self.contour.push([x, y]);
    }

    #[inline]
    pub fn line_to(&mut self, x: f64, y: f64) {
        self.contour.push([x, y]);
    }

    /// Adds a whole closed polygon.
    pub fn polygon(&mut self, pts: &[[f64; 2]]) {
        self.close();
        self.contour.extend_from_slice(pts);
        self.close();
    }

    /// Closes the current contour (contours are always closed for filling).
    pub fn close(&mut self) {
        if self.contour.len() >= 3 {
            self.flush_contour();
        }
        self.contour.clear();
    }

    fn flush_contour(&mut self) {
        let clip = self.clip;
        if clip.is_empty() {
            return;
        }
        let (cy0, cy1) = (clip.y0 as f64, clip.y1 as f64);
        let cx1 = clip.x1 as f64;
        let mut n = self.contour.len();
        while n > 1 && self.contour[n - 1] == self.contour[0] {
            n -= 1;
        }
        if n < 3 {
            return;
        }
        let (mut miny, mut maxy, mut minx) = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY);
        for p in &self.contour[..n] {
            if !(p[0].is_finite() && p[1].is_finite()) {
                return;
            }
            miny = miny.min(p[1]);
            maxy = maxy.max(p[1]);
            minx = minx.min(p[0]);
        }
        if maxy <= cy0 || miny >= cy1 || minx >= cx1 || miny == maxy {
            return;
        }
        let contour = std::mem::take(&mut self.contour);
        let p = &contour[..n];
        let sgn = |i: usize| -> i32 {
            let (a, b) = (p[i][1], p[if i + 1 == n { 0 } else { i + 1 }][1]);
            if b > a {
                1
            } else if b < a {
                -1
            } else {
                0
            }
        };
        // Direction of the last non-horizontal segment, then the first
        // segment where the direction changes: chains start there.
        let mut last_dir = 0;
        for i in (0..n).rev() {
            let d = sgn(i);
            if d != 0 {
                last_dir = d;
                break;
            }
        }
        let mut start = usize::MAX;
        let mut prev = last_dir;
        for i in 0..n {
            let d = sgn(i);
            if d == 0 {
                continue;
            }
            if d != prev {
                start = i;
                break;
            }
            prev = d;
        }
        if start != usize::MAX {
            let mut run = std::mem::take(&mut self.run);
            run.clear();
            let mut dir = 0;
            for k in 0..n {
                let i = if start + k >= n { start + k - n } else { start + k };
                let j = if i + 1 == n { 0 } else { i + 1 };
                let d = sgn(i);
                if d != 0 && d != dir {
                    if dir != 0 {
                        self.emit_run(&mut run, dir);
                    }
                    run.clear();
                    run.push(p[i]);
                    dir = d;
                }
                run.push(p[j]);
            }
            if dir != 0 {
                self.emit_run(&mut run, dir);
            }
            run.clear();
            self.run = run;
        }
        self.contour = contour;
    }

    /// Stores one monotone run as a chain, clipped vertically.
    fn emit_run(&mut self, run: &mut Vec<[f64; 2]>, dir: i32) {
        if dir < 0 {
            run.reverse();
        }
        let (cy0, cy1) = (self.clip.y0 as f64, self.clip.y1 as f64);
        let cx1 = self.clip.x1 as f64;
        let mut a = 0usize;
        let mut b = run.len() - 1;
        // Drop horizontal ends and everything outside the clip rows.
        while a < b && run[a + 1][1] <= cy0.max(run[a][1]) {
            a += 1;
        }
        while b > a && run[b - 1][1] >= cy1.min(run[b][1]) {
            b -= 1;
        }
        if a >= b || run[b][1] <= cy0 || run[a][1] >= cy1 {
            return;
        }
        if run[a][1] < cy0 {
            let x = x_at(run[a], run[a + 1], cy0);
            run[a] = [x, cy0];
        }
        if run[b][1] > cy1 {
            let x = x_at(run[b - 1], run[b], cy1);
            run[b] = [x, cy1];
        }
        if run[a..=b].iter().all(|q| q[0] >= cx1) {
            // Whatever it closed on the right now reaches the edge of the clip.
            self.open = true;
            return;
        }
        if self.pts.len() + 3 * (b - a + 1) >= u32::MAX as usize {
            return;
        }
        // Clip horizontally one pixel outside the clip: what lies beyond is folded onto a
        // vertical line there, which leaves the same area to its right inside the clip and
        // keeps every sort key in range.
        let (xl, xr) = (self.clip.x0 as f64 - 1.0, cx1 + 1.0);
        let start = self.pts.len();
        let pts = &mut self.pts;
        let first = run[a];
        pts.push([first[0].clamp(xl, xr), first[1]]);
        for i in a..b {
            let (p, q) = (run[i], run[i + 1]);
            let dx = q[0] - p[0];
            if dx != 0.0 && q[1] > p[1] {
                // Crossings of the two limits, in the order the segment meets them.
                let (first_x, second_x) = if dx > 0.0 { (xl, xr) } else { (xr, xl) };
                for lim in [first_x, second_x] {
                    if (p[0] < lim) != (q[0] < lim) && p[0] != lim && q[0] != lim {
                        let y = p[1] + (lim - p[0]) / dx * (q[1] - p[1]);
                        push_point(pts, start, [lim, y.clamp(p[1], q[1])]);
                    }
                }
            }
            push_point(pts, start, [q[0].clamp(xl, xr), q[1]]);
        }
        if pts.len() - start < 2 || pts[pts.len() - 1][1] <= pts[start][1] {
            pts.truncate(start);
            return;
        }
        self.chains.push(Chain { start: start as u32, end: self.pts.len() as u32 - 1, dir });
    }

    /// Rasterises everything added since [`Raster::begin`].
    pub fn finish(&mut self, rule: FillRule) -> Cov {
        let y0 = self.clip.y0;
        let Some(shape) = self.finish_shape(rule) else { return Cov::new(y0) };
        let mut out = shape.rows(&mut Scratch::default(), shape.clip.y0, shape.clip.y1);
        out.trim();
        out
    }

    /// Takes everything added since [`Raster::begin`] as a shape that can be rasterised later, a few
    /// rows at a time and from any thread. `None` when nothing would be painted.
    pub fn finish_shape(&mut self, rule: FillRule) -> Option<Shape> {
        self.close();
        let clip = self.clip;
        if self.chains.is_empty() || clip.is_empty() {
            return None;
        }
        // Only the box of the outline needs rows and columns: beyond it there is no coverage.
        let (mut x0, mut x1, mut y0, mut y1) = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
        for c in &self.chains {
            y0 = y0.min(self.pts[c.start as usize][1]);
            y1 = y1.max(self.pts[c.end as usize][1]);
            for p in &self.pts[c.start as usize..=c.end as usize] {
                x0 = x0.min(p[0]);
                x1 = x1.max(p[0]);
            }
        }
        let b = IRect {
            x0: clip.x0.max(x0.floor() as i32),
            y0: clip.y0.max(y0.floor() as i32),
            x1: if self.open { clip.x1 } else { clip.x1.min(x1.ceil() as i32) },
            y1: clip.y1.min(y1.ceil() as i32),
        };
        if b.x0 >= b.x1 || b.y0 >= b.y1 {
            return None;
        }
        {
            let (pts, chains) = (&self.pts, &self.chains);
            self.order.clear();
            self.order.extend(0..chains.len() as u32);
            self.order.sort_unstable_by(|&a, &b| {
                pts[chains[a as usize].start as usize][1].total_cmp(&pts[chains[b as usize].start as usize][1])
            });
        }
        // Key scale: fixed-point x with as many fractional bits as fit.
        let bits = 64 - ((b.width() as usize + 4) as u64).leading_zeros();
        let shift = (31u32.saturating_sub(bits)).min(20);
        Some(Shape {
            pts: std::mem::take(&mut self.pts),
            chains: std::mem::take(&mut self.chains),
            order: std::mem::take(&mut self.order),
            clip: b,
            even_odd: rule == FillRule::EvenOdd,
            bands: self.bands,
            scale: (1u64 << shift) as f64,
        })
    }
}

/// An outline cut into chains, ready to be rasterised.
pub struct Shape {
    pts: Vec<[f64; 2]>,
    chains: Vec<Chain>,
    order: Vec<u32>,
    clip: IRect,
    even_odd: bool,
    bands: u32,
    scale: f64,
}

impl Shape {
    /// The pixels the shape can touch.
    pub fn bounds(&self) -> IRect {
        self.clip
    }

    /// Coverage of rows `y0..y1`, which must lie inside [`Shape::bounds`].
    pub fn rows(&self, ws: &mut Scratch, y0: i32, y1: i32) -> Cov {
        let cx = Ctx {
            pts: &self.pts,
            chains: &self.chains,
            order: &self.order,
            clip: self.clip,
            even_odd: self.even_odd,
            bands: self.bands,
            scale: self.scale,
        };
        rows_cov(&cx, ws, y0.max(self.clip.y0), y1.min(self.clip.y1))
    }
}

/// A row of more than [`FEW_STRIPS`] chains that start or end at more heights than this is sampled
/// on uniform bands instead of being cut at each of them.
const MAX_HEIGHTS: usize = 32;
/// A row of no more chains than this is cut at every height.
const FEW_STRIPS: usize = 64;

/// Scratch space of one thread.
#[derive(Default)]
pub struct Scratch {
    acc: Vec<f64>,
    touched: Vec<u64>,
    keys: Vec<u64>,
    keys_tmp: Vec<u64>,
    active: Vec<Active>,
    /// x of every active chain at the top and bottom of the current band (crossing test).
    xt: Vec<f64>,
    xb: Vec<f64>,
    events: Vec<f64>,
}

struct Ctx<'a> {
    pts: &'a [[f64; 2]],
    chains: &'a [Chain],
    order: &'a [u32],
    clip: IRect,
    even_odd: bool,
    bands: u32,
    scale: f64,
}

/// Rasterises rows `y0..y1` (exactly that many rows come out).
fn rows_cov(cx: &Ctx, ws: &mut Scratch, y0: i32, y1: i32) -> Cov {
    let (pts, chains, clip) = (cx.pts, cx.chains, cx.clip);
    let mut out = Cov::new(y0);
    let w = clip.width() as usize;
    ws.acc.clear();
    ws.acc.resize(w + 3, 0.0);
    ws.touched.clear();
    ws.touched.resize((w + 3) / 64 + 1, 0);
    ws.active.clear();
    let top_of = |i: u32| pts[chains[i as usize].start as usize][1];
    // Chains that started above the first row and are still alive there.
    let y0f = y0 as f64;
    let mut next = cx.order.partition_point(|&i| top_of(i) < y0f);
    for &i in &cx.order[..next] {
        let c = &chains[i as usize];
        if pts[c.end as usize][1] > y0f {
            // Skip the points above this row.
            let seg = &pts[c.start as usize..c.end as usize];
            let k = seg.partition_point(|p| p[1] <= y0f);
            let cur = c.start + k.saturating_sub(1) as u32;
            ws.active.push(Active { chain: i, cur });
        }
    }
    let mut y = y0;
    while y < y1 {
        let yf = y as f64;
        while next < cx.order.len() {
            let i = cx.order[next];
            if top_of(i) < yf + 1.0 {
                ws.active.push(Active { chain: i, cur: chains[i as usize].start });
                next += 1;
            } else {
                break;
            }
        }
        ws.active.retain(|a| pts[chains[a.chain as usize].end as usize][1] > yf);
        if ws.active.is_empty() {
            let ny = if next >= cx.order.len() { y1 } else { (top_of(cx.order[next]).floor() as i32).clamp(y + 1, y1) };
            out.skip_rows(ny - y);
            y = ny;
            continue;
        }
        let na = ws.active.len();
        // Heights inside the row where a chain starts or ends: between two of them the set of
        // chains is constant and the sweep is exact (as long as they do not cross).
        ws.events.clear();
        for a in &ws.active {
            let c = &chains[a.chain as usize];
            let (top, bot) = (pts[c.start as usize][1], pts[c.end as usize][1]);
            if top > yf && top < yf + 1.0 {
                ws.events.push(top);
            }
            if bot > yf && bot < yf + 1.0 {
                ws.events.push(bot);
            }
        }
        ws.events.sort_unstable_by(f64::total_cmp);
        ws.events.dedup();
        let dense = na > FEW_STRIPS && ws.events.len() > MAX_HEIGHTS;
        // How often a band whose chains cross may be halved.
        let levels = if na <= 64 {
            3
        } else if na <= 4096 {
            2
        } else if na <= 65536 {
            1
        } else {
            0
        };
        if dense || cx.bands != 0 {
            let nb = if cx.bands != 0 {
                cx.bands
            } else if na <= 512 {
                32
            } else if na <= 2048 {
                16
            } else {
                8
            };
            let h = 1.0 / nb as f64;
            for sb in 0..nb {
                let ya = yf + sb as f64 * h;
                let yb = if sb + 1 == nb { yf + 1.0 } else { yf + (sb + 1) as f64 * h };
                band(cx, ws, ya, yb, 0, true);
            }
        } else if ws.events.is_empty() {
            band(cx, ws, yf, yf + 1.0, levels, false);
        } else {
            let ev = std::mem::take(&mut ws.events);
            let mut ya = yf;
            for &e in ev.iter().chain(std::iter::once(&(yf + 1.0))) {
                if e - ya > 1e-9 {
                    band(cx, ws, ya, e, levels, false);
                    ya = e;
                }
            }
            if yf + 1.0 > ya {
                band(cx, ws, ya, yf + 1.0, levels, false);
            }
            ws.events = ev;
        }
        // Turn the accumulated row into runs.
        let mut c = 0.0f64;
        let mut x = 0usize;
        for wi in 0..ws.touched.len() {
            let mut bitsw = ws.touched[wi];
            if bitsw == 0 {
                continue;
            }
            ws.touched[wi] = 0;
            while bitsw != 0 {
                let i = wi * 64 + bitsw.trailing_zeros() as usize;
                bitsw &= bitsw - 1;
                if i > x && x < w {
                    out.push_const(clip.x0 + x as i32, clip.x0 + i.min(w) as i32, c.clamp(0.0, 1.0) as f32);
                }
                c += ws.acc[i];
                ws.acc[i] = 0.0;
                if i < w {
                    out.push_value(clip.x0 + i as i32, c.clamp(0.0, 1.0) as f32);
                }
                x = i + 1;
            }
        }
        if x < w {
            out.push_const(clip.x0 + x as i32, clip.x1, c.clamp(0.0, 1.0) as f32);
        }
        out.end_row();
        y += 1;
    }
    out
}

/// Sweeps the band `ya..yb`. The chains that cross its middle are sorted there and the winding
/// number is tracked from left to right; the chains at which the fill rule flips bound the
/// filled region and the area to their right is accumulated analytically. Every chain counts
/// with the full height of the band (`renorm` stretches the ones that end inside it), so what
/// is added and what is taken away always balance, whatever the chains do inside the band.
fn band(cx: &Ctx, ws: &mut Scratch, ya: f64, yb: f64, levels: u32, renorm: bool) {
    let (pts, chains) = (cx.pts, cx.chains);
    let cx0 = cx.clip.x0 as f64;
    let wf = cx.clip.width() as f64;
    let ym = 0.5 * (ya + yb);
    let check = levels > 0 && yb - ya > 1e-6;
    if check {
        ws.xt.clear();
        ws.xt.resize(ws.active.len(), 0.0);
        ws.xb.clear();
        ws.xb.resize(ws.active.len(), 0.0);
    }
    ws.keys.clear();
    for (ai, a) in ws.active.iter_mut().enumerate() {
        let c = &chains[a.chain as usize];
        let (top, bot) = (pts[c.start as usize][1], pts[c.end as usize][1]);
        if top >= ym || bot <= ym {
            continue;
        }
        let mut cur = a.cur;
        while cur + 1 < c.end && pts[cur as usize + 1][1] <= ya {
            cur += 1;
        }
        a.cur = cur;
        let mut j = cur as usize;
        let last = c.end as usize;
        // Sort by the mean x inside the band: chains that do not cross come out in their true
        // order even when they coincide over part of the band (at its middle, say).
        let (t, b) = (ya.max(top), yb.min(bot));
        let x = if pts[j + 1][1] >= b {
            x_at(pts[j], pts[j + 1], 0.5 * (t + b))
        } else {
            let mut sum = 0.0;
            let mut xa = if pts[j][1] < t { x_at(pts[j], pts[j + 1], t) } else { pts[j][0] };
            let mut y = t;
            loop {
                let (p0, p1) = (pts[j], pts[j + 1]);
                if p1[1] >= b {
                    sum += (xa + x_at(p0, p1, b)) * (b - y);
                    break;
                }
                sum += (xa + p1[0]) * (p1[1] - y);
                xa = p1[0];
                y = p1[1];
                if j + 1 >= last {
                    break;
                }
                j += 1;
            }
            if b > t { 0.5 * sum / (b - t) } else { xa }
        } - cx0;
        let k = ((x.clamp(-1.0, wf + 1.0) + 1.0) * cx.scale) as u64;
        ws.keys.push((k << 32) | ai as u64);
        if check {
            let xt = if top >= ya { pts[c.start as usize][0] } else { x_at(pts[cur as usize], pts[cur as usize + 1], ya) };
            let xb = if bot <= yb {
                pts[last][0]
            } else {
                while j + 1 < last && pts[j + 1][1] < yb {
                    j += 1;
                }
                x_at(pts[j], pts[j + 1], yb)
            };
            ws.xt[ai] = (xt - cx0).clamp(-1.0, wf + 1.0);
            ws.xb[ai] = (xb - cx0).clamp(-1.0, wf + 1.0);
        }
    }
    sort_keys(&mut ws.keys, &mut ws.keys_tmp);
    if check {
        // Chains in the same order at both ends do not cross (a polyline can still wiggle).
        let eps = 2.0 / cx.scale;
        let (mut pt, mut pb) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        let mut crossing = false;
        for &k in &ws.keys {
            let ai = (k & 0xffff_ffff) as usize;
            let (t, b) = (ws.xt[ai], ws.xb[ai]);
            if t < pt - eps || b < pb - eps {
                crossing = true;
                break;
            }
            pt = pt.max(t);
            pb = pb.max(b);
        }
        if crossing {
            band(cx, ws, ya, ym, levels - 1, renorm);
            band(cx, ws, ym, yb, levels - 1, renorm);
            return;
        }
    }
    let mut wind = 0i32;
    for &k in &ws.keys {
        let a = &ws.active[(k & 0xffff_ffff) as usize];
        let c = &chains[a.chain as usize];
        let w2 = wind + c.dir;
        let (i0, i1) = if cx.even_odd { (wind & 1 != 0, w2 & 1 != 0) } else { (wind != 0, w2 != 0) };
        wind = w2;
        if i0 == i1 {
            continue;
        }
        let s = if i1 { 1.0 } else { -1.0 };
        let last = c.end as usize;
        if renorm {
            // A chain that starts or ends inside the band still counts with the whole height:
            // the missing part is taken as a vertical edge at that end.
            let (top, bot) = (pts[c.start as usize], pts[last]);
            if top[1] > ya {
                let x = top[0] - cx0;
                acc_line(&mut ws.acc, &mut ws.touched, wf, x, x, (top[1] - ya) * s);
            }
            if bot[1] < yb {
                let x = bot[0] - cx0;
                acc_line(&mut ws.acc, &mut ws.touched, wf, x, x, (yb - bot[1]) * s);
            }
        }
        let mut j = a.cur as usize;
        while j < last {
            let (p0, p1) = (pts[j], pts[j + 1]);
            if p0[1] >= yb {
                break;
            }
            if p1[1] > p0[1] && p1[1] > ya {
                let (mut x0, mut y0, mut x1, mut y1) = (p0[0], p0[1], p1[0], p1[1]);
                if y0 < ya {
                    x0 = x_at(p0, p1, ya);
                    y0 = ya;
                }
                if y1 > yb {
                    x1 = x_at(p0, p1, yb);
                    y1 = yb;
                }
                acc_line(&mut ws.acc, &mut ws.touched, wf, x0 - cx0, x1 - cx0, (y1 - y0) * s);
            }
            j += 1;
        }
    }
}

#[inline]
fn mark(touched: &mut [u64], a: usize, b: usize) {
    // Marks cells a..=b.
    if b - a < 8 {
        for i in a..=b {
            touched[i >> 6] |= 1u64 << (i & 63);
        }
        return;
    }
    let (wa, wb) = (a >> 6, b >> 6);
    let ma = !0u64 << (a & 63);
    let mb = !0u64 >> (63 - (b & 63));
    if wa == wb {
        touched[wa] |= ma & mb;
    } else {
        touched[wa] |= ma;
        for t in &mut touched[wa + 1..wb] {
            *t = !0;
        }
        touched[wb] |= mb;
    }
}

/// Accumulates the area to the right of a segment spanning `xa..xb`
/// (clip-relative) whose signed height is `sdy`.
#[inline]
fn acc_line(acc: &mut [f64], touched: &mut [u64], w: f64, xa: f64, xb: f64, sdy: f64) {
    let (x0, x1) = if xa <= xb { (xa, xb) } else { (xb, xa) };
    if x1 <= 0.0 {
        acc[0] += sdy;
        touched[0] |= 1;
        return;
    }
    if x0 >= w {
        return;
    }
    let (mut c0, mut c1, mut d) = (x0, x1, sdy);
    if x0 < 0.0 {
        let t = -x0 / (x1 - x0);
        acc[0] += sdy * t;
        touched[0] |= 1;
        d -= sdy * t;
        c0 = 0.0;
    }
    if x1 > w {
        let t = (x1 - w) / (x1 - x0);
        d -= sdy * t;
        c1 = w;
    }
    let i0 = c0 as usize;
    let i1 = c1 as usize;
    if i0 == i1 {
        let m = 0.5 * (c0 + c1) - i0 as f64;
        acc[i0] += d * (1.0 - m);
        acc[i0 + 1] += d * m;
        touched[i0 >> 6] |= 1u64 << (i0 & 63);
        touched[(i0 + 1) >> 6] |= 1u64 << ((i0 + 1) & 63);
        return;
    }
    let dydx = d / (c1 - c0);
    let a = (i0 + 1) as f64 - c0;
    let h0 = a * dydx;
    acc[i0] += h0 * a * 0.5;
    acc[i0 + 1] += h0 * (1.0 - a * 0.5);
    let half = dydx * 0.5;
    for i in i0 + 1..i1 {
        acc[i] += half;
        acc[i + 1] += half;
    }
    let b = c1 - i1 as f64;
    let h1 = b * dydx;
    acc[i1] += h1 * (1.0 - b * 0.5);
    acc[i1 + 1] += h1 * b * 0.5;
    mark(touched, i0, i1 + 1);
}

/// Sorts packed keys: insertion sort for short lists, pattern-defeating
/// quicksort for medium ones and a radix sort on the x part for long ones.
fn sort_keys(keys: &mut Vec<u64>, tmp: &mut Vec<u64>) {
    let n = keys.len();
    if n <= 24 {
        for i in 1..n {
            let k = keys[i];
            let mut j = i;
            while j > 0 && keys[j - 1] > k {
                keys[j] = keys[j - 1];
                j -= 1;
            }
            keys[j] = k;
        }
        return;
    }
    if n < 2048 {
        keys.sort_unstable();
        return;
    }
    // LSD radix on bits 32..64, 11 bits per pass. Ties keep insertion order.
    let mut hist = [[0u32; 2048]; 3];
    for &k in keys.iter() {
        let v = (k >> 32) as usize;
        hist[0][v & 2047] += 1;
        hist[1][(v >> 11) & 2047] += 1;
        hist[2][(v >> 22) & 2047] += 1;
    }
    tmp.clear();
    tmp.resize(n, 0);
    let mut src_is_keys = true;
    for pass in 0..3 {
        let h = &mut hist[pass];
        if h.iter().any(|&c| c as usize == n) {
            continue;
        }
        let mut sum = 0u32;
        for c in h.iter_mut() {
            let v = *c;
            *c = sum;
            sum += v;
        }
        let sh = 32 + 11 * pass as u32;
        let (src, dst): (&[u64], &mut [u64]) = if src_is_keys { (&keys[..], &mut tmp[..]) } else { (&tmp[..], &mut keys[..]) };
        for &k in src {
            let d = ((k >> sh) & 2047) as usize;
            dst[h[d] as usize] = k;
            h[d] += 1;
        }
        src_is_keys = !src_is_keys;
    }
    if !src_is_keys {
        std::mem::swap(keys, tmp);
    }
}

/// Flattens the path, transformed by `m`, into `r` for filling.
pub fn fill_into(path: &Path, m: &Matrix, r: &mut Raster) {
    let clip = r.clip;
    let guard = Rect::new(clip.x0 as f64 - 1.0, clip.y0 as f64 - 1.0, clip.x1 as f64 + 1.0, clip.y1 as f64 + 1.0);
    let mut i = 0;
    let mut cur = Point::new(0.0, 0.0);
    for v in &path.verbs {
        match v {
            Verb::Move => {
                cur = m.apply(path.pts[i].x, path.pts[i].y);
                r.move_to(cur.x, cur.y);
                i += 1;
            }
            Verb::Line => {
                cur = m.apply(path.pts[i].x, path.pts[i].y);
                r.line_to(cur.x, cur.y);
                i += 1;
            }
            Verb::Quad => {
                let a = m.apply(path.pts[i].x, path.pts[i].y);
                let b = m.apply(path.pts[i + 1].x, path.pts[i + 1].y);
                flatten_quad(cur, a, b, &guard, TOLERANCE, &mut |x, y| r.line_to(x, y));
                cur = b;
                i += 2;
            }
            Verb::Cubic => {
                let a = m.apply(path.pts[i].x, path.pts[i].y);
                let b = m.apply(path.pts[i + 1].x, path.pts[i + 1].y);
                let c = m.apply(path.pts[i + 2].x, path.pts[i + 2].y);
                flatten_cubic(cur, a, b, c, &guard, TOLERANCE, &mut |x, y| r.line_to(x, y));
                cur = c;
                i += 3;
            }
            Verb::Close => r.close(),
        }
    }
    r.close();
}

const MAX_SEGMENTS: f64 = 4096.0;

/// True when the box of the given points lies entirely on one side of
/// `guard`, so only the end points matter for filling.
#[inline]
fn outside(guard: &Rect, pts: &[Point]) -> bool {
    let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for p in pts {
        x0 = x0.min(p.x);
        x1 = x1.max(p.x);
        y0 = y0.min(p.y);
        y1 = y1.max(p.y);
    }
    x1 < guard.x0 || x0 > guard.x1 || y1 < guard.y0 || y0 > guard.y1
}

/// Emits the points of a quadratic curve after `p0` (the end point included).
pub fn flatten_quad(p0: Point, p1: Point, p2: Point, guard: &Rect, tol: f64, out: &mut dyn FnMut(f64, f64)) {
    let dd = (p0.x - 2.0 * p1.x + p2.x).hypot(p0.y - 2.0 * p1.y + p2.y);
    if !dd.is_finite() || outside(guard, &[p0, p1, p2]) {
        return out(p2.x, p2.y);
    }
    let n = (0.25 * dd / tol).sqrt().ceil().clamp(1.0, MAX_SEGMENTS) as usize;
    for k in 1..n {
        let t = k as f64 / n as f64;
        let u = 1.0 - t;
        out(u * u * p0.x + 2.0 * u * t * p1.x + t * t * p2.x, u * u * p0.y + 2.0 * u * t * p1.y + t * t * p2.y);
    }
    out(p2.x, p2.y);
}

/// Emits the points of a cubic curve after `p0` (the end point included).
pub fn flatten_cubic(p0: Point, p1: Point, p2: Point, p3: Point, guard: &Rect, tol: f64, out: &mut dyn FnMut(f64, f64)) {
    let d1 = (p0.x - 2.0 * p1.x + p2.x).hypot(p0.y - 2.0 * p1.y + p2.y);
    let d2 = (p1.x - 2.0 * p2.x + p3.x).hypot(p1.y - 2.0 * p2.y + p3.y);
    let dd = d1.max(d2);
    if !dd.is_finite() || outside(guard, &[p0, p1, p2, p3]) {
        return out(p3.x, p3.y);
    }
    let n = (0.75 * dd / tol).sqrt().ceil().clamp(1.0, MAX_SEGMENTS) as usize;
    if n > 1 {
        // Forward differencing would drift; evaluate directly.
        for k in 1..n {
            let t = k as f64 / n as f64;
            let u = 1.0 - t;
            let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            out(a * p0.x + b * p1.x + c * p2.x + d * p3.x, a * p0.y + b * p1.y + c * p2.y + d * p3.y);
        }
    }
    out(p3.x, p3.y);
}
