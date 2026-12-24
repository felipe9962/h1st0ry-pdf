//! Annotations that bring no appearance stream are drawn from what their dictionaries say.

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

/// A page of 100 by 100 points, drawn at a pixel a point, with `annots` over `content`.
fn page(content: &str, annots: &str) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
    turned(0, content, annots)
}

/// The same page, shown turned `rotate` degrees.
fn turned(rotate: u32, content: &str, annots: &str) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Rotate {rotate}/Contents 4 0 R/Annots[{annots}]>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
5 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 30 30]/Length 0>>stream
endstream endobj
6 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 10 20]/Length 26>>stream
1 0 0 rg 0 10 10 10 re f  
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, 100, None).unwrap();
    assert_eq!((image.width, image.height), (100, 100));
    // Points from the lower left corner of the image, as a page that is not turned counts them.
    move |x, y| {
        let at = ((99 - y) * image.width + x) * 3;
        [image.rgb[at], image.rgb[at + 1], image.rgb[at + 2]]
    }
}

fn near(got: [u8; 3], want: [u8; 3]) -> bool {
    got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 3)
}

#[test]
fn a_highlight_lets_the_text_show_through() {
    let at = page("0.5 g 10 80 15 10 re f", "<</Type/Annot/Subtype/Highlight/Rect[10 80 40 90]/QuadPoints[10 90 40 90 10 80 40 80]>>");
    // Yellow where the page was white, and the gray of the page darkened where it was not.
    assert!(near(at(32, 85), [255, 255, 0]), "{:?}", at(32, 85));
    assert!(near(at(17, 85), [128, 128, 0]), "{:?}", at(17, 85));
    assert_eq!(at(50, 85), [255, 255, 255]);
    assert_eq!(at(32, 75), [255, 255, 255]);
}

#[test]
fn lines_under_and_through_the_text() {
    let at = page(
        "",
        "<</Subtype/Underline/Rect[10 10 45 66]/C[1 0 0]/QuadPoints[10 66 45 66 10 10 45 10]>>
         <</Subtype/StrikeOut/Rect[55 10 90 66]/QuadPoints[55 66 90 66 55 10 90 10]>>",
    );
    // A seventh of the way up, and three sevenths; a sixteenth of the height wide.
    for y in [17, 18] {
        assert!(near(at(30, y), [255, 0, 0]), "{:?}", at(30, y));
    }
    assert_eq!(at(30, 15), [255, 255, 255]);
    assert_eq!(at(30, 20), [255, 255, 255]);
    assert_eq!(at(50, 18), [255, 255, 255]);
    for y in [33, 34] {
        assert!(near(at(70, y), [0, 0, 0]), "{:?}", at(70, y));
    }
    assert_eq!(at(70, 31), [255, 255, 255]);
    assert_eq!(at(70, 36), [255, 255, 255]);
    assert_eq!(at(70, 18), [255, 255, 255]);
}

#[test]
fn rectangles_and_ellipses() {
    let at = page(
        "",
        "<</Subtype/Square/Rect[50 50 90 90]/C[1 0 0]/IC[0 0 1]/BS<</W 4>>>>
         <</Subtype/Circle/Rect[10 10 40 40]/C[]/IC[0]/CA 0.5>>
         <</Subtype/Square/Rect[10 60 40 90]/RD[5 5 5 5]/Border[0 0 2]>>
         <</Subtype/Square/Rect[60 10 90 40]/IC[1 0 0]/F 2>>",
    );
    // The border stays inside the rectangle, around the inside colour.
    assert!(near(at(70, 70), [0, 0, 255]), "{:?}", at(70, 70));
    assert!(near(at(52, 70), [255, 0, 0]), "{:?}", at(52, 70));
    assert_eq!(at(48, 70), [255, 255, 255]);
    // Half there, and round.
    assert!(near(at(25, 25), [128, 128, 128]), "{:?}", at(25, 25));
    assert_eq!(at(11, 11), [255, 255, 255]);
    // Black when no colour is said, with nothing inside, and away from its rectangle by /RD.
    assert!(near(at(16, 75), [0, 0, 0]), "{:?}", at(16, 75));
    assert_eq!(at(25, 75), [255, 255, 255]);
    assert_eq!(at(12, 75), [255, 255, 255]);
    // The hidden one is not there.
    assert_eq!(at(75, 25), [255, 255, 255]);
}

#[test]
fn lines_with_their_ends_and_polygons() {
    let at = page(
        "",
        "<</Subtype/Line/Rect[0 60 100 100]/L[20 80 80 80]/C[0 1 0]/BS<</W 2>>/LE[/None/ClosedArrow]/IC[0 1 0]>>
         <</Subtype/Polygon/Rect[0 0 50 50]/Vertices[10 10 40 10 25 40]/C[]/IC[1 0 1]>>
         <</Subtype/PolyLine/Rect[50 0 100 50]/Vertices[60 10 90 10 90 40]/IC[1 0 0]/BS<</W 2>>>>
         <</Subtype/Ink/Rect[0 50 100 60]/InkList[[10 55 90 55][95 55]]/BS<</W 2>>>>",
    );
    assert!(near(at(40, 80), [0, 255, 0]), "{:?}", at(40, 80));
    assert_eq!(at(40, 84), [255, 255, 255]);
    // The head of the arrow is wider than the line, and only where the line ends.
    assert!(near(at(72, 83), [0, 255, 0]), "{:?}", at(72, 83));
    assert_eq!(at(22, 84), [255, 255, 255]);
    assert!(near(at(25, 20), [255, 0, 255]), "{:?}", at(25, 20));
    assert_eq!(at(12, 35), [255, 255, 255]);
    // An open line is not filled, nor closed.
    assert!(near(at(75, 10), [0, 0, 0]), "{:?}", at(75, 10));
    assert!(near(at(90, 25), [0, 0, 0]), "{:?}", at(90, 25));
    assert_eq!(at(82, 18), [255, 255, 255]);
    assert_eq!(at(75, 25), [255, 255, 255]);
    // A line drawn by hand, and the dot where the pen only touched.
    assert!(near(at(50, 55), [0, 0, 0]), "{:?}", at(50, 55));
    assert!(at(95, 55)[0] < 100 && at(94, 54)[0] < 100, "{:?} {:?}", at(95, 55), at(94, 54));
    assert_eq!(at(97, 55), [255, 255, 255]);
}

#[test]
fn an_appearance_of_its_own_comes_first_and_bad_numbers_draw_nothing() {
    let at = page(
        "",
        "<</Subtype/Square/Rect[10 10 40 40]/IC[1 0 0]/AP<</N 5 0 R>>>>
         <</Subtype/Square/Rect[60 60 60 60]/IC[1 0 0]>>
         <</Subtype/Highlight/Rect[0 0 100 100]/QuadPoints[60 40 90 40 60]>>
         <</Subtype/Line/Rect[0 0 100 100]/L[60 20]>>
         <</Subtype/Polygon/Rect[0 0 100 100]/Vertices 7>>
         <</Subtype/Ink/Rect[0 0 100 100]/InkList[3 [] null]>>
         <</Subtype/Link/Rect[60 10 90 40]/Border[0 0 3]>>",
    );
    // The first has an appearance, an empty one, and that is what it looks like.
    for y in (5..100).step_by(10) {
        for x in (5..100).step_by(10) {
            assert_eq!(at(x, y), [255, 255, 255], "{x} {y}");
        }
    }
}

#[test]
fn an_annotation_that_does_not_turn_with_the_page() {
    // Ten points wide and twenty tall, its upper half red.
    let stamp = |flags: u32| format!("<</Subtype/Stamp/Rect[40 60 50 80]/F {flags}/AP<</N 6 0 R>>>>");
    // Turned with the page, a quarter of a turn clockwise: its upper left corner, (40, 80) on the
    // page, is 80 from the left of the image and 40 from its top, and the red half is to the right.
    let at = turned(90, "", &stamp(4));
    assert!(near(at(75, 55), [255, 0, 0]), "{:?}", at(75, 55));
    assert_eq!(at(65, 55), [255, 255, 255]);
    assert_eq!(at(85, 45), [255, 255, 255]);
    // Upright: it hangs from that same corner as it would on a page that is not turned.
    let at = turned(90, "", &stamp(20));
    assert!(near(at(85, 55), [255, 0, 0]), "{:?}", at(85, 55));
    assert_eq!(at(85, 45), [255, 255, 255]);
    assert_eq!(at(75, 55), [255, 255, 255]);
    assert_eq!(at(95, 55), [255, 255, 255]);
    // On a page that is not turned the flag changes nothing.
    for flags in [4, 20] {
        let at = page("", &stamp(flags));
        assert!(near(at(45, 75), [255, 0, 0]), "{:?}", at(45, 75));
        assert_eq!(at(45, 65), [255, 255, 255]);
    }
}
