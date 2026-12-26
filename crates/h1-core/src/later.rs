//! Shapes left for later: what to fill is written down, and the shape is worked out when it is
//! needed, by whichever thread needs it. The thread that reads a page has nobody to share its work
//! with, and turning outlines into a shape is most of what letters cost it.

use std::sync::Arc;

use crate::geom::{IRect, Matrix, Rect};
use crate::path::Path;
use crate::raster::{FillRule, Raster, Shape};

/// Pixels added around the box of the outlines for [`Later::bounds`]: the points of a curve are
/// worked out from those of its box, and may come out a hair beyond them.
const SLACK: f64 = 2.0;

/// Outlines to fill as one shape, each with the matrix that takes it to the device.
pub struct Later {
    lim: IRect,
    rule: FillRule,
    parts: Vec<(Arc<Path>, Matrix)>,
    /// A box that holds the points of them all, on the device: x0, y0, x1, y1.
    hull: [f64; 4],
    /// About how many bytes the shape will be.
    bytes: usize,
}

impl Later {
    /// A shape of the pixels of `lim`, with nothing in it yet.
    pub fn new(lim: IRect, rule: FillRule) -> Later {
        Later { lim, rule, parts: Vec::new(), hull: [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY], bytes: size_of::<Shape>() }
    }

    /// Adds an outline. `b` is a box that holds its points once `m` has taken them to the device.
    pub fn add(&mut self, path: Arc<Path>, m: Matrix, b: &Rect) {
        let h = &mut self.hull;
        *h = [h[0].min(b.x0), h[1].min(b.y0), h[2].max(b.x1), h[3].max(b.y1)];
        // A curve is cut into more pieces the larger it is drawn: about as the root of its size.
        let size = (b.x1 - b.x0).max(b.y1 - b.y0);
        let pieces = 1.0 + 0.5 * if size > 0.0 { size.min(4096.0).sqrt() } else { 0.0 };
        self.bytes = self.bytes.saturating_add((path.pts.len() as f64 * 24.0 * pieces) as usize);
        self.parts.push((path, m));
    }

    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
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
    pub fn feed(&self, r: &mut Raster) {
        r.begin(self.lim);
        for (path, m) in &self.parts {
            path.fill_into(m, r);
        }
    }

    /// The shape, or `None` when nothing would be painted. The same whoever makes it.
    pub fn make(&self, r: &mut Raster) -> Option<Shape> {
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
        let (mut some, mut none, mut whole) = (0, 0, 0);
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
            let got = later.make(&mut later_on);
            let told = later.bounds();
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
        assert!(some > 2000 && none > 20 && whole > 100, "{some} shapes, {none} empty, {whole} in sight");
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
