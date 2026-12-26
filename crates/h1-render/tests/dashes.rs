//! Dashes are drawn one by one while a page has no more of them than can all be drawn. A page with
//! more gets the finest of them, among those that come closer than a pixel apart, as the tone they
//! average to, and the same picture however it is read. Dashes that come a pixel apart or more are
//! drawn one by one whatever came before, for as long as the page has time: one path of them may
//! ask for more than that, and it is cut short like a page that is too long.

use std::fmt::Write;
use std::time::{Duration, Instant};

use h1_core::doc::Document;
use h1_render::{Fine, Rendered, Renderer};

const INK: [u8; 3] = [51, 153, 51];
const PAPER: [u8; 3] = [255, 255, 255];

/// Draws a page of 100 × 100 points at four pixels a point: its pixels from the top left corner.
fn draw(content: &str, in_order: bool) -> Vec<[u8; 3]> {
    let image = read(content, in_order, None);
    assert!(!image.partial);
    assert_eq!((image.width, image.height), (400, 400));
    image.rgb.chunks_exact(3).map(|p| [p[0], p[1], p[2]]).collect()
}

/// The same page, read for no longer than `time` if it is given.
fn read(content: &str, in_order: bool, time: Option<Duration>) -> Rendered {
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
    renderer.render(0, 400, time.map(|t| Instant::now() + t)).unwrap()
}

/// A line of dashes across the page, a point wide, with its middle at `y`.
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

/// Whether the line at `y` has its dashes, three eighths of a pixel each and as much apart: three
/// pixels hold four of them, and no two of the three as much.
#[track_caller]
fn fine(px: &[[u8; 3]], y: f64) {
    for r in rows(y) {
        for x in 0..400 {
            let p = px[r * 400 + x];
            let inked = [0.625, 0.5, 0.375][x % 3];
            assert!((0..3).all(|c| (p[c] as f64 - (255.0 + (INK[c] as f64 - 255.0) * inked)).abs() <= 1.5), "{p:?} at {x},{r}");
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

/// Dashes a pixel long and a pixel apart.
const COARSE: &str = "[.25] 0 d\n";
/// Dashes of three eighths of a pixel and as much apart.
const FINE: &str = "[.09375] 0 d\n";

/// A page with a line of `first` dashes, then `floods` lines of them as wide as its lower part, the
/// later half of them of longer dashes that still come closer than a pixel apart, with small squares
/// among them for it to be long enough to be read in pieces if `long`, and then a line of `last`
/// dashes.
fn page(first: &str, floods: usize, long: bool, last: &str) -> String {
    let mut c = String::from("0.2 0.6 0.2 RG 1 w\n");
    c += first;
    c += &line(90.5);
    c += "q 0 0 100 40 re W n 100 w\n";
    let squares = if long { 260_000 } else { floods };
    let every = squares / floods.max(1);
    for i in 0..squares {
        if i == squares / 2 {
            c += "[.12] 0 d\n";
        }
        writeln!(c, "{:.3} {:.3} 1 1 re f", (i as f64 * 0.618_033_988_75) % 1.0 * 99.0, (i as f64 * 0.754_877_666_2) % 1.0 * 39.0).unwrap();
        if floods > 0 && i % every == 0 {
            c += &line(20.0);
        }
    }
    c += "Q\n";
    c += last;
    c += &line(50.5);
    c
}

#[test]
fn dashes_are_drawn_one_by_one_while_there_is_room() {
    for long in [false, true] {
        for in_order in [true, false] {
            let px = draw(&page(COARSE, if long { 8 } else { 0 }, long, COARSE), in_order);
            dashed(&px, 90.5);
            dashed(&px, 50.5);
            let px = draw(&page(FINE, if long { 8 } else { 0 }, long, FINE), in_order);
            fine(&px, 90.5);
            fine(&px, 50.5);
        }
    }
}

#[test]
fn more_dashes_than_can_be_drawn_are_their_tone() {
    for long in [false, true] {
        let content = page(FINE, 4000, long, FINE);
        assert!(!long || content.len() > 5 << 20);
        let px = draw(&content, true);
        // Those that came while there was room are what they were, and those after it the tone.
        fine(&px, 90.5);
        toned(&px, 50.5);
        // The same picture read out of order.
        assert!(draw(&content, false) == px, "long: {long}");
    }
}

#[test]
fn dashes_a_pixel_apart_are_drawn_however_many_came_before() {
    for long in [false, true] {
        let content = page(FINE, 4000, long, COARSE);
        let px = draw(&content, true);
        fine(&px, 90.5);
        dashed(&px, 50.5);
        assert!(draw(&content, false) == px, "long: {long}");
    }
    // And as many of their own kind as there may be.
    let content = page(COARSE, 600, false, COARSE);
    let px = draw(&content, true);
    dashed(&px, 90.5);
    dashed(&px, 50.5);
    assert!(draw(&content, false) == px);
}

#[test]
fn dashes_that_a_stretched_page_brings_together_are_not_a_pixel_apart() {
    // Fifty times as wide as high: these dashes are three eighths of a pixel each along the height
    // of the page, though the mean of both scales would have them seven times that.
    let mut c = String::from("0.2 0.6 0.2 RG 20 0 0 .4 0 0 cm 2.5 w [.234375] 0 d\n");
    for _ in 0..6000 {
        c += "1.25 0 m 1.25 250 l S\n";
    }
    c += "3.75 0 m 3.75 250 l S\n";
    let px = draw(&c, true);
    for r in 0..400 {
        for x in 0..400 {
            let p = px[r * 400 + x];
            if x < 200 {
                // Painted over and over: the ink itself.
                assert_eq!(p, INK, "at {x},{r}");
            } else {
                // One more of them after all those is their tone, like any others that close.
                assert!((0..3).all(|c| (p[c] as i32 - (INK[c] as i32 + 255) / 2).abs() <= 1), "{p:?} at {x},{r}");
            }
        }
    }
    assert!(draw(&c, false) == px);
}

#[test]
fn one_path_of_more_dashes_than_there_is_time_for_is_cut_short() {
    // Dashes a pixel long and a pixel apart, far wider than the page and leaning, so that no row of
    // pixels is like the one above: millions of them in one path, each drawn, which would take
    // minutes. The page stops about when its time is out, not when the path is done.
    let mut c = String::from("0.2 0.6 0.2 RG 0.985 0.174 -0.174 0.985 0 0 cm 1000 w [.25] 0 d\n");
    for i in 0..20_000 {
        writeln!(c, "-50 {y:.3} m 150 {y:.3} l", y = -20.0 + 0.007 * i as f64).unwrap();
    }
    c += "S\n";
    for in_order in [true, false] {
        let begun = Instant::now();
        let image = read(&c, in_order, Some(Duration::from_millis(300)));
        assert!(image.partial);
        assert_eq!((image.width, image.height), (400, 400));
        assert!(begun.elapsed() < Duration::from_secs(40), "{:?}", begun.elapsed());
    }
    // A few of them are all there with the same time, and the page is whole.
    let mut c = String::from("0.2 0.6 0.2 RG 100 w [.25] 0 d\n");
    c += &line(50.0);
    let image = read(&c, true, Some(Duration::from_secs(600)));
    assert!(!image.partial);
    for x in 0..400 {
        assert_eq!(image.rgb[3 * (200 * 400 + x)..][..3], if x % 2 == 0 { INK } else { PAPER }, "at {x}");
    }
}
