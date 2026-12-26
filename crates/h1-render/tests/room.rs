//! A page keeps within the room it is given, whatever its file asks for. A file can name a new form,
//! font, mask or table with every operator, each a little different from the last, and all of them
//! are remembered while the page is drawn: megabytes in the file, gigabytes alive. With the
//! allocator that counts what is alive, what can be made again is let go when the page has taken
//! its room, and the picture is the same as with all the room there is. A page that needs more
//! than twice its room for what is in use is left as it is, partial.
//!
//! One test, one thing after another: what is alive is counted for the whole program.

use std::fmt::Write;
use std::sync::Arc;

use h1_core::doc::Document;
use h1_core::sys::{Counted, large, most_large, most_large_anew};
use h1_render::{Fine, Rendered, Renderer};

#[global_allocator]
static MEMORY: Counted = Counted;

const MB: usize = 1 << 20;

/// Large blocks are counted for the whole program: one test at a time.
static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A document of one page of 600 × 600 points with these resources and content, and these objects
/// (numbered from 10 on) after it.
fn document(resources: &str, content: &str, objects: &[String]) -> Arc<Document> {
    let mut pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 600 600]/Contents 4 0 R/Resources<<{resources}>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
",
        content.len(),
    );
    for (i, o) in objects.iter().enumerate() {
        write!(pdf, "{} 0 obj{o}endobj\n", 10 + i).unwrap();
    }
    pdf.push_str("trailer<</Root 1 0 R>>\n%%EOF");
    Arc::new(Document::from_bytes(pdf.into_bytes()).unwrap())
}

/// Draws the page with `room` bytes to take, or with all there is: the picture, and the most
/// bytes of large blocks that it added to those alive before.
fn draw(doc: &Arc<Document>, side: u32, room: Option<usize>) -> (Rendered, usize) {
    let mut renderer = Renderer::shared(doc.clone());
    renderer.fine = Fine::Never;
    if let Some(room) = room {
        renderer.room = room;
    }
    let before = large();
    most_large_anew();
    let image = renderer.render(0, side, None).unwrap();
    (image, most_large().saturating_sub(before))
}

/// The same picture in `room` as with all the room there is, complete, and within twice the room;
/// with all the room, more than that was alive at once.
#[track_caller]
fn fits(what: &str, doc: &Arc<Document>, side: u32, room: usize) {
    let (tight, most) = draw(doc, side, Some(room));
    assert!(!tight.partial, "{what}: partial in {} MB", room / MB);
    assert!(most <= 2 * room, "{what}: {} MB alive at once, with room for {}", most / MB, room / MB);
    let (wide, most) = draw(doc, side, None);
    assert!(!wide.partial, "{what}");
    assert!(most > 2 * room, "{what}: only {} MB alive at once with all the room", most / MB);
    assert!(tight.rgb == wide.rgb, "{what}: another picture in {} MB", room / MB);
}

/// A page that paints a hundred forms once each: a square, after half a megabyte of remarks.
fn forms() -> Arc<Document> {
    let remarks = format!("%{}\n", "x".repeat(127)).repeat(4 << 10);
    let (mut names, mut content, mut objects) = (String::new(), String::new(), Vec::new());
    for i in 0..100 {
        let (x, y) = (i % 10 * 60, i / 10 * 60);
        let body = format!("{remarks}0.{} 0.3 0.{} rg {x} {y} 50 50 re f", i % 10, 9 - i % 10);
        objects.push(format!("<</Type/XObject/Subtype/Form/BBox[0 0 600 600]/Length {}>>stream\n{body}\nendstream ", body.len()));
        write!(names, "/F{i} {} 0 R", 10 + i).unwrap();
        write!(content, "/F{i} Do\n").unwrap();
    }
    document(&format!("/XObject<<{names}>>"), &content, &objects)
}

/// A page of megabytes, read in pieces by every core where there are several, that paints under
/// a hundred and twenty soft masks, each its own: a megabyte each when the page is 500 pixels wide.
fn masks() -> Arc<Document> {
    let remarks = format!("%{}\n0 w ", "x".repeat(98)).repeat(360);
    let (mut names, mut content, mut objects) = (String::new(), String::new(), Vec::new());
    for i in 0..120 {
        let (x, y) = (i % 12 * 50, i / 12 * 60);
        let body = format!("0.{} g 0 0 600 600 re f 1 g {x} {y} 300 200 re f", 2 + i % 7);
        objects.push(format!(
            "<</Type/XObject/Subtype/Form/BBox[0 0 600 600]/Group<</S/Transparency/CS/DeviceGray>>/Length {}>>stream\n{body}\nendstream ",
            body.len()
        ));
        objects.push(format!("<</Type/ExtGState/SMask<</Type/Mask/S/Luminosity/G {} 0 R>>>>", 10 + 2 * i));
        write!(names, "/M{i} {} 0 R", 11 + 2 * i).unwrap();
        write!(content, "{remarks}/M{i} gs 0.{} 0.4 0.{} rg {} 20 400 500 re f\n", i % 10, 9 - i % 10, i % 12 * 15).unwrap();
    }
    assert!(content.len() > 4 * MB);
    document(&format!("/ExtGState<<{names}>>"), &content, &objects)
}

/// A page that names the same content eight hundred times, a fifth of a megabyte each, and then
/// paints a square: little in the file, a hundred and sixty megabytes put together.
fn repeated() -> Arc<Document> {
    let blanks = " ".repeat(MB / 5);
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 600 600]/Contents[{}5 0 R]>>endobj
4 0 obj<</Length {}>>stream
{blanks}0.5 g 0 0 300 600 re f
endstream endobj
5 0 obj<</Length 25>>stream
1 0 0 rg 0 0 600 300 re f
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        "4 0 R ".repeat(800),
        blanks.len() + 22,
    );
    Arc::new(Document::from_bytes(pdf.into_bytes()).unwrap())
}

#[test]
fn a_page_keeps_within_its_room() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    let doc = forms();
    fits("a hundred forms", &doc, 200, 8 * MB);
    // The first form is more than there is room for, twice over.
    let (image, _) = draw(&doc, 200, Some(MB / 8));
    assert!(image.partial);
    drop(doc);
    fits("soft masks, each its own", &masks(), 500, 32 * MB);
    // Content that is much put together is never put together: it is read stream by stream, with
    // all the room there is too.
    let doc = repeated();
    let (image, most) = draw(&doc, 100, None);
    assert!(!image.partial);
    assert!(most < 80 * MB, "{} MB alive at once for content named again and again", most / MB);
    let at = |x: usize, y: usize| &image.rgb[3 * (y * 100 + x)..][..3];
    assert!(at(25, 25).iter().all(|&v| v == 127 || v == 128), "{:?}", at(25, 25));
    assert_eq!((at(75, 25), at(25, 75)), (&[255u8; 3][..], &[255u8, 0, 0][..]));
}

/// A page that shows one string of four million letters, then paints the lower half red. With
/// `piled` every letter is drawn over the one before, small; without, they are large and march
/// off the page after the third.
fn long_string(piled: bool) -> Arc<Document> {
    let text = "H".repeat(4 * MB);
    let lead = if piled { "/F 12 Tf -8.664 Tc 300 450 Td" } else { "/F 300 Tf 0 300 Td" };
    document(
        "/Font<</F<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>>>",
        &format!("BT {lead} ({text}) Tj ET 1 0 0 rg 0 0 600 300 re f"),
        &[],
    )
}

#[test]
fn a_string_is_shown_a_piece_at_a_time() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    // The letters of a string are never all in memory, nor are their outlines: those that march
    // off the page leave nothing behind…
    let doc = long_string(false);
    let (image, most) = draw(&doc, 100, None);
    assert!(!image.partial);
    assert!(most < 40 * MB, "{} MB alive at once for a string of letters that are not seen", most / MB);
    let at = |x: usize, y: usize| &image.rgb[3 * (y * 100 + x)..][..3];
    // The stem of the first letter, the white beside it, and what is painted after the text.
    assert_eq!((at(6, 30), at(12, 20), at(25, 75)), (&[0u8; 3][..], &[255u8; 3][..], &[255u8, 0, 0][..]));
    drop(doc);
    // … and those that are all seen are painted as they come.
    let doc = long_string(true);
    let (image, most) = draw(&doc, 100, None);
    assert!(!image.partial);
    assert!(most < 600 * MB, "{} MB alive at once for a string of letters one over another", most / MB);
    let at = |x: usize, y: usize| &image.rgb[3 * (y * 100 + x)..][..3];
    let ink = (23..26).flat_map(|y| (49..53).map(move |x| (x, y))).map(|(x, y)| at(x, y)[0]).min().unwrap();
    assert!(ink < 100, "the letters left {ink}");
    assert_eq!((at(40, 24), at(25, 75)), (&[255u8; 3][..], &[255u8, 0, 0][..]));
}
