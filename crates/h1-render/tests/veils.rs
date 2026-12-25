//! The small and the thin where paint is not just laid on the page: inside transparency groups, with
//! a blend mode, see-through, under a soft mask. A mark smaller than a pixel is there the part of the
//! pixel that it covers, of what any other paint would be there.

use std::fmt::Write;

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

/// What is painted first, all over the page, and what the marks are painted with.
const BACK: [f64; 3] = [0.9, 0.7, 0.3];
const INK: [f64; 3] = [0.2, 0.6, 0.9];

const MODES: [&str; 8] = ["Multiply", "Screen", "Darken", "Lighten", "Difference", "Exclusion", "Overlay", "HardLight"];

/// One channel of `ink` over `back` with a blend mode.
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

/// How much a soft mask of ten bars, each lighter than the one before, lets through at `x`.
fn bar(x: usize) -> f64 {
    (x / 10) as f64 / 9.0
}

/// Draws a page of 100 × 100 points, one pixel each: its pixels from the top left corner. `page` goes
/// in its dictionary; the form `/Fm` holds `form`, with `dict` in its dictionary.
fn render(page: &str, dict: &str, form: &str, content: &str) -> Vec<[u8; 3]> {
    let mut states = String::from("/Half<</ca .5/CA .5>>/Mask<</SMask<</S/Luminosity/G 6 0 R>>>>/MaskMul<</SMask<</S/Luminosity/G 6 0 R>>/BM/Multiply>>");
    for m in MODES {
        write!(states, "/{m}<</BM/{m}>>").unwrap();
    }
    let resources = format!("/ExtGState<<{states}>>/Font<</F1 5 0 R>>/XObject<</Fm 7 0 R>>");
    let mask: String = (0..10).map(|k| format!("{:.5} g {} 0 10 100 re f ", bar(k * 10), k * 10)).collect();
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<<{resources}>>{page}>>endobj
5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
6 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Group<</S/Transparency/CS/DeviceGray>>/Length {}>>stream
{mask}
endstream endobj
7 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Resources<<{resources}>>{dict}/Length {}>>stream
{form}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
        mask.len(),
        form.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, 100, None).unwrap();
    assert_eq!((image.width, image.height), (100, 100));
    image.rgb.chunks_exact(3).map(|p| [p[0], p[1], p[2]]).collect()
}

/// The page painted all over, and the colour of the marks.
fn back() -> String {
    format!("{} {} {} rg 0 0 100 100 re f ", BACK[0], BACK[1], BACK[2])
}

fn ink() -> String {
    format!("{} {} {} rg {} {} {} RG ", INK[0], INK[1], INK[2], INK[0], INK[1], INK[2])
}

/// One mark in each pixel from 10 to 90 both ways, all alike, and the part of the pixel that each
/// covers: squares, outlines of three sides, short lines, round dots, and long lines in one path.
fn marks(kind: usize) -> (String, f64) {
    let mut c = String::new();
    let each = |c: &mut String, f: &dyn Fn(&mut String, f64, f64)| {
        for j in 10..90 {
            for i in 10..90 {
                f(c, i as f64, j as f64);
            }
        }
    };
    match kind {
        0 => {
            each(&mut c, &|c, x, y| write!(c, "{} {} .5 .5 re f ", x + 0.25, y + 0.25).unwrap());
            (c, 0.25)
        }
        1 => {
            each(&mut c, &|c, x, y| write!(c, "{} {} m {} {} l {} {} l f ", x + 0.1, y + 0.1, x + 0.9, y + 0.1, x + 0.1, y + 0.6).unwrap());
            (c, 0.2)
        }
        2 => {
            c += ".25 w ";
            each(&mut c, &|c, x, y| write!(c, "{x} {} m {} {} l S ", y + 0.5, x + 1.0, y + 0.5).unwrap());
            (c, 0.25)
        }
        3 => {
            c += "1 J .5 w ";
            each(&mut c, &|c, x, y| write!(c, "{} {} m {} {} l S ", x + 0.5, y + 0.5, x + 0.5, y + 0.5).unwrap());
            (c, std::f64::consts::PI / 16.0)
        }
        _ => {
            c += ".2 w ";
            for j in 10..90 {
                write!(c, "10 {} m 90 {} l ", j as f64 + 0.5, j as f64 + 0.5).unwrap();
            }
            (c + "S ", 0.2)
        }
    }
}

const KINDS: [&str; 5] = ["squares", "outlines", "short lines", "dots", "long lines"];

/// Whether every pixel with a mark is `want(x, part)` of it, `part` being how much of the pixel the
/// mark covers, and the rest of the page what was painted first.
fn check(what: &str, got: &[[u8; 3]], part: f64, want: impl Fn(usize, f64) -> [f64; 3]) {
    for y in 0..100 {
        for x in 0..100 {
            let marked = (11..89).contains(&x) && (11..89).contains(&y);
            if !marked && (9..91).contains(&x) && (9..91).contains(&y) {
                continue;
            }
            let w = if marked { want(x, part) } else { BACK };
            let g = got[y * 100 + x];
            for k in 0..3 {
                assert!((g[k] as f64 - w[k] * 255.0).abs() <= 2.0, "{what}: at {x}, {y}: {g:?}, not {:?}", w.map(|v| (v * 255.0).round()));
            }
        }
    }
}

/// `part` of a pixel painted with the ink, with a blend mode.
fn mix(mode: &str, part: f64) -> [f64; 3] {
    std::array::from_fn(|k| BACK[k] * (1.0 - part) + part * blend(mode, BACK[k], INK[k]))
}

/// The same in a knockout group that painted the back itself, on a white page: the mark is there
/// instead of it, and what it lets through of what is under it, `1 - opacity`, is what was there
/// before the group; the page, which is also what a blend mode is with.
fn instead(mode: &str, part: f64, opacity: f64) -> [f64; 3] {
    std::array::from_fn(|k| BACK[k] * (1.0 - part) + part * (1.0 - opacity + opacity * blend(mode, 1.0, INK[k])))
}

#[test]
fn a_mark_is_the_part_of_its_pixel_that_it_covers() {
    for (kind, what) in KINDS.iter().enumerate() {
        let (marks, part) = marks(kind);
        check(what, &render("", "", "", &format!("{}{}{marks}", back(), ink())), part, |_, a| mix("Normal", a));
        check(&format!("{what}, see-through"), &render("", "", "", &format!("{}/Half gs {}{marks}", back(), ink())), part, |_, a| mix("Normal", a * 0.5));
    }
}

#[test]
fn with_a_blend_mode() {
    for (kind, what) in KINDS.iter().enumerate() {
        let (marks, part) = marks(kind);
        for mode in MODES {
            let got = render("", "", "", &format!("{}/{mode} gs {}{marks}", back(), ink()));
            check(&format!("{what}, {mode}"), &got, part, |_, a| mix(mode, a));
        }
    }
}

#[test]
fn under_a_soft_mask() {
    for (kind, what) in KINDS.iter().enumerate() {
        let (marks, part) = marks(kind);
        let got = render("", "", "", &format!("{}/Mask gs {}{marks}", back(), ink()));
        check(what, &got, part, |x, a| mix("Normal", a * bar(x)));
        let got = render("", "", "", &format!("{}/MaskMul gs {}{marks}", back(), ink()));
        check(&format!("{what}, with a blend mode"), &got, part, |x, a| mix("Multiply", a * bar(x)));
    }
}

const GROUPS: [(&str, &str); 4] = [
    ("a group", "/Group<</S/Transparency>>"),
    ("a group apart", "/Group<</S/Transparency/I true>>"),
    ("a knockout group", "/Group<</S/Transparency/K true>>"),
    ("a knockout group apart", "/Group<</S/Transparency/I true/K true>>"),
];

const PAGES: [(&str, &str); 2] = [("", ""), (", in the group of the page", "/Group<</S/Transparency/CS/DeviceRGB>>")];

#[test]
fn in_a_group() {
    for (kind, what) in KINDS.iter().enumerate() {
        let (marks, part) = marks(kind);
        let inside = format!("{}{marks}", ink());
        for (of_page, page) in PAGES {
            check(&format!("{what}{of_page}"), &render(page, "", "", &format!("{}{inside}", back())), part, |_, a| mix("Normal", a));
            for (group, dict) in GROUPS {
                let what = format!("{what} in {group}{of_page}");
                check(&what, &render(page, dict, &inside, &format!("{}/Fm Do", back())), part, |_, a| mix("Normal", a));
                // The group as one thing, see-through or with a blend mode.
                check(&format!("{what}, see-through"), &render(page, dict, &inside, &format!("{}/Half gs /Fm Do", back())), part, |_, a| mix("Normal", a * 0.5));
                check(&format!("{what}, Multiply"), &render(page, dict, &inside, &format!("{}/Multiply gs /Fm Do", back())), part, |_, a| mix("Multiply", a));
                check(&format!("{what}, under a mask"), &render(page, dict, &inside, &format!("{}/Mask gs /Fm Do", back())), part, |x, a| mix("Normal", a * bar(x)));
            }
        }
    }
}

#[test]
fn veiled_in_a_group() {
    for (kind, what) in KINDS.iter().enumerate() {
        let (marks, part) = marks(kind);
        for (of_page, page) in PAGES {
            for (group, dict) in GROUPS {
                let what = format!("{what} in {group}{of_page}");
                let apart = dict.contains("/I true");
                // Each mark see-through: one to a pixel, so that in a knockout group it is no other.
                let got = render(page, dict, &format!("/Half gs {}{marks}", ink()), &format!("{}/Fm Do", back()));
                check(&format!("{what}, each see-through"), &got, part, |_, a| mix("Normal", a * 0.5));
                // A blend mode is with what is under the mark: nothing, in a group apart from the page.
                let got = render(page, dict, &format!("/Difference gs {}{marks}", ink()), &format!("{}/Fm Do", back()));
                check(&format!("{what}, each with Difference"), &got, part, |_, a| mix(if apart { "Normal" } else { "Difference" }, a));
                // And what was painted in the group is under it, unless each thing in it is painted
                // as if it were the first.
                let knockout = dict.contains("/K true");
                let got = render(page, dict, &format!("{}/Difference gs {}{marks}", back(), ink()), "/Fm Do");
                // Under the group there is that of the page with nothing in it yet, whether the page
                // says what its group is or not: the paper is under them all.
                check(&format!("{what}, each with Difference over the group's own"), &got, part, |_, a| {
                    if knockout { instead("Normal", a, 1.0) } else { mix("Difference", a) }
                });
                let got = render(page, dict, &format!("{}/MaskMul gs {}{marks}", back(), ink()), "/Fm Do");
                check(&format!("{what}, each under a mask"), &got, part, |x, a| if knockout { instead("Normal", a, bar(x)) } else { mix("Multiply", a * bar(x)) });
            }
        }
    }
}

/// Opaque squares a quarter of a pixel wide, four in every pixel, of one colour.
fn squares() -> String {
    let mut c = String::from("0 .4 0 rg ");
    for j in 0..200 {
        for i in 0..200 {
            write!(c, "{:.2} {:.2} .25 .25 re f ", i as f64 * 0.5 + 0.1, j as f64 * 0.5 + 0.1).unwrap();
        }
    }
    c
}

/// Lines a twentieth of a pixel wide, a path each: across, up and aslant, over each other.
fn hairs() -> String {
    let mut c = String::from(".05 w .6 0 .2 RG ");
    for i in 0..400 {
        let v = i as f64 * 0.25 + 0.1;
        write!(c, "0 {v:.2} m 100 {v:.2} l S {v:.2} 0 m {v:.2} 100 l S {v:.2} 0 m {:.2} 100 l S ", v + 30.0).unwrap();
    }
    c
}

/// Letters smaller than a pixel.
fn tiny_text() -> String {
    let mut c = String::from("BT /F1 .8 Tf ");
    for j in 0..200 {
        write!(c, "1 0 0 1 0 {:.1} Tm ({}) Tj ", j as f64 * 0.5, "ox".repeat(120)).unwrap();
    }
    c + "ET "
}

/// Marks that lie on each other are in a group what they are on the page, when the group is but a
/// way of saying the same: one that is not apart from the page, or a knockout group of opaque marks,
/// where the last one painted hides the others as it does anywhere.
#[test]
fn many_to_a_pixel() {
    let bodies: [(&str, fn() -> String); 3] = [("squares", squares), ("hairs", hairs), ("tiny text", tiny_text)];
    for (what, body) in bodies {
        let body = body();
        let open = render("", "", "", &body);
        let ink = open.iter().filter(|p| p.iter().any(|&v| v < 250)).count();
        assert!(ink > 5000, "{what}: {ink} pixels with paint");
        for (of_page, page) in PAGES {
            for (group, dict) in [("no group", ""), GROUPS[0], GROUPS[2], GROUPS[3]] {
                let got = render(page, dict, &body, "/Fm Do");
                for (i, (a, b)) in open.iter().zip(&got).enumerate() {
                    assert!((0..3).all(|k| a[k].abs_diff(b[k]) <= 1), "{what} in {group}{of_page}: at {}, {}: {b:?}, and on the page {a:?}", i % 100, i / 100);
                }
            }
        }
    }
    // The squares are four to a pixel and a sixteenth of it each: a quarter of it in all, and not
    // what is left of four coats of a sixteenth.
    let open = render("", "", "", &squares());
    for p in &open[2020..2080] {
        assert!(p[0].abs_diff(191) <= 1 && p[1].abs_diff(217) <= 1, "{p:?}");
    }
}
