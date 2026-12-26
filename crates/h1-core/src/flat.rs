//! Outlines as polygons that are known not to go twice over any place.
//!
//! The sweep of [`crate::raster`] gives the exact area of any outline, also of one that crosses
//! itself or covers the same place twice, and pays for it at every row: chains to cut, to put in
//! order and to tell apart. An outline that goes once around everything it holds needs none of
//! that: the area each of its edges leaves to its right, added up pixel by pixel, is the answer
//! already. Whether an outline is such a one does not depend on where it is drawn, how large or
//! which way up, so it is found out once, on the polygon that stands for it, and kept with the
//! path. That same polygon, taken to the device, is what gets filled every time after: what was
//! shown of it holds for what is painted.

use std::sync::{Arc, OnceLock};

use crate::geom::{Point, Rect};
use crate::path::{Path, TOLERANCE, Verb, flatten_cubic, flatten_quad};

/// How many polygons a path may have, each finer than the one before.
pub(crate) const LEVELS: usize = 9;

/// The largest scale, in device pixels to a unit of the path, that the polygon of each level is
/// fine enough for: there it keeps within [`TOLERANCE`] of the curves, as the outlines that are
/// cut for the device do.
pub(crate) const SCALES: [f64; LEVELS] = [6.0, 12.0, 24.0, 48.0, 96.0, 192.0, 384.0, 768.0, 1536.0];

/// Into how many slabs, one above another and all as high, the box of a polygon is cut to tell how
/// far left and right it reaches in each (see [`apart`]).
pub(crate) const SLABS: usize = 32;

/// A polygon of more points than this is not worth keeping: letters have far fewer.
const MAX_POINTS: usize = 2048;

/// A stretch of the polygon along which y only grows.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Piece {
    /// Its points in [`Flat::pts`]: `start..end`, two at least.
    pub start: u32,
    pub end: u32,
    /// 1 when the outline runs along it the way its points are kept (y growing), -1 when it runs
    /// the other way.
    pub dir: i8,
}

/// The polygon of a path, in the units of the path, and what was found out about it.
#[derive(Debug)]
pub(crate) struct Flat {
    /// The points of every piece, from its least y to its greatest. Stretches along which y does
    /// not change are left out: they have nothing to their right or everything, and no area.
    pub pts: Vec<[f32; 2]>,
    pub pieces: Vec<Piece>,
    /// The stretches along which y does not change, each from the end the outline comes to
    /// first. Turned, they are edges like the others.
    pub level: Vec<[[f32; 2]; 2]>,
    /// A box that holds the points: x0, y0, x1, y1.
    pub bounds: [f32; 4],
    /// The least and the greatest x of the polygon in every slab of its box, from the least y on;
    /// the least above the greatest where it has nothing.
    pub reach: [[f32; 2]; SLABS],
    /// The number of times the outline goes around what it holds, the same everywhere inside it:
    /// 1 or -1, taking y to grow downwards. Outside it is 0.
    pub turn: i8,
}

/// The polygons of a path, each made the first time it is asked for. A path that is never asked
/// carries one empty word for them.
#[derive(Default)]
pub(crate) struct Flats(OnceLock<Box<Kept>>);

struct Kept {
    levels: [OnceLock<Option<Arc<Flat>>>; LEVELS],
    /// How many verbs and points the path had when the first was asked for.
    sizes: (usize, usize),
}

impl Clone for Flats {
    /// A copy of a path is there to be changed: it starts with none.
    fn clone(&self) -> Flats {
        Flats::default()
    }
}

impl std::fmt::Debug for Flats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Flats")
    }
}

impl Flats {
    /// The polygon of `path` at `level`, or `None` when the path has none there: it goes twice over
    /// some place, has too many points or points that are no numbers, or holds nothing.
    pub(crate) fn get(&self, path: &Path, level: usize) -> Option<&Arc<Flat>> {
        let sizes = (path.verbs.len(), path.pts.len());
        let kept = self.0.get_or_init(|| Box::new(Kept { levels: Default::default(), sizes }));
        // A path that has grown or shrunk since is no longer the one that was looked at.
        if kept.sizes != sizes {
            return None;
        }
        kept.levels[level].get_or_init(|| Flat::of(path, TOLERANCE / SCALES[level]).map(Arc::new)).as_ref()
    }

    /// Whether none has been asked for yet.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.get().is_none()
    }
}

/// The level whose polygon is fine enough to be drawn at `scale`, if any is.
pub(crate) fn level(scale: f64) -> Option<usize> {
    SCALES.iter().position(|&s| scale <= s)
}

impl Flat {
    /// The polygon that keeps within `tol` of `path`, if it goes once around everything it holds.
    fn of(path: &Path, tol: f64) -> Option<Flat> {
        let (ring, ends) = polygon(path, tol)?;
        let (pts, pieces, level) = pieces(&ring, &ends);
        if pieces.is_empty() {
            return None;
        }
        let turn = turn(&pts, &pieces)?;
        let mut b = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
        for p in pts.iter().chain(level.iter().flatten()) {
            b = [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])];
        }
        let reach = reach(&pts, &pieces, b[1] as f64, b[3] as f64);
        Some(Flat { pts, pieces, level, bounds: b, reach, turn })
    }
}

/// How far left and right the pieces reach in every slab between `y0` and `y1`.
fn reach(pts: &[[f32; 2]], pieces: &[Piece], y0: f64, y1: f64) -> [[f32; 2]; SLABS] {
    let mut out = [[f64::INFINITY, f64::NEG_INFINITY]; SLABS];
    let h = (y1 - y0) / SLABS as f64;
    for c in pieces {
        for w in pts[c.start as usize..c.end as usize].windows(2) {
            let (p, q) = ([w[0][0] as f64, w[0][1] as f64], [w[1][0] as f64, w[1][1] as f64]);
            let slab = |y: f64| (((y - y0) / h) as usize).min(SLABS - 1);
            // One more each way: where a slab ends is worked out here as it is in `apart`.
            for s in slab(p[1]).saturating_sub(1)..=(slab(q[1]) + 1).min(SLABS - 1) {
                // The first and the last take what rounding leaves beyond them.
                let top = if s == 0 { f64::NEG_INFINITY } else { y0 + s as f64 * h };
                let bot = if s == SLABS - 1 { f64::INFINITY } else { y0 + (s + 1) as f64 * h };
                let (a, b) = (p[1].max(top), q[1].min(bot));
                if a >= b {
                    continue;
                }
                let at = |y: f64| if y == p[1] { p[0] } else if y == q[1] { q[0] } else { p[0] + (y - p[1]) * (q[0] - p[0]) / (q[1] - p[1]) };
                let (xa, xb) = (at(a), at(b));
                out[s] = [out[s][0].min(xa).min(xb), out[s][1].max(xa).max(xb)];
            }
        }
    }
    // Rounded outwards.
    out.map(|[lo, hi]| {
        let (l, g) = (lo as f32, hi as f32);
        [if (l as f64) > lo { l.next_down() } else { l }, if (g as f64) < hi { g.next_up() } else { g }]
    })
}

/// Whether `a` and `b`, moved by `(tx, ty)`, are known to have nothing in common: wherever a slab
/// of one is level with a slab of the other, one ends before the other begins.
pub(crate) fn apart(a: &Flat, b: &Flat, tx: f64, ty: f64) -> bool {
    let (a0, b0) = (a.bounds[1] as f64, b.bounds[1] as f64 + ty);
    let (ha, hb) = ((a.bounds[3] as f64 - a.bounds[1] as f64) / SLABS as f64, (b.bounds[3] as f64 - b.bounds[1] as f64) / SLABS as f64);
    let (mut s, mut t) = (0, 0);
    while s < SLABS && t < SLABS {
        let (sa, ea) = (a0 + s as f64 * ha, a0 + (s + 1) as f64 * ha);
        let (sb, eb) = (b0 + t as f64 * hb, b0 + (t + 1) as f64 * hb);
        if sa < eb && sb < ea {
            let (ra, rb) = (a.reach[s], b.reach[t]);
            if !(ra[1] as f64 <= rb[0] as f64 + tx || rb[1] as f64 + tx <= ra[0] as f64) {
                return false;
            }
        }
        if ea < eb {
            s += 1;
        } else {
            t += 1;
        }
    }
    true
}

/// The contours of `path` as closed polygons: their points one after another, the first of each
/// again at its end, and where each one ends. `None` when there are too many or some is no number.
fn polygon(path: &Path, tol: f64) -> Option<(Vec<[f32; 2]>, Vec<u32>)> {
    let mut pts: Vec<[f32; 2]> = Vec::with_capacity(path.pts.len() * 3);
    let mut ends: Vec<u32> = Vec::new();
    // Where the contour being gathered begins.
    let mut from = 0;
    fn add(pts: &mut Vec<[f32; 2]>, from: usize, x: f64, y: f64) {
        let p = [x as f32, y as f32];
        if pts.len() == from || pts[pts.len() - 1] != p {
            pts.push(p);
        }
    }
    fn close(pts: &mut Vec<[f32; 2]>, ends: &mut Vec<u32>, from: &mut usize) {
        if pts.len() > *from {
            let first = pts[*from];
            if pts[pts.len() - 1] != first {
                pts.push(first);
            }
            // Fewer than three corners hold nothing.
            if pts.len() - *from < 4 {
                pts.truncate(*from);
            } else {
                ends.push(pts.len() as u32);
            }
        }
        *from = pts.len();
    }
    let guard = Rect::INFINITE;
    let mut cur = Point::new(0.0, 0.0);
    // Whether a contour has been begun and not closed.
    let mut open = false;
    let mut i = 0;
    for v in &path.verbs {
        // What goes on from a closed contour without a move is left to the sweep.
        if pts.len() > MAX_POINTS || !(open || matches!(v, Verb::Move | Verb::Close)) {
            return None;
        }
        match v {
            Verb::Move => {
                close(&mut pts, &mut ends, &mut from);
                cur = path.pts[i];
                add(&mut pts, from, cur.x, cur.y);
                open = true;
                i += 1;
            }
            Verb::Line => {
                cur = path.pts[i];
                add(&mut pts, from, cur.x, cur.y);
                i += 1;
            }
            Verb::Quad => {
                let (p1, p2) = (path.pts[i], path.pts[i + 1]);
                flatten_quad(cur, p1, p2, &guard, tol, &mut |x, y| add(&mut pts, from, x, y));
                cur = p2;
                i += 2;
            }
            Verb::Cubic => {
                let (p1, p2, p3) = (path.pts[i], path.pts[i + 1], path.pts[i + 2]);
                flatten_cubic(cur, p1, p2, p3, &guard, tol, &mut |x, y| add(&mut pts, from, x, y));
                cur = p3;
                i += 3;
            }
            Verb::Close => {
                close(&mut pts, &mut ends, &mut from);
                open = false;
            }
        }
    }
    close(&mut pts, &mut ends, &mut from);
    if pts.len() > MAX_POINTS || pts.iter().any(|p| !(p[0].is_finite() && p[1].is_finite())) {
        return None;
    }
    Some((pts, ends))
}

/// Cuts closed polygons into the stretches along which y only grows or only falls, and keeps the
/// points of each from its least y to its greatest.
#[allow(clippy::type_complexity)]
fn pieces(ring: &[[f32; 2]], ends: &[u32]) -> (Vec<[f32; 2]>, Vec<Piece>, Vec<[[f32; 2]; 2]>) {
    let mut pts: Vec<[f32; 2]> = Vec::with_capacity(ring.len() + ring.len() / 4);
    let mut out: Vec<Piece> = Vec::new();
    let mut level: Vec<[[f32; 2]; 2]> = Vec::new();
    let mut from = 0;
    for &end in ends {
        let c = &ring[from..end as usize];
        from = end as usize;
        let mut i = 0;
        while i + 1 < c.len() {
            let down = c[i + 1][1] > c[i][1];
            if c[i + 1][1] == c[i][1] {
                if c[i + 1][0] != c[i][0] {
                    level.push([c[i], c[i + 1]]);
                }
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j + 1 < c.len() && c[j + 1][1] != c[j][1] && (c[j + 1][1] > c[j][1]) == down {
                j += 1;
            }
            let start = pts.len() as u32;
            if down {
                pts.extend_from_slice(&c[i..=j]);
            } else {
                pts.extend(c[i..=j].iter().rev());
            }
            out.push(Piece { start, end: pts.len() as u32, dir: if down { 1 } else { -1 } });
            i = j;
        }
    }
    (pts, out, level)
}

/// A piece where the line across the polygon meets it.
#[derive(Clone, Copy)]
struct Run {
    /// The ends of its segment there, and the dx/dy of it.
    p: [f64; 2],
    q: [f64; 2],
    slope: f64,
    /// The point `q` and the last point of the piece, in the points.
    at: u32,
    last: u32,
    dir: i32,
    /// x at the top and at the bottom of the strip being looked at.
    x: f64,
    xn: f64,
}

/// How many times the polygon goes around what it holds, if that is the same everywhere inside
/// it: 1 or -1, with y growing downwards. `None` if it is not.
///
/// A line goes down the polygon from one height of a corner to the next. Between two of them
/// every piece that is met is one straight segment: if they stand in the same order at both
/// heights, none crosses another in between, and the number of times the outline goes around
/// each place between two neighbours is told by counting from the left.
fn turn(pts: &[[f32; 2]], pieces: &[Piece]) -> Option<i8> {
    let at = |i: u32| -> [f64; 2] {
        let p = pts[i as usize];
        [p[0] as f64, p[1] as f64]
    };
    let mut order: Vec<u32> = (0..pieces.len() as u32).collect();
    order.sort_unstable_by(|&a, &b| pts[pieces[a as usize].start as usize][1].total_cmp(&pts[pieces[b as usize].start as usize][1]));
    let top = |k: usize| pts[pieces[order[k] as usize].start as usize][1] as f64;
    let mut live: Vec<Run> = Vec::with_capacity(16);
    let mut next = 0;
    let mut turn = 0;
    let mut y = f64::NEG_INFINITY;
    while next < order.len() || !live.is_empty() {
        if live.is_empty() {
            y = top(next);
        }
        // The pieces that begin here, each to the right of those to its left, and of those at the
        // same place that go further left below.
        while next < order.len() && top(next) == y {
            let c = pieces[order[next] as usize];
            next += 1;
            let (p, q) = (at(c.start), at(c.start + 1));
            let slope = (q[0] - p[0]) / (q[1] - p[1]);
            let pos = live.iter().position(|r| r.x > p[0] || (r.x == p[0] && r.slope > slope)).unwrap_or(live.len());
            live.insert(pos, Run { p, q, slope, at: c.start + 1, last: c.end - 1, dir: c.dir as i32, x: p[0], xn: 0.0 });
        }
        // The strip ends at the nearest corner below.
        let mut yn = if next < order.len() { top(next) } else { f64::INFINITY };
        for r in &live {
            yn = yn.min(r.q[1]);
        }
        for r in &mut live {
            r.xn = if r.q[1] == yn { r.q[0] } else { (r.p[0] + (yn - r.p[1]) * r.slope).clamp(r.p[0].min(r.q[0]), r.p[0].max(r.q[0])) };
        }
        let mut wind = 0;
        for k in 0..live.len() {
            let r = live[k];
            if k > 0 && (r.x < live[k - 1].x || r.xn < live[k - 1].xn) {
                return None;
            }
            wind += r.dir;
            // Two that lie one on the other have nothing between them to count.
            if live.get(k + 1).is_some_and(|n| n.x == r.x && n.xn == r.xn) {
                continue;
            }
            if wind != 0 {
                if turn == 0 {
                    turn = wind;
                }
                if wind != turn {
                    return None;
                }
            }
        }
        if wind != 0 || turn.abs() > 1 {
            return None;
        }
        y = yn;
        live.retain_mut(|r| {
            r.x = r.xn;
            if r.q[1] == yn {
                if r.at == r.last {
                    return false;
                }
                r.at += 1;
                r.p = r.q;
                r.q = at(r.at);
                r.slope = (r.q[0] - r.p[0]) / (r.q[1] - r.p[1]);
            }
            true
        });
    }
    (turn != 0).then_some(turn as i8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(p: &mut Path, x: f64, y: f64, s: f64, clockwise: bool) {
        p.move_to(x, y);
        if clockwise {
            p.line_to(x + s, y);
            p.line_to(x + s, y + s);
            p.line_to(x, y + s);
        } else {
            p.line_to(x, y + s);
            p.line_to(x + s, y + s);
            p.line_to(x + s, y);
        }
        p.close();
    }

    fn turn_of(p: &Path) -> Option<i8> {
        Flat::of(p, 1e-3).map(|f| f.turn)
    }

    #[test]
    fn one_square_and_its_mirror() {
        let mut p = Path::new();
        square(&mut p, 0.0, 0.0, 1.0, true);
        let a = turn_of(&p).unwrap();
        let mut q = Path::new();
        square(&mut q, 0.0, 0.0, 1.0, false);
        let b = turn_of(&q).unwrap();
        assert_eq!(a, -b);
        assert_eq!(a.abs(), 1);
    }

    #[test]
    fn a_hole_and_islands() {
        // A ring: the hole runs the other way.
        let mut p = Path::new();
        square(&mut p, 0.0, 0.0, 4.0, true);
        square(&mut p, 1.0, 1.0, 2.0, false);
        assert!(turn_of(&p).is_some());
        // An island inside the hole, and another one apart.
        square(&mut p, 1.5, 1.5, 1.0, true);
        square(&mut p, 6.0, 0.5, 1.0, true);
        assert!(turn_of(&p).is_some());
        // Two that share a side, and two that touch at a corner.
        let mut q = Path::new();
        square(&mut q, 0.0, 0.0, 1.0, true);
        square(&mut q, 1.0, 0.0, 1.0, true);
        square(&mut q, 2.0, 1.0, 1.0, true);
        assert!(turn_of(&q).is_some());
    }

    #[test]
    fn what_goes_twice_over_a_place_is_told() {
        // Two squares one partly on the other.
        let mut p = Path::new();
        square(&mut p, 0.0, 0.0, 2.0, true);
        square(&mut p, 1.0, 1.0, 2.0, true);
        assert!(turn_of(&p).is_none());
        // A hole that runs the same way as what it is in.
        let mut p = Path::new();
        square(&mut p, 0.0, 0.0, 4.0, true);
        square(&mut p, 1.0, 1.0, 2.0, true);
        assert!(turn_of(&p).is_none());
        // Two apart that run opposite ways.
        let mut p = Path::new();
        square(&mut p, 0.0, 0.0, 1.0, true);
        square(&mut p, 3.0, 0.0, 1.0, false);
        assert!(turn_of(&p).is_none());
        // A bow tie.
        let mut p = Path::new();
        p.move_to(0.0, 0.0);
        p.line_to(2.0, 2.0);
        p.line_to(2.0, 0.0);
        p.line_to(0.0, 2.0);
        p.close();
        assert!(turn_of(&p).is_none());
        // The same square three times.
        let mut p = Path::new();
        for _ in 0..3 {
            square(&mut p, 0.0, 0.0, 1.0, true);
        }
        assert!(turn_of(&p).is_none());
        // A thin sliver of one over the other.
        let mut p = Path::new();
        square(&mut p, 0.0, 0.0, 1.0, true);
        square(&mut p, 0.999, 0.0, 1.0, true);
        assert!(turn_of(&p).is_none());
        // Nothing at all, and what holds nothing.
        assert!(turn_of(&Path::new()).is_none());
        let mut p = Path::new();
        p.move_to(0.0, 0.0);
        p.line_to(1.0, 1.0);
        p.close();
        assert!(turn_of(&p).is_none());
    }

    #[test]
    fn slabs_tell_apart_what_boxes_do_not() {
        // Two steps that fit one in the other: their boxes overlap, and nothing else of them.
        let step = |x: f64, y: f64, flip: bool| {
            let mut p = Path::new();
            let s = if flip { -1.0 } else { 1.0 };
            p.move_to(x, y);
            p.line_to(x + 3.0 * s, y);
            p.line_to(x + 3.0 * s, y + 1.0 * s);
            p.line_to(x + 1.0 * s, y + 1.0 * s);
            p.line_to(x + 1.0 * s, y + 3.0 * s);
            p.line_to(x, y + 3.0 * s);
            p.close();
            Flat::of(&p, 1e-3).unwrap()
        };
        let (a, b) = (step(0.0, 0.0, false), step(4.5, 3.0, true));
        assert!(apart(&a, &b, 0.0, 0.0));
        assert!(apart(&b, &a, 0.0, 0.0));
        // Moved until they touch, and then a little more.
        assert!(apart(&a, &b, -0.5, 0.0));
        assert!(!apart(&a, &b, -0.75, 0.0));
        assert!(!apart(&b, &a, 0.75, 0.0));
        assert!(apart(&a, &b, 0.0, -0.75));
        assert!(!apart(&a, &b, 0.0, -1.5));
        // Far away in y nothing is level with anything.
        assert!(apart(&a, &b, -3.0, 10.0));
        assert!(!apart(&a, &a, 0.0, 0.0));
        // Every slab of a square reaches from side to side.
        let mut p = Path::new();
        square(&mut p, 1.0, 2.0, 4.0, true);
        let f = Flat::of(&p, 1e-3).unwrap();
        assert!(f.reach.iter().all(|r| r[0] == 1.0 && r[1] == 5.0));
        // And of a triangle, less and less.
        let mut p = Path::new();
        p.move_to(0.0, 0.0);
        p.line_to(8.0, 0.0);
        p.line_to(0.0, 8.0);
        p.close();
        let f = Flat::of(&p, 1e-3).unwrap();
        for (s, r) in f.reach.iter().enumerate() {
            assert_eq!(r[0], 0.0);
            assert!((r[1] - (8.0 - s as f32 * 0.25)).abs() < 1e-5, "slab {s}: {r:?}");
        }
    }

    #[test]
    fn curves_are_cut_finer_at_finer_levels() {
        let mut p = Path::new();
        p.move_to(0.0, 0.0);
        p.cubic_to(0.0, 1.0, 1.0, 1.0, 1.0, 0.0);
        p.quad_to(0.5, -0.6, 0.0, 0.0);
        p.close();
        let p = Arc::new(p);
        let mut last = 0;
        for l in 0..LEVELS {
            let f = p.flat(l).expect("a simple outline");
            assert!(f.pts.len() > last);
            last = f.pts.len();
            assert_eq!(f.turn.abs(), 1);
        }
        assert_eq!(level(1.0), Some(0));
        assert_eq!(level(100.0), Some(5));
        assert_eq!(level(1.0e6), None);
        assert_eq!(level(f64::NAN), None);
    }
}
