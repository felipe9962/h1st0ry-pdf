//! Tiling patterns whose cells are images larger than their samples: the cells are kept as the
//! images they are of and their pixels made as the page is painted, and those are the pixels of
//! cells painted one by one first, which is what a cell with anything else in it gets.

use h1_core::doc::Document;
use h1_render::Renderer;

/// A page of 200 × 150 points with a tiling pattern `P1` (the entries of its dictionary in `tile`,
/// its content in `cell`), an image `Im` of 4 × 3 samples and a stencil `Mk` of 8 × 8, drawn
/// `side` pixels wide.
fn render(content: &str, tile: &str, cell: &str, side: u32) -> Vec<u8> {
    let samples: Vec<u8> = (0..36u32).map(|i| (i * 53 % 128) as u8).collect();
    let mut pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 150]/Contents 4 0 R/Resources<</Pattern<</P1 5 0 R>>/XObject<</Mk 7 0 R>>/ExtGState<</Half<</ca .5>>>>/Font<</F1 8 0 R>>>>>>endobj
8 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
5 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1{tile}/Resources<</XObject<</Im 6 0 R>>>>/Length {}>>stream
{cell}
endstream endobj
7 0 obj<</Type/XObject/Subtype/Image/ImageMask true/Width 8/Height 8/BitsPerComponent 1/Length 8>>stream
\x18\x3c\x7e\x5a\x7e\x24\x42\x00
endstream endobj
6 0 obj<</Type/XObject/Subtype/Image/Width 4/Height 3/BitsPerComponent 8/ColorSpace/DeviceRGB/Length 36>>stream
",
        content.len(),
        cell.len(),
    )
    .into_bytes();
    pdf.extend(&samples);
    pdf.extend(b"\nendstream endobj\ntrailer<</Root 1 0 R>>\n%%EOF");
    let mut renderer = Renderer::new(Document::from_bytes(pdf).unwrap());
    let image = renderer.render(0, side, None).unwrap();
    assert_eq!(image.width, side as usize);
    image.rgb
}

/// The same cell with a small square painted first, in the middle of what the image then covers
/// and lets nothing through: the same pixels, of a cell that is painted when it is met.
fn both(content: &str, tile: &str, cell: &str, side: u32) {
    let kept = render(content, tile, cell, side);
    let painted = render(content, tile, &format!("1 0 0 rg 12 8 3 3 re f {cell}"), side);
    assert!(kept == painted, "{content} | {tile} | {cell} | {side}");
    // And something of the image is there.
    let mut colours: Vec<&[u8]> = kept.chunks_exact(3).collect();
    colours.sort_unstable();
    colours.dedup();
    assert!(colours.len() > 8, "{content} | {tile} | {cell} | {side}: {} colours", colours.len());
}

const FILL: &str = "/Pattern cs /P1 scn 0 0 200 150 re f";

#[test]
fn cells_of_an_image_side_by_side() {
    let tile = "/BBox[0 0 37.3 21.7]/XStep 37.3/YStep 21.7";
    let cell = "q 37.3 0 0 21.7 0 0 cm /Im Do Q";
    for side in [200, 1100] {
        both(FILL, tile, cell, side);
        both(FILL, &format!("{tile}/Matrix[1 0 0 1 -13.4 7.9]"), cell, side);
        both(FILL, &format!("{tile}/Matrix[2.5 0 0 -1.5 3 150]"), cell, side);
        // Under paint that lets what is below be seen, and over other paint.
        both(&format!("0 .5 0 rg 20 20 150 100 re f /Half gs {FILL}"), tile, cell, side);
        // A part of the page, and a shape that is not a rectangle.
        both("/Pattern cs /P1 scn 31.5 17.25 90.5 61 re f", tile, cell, side);
        both("/Pattern cs /P1 scn 20 10 m 190 40 l 100 140 l 60 70 l f", tile, cell, side);
    }
}

#[test]
fn cells_of_an_image_under_clips() {
    let tile = "/BBox[0 0 37.3 21.7]/XStep 37.3/YStep 21.7";
    let cell = "q 37.3 0 0 21.7 0 0 cm /Im Do Q";
    for side in [200, 1100] {
        // A clip that is not a rectangle, with the whole of it filled and with less.
        both(&format!("10 10 m 190 20 l 150 140 l 30 120 l h W n {FILL}"), tile, cell, side);
        both("10 10 m 190 20 l 150 140 l 30 120 l h W n /Pattern cs /P1 scn 40 30 100 80 re f", tile, cell, side);
        // Two, one inside the other.
        both(&format!("10 10 m 190 20 l 150 140 l 30 120 l h W n 50 20 m 150 60 l 90 130 l h W n {FILL}"), tile, cell, side);
        // A clip in the cell itself.
        both(FILL, tile, &format!("1 1 m 36 3 l 18 21 l h W n {cell}"), side);
    }
}

#[test]
fn cells_that_lie_on_each_other_and_cells_apart() {
    let cell = "q 40 0 0 30 0 0 cm /Im Do Q";
    for side in [200, 1100] {
        both(FILL, "/BBox[0 0 40 30]/XStep 31.5/YStep 22.25", cell, side);
        both(FILL, "/BBox[0 0 40 30]/XStep 53/YStep 41.5", cell, side);
        // An image that leaves a part of its cell bare, and two in a cell.
        both(FILL, "/BBox[0 0 40 30]/XStep 40/YStep 30", "q 30.5 0 0 30 4.25 0 cm /Im Do Q", side);
        both(FILL, "/BBox[0 0 40 30]/XStep 40/YStep 30", "q 22 0 0 30 0 0 cm /Im Do Q q 18 0 0 14.5 22 15.5 cm /Im Do Q", side);
    }
}

#[test]
fn text_and_stencils_filled_with_cells_of_an_image() {
    let tile = "/BBox[0 0 37.3 21.7]/XStep 37.3/YStep 21.7";
    let cell = "q 37.3 0 0 21.7 0 0 cm /Im Do Q";
    for side in [200, 1100] {
        both("/Pattern cs /P1 scn BT /F1 70 Tf 8 50 Td (Hola) Tj ET", tile, cell, side);
        both("/Pattern cs /P1 scn q 150 0 0 110 25 20 cm /Mk Do Q", tile, cell, side);
        // As the stroke of a path.
        both("/Pattern CS /P1 SCN 14 w 30 30 m 170 50 l 60 120 l S", tile, cell, side);
    }
}
