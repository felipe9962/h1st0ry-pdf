//! Dashes are drawn one by one while a page has no more of them than can all be drawn. A page with
//! more gets the finest of them as the tone they average to, and the same picture however it is read.

use std::fmt::Write;

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

const INK: [u8; 3] = [51, 153, 51];
const PAPER: [u8; 3] = [255, 255, 255];

/// Draws a page of 100 × 100 points at four pixels a point: its pixels from the top left corner.
fn draw(content: &str, in_order: bool) -> Vec<[u8; 3]> {
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<<>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    renderer.in_order = in_order;
    let image = renderer.render(0, 400, None).unwrap();
    assert!(!image.partial);
    assert_eq!((image.width, image.height), (400, 400));
    image.rgb.chunks_exact(3).map(|p| [p[0], p[1], p[2]]).collect()
}

/// A line of dashes a pixel long across the page, a point wide, with its middle at `y`.
fn line(y: f64) -> String {
    format!("0 {y} m 100 {y} l S\n")
}

/// The rows of pixels of the line at `y`.
fn rows(y: f64) -> std::ops::Range<usize> {
    let top = ((100.0 - y - 0.5) * 4.0) as usize;
    top..top + 4
}

/// Whether the line at `y` has its dashes, a pixel each and a pixel apart.
#[track_caller]
fn dashed(px: &[[u8; 3]], y: f64) {
    for r in rows(y) {
        for x in 0..400 {
            assert_eq!(px[r * 400 + x], if x % 2 == 0 { INK } else { PAPER }, "at {x},{r}");
        }
    }
}

/// Whether the line at `y` is the tone its dashes average to.
#[track_caller]
fn toned(px: &[[u8; 3]], y: f64) {
    for r in rows(y) {
        for x in 0..400 {
            let p = px[r * 400 + x];
            assert!((0..3).all(|c| (p[c] as i32 - (INK[c] as i32 + 255) / 2).abs() <= 1), "{p:?} at {x},{r}");
        }
    }
}

const HEAD: &str = "0.2 0.6 0.2 RG 1 w [.25] 0 d\n";

/// A page with `floods` lines of dashes as wide as its lower part, the later half of them of longer
/// dashes, and small squares among them for it to be long enough to be read in pieces if `long`.
fn page(floods: usize, long: bool) -> String {
    let mut c = String::from(HEAD);
    c += &line(90.5);
    c += "q 0 0 100 40 re W n 100 w\n";
    let squares = if long { 260_000 } else { floods };
    let every = squares / floods.max(1);
    for i in 0..squares {
        if i == squares / 2 {
            c += "[1] 0 d\n";
        }
        writeln!(c, "{:.3} {:.3} 1 1 re f", (i as f64 * 0.618_033_988_75) % 1.0 * 99.0, (i as f64 * 0.754_877_666_2) % 1.0 * 39.0).unwrap();
        if floods > 0 && i % every == 0 {
            c += &line(20.0);
        }
    }
    c += "Q\n";
    c += &line(50.5);
    c
}

#[test]
fn dashes_are_drawn_one_by_one_while_there_is_room() {
    for long in [false, true] {
        for in_order in [true, false] {
            let px = draw(&page(if long { 8 } else { 0 }, long), in_order);
            dashed(&px, 90.5);
            dashed(&px, 50.5);
        }
    }
}

#[test]
fn more_dashes_than_can_be_drawn_are_their_tone() {
    for long in [false, true] {
        let content = page(4000, long);
        assert!(!long || content.len() > 5 << 20);
        let px = draw(&content, true);
        // Those that came while there was room are what they were, and those after it the tone.
        dashed(&px, 90.5);
        toned(&px, 50.5);
        // The same picture read out of order.
        assert!(draw(&content, false) == px, "long: {long}");
    }
}
