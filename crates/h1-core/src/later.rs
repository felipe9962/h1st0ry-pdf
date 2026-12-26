//! Shapes left for later: what to fill or to stroke is written down, and the shape is worked out
//! when it is needed, by whichever thread needs it. The thread that reads a page has nobody to
//! share its work with, and turning outlines into a shape is most of what letters cost it.

use std::sync::Arc;

use crate::geom::{IRect, Matrix, Rect};
use crate::path::Path;
use crate::raster::{FillRule, Raster, Shape, sort_out};
use crate::stroke::{StrokeStyle, stroke_into};

/// Pixels added around the box of the outlines for [`Later::bounds`]: the points of a curve are
/// worked out from those of its box, and may come out a hair beyond them.
const SLACK: f64 = 2.0;

/// How far beyond its box an outline is taken to reach when it is asked whether two share a pixel
/// (see [`Later::clear_of`]), in pixels.
const HAIR: f64 = 1.0 / 16.0;

/// Outlines to fill as one shape, each with the matrix that takes it to the device; or a line to
/// stroke.
pub struct Later {
    lim: IRect,
    rule: FillRule,
    /// The first outline, and the ones after it: most letters come one by one, and one needs no
    /// list.
    first: Option<(Arc<Path>, Matrix)>,
    rest: Vec<(Arc<Path>, Matrix)>,
    /// The line to stroke, how it is drawn, and the matrix that takes it to the device.
    line: Option<Box<(Path, StrokeStyle, Matrix)>>,
    /// A box that holds the points of them all, on the device: x0, y0, x1, y1.
    hull: [f64; 4],
    /// About how many bytes the shape will be.
    bytes: usize,
}

impl Later {
    /// A shape of the pixels of `lim`, with nothing in it yet.
    pub fn new(lim: IRect, rule: FillRule) -> Later {
        Later { lim, rule, first: None, rest: Vec::new(), line: None, hull: [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY], bytes: size_of::<Shape>() }
    }

    /// The stroke of `path`, drawn as `style` says under `m`, as a shape of the pixels of `lim`.
    /// `b` is a box that holds all the stroke can touch on the device, and `bytes` about how many
    /// bytes its shape will be. The dashes of `style`, if it has any, are all drawn one by one.
    pub fn stroke(lim: IRect, path: Path, style: StrokeStyle, m: Matrix, b: &Rect, bytes: usize) -> Later {
        let hull = [b.x0, b.y0, b.x1, b.y1];
        Later { lim, rule: FillRule::NonZero, first: None, rest: Vec::new(), line: Some(Box::new((path, style, m))), hull, bytes: size_of::<Shape>().saturating_add(bytes) }
    }

    /// Adds an outline. `b` is a box that holds its points once `m` has taken them to the device.
    pub fn add(&mut self, path: Arc<Path>, m: Matrix, b: &Rect) {
        let h = &mut self.hull;
        *h = [h[0].min(b.x0), h[1].min(b.y0), h[2].max(b.x1), h[3].max(b.y1)];
        // A curve is cut into more pieces the larger it is drawn: about as the root of its size.
        let size = (b.x1 - b.x0).max(b.y1 - b.y0);
        let pieces = 1.0 + 0.5 * if size > 0.0 { size.min(4096.0).sqrt() } else { 0.0 };
        self.bytes = self.bytes.saturating_add((path.pts.len() as f64 * 24.0 * pieces) as usize);
        if self.first.is_none() && self.rest.is_empty() {
            self.first = Some((path, m));
        } else {
            self.rest.push((path, m));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.first.is_none() && self.rest.is_empty() && self.line.is_none()
    }

    /// How many outlines there are to fill.
    pub fn len(&self) -> usize {
        self.first.is_some() as usize + self.rest.len()
    }

    /// Whether `other` lies clear of this one, and which way: beside it (`false`) or above or below
    /// it (`true`), as the letters of a line do, and no other way if `way` says one. Both are
    /// outlines to fill by the same rule within the same pixels, and the box of one ends, with a
    /// hair to spare, before the pixel that the box of the other begins in: no pixel is touched by
    /// both, so that filled as one shape (see [`Later::absorb`]) they leave on every pixel what
    /// each leaves by itself.
    pub fn clear_of(&self, other: &Later, way: Option<bool>) -> Option<bool> {
        if self.line.is_some() || other.line.is_some() || self.rule != other.rule || self.lim != other.lim || self.len() == 0 || other.len() == 0 {
            return None;
        }
        let (a, b) = (&self.hull, &other.hull);
        // A pixel ends between where one ends and where the other begins.
        // Two pixels apart or more there is one for sure, and none if the boxes overlap: most are
        // told without rounding anything.
        let apart = |end: f64, start: f64| {
            let (e, s) = (end + HAIR, start - HAIR);
            s - e >= 2.0 || (s >= e && e.ceil() <= s.floor())
        };
        // They share half or more of what the shorter one spans the other way: one line of them.
        let level = |a0: f64, a1: f64, b0: f64, b1: f64| a1.min(b1) - a0.max(b0) >= 0.5 * (a1 - a0).min(b1 - b0);
        let beside = way != Some(true) && (apart(a[2], b[0]) || apart(b[2], a[0])) && level(a[1], a[3], b[1], b[3]);
        let above = way != Some(false) && (apart(a[3], b[1]) || apart(b[3], a[1])) && level(a[0], a[2], b[0], b[2]);
        if beside {
            Some(false)
        } else if above {
            Some(true)
        } else {
            None
        }
    }

    /// Adds the outlines of `other`, which is clear of this one (see [`Later::clear_of`]), after
    /// its own.
    pub fn absorb(&mut self, mut other: Later) {
        let (h, o) = (&mut self.hull, &other.hull);
        *h = [h[0].min(o[0]), h[1].min(o[1]), h[2].max(o[2]), h[3].max(o[3])];
        self.bytes = self.bytes.saturating_add(other.bytes);
        if self.rest.capacity() == 0 {
            self.rest.reserve(15);
        }
        self.rest.extend(other.first.take());
        self.rest.append(&mut other.rest);
    }

    /// Pixels that hold all the shape can touch: those of [`Shape::bounds`] once it is made, and
    /// maybe a few more.
    pub fn bounds(&self) -> IRect {
        let h = &self.hull;
        // Numbers too large for a pixel become the farthest one, and no number at all none.
        let b = IRect { x0: (h[0].floor() - SLACK) as i32, y0: (h[1].floor() - SLACK) as i32, x1: (h[2].ceil() + SLACK) as i32, y1: (h[3].ceil() + SLACK) as i32 };
        if h[0] <= h[2] && h[1] <= h[3] { b.intersect(&self.lim) } else { IRect::EMPTY }
    }

    /// About how many bytes the shape will be.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Has `r` hold the outlines: what filling each of them into it, one after another, leaves.
    /// Of a line, the outline of its stroke.
    pub fn feed(&self, r: &mut Raster) {
        r.begin(self.lim);
        for (path, m) in self.first.iter().chain(&self.rest) {
            path.fill_into(m, r);
        }
        if let Some(line) = &self.line {
            stroke_into(&line.0, &line.1, &line.2, r);
        }
    }

    /// The shape, or `None` when nothing would be painted. The same whoever makes it.
    ///
    /// The outlines that are letters known to go once around what they hold, and to have nothing
    /// in common with any other, are kept as they are and added up when the rows are asked for
    /// (see [`crate::flat`]); the sweep gets the others, or all of them.
    pub fn make(&self, r: &mut Raster) -> Option<Shape> {
        if self.line.is_none()
            && let Some((letters, swept)) = sort_out(self.first.iter().chain(&self.rest), self.lim)
        {
            let rest = if swept.contains(&true) {
                r.begin(self.lim);
                for ((path, m), _) in self.first.iter().chain(&self.rest).zip(&swept).filter(|(_, s)| **s) {
                    path.fill_into(m, r);
                }
                r.finish_shape(self.rule)
            } else {
                None
            };
            return Shape::of_letters(letters, rest, self.lim);
        }
        self.sweep(r)
    }

    /// The shape as the sweep makes it of all the outlines.
    fn sweep(&self, r: &mut Raster) -> Option<Shape> {
        self.feed(r);
        r.finish_shape(self.rule)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Random numbers (xorshift).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// An outline about the unit square: of lines and curves, or of lines alone.
    fn blob(rng: &mut Rng, curves: bool) -> Path {
        let mut p = Path::new();
        let mut at = || (rng.next() * 1.4 - 0.2, rng.next() * 1.4 - 0.2);
        for _ in 0..1 + (at().0.abs() * 3.0) as usize {
            let (x, y) = at();
            p.move_to(x, y);
            for k in 0..3 + (at().1.abs() * 6.0) as usize {
                let ((a, b), (c, d), (e, f)) = (at(), at(), at());
                match if curves { k % 3 } else { 0 } {
                    0 => p.line_to(a, b),
                    1 => p.quad_to(a, b, c, d),
                    _ => p.cubic_to(a, b, c, d, e, f),
                }
            }
            p.close();
        }
        p
    }

    fn rows(s: &Shape) -> Vec<(i32, i32, i32, u32)> {
        let b = s.bounds();
        let cov = s.rows(&mut crate::raster::Scratch::default(), b.y0, b.y1);
        let mut out = Vec::new();
        for y in b.y0..b.y1 {
            for x in b.x0..b.x1 {
                let v = cov.at(x, y);
                if v != 0.0 {
                    out.push((b.x0, x, y, v.to_bits()));
                }
            }
        }
        out
    }

    #[test]
    fn a_shape_made_later_is_the_one_made_at_once_and_within_the_bounds_told() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let (mut at_once, mut later_on) = (Raster::new(), Raster::new());
        let (mut some, mut none, mut whole, mut lanes) = (0, 0, 0, 0);
        for case in 0..4000 {
            let lim = IRect { x0: (rng.next() * 20.0) as i32, y0: (rng.next() * 20.0) as i32, x1: 40 + (rng.next() * 60.0) as i32, y1: 40 + (rng.next() * 60.0) as i32 };
            let rule = if case % 5 == 0 { FillRule::EvenOdd } else { FillRule::NonZero };
            let mut later = Later::new(lim, rule);
            at_once.begin(lim);
            // Upright outlines of lines alone reach the sides of their box.
            let boxy = case % 4 == 1 && case % 3 != 0;
            let mut hull = Rect::EMPTY;
            for _ in 0..1 + (rng.next() * 6.0) as usize {
                let path = Arc::new(blob(&mut rng, !boxy));
                // Letters of every size, some of them out of sight, some turned.
                let s = if case % 7 == 0 { 0.3 + rng.next() * 3.0 } else { 2.0 + rng.next() * 40.0 };
                let (turn, lean) = if case % 3 == 0 { (rng.next() - 0.5, rng.next() - 0.5) } else { (0.0, 0.0) };
                let m = if boxy {
                    // Small and in the middle: within every limit.
                    let s = 2.0 + rng.next() * 6.0;
                    Matrix::new(s, 0.0, 0.0, -s, 22.0 + rng.next() * 6.0, 32.0 + rng.next() * 6.0)
                } else {
                    Matrix::new(s, turn * s, lean * s, -s, rng.next() * 140.0 - 20.0, rng.next() * 140.0 - 20.0)
                };
                path.fill_into(&m, &mut at_once);
                let b = m.transform_rect(&path.bounds());
                hull = Rect::new(hull.x0.min(b.x0), hull.y0.min(b.y0), hull.x1.max(b.x1), hull.y1.max(b.y1));
                later.add(path.clone(), m, &b);
            }
            let want = at_once.finish_shape(rule);
            // The rasteriser that makes it has been used for other shapes before.
            let got = later.sweep(&mut later_on);
            let told = later.bounds();
            // Made with the letters that lie apart each by itself, it is the same picture: but
            // for where the curves are cut, which is finer there.
            let lane = later.make(&mut later_on);
            lanes += lane.as_ref().is_some_and(Shape::is_letters) as usize;
            if let Err(e) = near(want.as_ref(), lane.as_ref(), 0.12, 0.02) {
                panic!("case {case}: {e}");
            }
            if let Some(l) = &lane {
                let bl = l.bounds();
                assert!(told.x0 <= bl.x0 && told.y0 <= bl.y0 && told.x1 >= bl.x1 && told.y1 >= bl.y1, "case {case}: {bl:?} is not within {told:?}");
            }
            match (&want, &got) {
                (None, None) => none += 1,
                (Some(a), Some(b)) => {
                    some += 1;
                    let (ba, bb) = (a.bounds(), b.bounds());
                    assert_eq!((ba.x0, ba.y0, ba.x1, ba.y1), (bb.x0, bb.y0, bb.x1, bb.y1), "case {case}");
                    assert_eq!(a.bytes(), b.bytes(), "case {case}");
                    assert_eq!(a.as_rect().map(|r| r.map(f64::to_bits)), b.as_rect().map(|r| r.map(f64::to_bits)), "case {case}");
                    assert_eq!(rows(a), rows(b), "case {case}");
                    assert!(told.x0 <= bb.x0 && told.y0 <= bb.y0 && told.x1 >= bb.x1 && told.y1 >= bb.y1, "case {case}: {bb:?} is not within {told:?}");
                    assert!(told.x0 >= lim.x0 && told.y0 >= lim.y0 && told.x1 <= lim.x1 && told.y1 <= lim.y1, "case {case}");
                    // With all of it in sight the bounds told are those of the shape, and the slack.
                    if boxy && hull.x0 >= lim.x0 as f64 && hull.y0 >= lim.y0 as f64 && hull.x1 <= lim.x1 as f64 && hull.y1 <= lim.y1 as f64 {
                        whole += 1;
                        let spare = SLACK as i32 + 1;
                        assert!(told.x0 >= bb.x0 - spare && told.y0 >= bb.y0 - spare && told.x1 <= bb.x1 + spare && told.y1 <= bb.y1 + spare, "case {case}: {told:?} for {bb:?}");
                    }
                }
                _ => panic!("case {case}: one is a shape and the other is not"),
            }
        }
        // Every kind turns up.
        assert!(some > 2000 && none > 20 && whole > 100 && lanes > 20, "{some} shapes, {none} empty, {whole} in sight, {lanes} of letters");
    }

    /// An outline that goes once around the origin, of lines alone or of curves, with a hole in
    /// it or without: within a circle of radius one.
    fn star(rng: &mut Rng, curves: bool) -> Path {
        let mut p = Path::new();
        // One time in five a skyline: every edge of it upright or level.
        if rng.next() < 0.2 {
            let (mut x, mut top) = (-0.9, -0.2 - rng.next() * 0.7);
            p.move_to(x, 0.8);
            p.line_to(x, top);
            for k in 0..1 + (rng.next() * 5.0) as usize {
                x += 0.1 + rng.next() * 0.25;
                p.line_to(x, top);
                // Now and then a point more along a level stretch, or a spike of nothing.
                if k % 3 == 1 {
                    p.line_to(x + 0.05, top);
                    p.line_to(x, top);
                }
                top = -0.2 - rng.next() * 0.7;
                p.line_to(x, top);
            }
            p.line_to(x + 0.1, top);
            p.line_to(x + 0.1, 0.8);
            p.close();
            if curves {
                p.move_to(-0.95, 0.85);
                p.cubic_to(-0.95, 0.95, x + 0.1, 0.95, x + 0.1, 0.85);
                p.close();
            }
            return p;
        }
        let n = 3 + (rng.next() * 10.0) as usize;
        let mut ring = |rng: &mut Rng, lo: f64, hi: f64, back: bool| {
            let pts: Vec<(f64, f64)> = (0..n)
                .map(|k| {
                    let k = if back { n - 1 - k } else { k };
                    let a = (k as f64 + rng.next() * 0.8) / n as f64 * std::f64::consts::TAU;
                    let r = lo + rng.next() * (hi - lo);
                    (r * a.cos(), r * a.sin())
                })
                .collect();
            p.move_to(pts[0].0, pts[0].1);
            for (k, q) in pts.iter().enumerate().skip(1) {
                // A curve that stays between its ends: towards the middle of them.
                let o = pts[k - 1];
                match if curves { k % 3 } else { 0 } {
                    0 => p.line_to(q.0, q.1),
                    1 => p.quad_to((o.0 + q.0) * 0.52, (o.1 + q.1) * 0.52, q.0, q.1),
                    _ => p.cubic_to(o.0 * 0.7 + q.0 * 0.32, o.1 * 0.7 + q.1 * 0.32, o.0 * 0.32 + q.0 * 0.7, o.1 * 0.32 + q.1 * 0.7, q.0, q.1),
                }
            }
            p.close();
        };
        ring(rng, 0.55, 1.0, false);
        // With eight corners or more, the outline keeps away from the middle.
        if n >= 8 && rng.next() < 0.6 {
            let back = rng.next() < 0.8;
            ring(rng, 0.08, 0.3, back);
        }
        p
    }

    /// Whether two shapes are the same picture: every pixel within `tol`, and all of them
    /// together within `share` of what is covered.
    fn near(a: Option<&Shape>, b: Option<&Shape>, tol: f32, share: f64) -> Result<(), String> {
        let cov = |s: Option<&Shape>| {
            s.map(|s| {
                let b = s.bounds();
                (b, s.rows(&mut crate::raster::Scratch::default(), b.y0, b.y1))
            })
        };
        let (ca, cb) = (cov(a), cov(b));
        let both: Vec<IRect> = ca.iter().chain(&cb).map(|c| c.0).collect();
        let Some(first) = both.first() else { return Ok(()) };
        let hull = both.iter().fold(*first, |h, b| IRect { x0: h.x0.min(b.x0), y0: h.y0.min(b.y0), x1: h.x1.max(b.x1), y1: h.y1.max(b.y1) });
        let at = |c: &Option<(IRect, crate::cov::Cov)>, x, y| c.as_ref().map_or(0.0, |c| if y >= c.0.y0 && y < c.0.y1 { c.1.at(x, y) } else { 0.0 });
        let (mut sum, mut off) = (0.0f64, 0.0f64);
        for y in hull.y0..hull.y1 {
            for x in hull.x0..hull.x1 {
                let (va, vb) = (at(&ca, x, y), at(&cb, x, y));
                if !(va - vb).abs().le(&tol) {
                    return Err(format!("{va} and {vb} at {x}, {y}"));
                }
                sum += va as f64;
                off += (va - vb) as f64;
            }
        }
        if off.abs() > share * sum + 0.5 {
            return Err(format!("{off} of {sum} more"));
        }
        Ok(())
    }

    #[test]
    fn letters_that_lie_apart_are_what_the_sweep_makes_of_them() {
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let (mut at_once, mut later_on) = (Raster::new(), Raster::new());
        let (mut lanes, mut mixed, mut shapes) = (0, 0, 0);
        for case in 0..6000 {
            let curves = case % 4 == 3;
            let lim = IRect { x0: (rng.next() * 30.0) as i32, y0: (rng.next() * 30.0) as i32, x1: 60 + (rng.next() * 60.0) as i32, y1: 60 + (rng.next() * 60.0) as i32 };
            let rule = if case % 5 == 0 { FillRule::EvenOdd } else { FillRule::NonZero };
            let mut later = Later::new(lim, rule);
            at_once.begin(lim);
            // One size and one turn for the whole line of them, as a line of text has; or each
            // its own.
            let s = 1.5 + rng.next() * if case % 6 == 0 { 300.0 } else { 14.0 };
            let (turn, lean) = match case % 3 {
                0 => (0.0, 0.0),
                1 => (0.0, rng.next() - 0.5),
                _ => (rng.next() * 2.0 - 1.0, rng.next() - 0.5),
            };
            let flip = if case % 2 == 0 { -1.0 } else { 1.0 };
            let line = Matrix::new(s, turn * s, lean * s, flip * s, 0.0, 0.0);
            // How far from one to the next, in their own widths: apart, or one upon another.
            let step = if case % 7 == 0 { 0.4 + rng.next() * 1.4 } else { 2.02 + rng.next() * 0.5 };
            let (mut x, y) = (rng.next() * 3.0 - 1.0, 20.0 + rng.next() * 60.0);
            let own = case % 11 == 0;
            for _ in 0..1 + (rng.next() * 9.0) as usize {
                let path = Arc::new(star(&mut rng, curves));
                let at = line.apply(x, 0.0);
                let mut m = Matrix::new(line.a, line.b, line.c, line.d, at.x + 10.0, at.y + y);
                if own {
                    let k = 0.3 + rng.next() * 0.7;
                    m = Matrix::new(m.a * k, m.b * k, m.c * k, m.d * k, m.e, m.f);
                }
                x += step;
                path.fill_into(&m, &mut at_once);
                let b = m.transform_rect(&path.bounds());
                later.add(path.clone(), m, &b);
            }
            let want = at_once.finish_shape(rule);
            let got = later.make(&mut later_on);
            shapes += got.is_some() as usize;
            if got.as_ref().is_some_and(Shape::is_letters) {
                lanes += 1;
                mixed += (got.as_ref().unwrap().bytes() > 0 && step < 2.0) as usize;
            }
            // Of lines alone, they are the same but for the rounding of the corners to single
            // precision: curves are cut finer in the letters. And what the sweep makes of small
            // outlines that lie one upon another is not quite the same with others beside them.
            let all: Vec<_> = later.first.iter().chain(&later.rest).collect();
            let swept = sort_out(all.iter().copied(), lim).is_none_or(|(_, swept)| swept.contains(&true));
            let tol = if curves { 0.08 } else if swept { 0.05 } else { 2e-3 * (1.0 + s as f32 / 50.0) };
            if let Err(e) = near(want.as_ref(), got.as_ref(), tol, if curves || swept { 0.01 } else { 1e-4 }) {
                panic!("case {case} ({} letters of size {s}, step {step}, turn {turn}, lean {lean}): {e}", later.first.iter().count() + later.rest.len());
            }
            if let (Some(g), told) = (&got, later.bounds()) {
                let b = g.bounds();
                assert!(told.x0 <= b.x0 && told.y0 <= b.y0 && told.x1 >= b.x1 && told.y1 >= b.y1, "case {case}: {b:?} is not within {told:?}");
                assert!(b.x0 >= lim.x0 && b.y0 >= lim.y0 && b.x1 <= lim.x1 && b.y1 <= lim.y1, "case {case}");
            }
        }
        assert!(lanes > 3000 && mixed > 100, "{lanes} of {shapes} shapes are of letters, {mixed} with some of them swept");
    }

    #[test]
    fn letters_in_bands_are_the_letters_at_once() {
        let mut rng = Rng(0x0bad_5eed_0bad_5eed);
        let mut r = Raster::new();
        let mut ws = crate::raster::Scratch::default();
        for case in 0..400 {
            let lim = IRect { x0: 0, y0: 0, x1: 300 + (rng.next() * 3000.0) as i32, y1: 200 };
            let mut later = Later::new(lim, FillRule::NonZero);
            let s = 4.0 + rng.next() * 40.0;
            for k in 0..40 {
                let path = Arc::new(star(&mut rng, case % 2 == 0));
                let m = Matrix::new(s, 0.0, 0.0, -s, 10.0 + k as f64 * 2.1 * s, 20.0 + rng.next() * 160.0);
                let b = m.transform_rect(&path.bounds());
                later.add(path, m, &b);
            }
            let Some(shape) = later.make(&mut r) else { continue };
            assert!(shape.is_letters(), "case {case}");
            let b = shape.bounds();
            let whole = shape.rows(&mut crate::raster::Scratch::default(), b.y0, b.y1);
            // In bands of any height, with a scratch that other shapes have used.
            let high = 1 + (rng.next() * 50.0) as i32;
            let mut y = b.y0 - 3;
            while y < b.y1 + 3 {
                let band = shape.rows(&mut ws, y, y + high);
                for yy in y..y + high {
                    let inside = yy >= b.y0 && yy < b.y1;
                    for x in (b.x0 - 2..b.x1 + 2).step_by(1 + case % 3) {
                        let want = if inside { whole.at(x, yy) } else { 0.0 };
                        assert_eq!(band.at(x, yy).to_bits(), want.to_bits(), "case {case}: {x}, {yy} in a band of {high} from {y}");
                    }
                }
                y += high;
            }
        }
    }

    #[test]
    fn letters_no_page_should_have_do_no_harm() {
        let lim = IRect { x0: 0, y0: 0, x1: 120, y1: 90 };
        let mut rng = Rng(0x7777_1234_4321_7777);
        let (mut at_once, mut later_on) = (Raster::new(), Raster::new());
        let odd = [0.0, -0.0, 1e-300, -1e-300, 1e-12, 1e7, -1e7, 1e12, 1e18, 1e300, -1e300, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.0, -1.0, 37.5];
        for case in 0..20000 {
            let mut later = Later::new(lim, if case % 2 == 0 { FillRule::NonZero } else { FillRule::EvenOdd });
            at_once.begin(lim);
            let mut finite = true;
            for k in 0..1 + case % 4 {
                let path = Arc::new(star(&mut rng, case % 3 == 0));
                let mut v = [10.0 + rng.next() * 30.0, 0.0, 0.0, -10.0 - rng.next() * 30.0, 20.0 + k as f64 * 25.0, 45.0];
                // One letter of them is odd in one place or in many.
                if k == 0 {
                    for _ in 0..1 + case % 3 {
                        v[(rng.next() * 6.0) as usize] = odd[(rng.next() * odd.len() as f64) as usize];
                    }
                }
                let m = Matrix::new(v[0], v[1], v[2], v[3], v[4], v[5]);
                finite &= v.iter().all(|x| x.abs() < 1e9);
                path.fill_into(&m, &mut at_once);
                let b = m.transform_rect(&path.bounds());
                later.add(path, m, &b);
            }
            let want = at_once.finish_shape(later.rule);
            let got = later.make(&mut later_on);
            // What the sweep makes of numbers that are no numbers is its own business: the
            // letters must stand it, and say the same of all that can be told.
            if let Some(g) = &got {
                let b = g.bounds();
                assert!(b.x0 >= lim.x0 && b.y0 >= lim.y0 && b.x1 <= lim.x1 && b.y1 <= lim.y1, "case {case}");
                let cov = g.rows(&mut crate::raster::Scratch::default(), b.y0, b.y1);
                for y in b.y0..b.y1 {
                    for x in b.x0..b.x1 {
                        let v = cov.at(x, y);
                        assert!((0.0..=1.0).contains(&v), "case {case}: {v} at {x}, {y}");
                    }
                }
            }
            if finite && let Err(e) = near(want.as_ref(), got.as_ref(), 0.08, 0.01) {
                panic!("case {case}: {e}");
            }
        }
    }

    #[test]
    fn letters_that_share_a_height_are_counted_once_where_they_overlap() {
        // A t and a v set close: the bar of one ends inside the other, and both start at one height.
        let mut p = Path::new();
        p.move_to(0.2705078125, 0.00390625);
        p.quad_to(0.22705078125, -0.0078125, 0.181640625, -0.0078125);
        p.quad_to(0.076171875, -0.0078125, 0.076171875, 0.11181640625);
        p.line_to(0.076171875, 0.46435546875);
        p.line_to(0.01513671875, 0.46435546875);
        p.line_to(0.01513671875, 0.5283203125);
        p.line_to(0.07958984375, 0.5283203125);
        p.line_to(0.10546875, 0.646484375);
        p.line_to(0.1640625, 0.646484375);
        p.line_to(0.1640625, 0.5283203125);
        p.line_to(0.26171875, 0.5283203125);
        p.line_to(0.26171875, 0.46435546875);
        p.line_to(0.1640625, 0.46435546875);
        p.line_to(0.1640625, 0.130859375);
        p.quad_to(0.1640625, 0.0927734375, 0.176513671875, 0.077392578125);
        p.quad_to(0.18896484375, 0.06201171875, 0.2197265625, 0.06201171875);
        p.quad_to(0.2373046875, 0.06201171875, 0.2705078125, 0.06884765625);
        p.line_to(0.2705078125, 0.00390625);
        p.close();
        let t = Arc::new(p);
        let mut p = Path::new();
        p.move_to(0.29931640625, 0.0);
        p.line_to(0.1953125, 0.0);
        p.line_to(0.00341796875, 0.5283203125);
        p.line_to(0.09716796875, 0.5283203125);
        p.line_to(0.21337890625, 0.1845703125);
        p.quad_to(0.2197265625, 0.1650390625, 0.2470703125, 0.06884765625);
        p.line_to(0.26416015625, 0.1259765625);
        p.line_to(0.283203125, 0.18359375);
        p.line_to(0.4033203125, 0.5283203125);
        p.line_to(0.49658203125, 0.5283203125);
        p.line_to(0.29931640625, 0.0);
        p.close();
        let v = Arc::new(p);
        let mt = Matrix { a: 9.549600912200685, b: 0.0, c: 0.0, d: -9.549600912200685, e: 192.30487417624235, f: 895.3819840364881 };
        let mv = Matrix { a: 9.549600912200685, b: 0.0, c: 0.0, d: -9.549600912200685, e: 194.58722876693668, f: 895.3819840364881 };
        let lim = IRect { x0: 0, y0: 0, x1: 707, y1: 1000 };
        let shape = |set: &[(&Arc<Path>, &Matrix)]| {
            let mut r = Raster::new();
            r.begin(lim);
            for (p, m) in set {
                p.fill_into(m, &mut r);
            }
            r.finish_shape(FillRule::NonZero).unwrap()
        };
        let mut ws = crate::raster::Scratch::default();
        let both = shape(&[(&t, &mt), (&v, &mv)]).rows(&mut ws, 890, 891).at(194, 890);
        let a = shape(&[(&t, &mt)]).rows(&mut ws, 890, 891).at(194, 890);
        let b = shape(&[(&v, &mv)]).rows(&mut ws, 890, 891).at(194, 890);
        // The corner of the bar that lies inside the v: a triangle.
        let (bar, top, bottom) = (192.30487417624235 + 9.549600912200685 * 0.26171875, 895.3819840364881 - 9.549600912200685 * 0.5283203125, 895.3819840364881);
        let left = 194.58722876693668 + 9.549600912200685 * 0.00341796875;
        let foot = 194.58722876693668 + 9.549600912200685 * 0.1953125;
        let slope = (foot - left) / (bottom - top);
        let twice = 0.5 * (bar - left) * ((bar - left) / slope);
        assert!((both as f64 - (a as f64 + b as f64 - twice)).abs() < 1e-4, "{both} is not {a} + {b} - {twice}");
    }

    #[test]
    fn a_row_is_the_same_whichever_rows_are_asked_with_it() {
        // Two letters of a line of text, the hook of one over the other.
        let mut p = Path::new();
        p.move_to(0.2060546875, 0.412109375);
        p.line_to(0.2060546875, 0.1181640625);
        p.quad_to(0.2060546875, 0.0556640625, 0.2197265625, 0.0390625);
        p.quad_to(0.23779296875, 0.017578125, 0.26806640625, 0.017578125);
        p.line_to(0.30859375, 0.017578125);
        p.line_to(0.30859375, 0.0);
        p.line_to(0.04150390625, 0.0);
        p.line_to(0.04150390625, 0.017578125);
        p.line_to(0.0615234375, 0.017578125);
        p.quad_to(0.0810546875, 0.017578125, 0.09716796875, 0.02734375);
        p.quad_to(0.11328125, 0.037109375, 0.119384765625, 0.0537109375);
        p.quad_to(0.12548828125, 0.0703125, 0.12548828125, 0.1181640625);
        p.line_to(0.12548828125, 0.412109375);
        p.line_to(0.03857421875, 0.412109375);
        p.line_to(0.03857421875, 0.447265625);
        p.line_to(0.12548828125, 0.447265625);
        p.line_to(0.12548828125, 0.4765625);
        p.quad_to(0.12548828125, 0.54345703125, 0.14697265625, 0.58984375);
        p.quad_to(0.16845703125, 0.63623046875, 0.212646484375, 0.664794921875);
        p.quad_to(0.2568359375, 0.693359375, 0.31201171875, 0.693359375);
        p.quad_to(0.36328125, 0.693359375, 0.40625, 0.66015625);
        p.quad_to(0.4345703125, 0.63818359375, 0.4345703125, 0.61083984375);
        p.quad_to(0.4345703125, 0.59619140625, 0.421875, 0.583251953125);
        p.quad_to(0.4091796875, 0.5703125, 0.39453125, 0.5703125);
        p.quad_to(0.38330078125, 0.5703125, 0.370849609375, 0.578369140625);
        p.quad_to(0.3583984375, 0.58642578125, 0.34033203125, 0.613037109375);
        p.quad_to(0.322265625, 0.6396484375, 0.30712890625, 0.64892578125);
        p.quad_to(0.2919921875, 0.658203125, 0.2734375, 0.658203125);
        p.quad_to(0.2509765625, 0.658203125, 0.2353515625, 0.646240234375);
        p.quad_to(0.2197265625, 0.63427734375, 0.212890625, 0.609130859375);
        p.quad_to(0.2060546875, 0.583984375, 0.2060546875, 0.4794921875);
        p.line_to(0.2060546875, 0.447265625);
        p.line_to(0.3212890625, 0.447265625);
        p.line_to(0.3212890625, 0.412109375);
        p.line_to(0.2060546875, 0.412109375);
        p.close();
        let p0 = p;
        let mut p = Path::new();
        p.move_to(0.28466796875, 0.064453125);
        p.quad_to(0.2158203125, 0.01123046875, 0.1982421875, 0.0029296875);
        p.quad_to(0.171875, -0.00927734375, 0.14208984375, -0.00927734375);
        p.quad_to(0.095703125, -0.00927734375, 0.065673828125, 0.0224609375);
        p.quad_to(0.03564453125, 0.05419921875, 0.03564453125, 0.10595703125);
        p.quad_to(0.03564453125, 0.138671875, 0.05029296875, 0.16259765625);
        p.quad_to(0.0703125, 0.19580078125, 0.119873046875, 0.22509765625);
        p.quad_to(0.16943359375, 0.25439453125, 0.28466796875, 0.29638671875);
        p.line_to(0.28466796875, 0.31396484375);
        p.quad_to(0.28466796875, 0.380859375, 0.263427734375, 0.40576171875);
        p.quad_to(0.2421875, 0.4306640625, 0.20166015625, 0.4306640625);
        p.quad_to(0.1708984375, 0.4306640625, 0.15283203125, 0.4140625);
        p.quad_to(0.13427734375, 0.3974609375, 0.13427734375, 0.3759765625);
        p.line_to(0.13525390625, 0.34765625);
        p.quad_to(0.13525390625, 0.3251953125, 0.123779296875, 0.31298828125);
        p.quad_to(0.1123046875, 0.30078125, 0.09375, 0.30078125);
        p.quad_to(0.07568359375, 0.30078125, 0.064208984375, 0.3134765625);
        p.quad_to(0.052734375, 0.326171875, 0.052734375, 0.34814453125);
        p.quad_to(0.052734375, 0.39013671875, 0.095703125, 0.42529296875);
        p.quad_to(0.138671875, 0.46044921875, 0.21630859375, 0.46044921875);
        p.quad_to(0.27587890625, 0.46044921875, 0.31396484375, 0.4404296875);
        p.quad_to(0.3427734375, 0.42529296875, 0.3564453125, 0.39306640625);
        p.quad_to(0.365234375, 0.3720703125, 0.365234375, 0.30712890625);
        p.line_to(0.365234375, 0.1552734375);
        p.quad_to(0.365234375, 0.09130859375, 0.36767578125, 0.076904296875);
        p.quad_to(0.3701171875, 0.0625, 0.375732421875, 0.0576171875);
        p.quad_to(0.38134765625, 0.052734375, 0.388671875, 0.052734375);
        p.quad_to(0.396484375, 0.052734375, 0.40234375, 0.05615234375);
        p.quad_to(0.41259765625, 0.0625, 0.44189453125, 0.091796875);
        p.line_to(0.44189453125, 0.064453125);
        p.quad_to(0.38720703125, -0.0087890625, 0.33740234375, -0.0087890625);
        p.quad_to(0.3134765625, -0.0087890625, 0.29931640625, 0.0078125);
        p.quad_to(0.28515625, 0.0244140625, 0.28466796875, 0.064453125);
        p.close();
        p.move_to(0.28466796875, 0.09619140625);
        p.line_to(0.28466796875, 0.2666015625);
        p.quad_to(0.2109375, 0.2373046875, 0.189453125, 0.22509765625);
        p.quad_to(0.15087890625, 0.20361328125, 0.13427734375, 0.18017578125);
        p.quad_to(0.11767578125, 0.15673828125, 0.11767578125, 0.12890625);
        p.quad_to(0.11767578125, 0.09375, 0.138671875, 0.070556640625);
        p.quad_to(0.15966796875, 0.04736328125, 0.18701171875, 0.04736328125);
        p.quad_to(0.22412109375, 0.04736328125, 0.28466796875, 0.09619140625);
        p.close();
        p.move_to(0.3095703125, 0.65283203125);
        p.quad_to(0.33154296875, 0.65283203125, 0.346923828125, 0.63720703125);
        p.quad_to(0.3623046875, 0.62158203125, 0.3623046875, 0.599609375);
        p.quad_to(0.3623046875, 0.57763671875, 0.346923828125, 0.562255859375);
        p.quad_to(0.33154296875, 0.546875, 0.3095703125, 0.546875);
        p.quad_to(0.28759765625, 0.546875, 0.27197265625, 0.562255859375);
        p.quad_to(0.25634765625, 0.57763671875, 0.25634765625, 0.599609375);
        p.quad_to(0.25634765625, 0.62158203125, 0.27197265625, 0.63720703125);
        p.quad_to(0.28759765625, 0.65283203125, 0.3095703125, 0.65283203125);
        p.close();
        p.move_to(0.13720703125, 0.65283203125);
        p.quad_to(0.15966796875, 0.65283203125, 0.175048828125, 0.63720703125);
        p.quad_to(0.1904296875, 0.62158203125, 0.1904296875, 0.599609375);
        p.quad_to(0.1904296875, 0.57763671875, 0.1748046875, 0.562255859375);
        p.quad_to(0.1591796875, 0.546875, 0.1376953125, 0.546875);
        p.quad_to(0.11572265625, 0.546875, 0.10009765625, 0.562255859375);
        p.quad_to(0.08447265625, 0.57763671875, 0.08447265625, 0.599609375);
        p.quad_to(0.08447265625, 0.62158203125, 0.099853515625, 0.63720703125);
        p.quad_to(0.115234375, 0.65283203125, 0.13720703125, 0.65283203125);
        p.close();
        let p1 = p;
        let lim = IRect { x0: 0, y0: 0, x1: 707, y1: 1000 };
        let mut r = Raster::new();
        r.begin(lim);
        p0.fill_into(&Matrix::new(14.253670396062793, 0.0, 0.0, -14.253670396062793, 517.5838051075209, 212.22918004184828), &mut r);
        p1.fill_into(&Matrix::new(14.253670396062793, 0.0, 0.0, -14.253670396062793, 522.3303887745067, 212.22918004184828), &mut r);
        let s = r.finish_shape(FillRule::NonZero).unwrap();
        let b = s.bounds();
        let mut ws = crate::raster::Scratch::default();
        let whole = s.rows(&mut ws, b.y0, b.y1);
        let mut off = Vec::new();
        for y in b.y0..b.y1 {
            let one = s.rows(&mut ws, y, y + 1);
            for x in b.x0..b.x1 {
                if whole.at(x, y) != one.at(x, y) {
                    off.push((x, y, whole.at(x, y), one.at(x, y)));
                }
            }
        }
        assert!(off.is_empty(), "{off:?}");
    }

    #[test]
    fn rows_asked_together_are_the_rows_asked_one_by_one() {
        let mut rng = Rng(0x5151_2323_7878_9a9a);
        let mut r = Raster::new();
        let mut ws = crate::raster::Scratch::default();
        let lim = IRect { x0: 0, y0: 0, x1: 120, y1: 120 };
        let mut shapes = 0;
        for case in 0..3000 {
            let rule = if case % 4 == 0 { FillRule::EvenOdd } else { FillRule::NonZero };
            r.begin(lim);
            // Outlines of curves one upon another: where two of them cross in a row and are in
            // order again at its end, the row must not be taken for one where none crosses.
            for _ in 0..1 + case % 4 {
                let path = if case % 2 == 0 { blob(&mut rng, true) } else { star(&mut rng, true) };
                let s = 6.0 + rng.next() * 50.0;
                path.fill_into(&Matrix::new(s, 0.0, 0.0, -s, 30.0 + rng.next() * 50.0, 40.0 + rng.next() * 40.0), &mut r);
            }
            let Some(shape) = r.finish_shape(rule) else { continue };
            shapes += 1;
            let b = shape.bounds();
            let whole = shape.rows(&mut ws, b.y0, b.y1);
            for y in b.y0..b.y1 {
                let one = shape.rows(&mut ws, y, y + 1);
                for x in b.x0..b.x1 {
                    assert!((whole.at(x, y) - one.at(x, y)).abs() < 1e-4, "case {case}: {} with the others and {} alone at {x}, {y}", whole.at(x, y), one.at(x, y));
                }
            }
        }
        assert!(shapes > 2500);
    }

    #[test]
    fn nothing_added_is_nothing() {
        let lim = IRect { x0: 0, y0: 0, x1: 50, y1: 50 };
        let later = Later::new(lim, FillRule::NonZero);
        assert!(later.is_empty());
        assert!(later.bounds().is_empty());
        assert!(later.make(&mut Raster::new()).is_none());
    }
}
