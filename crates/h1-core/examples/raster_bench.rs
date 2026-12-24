//! Developer tool: times the path rasteriser on a few typical and extreme outlines.
//!
//! `cargo run --release -p h1-core --example raster_bench [FILTER]`
//!
//! Every figure is the minimum of many repetitions, so that other load on the machine matters little.

use std::hint::black_box;
use std::time::{Duration, Instant};

use h1_core::geom::{IRect, Matrix};
use h1_core::path::Path;
use h1_core::raster::{FillRule, Raster, Scratch};

/// Congruential generator, so that every run draws the same shapes.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    fn range(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.next()
    }
}

/// A closed flower of `n` cubic curves whose radius swings between a tenth of `radius` and all of it.
fn flower(n: usize, cx: f64, cy: f64, radius: f64) -> Path {
    let at = |a: f64| radius * (0.55 + 0.45 * (6.0 * a).sin() * (3.0 * a).cos());
    let step = std::f64::consts::TAU / n as f64;
    let mut p = Path::new();
    p.move_to(cx + at(0.0), cy);
    for i in 0..n {
        let (a0, a1) = (i as f64 * step, (i + 1) as f64 * step);
        let (r0, r1) = (at(a0), at(a1));
        let (k0, k1) = if i % 2 == 0 { (0.8, 1.25) } else { (1.25, 0.8) };
        let (b0, b1) = (a0 + step / 3.0, a0 + step * 2.0 / 3.0);
        p.cubic_to(
            cx + r0 * k0 * b0.cos(),
            cy + r0 * k0 * b0.sin(),
            cx + r1 * k1 * b1.cos(),
            cy + r1 * k1 * b1.sin(),
            cx + r1 * a1.cos(),
            cy + r1 * a1.sin(),
        );
    }
    p.close();
    p
}

/// The outline of a small letter-like shape: an "S" of 20 quadratic curves in 10 x 12 pixels.
fn letter() -> Path {
    // The spine, walked down on one side of the pen and back up on the other.
    let spine = |t: f64| {
        let a = (t - 0.5) * 2.0;
        (5.0 - 3.6 * (a * 4.4).sin(), 6.0 + 4.9 * a)
    };
    let side = |t: f64, w: f64| {
        let (p, q) = (spine(t - 0.01), spine(t + 0.01));
        let (dx, dy) = (q.0 - p.0, q.1 - p.1);
        let l = dx.hypot(dy);
        let c = spine(t);
        (c.0 - dy / l * w, c.1 + dx / l * w)
    };
    let mut p = Path::new();
    let s = side(0.0, 0.8);
    p.move_to(s.0, s.1);
    for i in 0..10 {
        let (a, b) = (side((i as f64 + 0.5) / 10.0, 0.85), side((i as f64 + 1.0) / 10.0, 0.8));
        p.quad_to(a.0, a.1, b.0, b.1);
    }
    for i in (0..10).rev() {
        let (a, b) = (side((i as f64 + 0.5) / 10.0, -0.85), side(i as f64 / 10.0, -0.8));
        p.quad_to(a.0, a.1, b.0, b.1);
    }
    p.close();
    p
}

/// Seconds of the fastest run of `f` within the time budget (three runs at least).
fn fastest(budget: Duration, mut f: impl FnMut()) -> f64 {
    let start = Instant::now();
    let mut best = f64::INFINITY;
    let mut n = 0;
    while n < 3 || start.elapsed() < budget {
        let t = Instant::now();
        f();
        best = best.min(t.elapsed().as_secs_f64());
        n += 1;
    }
    best
}

fn line(name: &str, ns: f64, unit: &str, extra: String) {
    println!("{name:<44} {ns:>12.1} ns/{unit:<6} {extra}");
}

struct Bench {
    filter: String,
    budget: Duration,
    ws: Scratch,
    r: Raster,
}

impl Bench {
    fn wants(&self, name: &str) -> bool {
        self.filter.is_empty() || name.contains(&self.filter)
    }

    /// Flattening plus `finish_shape`, then `rows` in bands of `band` rows.
    fn banded(&mut self, name: &str, path: &Path, m: &Matrix, clip: IRect, band: i32) {
        if !self.wants(name) {
            return;
        }
        let r = &mut self.r;
        let t = fastest(self.budget, || {
            for _ in 0..16 {
                r.begin(clip);
                path.fill_into(m, r);
                black_box(r.finish_shape(FillRule::NonZero));
            }
        });
        r.begin(clip);
        path.fill_into(m, r);
        let s = r.finish_shape(FillRule::NonZero).unwrap();
        let b = s.bounds();
        line(&format!("{name}: outline"), t * 1e9 / 16.0, "shape", format!("{} bytes", s.bytes()));
        let ws = &mut self.ws;
        let mut calls = 0;
        let t = fastest(self.budget, || {
            let mut y = b.y0;
            calls = 0;
            while y < b.y1 {
                let y1 = (y + band).min(b.y1);
                black_box(s.rows(ws, y, y1));
                y = y1;
                calls += 1;
            }
        });
        let ns = t * 1e9;
        line(
            &format!("{name}: rows x{band}"),
            ns / b.height() as f64,
            "row",
            format!("{:.0} ns/call, {} rows", ns / calls as f64, b.height()),
        );
    }

    /// Many small shapes, each through `finish` and through `finish_shape` + `rows`.
    fn many(&mut self, name: &str, paths: &[Path], clip: IRect) {
        if !self.wants(name) {
            return;
        }
        let (r, ws) = (&mut self.r, &mut self.ws);
        let mut area = 0.0;
        let t = fastest(self.budget, || {
            for p in paths {
                r.begin(clip);
                p.fill_into(&Matrix::IDENTITY, r);
                black_box(r.finish(FillRule::NonZero));
            }
        });
        let t2 = fastest(self.budget, || {
            for p in paths {
                r.begin(clip);
                p.fill_into(&Matrix::IDENTITY, r);
                if let Some(s) = r.finish_shape(FillRule::NonZero) {
                    let b = s.bounds();
                    black_box(s.rows(ws, b.y0, b.y1));
                }
            }
        });
        for p in paths {
            r.begin(clip);
            p.fill_into(&Matrix::IDENTITY, r);
            area += r.finish(FillRule::NonZero).area();
        }
        let n = paths.len() as f64;
        let mean = format!("mean area {:.3}", area / n);
        line(&format!("{name}: finish"), t * 1e9 / n, "shape", mean);
        line(&format!("{name}: finish_shape + rows"), t2 * 1e9 / n, "shape", String::new());
    }

    /// One shape through `finish`.
    fn whole(&mut self, name: &str, path: &Path, clip: IRect) {
        if !self.wants(name) {
            return;
        }
        let r = &mut self.r;
        let mut h = 0;
        let t = fastest(self.budget, || {
            r.begin(clip);
            path.fill_into(&Matrix::IDENTITY, r);
            h = black_box(r.finish(FillRule::NonZero)).height();
        });
        line(&format!("{name}: finish"), t * 1e9, "shape", format!("{:.1} ns/row", t * 1e9 / h.max(1) as f64));
        let t = fastest(self.budget, || {
            r.begin(clip);
            path.fill_into(&Matrix::IDENTITY, r);
            black_box(r.finish_shape(FillRule::NonZero));
        });
        line(&format!("{name}: outline"), t * 1e9, "shape", String::new());
    }
}

fn main() {
    let filter = std::env::args().nth(1).unwrap_or_default();
    let mut b = Bench { filter, budget: Duration::from_millis(400), ws: Scratch::default(), r: Raster::new() };
    let page = IRect { x0: 0, y0: 0, x1: 713, y1: 1008 };
    let mut rng = Rng(12345);

    let f = flower(80, 300.3, 400.7, 100.0);
    b.banded("a flower 80 curves r=100", &f, &Matrix::IDENTITY, page, 32);
    let big = IRect { x0: 0, y0: 0, x1: 4 * page.x1, y1: 4 * page.y1 };
    b.banded("b flower 80 curves r=400", &f, &Matrix::scale(4.0, 4.0), big, 11);
    b.banded("b2 flower 24 curves r=37", &flower(24, 300.3, 400.7, 37.0), &Matrix::IDENTITY, page, 32);

    let rects: Vec<Path> = (0..100_000)
        .map(|_| {
            let mut p = Path::new();
            p.rect(rng.range(10.0, 700.0), rng.range(10.0, 990.0), rng.range(1.0, 3.0), rng.range(1.0, 3.0));
            p
        })
        .collect();
    b.many("c rects 1-3 px", &rects, page);

    // Dots: octagons with vertices a little off the circle.
    let mut polygons = |lo: f64, hi: f64| -> Vec<Path> {
        (0..100_000)
            .map(|_| {
                let (cx, cy, r) = (rng.range(10.0, 700.0), rng.range(10.0, 990.0), rng.range(0.4, 0.6));
                let turn = rng.range(0.0, 1.0);
                let mut p = Path::new();
                for k in 0..8 {
                    let a = (k as f64 + turn) * std::f64::consts::TAU / 8.0;
                    let q = r * rng.range(lo, hi);
                    if k == 0 { p.move_to(cx + q * a.cos(), cy + q * a.sin()) } else { p.line_to(cx + q * a.cos(), cy + q * a.sin()) }
                }
                p.close();
                p
            })
            .collect()
    };
    let (dots, stars) = (polygons(0.95, 1.05), polygons(0.3, 1.5));
    b.many("d octagons 1 px", &dots, page);
    b.many("d2 ragged octagons 1 px", &stars, page);

    let l = letter();
    let letters: Vec<Path> = (0..1000)
        .map(|_| {
            let mut p = Path::new();
            p.append(&l, &Matrix::translate(rng.range(10.0, 690.0), rng.range(10.0, 980.0)));
            p
        })
        .collect();
    b.many("e letter 20 quads 10x12", &letters, page);

    let square = IRect { x0: 0, y0: 0, x1: 1000, y1: 1000 };
    let mut needles = Path::new();
    for _ in 0..20_000 {
        let (t0, t1) = (rng.range(0.0, std::f64::consts::TAU), rng.range(0.0, std::f64::consts::TAU));
        let (ax, ay) = (500.0 + 490.0 * t0.cos(), 500.0 + 490.0 * t0.sin());
        let (bx, by) = (500.0 + 490.0 * t1.cos(), 500.0 + 490.0 * t1.sin());
        let (dx, dy) = (bx - ax, by - ay);
        let l = dx.hypot(dy).max(1e-9);
        let (nx, ny) = (-dy / l * 0.004, dx / l * 0.004);
        needles.move_to(ax - nx, ay - ny);
        needles.line_to(bx, by);
        needles.line_to(ax + nx, ay + ny);
        needles.close();
    }
    b.whole("f 20000 needles", &needles, square);

    // One contour with very many points: a noisy ring.
    let mut noisy = Path::new();
    let n = 1_000_000;
    for k in 0..n {
        let a = k as f64 * std::f64::consts::TAU / n as f64;
        let r = 400.0 + rng.range(-30.0, 30.0);
        let (x, y) = (500.0 + r * a.cos(), 500.0 + r * a.sin());
        if k == 0 { noisy.move_to(x, y) } else { noisy.line_to(x, y) }
    }
    noisy.close();
    b.whole("f2 noisy ring, 1M points", &noisy, square);

    let mut whole = Path::new();
    whole.rect(0.0, 0.0, 713.0, 1008.0);
    b.whole("g page rectangle", &whole, page);
    let mut part = Path::new();
    part.rect(20.3, 30.7, 650.45, 900.6);
    b.whole("g2 page rectangle, off grid", &part, page);
    b.banded("g3 page rectangle, off grid", &part, &Matrix::IDENTITY, page, 32);
}
