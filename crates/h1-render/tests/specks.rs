//! Opaque marks of one colour no larger than a pixel: together they cover what their union covers.

use std::fmt::Write;

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

/// Draws a page of 40 × 40 points, one pixel each, and gives the colour of the pixel at `(x, y)`
/// counted from the lower left corner.
fn render(content: &str) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 40 40]/Contents 4 0 R/Resources<</ExtGState<</Half<</ca .5/CA .5>>>>>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, 40, None).unwrap();
    let (w, h, rgb) = (image.width, image.height, image.rgb);
    move |x, y| {
        let at = ((h - 1 - y) * w + x) * 3;
        [rgb[at], rgb[at + 1], rgb[at + 2]]
    }
}

/// The value of a channel of white paper under black ink that covers `part` of the pixel.
fn grey(part: f64) -> f64 {
    255.0 * (1.0 - part)
}

fn near(got: u8, want: f64, by: f64, what: &str) {
    assert!((got as f64 - want).abs() <= by, "{what}: {got}, not {want}");
}

/// Squares of side `.25` whose lower left corners go in steps of `.05` from `(x0, y0)` to `(x1, y1)`.
fn squares(x0: f64, y0: f64, x1: f64, y1: f64) -> String {
    let mut s = String::new();
    let (nx, ny) = (((x1 - x0) / 0.05).round() as i32, ((y1 - y0) / 0.05).round() as i32);
    for j in 0..=ny {
        for i in 0..=nx {
            write!(s, "{:.2} {:.2} .25 .25 re f ", x0 + i as f64 * 0.05, y0 + j as f64 * 0.05).unwrap();
        }
    }
    s
}

#[test]
fn a_crowd_covers_what_it_covers_together() {
    // From 5.3 to 12.6 across and from 5.5 to 9.25 up, all the squares together.
    let at = render(&squares(5.3, 5.5, 12.35, 9.0));
    near(at(8, 7)[0], 0.0, 0.0, "inside");
    near(at(5, 7)[0], grey(0.7), 4.0, "left side");
    near(at(12, 7)[0], grey(0.6), 4.0, "right side");
    near(at(8, 5)[0], grey(0.5), 4.0, "lower side");
    near(at(8, 9)[0], grey(0.25), 4.0, "upper side");
    near(at(5, 5)[0], grey(0.35), 4.0, "corner");
    assert_eq!(at(4, 7), [255; 3]);
    assert_eq!(at(13, 7), [255; 3]);
}

#[test]
fn round_dots_fill_an_area() {
    // Lines of no length with round caps, a quarter of a pixel wide; the last ones at 10.25.
    let mut c = String::from("1 J .5 w ");
    for j in 0..=100 {
        for i in 0..=105 {
            let (x, y) = (5.0 + i as f64 * 0.05, 5.0 + j as f64 * 0.05);
            write!(c, "{x:.2} {y:.2} m {x:.2} {y:.2} l S ").unwrap();
        }
    }
    let at = render(&c);
    near(at(7, 7)[0], 0.0, 0.0, "inside");
    near(at(10, 7)[0], grey(0.5), 4.0, "right side");
    near(at(4, 7)[0], grey(0.25), 4.0, "left side");
    assert_eq!(at(11, 7), [255; 3]);
    // The other caps leave nothing of a line without length.
    let at = render(&c.replace("1 J", "2 J"));
    assert_eq!(at(7, 7), [255; 3]);
}

#[test]
fn a_mark_alone_leaves_its_area() {
    for r in [0.02, 0.1, 0.2, 0.3, 0.45] {
        let at = render(&format!("1 J {} w 5.5 5.5 m 5.5 5.5 l S 9 9 m 9 9 l S", 2.0 * r));
        let area = std::f64::consts::PI * r * r;
        near(at(5, 5)[0], grey(area), 0.6, "in the middle");
        let four: f64 = [(8, 8), (8, 9), (9, 8), (9, 9)].iter().map(|&(x, y)| 1.0 - at(x, y)[0] as f64 / 255.0).sum();
        assert!((four - area).abs() < 0.01, "on a corner: {four}, not {area}");
    }
    for s in [0.03, 0.2, 0.5, 0.9] {
        let at = render(&format!("5.05 5.05 {s} {s} re f"));
        near(at(5, 5)[0], grey(s * s), 0.6, "a square");
    }
}

#[test]
fn the_edge_of_a_clip_is_kept() {
    let at = render(&format!("5.5 5 2.75 9 re W n {}", squares(4.0, 4.0, 10.0, 10.0)));
    assert_eq!(at(4, 7), [255; 3]);
    near(at(5, 7)[0], grey(0.5), 1.0, "left side");
    near(at(6, 7)[0], 0.0, 0.0, "inside");
    near(at(8, 7)[0], grey(0.25), 1.0, "right side");
    assert_eq!(at(9, 7), [255; 3]);
}

#[test]
fn what_is_painted_later_is_on_top() {
    let (one, two) = (squares(5.0, 5.0, 9.0, 9.0), squares(7.0, 5.0, 11.0, 9.0));
    let at = render(&format!("1 0 0 rg {one} 0 0 1 rg {two}"));
    assert_eq!((at(6, 7), at(8, 7), at(10, 7)), ([255, 0, 0], [0, 0, 255], [0, 0, 255]));
    let at = render(&format!("1 0 0 rg {one} 0 1 0 rg 8 0 1 40 re f 1 0 0 rg {two}"));
    assert_eq!((at(6, 7), at(8, 7), at(8, 12)), ([255, 0, 0], [255, 0, 0], [0, 255, 0]));
    let at = render(&format!("1 0 0 rg {one} 0 1 0 rg 8 0 1 40 re f"));
    assert_eq!((at(6, 7), at(8, 7)), ([255, 0, 0], [0, 255, 0]));
}

#[test]
fn see_through_marks_add_up() {
    // Each lets half of what is below through, and there are two of them.
    let at = render("/Half gs 5 5 1 1 re f 5 5 1 1 re f 1 J .5 w 8.5 8.5 m 8.5 8.5 l S 8.5 8.5 m 8.5 8.5 l S");
    near(at(5, 5)[0], grey(0.75), 1.0, "squares");
    let dot = std::f64::consts::PI / 16.0 * 0.5;
    near(at(8, 8)[0], grey(1.0 - (1.0 - dot) * (1.0 - dot)), 1.0, "dots");
}

/// The corners of a star of `points` points that reaches `r` from `(x, y)`, every `skip`th one in turn.
fn star(x: f64, y: f64, r: f64, points: usize, skip: usize) -> String {
    let mut s = String::new();
    for i in 0..points {
        let a = std::f64::consts::TAU * (i * skip) as f64 / points as f64;
        write!(s, "{:.4} {:.4} {} ", x + r * a.sin(), y + r * a.cos(), if i == 0 { 'm' } else { 'l' }).unwrap();
    }
    s
}

#[test]
fn a_bow_tie_is_its_two_halves() {
    // Two triangles that meet at a point, drawn round one way and the other: an eighth of the pixel
    // each pair, whatever the rule, whether the path is closed, and however small.
    for paint in ["f", "f*", "h f", "b", "B*"] {
        let at = render(&format!(".0001 w 5.2 5.2 m 5.7 5.7 l 5.7 5.2 l 5.2 5.7 l {paint} 9.25 9.5 m 9.75 9 l 9.75 9.5 l 9.25 9 l {paint}"));
        near(at(5, 5)[0], grey(0.125), 1.0, paint);
        near(at(9, 9)[0], grey(0.125), 1.0, paint);
    }
    let at = render("/Half gs 5.2 5.2 m 5.7 5.7 l 5.7 5.2 l 5.2 5.7 l f");
    near(at(5, 5)[0], grey(0.0625), 1.0, "see-through");
    // With its sides as curves that are straight, their control points on their ends.
    let at = render("5.2 5.2 m 5.2 5.2 5.7 5.7 5.7 5.7 c 5.7 5.2 5.7 5.2 v 5.7 5.2 5.2 5.7 y f 9.2 9.2 m 9.7 9.7 9.2 9.2 9.7 9.7 c 9.7 9.2 9.7 9.2 v 9.7 9.2 9.2 9.7 y h f");
    near(at(5, 5)[0], grey(0.125), 1.0, "straight curves");
    near(at(9, 9)[0], grey(0.125), 1.0, "straight curves, their ends crossed");
    // Many of them side by side, a tenth of a pixel wide, leave what their halves do when each is
    // drawn on its own.
    let (mut ties, mut halves) = (String::new(), String::new());
    for i in 0..100 {
        let (x, xn) = (5.0 + i as f64 * 0.1, 5.1 + i as f64 * 0.1);
        write!(ties, "{x:.1} 5 m {xn:.1} 6 l {xn:.1} 5 l {x:.1} 6 l f ").unwrap();
        write!(halves, "{x:.1} 5 m {:.2} 5.5 l {x:.1} 6 l f {xn:.1} 5 m {:.2} 5.5 l {xn:.1} 6 l f ", x + 0.05, x + 0.05).unwrap();
    }
    let (ties, halves) = (render(&ties), render(&halves));
    for x in 5..15 {
        let (tie, half) = (ties(x, 5)[0], halves(x, 5)[0]);
        assert!(tie.abs_diff(half) <= 2 && tie < 160 && tie > 120, "side by side at {x}: {tie} and {half}");
    }
    assert_eq!((ties(4, 5), ties(15, 5), ties(8, 6)), ([255; 3], [255; 3], [255; 3]));
}

#[test]
fn what_is_covered_twice_is_covered_once() {
    // A star of five points in one stroke goes twice round its middle: all of it by one rule, and
    // all but the middle by the other.
    let r: f64 = 0.45;
    let inner = r * (0.4 * std::f64::consts::PI).cos() / (0.2 * std::f64::consts::PI).cos();
    let arms = 5.0 * r * inner * (0.2 * std::f64::consts::PI).sin();
    let middle = 2.5 * inner * inner * (0.4 * std::f64::consts::PI).sin();
    let at = render(&format!("{}f {}f*", star(5.5, 5.5, r, 5, 2), star(9.5, 9.5, r, 5, 2)));
    near(at(5, 5)[0], grey(arms), 1.0, "every part");
    near(at(9, 9)[0], grey(arms - middle), 1.0, "every other part");
    // And a square gone round twice is a square.
    let at = render("5.2 5.2 m 5.7 5.2 l 5.7 5.7 l 5.2 5.7 l 5.2 5.2 l 5.7 5.2 l 5.7 5.7 l 5.2 5.7 l f");
    near(at(5, 5)[0], grey(0.25), 1.0, "twice round");
}

#[test]
fn what_goes_round_once_is_its_area() {
    // Stars and many-sided shapes on their own, with curves and without: what their outline holds.
    for points in [3, 4, 8, 11] {
        let r: f64 = 0.45;
        let area = 0.5 * points as f64 * r * r * (std::f64::consts::TAU / points as f64).sin();
        let at = render(&format!("{}f {}h f", star(5.5, 5.5, r, points, 1), star(9.5, 9.5, r, points, 1)));
        near(at(5, 5)[0], grey(area), 1.0, "open");
        near(at(9, 9)[0], grey(area), 1.0, "closed");
    }
    let k = 0.5522847498 * 0.4;
    let at = render(&format!("5.9 5.5 m 5.9 {a} {b} 5.9 5.5 5.9 c {c} 5.9 5.1 {a} 5.1 5.5 c 5.1 {d} {c} 5.1 5.5 5.1 c {b} 5.1 5.9 {d} 5.9 5.5 c f", a = 5.5 + k, b = 5.5 + k, c = 5.5 - k, d = 5.5 - k));
    near(at(5, 5)[0], grey(std::f64::consts::PI * 0.16), 1.0, "a circle of curves");
    // A square and a dart whose sides are curves that are straight.
    let at = render("5.2 5.2 m 5.2 5.2 5.8 5.2 5.8 5.2 c 5.8 5.8 5.8 5.8 v 5.8 5.8 5.2 5.8 y 5.2 5.2 5.2 5.2 v f 9.1 9.1 m 9.9 9.5 9.9 9.5 v 9.9 9.5 9.1 9.9 y 9.4 9.5 l h f");
    near(at(5, 5)[0], grey(0.36), 1.0, "a square of straight curves");
    near(at(9, 9)[0], grey(0.2), 1.0, "a dart of straight curves");
}
