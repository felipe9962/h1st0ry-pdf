//! Edge cases for tiling patterns, Type 3 fonts, optional content and shadings.

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};
use std::time::{Duration, Instant};

fn render(content: &str, resources: &str, objects: &str, side: u32) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<<{resources}>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
{objects}
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, side, None).unwrap();
    let (w, h, rgb) = (image.width, image.height, image.rgb);
    move |x, y| {
        let at = ((h - 1 - y) * w + x) * 3;
        [rgb[at], rgb[at + 1], rgb[at + 2]]
    }
}

fn near(got: [u8; 3], want: [u8; 3]) -> bool {
    got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 4)
}

// ---------------------------------------------------------------- tiling patterns

#[test]
fn overlapping_tiling_cells_keep_all_strips() {
    // Texture path: BBox [0 0 20 20] with XStep=10, YStep=10 (2x wider and taller than the step).
    let cell = "\
1 0 0 rg 11 0 3 5 re f
0 1 0 rg 5 11 4 3 re f
0 0 1 rg 15 15 4 4 re f";
    let obj = format!(
        "5 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 20 20]/XStep 10/YStep 10/Length {}>>stream\n{cell}\nendstream endobj",
        cell.len(),
    );
    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 5 0 R>>", &obj, 100);
    assert!(near(at(42, 42), [255, 0, 0]), "x overhang: {:?}", at(42, 42));
    assert!(near(at(47, 42), [0, 255, 0]), "y overhang: {:?}", at(47, 42));
    assert!(near(at(47, 47), [0, 0, 255]), "xy overhang: {:?}", at(47, 47));
    assert_eq!(at(42, 47), [255, 255, 255], "untouched corner: {:?}", at(42, 47));

    // Three periods wide: BBox [0 0 30 10], XStep=10, strip only in [22, 28].
    let cell3 = "1 0 0 rg 22 0 6 10 re f";
    let obj3 = format!(
        "5 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 30 10]/XStep 10/YStep 10/Length {}>>stream\n{cell3}\nendstream endobj",
        cell3.len(),
    );
    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 5 0 R>>", &obj3, 100);
    assert!(near(at(45, 45), [255, 0, 0]), "2-step overhang: {:?}", at(45, 45));
    assert_eq!(at(40, 45), [255, 255, 255], "gap between strips: {:?}", at(40, 45));

    // Direct path: XStep=50, YStep=50, BBox [0 0 80 80] (dx >= 48, few tiles).
    let direct = "\
1 0 0 rg 55 5 15 15 re f
0 1 0 rg 25 55 15 15 re f
0 0 1 rg 75 75 5 5 re f";
    let obj_d = format!(
        "5 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 80 80]/XStep 50/YStep 50/Length {}>>stream\n{direct}\nendstream endobj",
        direct.len(),
    );
    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 5 0 R>>", &obj_d, 100);
    assert!(near(at(12, 12), [255, 0, 0]), "direct x overhang: {:?}", at(12, 12));
    assert!(near(at(32, 12), [0, 255, 0]), "direct y overhang: {:?}", at(32, 12));
    assert!(near(at(27, 27), [0, 0, 255]), "direct xy overhang: {:?}", at(27, 27));
    assert_eq!(at(45, 45), [255, 255, 255], "direct untouched: {:?}", at(45, 45));
}

#[test]
fn negative_tiling_steps_tile_the_same_lattice() {
    let cell = "1 0 0 rg 0 0 10 10 re f 0 0 1 rg 10 10 10 10 re f";
    for (xs, ys) in [(-20, -20), (-20, 20), (20, -20)] {
        let obj = format!(
            "5 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 20 20]/XStep {xs}/YStep {ys}/Length {}>>stream\n{cell}\nendstream endobj",
            cell.len(),
        );
        let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 5 0 R>>", &obj, 100);
        assert!(near(at(5, 5), [255, 0, 0]), "{xs},{ys} (5,5): {:?}", at(5, 5));
        assert!(near(at(45, 45), [255, 0, 0]), "{xs},{ys} (45,45): {:?}", at(45, 45));
        assert!(near(at(15, 15), [0, 0, 255]), "{xs},{ys} (15,15): {:?}", at(15, 15));
        assert!(near(at(55, 55), [0, 0, 255]), "{xs},{ys} (55,55): {:?}", at(55, 55));
        assert_eq!(at(15, 5), [255, 255, 255], "{xs},{ys} (15,5): {:?}", at(15, 5));
    }

    // Overlapping cell with negative steps.
    let over = "1 0 0 rg 11 11 3 3 re f";
    let obj = format!(
        "5 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 15 15]/XStep -10/YStep -10/Length {}>>stream\n{over}\nendstream endobj",
        over.len(),
    );
    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 5 0 R>>", &obj, 100);
    assert!(near(at(42, 42), [255, 0, 0]), "neg overlap: {:?}", at(42, 42));
    assert_eq!(at(47, 47), [255, 255, 255], "neg overlap gap: {:?}", at(47, 47));
}

#[test]
fn tiling_cell_200000_pt_tall_draws_right_up_to_its_edge() {
    // Cell 10 x 200,000 pt (dx=10 < 48, 11 tiles across, so only `long` forces direct drawing).
    // Matrix shifts y by -199,950 so the top edge y=200,000 meets the bottom edge y=0 at page y=50.
    let cell = "\
0 0 1 rg 0 199950 10 40 re f
1 0 0 rg 0 199990 10 10 re f
0 1 0 rg 0 0 10 10 re f";
    let obj = format!(
        "5 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 10 200000]/XStep 10/YStep 200000/Matrix[1 0 0 1 0 -199950]/Length {}>>stream\n{cell}\nendstream endobj",
        cell.len(),
    );
    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 5 0 R>>", &obj, 100);
    assert!(near(at(55, 20), [0, 0, 255]), "blue below top band: {:?}", at(55, 20));
    assert!(near(at(55, 45), [255, 0, 0]), "red near top edge: {:?}", at(55, 45));
    assert!(near(at(55, 49), [255, 0, 0]), "red 1pt from 200,000 edge: {:?}", at(55, 49));
    assert!(near(at(55, 50), [0, 255, 0]), "green right across edge: {:?}", at(55, 50));
    assert!(near(at(55, 55), [0, 255, 0]), "green bottom band: {:?}", at(55, 55));
    assert_eq!(at(55, 75), [255, 255, 255], "empty middle of next cell: {:?}", at(55, 75));
}

#[test]
fn subpixel_tiling_steps_and_millions_of_cells_stay_fast() {
    // 0.01 x 0.01 pt cells across 100 x 100 pt: 100,000,000 cells.
    // Premultiplied mean (0.25, 0, 0.25, 0.5) over white -> (0.75, 0.5, 0.75) -> [191, 128, 191].
    let cell = "1 0 0 rg 0 0 0.005 0.005 re f 0 0 1 rg 0.005 0.005 0.005 0.005 re f";
    let obj = format!(
        "5 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 0.01 0.01]/XStep 0.01/YStep 0.01/Length {}>>stream\n{cell}\nendstream endobj",
        cell.len(),
    );
    let t = Instant::now();
    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 5 0 R>>", &obj, 100);
    assert!(t.elapsed() < Duration::from_secs(10), "100M cells took {:?}", t.elapsed());
    for (x, y) in [(10, 10), (50, 50), (85, 85)] {
        assert!(near(at(x, y), [191, 128, 191]), "({x},{y}): {:?}", at(x, y));
    }

    // Rotated subpixel cells: 1 x 1 cell scaled by 0.01 and rotated (0.008, 0.006).
    let rcell = "1 0 0 rg 0 0 0.5 1 re f";
    let robj = format!(
        "5 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 1 1]/XStep 1/YStep 1/Matrix[0.008 0.006 -0.006 0.008 0 0]/Length {}>>stream\n{rcell}\nendstream endobj",
        rcell.len(),
    );
    let t = Instant::now();
    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 5 0 R>>", &robj, 100);
    assert!(t.elapsed() < Duration::from_secs(10), "100M rotated cells took {:?}", t.elapsed());
    assert!(near(at(50, 50), [255, 128, 128]), "rotated half red: {:?}", at(50, 50));
}

#[test]
fn uncoloured_tiling_patterns_paint_in_supplied_colour() {
    // PaintType 2 cell with illegal green colour operators (ignored), plus a fill and a stroke.
    let cell = "0 1 0 rg 0 1 0 RG 0 0 10 10 re f 4 w 0 15 m 20 15 l S";
    let obj_tex = format!(
        "5 0 obj<</Type/Pattern/PatternType 1/PaintType 2/TilingType 1/BBox[0 0 20 20]/XStep 20/YStep 20/Length {}>>stream\n{cell}\nendstream endobj",
        cell.len(),
    );
    let content = "\
/CS1 cs 1 0 0 /P scn 0 0 50 100 re f
0 0 1 /P scn 50 0 50 100 re f";
    let res = "/ColorSpace<</CS1[/Pattern/DeviceRGB]>>/Pattern<</P 5 0 R>>";
    let at = render(content, res, &obj_tex, 100);
    assert!(near(at(25, 25), [255, 0, 0]), "left red fill: {:?}", at(25, 25));
    assert!(near(at(25, 35), [255, 0, 0]), "left red stroke: {:?}", at(25, 35));
    assert_eq!(at(35, 25), [255, 255, 255], "left gap: {:?}", at(35, 25));
    assert!(near(at(65, 25), [0, 0, 255]), "right blue fill: {:?}", at(65, 25));
    assert!(near(at(65, 35), [0, 0, 255]), "right blue stroke: {:?}", at(65, 35));
    assert_eq!(at(75, 25), [255, 255, 255], "right gap: {:?}", at(75, 25));

    // Direct path (XStep=50, YStep=50) and stroking with an uncoloured pattern.
    let cell_d = "0 1 0 rg 0 0 25 25 re f 10 w 0 38 m 50 38 l S";
    let obj_d = format!(
        "5 0 obj<</Type/Pattern/PatternType 1/PaintType 2/TilingType 1/BBox[0 0 50 50]/XStep 50/YStep 50/Length {}>>stream\n{cell_d}\nendstream endobj",
        cell_d.len(),
    );
    let at = render("/CS1 CS 1 0 1 /P SCN 100 w 0 50 m 100 50 l S", res, &obj_d, 100);
    assert!(near(at(12, 12), [255, 0, 255]), "direct magenta fill: {:?}", at(12, 12));
    assert!(near(at(12, 38), [255, 0, 255]), "direct magenta stroke: {:?}", at(12, 38));
    assert_eq!(at(38, 12), [255, 255, 255], "direct gap: {:?}", at(38, 12));
}

// ---------------------------------------------------------------- Type 3 fonts

#[test]
fn nested_type3_draws_right_and_does_not_reload_per_glyph() {
    let p_inner = "1000 0 0 0 1000 1000 d1 0 0 1000 1000 re f";
    let p_outer = "1000 0 d0 BT /F2 500 Tf 250 250 Td (A) Tj ET";
    let objs_indirect = format!(
        "10 0 obj<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]/FontMatrix[0.001 0 0 0.001 0 0]\
         /CharProcs<</A 11 0 R>>/Encoding<</Type/Encoding/Differences[65/A]>>/FirstChar 65/LastChar 65/Widths[1000]\
         /Resources<</Font<</F2 20 0 R>>>>>>endobj
11 0 obj<</Length {}>>stream\n{p_outer}\nendstream endobj
20 0 obj<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]/FontMatrix[0.001 0 0 0.001 0 0]\
         /CharProcs<</a 21 0 R>>/Encoding<</Type/Encoding/Differences[65/a]>>/FirstChar 65/LastChar 65/Widths[1000]>>endobj
21 0 obj<</Length {}>>stream\n{p_inner}\nendstream endobj",
        p_outer.len(),
        p_inner.len(),
    );
    let at = render("1 0 0 rg BT /F1 40 Tf 10 10 Td (AA) Tj ET", "/Font<</F1 10 0 R>>", &objs_indirect, 100);
    assert!(near(at(30, 30), [255, 0, 0]), "first glyph inner square: {:?}", at(30, 30));
    assert!(near(at(70, 30), [255, 0, 0]), "second glyph inner square: {:?}", at(70, 30));
    assert_eq!(at(15, 15), [255, 255, 255], "first glyph margin: {:?}", at(15, 15));
    assert_eq!(at(55, 15), [255, 255, 255], "second glyph margin: {:?}", at(55, 15));

    // 10,000 nested glyphs (100 rows x 100 cols at 1pt) must finish in a moment, even on a busy machine,
    // both with indirect and inline nested font dictionaries.
    let row = "A".repeat(100);
    let mut content = String::from("0 0 1 rg BT /F1 1 Tf ");
    for y in 0..100 {
        content += &format!("1 0 0 1 0 {y} Tm ({row}) Tj\n");
    }
    content += "ET";

    let t = Instant::now();
    let at = render(&content, "/Font<</F1 10 0 R>>", &objs_indirect, 100);
    assert!(t.elapsed() < Duration::from_secs(10), "10k nested indirect glyphs took {:?}", t.elapsed());
    assert!(at(50, 50)[0] < 240 && at(50, 50)[2] > 240, "10k glyphs drew blue: {:?}", at(50, 50));

    let objs_inline = format!(
        "10 0 obj<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]/FontMatrix[0.001 0 0 0.001 0 0]\
         /CharProcs<</A 11 0 R>>/Encoding<</Type/Encoding/Differences[65/A]>>/FirstChar 65/LastChar 65/Widths[1000]\
         /Resources<</Font<</F2<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]/FontMatrix[0.001 0 0 0.001 0 0]\
         /CharProcs<</a 21 0 R>>/Encoding<</Type/Encoding/Differences[65/a]>>/FirstChar 65/LastChar 65/Widths[1000]>>>>>>>>endobj
11 0 obj<</Length {}>>stream\n{p_outer}\nendstream endobj
21 0 obj<</Length {}>>stream\n{p_inner}\nendstream endobj",
        p_outer.len(),
        p_inner.len(),
    );
    let t = Instant::now();
    let at = render(&content, "/Font<</F1 10 0 R>>", &objs_inline, 100);
    assert!(t.elapsed() < Duration::from_secs(10), "10k nested inline glyphs took {:?}", t.elapsed());
    assert!(at(50, 50)[0] < 240 && at(50, 50)[2] > 240, "10k inline glyphs drew blue: {:?}", at(50, 50));
}

#[test]
fn recursive_type3_fonts_terminate_and_paint_non_recursive_marks() {
    // Direct self-recursion with branching.
    let p_self = "1000 0 d0 1 0 0 rg 0 0 400 400 re f BT /F1 500 Tf 500 0 Td (AA) Tj ET";
    let objs_self = format!(
        "10 0 obj<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]/FontMatrix[0.001 0 0 0.001 0 0]\
         /CharProcs<</A 11 0 R>>/Encoding<</Type/Encoding/Differences[65/A]>>/FirstChar 65/LastChar 65/Widths[1000]\
         /Resources<</Font<</F1 10 0 R>>>>>>endobj
11 0 obj<</Length {}>>stream\n{p_self}\nendstream endobj",
        p_self.len(),
    );
    let t = Instant::now();
    let at = render("BT /F1 100 Tf 0 0 Td (A) Tj ET", "/Font<</F1 10 0 R>>", &objs_self, 100);
    assert!(t.elapsed() < Duration::from_secs(10), "self-recursive Type 3 took {:?}", t.elapsed());
    assert!(near(at(20, 20), [255, 0, 0]), "marks before recursion still show: {:?}", at(20, 20));
    assert_eq!(at(70, 20), [255, 255, 255], "recursive call did not draw: {:?}", at(70, 20));

    // Mutual recursion: F1/A -> F2/B -> F1/A (branching).
    let p_a = "1000 0 d0 1 0 0 rg 0 0 400 400 re f BT /F2 1000 Tf 0 0 Td (B) Tj ET";
    let p_b = "1000 0 d0 0 0 1 rg 500 0 400 400 re f BT /F1 1000 Tf 0 500 Td (AA) Tj ET";
    let objs_mut = format!(
        "10 0 obj<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]/FontMatrix[0.001 0 0 0.001 0 0]\
         /CharProcs<</A 11 0 R>>/Encoding<</Type/Encoding/Differences[65/A]>>/FirstChar 65/LastChar 65/Widths[1000]\
         /Resources<</Font<</F2 20 0 R>>>>>>endobj
11 0 obj<</Length {}>>stream\n{p_a}\nendstream endobj
20 0 obj<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]/FontMatrix[0.001 0 0 0.001 0 0]\
         /CharProcs<</B 21 0 R>>/Encoding<</Type/Encoding/Differences[66/B]>>/FirstChar 66/LastChar 66/Widths[1000]\
         /Resources<</Font<</F1 10 0 R>>>>>>endobj
21 0 obj<</Length {}>>stream\n{p_b}\nendstream endobj",
        p_a.len(),
        p_b.len(),
    );
    let t = Instant::now();
    let at = render("BT /F1 100 Tf 0 0 Td (A) Tj ET", "/Font<</F1 10 0 R>>", &objs_mut, 100);
    assert!(t.elapsed() < Duration::from_secs(10), "mutually recursive Type 3 took {:?}", t.elapsed());
    assert!(near(at(20, 20), [255, 0, 0]), "F1/A drew red: {:?}", at(20, 20));
    assert!(near(at(70, 20), [0, 0, 255]), "F2/B drew blue: {:?}", at(70, 20));
    assert_eq!(at(20, 70), [255, 255, 255], "re-entry into F1/A stopped: {:?}", at(20, 70));
}

#[test]
fn type3_d0_and_d1_colour_rules() {
    // A (d0): sets fill blue and stroke green; must apply both and restore caller colours after.
    let g_d0 = "1000 0 d0 0 0 1 rg 0 1 0 RG 0 0 800 400 re f 200 w 0 700 m 800 700 l S";
    // B (d1): tries rgb, gray, cmyk, cs/sc and RG; all ignored, painting caller's colours.
    let g_d1 = "1000 0 0 0 1000 1000 d1 0 0 1 rg 0 g 1 0 0 0 k /DeviceRGB cs 0 1 0 sc 0 1 0 RG 0 0 800 400 re f 200 w 0 700 m 800 700 l S";
    // C (d1 calling d0): d1 suppresses colour inside nested d0 too.
    let g_d1_nest = "1000 0 0 0 1000 1000 d1 BT /F1 1000 Tf 0 0 Td (A) Tj ET";
    // D (d0 calling d1 then setting green): nested d1 inherits outer d0's blue, then outer d0 regains colour.
    let g_d0_nest = "1000 0 d0 0 0 1 rg BT /F1 500 Tf 0 0 Td (B) Tj ET 0 1 0 rg 500 0 400 800 re f";
    let objs = format!(
        "10 0 obj<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]/FontMatrix[0.001 0 0 0.001 0 0]\
         /CharProcs<</A 11 0 R/B 12 0 R/C 13 0 R/D 14 0 R>>\
         /Encoding<</Type/Encoding/Differences[65/A/B/C/D]>>/FirstChar 65/LastChar 68/Widths[1000 1000 1000 1000]\
         /Resources<</Font<</F1 10 0 R>>>>>>endobj
11 0 obj<</Length {}>>stream\n{g_d0}\nendstream endobj
12 0 obj<</Length {}>>stream\n{g_d1}\nendstream endobj
13 0 obj<</Length {}>>stream\n{g_d1_nest}\nendstream endobj
14 0 obj<</Length {}>>stream\n{g_d0_nest}\nendstream endobj",
        g_d0.len(),
        g_d1.len(),
        g_d1_nest.len(),
        g_d0_nest.len(),
    );
    let content = "\
1 0 0 rg 1 0 1 RG
BT /F1 20 Tf 0 10 Td (ABCD) Tj ET
82 10 16 16 re f
1000 0 0 0 1000 1000 d1 0 1 0 rg 82 50 16 16 re f";
    let at = render(content, "/Font<</F1 10 0 R>>", &objs, 100);
    assert!(near(at(8, 14), [0, 0, 255]), "d0 fill blue: {:?}", at(8, 14));
    assert!(near(at(8, 24), [0, 255, 0]), "d0 stroke green: {:?}", at(8, 24));
    assert!(near(at(28, 14), [255, 0, 0]), "d1 fill inherits red: {:?}", at(28, 14));
    assert!(near(at(28, 24), [255, 0, 255]), "d1 stroke inherits magenta: {:?}", at(28, 24));
    assert!(near(at(48, 14), [255, 0, 0]), "d1 suppresses nested d0 fill: {:?}", at(48, 14));
    assert!(near(at(48, 24), [255, 0, 255]), "d1 suppresses nested d0 stroke: {:?}", at(48, 24));
    assert!(near(at(64, 12), [0, 0, 255]), "d1 inside d0 inherits d0 blue: {:?}", at(64, 12));
    assert!(near(at(74, 18), [0, 255, 0]), "d0 regains colour after nested d1: {:?}", at(74, 18));
    assert!(near(at(90, 18), [255, 0, 0]), "page red restored after Type 3: {:?}", at(90, 18));
    assert!(near(at(90, 58), [0, 255, 0]), "stray d1 on page does not suppress colour: {:?}", at(90, 58));
}

// ---------------------------------------------------------------- optional content

#[test]
fn cyclic_ocmd_and_ocg_do_not_hang_or_overflow() {
    let form = "0 0 1 rg 0 0 10 10 re f";
    let content = "\
/OC /OffLayer BDC 1 0 0 rg 0 0 10 100 re f EMC
/OC /OnLayer BDC 0 1 0 rg 10 0 10 100 re f EMC
/OC /VeNormal BDC 0 0 1 rg 20 0 10 100 re f EMC
/OC /VeAndLoop BDC 1 0 1 rg 30 0 10 100 re f EMC
/OC /VeOrLoop BDC 1 0 1 rg 40 0 10 100 re f EMC
/OC /VeNotLoop BDC 1 0 1 rg 50 0 10 100 re f EMC
/OC /VeMutLoop BDC 1 0 1 rg 60 0 10 100 re f EMC
/OC /VeSelfOcmd BDC 1 0 1 rg 70 0 10 100 re f EMC
/OC /OcgSelfDict BDC 1 0 0 rg 80 0 5 100 re f EMC
/OC /OcgSelfRef BDC 1 0 1 rg 85 0 5 100 re f EMC
/OC /OcgSelfType BDC 1 0 1 rg 90 0 5 100 re f EMC
/OC /OcmdSelfOcgs BDC 1 0 1 rg 95 0 5 100 re f EMC
q 1 0 0 1 0 0 cm /F1 Do /F2 Do Q";
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R/OCProperties<</OCGs[10 0 R 11 0 R 20 0 R]/D<</BaseState/ON/OFF[10 0 R 20 0 R]>>>>>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<<\
/Properties<<\
/OffLayer 10 0 R\
/OnLayer 11 0 R\
/VeNormal 12 0 R\
/VeAndLoop 13 0 R\
/VeOrLoop 14 0 R\
/VeNotLoop 15 0 R\
/VeMutLoop 16 0 R\
/VeSelfOcmd 19 0 R\
/OcgSelfDict 20 0 R\
/OcgSelfRef 21 0 R\
/OcgSelfType 22 0 R\
/OcmdSelfOcgs 23 0 R>>\
/XObject<</F1 30 0 R/F2 31 0 R>>>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
10 0 obj<</Type/OCG/Name(Off)>>endobj
11 0 obj<</Type/OCG/Name(On)>>endobj
12 0 obj<</Type/OCMD/VE[/And 11 0 R[/Not 10 0 R]]>>endobj
13 0 obj<</Type/OCMD/VE 130 0 R>>endobj
130 0 obj[/And 130 0 R 130 0 R 130 0 R 130 0 R]endobj
14 0 obj<</Type/OCMD/VE 140 0 R>>endobj
140 0 obj[/Or 140 0 R 140 0 R 140 0 R 140 0 R]endobj
15 0 obj<</Type/OCMD/VE 150 0 R>>endobj
150 0 obj[/Not 150 0 R]endobj
16 0 obj<</Type/OCMD/VE 17 0 R>>endobj
17 0 obj[/And 18 0 R 18 0 R 18 0 R]endobj
18 0 obj[/Or 17 0 R 17 0 R 17 0 R]endobj
19 0 obj<</Type/OCMD/VE[/And 19 0 R 19 0 R]>>endobj
20 0 obj<</Type/OCG/Name(SelfOff)/Usage 20 0 R>>endobj
21 0 obj 21 0 R endobj
22 0 obj<</Type 22 0 R/Name(SelfType)>>endobj
23 0 obj<</Type/OCMD/OCGs[23 0 R 24 0 R]>>endobj
24 0 obj<</Type/OCMD/OCGs 24 0 R>>endobj
30 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 10 10]/OC 13 0 R/Length {}>>stream
{form}
endstream endobj
31 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 10 10]/OC 20 0 R/Length {}>>stream
{form}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
        form.len(),
        form.len(),
    );
    let t = Instant::now();
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, 100, None).unwrap();
    assert!(t.elapsed() < Duration::from_secs(10), "cyclic OC took {:?}", t.elapsed());
    let at = |x: usize, y: usize| {
        let i = ((99 - y) * image.width + x) * 3;
        [image.rgb[i], image.rgb[i + 1], image.rgb[i + 2]]
    };
    assert_eq!(at(5, 50), [255, 255, 255], "OffLayer hidden");
    assert_eq!(at(15, 50), [0, 255, 0], "OnLayer visible");
    assert_eq!(at(25, 50), [0, 0, 255], "VeNormal visible");
    assert_eq!(at(82, 50), [255, 255, 255], "OcgSelfDict hidden");
}

// ---------------------------------------------------------------- shadings (types 1-7)

#[test]
fn type1_function_shading_with_function_array_bbox_and_background() {
    let fr = "{ pop }";
    let fg = "{ exch pop }";
    let fb = "{ pop pop 0 }";
    let objs = format!(
        "10 0 obj<</FunctionType 4/Domain[0 1 0 1]/Range[0 1]/Length {}>>stream\n{fr}\nendstream endobj
11 0 obj<</FunctionType 4/Domain[0 1 0 1]/Range[0 1]/Length {}>>stream\n{fg}\nendstream endobj
12 0 obj<</FunctionType 4/Domain[0 1 0 1]/Range[0 1]/Length {}>>stream\n{fb}\nendstream endobj
20 0 obj<</ShadingType 1/ColorSpace/DeviceRGB/Domain[0 1 0 1]/Matrix[100 0 0 100 0 0]\
         /BBox[20 20 80 80]/Background[1 1 0]/Function[10 0 R 11 0 R 12 0 R]>>endobj
21 0 obj<</PatternType 2/Shading 20 0 R>>endobj",
        fr.len(),
        fg.len(),
        fb.len(),
    );
    let at = render("/S sh", "/Shading<</S 20 0 R>>", &objs, 100);
    assert!(near(at(50, 50), [128, 128, 0]), "center: {:?}", at(50, 50));
    assert!(near(at(70, 30), [179, 77, 0]), "(70,30): {:?}", at(70, 30));
    assert_eq!(at(10, 10), [255, 255, 255], "outside BBox with sh stays white");

    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 21 0 R>>", &objs, 100);
    assert!(near(at(50, 50), [128, 128, 0]), "pattern center: {:?}", at(50, 50));
    assert_eq!(at(10, 10), [255, 255, 0], "pattern outside BBox gets Background");
}

#[test]
fn type2_axial_shading_extend_bbox_background_and_function_array() {
    let funcs = "\
10 0 obj<</FunctionType 2/Domain[0 1]/C0[1]/C1[0]/N 1>>endobj
11 0 obj<</FunctionType 2/Domain[0 1]/C0[0]/C1[1]/N 1>>endobj
12 0 obj<</FunctionType 2/Domain[0 1]/C0[0]/C1[0]/N 1>>endobj\n";
    let make = |ext: &str| {
        format!(
            "{funcs}20 0 obj<</ShadingType 2/ColorSpace/DeviceRGB/Coords[20 0 80 0]/Extend[{ext}]\
             /BBox[10 10 90 90]/Background[0 1 1]/Function[10 0 R 11 0 R 12 0 R]>>endobj
21 0 obj<</PatternType 2/Shading 20 0 R>>endobj"
        )
    };

    let at = render("/S sh", "/Shading<</S 20 0 R>>", &make("false false"), 100);
    assert_eq!(at(5, 50), [255, 255, 255], "outside BBox");
    assert_eq!(at(15, 50), [255, 255, 255], "before start without Extend");
    assert!(near(at(50, 50), [128, 128, 0]), "midpoint: {:?}", at(50, 50));
    assert_eq!(at(85, 50), [255, 255, 255], "after end without Extend");
    assert_eq!(at(50, 5), [255, 255, 255], "below BBox");

    let at = render("/S sh", "/Shading<</S 20 0 R>>", &make("true false"), 100);
    assert_eq!(at(5, 50), [255, 255, 255], "clipped by BBox");
    assert!(near(at(15, 50), [255, 0, 0]), "extended left: {:?}", at(15, 50));
    assert_eq!(at(85, 50), [255, 255, 255], "not extended right");

    let at = render("/S sh", "/Shading<</S 20 0 R>>", &make("false true"), 100);
    assert_eq!(at(15, 50), [255, 255, 255], "not extended left");
    assert!(near(at(85, 50), [0, 255, 0]), "extended right: {:?}", at(85, 50));
    assert_eq!(at(95, 50), [255, 255, 255], "clipped by BBox right");

    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 21 0 R>>", &make("false false"), 100);
    assert_eq!(at(5, 50), [0, 255, 255], "pattern outside BBox gets Background");
    assert_eq!(at(15, 50), [0, 255, 255], "pattern unextended left gets Background");
    assert!(near(at(50, 50), [128, 128, 0]), "pattern midpoint: {:?}", at(50, 50));
    assert_eq!(at(85, 50), [0, 255, 255], "pattern unextended right gets Background");
}

#[test]
fn type3_radial_shading_extend_bbox_background_and_function_array() {
    // Concentric circles at (50, 50) from r=10 (red) to r=40 (blue) via a function array.
    // Pixel (50, 75) has centre (50.5, 75.5): r = hypot(0.5, 25.5) = 25.505, s = 15.505/30 = 0.517 -> [123, 0, 132].
    let funcs = "\
10 0 obj<</FunctionType 2/Domain[0 1]/C0[1]/C1[0]/N 1>>endobj
11 0 obj<</FunctionType 2/Domain[0 1]/C0[0]/C1[0]/N 1>>endobj
12 0 obj<</FunctionType 2/Domain[0 1]/C0[0]/C1[1]/N 1>>endobj\n";
    let make = |ext: &str| {
        format!(
            "{funcs}20 0 obj<</ShadingType 3/ColorSpace/DeviceRGB/Coords[50 50 10 50 50 40]/Extend[{ext}]\
             /BBox[5 5 95 95]/Background[0 1 0]/Function[10 0 R 11 0 R 12 0 R]>>endobj
21 0 obj<</PatternType 2/Shading 20 0 R>>endobj"
        )
    };

    let at = render("/S sh", "/Shading<</S 20 0 R>>", &make("false false"), 100);
    assert_eq!(at(50, 50), [255, 255, 255], "inner hole unextended");
    assert!(near(at(50, 75), [123, 0, 132]), "mid ring: {:?}", at(50, 75));
    assert_eq!(at(50, 92), [255, 255, 255], "outer ring unextended");

    let at = render("/S sh", "/Shading<</S 20 0 R>>", &make("true true"), 100);
    assert!(near(at(50, 50), [255, 0, 0]), "inner extended red: {:?}", at(50, 50));
    assert!(near(at(50, 75), [123, 0, 132]), "mid ring: {:?}", at(50, 75));
    assert!(near(at(50, 92), [0, 0, 255]), "outer extended blue: {:?}", at(50, 92));
    assert_eq!(at(2, 50), [255, 255, 255], "outside BBox white");

    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 21 0 R>>", &make("false false"), 100);
    assert_eq!(at(50, 50), [0, 255, 0], "pattern inner hole gets Background");
    assert!(near(at(50, 75), [123, 0, 132]), "pattern mid ring: {:?}", at(50, 75));
    assert_eq!(at(50, 92), [0, 255, 0], "pattern outside r=40 gets Background");
    assert_eq!(at(2, 50), [0, 255, 0], "pattern outside BBox gets Background");
}

#[test]
fn types_4_to_7_meshes_with_bbox_background_and_function_array() {
    let funcs = "\
10 0 obj<</FunctionType 2/Domain[0 1]/C0[1]/C1[0]/N 1>>endobj
11 0 obj<</FunctionType 2/Domain[0 1]/C0[0]/C1[0]/N 1>>endobj
12 0 obj<</FunctionType 2/Domain[0 1]/C0[0]/C1[1]/N 1>>endobj\n";
    let m4 = "00 00 00 00  00 FF 00 00  00 80 FF FF>";
    let o4 = format!(
        "{funcs}20 0 obj<</ShadingType 4/ColorSpace/DeviceRGB/BitsPerCoordinate 8/BitsPerComponent 8/BitsPerFlag 8\
         /Decode[10 90 10 90 0 1]/Function[10 0 R 11 0 R 12 0 R]/BBox[25 25 75 75]/Background[1 1 0]\
         /Filter/ASCIIHexDecode/Length {}>>stream\n{m4}\nendstream endobj
21 0 obj<</PatternType 2/Shading 20 0 R>>endobj",
        m4.len(),
    );
    let at = render("/S sh", "/Shading<</S 20 0 R>>", &o4, 100);
    assert!(near(at(50, 50), [128, 0, 128]), "type 4 center: {:?}", at(50, 50));
    assert_eq!(at(50, 18), [255, 255, 255], "type 4 outside BBox with sh");
    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 21 0 R>>", &o4, 100);
    assert!(near(at(50, 50), [128, 0, 128]), "type 4 pattern center: {:?}", at(50, 50));
    assert_eq!(at(50, 18), [255, 255, 0], "type 4 pattern outside BBox gets Background");

    let m5 = "00 00 FF0000  FF 00 FF0000  00 FF 00FF00  FF FF 00FF00>";
    let o5 = format!(
        "20 0 obj<</ShadingType 5/ColorSpace/DeviceRGB/BitsPerCoordinate 8/BitsPerComponent 8/VerticesPerRow 2\
         /Decode[10 90 10 90 0 1 0 1 0 1]/BBox[20 20 80 80]/Background[1 0 1]\
         /Filter/ASCIIHexDecode/Length {}>>stream\n{m5}\nendstream endobj
21 0 obj<</PatternType 2/Shading 20 0 R>>endobj",
        m5.len(),
    );
    let at = render("/S sh", "/Shading<</S 20 0 R>>", &o5, 100);
    assert!(near(at(50, 50), [128, 128, 0]), "type 5 center: {:?}", at(50, 50));
    assert_eq!(at(15, 15), [255, 255, 255], "type 5 outside BBox with sh");
    let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 21 0 R>>", &o5, 100);
    assert_eq!(at(15, 15), [255, 0, 255], "type 5 pattern outside BBox gets Background");

    let boundary = "0000 0055 00AA 00FF  55FF AAFF FFFF FFAA  FF55 FF00 AA00 5500";
    let inner = "5555 55AA AAAA AA55";
    let colours = "FF0000 FF0000 0000FF 0000FF";
    for (ty, pts, bg, bg_rgb) in [
        (6, format!("00 {boundary} {colours}>"), "0 1 1", [0, 255, 255]),
        (7, format!("00 {boundary} {inner} {colours}>"), "1 1 0", [255, 255, 0]),
    ] {
        let obj = format!(
            "20 0 obj<</ShadingType {ty}/ColorSpace/DeviceRGB/BitsPerCoordinate 8/BitsPerComponent 8/BitsPerFlag 8\
             /Decode[10 90 10 90 0 1 0 1 0 1]/BBox[20 20 80 80]/Background[{bg}]\
             /Filter/ASCIIHexDecode/Length {}>>stream\n{pts}\nendstream endobj
21 0 obj<</PatternType 2/Shading 20 0 R>>endobj",
            pts.len(),
        );
        let at = render("/S sh", "/Shading<</S 20 0 R>>", &obj, 100);
        assert!(near(at(50, 50), [128, 0, 128]), "type {ty} center: {:?}", at(50, 50));
        assert!(near(at(30, 50), [191, 0, 64]), "type {ty} left: {:?}", at(30, 50));
        assert_eq!(at(15, 50), [255, 255, 255], "type {ty} outside BBox with sh");
        let at = render("/Pattern cs /P scn 0 0 100 100 re f", "/Pattern<</P 21 0 R>>", &obj, 100);
        assert!(near(at(50, 50), [128, 0, 128]), "type {ty} pattern center: {:?}", at(50, 50));
        assert_eq!(at(15, 50), bg_rgb, "type {ty} pattern outside BBox gets Background");
    }
}

#[test]
fn thousands_of_shadings_do_not_pile_up_memory() {
    let mesh = "00 0000 0000 FF0000 00 FFFF 0000 00FF00 00 8000 FFFF 0000FF>";
    let objs = format!(
        "10 0 obj<</ShadingType 4/ColorSpace/DeviceRGB/BitsPerCoordinate 16/BitsPerComponent 8/BitsPerFlag 8\
         /Decode[0 100 0 100 0 1 0 1 0 1]/Filter/ASCIIHexDecode/Length {}>>stream\n{mesh}\nendstream endobj
11 0 obj<</FunctionType 2/Domain[0 1]/C0[1 0 0]/C1[0 0 1]/N 1>>endobj
12 0 obj<</ShadingType 2/ColorSpace/DeviceRGB/Coords[0 0 100 0]/Function 11 0 R>>endobj",
        mesh.len(),
    );
    // Hundreds of large (600x600 = 5.76 MB each -> ~1.7 GB if kept) mesh shadings force the tape to flush.
    let mut content = String::new();
    for i in 0..300 {
        content += &format!("q 1 0 0 1 {:.4} 0 cm /M sh Q\n", i as f64 * 0.001);
    }
    let at = render(&content, "/Shading<</M 10 0 R>>", &objs, 600);
    assert!(at(300, 300)[2] > 50, "mesh shading painted: {:?}", at(300, 300));

    // Thousands of axial shadings painted under distinct transforms share the cached LUT and stay bounded.
    let mut content2 = String::new();
    for i in 0..5000 {
        content2 += &format!("q 1 0 0 1 {:.4} 0 cm /A sh Q\n", (i % 1000) as f64 * 0.001);
    }
    let at2 = render(&content2, "/Shading<</A 12 0 R>>", &objs, 100);
    assert!(near(at2(50, 50), [128, 0, 128]), "5000 axial shadings: {:?}", at2(50, 50));

    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        let peak = status
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .and_then(|v| v.trim().strip_suffix(" kB")?.parse::<u64>().ok());
        assert!(peak.is_none_or(|kb| kb < 1_200_000), "VmHWM too high: {peak:?} kB");
    }
}

#[test]
fn a_contour_goes_on_from_where_the_last_one_was_closed() {
    // `h` leaves the current point where the contour began, and the next one may start there.
    let paint = |op: &str| {
        let at = render(&format!("1 0 0 rg 1 0 0 RG 4 w 50 50 m 90 50 l 90 90 l h 10 50 l 10 10 l {op}"), "", "", 100);
        (at(80, 60), at(20, 40))
    };
    assert_eq!(paint("f"), ([255, 0, 0], [255, 0, 0]));
    assert_eq!(paint("W n 0 0 100 100 re f"), ([255, 0, 0], [255, 0, 0]));
    let curves = render("1 0 0 rg 50 50 m 90 50 l 90 90 l h 40 50 20 50 10 50 c 10 10 l f", "", "", 100);
    assert_eq!((curves(80, 60), curves(20, 40), curves(45, 80)), ([255, 0, 0], [255, 0, 0], [255, 255, 255]));
}

#[test]
fn many_coats_are_all_laid_until_nothing_more_can_show() {
    // So many coats are laid from the last to the first, until every row is opaque. On the even
    // rows the last coat leaves the first ten pixels open, and the one before it closes them with
    // the first of its two pieces.
    let row = |y: i32, x: i32, w: i32| format!("{x} {y} {w} 1 re ");
    let rows = |f: &dyn Fn(i32) -> String| (0..50).map(|i| f(2 * i)).collect::<String>();
    let below = "0 0 1 rg 0 0 100 100 re f ".repeat(60);
    let content = format!("{below} 0 1 0 rg {} f 1 0 0 rg {} f", rows(&|y| row(y, 0, 10) + &row(y, 50, 10)), rows(&|y| row(y, 10, 90)));
    let at = render(&content, "", "", 100);
    for y in 0..100 {
        let want = if y % 2 == 1 { [[0, 0, 255]; 3] } else { [[0, 255, 0], [255, 0, 0], [255, 0, 0]] };
        assert_eq!([at(5, y), at(30, y), at(55, y)], want, "row {y}");
    }
}

#[test]
fn function_shadings_keep_their_place_however_their_matrix_and_the_page_are_turned() {
    // Red is the first input and green the second, so that a pixel tells where it was asked.
    let matrices: [[f64; 6]; 7] = [
        [100.0, 0.0, 0.0, 100.0, 0.0, 0.0],
        [0.0, 100.0, -100.0, 0.0, 100.0, 0.0],
        [-100.0, 0.0, 0.0, -100.0, 100.0, 100.0],
        [0.0, -100.0, 100.0, 0.0, 0.0, 100.0],
        [0.0, 80.0, 125.0, 0.0, -10.0, 5.0],
        [-90.0, 0.0, 0.0, 110.0, 95.0, -5.0],
        [80.0, 30.0, -20.0, 90.0, 20.0, -10.0],
    ];
    for m in matrices {
        for rotate in [0, 90, 180, 270] {
            let body = "{ 0 }";
            let content = "/S sh";
            let pdf = format!(
                "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Rotate {rotate}/Contents 4 0 R\
/Resources<</Shading<</S 20 0 R>>>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
10 0 obj<</FunctionType 4/Domain[0 1 0 1]/Range[0 1 0 1 0 1]/Length {}>>stream
{body}
endstream endobj
20 0 obj<</ShadingType 1/ColorSpace/DeviceRGB/Domain[0 1 0 1]/Matrix[{} {} {} {} {} {}]/Function 10 0 R>>endobj
trailer<</Root 1 0 R>>
%%EOF",
                content.len(),
                body.len(),
                m[0],
                m[1],
                m[2],
                m[3],
                m[4],
                m[5],
            );
            let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
            renderer.fine = Fine::Never;
            let image = renderer.render(0, 100, None).unwrap();
            assert_eq!((image.width, image.height), (100, 100));
            let det = m[0] * m[3] - m[1] * m[2];
            let mut inside = 0;
            for j in (5..100).step_by(10) {
                for i in (5..100).step_by(10) {
                    // The middle of the pixel on the page, by the way the page is turned.
                    let (fx, fy) = (i as f64 + 0.5, j as f64 + 0.5);
                    let (px, py) = match rotate {
                        90 => (fy, fx),
                        180 => (100.0 - fx, fy),
                        270 => (100.0 - fy, 100.0 - fx),
                        _ => (fx, 100.0 - fy),
                    };
                    // And in the shading's own space.
                    let (u, v) = (px - m[4], py - m[5]);
                    let (x, y) = ((m[3] * u - m[2] * v) / det, (m[0] * v - m[1] * u) / det);
                    let at = (j * image.width + i) * 3;
                    let got = [image.rgb[at], image.rgb[at + 1], image.rgb[at + 2]];
                    let edge = 0.03;
                    if x > edge && x < 1.0 - edge && y > edge && y < 1.0 - edge {
                        let want = [(x * 255.0).round() as u8, (y * 255.0).round() as u8, 0];
                        assert!(near(got, want), "matrix {m:?} turned {rotate} at ({i}, {j}): {got:?}, not {want:?}");
                        inside += 1;
                    } else if x < -edge || x > 1.0 + edge || y < -edge || y > 1.0 + edge {
                        assert_eq!(got, [255, 255, 255], "matrix {m:?} turned {rotate} at ({i}, {j}) is outside");
                    }
                }
            }
            assert!(inside >= 30, "matrix {m:?} turned {rotate}: only {inside} places looked at");
        }
    }
}
