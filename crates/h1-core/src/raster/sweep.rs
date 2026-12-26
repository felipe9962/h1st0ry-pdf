//! The scanline sweep: from the chains of an outline to coverage, one pixel row at a time.
//!
//! First every live chain is cut to the row ([`Cut`]). Most rows of most shapes are then painted
//! directly: with the chains in order of x, each of them either lies wholly to the right of the
//! ones before it or can be shown not to cross them, and the exact area follows from one pass
//! ([`direct`]). Everything else goes through [`bands`], which sorts the chains in horizontal bands.

use super::area::{greater, lesser};
use super::bands::{DenseScratch, Heights, MAX_HEIGHTS, SSAA_CHUNK_ROWS, SSAA_HUGE_SHAPE, SSAA_MAX_W, SSAA_MIN_CHAINS, Strip, bands, lines_for, ssaa_chunk};
use super::direct::{direct, glide, sort_cuts};
use crate::cov::Cov;
use crate::geom::IRect;
use crate::sys::give_up;

/// A y-monotone piece of the outline.
#[derive(Clone, Copy)]
pub(super) struct Chain {
    /// y of the first and last points.
    pub top: f64,
    pub bot: f64,
    /// First point; points are stored with y ascending.
    pub start: u32,
    /// Last point (inclusive).
    pub end: u32,
    /// The outline runs upwards (y decreasing) along this chain.
    pub up: bool,
}

/// Chains per entry of [`Ctx::reach`].
pub(super) const REACH: usize = 64;

/// A shape of more chains than this asks whether time is out before its rows are begun, and any
/// shape after so many chains crossed by its rows between them: often enough for a page to end
/// about when it should, and seldom enough to cost nothing.
const ASK_CHAINS: usize = 1024;
const ASK_TOIL: usize = 1 << 14;

/// An outline ready to be swept.
pub(super) struct Ctx<'a> {
    pub pts: &'a [[f64; 2]],
    /// Sorted by `top`.
    pub chains: &'a [Chain],
    /// Lowest `bot` of every [`REACH`] consecutive chains.
    pub reach: &'a [f64],
    pub clip: IRect,
    pub even_odd: bool,
    pub bands: u32,
    /// Units of the sort key per pixel.
    pub scale: f64,
}

impl Ctx<'_> {
    /// The bits of a winding number that make a point belong to the shape.
    #[inline(always)]
    pub(super) fn mask(&self) -> i32 {
        if self.even_odd { 1 } else { -1 }
    }

    #[inline(always)]
    pub(super) fn inside(&self, wind: i32) -> bool {
        wind & self.mask() != 0
    }
}

/// A chain that crosses the current row.
#[derive(Clone, Copy)]
pub(super) struct Live {
    /// Ends of the current segment, the first one reaching below the top of the row.
    pub p: [f64; 2],
    pub q: [f64; 2],
    /// Its dx/dy.
    pub slope: f64,
    /// x at the top of the row or where the chain starts inside it.
    pub x: f64,
    pub bot: f64,
    /// Index of the point `q`.
    pub at: u32,
    /// Position in [`Ctx::chains`] times two, plus one for a chain that runs upwards.
    pub id: u32,
}

/// The part of a chain inside the current row.
#[derive(Clone, Copy)]
pub(super) struct Cut {
    pub t: f64,
    pub b: f64,
    /// x at `t` and `b`.
    pub xt: f64,
    pub xb: f64,
    /// dx/dy of a straight cut.
    pub slope: f64,
    /// Horizontal extent and mean x.
    pub lo: f64,
    pub hi: f64,
    pub mean: f64,
    /// Points of the outline from the last one at or above the row to the first at or below it.
    pub p0: u32,
    pub p1: u32,
    pub id: u32,
}

impl Cut {
    /// Its vertices strictly inside the row.
    #[inline(always)]
    pub(super) fn inner<'a>(&self, pts: &'a [[f64; 2]]) -> &'a [[f64; 2]] {
        &pts[self.p0 as usize + 1..self.p1 as usize]
    }

    #[inline(always)]
    pub(super) fn straight(&self) -> bool {
        self.p1 == self.p0 + 1
    }

    #[inline(always)]
    pub(super) fn dir(&self) -> i32 {
        1 - 2 * (self.id & 1) as i32
    }
}

/// Scratch space of one thread.
#[derive(Default)]
pub struct Scratch {
    /// Changes of coverage from each pixel to the next in the current row; zero between rows.
    pub(super) acc: Vec<f64>,
    /// One bit per cell of `acc` that may not be zero.
    pub(super) touched: Vec<u64>,
    /// Set while a sweep runs: a panic may leave `acc` dirty.
    dirty: bool,
    pub(super) live: Vec<Live>,
    pub(super) live_tmp: Vec<Live>,
    pub(super) cuts: Vec<Cut>,
    /// The cuts from left to right.
    pub(super) order: Vec<u32>,
    pub(super) strips: Vec<Strip>,
    /// The strips again, those of each group together and in their order.
    pub(super) part: Vec<Strip>,
    /// Where every strip starts in the row and its position, from left to right.
    pub(super) isles: Vec<u64>,
    /// Left and right ends of every strip in the row.
    pub(super) spans: Vec<[f64; 2]>,
    /// How far left the chains from each one on reach, in the order they are being taken.
    pub(super) lows: Vec<f64>,
    /// The group of every strip.
    pub(super) group_of: Vec<u32>,
    /// Where the strips of every group end in `part`.
    pub(super) bounds: Vec<u32>,
    /// What the chains of the group being gathered add to the winding number, by the height
    /// inside the row from which they do.
    pub(super) steps: Vec<(f64, i32)>,
    /// Left and right ends of every strip of the group in the band being cut again.
    pub(super) hull: Vec<[f64; 2]>,
    /// Points of the strips.
    pub(super) verts: Vec<[f64; 2]>,
    pub(super) keys: Vec<u64>,
    pub(super) keys_tmp: Vec<u64>,
    /// x of every strip at the top and bottom of the current band (crossing test).
    pub(super) xt: Vec<f64>,
    pub(super) xb: Vec<f64>,
    pub(super) dense: DenseScratch,
    /// The rows of a shape of letters being added up, one after another: what every pixel of each
    /// has more than the one before it. Zero between calls.
    pub(super) sheet: Vec<f64>,
    /// One bit per cell of `sheet` that may not be zero.
    pub(super) marks: Vec<u64>,
    /// Set while letters are added up: a panic may leave `sheet` dirty.
    pub(super) sheet_dirty: bool,
    /// The mask under construction.
    pub(super) out: Cov,
}

impl Scratch {
    /// The finished mask. The buffer stays unless it is large.
    pub(super) fn take(&mut self) -> Cov {
        if self.out.bytes() < 1 << 18 { self.out.clone() } else { std::mem::take(&mut self.out) }
    }
}

/// Rows with more chains than this stop trying the direct route for a while when it fails.
pub(super) const FEW: usize = 24;

/// dx/dy of a segment. It only matters for segments that reach from one pixel row into another,
/// for which it cannot overflow unless their height is absurdly small.
#[inline(always)]
pub(super) fn slope(p: [f64; 2], q: [f64; 2]) -> f64 {
    let s = (q[0] - p[0]) / (q[1] - p[1]);
    if s.abs() < f64::INFINITY { s } else { 0.0 }
}

impl Live {
    /// Chain `i` at height `y`, or at its start if that is lower.
    #[inline]
    fn enter(cx: &Ctx, i: usize, y: f64) -> Live {
        let c = &cx.chains[i];
        let mut at = c.start as usize + 1;
        if c.top < y {
            at += cx.pts[at..c.end as usize].partition_point(|p| p[1] <= y);
        }
        let (p, q) = (cx.pts[at - 1], cx.pts[at]);
        let mut l = Live { p, q, slope: slope(p, q), x: 0.0, bot: c.bot, at: at as u32, id: (i as u32) << 1 | c.up as u32 };
        l.x = l.top_x(y);
        l
    }

    /// x at height `y`, or at the start of the segment if that is lower.
    #[inline(always)]
    fn top_x(&self, y: f64) -> f64 {
        if self.p[1] >= y { self.p[0] } else { self.p[0] + (y - self.p[1]) * self.slope }
    }

    /// Moves on to the next segment.
    #[inline(always)]
    fn advance(&mut self, pts: &[[f64; 2]]) {
        self.at += 1;
        self.p = self.q;
        self.q = pts[self.at as usize];
    }
}

/// Cuts every live chain to the row `y..y + 1` and moves it on to the next one. Returns how many
/// chains start or end inside the row.
fn cut_row(cx: &Ctx, ws: &mut Scratch, y: f64) -> u32 {
    let yn = y + 1.0;
    let mut events = 0;
    ws.cuts.clear();
    for l in &mut ws.live {
        let t = greater(l.p[1], y);
        events += (t > y) as u32;
        let mut s = Cut { t, b: yn, xt: l.x, xb: 0.0, slope: l.slope, lo: l.x, hi: l.x, mean: 0.0, p0: l.at - 1, p1: l.at, id: l.id };
        let mut v = [l.x, t];
        let mut sum = 0.0;
        let mut to = |q: [f64; 2]| {
            sum += (v[0] + q[0]) * (q[1] - v[1]);
            s.lo = lesser(s.lo, q[0]);
            s.hi = greater(s.hi, q[0]);
            v = q;
        };
        // Every turn takes a segment that ends inside the row.
        loop {
            if l.q[1] > yn {
                l.x = l.p[0] + (yn - l.p[1]) * l.slope;
                to([l.x, yn]);
                s.p1 = l.at;
                break;
            }
            to(l.q);
            s.p1 = l.at;
            if l.q[1] >= l.bot {
                events += (l.q[1] < yn) as u32;
                break;
            }
            let bottom = l.q[1] == yn;
            l.advance(cx.pts);
            if bottom {
                // Horizontal stretches along the bottom of the row belong to neither row.
                while l.q[1] <= yn {
                    l.advance(cx.pts);
                }
                l.x = l.p[0];
            }
            if l.q[1] > yn {
                l.slope = slope(l.p, l.q);
                if bottom {
                    break;
                }
            }
        }
        [s.xb, s.b] = v;
        let h = s.b - s.t;
        s.mean = if h == 1.0 { 0.5 * sum } else { 0.5 * sum / h };
        ws.cuts.push(s);
    }
    events
}

/// Whether the chains of the row start and end at few enough heights for it to be cut at each of
/// them, which is what [`bands`] goes by.
fn few_heights(cx: &Ctx, cuts: &[Cut], y: f64) -> bool {
    let yn = y + 1.0;
    let mut heights = Heights::new(cuts.len());
    cuts.iter().all(|c| heights.add(c.t, y, yn) && heights.add(cx.chains[c.id as usize >> 1].bot, y, yn))
}

/// Collects the points of the row for [`bands`] from the cuts.
fn strips_of_cuts(cx: &Ctx, ws: &mut Scratch, y: f64) {
    ws.strips.clear();
    ws.verts.clear();
    for c in &ws.cuts {
        let v0 = ws.verts.len() as u32;
        ws.verts.extend_from_slice(&cx.pts[c.p0 as usize..=c.p1 as usize]);
        let (top, bot) = (if c.t > y { c.t } else { f64::NEG_INFINITY }, cx.chains[c.id as usize >> 1].bot);
        ws.strips.push(Strip { top, bot, v0, v1: ws.verts.len() as u32, id: c.id });
    }
}

/// Collects the points of the row for [`bands`] and moves every live chain on to the next row,
/// without working out the `slope` and `x` there.
fn strips_of_live(cx: &Ctx, ws: &mut Scratch, y: f64) {
    let yn = y + 1.0;
    ws.strips.clear();
    ws.verts.clear();
    for l in &mut ws.live {
        let v0 = ws.verts.len() as u32;
        let top = if l.p[1] > y { l.p[1] } else { f64::NEG_INFINITY };
        ws.verts.extend([l.p, l.q]);
        if l.q[1] <= yn {
            while l.q[1] < yn && l.q[1] < l.bot {
                l.advance(cx.pts);
                ws.verts.push(l.q);
            }
            while l.q[1] <= yn && l.q[1] < l.bot {
                l.advance(cx.pts);
            }
        }
        ws.strips.push(Strip { top, bot: l.bot, v0, v1: ws.verts.len() as u32, id: l.id });
    }
}

/// How many rows from `y` on, short of `y1`, nothing crosses but vertical lines that go through
/// all of them: every one of those rows is the same as the first. Nothing if they are not two at
/// least.
pub(super) fn upright(cx: &Ctx, y: i32, y1: i32) -> i32 {
    let yf = y as f64;
    let mut end = y1;
    // The run of a chain alive at the top of the row, down to where it turns or ends.
    let run = |c: &Chain| -> Option<f64> {
        let (start, last) = (c.start as usize, c.end as usize);
        let at = start + 1 + cx.pts[start + 1..last].partition_point(|p| p[1] <= yf);
        let x = cx.pts[at - 1][0];
        let mut to = at;
        if cx.pts[to][0] != x {
            return None;
        }
        while to < last && cx.pts[to + 1][0] == x {
            to += 1;
        }
        Some(cx.pts[to][1])
    };
    let next = cx.chains.partition_point(|c| c.top < yf);
    for (i, block) in cx.chains[..next].chunks(REACH).enumerate() {
        if cx.reach.get(i).is_none_or(|&r| r > yf) {
            for c in block.iter().filter(|c| c.bot > yf) {
                // One that starts in the row is among them where they are in order of rows alone.
                let low = if c.top > yf { c.top } else { run(c).unwrap_or(yf) };
                end = end.min(low.floor() as i32);
                if end < y + 2 {
                    return 0;
                }
            }
        }
    }
    for c in &cx.chains[next..] {
        if c.top >= end as f64 {
            break;
        }
        if c.bot <= yf {
            continue;
        }
        let low = if c.top > yf { c.top } else { run(c).unwrap_or(yf) };
        end = end.min(low.floor() as i32);
        if end < y + 2 {
            return 0;
        }
    }
    end - y
}

/// Sample lines to a pixel row for the rows `y0..y1` of a shape with very many chains, by the
/// chains that run through each of their pixels.
fn lines(cx: &Ctx, y0: i32, y1: i32) -> usize {
    let (a, b) = (y0 as f64, y1 as f64);
    // Rows of pixels that the chains cross, between them all.
    let mut crossed = 0.0;
    for (i, block) in cx.chains.chunks(REACH).enumerate() {
        if block[0].top >= b {
            break;
        }
        if cx.reach.get(i).is_some_and(|&r| r <= a) {
            continue;
        }
        for c in block {
            let run = lesser(c.bot, b) - greater(c.top, a);
            if run > 0.0 {
                crossed += run;
            }
        }
    }
    let width = cx.clip.width().max(1) as usize;
    lines_for(crossed / ((b - a) * width as f64), width)
}

/// Rows `y0..y1` of a shape with very many chains, a few at a time, into `ws.out`.
fn chunks(cx: &Ctx, ws: &mut Scratch, y0: i32, y1: i32) {
    // Chunks that go without asking whether their rows are all the same, and how many the next
    // time they are not adds.
    let (mut wait, mut pause) = (0u32, 1u32);
    let mut y = y0;
    while y < y1 {
        // Out of time: the rest is left bare.
        if give_up() {
            ws.out.skip_rows(y1 - y);
            return;
        }
        if wait == 0 {
            let same = upright(cx, y, y1);
            if same >= 2 {
                ssaa_chunk(cx, ws, y, y + 1, lines(cx, y, y + 1));
                ws.out.repeat_row(same - 1);
                y += same;
                pause = 1;
                continue;
            }
            wait = pause;
            pause = (2 * pause).min(32);
        }
        wait -= 1;
        let end = (y + SSAA_CHUNK_ROWS as i32).min(y1);
        ssaa_chunk(cx, ws, y, end, lines(cx, y, end));
        y = end;
    }
}

/// Rasterises rows `y0..y1` into `ws.out` (exactly that many rows come out).
pub(super) fn rows(cx: &Ctx, ws: &mut Scratch, y0: i32, y1: i32) {
    let chains = cx.chains;
    let w = cx.clip.width() as usize;
    if ws.dirty {
        ws.acc.clear();
        ws.touched.clear();
    }
    ws.dirty = true;
    if ws.acc.len() < w + 3 {
        ws.acc.resize(w + 3, 0.0);
        ws.touched.resize((w + 3) / 64 + 1, 0);
    }
    ws.out.restart(y0);
    // A shape may take longer alone than there is for the page: the time is asked every so much
    // work, and once it is out the rows that are left are left bare.
    if chains.len() > ASK_CHAINS && give_up() {
        ws.out.skip_rows(y1 - y0);
        ws.dirty = false;
        return;
    }
    let mut toil = 0usize;
    if cx.bands == 0 && w <= SSAA_MAX_W && chains.len() > SSAA_HUGE_SHAPE {
        chunks(cx, ws, y0, y1);
        ws.dirty = false;
        return;
    }
    // Chains that started above the first row and are still alive there.
    let y0f = y0 as f64;
    let mut next = chains.partition_point(|c| c.top < y0f);
    if cx.bands == 0 && w <= SSAA_MAX_W && chains.len() > SSAA_MIN_CHAINS {
        let mut alive = 0usize;
        for (i, block) in chains[..next].chunks(REACH).enumerate() {
            if cx.reach.get(i).is_none_or(|&r| r > y0f) {
                alive += block.iter().filter(|c| c.bot > y0f).count();
                if alive > SSAA_MIN_CHAINS {
                    chunks(cx, ws, y0, y1);
                    ws.dirty = false;
                    return;
                }
            }
        }
    }
    ws.live.clear();
    for (i, block) in chains[..next].chunks(REACH).enumerate() {
        if cx.reach.get(i).is_none_or(|&r| r > y0f) {
            let alive = block.iter().zip(i * REACH..).filter(|(c, _)| c.bot > y0f);
            ws.live.extend(alive.map(|(_, k)| Live::enter(cx, k, y0f)));
        }
    }
    // Where the first of the live chains ends.
    let mut low = ws.live.iter().fold(f64::INFINITY, |m, l| lesser(m, l.bot));
    // Whether the live chains are out of their original order, and whether they lack `slope` and `x`.
    let (mut moved, mut stale) = (false, false);
    // Rows that go without trying the direct routes, and how many the next failure adds.
    let (mut wait, mut pause) = (0u32, 1u32);
    let mut y = y0;
    while y < y1 {
        let (yf, yn) = (y as f64, (y + 1) as f64);
        let entered = next;
        while next < chains.len() && chains[next].top < yn {
            let l = Live::enter(cx, next, yf);
            low = lesser(low, l.bot);
            ws.live.push(l);
            next += 1;
        }
        if cx.bands == 0 && w <= SSAA_MAX_W && ws.live.len() > SSAA_MIN_CHAINS {
            chunks(cx, ws, y, y1);
            ws.dirty = false;
            return;
        }
        if ws.live.is_empty() {
            let ny = chains.get(next).map_or(y1, |c| (c.top.floor() as i32).clamp(y + 1, y1));
            ws.out.skip_rows(ny - y);
            y = ny;
            continue;
        }
        toil += ws.live.len();
        if toil >= ASK_TOIL {
            toil = 0;
            if give_up() {
                ws.out.skip_rows(y1 - y);
                ws.dirty = false;
                return;
            }
        }
        let few = ws.live.len() <= FEW;
        if cx.bands == 0 && (few || wait == 0) {
            if stale {
                for l in &mut ws.live {
                    l.slope = slope(l.p, l.q);
                    l.x = l.top_x(yf);
                }
                stale = false;
            }
            let mark = ws.out.mark();
            if low > yn && next == entered {
                // Nothing but the chains of the last row, which left them in order.
                if let Some(same) = glide(cx, ws, yf) {
                    ws.out.end_row();
                    y += 1;
                    pause = 1;
                    if same > yn + 1.0 {
                        // Nothing but vertical lines: the rows down to the next vertex are the same.
                        let mut end = y1.min((same.ceil() - 1.0) as i32);
                        if let Some(c) = chains.get(next) {
                            end = end.min(c.top.floor() as i32);
                        }
                        ws.out.repeat_row(end - y);
                        y = end.max(y);
                    }
                    continue;
                }
                ws.out.rewind(mark);
            }
            let events = cut_row(cx, ws, yf);
            let mut done = false;
            // Only rows that the bands would paint exactly as well: which way a row goes must not
            // show.
            if events as usize <= MAX_HEIGHTS || few_heights(cx, &ws.cuts, yf) {
                let sorted = sort_cuts(ws);
                done = direct(cx, ws, yf);
                if !done {
                    ws.out.rewind(mark);
                }
                if !sorted && (done || few) {
                    // Start from this order in the next row.
                    ws.live_tmp.clear();
                    ws.live_tmp.extend(ws.order.iter().map(|&i| ws.live[i as usize]));
                    std::mem::swap(&mut ws.live, &mut ws.live_tmp);
                    moved = true;
                }
            }
            if done || few {
                pause = 1;
            } else {
                wait = pause;
                pause = (2 * pause).min(32);
            }
            if !done {
                if moved {
                    // Ties are broken by the original order.
                    ws.cuts.sort_unstable_by_key(|c| c.id);
                }
                strips_of_cuts(cx, ws, yf);
                bands(cx, ws, yf);
            }
        } else {
            wait = wait.saturating_sub(1);
            if moved {
                ws.live.sort_unstable_by_key(|l| l.id);
                moved = false;
            }
            strips_of_live(cx, ws, yf);
            stale = true;
            bands(cx, ws, yf);
        }
        ws.out.end_row();
        y += 1;
        if low <= yn {
            low = f64::INFINITY;
            ws.live.retain(|l| {
                let stays = l.bot > yn;
                low = if stays { lesser(low, l.bot) } else { low };
                stays
            });
        }
    }
    ws.dirty = false;
}
