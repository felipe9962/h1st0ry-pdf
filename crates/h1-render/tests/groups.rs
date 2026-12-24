//! Transparency groups inside knockout groups, and what is painted as one.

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

/// A page of 100 by 100 points with a red square filled and stroked in blue at once, 20 points
/// wide, under the graphics state `gs`.
fn filled_and_stroked(gs: &str) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
    let content = "/G gs 1 0 0 rg 0 0 1 RG 20 w 20 20 60 60 re B";
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<</ExtGState<</G<<{gs}>>>>>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, 100, None).unwrap();
    move |x, y| {
        let at = ((99 - y) * image.width + x) * 3;
        [image.rgb[at], image.rgb[at + 1], image.rgb[at + 2]]
    }
}

#[test]
fn a_path_filled_and_stroked_at_once_is_one_thing_painted() {
    // Where the stroke falls on the fill only the stroke shows, over what was there before.
    let at = filled_and_stroked("/CA 0.5/ca 0.5");
    assert!(near(at(50, 50), RED), "{:?}", at(50, 50));
    assert!(near(at(15, 50), BLUE), "{:?}", at(15, 50));
    assert!(near(at(25, 50), BLUE), "{:?}", at(25, 50));
    assert!(near(at(50, 75), BLUE), "{:?}", at(50, 75));
    assert_eq!(at(5, 5), [255, 255, 255]);
    // With another blend mode too: each of the two against the page, not against the other.
    let at = filled_and_stroked("/CA 0.5/ca 0.5/BM/Multiply");
    assert!(near(at(50, 50), RED), "{:?}", at(50, 50));
    assert!(near(at(25, 50), BLUE), "{:?}", at(25, 50));
    // A stroke that lets nothing through hides the fill as it always did.
    let at = filled_and_stroked("/ca 0.5");
    assert!(near(at(50, 50), RED), "{:?}", at(50, 50));
    assert!(near(at(25, 50), [0, 0, 255]), "{:?}", at(25, 50));
    assert!(near(at(15, 50), [0, 0, 255]), "{:?}", at(15, 50));
    // And one that cannot be seen leaves a hole in it.
    let at = filled_and_stroked("/CA 0/ca 0.5");
    assert!(near(at(50, 50), RED), "{:?}", at(50, 50));
    assert_eq!(at(25, 50), [255, 255, 255]);
}

/// Renders a 100 by 100 page at a pixel a point and gives a pixel reader (y up).
fn render_100(content: &str, resources: &str, objects: &str) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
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
    let image = renderer.render(0, 100, None).unwrap();
    move |x, y| {
        let at = ((99 - y) * image.width + x) * 3;
        [image.rgb[at], image.rgb[at + 1], image.rgb[at + 2]]
    }
}

#[test]
fn blend_mode_array_and_unknown_names() {
    // Backdrop (0.6, 0.4, 0.2) painted over the whole page, then seven strips in (0.5, 0.8, 0.4)
    // under different /BM forms:
    //   Normal:     (0.5, 0.8, 0.4)   -> [128, 204, 102]
    //   Multiply:   (0.3, 0.32, 0.08) -> [77, 82, 20]
    //   Screen:     (0.8, 0.88, 0.52) -> [204, 224, 133]
    //   Difference: (0.1, 0.4, 0.2)   -> [26, 102, 51]
    let content = "\
0.6 0.4 0.2 rg 0 0 100 100 re f
0.5 0.8 0.4 rg
q /FirstMul gs 0 0 10 100 re f Q
q /FirstScr gs 10 0 10 100 re f Q
q /IndirectDiff gs 20 0 10 100 re f Q
q /Mul gs /ArrUnknown gs 30 0 10 100 re f Q
q /Mul gs /ArrEmpty gs 40 0 10 100 re f Q
q /Mul gs /SingleUnknown gs 50 0 10 100 re f Q
q /Mul gs /Compat gs 60 0 10 100 re f Q";
    let resources = "/ExtGState<<\
/Mul<</BM/Multiply>>\
/FirstMul<</BM[/NoSuchMode/Multiply/Screen]>>\
/FirstScr<</BM[/AlsoUnknown/Screen/Multiply]>>\
/IndirectDiff<</BM[/Nope 10 0 R/Screen]>>\
/ArrUnknown<</BM[/NoSuch1/NoSuch2]>>\
/ArrEmpty<</BM[]>>\
/SingleUnknown<</BM/BogusMode>>\
/Compat<</BM/Compatible>>>>";
    let at = render_100(content, resources, "10 0 obj /Difference endobj");
    let normal = [128, 204, 102];
    let multiply = [77, 82, 20];
    let screen = [204, 224, 133];
    let diff = [26, 102, 51];
    assert!(near(at(5, 50), multiply), "first known Multiply: {:?}", at(5, 50));
    assert!(near(at(15, 50), screen), "first known Screen: {:?}", at(15, 50));
    assert!(near(at(25, 50), diff), "indirect Difference: {:?}", at(25, 50));
    assert!(near(at(35, 50), normal), "unknown array resets to Normal: {:?}", at(35, 50));
    assert!(near(at(45, 50), normal), "empty array resets to Normal: {:?}", at(45, 50));
    assert!(near(at(55, 50), normal), "single unknown resets to Normal: {:?}", at(55, 50));
    assert!(near(at(65, 50), normal), "Compatible is Normal: {:?}", at(65, 50));
}

#[test]
fn plain_group_resets_state_for_fill_and_stroke_and_restores_afterwards() {
    // 1) Outer has CA = 0.5, ca = 1.0: the plain (non-isolated, non-knockout) group must still
    // start with CA = 1.0 so its filled-and-stroked path has an opaque stroke, then restore CA.
    let inner = "1 0 0 rg 0 0 1 RG 20 w 20 20 60 60 re B";
    let content = "/G gs /F Do 0 0 1 RG 10 w 0 95 m 100 95 l S";
    let obj = format!(
        "5 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Group<</S/Transparency>>/Length {}>>stream\n{inner}\nendstream endobj",
        inner.len(),
    );
    let at = render_100(content, "/ExtGState<</G<</CA 0.5>>>>/XObject<</F 5 0 R>>", &obj);
    assert!(near(at(50, 50), [255, 0, 0]), "fill inside: {:?}", at(50, 50));
    assert!(near(at(25, 50), [0, 0, 255]), "stroke over fill inside: {:?}", at(25, 50));
    assert!(near(at(15, 50), [0, 0, 255]), "stroke outside fill inside: {:?}", at(15, 50));
    assert!(near(at(50, 95), BLUE), "outer CA restored: {:?}", at(50, 95));

    // 2) Outer has ca = 0.5, CA = 0.2: the group paints at full alpha inside, is composited with
    // outer ca = 0.5, and both ca and CA are restored afterwards.
    let content = "/G gs /F Do 1 0 0 rg 0 0 10 10 re f 0 0 1 RG 10 w 0 95 m 100 95 l S";
    let at = render_100(content, "/ExtGState<</G<</ca 0.5/CA 0.2>>>>/XObject<</F 5 0 R>>", &obj);
    assert!(near(at(50, 50), RED), "fill through outer ca: {:?}", at(50, 50));
    assert!(near(at(25, 50), BLUE), "stroke over fill through outer ca: {:?}", at(25, 50));
    assert!(near(at(15, 50), BLUE), "stroke outside fill through outer ca: {:?}", at(15, 50));
    assert!(near(at(5, 5), RED), "outer ca restored: {:?}", at(5, 5));
    assert!(near(at(50, 95), [204, 204, 255]), "outer CA restored: {:?}", at(50, 95));

    // 3) Outer has ca = 0.5, CA = 0.2, and inside the plain group B runs under its own ca/CA = 0.5:
    // stroke knocks out fill inside the group before the group is composited at 0.5 over white.
    let inner_half = "/H gs 1 0 0 rg 0 0 1 RG 20 w 20 20 60 60 re B";
    let obj_half = format!(
        "5 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Group<</S/Transparency>>/Resources<</ExtGState<</H<</ca 0.5/CA 0.5>>>>>>/Length {}>>stream\n{inner_half}\nendstream endobj",
        inner_half.len(),
    );
    let at = render_100("/G gs /F Do", "/ExtGState<</G<</ca 0.5/CA 0.2>>>>/XObject<</F 5 0 R>>", &obj_half);
    assert!(near(at(50, 50), [255, 191, 191]), "fill at 0.5 inside 0.5 group: {:?}", at(50, 50));
    assert!(near(at(25, 50), [191, 191, 255]), "stroke knocks out fill inside group: {:?}", at(25, 50));
    assert!(near(at(15, 50), [191, 191, 255]), "stroke outside fill inside group: {:?}", at(15, 50));

    // 4) Plain group under outer Multiply, SMask (0.5 on left, 1.0 on right) and CA = 0.5:
    // inside starts with Normal blend, SMask None and alpha 1; afterwards all three are restored.
    let mask_stream = "/Half gs 0 0 50 100 re f /Full gs 50 0 50 100 re f";
    let group_stream = "1 0 0 rg 10 10 80 40 re f 0 0 1 rg 10 10 80 40 re f";
    let content = "\
0.5 1 0.5 rg 0 0 100 100 re f
/Outer gs /F Do
1 0 0 rg 10 60 80 30 re f";
    let objs = format!(
        "5 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Group<</S/Transparency>>/Length {}>>stream\n{group_stream}\nendstream endobj
6 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Group<</S/Transparency>>/Resources<</ExtGState<</Half<</ca 0.5>>/Full<</ca 1>>>>>>/Length {}>>stream\n{mask_stream}\nendstream endobj",
        group_stream.len(),
        mask_stream.len(),
    );
    let res = "/ExtGState<</Outer<</BM/Multiply/CA 0.5/SMask<</S/Alpha/G 6 0 R>>>>>>/XObject<</F 5 0 R>>";
    let at = render_100(content, res, &objs);
    // Inside group blue replaces red (Normal, not Multiply); group then multiplies over (0.5, 1, 0.5)
    // to give (0, 0, 0.5), modulated by SMask 0.5 on left and 1.0 on right.
    assert!(near(at(25, 30), [64, 128, 128]), "group left (mask 0.5): {:?}", at(25, 30));
    assert!(near(at(75, 30), [0, 0, 128]), "group right (mask 1.0): {:?}", at(75, 30));
    // After group, Multiply and SMask are restored: red multiplied with (0.5, 1, 0.5) is (0.5, 0, 0).
    assert!(near(at(25, 75), [128, 128, 64]), "after left (mask 0.5): {:?}", at(25, 75));
    assert!(near(at(75, 75), [128, 0, 0]), "after right (mask 1.0): {:?}", at(75, 75));

    // 5) Filled-and-stroked path with ca/CA = 0.5 inside a plain group that itself has Multiply.
    let content = "0.8 0.8 0.8 rg 0 0 100 100 re f /M gs /F Do";
    let at = render_100(content, "/ExtGState<</M<</BM/Multiply>>>>/XObject<</F 5 0 R>>", &obj_half);
    assert!(near(at(50, 50), [204, 102, 102]), "fill in Multiply plain group: {:?}", at(50, 50));
    assert!(near(at(25, 50), [102, 102, 204]), "stroke over fill in Multiply plain group: {:?}", at(25, 50));
    assert!(near(at(15, 50), [102, 102, 204]), "stroke outside fill in Multiply plain group: {:?}", at(15, 50));

    // 6) Filled-and-stroked path with inner Multiply + ca/CA = 0.5 inside a plain group with outer ca = 0.5.
    let inner_mul = "/H gs 1 0 0 rg 0 0 1 RG 20 w 20 20 60 60 re B";
    let obj_mul = format!(
        "5 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Group<</S/Transparency>>/Resources<</ExtGState<</H<</ca 0.5/CA 0.5/BM/Multiply>>>>>>/Length {}>>stream\n{inner_mul}\nendstream endobj",
        inner_mul.len(),
    );
    let content = "0.8 0.8 0.8 rg 0 0 100 100 re f /G gs /F Do";
    let at = render_100(content, "/ExtGState<</G<</ca 0.5/CA 0.2>>>>/XObject<</F 5 0 R>>", &obj_mul);
    assert!(near(at(50, 50), [204, 153, 153]), "fill with inner Multiply in 0.5 plain group: {:?}", at(50, 50));
    assert!(near(at(25, 50), [153, 153, 204]), "stroke over fill with inner Multiply in 0.5 plain group: {:?}", at(25, 50));
    assert!(near(at(15, 50), [153, 153, 204]), "stroke outside fill with inner Multiply in 0.5 plain group: {:?}", at(15, 50));
}
