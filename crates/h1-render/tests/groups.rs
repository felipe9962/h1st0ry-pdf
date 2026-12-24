//! Transparency groups inside knockout groups.

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

/// A page of 100 by 100 points, drawn at a pixel a point: an outer group with `outer` in its
/// /Group dictionary, and in it an inner form with `inner` in its own dictionary that paints a
/// red square and a blue one over part of it, each half there.
fn page(outer: &str, inner: &str) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
    let content = "/Outer Do";
    let outer_content = "/Inner Do";
    let inner_content = "/H gs 1 0 0 rg 10 10 50 50 re f 0 0 1 rg 40 40 50 50 re f";
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<</XObject<</Outer 5 0 R>>>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
5 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Group<</S/Transparency{outer}>>/Resources<</XObject<</Inner 6 0 R>>>>/Length {}>>stream
{outer_content}
endstream endobj
6 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]{inner}/Resources<</ExtGState<</H<</ca 0.5>>>>>>/Length {}>>stream
{inner_content}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
        outer_content.len(),
        inner_content.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, 100, None).unwrap();
    move |x, y| {
        let at = ((99 - y) * image.width + x) * 3;
        [image.rgb[at], image.rgb[at + 1], image.rgb[at + 2]]
    }
}

fn near(got: [u8; 3], want: [u8; 3]) -> bool {
    got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 3)
}

const RED: [u8; 3] = [255, 128, 128];
const BLUE: [u8; 3] = [128, 128, 255];
/// The blue square over the red one, both showing.
const BOTH: [u8; 3] = [128, 64, 191];

#[test]
fn a_group_in_a_knockout_group_is_one_thing_painted() {
    for outer in ["/K true", "/K true/I true", "/K false", "/I true", ""] {
        for inner in ["/Group<</S/Transparency>>", "/Group<</S/Transparency/I true>>", "/Group<</S/Transparency/I false/K false>>"] {
            let at = page(outer, inner);
            assert!(near(at(20, 20), RED), "{outer} {inner} {:?}", at(20, 20));
            assert!(near(at(80, 80), BLUE), "{outer} {inner} {:?}", at(80, 80));
            // Inside the inner group the squares are painted one over the other, whatever the
            // outer one does with what is painted in it.
            assert!(near(at(50, 50), BOTH), "{outer} {inner} {:?}", at(50, 50));
            assert_eq!(at(5, 5), [255, 255, 255], "{outer} {inner}");
        }
    }
}

#[test]
fn a_plain_form_in_a_knockout_group_is_each_of_its_marks() {
    for outer in ["/K true", "/K true/I true"] {
        let at = page(outer, "");
        assert!(near(at(20, 20), RED), "{outer} {:?}", at(20, 20));
        // The blue square takes the place of the red one where it falls on it.
        assert!(near(at(50, 50), BLUE), "{outer} {:?}", at(50, 50));
        assert!(near(at(80, 80), BLUE), "{outer} {:?}", at(80, 80));
    }
    // And a knockout group of its own does the same in any other.
    for outer in ["", "/K true", "/I true"] {
        let at = page(outer, "/Group<</S/Transparency/K true>>");
        assert!(near(at(50, 50), BLUE), "{outer} {:?}", at(50, 50));
        assert!(near(at(20, 20), RED), "{outer} {:?}", at(20, 20));
    }
}
