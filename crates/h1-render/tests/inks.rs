//! The small and the thin, which are laid pixel by pixel: under a clip of one shape they are what the
//! clip lets through of them.

use std::fmt::Write;

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

/// Draws a page of 100 × 100 points, one pixel each: its pixels from the top left corner.
fn render(content: &str) -> Vec<[u8; 3]> {
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<</ExtGState<</Half<</ca .5/CA .5>>>>/Font<</F1 5 0 R>>>>>>endobj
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
    let image = renderer.render(0, 100, None).unwrap();
    assert_eq!((image.width, image.height), (100, 100));
    image.rgb.chunks_exact(3).map(|p| [p[0], p[1], p[2]]).collect()
}

/// Small outlines, see-through and of three sides: four in every pixel.
fn tiny_fills() -> String {
    let mut c = String::from("/Half gs 0 0 1 rg ");
    for j in 0..200 {
        for i in 0..200 {
            let (x, y) = (i as f64 * 0.5 + 0.05, j as f64 * 0.5 + 0.05);
            write!(c, "{x:.2} {y:.2} m {:.2} {y:.2} l {x:.2} {:.2} l f ", x + 0.4, y + 0.4).unwrap();
        }
    }
    c
}

/// The same ones, opaque and of a colour each.
fn tiny_colours() -> String {
    let mut c = String::new();
    for j in 0..200 {
        for i in 0..200 {
            let (x, y) = (i as f64 * 0.5 + 0.05, j as f64 * 0.5 + 0.05);
            write!(c, "{} {} .5 rg {x:.2} {y:.2} m {:.2} {y:.2} l {x:.2} {:.2} l f ", i % 2, j % 2, x + 0.4, y + 0.4).unwrap();
        }
    }
    c
}

/// Squares of one colour, a quarter of a pixel wide: specks.
fn squares() -> String {
    let mut c = String::from("0 .4 0 rg ");
    for j in 0..200 {
        for i in 0..200 {
            write!(c, "{:.2} {:.2} .25 .25 re f ", i as f64 * 0.5 + 0.1, j as f64 * 0.5 + 0.1).unwrap();
        }
    }
    c
}

/// Round dots, a fifth of a pixel wide.
fn dots() -> String {
    let mut c = String::from("1 J .2 w .5 0 0 RG ");
    for j in 0..200 {
        for i in 0..200 {
            let (x, y) = (i as f64 * 0.5 + 0.25, j as f64 * 0.5 + 0.25);
            write!(c, "{x:.2} {y:.2} m {x:.2} {y:.2} l S ").unwrap();
        }
    }
    c
}

/// Lines a twentieth of a pixel wide, a path each: across, up and aslant.
fn hairs() -> String {
    let mut c = String::from(".05 w ");
    for i in 0..400 {
        let v = i as f64 * 0.25 + 0.1;
        write!(c, "0 {v:.2} m 100 {v:.2} l S {v:.2} 0 m {v:.2} 100 l S {v:.2} 0 m {:.2} 100 l S ", v + 30.0).unwrap();
    }
    c
}

/// As many lines as that in one path, and more: long enough to be laid by several threads.
fn long_hair() -> String {
    let mut c = String::from(".05 w 1 0 0 RG ");
    for j in 0..100 {
        for i in 0..400 {
            let (x, y) = (i as f64 * 0.25, j as f64 + 0.3);
            write!(c, "{x:.2} {y:.2} m {:.2} {:.2} l ", x + 0.25, y + 0.4).unwrap();
        }
    }
    c + "S "
}

/// Letters smaller than a pixel.
fn tiny_text() -> String {
    let mut c = String::from("BT /F1 .8 Tf ");
    for j in 0..200 {
        write!(c, "1 0 0 1 0 {:.1} Tm ({}) Tj ", j as f64 * 0.5, "ox".repeat(120)).unwrap();
    }
    c + "ET "
}

/// What is under a clip is, far from its edge, what it is without the clip; outside there is none of
/// it, and on the edge, no more than there was.
fn under(what: &str, body: &str, clip: &str, inside: impl Fn(f64, f64) -> f64) {
    let open = render(body);
    let clipped = render(&format!("q {clip} {body} Q"));
    let mut seen = 0;
    for y in 0..100 {
        for x in 0..100 {
            let (a, b) = (open[y * 100 + x], clipped[y * 100 + x]);
            // How far inside the clip the centre of the pixel is, in pixels.
            let d = inside(x as f64 + 0.5, 99.5 - y as f64);
            if d > 1.5 {
                seen += (a != [255; 3]) as usize;
                assert_eq!(a, b, "{what}: inside, at {x}, {y}");
            } else if d < -1.5 {
                assert_eq!(b, [255; 3], "{what}: outside, at {x}, {y}");
            } else {
                for k in 0..3 {
                    assert!(b[k] >= a[k], "{what}: on the edge, at {x}, {y}: {b:?}, and without the clip {a:?}");
                }
            }
        }
    }
    assert!(seen > 2000, "{what}: {seen} pixels with paint");
}

type Body = fn() -> String;

const BODIES: [(&str, Body); 7] = [
    ("tiny fills", tiny_fills),
    ("tiny colours", tiny_colours),
    ("squares", squares),
    ("dots", dots),
    ("hairs", hairs),
    ("long hair", long_hair),
    ("tiny text", tiny_text),
];

#[test]
fn under_a_clip_of_four_sides() {
    for (what, body) in BODIES {
        // The four sides are as far from (50, 50) as each other: 45.5 along the axes.
        under(what, &body(), "50 4.5 m 95.5 50 l 50 95.5 l 4.5 50 l h W n", |x, y| (45.5 - (x - 50.0).abs() - (y - 50.0).abs()) * 0.5f64.sqrt());
    }
}

#[test]
fn under_a_clip_with_a_hole() {
    for (what, body) in BODIES {
        // A ring: what is between 20 and 40 from the middle, by the even-odd rule.
        let ring = |r: f64| {
            let k = r * 0.5523;
            let (a, b, c, d) = (50.0 - r, 50.0 + r, 50.0 - k, 50.0 + k);
            format!("{b} 50 m {b} {d} {d} {b} 50 {b} c {c} {b} {a} {d} {a} 50 c {a} {c} {c} {a} 50 {a} c {d} {a} {b} {c} {b} 50 c h ")
        };
        let clip = ring(40.0) + &ring(20.0) + "W* n";
        under(what, &body(), &clip, |x, y| {
            let r = (x - 50.0).hypot(y - 50.0);
            (40.0 - r).min(r - 20.0)
        });
    }
}

#[test]
fn half_a_pixel_of_clip_is_half_the_paint() {
    for (what, body) in BODIES {
        let body = body();
        let open = render(&body);
        // Its sides are in the middle of the pixels: not a clip of whole pixels, and of one shape.
        let clipped = render(&format!("q 10.5 20.5 70 60 re W n {body} Q"));
        let mut seen = 0;
        for (x, y) in (12..79).map(|x| (x, 79)).chain((12..79).map(|x| (x, 19))).chain((22..78).map(|y| (10, y))).chain((22..78).map(|y| (80, y))) {
            let (a, b) = (open[y * 100 + x], clipped[y * 100 + x]);
            for k in 0..3 {
                let want = (255.0 + a[k] as f64) * 0.5;
                // The marks are half each, and they are laid on each other: a little more than half is left.
                assert!((b[k] as f64 - want).abs() <= 2.0 + (255 - a[k]) as f64 * 0.12, "{what}: at {x}, {y}: {b:?}, and without the clip {a:?}");
            }
            seen += (a != [255; 3]) as usize;
        }
        assert!(seen > 100, "{what}: {seen} pixels with paint");
    }
}

#[test]
fn one_clip_after_another() {
    // Each has its own part of the page, and what is between them is under none.
    let body = tiny_fills();
    let open = render(&body);
    let c = render(&format!(
        "q 5 5 m 45 5 l 25 45 l h W n {body} Q q 60.5 60.5 30 30 re W n {body} Q q 0 50 40 50 re W n {body} Q q 55 5 m 95 5 l 75 45 l h W n {body} Q"
    ));
    let at = |x: usize, y: usize| (open[(99 - y) * 100 + x], c[(99 - y) * 100 + x]);
    for (x, y) in [(25, 15), (20, 10), (75, 75), (62, 62), (88, 88), (20, 70), (2, 52), (38, 98), (75, 15), (70, 10)] {
        let (a, b) = at(x, y);
        assert_eq!(a, b, "inside, at {x}, {y}");
        assert_ne!(b, [255; 3], "inside, at {x}, {y}");
    }
    for (x, y) in [(50, 50), (50, 20), (25, 47), (42, 60), (58, 75), (95, 50), (10, 40), (40, 40)] {
        assert_eq!(at(x, y).1, [255; 3], "outside, at {x}, {y}");
    }
}
