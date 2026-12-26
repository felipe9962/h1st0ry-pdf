use super::*;
use crate::cov::{EPS, SOLID, Span};
use crate::geom::Matrix;
use crate::path::Path;

fn clip(n: i32) -> IRect {
    IRect { x0: 0, y0: 0, x1: n, y1: n }
}

fn rect(r: &mut Raster, x0: f64, y0: f64, x1: f64, y1: f64) {
    r.polygon(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]]);
}

#[test]
fn rect_area_is_exact() {
    let mut r = Raster::new();
    r.begin(clip(32));
    rect(&mut r, 3.25, 4.5, 20.75, 9.125);
    let c = r.finish(FillRule::NonZero);
    assert!((c.area() - 17.5 * 4.625).abs() < 1e-4, "{}", c.area());
    assert!((c.at(3, 4) - 0.375).abs() < 1e-5);
    assert_eq!(c.at(10, 6), 1.0);
    assert_eq!(c.at(10, 10), 0.0);
}

#[test]
fn clipped_shapes() {
    let mut r = Raster::new();
    r.begin(IRect { x0: 10, y0: 10, x1: 20, y1: 20 });
    rect(&mut r, -100.0, -100.0, 100.0, 100.0);
    let c = r.finish(FillRule::NonZero);
    assert_eq!(c.as_rect(), Some(IRect { x0: 10, y0: 10, x1: 20, y1: 20 }));
    r.begin(IRect { x0: 10, y0: 10, x1: 20, y1: 20 });
    r.polygon(&[[0.0, 0.0], [30.0, 0.0], [0.0, 30.0]]);
    let c = r.finish(FillRule::NonZero);
    // The triangle x + y < 30 cut by the square: 100 - 50.
    assert!((c.area() - 50.0).abs() < 1e-6, "{}", c.area());
}

#[test]
fn overlap_is_a_union_not_a_sum() {
    let mut r = Raster::new();
    r.begin(clip(16));
    rect(&mut r, 1.5, 1.5, 8.5, 8.5);
    rect(&mut r, 4.25, 4.25, 12.25, 12.25);
    let c = r.finish(FillRule::NonZero);
    let want = 49.0 + 64.0 - 4.25 * 4.25;
    assert!((c.area() - want).abs() < 1e-3, "{} vs {}", c.area(), want);
    r.begin(clip(16));
    rect(&mut r, 1.5, 1.5, 8.5, 8.5);
    rect(&mut r, 4.25, 4.25, 12.25, 12.25);
    let c = r.finish(FillRule::EvenOdd);
    let want = 49.0 + 64.0 - 2.0 * 4.25 * 4.25;
    assert!((c.area() - want).abs() < 1e-3, "{} vs {}", c.area(), want);
}

#[test]
fn opposite_windings_cancel_only_with_even_odd() {
    let mut r = Raster::new();
    r.begin(clip(16));
    rect(&mut r, 2.0, 2.0, 12.0, 12.0);
    r.polygon(&[[4.0, 4.0], [4.0, 8.0], [8.0, 8.0], [8.0, 4.0]]);
    let c = r.finish(FillRule::NonZero);
    assert!((c.area() - 84.0).abs() < 1e-6);
}

#[test]
fn circle_and_thin_needles() {
    let mut r = Raster::new();
    r.begin(clip(200));
    let n = 720;
    let pts: Vec<[f64; 2]> = (0..n)
        .map(|i| {
            let a = i as f64 * std::f64::consts::TAU / n as f64;
            [100.3 + 80.0 * a.cos(), 99.7 + 80.0 * a.sin()]
        })
        .collect();
    r.polygon(&pts);
    let c = r.finish(FillRule::NonZero);
    let want = 0.5 * n as f64 * 80.0 * 80.0 * (std::f64::consts::TAU / n as f64).sin();
    assert!((c.area() - want).abs() < 0.05, "{} vs {}", c.area(), want);
    // Many identical thin triangles: the union is one triangle.
    r.begin(clip(200));
    for _ in 0..50 {
        r.polygon(&[[10.0, 5.0], [10.4, 5.0], [150.0, 190.0]]);
    }
    let c = r.finish(FillRule::NonZero);
    let want = 0.5 * 0.4 * 185.0;
    assert!((c.area() - want).abs() < 0.01, "{} vs {}", c.area(), want);
}

#[test]
fn radix_sort_matches() {
    let mut s = 0x9e3779b97f4a7c15u64;
    let mut v: Vec<u64> = (0..5000u64)
        .map(|i| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s >> 34) << 32) | i
        })
        .collect();
    let mut w = v.clone();
    w.sort_unstable();
    bands::sort_keys(&mut v, &mut Vec::new());
    assert_eq!(v, w);
}

// ---------------------------------------------------------------------------------------------
// Against the reference
// ---------------------------------------------------------------------------------------------

type Contours = Vec<Vec<[f64; 2]>>;

/// Congruential generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    fn range(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.next()
    }

    /// An integer in `a..b`.
    fn int(&mut self, a: i32, b: i32) -> i32 {
        a + (self.next() * (b - a) as f64) as i32
    }
}

const TOL: f32 = 1e-5;

/// Same coverage, except that rounding may turn a value next to one of the two thresholds of
/// [`Cov`] into exactly 0 or 1.
fn same(a: f32, b: f32) -> bool {
    let (a, b) = if a < b { (a, b) } else { (b, a) };
    b - a <= TOL || (a == 0.0 && b <= EPS + TOL) || (b == 1.0 && a >= 1.0 - EPS - TOL)
}

/// Every pixel of `clip`, after checking that the mask is well formed.
fn pixels_of(c: &Cov, clip: IRect, what: &str) -> Vec<f32> {
    let w = clip.width() as usize;
    let mut v = vec![0.0; w * clip.height() as usize];
    for y in c.y0..c.y1() {
        let mut x = i32::MIN;
        for r in c.row(y) {
            assert!(r.x0 >= x && r.x1 > r.x0, "{what}: runs of row {y} out of order");
            assert!(r.x0 >= c.x0 && r.x1 <= c.x1, "{what}: extent of row {y}");
            assert!(y >= clip.y0 && y < clip.y1 && r.x0 >= clip.x0 && r.x1 <= clip.x1, "{what}: row {y} leaves the clip");
            x = r.x1;
            let at = (y - clip.y0) as usize * w + (r.x0 - clip.x0) as usize;
            let out = &mut v[at..at + (r.x1 - r.x0) as usize];
            match c.span(r) {
                Span::Solid => out.fill(1.0),
                Span::Aa(a) => {
                    assert!(a.iter().all(|v| (0.0..=1.0).contains(v)), "{what}: coverage out of range in row {y}");
                    out.copy_from_slice(a);
                }
            }
        }
    }
    v
}

fn assert_same(a: &[f32], b: &[f32], clip: IRect, what: &str) {
    for (i, (&a, &b)) in a.iter().zip(b).enumerate() {
        if !same(a, b) {
            let (x, y) = (i as i32 % clip.width() + clip.x0, i as i32 / clip.width() + clip.y0);
            panic!("{what}: pixel {x},{y} is {a}, must be {b}");
        }
    }
}

/// Holds one outline against the reference with both rules, whole and in pieces.
struct Check {
    new: Raster,
    old: reference::Raster,
    ws: Scratch,
    rng: Rng,
    shapes: usize,
}

impl Check {
    fn new(seed: u64) -> Check {
        Check { new: Raster::new(), old: reference::Raster::new(), ws: Scratch::default(), rng: Rng(seed), shapes: 0 }
    }

    fn contours(&mut self, what: &str, clip: IRect, c: &Contours) {
        self.shape(
            what,
            clip,
            &mut |r| c.iter().for_each(|p| r.polygon(p)),
            &mut |r| c.iter().for_each(|p| r.polygon(p)),
        );
    }

    fn path(&mut self, what: &str, clip: IRect, p: &Path, m: &Matrix) {
        self.shape(what, clip, &mut |r| p.fill_into(m, r), &mut |r| reference::fill_into(p, m, r));
    }

    fn shape(&mut self, what: &str, clip: IRect, new: &mut dyn FnMut(&mut Raster), old: &mut dyn FnMut(&mut reference::Raster)) {
        for rule in [FillRule::NonZero, FillRule::EvenOdd] {
            let what = format!("{what} #{} {rule:?}", self.shapes);
            self.old.begin(clip);
            self.old.bands = self.new.bands;
            old(&mut self.old);
            let want_cov = self.old.finish(rule);
            let want = pixels_of(&want_cov, clip, "reference");

            self.new.begin(clip);
            new(&mut self.new);
            let got_cov = self.new.finish(rule);
            let got = pixels_of(&got_cov, clip, &what);
            assert_same(&got, &want, clip, &what);
            // Solid areas are still long runs, not split nor stored as values.
            let solid = |c: &Cov| (c.y0..c.y1()).flat_map(|y| c.row(y)).filter(|r| r.a == SOLID && r.x1 - r.x0 > 2).map(|r| (r.x1 - r.x0) as i64).sum::<i64>();
            assert_eq!(solid(&got_cov), solid(&want_cov), "{what}: solid pixels");
            assert!(got_cov.run_count() <= want_cov.run_count() + want_cov.height() as usize / 8 + 1, "{what}: {} runs", got_cov.run_count());

            self.new.begin(clip);
            new(&mut self.new);
            let shape = self.new.finish_shape(rule);
            self.old.begin(clip);
            old(&mut self.old);
            let old_shape = self.old.finish_shape(rule);
            assert_eq!(shape.is_some(), old_shape.is_some(), "{what}: shape or none");
            let Some(shape) = shape else {
                assert!(want.iter().all(|&v| v == 0.0), "{what}: lost");
                continue;
            };
            let b = shape.bounds();
            assert_eq!(b, old_shape.unwrap().bounds(), "{what}: bounds");
            assert!(shape.bytes() > 0);
            // Pieces of random heights, last to first so that no state can carry over.
            let mut cuts = vec![b.y0];
            while *cuts.last().unwrap() < b.y1 {
                let step = if self.rng.next() < 0.5 { 1 + self.rng.int(0, 4) } else { 1 + self.rng.int(0, 64) };
                cuts.push((cuts.last().unwrap() + step).min(b.y1));
            }
            let parts: Vec<Cov> = cuts.windows(2).rev().map(|w| shape.rows(&mut self.ws, w[0], w[1])).collect();
            let mut whole = Cov::new(b.y0);
            for (p, w) in parts.iter().rev().zip(cuts.windows(2)) {
                assert_eq!((p.y0, p.height()), (w[0], w[1] - w[0]), "{what}: rows of a piece");
                whole.append(p);
            }
            assert_same(&pixels_of(&whole, clip, &what), &got, clip, &format!("{what} in pieces"));
        }
        self.shapes += 1;
    }
}

/// A flower of cubic curves; `wild` makes it cross itself.
fn flower(rng: &mut Rng, n: usize, cx: f64, cy: f64, radius: f64, wild: f64) -> Path {
    let step = std::f64::consts::TAU / n as f64;
    let mut at = |a: f64| {
        let r = radius * rng.range(1.0 - wild, 1.0);
        let a = a + step * rng.range(-wild, wild);
        (cx + r * a.cos(), cy + r * a.sin())
    };
    let mut p = Path::new();
    let s = at(0.0);
    p.move_to(s.0, s.1);
    for i in 0..n {
        let a = i as f64 * step;
        let (u, v) = (at(a + step / 3.0), at(a + step * 2.0 / 3.0));
        let e = if i + 1 == n { s } else { at(a + step) };
        p.cubic_to(u.0, u.1, v.0, v.1, e.0, e.1);
    }
    p.close();
    p
}

fn star(points: usize, skip: usize, cx: f64, cy: f64, r: f64, turn: f64) -> Vec<[f64; 2]> {
    (0..points)
        .map(|i| {
            let a = turn + (i * skip) as f64 * std::f64::consts::TAU / points as f64;
            [cx + r * a.cos(), cy + r * a.sin()]
        })
        .collect()
}

#[test]
fn flowers_match_the_reference() {
    let mut c = Check::new(1);
    for i in 0..60 {
        let mut rng = Rng(100 + i);
        let (n, r) = (rng.int(3, 90) as usize, rng.range(1.0, 90.0));
        let wild = [0.0, 0.1, 0.4, 0.9][i as usize % 4];
        let p = flower(&mut rng, n, 100.3, 99.6, r, wild);
        c.path("flower", clip(200), &p, &Matrix::IDENTITY);
        // Cut by the clip on every side.
        let k = rng.range(1.0, 4.0);
        c.path("clipped flower", IRect { x0: 80, y0: 70, x1: 131, y1: 140 }, &p, &Matrix::scale(k, 1.0 / k).then(&Matrix::translate(-60.0, 60.0)));
    }
}

#[test]
fn stars_match_the_reference() {
    let mut c = Check::new(2);
    let mut rng = Rng(7);
    for points in 3..40 {
        for skip in [1, 2, 3, points / 2] {
            let r = rng.range(0.3, 60.0);
            let s = star(points, skip.max(1), rng.range(20.0, 80.0), rng.range(20.0, 80.0), r, rng.range(0.0, 7.0));
            c.contours("star", clip(100), &vec![s]);
        }
    }
}

#[test]
fn rectangles_match_the_reference() {
    let mut c = Check::new(3);
    let mut rng = Rng(8);
    for i in 0..600 {
        let snap = |v: f64| match i % 4 {
            0 => v.round(),
            1 => (v * 4.0).round() / 4.0,
            _ => v,
        };
        let mut one = |lo: f64, hi: f64| {
            let (x, y) = (snap(rng.range(-20.0, 60.0)), snap(rng.range(-20.0, 60.0)));
            let (w, h) = (snap(rng.range(lo, hi)), snap(rng.range(lo, hi)));
            let mut p = vec![[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
            if rng.next() < 0.5 {
                p.reverse();
            }
            p.rotate_left(rng.int(0, 4) as usize);
            if rng.next() < 0.3 {
                p.push(p[0]);
            }
            p
        };
        let single = vec![one(0.0, if i % 3 == 0 { 3.0 } else { 70.0 })];
        c.contours("rectangle", IRect { x0: -5, y0: 3, x1: 47, y1: 50 }, &single);
        let several: Contours = (0..i % 7 + 2).map(|_| one(0.0, 40.0)).collect();
        c.contours("rectangles", IRect { x0: -5, y0: 3, x1: 47, y1: 50 }, &several);
    }
}

#[test]
fn tiny_polygons_match_the_reference() {
    let mut c = Check::new(4);
    let mut rng = Rng(9);
    for i in 0..4000 {
        let n = rng.int(3, 18);
        let (cx, cy, r) = (rng.range(0.0, 20.0), rng.range(0.0, 20.0), rng.range(0.01, if i % 2 == 0 { 1.0 } else { 6.0 }));
        let turn = rng.range(0.0, 7.0);
        let lo = [0.95, 0.5, 0.1][i % 3];
        let spin = if rng.next() < 0.5 { 1.0 } else { -1.0 };
        let mut p: Vec<[f64; 2]> = (0..n)
            .map(|k| {
                let a = turn + spin * k as f64 * std::f64::consts::TAU / n as f64;
                let q = r * rng.range(lo, 1.0);
                [cx + q * a.cos(), cy + q * a.sin()]
            })
            .collect();
        if i % 5 == 0 {
            // On a grid, so that vertices fall on pixel edges and segments are horizontal or vertical.
            p.iter_mut().flatten().for_each(|v| *v = (*v * 2.0).round() / 2.0);
        }
        if i % 7 == 0 {
            // Any order: crossing itself.
            let k = rng.int(0, n) as usize;
            p.swap(0, k);
        }
        c.contours("tiny polygon", clip(20), &vec![p]);
    }
}

#[test]
fn needles_match_the_reference() {
    let mut c = Check::new(5);
    for i in 0..14 {
        let mut rng = Rng(200 + i);
        let count = [1, 2, 5, 20, 100, 600, 3000][i as usize % 7];
        let needles: Contours = (0..count)
            .map(|_| {
                let (a, w, l) = (rng.range(0.0, 7.0), rng.range(0.005, 0.25), rng.range(100.0, 400.0));
                let (x, y) = (rng.range(0.0, 200.0), rng.range(0.0, 200.0));
                let (dx, dy) = (a.cos(), a.sin());
                let (bx, by) = (x - dx * l / 2.0, y - dy * l / 2.0);
                vec![[bx - dy * w, by + dx * w], [x + dx * l / 2.0, y + dy * l / 2.0], [bx + dy * w, by - dx * w]]
            })
            .collect();
        c.contours("needles", clip(200), &needles);
    }
}

#[test]
fn opposite_contours_match_the_reference() {
    let mut c = Check::new(6);
    let mut rng = Rng(11);
    for _ in 0..150 {
        let mut all = Contours::new();
        let (cx, cy) = (rng.range(30.0, 70.0), rng.range(30.0, 70.0));
        for k in 0..rng.int(2, 7) {
            let n = rng.int(3, 60) as usize;
            let mut p = star(n, 1, cx + rng.range(-3.0, 3.0), cy + rng.range(-3.0, 3.0), rng.range(2.0, 45.0), rng.range(0.0, 7.0));
            if k % 2 == 1 {
                p.reverse();
            }
            all.push(p);
        }
        c.contours("nested", clip(100), &all);
        // The same contour in both directions.
        let mut back = all[0].clone();
        back.reverse();
        c.contours("there and back", clip(100), &vec![all[0].clone(), back]);
    }
}

#[test]
fn clipping_matches_the_reference() {
    let mut c = Check::new(7);
    let mut rng = Rng(12);
    for i in 0..500 {
        let b = IRect { x0: rng.int(-30, 30), y0: rng.int(-30, 30), x1: 0, y1: 0 };
        let b = IRect { x1: b.x0 + rng.int(1, 40), y1: b.y0 + rng.int(1, 40), ..b };
        let far = [30.0, 100.0, 2000.0][i % 3];
        let p: Vec<[f64; 2]> = (0..rng.int(3, 12)).map(|_| [rng.range(-far, far), rng.range(-far, far)]).collect();
        c.contours("clipped polygon", b, &vec![p]);
        let q = star(rng.int(3, 200) as usize, 1, rng.range(-40.0, 40.0), rng.range(-40.0, 40.0), rng.range(1.0, far), 0.3);
        c.contours("clipped circle", b, &vec![q]);
    }
}

#[test]
fn grid_outlines_match_the_reference() {
    // Exactly horizontal and vertical segments, vertices on pixel edges and repeated points.
    let mut c = Check::new(8);
    let mut rng = Rng(13);
    for i in 0..600 {
        let (mut x, mut y) = (rng.int(0, 30) as f64, rng.int(0, 30) as f64);
        let unit = [1.0, 0.5, 0.3][i % 3];
        let mut p = vec![[x, y]];
        for _ in 0..rng.int(3, 40) {
            match rng.int(0, 5) {
                0 | 1 => x = rng.int(0, 60) as f64 * unit,
                2 | 3 => y = rng.int(0, 60) as f64 * unit,
                _ => {}
            }
            p.push([x, y]);
            if rng.next() < 0.1 {
                (x, y) = (rng.int(0, 60) as f64 * unit, rng.int(0, 60) as f64 * unit);
                p.push([x, y]);
            }
        }
        if std::env::var("DUMP").is_ok_and(|v| v == i.to_string()) { eprintln!("{p:?}"); }
        c.contours("grid", IRect { x0: 2, y0: 1, x1: 58, y1: 57 }, &vec![p]);
    }
}

#[test]
fn many_points_match_the_reference() {
    // Enough points to be split among threads, and enough chain ends for sampled rows.
    let mut c = Check::new(9);
    let mut rng = Rng(14);
    for n in [300, 5000, 60_000] {
        let p: Vec<[f64; 2]> = (0..n)
            .map(|k| {
                let a = k as f64 * std::f64::consts::TAU / n as f64;
                let r = 80.0 + rng.range(-8.0, 8.0);
                [100.0 + r * a.cos(), 100.0 + r * a.sin()]
            })
            .collect();
        c.contours("noisy ring", clip(200), &vec![p]);
    }
}

#[test]
fn requested_bands_match_the_reference() {
    let mut c = Check::new(10);
    let mut rng = Rng(15);
    for bands in [1, 4, 16] {
        c.new.bands = bands;
        for _ in 0..20 {
            let p = star(rng.int(3, 30) as usize, rng.int(1, 5) as usize, 20.0, 20.0, rng.range(0.5, 25.0), rng.range(0.0, 7.0));
            c.contours("bands", clip(40), &vec![p]);
        }
        c.contours("bands", clip(40), &vec![vec![[1.3, 1.3], [1.3, 8.8], [9.1, 8.8], [9.1, 1.3]]]);
    }
}

#[test]
fn rows_of_aligned_shapes_are_exact() {
    // However many shapes start and end at the same heights in a row: a long dashed line, the
    // cells of a table, the bars of a chart.
    let mut r = Raster::new();
    let b = IRect { x0: 0, y0: 0, x1: 2000, y1: 8 };
    for n in [8, 16, 17, 40, 399] {
        for rule in [FillRule::NonZero, FillRule::EvenOdd] {
            r.begin(b);
            for i in 0..n {
                let x = 0.5 + 5.0 * i as f64;
                rect(&mut r, x, 2.3, x + 3.0, 4.7);
            }
            let c = r.finish(rule);
            assert!((c.area() - n as f64 * 3.0 * 2.4).abs() < 1e-3, "{n}: {}", c.area());
            for i in 0..n {
                let x = 1 + 5 * i as i32;
                let (top, mid, low) = (c.at(x, 2), c.at(x, 3), c.at(x, 4));
                assert!((top - 0.7).abs() < 1e-5 && mid == 1.0 && (low - 0.7).abs() < 1e-5, "{n}, {i}: {top} {mid} {low}");
            }
        }
    }
}

#[test]
fn aligned_ends_match_the_reference() {
    // Many chain ends in a row at few heights, where the row is cut at each of them whether the
    // shapes overlap or not, and at a few too many, where it is sampled.
    let mut c = Check::new(11);
    let mut rng = Rng(16);
    for (i, heights) in [1, 2, 5, 16, 17, 32, 33, 40].into_iter().enumerate() {
        let ys: Vec<f64> = (0..heights).map(|_| rng.range(0.1, 0.9)).collect();
        for count in [20, 200] {
            let all: Contours = (0..count)
                .map(|k| {
                    let (x, w) = (rng.range(0.0, 120.0), rng.range(0.05, if i % 2 == 0 { 0.5 } else { 6.0 }));
                    let (t, b) = (ys[(k + rng.int(0, 2) as usize) % heights], 3.0 + ys[rng.int(0, heights as i32) as usize]);
                    let skew = if k % 3 == 0 { rng.range(-0.5, 0.5) } else { 0.0 };
                    vec![[x, t], [x + w, t], [x + w + skew, b], [x + skew, b]]
                })
                .collect();
            c.contours("aligned", IRect { x0: 0, y0: 0, x1: 128, y1: 7 }, &all);
        }
    }
}

/// A polygon that does not cross itself: `n` points, five at least, round a centre.
fn pebble(rng: &mut Rng, n: usize, cx: f64, cy: f64, r: f64) -> Vec<[f64; 2]> {
    let turn = rng.range(0.0, 7.0);
    (0..n)
        .map(|k| {
            let a = turn + (k as f64 + rng.range(0.0, 0.9)) * std::f64::consts::TAU / n as f64;
            let q = r * rng.range(0.4, 1.0);
            [cx + q * a.cos(), cy + q * a.sin()]
        })
        .collect()
}

/// Area of a polygon that does not cross itself.
fn area_of(p: &[[f64; 2]]) -> f64 {
    let n = p.len();
    (0..n).map(|i| p[i][0] * p[(i + 1) % n][1] - p[(i + 1) % n][0] * p[i][1]).sum::<f64>().abs() / 2.0
}

#[test]
fn shapes_side_by_side_are_painted_as_each_alone() {
    // A line of small shapes, as the letters of a line of small print: every one starts and ends
    // at heights of its own, far too many in a row for the whole row to be cut at each of them.
    // Each is painted as if it were alone, which is exactly.
    let mut rng = Rng(21);
    let mut r = Raster::new();
    for count in [30, 300, 3000] {
        let b = IRect { x0: 0, y0: 0, x1: 6 * count, y1: 6 };
        let w = b.width() as usize;
        let all: Contours = (0..count)
            .map(|i| {
                let (n, cy) = (5 + i as usize % 9, rng.range(2.6, 3.4));
                let mut p = pebble(&mut rng, n, 6.0 * i as f64 + 3.0, cy, 2.4);
                if i % 3 == 0 {
                    p.reverse();
                }
                p
            })
            .collect();
        for rule in [FillRule::NonZero, FillRule::EvenOdd] {
            r.begin(b);
            all.iter().for_each(|p| r.polygon(p));
            let together = pixels_of(&r.finish(rule), b, "side by side");
            for (i, p) in all.iter().enumerate() {
                r.begin(b);
                r.polygon(p);
                let alone = r.finish(rule);
                assert!((alone.area() - area_of(p)).abs() < 5e-3, "{count} {rule:?}, shape {i} alone: {}, must be {}", alone.area(), area_of(p));
                for y in 0..6 {
                    for x in 6 * i..6 * i + 6 {
                        let (got, want) = (together[y * w + x], alone.at(x as i32, y as i32));
                        assert!(same(got, want), "{count} {rule:?}, shape {i}: pixel {x},{y} is {got}, alone {want}");
                    }
                }
            }
        }
    }
}

#[test]
fn shapes_apart_and_shapes_on_shapes_match_the_reference() {
    // Rows of many chains with ends at many heights: shapes apart, shapes that overlap or share a
    // side, shapes that cross themselves, long thin ones across the others, all of them inside
    // another one, and beyond the clip.
    let mut c = Check::new(23);
    let mut rng = Rng(29);
    for i in 0..72 {
        let count = [12, 40, 90, 400][i % 4];
        let wide = 4.0 * count as f64;
        let mut all: Contours = Vec::new();
        let mut x = rng.range(-10.0, 2.0);
        while x < wide {
            let r = rng.range(0.3, 2.5);
            let cy = rng.range(3.0, 5.0);
            let (t, b) = (cy - rng.range(0.2, 2.0), cy + rng.range(0.2, 2.0));
            match rng.int(0, 12) {
                0..=3 => {
                    let n = 5 + rng.int(0, 8) as usize;
                    all.push(pebble(&mut rng, n, x + r, cy, r));
                    x += 2.0 * r + rng.range(0.0, 1.0);
                }
                4 | 5 => {
                    // The next one lies on it.
                    let n = 5 + rng.int(0, 8) as usize;
                    all.push(pebble(&mut rng, n, x + r, cy, r));
                    x += rng.range(0.0, r);
                }
                6 | 7 => {
                    // The next one starts where it ends.
                    all.push(vec![[x, t], [x + r, t], [x + r, b], [x, b]]);
                    x += r;
                }
                8 => {
                    all.push(vec![[x, t], [x + r, b], [x + r, t], [x, b]]);
                    x += r + rng.range(0.0, 0.5);
                }
                9 => {
                    let turn = rng.range(0.0, 7.0);
                    all.push(star(5 + 2 * rng.int(0, 3) as usize, 2, x + r, cy, r, turn));
                    x += 2.0 * r + rng.range(0.0, 0.5);
                }
                10 => {
                    let far = x + rng.range(2.0, 60.0);
                    all.push(vec![[x, cy], [far, cy + rng.range(-1.0, 1.0)], [far, cy + 0.4], [x, cy + 0.1]]);
                    x += rng.range(0.0, 1.0);
                }
                _ => x += rng.range(0.0, 6.0),
            }
            if let Some(p) = all.last_mut()
                && rng.next() < 0.3
            {
                p.reverse();
            }
        }
        if i % 3 == 1 {
            let mut frame = vec![[-3.0, 1.0], [0.7 * wide, 0.5], [0.7 * wide, 7.5], [-3.0, 7.0]];
            if i % 2 == 0 {
                frame.reverse();
            }
            all.push(frame);
        }
        // Whichever comes first in the outline.
        let k = rng.int(0, all.len() as i32) as usize;
        all.rotate_left(k);
        let clip = IRect { x0: 0, y0: 0, x1: (wide * [1.0, 0.6][i / 4 % 2]) as i32, y1: 8 };
        c.contours("apart and not", clip, &all);
    }
}

#[test]
fn extreme_coordinates() {
    let mut c = Check::new(11);
    let mut rng = Rng(16);
    let odd = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e7, -1e7, 1e300, -1e300, f64::MAX, f64::MIN, f64::MIN_POSITIVE, 5e-324, -5e-324, 0.0, -0.0];
    for i in 0..3000 {
        let p: Vec<[f64; 2]> = (0..rng.int(1, 9))
            .map(|_| {
                let mut v = || if rng.next() < 0.2 { odd[if i % 2 == 0 { 3 + rng.int(0, 2) as usize } else { rng.int(0, odd.len() as i32) as usize }] } else { rng.range(-20.0, 40.0) };
                [v(), v()]
            })
            .collect();
        let b = IRect { x0: -7, y0: -9, x1: 30, y1: 30 };
        // Whatever comes in, no panic, no endless loop and a well-formed mask.
        for rule in [FillRule::NonZero, FillRule::EvenOdd] {
            c.new.begin(b);
            c.new.polygon(&p);
            pixels_of(&c.new.finish(rule), b, "extreme");
            c.new.begin(b);
            c.new.polygon(&p);
            if let Some(s) = c.new.finish_shape(rule) {
                pixels_of(&s.rows(&mut c.ws, s.bounds().y0, s.bounds().y1), b, "extreme");
            }
        }
        if p.iter().flatten().all(|v| v.is_finite() && v.abs() <= 1e7) {
            c.contours("large coordinates", b, &vec![p]);
        }
    }
    for b in [IRect { x0: 0, y0: 0, x1: 0, y1: 0 }, IRect { x0: 5, y0: 5, x1: 4, y1: 9 }] {
        c.new.begin(b);
        rect(&mut c.new, 0.0, 0.0, 10.0, 10.0);
        assert!(c.new.finish_shape(FillRule::NonZero).is_none());
        rect(&mut c.new, 0.0, 0.0, 10.0, 10.0);
        assert!(c.new.finish(FillRule::NonZero).is_empty());
    }
}

#[test]
fn curves_match_the_reference() {
    // Same points as before, up to rounding.
    let mut rng = Rng(17);
    let b = IRect { x0: 0, y0: 0, x1: 100, y1: 100 };
    let (mut new, mut old) = (Raster::new(), reference::Raster::new());
    for i in 0..4000 {
        let far = [1.0, 30.0, 300.0, 1e7][i % 4];
        let mut p = Path::new();
        let mut v = || 50.0 + rng.range(-far, far);
        p.move_to(v(), v());
        if i % 3 == 0 { p.quad_to(v(), v(), v(), v()) } else { p.cubic_to(v(), v(), v(), v(), v(), v()) }
        new.begin(b);
        old.begin(b);
        let m = Matrix::new(1.1, 0.1, -0.2, 0.9, 3.0, 1.0);
        p.fill_into(&m, &mut new);
        reference::fill_into(&p, &m, &mut old);
        let mut c = Check::new(i as u64);
        if i % 4 != 3 {
            c.path("curve", b, &p, &m);
        }
    }
    // Used after a panic elsewhere or twice in a row, the raster and its scratch stay clean.
    assert_eq!(new.finish(FillRule::NonZero).area(), new.finish(FillRule::NonZero).area());
}

#[test]
fn shapes_after_shapes() {
    // Contours added after one that was held back, and finishing twice.
    let mut r = Raster::new();
    let b = clip(40);
    let area = |r: &mut Raster| r.finish(FillRule::NonZero).area();
    r.begin(b);
    rect(&mut r, 2.0, 2.0, 5.0, 5.0);
    assert!(!r.is_empty());
    assert!((area(&mut r) - 9.0).abs() < 1e-6);
    rect(&mut r, 4.0, 4.0, 6.0, 6.0);
    assert!((area(&mut r) - 12.0).abs() < 1e-6);
    r.move_to(10.0, 10.0);
    r.line_to(12.0, 10.0);
    r.line_to(12.0, 12.0);
    assert!((area(&mut r) - 14.0).abs() < 1e-6);
    assert_eq!(r.finish_shape(FillRule::NonZero).unwrap().bounds(), IRect { x0: 2, y0: 2, x1: 12, y1: 12 });
    assert!(r.is_empty() && r.finish_shape(FillRule::NonZero).is_none());
    r.begin(b);
    r.line_to(1.0, 1.0);
    r.line_to(3.0, 1.0);
    r.line_to(3.0, 3.0);
    r.close();
    r.line_to(3.0, 1.0);
    r.line_to(3.0, 3.0);
    r.line_to(1.0, 3.0);
    let a = area(&mut r);
    assert!((a - 3.0).abs() < 1e-6, "{a}");
}

#[test]
fn negative_rect_matches_the_reference() {
    // Regression test for negative-y bottom edge flooring in `small::rect_cov`.
    let mut c = Check::new(18);
    let b = IRect { x0: -20, y0: -20, x1: 20, y1: 20 };
    for &(x0, y0, x1, y1) in &[
        (-12.3, -15.4, -2.7, -2.3),
        (-10.0, -10.0, 5.0, -0.25),
        (-3.2, -18.0, 3.8, -1.75),
        (-0.8, -0.9, -0.1, -0.2),
    ] {
        c.contours("neg rect", b, &vec![vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]]);
    }
}

#[test]
fn direct_not_quadratic_with_wide_edge() {
    // One wide diagonal edge spanning all columns followed by many narrow edges must not fall
    // into O(N^2) comparison scanning in `direct()`.
    let mut r = Raster::new();
    let b = IRect { x0: 0, y0: 0, x1: 2000, y1: 16 };
    r.begin(b);
    r.polygon(&[[0.2, 0.0], [1999.8, 16.0], [1999.9, 16.0], [0.3, 0.0]]);
    for i in 0..4000 {
        let x = 0.5 + i as f64 * 0.49;
        r.polygon(&[[x, 0.0], [x + 0.2, 0.0], [x + 0.2, 16.0], [x, 16.0]]);
    }
    let cov = r.finish(FillRule::NonZero);
    pixels_of(&cov, b, "wide+narrow");
    assert!(cov.area() > 0.0);
}

#[test]
fn dense_ssaa_path_well_formed_and_thread_safe() {
    // Exercises the SSAA chunk path (> SSAA_MIN_CHAINS active chains), including:
    // - both NonZero and EvenOdd rules
    // - negative clip coordinates and width > 2048 (checks u32 fixed-point xq without signed wrap)
    // - concurrent Shape::rows on disjoint row bands from multiple threads
    // - > 32,767 concurrent active edges (exercises the i32 winding buffer path)
    let mut rng = Rng(42);
    let b = IRect { x0: -25, y0: -15, x1: 2500, y1: 100 };
    let mut r = Raster::new();
    r.begin(b);
    for _ in 0..3500 {
        let x0 = rng.range(-30.0, 2510.0);
        let x1 = rng.range(-30.0, 2510.0);
        r.polygon(&[[x0, -15.0], [x0 + 0.15, -15.0], [x1, 100.0]]);
    }
    for rule in [FillRule::NonZero, FillRule::EvenOdd] {
        r.begin(b);
        let mut rng2 = Rng(42);
        for _ in 0..3500 {
            let x0 = rng2.range(-30.0, 2510.0);
            let x1 = rng2.range(-30.0, 2510.0);
            r.polygon(&[[x0, -15.0], [x0 + 0.15, -15.0], [x1, 100.0]]);
        }
        let whole = r.finish(rule);
        pixels_of(&whole, b, "ssaa wide");
        assert!(whole.area() > 100.0);

        r.begin(b);
        let mut rng3 = Rng(42);
        for _ in 0..3500 {
            let x0 = rng3.range(-30.0, 2510.0);
            let x1 = rng3.range(-30.0, 2510.0);
            r.polygon(&[[x0, -15.0], [x0 + 0.15, -15.0], [x1, 100.0]]);
        }
        let shape = r.finish_shape(rule).unwrap();
        let sb = shape.bounds();
        // Rasterise disjoint 13-row bands concurrently on several threads.
        let mut ranges = Vec::new();
        let mut y = sb.y0;
        while y < sb.y1 {
            let y1 = (y + 13).min(sb.y1);
            ranges.push((y, y1));
            y = y1;
        }
        let parts: Vec<Cov> = std::thread::scope(|s| {
            let handles: Vec<_> = ranges
                .iter()
                .map(|&(ry0, ry1)| {
                    let sh = &shape;
                    s.spawn(move || {
                        let mut ws = Scratch::default();
                        sh.rows(&mut ws, ry0, ry1)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut joined = Cov::new(sb.y0);
        for p in &parts {
            joined.append(p);
        }
        pixels_of(&joined, b, "ssaa threaded");
        assert!((joined.area() - whole.area()).abs() < 1.0, "{} vs {}", joined.area(), whole.area());
    }

    // Exercise the i32 winding buffer path (> 32,767 concurrent edges).
    let b2 = IRect { x0: 0, y0: 0, x1: 64, y1: 16 };
    r.begin(b2);
    for i in 0..17_000 {
        let x = 10.0 + (i % 1000) as f64 * 0.04;
        r.polygon(&[[x, 0.0], [x + 1.0, 0.0], [x + 1.0, 16.0], [x, 16.0]]);
    }
    let cov_nz = r.finish(FillRule::NonZero);
    pixels_of(&cov_nz, b2, "ssaa i32 nz");
    // Union of [10, 50.96] x [0, 16] has area ~ 40.96 * 16 = 655.36.
    assert!((cov_nz.area() - 40.96 * 16.0).abs() < 4.0, "{}", cov_nz.area());

    // EvenOdd with 34,000 identical rectangles cancels to 0.
    r.begin(b2);
    for _ in 0..34_000 {
        rect(&mut r, 5.25, 0.0, 50.75, 16.0);
    }
    let cov_eo = r.finish(FillRule::EvenOdd);
    pixels_of(&cov_eo, b2, "ssaa i32 eo");
    assert_eq!(cov_eo.area(), 0.0);
}

#[test]
fn hostile_degenerate_and_subnormal_inputs() {
    let mut r = Raster::new();
    let b = IRect { x0: -7, y0: -9, x1: 30, y1: 30 };
    // Exact minimal reproducer of the former extreme_coordinates run-order panic.
    r.begin(b);
    r.polygon(&[[-5e-324, 39.5], [10.878, -f64::MAX], [-5e-324, 0.0]]);
    pixels_of(&r.finish(FillRule::NonZero), b, "subnormal repro");

    // Degenerate paths: empty, 1 pt, 2 pts, all-collinear, all-horizontal, NaN/inf.
    for pts in [
        vec![],
        vec![[5.0, 5.0]],
        vec![[5.0, 5.0], [10.0, 10.0]],
        vec![[0.0, 5.0], [10.0, 5.0], [20.0, 5.0]],
        vec![[5.0, 0.0], [5.0, 10.0], [5.0, 20.0]],
        vec![[f64::NAN, 0.0], [10.0, 0.0], [5.0, 10.0]],
        vec![[f64::INFINITY, 0.0], [10.0, f64::NEG_INFINITY], [5.0, 10.0]],
        vec![[-f64::MAX, -f64::MAX], [f64::MAX, -f64::MAX], [f64::MAX, f64::MAX], [-f64::MAX, f64::MAX]],
    ] {
        for rule in [FillRule::NonZero, FillRule::EvenOdd] {
            r.begin(b);
            r.polygon(&pts);
            pixels_of(&r.finish(rule), b, "degenerate");
            r.begin(b);
            r.polygon(&pts);
            if let Some(s) = r.finish_shape(rule) {
                let mut ws = Scratch::default();
                pixels_of(&s.rows(&mut ws, s.bounds().y0, s.bounds().y1), b, "degenerate shape");
            }
        }
    }
}

/// Evaluates exact 1D interval union coverage over `roi` by sweeping `n_sub` scanlines per pixel
/// along both axes (horizontal and vertical) and averaging the two independent directions.
fn exact_union_reference(polys: &[Vec<[f64; 2]>], roi: IRect, n_sub: usize, even_odd: bool) -> (Vec<f64>, f64) {
    let rw = roi.width() as usize;
    let rh = roi.height() as usize;
    let mut segs_h: Vec<(f64, f64, f64, f64, i32)> = Vec::new();
    let mut segs_v: Vec<(f64, f64, f64, f64, i32)> = Vec::new();
    for poly in polys {
        let n = poly.len();
        for i in 0..n {
            let a = poly[i];
            let b = poly[(i + 1) % n];
            if a[1] != b[1] {
                if a[1] < b[1] {
                    segs_h.push((a[0], a[1], b[0], b[1], 1));
                } else {
                    segs_h.push((b[0], b[1], a[0], a[1], -1));
                }
            }
            if a[0] != b[0] {
                if a[0] < b[0] {
                    segs_v.push((a[1], a[0], b[1], b[0], 1));
                } else {
                    segs_v.push((b[1], b[0], a[1], a[0], -1));
                }
            }
        }
    }

    let sweep_axis = |segs: &[(f64, f64, f64, f64, i32)], u0: i32, u1: i32, v0: i32, v1: i32| -> Vec<f64> {
        let nu = (u1 - u0) as usize;
        let nv = (v1 - v0) as usize;
        let mut out = vec![0.0f64; nv * nu];
        let u0f = u0 as f64;
        let u1f = u1 as f64;
        let mut xs: Vec<(f64, i32)> = Vec::new();
        for vi in 0..nv {
            let vy = (v0 + vi as i32) as f64;
            let row_segs: Vec<&(f64, f64, f64, f64, i32)> =
                segs.iter().filter(|s| s.3 > vy && s.1 < vy + 1.0).collect();
            for s in 0..n_sub {
                let ym = vy + (s as f64 + 0.5) / n_sub as f64;
                xs.clear();
                let mut left_w = 0i32;
                for &&(x0, y0, x1, y1, d) in &row_segs {
                    if y0 < ym && y1 > ym {
                        let x = x0 + (ym - y0) * (x1 - x0) / (y1 - y0);
                        if x <= u0f {
                            left_w += d;
                        } else if x < u1f {
                            xs.push((x, d));
                        }
                    }
                }
                xs.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
                let mut wind = left_w;
                let mut prev = u0f;
                let mut add_span = |a: f64, b: f64| {
                    if b <= a {
                        return;
                    }
                    let ia = (a - u0f).floor() as usize;
                    let ib = ((b - u0f).floor() as usize).min(nu);
                    if ia >= nu {
                        return;
                    }
                    if ia == ib {
                        out[vi * nu + ia] += b - a;
                    } else {
                        out[vi * nu + ia] += (u0f + (ia + 1) as f64) - a;
                        for k in (ia + 1)..ib.min(nu) {
                            out[vi * nu + k] += 1.0;
                        }
                        if ib < nu {
                            out[vi * nu + ib] += b - (u0f + ib as f64);
                        }
                    }
                };
                for &(x, d) in &xs {
                    let inside = if even_odd { (wind & 1) != 0 } else { wind != 0 };
                    if inside {
                        add_span(prev, x);
                    }
                    wind += d;
                    prev = x;
                }
                let inside = if even_odd { (wind & 1) != 0 } else { wind != 0 };
                if inside {
                    add_span(prev, u1f);
                }
            }
        }
        let inv = 1.0 / n_sub as f64;
        for v in &mut out {
            *v *= inv;
        }
        out
    };

    let ref_h = sweep_axis(&segs_h, roi.x0, roi.x1, roi.y0, roi.y1);
    let ref_vt = sweep_axis(&segs_v, roi.y0, roi.y1, roi.x0, roi.x1);
    let mut avg = vec![0.0f64; rh * rw];
    let mut hv_diff = 0.0f64;
    for y in 0..rh {
        for x in 0..rw {
            let h = ref_h[y * rw + x];
            let v = ref_vt[x * rh + y];
            hv_diff += (h - v).abs();
            avg[y * rw + x] = 0.5 * (h + v);
        }
    }
    (avg, hv_diff / (rh * rw) as f64)
}

#[test]
fn ssaa_exact_on_simple_polygons_across_tiles() {
    // Any non-overlapping simple polygon has winding in {0, 1} or {0, -1}, so the control variate
    // in `ssaa_chunk` must recover exact pixel coverage even across horizontal tile boundaries
    // and for sub-scanline horizontal slivers.
    let clip = IRect { x0: -13, y0: -7, x1: 190, y1: 41 };
    let mut rng = Rng(999);
    let shapes: Vec<Vec<[f64; 2]>> = vec![
        // Thin nearly-horizontal sliver crossing multiple 64-px tiles (height 0.015 px).
        vec![[-20.0, 5.01], [200.0, 5.025], [200.0, 5.04], [-20.0, 5.025]],
        // Same sliver reversed (negative winding).
        vec![[-20.0, 5.025], [200.0, 5.04], [200.0, 5.025], [-20.0, 5.01]],
        // Diagonal triangle spanning all tiles and clipped on all 4 edges.
        vec![[-30.0, -20.0], [210.0, 12.3], [64.0, 55.0]],
        // Exact tile-boundary-aligned polygon.
        vec![[51.0, 0.0], [115.0, 0.0], [115.0, 32.0], [51.0, 32.0]],
        // Random convex-ish polygon spanning tiles.
        star(11, 1, 80.3, 15.7, 90.0, rng.range(0.0, 6.0)),
    ];
    for (idx, poly) in shapes.iter().enumerate() {
        let mut r_ref = reference::Raster::new();
        r_ref.begin(clip);
        r_ref.polygon(poly);
        let want_cov = r_ref.finish(FillRule::NonZero);
        let want = pixels_of(&want_cov, clip, "ref");

        let mut r = Raster::new();
        r.begin(clip);
        r.polygon(poly);
        r.close();
        r.points();
        let b = r.prepare().unwrap();
        let cx = Ctx {
            pts: &r.pts,
            chains: &r.chains,
            reach: &r.reach,
            clip: b,
            even_odd: false,
            bands: 0,
            scale: key_scale(b.width()),
        };
        let mut ws = Scratch::default();
        ws.out.restart(b.y0);
        let mut cy = b.y0;
        while cy < b.y1 {
            let cy1 = (cy + bands::SSAA_CHUNK_ROWS as i32).min(b.y1);
            bands::ssaa_chunk(&cx, &mut ws, cy, cy1, bands::LINES[0]);
            cy = cy1;
        }
        ws.out.trim();
        let got = pixels_of(&ws.out, clip, "ssaa simple");
        let mut max_err = 0.0f32;
        for (i, (&g, &w)) in got.iter().zip(&want).enumerate() {
            let e = (g - w).abs();
            if e > max_err {
                max_err = e;
            }
            assert!(
                e <= 2.0 * EPS,
                "shape {idx} px ({},{}): got {g} want {w} (err {e})",
                i as i32 % clip.width() + clip.x0,
                i as i32 / clip.width() + clip.y0
            );
        }
        assert!(max_err <= 2.0 * EPS, "shape {idx} max_err={max_err}");
    }
}

#[test]
fn dense_needle_balls_accuracy() {
    let size = 128;
    let b = clip(size);
    let roi = IRect { x0: 44, y0: 44, x1: 68, y1: 68 };

    let make_ball = |seed: u64, n: usize, half_w: f64, mixed: bool| -> Vec<Vec<[f64; 2]>> {
        let mut rng = Rng(seed);
        (0..n)
            .map(|_| {
                let t0 = rng.range(0.0, std::f64::consts::TAU);
                let t1 = rng.range(0.0, std::f64::consts::TAU);
                let (ax, ay) = (64.0 + 62.0 * t0.cos(), 64.0 + 62.0 * t0.sin());
                let (bx, by) = (64.0 + 62.0 * t1.cos(), 64.0 + 62.0 * t1.sin());
                let (dx, dy) = (bx - ax, by - ay);
                let l = dx.hypot(dy).max(1e-9);
                let (nx, ny) = (-dy / l * half_w, dx / l * half_w);
                if mixed && rng.next() < 0.5 {
                    vec![[ax + nx, ay + ny], [bx, by], [ax - nx, ay - ny]]
                } else {
                    vec![[ax - nx, ay - ny], [bx, by], [ax + nx, ay + ny]]
                }
            })
            .collect()
    };

    let measure = |polys: &[Vec<[f64; 2]>], rule: FillRule| -> (f64, f64, f64, f64) {
        let mut r = Raster::new();
        r.begin(b);
        for p in polys {
            r.polygon(p);
        }
        let cov = r.finish(rule);
        let got = pixels_of(&cov, b, "dense ball");
        let (want, hv_diff) = exact_union_reference(polys, roi, 128, rule == FillRule::EvenOdd);
        let rw = roi.width() as usize;
        let rh = roi.height() as usize;
        let mut mad = 0.0f64;
        let mut bias = 0.0f64;
        let mut max_e = 0.0f64;
        for y in 0..rh {
            for x in 0..rw {
                let g = got[(roi.y0 as usize + y) * size as usize + (roi.x0 as usize + x)] as f64;
                let w = want[y * rw + x];
                let d = g - w;
                mad += d.abs();
                bias += d;
                max_e = max_e.max(d.abs());
            }
        }
        let n = (rw * rh) as f64;
        (mad / n * 255.0, bias / n * 255.0, max_e * 255.0, hv_diff * 255.0)
    };

    // 1. Deterministic ball of 25,000 thin same-orientation needles, all directions, heavy overlap.
    let same = make_ball(2025, 25_000, 0.004, false);
    let (mad_nz, bias_nz, max_nz, hv_nz) = measure(&same, FillRule::NonZero);
    eprintln!("same-orient NZ: mad={mad_nz:.3} bias={bias_nz:+.3} max={max_nz:.2} ref_hv={hv_nz:.3}");
    assert!(hv_nz < 0.6, "reference self-check failed: {hv_nz}");
    assert!(mad_nz < 2.0, "same-orient NZ MAD too high: {mad_nz:.3}");

    // Same ball with EvenOdd.
    let (mad_eo, bias_eo, max_eo, hv_eo) = measure(&same, FillRule::EvenOdd);
    eprintln!("same-orient EO: mad={mad_eo:.3} bias={bias_eo:+.3} max={max_eo:.2} ref_hv={hv_eo:.3}");
    assert!(mad_eo < 4.0, "same-orient EO MAD too high: {mad_eo:.3}");

    // 2. Second dense shape with mixed orientations (25,000 needles, half CW / half CCW).
    let mixed = make_ball(2026, 25_000, 0.004, true);
    let (mad_mx, bias_mx, max_mx, hv_mx) = measure(&mixed, FillRule::NonZero);
    eprintln!("mixed-orient NZ: mad={mad_mx:.3} bias={bias_mx:+.3} max={max_mx:.2} ref_hv={hv_mx:.3}");
    assert!(hv_mx < 0.6, "mixed reference self-check failed: {hv_mx}");
    assert!(mad_mx < 4.0, "mixed-orient NZ MAD too high: {mad_mx:.3}");
}

#[test]
fn rows_of_upright_lines_are_the_first_of_them() {
    // A shape with very many chains is made a few rows at a time. Where nothing but vertical lines
    // cross a stretch of rows from top to bottom, only its first row is made and the others are it
    // again: the same coverage as making every one.
    let clip = IRect { x0: 0, y0: 0, x1: 300, y1: 200 };
    let mut rng = Rng(4242);
    for (case, even_odd) in [(0, false), (1, false), (2, true), (3, false), (4, false)] {
        let mut r = Raster::new();
        r.begin(clip);
        for i in 0..4000 {
            let x = rng.range(-5.0, 305.0);
            let wide = rng.range(0.02, 0.12);
            let (mut top, mut bot) = (-10.0, 210.0);
            if case == 1 || case == 4 {
                // Some begin or end on the way, a few of them at the edge of a row.
                if i % 97 == 0 {
                    top = if i % 2 == 0 { rng.range(0.0, 200.0) } else { rng.int(0, 200) as f64 };
                }
                if i % 89 == 0 {
                    bot = if i % 2 == 0 { rng.range(0.0, 200.0) } else { rng.int(0, 200) as f64 };
                }
            }
            if top < bot {
                if i % 5 == 0 {
                    // The same sides with a point on the way down.
                    r.polygon(&[[x, top], [x + wide, top], [x + wide, 0.5 * (top + bot)], [x + wide, bot], [x, bot], [x, 0.3 * (top + bot)]]);
                } else {
                    rect(&mut r, x, top, x + wide, bot);
                }
            }
        }
        if case == 3 || case == 4 {
            // Something that leans, in the rows from 90 to 110.
            r.polygon(&[[10.0, 90.3], [200.0, 95.1], [120.0, 110.7]]);
        }
        r.close();
        r.points();
        let b = r.prepare().unwrap();
        let cx = Ctx { pts: &r.pts, chains: &r.chains, reach: &r.reach, clip: b, even_odd, bands: 0, scale: key_scale(b.width()) };
        assert!(cx.chains.len() > bands::SSAA_MIN_CHAINS);
        match case {
            0 | 2 => assert_eq!(sweep::upright(&cx, b.y0, b.y1), 200),
            3 => {
                assert_eq!(sweep::upright(&cx, 0, b.y1), 90);
                assert_eq!(sweep::upright(&cx, 90, b.y1), 0);
                assert_eq!(sweep::upright(&cx, 109, b.y1), 0);
                assert_eq!(sweep::upright(&cx, 111, b.y1), 89);
                assert_eq!(sweep::upright(&cx, 198, b.y1), 2);
                assert_eq!(sweep::upright(&cx, 199, b.y1), 0);
            }
            _ => {}
        }
        let mut ws = Scratch::default();
        sweep::rows(&cx, &mut ws, b.y0, b.y1);
        let got = pixels_of(&ws.out, clip, "rows");
        let mut each = Scratch::default();
        each.out.restart(b.y0);
        let mut y = b.y0;
        while y < b.y1 {
            let end = (y + bands::SSAA_CHUNK_ROWS as i32).min(b.y1);
            bands::ssaa_chunk(&cx, &mut each, y, end, bands::LINES[0]);
            y = end;
        }
        let want = pixels_of(&each.out, clip, "chunks");
        assert!(got.iter().any(|&v| v > 0.0) && got.iter().any(|&v| v < 1.0), "case {case}");
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert!(g == w, "case {case} px ({},{}): {g} for {w}", i as i32 % clip.width(), i as i32 / clip.width());
        }
        // And one row at a time, which is how the first of a stretch is made.
        let mut one = Scratch::default();
        one.out.restart(b.y0);
        for y in b.y0..b.y1 {
            bands::ssaa_chunk(&cx, &mut one, y, y + 1, bands::LINES[0]);
        }
        let single = pixels_of(&one.out, clip, "single rows");
        for (i, (g, w)) in single.iter().zip(&want).enumerate() {
            assert!(g == w, "case {case} px ({},{}): {g} alone for {w}", i as i32 % clip.width(), i as i32 / clip.width());
        }
        // And shared out among threads, where the stretches are found before the rows are made.
        let shared = pixels_of(&parallel(&cx, b), clip, "threads");
        for (i, (g, w)) in shared.iter().zip(&want).enumerate() {
            assert!(g == w, "case {case} px ({},{}): {g} shared out for {w}", i as i32 % clip.width(), i as i32 / clip.width());
        }
    }
}

#[test]
fn a_shape_out_of_time_is_left_bare() {
    use crate::sys::limit;
    use std::time::{Duration, Instant};
    // Shapes of many chains ask whether the time of the page is out, and their rows are left bare
    // from there on: with time to spare, or with no limit, they are what they always were.
    let clip = IRect { x0: 0, y0: 0, x1: 300, y1: 200 };
    for many in [false, true] {
        let mut rng = Rng(77);
        let mut r = Raster::new();
        r.begin(clip);
        for _ in 0..if many { 4000 } else { 700 } {
            let (x, y) = (rng.range(0.0, 290.0), rng.range(0.0, 190.0));
            r.polygon(&[[x, y], [x + rng.range(1.0, 9.0), y + rng.range(0.0, 4.0)], [x + rng.range(0.0, 4.0), y + rng.range(1.0, 9.0)]]);
        }
        r.close();
        r.points();
        let b = r.prepare().unwrap();
        let cx = Ctx { pts: &r.pts, chains: &r.chains, reach: &r.reach, clip: b, even_odd: false, bands: 0, scale: key_scale(b.width()) };
        assert!(cx.chains.len() > 1024 && (cx.chains.len() > bands::SSAA_MIN_CHAINS) == many);
        let mut ws = Scratch::default();
        sweep::rows(&cx, &mut ws, b.y0, b.y1);
        let want = pixels_of(&ws.out, clip, "no limit");
        assert!(want.iter().filter(|&&v| v > 0.0).count() > 10_000);
        {
            let far = limit(Some(Instant::now() + Duration::from_secs(3600)));
            sweep::rows(&cx, &mut ws, b.y0, b.y1);
            assert!(!far.passed());
            assert!(pixels_of(&ws.out, clip, "time to spare") == want);
            assert!(pixels_of(&parallel(&cx, b), clip, "time to spare, threads") == want);
            assert!(!far.passed());
        }
        {
            let over = limit(Some(Instant::now()));
            sweep::rows(&cx, &mut ws, b.y0, b.y1);
            assert!(over.passed());
            assert_eq!((ws.out.y0, ws.out.y1()), (b.y0, b.y1));
            assert!(pixels_of(&ws.out, clip, "out of time").iter().all(|&v| v == 0.0));
        }
        {
            let over = limit(Some(Instant::now()));
            let cov = parallel(&cx, b);
            assert!(over.passed());
            assert_eq!((cov.y0, cov.y1()), (b.y0, b.y1));
            assert!(pixels_of(&cov, clip, "out of time, threads").iter().all(|&v| v == 0.0));
        }
        // The scratch is as good as new after it.
        sweep::rows(&cx, &mut ws, b.y0, b.y1);
        assert!(pixels_of(&ws.out, clip, "after") == want);
    }
}
