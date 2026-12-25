//! The page is a group of its own: what is painted on it mixes with what was painted there before,
//! and where nothing was there is nothing to mix with. The paper comes last, under all of it.

use std::fmt::Write;

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

/// What half of the page is painted with first, and what is painted then over all of it.
const BACK: [f64; 3] = [0.8, 0.2, 0.4];
const INK: [f64; 3] = [0.2, 0.6, 0.2];

const MODES: [&str; 9] = ["Normal", "Multiply", "Screen", "Darken", "Lighten", "Difference", "Exclusion", "Overlay", "HardLight"];

/// One channel of `s` over `b` with a blend mode.
fn blend(mode: &str, b: f64, s: f64) -> f64 {
    let hard = |b: f64, s: f64| if s <= 0.5 { 2.0 * b * s } else { 1.0 - 2.0 * (1.0 - b) * (1.0 - s) };
    match mode {
        "Normal" => s,
        "Multiply" => b * s,
        "Screen" => b + s - b * s,
        "Darken" => b.min(s),
        "Lighten" => b.max(s),
        "Difference" => (b - s).abs(),
        "Exclusion" => b + s - 2.0 * b * s,
        "Overlay" => hard(s, b),
        "HardLight" => hard(b, s),
        _ => unreachable!(),
    }
}

/// Draws a page of 100 × 100 points, one pixel each: its pixels from the top left corner. `page` goes
/// in its dictionary; the form `/Fm` holds `form`, with `dict` in its dictionary.
fn render(page: &str, dict: &str, form: &str, content: &str) -> Vec<[u8; 3]> {
    let mut states = String::from("/Half<</ca .5/CA .5>>");
    for m in MODES {
        write!(states, "/{m}<</BM/{m}>>").unwrap();
    }
    let resources = format!("/ExtGState<<{states}>>/XObject<</Fm 5 0 R>>");
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<<{resources}>>{page}>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
5 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Resources<<{resources}>>{dict}/Length {}>>stream
{form}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
        form.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, 100, None).unwrap();
    assert_eq!((image.width, image.height), (100, 100));
    image.rgb.chunks_exact(3).map(|p| [p[0], p[1], p[2]]).collect()
}

/// The left half of the page painted.
fn back() -> String {
    format!("{} {} {} rg 0 0 50 100 re f ", BACK[0], BACK[1], BACK[2])
}

/// All of the page painted.
fn ink() -> String {
    format!("{} {} {} rg 0 0 100 100 re f ", INK[0], INK[1], INK[2])
}

/// Whether every pixel of the left half is `left` and every one of the right half `right`, each
/// channel from nothing to one.
#[track_caller]
fn halves(px: &[[u8; 3]], left: [f64; 3], right: [f64; 3], what: &str) {
    for (i, p) in px.iter().enumerate() {
        let want = if i % 100 < 50 { left } else { right };
        for c in 0..3 {
            let w = want[c] * 255.0;
            assert!((p[c] as f64 - w).abs() <= 1.0, "{what}: {p:?} at {},{} for {want:?}", i % 100, i / 100);
        }
    }
}

fn each(f: impl Fn(usize) -> f64) -> [f64; 3] {
    [f(0), f(1), f(2)]
}

/// The pages: one that says nothing of its group, and those that say what it is.
const PAGES: [&str; 4] = [
    "",
    "/Group<</S/Transparency/CS/DeviceRGB>>",
    "/Group<</S/Transparency/CS/DeviceRGB/I true>>",
    "/Group<</Type/Group/S/Transparency/I false>>",
];

#[test]
fn a_blend_mode_over_bare_paper_shows_the_colour_as_it_is() {
    for mode in MODES {
        let mixed = each(|c| blend(mode, BACK[c], INK[c]));
        let content = format!("{}/{mode} gs {}", back(), ink());
        let plain = render("", "", "", &content);
        halves(&plain, mixed, INK, mode);
        // The same whatever the page says of its group.
        for page in PAGES {
            assert!(render(page, "", "", &content) == plain, "{mode} with {page}");
        }
    }
}

#[test]
fn see_through_paint_lets_the_paper_show() {
    for mode in MODES {
        let mixed = each(|c| 0.5 * blend(mode, BACK[c], INK[c]) + 0.5 * BACK[c]);
        let alone = each(|c| 0.5 * INK[c] + 0.5);
        let content = format!("{}/{mode} gs /Half gs {}", back(), ink());
        let plain = render("", "", "", &content);
        halves(&plain, mixed, alone, mode);
        for page in PAGES {
            assert!(render(page, "", "", &content) == plain, "{mode} with {page}");
        }
        // Twice: the second mixes with the first, which is there now.
        let twice = format!("{}/{mode} gs /Half gs {} {}", back(), ink(), ink());
        let first = each(|c| 0.5 * blend(mode, BACK[c], INK[c]) + 0.5 * BACK[c]);
        let mixed = each(|c| 0.5 * blend(mode, first[c], INK[c]) + 0.5 * first[c]);
        // Where the first left half of the paper bare, half of the second is as it is and the other
        // half mixes with the first: the colour that was there was the ink, whatever shows of it.
        let alone = each(|c| 0.5 * (0.5 * INK[c] + 0.5 * blend(mode, INK[c], INK[c])) + 0.5 * (0.5 * INK[c] + 0.5));
        halves(&render("", "", "", &twice), mixed, alone, mode);
    }
}

#[test]
fn groups_over_bare_paper() {
    for mode in MODES {
        let form = format!("/{mode} gs {}", ink());
        let content = format!("{}/Fm Do", back());
        let mixed = each(|c| blend(mode, BACK[c], INK[c]));
        // A form that is no group, and a group that is not isolated, mix with what the page has.
        for dict in ["", "/Group<</S/Transparency>>", "/Group<</S/Transparency/I false/K true>>"] {
            for page in PAGES {
                halves(&render(page, dict, &form, &content), mixed, INK, &format!("{mode} in {dict} on {page}"));
            }
        }
        // An isolated one has nothing under it to mix with, anywhere.
        for page in PAGES {
            halves(&render(page, "/Group<</S/Transparency/I true>>", &form, &content), INK, INK, mode);
        }
        // A group laid see-through: half of what it comes to, over what there was.
        let content = format!("{}/Half gs /Fm Do", back());
        let mixed = each(|c| 0.5 * blend(mode, BACK[c], INK[c]) + 0.5 * BACK[c]);
        let alone = each(|c| 0.5 * INK[c] + 0.5);
        halves(&render("", "/Group<</S/Transparency>>", &form, &content), mixed, alone, mode);
        // And one laid with a blend mode mixes as a whole.
        let form = ink();
        let content = format!("{}/{mode} gs /Fm Do", back());
        let mixed = each(|c| blend(mode, BACK[c], INK[c]));
        for dict in ["/Group<</S/Transparency>>", "/Group<</S/Transparency/I true>>"] {
            halves(&render("", dict, &form, &content), mixed, INK, &format!("{mode} of {dict}"));
        }
    }
}
