//! Soft masks whose group is a gradient, which are made as the paint they are of, and gradients of
//! one colour alone, which are that colour: what a page gets that says "this much of black here"
//! with a mask of light and dark over a gradient that goes from black to black.

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

/// What is painted first, all over the page, and what is painted through the masks.
const BACK: [f64; 3] = [0.9, 0.7, 0.3];
const INK: [f64; 3] = [0.2, 0.4, 0.8];

/// A page of 120 × 80 points, `side` pixels wide. Its soft masks `/M` (of luminosity) and `/A` (of
/// opacity) have the form with `mask` for a group, with `group` in the dictionary of that group:
/// in it `/Grad` goes from black at the left to white at the right. `/Flat`, `/FlatAx` and
/// `/Ring` are gradients from `INK` to `INK`: between two circles and beyond, between two lines
/// and beyond, and between two circles alone. `/Cell` and `/CellInk` are cells as large as the
/// page, of `/Flat` and of `INK` through `/M`.
fn render(content: &str, mask: &str, group: &str, side: u32) -> Vec<u8> {
    let ink = format!("{} {} {}", INK[0], INK[1], INK[2]);
    let states = "/ExtGState<</M<</SMask<</S/Luminosity/G 6 0 R>>>>/A<</SMask<</S/Alpha/G 6 0 R>>>>>>";
    let flat = |kind: &str| format!("<</PatternType 2/Shading<</ColorSpace/DeviceRGB/Function<</FunctionType 2/Domain[0 1]/C0[{ink}]/C1[{ink}]/N 1>>{kind}>>>>");
    let cell = |fill: &str| {
        let body = format!("/M gs {fill} 0 0 120 80 re f");
        format!("<</PatternType 1/PaintType 1/TilingType 1/BBox[0 0 120 80]/XStep 120/YStep 80/Resources<<{states}/Pattern<</Flat 7 0 R>>>>/Length {}>>stream\n{body}\nendstream", body.len())
    };
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 120 80]/Contents 4 0 R/Resources<<{states}/Pattern<</Flat 7 0 R/FlatAx 8 0 R/Ring 9 0 R/Cell 10 0 R/CellInk 12 0 R>>>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
6 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 120 80]/Group<</S/Transparency/CS/DeviceRGB{group}>>/Resources<</Pattern<</Grad 11 0 R>>>>/Length {}>>stream
{mask}
endstream endobj
7 0 obj{}endobj
8 0 obj{}endobj
9 0 obj{}endobj
10 0 obj{} endobj
11 0 obj<</PatternType 2/Shading<</ShadingType 2/ColorSpace/DeviceGray/Coords[0 0 120 0]/Function<</FunctionType 2/Domain[0 1]/C0[0]/C1[1]/N 1>>/Extend[true true]>>>>endobj
12 0 obj{} endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
        mask.len(),
        flat("/ShadingType 3/Coords[60 40 10 50 45 70]/Extend[true true]"),
        flat("/ShadingType 2/Coords[10 0 90 30]/Extend[true true]"),
        flat("/ShadingType 3/Coords[60 40 10 60 40 30]"),
        cell("/Pattern cs /Flat scn"),
        cell(&format!("{ink} rg")),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, side, None).unwrap();
    assert_eq!(image.width, side as usize);
    image.rgb
}

/// The mask that the gradient is: all the page, from black to white.
const GRADIENT: &str = "/Pattern cs /Grad scn 0 0 120 80 re f";

fn back() -> String {
    format!("{} {} {} rg 0 0 120 80 re f ", BACK[0], BACK[1], BACK[2])
}

/// `INK` over `BACK`, as much as `part` of it, in levels.
fn mixed(part: f64) -> [f64; 3] {
    [0, 1, 2].map(|i| 255.0 * (BACK[i] + (INK[i] - BACK[i]) * part))
}

#[track_caller]
fn near(got: &[u8], want: [f64; 3], by: f64, what: &str) {
    assert!((0..3).all(|i| (got[i] as f64 - want[i]).abs() <= by), "{what}: {got:?} for {want:?}");
}

#[test]
fn a_mask_of_a_gradient_lets_through_what_the_gradient_says() {
    let ink = format!("{} {} {} rg", INK[0], INK[1], INK[2]);
    let content = format!("{}/M gs {ink} 0 0 120 80 re f", back());
    for side in [120usize, 1500] {
        let got = render(&content, GRADIENT, "", side as u32);
        let high = got.len() / 3 / side;
        for y in [0, high / 3, high - 1] {
            for x in 0..side {
                let part = (x as f64 + 0.5) / side as f64;
                near(&got[(y * side + x) * 3..][..3], mixed(part), 1.2, &format!("{side}: {x}, {y}"));
            }
        }
        // A group that knocks out is painted the way of any other group, and with one thing in
        // it that is the same group.
        let other = render(&content, GRADIENT, "/K true", side as u32);
        assert!(got.iter().zip(&other).all(|(a, b)| a.abs_diff(*b) <= 1), "{side}");
    }
    // A mask of opacity: where its group has painted, whatever the colour.
    let content = format!("{}/A gs {ink} 0 0 120 80 re f", back());
    let got = render(&content, "/Pattern cs /Grad scn 0 0 60 80 re f", "", 120);
    for y in [0, 40, 79] {
        for x in 0..120 {
            near(&got[(y * 120 + x) * 3..][..3], mixed(if x < 60 { 1.0 } else { 0.0 }), 0.6, &format!("{x}, {y}"));
        }
    }
}

#[test]
fn a_gradient_of_one_colour_is_that_colour() {
    let ink = format!("{} {} {} rg", INK[0], INK[1], INK[2]);
    // All the page, a shape with slanted edges, and a stroke; through a mask and with none.
    let shapes = ["0 0 120 80 re f", "10 5 m 110 30 l 40 75 l f", "6 w 10 70 m 60 10 l 110 70 l S"];
    for side in [120, 333] {
        for shape in shapes {
            for veil in ["", "/M gs "] {
                let plain = render(&format!("{}{veil}{ink} {} RG {shape}", back(), &ink[..ink.len() - 3]), GRADIENT, "", side);
                for name in ["Flat", "FlatAx"] {
                    let got = render(&format!("{}{veil}/Pattern cs /{name} scn /Pattern CS /{name} SCN {shape}", back()), GRADIENT, "", side);
                    assert!(got == plain, "{name} {veil}{shape} at {side}");
                }
                // And something was painted.
                let bare = render(&back(), GRADIENT, "", side);
                assert!(plain != bare, "{veil}{shape} at {side}");
            }
        }
        // The cell of a pattern that is all the page, filled so through a mask.
        let cell = render(&format!("{}/Pattern cs /Cell scn 0 0 120 80 re f", back()), GRADIENT, "", side);
        let same = render(&format!("{}/Pattern cs /CellInk scn 0 0 120 80 re f", back()), GRADIENT, "", side);
        assert!(cell == same, "cells at {side}");
        let direct = render(&format!("{}/M gs {ink} 0 0 120 80 re f", back()), GRADIENT, "", side);
        assert!(cell.iter().zip(&direct).all(|(a, b)| a.abs_diff(*b) <= 1), "cell at {side}");
    }
    // One that does not go beyond its circles paints between them alone.
    let got = render(&format!("{}/Pattern cs /Ring scn 0 0 120 80 re f", back()), GRADIENT, "", 120);
    let at = |x: usize, y: usize| &got[(y * 120 + x) * 3..][..3];
    near(at(60, 40), mixed(0.0), 0.6, "inside the ring");
    near(at(80, 40), mixed(1.0), 0.6, "on the ring");
    near(at(5, 5), mixed(0.0), 0.6, "outside the ring");
}
