//! Shapes under a nest of clips. The nest is worked out by samples, since the edges of its shapes
//! often lie on each other; what is painted under it keeps its own edges as smooth as under one clip
//! or under none: a nest that cuts nothing changes nothing, and thin shapes weigh what they cover.

use std::fmt::Write;

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

const SIDE: usize = 120;

/// Draws a page of 120 × 120 points, one pixel each: its pixels from the top left corner.
fn render(content: &str) -> Vec<[u8; 3]> {
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 {SIDE} {SIDE}]/Contents 4 0 R/Resources<</ExtGState<</Half<</ca .5/CA .5>>>>/Font<</F1 5 0 R>>>>>>endobj
5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, SIDE as u32, None).unwrap();
    assert_eq!((image.width, image.height), (SIDE, SIDE));
    image.rgb.chunks_exact(3).map(|p| [p[0], p[1], p[2]]).collect()
}

/// The same numbers every time.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn f(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Three shapes that hold the whole page, none of them a rectangle.
const AROUND: &str = "-300 -300 m 700 -300 l -300 700 l h W n 60 -400 m 600 60 l 60 500 l -500 60 l h W* n -50 -50 m 170 -60 l 180 170 l 60 190 l -60 170 l h W n";

/// A ball of thin strokes, as wide as a pixel or less, across the page.
fn yarn(seed: u64) -> String {
    let mut r = Rng(seed);
    let mut c = String::new();
    for i in 0..600 {
        let w = [0.15, 0.4, 0.7, 1.0][i % 4];
        write!(c, "{w} w {:.2} {:.2} {:.2} RG ", r.f(0.0, 0.8), r.f(0.0, 0.8), r.f(0.0, 0.8)).unwrap();
        let p = |r: &mut Rng| (r.f(-10.0, 130.0), r.f(-10.0, 130.0));
        let (a, b, d, e) = (p(&mut r), p(&mut r), p(&mut r), p(&mut r));
        write!(c, "{:.3} {:.3} m {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c S\n", a.0, a.1, b.0, b.1, d.0, d.1, e.0, e.1).unwrap();
    }
    c
}

/// Shapes of every kind: wide ones that share borders, slivers, strokes, both at once, see-through
/// ones and letters.
fn medley(seed: u64) -> String {
    let mut r = Rng(seed);
    let mut c = String::new();
    // A grid of touching cells, each of its colour.
    for j in 0..8 {
        for i in 0..8 {
            let (x, y) = (i as f64 * 13.7 + 3.3, j as f64 * 9.1 + 2.6);
            write!(c, "{:.2} {:.2} {:.2} rg {x:.2} {y:.2} 13.7 9.1 re f\n", r.f(0.0, 1.0), r.f(0.0, 1.0), r.f(0.0, 1.0)).unwrap();
        }
    }
    for i in 0..160 {
        let p = |r: &mut Rng| (r.f(-5.0, 125.0), r.f(-5.0, 125.0));
        let (a, b, d) = (p(&mut r), p(&mut r), p(&mut r));
        write!(c, "{:.2} {:.2} {:.2} rg {:.2} {:.2} {:.2} RG ", r.f(0.0, 1.0), r.f(0.0, 1.0), r.f(0.0, 1.0), r.f(0.0, 1.0), r.f(0.0, 1.0), r.f(0.0, 1.0)).unwrap();
        match i % 8 {
            0 => write!(c, "{:.3} {:.3} m {:.3} {:.3} l {:.3} {:.3} l f\n", a.0, a.1, b.0, b.1, d.0, d.1),
            // A sliver: far thinner than a pixel.
            1 => write!(c, "{:.3} {:.3} m {:.3} {:.3} l {:.3} {:.3} l {:.3} {:.3} l f\n", a.0, a.1, b.0, b.1, b.0 + 0.11, b.1 + 0.07, a.0 + 0.11, a.1 + 0.07),
            2 => write!(c, "2.5 w {:.3} {:.3} m {:.3} {:.3} l {:.3} {:.3} l S\n", a.0, a.1, b.0, b.1, d.0, d.1),
            3 => write!(c, "1.3 w {:.3} {:.3} m {:.3} {:.3} l {:.3} {:.3} l h B\n", a.0, a.1, b.0, b.1, d.0, d.1),
            4 => write!(c, "{:.3} {:.3} m {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c f*\n", a.0, a.1, b.0, b.1, d.0, d.1, a.0 + 20.0, a.1),
            5 => write!(c, "q /Half gs {:.3} {:.3} m {:.3} {:.3} l {:.3} {:.3} l f Q\n", a.0, a.1, b.0, b.1, d.0, d.1),
            6 => write!(c, "BT /F1 {:.1} Tf {:.2} {:.2} Td (Nest {i}) Tj ET\n", 5.0 + (i % 5) as f64 * 3.0, a.0, a.1),
            _ => write!(c, "0.6 w {:.3} {:.3} m {:.3} {:.3} l S\n", a.0, a.1, b.0, b.1),
        }
        .unwrap();
    }
    c
}

#[test]
fn a_nest_that_cuts_nothing_changes_nothing() {
    for seed in 1..6 {
        for (what, body) in [("yarn", yarn(seed)), ("medley", medley(seed))] {
            let (open, nested) = (render(&body), render(&format!("q {AROUND} {body} Q")));
            let differ = open.iter().zip(&nested).filter(|(a, b)| a != b).count();
            assert_eq!(differ, 0, "{what} {seed}: {differ} pixels are not the same");
        }
    }
}

#[test]
fn far_from_its_edges_a_nest_changes_nothing() {
    // Two shapes that cut each other: a diamond and a ring. Inside both, far from their edges, the
    // page is what it is without them; outside either there is nothing.
    let clip = "60 4 m 116 60 l 60 116 l 4 60 l h W n 60 120 m 120 60 l 60 0 l 0 60 l h 60 44 m 44 60 l 60 76 l 76 60 l h W* n";
    let inside = |x: f64, y: f64| {
        let d = (x - 60.0).abs() + (y - 60.0).abs();
        (56.0 - d).min(d - 16.0) * 0.5f64.sqrt()
    };
    for seed in 1..4 {
        for (what, body) in [("yarn", yarn(seed)), ("medley", medley(seed))] {
            let (open, nested) = (render(&body), render(&format!("q {clip} {body} Q")));
            for y in 0..SIDE {
                for x in 0..SIDE {
                    let (a, b) = (open[y * SIDE + x], nested[y * SIDE + x]);
                    let d = inside(x as f64 + 0.5, SIDE as f64 - 0.5 - y as f64);
                    if d > 1.5 {
                        assert_eq!(a, b, "{what} {seed}: inside, at {x}, {y}");
                    } else if d < -1.5 {
                        assert_eq!(b, [255; 3], "{what} {seed}: outside, at {x}, {y}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_thin_shape_under_a_nest_weighs_what_it_covers() {
    // Slivers across the page, 0.3 of a pixel thick and one in each row of pixels, at a height no
    // sample of eight to the pixel is twice in: by samples each row would be a quarter or three
    // eighths black.
    let mut body = String::from("0 g ");
    for j in 0..SIDE {
        let y = j as f64 + 0.41;
        write!(body, "0 {y:.2} m {SIDE} {y:.2} l {SIDE} {:.2} l 0 {:.2} l f\n", y + 0.3, y + 0.3).unwrap();
    }
    let clip = "60 4 m 116 60 l 60 116 l 4 60 l h W n 60 -30 m 150 60 l 60 150 l -30 60 l h W n";
    let got = render(&format!("q {clip} {body} Q"));
    for y in 0..SIDE {
        for x in 0..SIDE {
            let d = (56.0 - (x as f64 + 0.5 - 60.0).abs() - (SIDE as f64 - 0.5 - y as f64 - 60.0).abs()) * 0.5f64.sqrt();
            if d > 1.5 {
                assert!(got[y * SIDE + x][0].abs_diff(179) <= 1, "at {x}, {y}: {:?}", got[y * SIDE + x]);
            } else if d < -1.5 {
                assert_eq!(got[y * SIDE + x], [255; 3], "outside, at {x}, {y}");
            }
        }
    }
}
