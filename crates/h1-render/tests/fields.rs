//! Form fields and free text notes that bring no appearance stream are written from what their
//! dictionaries say.

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

/// A page of 100 by 100 points, drawn at a pixel a point, with `annots` on it; `more` are
/// objects from number 6 on. The form writes in Helvetica of 12 points, black, when a field
/// does not say, and object 6 is the font it calls Box, for the tests that make one.
fn page(annots: &str, more: &str) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
    form("", annots, more)
}

/// The same page, with `said` among what the form says of itself.
fn form(said: &str, annots: &str, more: &str) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R/AcroForm<<{said}/DA(/Helv 12 Tf 0 g)/DR<</Font<</Helv 5 0 R/Box 6 0 R>>>>>>>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Annots[{annots}]>>endobj
4 0 obj<</Length 0>>stream
endstream endobj
5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>endobj
{more}
trailer<</Root 1 0 R>>
%%EOF"
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    let image = renderer.render(0, 100, None).unwrap();
    assert_eq!((image.width, image.height), (100, 100));
    // Points from the lower left corner of the image, as the page counts them.
    move |x, y| {
        let at = ((99 - y) * image.width + x) * 3;
        [image.rgb[at], image.rgb[at + 1], image.rgb[at + 2]]
    }
}

fn near(got: [u8; 3], want: [u8; 3]) -> bool {
    got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 3)
}

/// Whether a point is text of one pure colour on white, however thin: `full` is the component
/// that stays whole.
fn tinted(c: [u8; 3], full: usize) -> bool {
    (0..3).all(|i| if i == full { c[i] > 250 } else { c[i] < 200 })
}

/// How many points of the box from (`x0`, `y0`) to (`x1`, `y1`) are dark.
fn ink(at: &impl Fn(usize, usize) -> [u8; 3], x0: usize, y0: usize, x1: usize, y1: usize) -> usize {
    (y0..y1).flat_map(|y| (x0..x1).map(move |x| (x, y))).filter(|&(x, y)| at(x, y).iter().all(|c| *c < 128)).count()
}

#[test]
fn a_line_of_text_in_its_box() {
    let at = page(
        "<</Subtype/Widget/FT/Tx/Rect[10 60 90 90]/V(HHH)/MK<</BG[1 1 0]/BC[1 0 0]>>/BS<</W 2>>>>
         <</Subtype/Widget/FT/Tx/Rect[10 20 90 50]/V(HHH)/Q 2>>
         <</Subtype/Widget/FT/Tx/Rect[10 2 90 14]/V<FEFF004800480048>/Q 1/DA(1 0 0 rg /Helv 0 Tf)>>",
        "",
    );
    // Yellow inside a red border two points wide.
    assert!(near(at(50, 62), [255, 255, 0]), "{:?}", at(50, 62));
    assert!(near(at(50, 60), [255, 0, 0]), "{:?}", at(50, 60));
    assert!(near(at(89, 75), [255, 0, 0]), "{:?}", at(89, 75));
    assert_eq!(at(50, 58), [255, 255, 255]);
    // The text starts at the left, half way up: capitals 8.6 points high around the middle.
    assert!(ink(&at, 14, 70, 45, 80) > 60);
    assert_eq!(ink(&at, 50, 62, 88, 88), 0);
    assert_eq!(ink(&at, 12, 81, 88, 88), 0);
    assert_eq!(ink(&at, 12, 62, 88, 69), 0);
    // From the right in the second box, which paints nothing else.
    assert!(ink(&at, 60, 30, 88, 40) > 60);
    assert_eq!(ink(&at, 10, 20, 50, 50), 0);
    assert_eq!(at(10, 20), [255, 255, 255]);
    // A size left to the reader fills the height of the box; the text is red and in the middle.
    assert_eq!(ink(&at, 10, 2, 90, 14), 0);
    let red = |x0: usize, x1: usize| (x0..x1).filter(|&x| (2..14).any(|y| tinted(at(x, y), 0))).count();
    assert!(red(38, 62) > 6, "{}", red(38, 62));
    assert_eq!(red(10, 30) + red(70, 90), 0);
}

#[test]
fn text_in_lines_in_cells_and_hidden() {
    let at = page(
        "<</Subtype/Widget/FT/Tx/Ff 4096/Rect[5 50 45 95]/V(H\\rH H H H H H H)>>
         <</Subtype/Widget/FT/Tx/Ff 16777216/MaxLen 4/Rect[50 70 98 90]/V(HH)>>
         <</Subtype/Widget/FT/Tx/Ff 8192/Rect[50 40 98 60]/V(HH)>>
         <</Subtype/Widget/FT/Tx/Ff 8192/Rect[50 10 98 30]/V(**)>>",
        "",
    );
    // The first line holds one letter; the next ones, as many as fit in the width.
    let rows: Vec<usize> = (50..95).rev().filter(|&y| ink(&at, 5, y, 45, y + 1) > 0).collect();
    assert!(rows.len() >= 24 && rows.len() <= 30, "{rows:?}");
    assert!(ink(&at, 20, 78, 45, 92) == 0 && ink(&at, 5, 78, 20, 92) > 10);
    assert!(ink(&at, 20, 62, 45, 76) > 10);
    // One letter in the middle of each of the first two cells of four.
    for (cell, some) in [(0, true), (1, true), (2, false), (3, false)] {
        let x = 50 + cell * 12;
        assert_eq!(ink(&at, x + 2, 70, x + 10, 90) > 5, some, "cell {cell}");
        assert_eq!(ink(&at, x, 70, x + 1, 90), 0);
    }
    // What is typed in a field of secrets is not shown: both read the same.
    for y in 0..20 {
        for x in 0..48 {
            assert_eq!(at(50 + x, 40 + y), at(50 + x, 10 + y));
        }
    }
    assert!(ink(&at, 50, 40, 98, 60) > 5);
}

#[test]
fn choices() {
    let at = page(
        "<</Subtype/Widget/FT/Ch/Rect[5 40 45 95]/Opt[(H)[(b)(H)](H)(H)(H)]/V(b)/TI 1>>
         <</Subtype/Widget/FT/Ch/Ff 131072/Rect[50 70 98 90]/Opt[[(a)(H)](x)]/V(a)>>
         <</Subtype/Widget/FT/Ch/Rect[50 40 98 60]/Opt[(H)(H)]/I[1]/DA(/Helv 8 Tf 0 g)>>",
        "",
    );
    // The list starts at its second row, the one chosen: a band behind its text.
    assert!(near(at(40, 88), [153, 193, 218]), "{:?}", at(40, 88));
    assert!(ink(&at, 6, 81, 20, 94) > 10);
    assert_eq!(at(40, 70), [255, 255, 255]);
    assert!(ink(&at, 6, 67, 20, 80) > 10);
    // Four rows are left to show, of 13.8 points each.
    assert!(ink(&at, 6, 40, 20, 53) > 10);
    // The box that drops down shows what its chosen row says.
    assert!(ink(&at, 52, 72, 64, 88) > 20);
    assert_eq!(ink(&at, 64, 72, 98, 88), 0);
    // The rows chosen are those of /I when it is there.
    assert_eq!(at(90, 55), [255, 255, 255]);
    assert!(near(at(90, 46), [153, 193, 218]), "{:?}", at(90, 46));
}

#[test]
fn rows_that_stand_for_the_same_value() {
    let band = [153, 193, 218];
    let rows = "/Opt[[(v)(H)][(w)(H)][(v)(H)]]/DA(/Helv 8 Tf 0 g)";
    let at = page(
        &format!(
            "<</Subtype/Widget/FT/Ch/Rect[5 60 45 90]{rows}/V(v)/I[2]>>
             <</Subtype/Widget/FT/Ch/Rect[55 60 95 90]{rows}/V(v)>>
             <</Subtype/Widget/FT/Ch/Rect[5 20 45 50]{rows}/V[(v)(v)]>>
             <</Subtype/Widget/FT/Ch/Rect[55 20 95 50]{rows}/V(w)/I[0 2]>>"
        ),
        "",
    );
    // Each row is 9.2 points high, the first one a point below the top.
    let chosen = |x: usize, y: usize| [0, 1, 2].map(|row| near(at(x + 38, y - 6 - row * 9), band));
    // /I says which of the two; without it, it is the first one.
    assert_eq!(chosen(5, 90), [false, false, true]);
    assert_eq!(chosen(55, 90), [true, false, false]);
    // The same value twice is both rows.
    assert_eq!(chosen(5, 50), [true, false, true]);
    // An /I left behind by another value does not count.
    assert_eq!(chosen(55, 50), [false, true, false]);
}

#[test]
fn buttons() {
    let at = page(
        "<</Subtype/Widget/FT/Btn/Ff 65536/Rect[10 60 90 90]/MK<</CA(H)/BG[0.75]/BC[0]>>/BS<</W 2/S/B>>>>
         <</Subtype/Widget/FT/Btn/Ff 65536/Rect[10 20 50 50]/MK<</CA(HHHH)/R 90>>>>
         <</Subtype/Widget/FT/Btn/Rect[60 20 90 50]/MK<</CA(HHHH)>>/V/Off>>",
        "",
    );
    // The caption in the middle, on gray, in a black border with light above and shade below.
    assert!(ink(&at, 44, 70, 56, 80) > 20);
    assert_eq!(ink(&at, 16, 66, 40, 84) + ink(&at, 60, 66, 84, 84), 0);
    assert!(near(at(20, 75), [191, 191, 191]), "{:?}", at(20, 75));
    assert!(near(at(50, 60), [0, 0, 0]));
    assert!(near(at(50, 87), [255, 255, 255]), "{:?}", at(50, 87));
    assert!(near(at(50, 62), [128, 128, 128]), "{:?}", at(50, 62));
    // A caption turned a quarter reads upwards: higher than it is wide.
    let rows = (20..50).filter(|&y| ink(&at, 10, y, 50, y + 1) > 0).count();
    let columns = (10..50).filter(|&x| ink(&at, x, 20, x + 1, 50) > 0).count();
    assert!(rows > 20 && columns < 12, "{rows} {columns}");
    // A box to tick is not a button with a caption: off, it shows nothing.
    assert_eq!(ink(&at, 60, 20, 90, 50), 0);
}

#[test]
fn what_a_field_takes_from_its_parents_and_from_the_form() {
    let at = page(
        "<</Subtype/Widget/Parent 6 0 R/Rect[10 60 90 90]>>
         <</Subtype/Widget/FT/Tx/Rect[10 20 90 50]/V(HHH)/DA(/Other 12 Tf 0 0 1 rg)>>
         <</Subtype/Widget/Rect[10 2 90 14]/V(HHH)>>",
        "6 0 obj<</FT/Tx/Parent 7 0 R/Q 2>>endobj
7 0 obj<</V 8 0 R/DA(/Helv 12 Tf 0 1 0 rg)/Parent 6 0 R>>endobj
8 0 obj<</Length 3>>stream
HHH
endstream endobj",
    );
    // Kind and alignment from the parent; value, in a stream, and colour from the one above.
    let green = |x0: usize, x1: usize| (x0..x1).filter(|&x| (60..90).any(|y| tinted(at(x, y), 1))).count();
    assert!(green(60, 90) > 10, "{}", green(60, 90));
    assert_eq!(green(10, 50), 0);
    // A font the form does not have is Helvetica all the same.
    let blue = (10..50).filter(|&x| (20..50).any(|y| tinted(at(x, y), 2))).count();
    assert!(blue > 10, "{blue}");
    // Without a kind there is nothing to write.
    assert_eq!(ink(&at, 10, 2, 90, 14), 0);
}

#[test]
fn letters_the_latin_encoding_does_not_have() {
    // "ł ą Ж" has no code in the font of the form as it is; each still gets its glyph.
    let at = page(
        "<</Subtype/Widget/FT/Tx/Rect[5 60 95 90]/V<FEFF01420020010500200416>/DA(/Helv 20 Tf 0 g)>>
         <</Subtype/Widget/FT/Tx/Rect[5 20 95 50]/V<FEFF006C0020006100200048>/DA(/Helv 20 Tf 0 g)>>",
        "",
    );
    let columns = |y0: usize| (5..95).filter(|&x| ink(&at, x, y0, x + 1, y0 + 30) > 0).count();
    assert!(columns(60) >= columns(20), "{} {}", columns(60), columns(20));
    assert!(columns(20) > 15);
    // The tail of the a with an ogonek goes below the line the plain letters stand on.
    let lowest = |y0: usize| (y0..y0 + 30).find(|&y| ink(&at, 5, y, 95, y + 1) > 0).unwrap();
    assert!(lowest(60) - 60 < lowest(20) - 20, "{} {}", lowest(60), lowest(20));
}

#[test]
fn a_note_of_text_on_the_page() {
    let at = page(
        "<</Subtype/FreeText/Rect[10 40 90 90]/Contents(HHH HHH HHH HHH HHH)/DA(0 0 1 rg /Helv 12 Tf)/C[1 1 0]/BS<</W 2>>>>
         <</Subtype/FreeText/Rect[10 5 90 30]/Contents(HHH)/DA(/Helv 12 Tf 0 g)/Border[0 0 0]/Q 1/CA 0.5>>",
        "",
    );
    // Yellow paper, a border of the colour of the text, and the text from the top in lines.
    assert!(near(at(50, 44), [255, 255, 0]), "{:?}", at(50, 44));
    assert!(near(at(50, 41), [0, 0, 255]), "{:?}", at(50, 41));
    let blue = |y0: usize, y1: usize| (y0..y1).filter(|&y| (14..86).any(|x| tinted(at(x, y), 2))).count();
    assert!(blue(76, 88) >= 7, "{}", blue(76, 88));
    assert!(blue(62, 74) >= 7, "{}", blue(62, 74));
    // Two words fit in a line, so the five of them take three.
    assert!(blue(48, 60) >= 7, "{}", blue(48, 60));
    assert_eq!(blue(43, 48), 0);
    // No border and no paper: only the text, in the middle, half as strong.
    assert_eq!(at(10, 5), [255, 255, 255]);
    let darkest = (10..90).flat_map(|x| (5..30).map(move |y| (x, y))).map(|(x, y)| at(x, y)[0]).min().unwrap();
    assert!((120..=135).contains(&darkest), "{darkest}");
    assert!((10..35).chain(65..90).all(|x| (5..30).all(|y| at(x, y) == [255, 255, 255])));
}

#[test]
fn an_appearance_of_its_own_comes_first_and_bad_fields_write_nothing() {
    let at = page(
        "<</Subtype/Widget/FT/Tx/Rect[10 60 90 90]/V(HHH)/AP<</N 6 0 R>>>>
         <</Subtype/Widget/FT/Tx/Rect[10 20 1e400 50]/V(HHH)>>
         <</Subtype/Widget/FT/Tx/Rect[10 20 10 50]/V(HHH)>>
         <</Subtype/Widget/FT/Tx/Rect[60 20 90 50]/V 12/DA(/Helv 1e400 Tf ( g)>>
         <</Subtype/Widget/FT/Tx/F 2/Rect[10 20 50 50]/V(HHH)>>
         <</Subtype/Widget/FT/Ch/Rect[10 2 90 18]/Opt 7/TI -5/I[(a)]/V[7]>>
         <</Subtype/Widget/FT/Tx/Ff 16777216/MaxLen -3/Rect[60 2 90 18]/Parent 9 0 R>>",
        "6 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 80 30]/Length 0>>stream
endstream endobj
9 0 obj<</Parent 9 0 R>>endobj",
    );
    for y in 0..100 {
        for x in 0..100 {
            assert_eq!(at(x, y), [255, 255, 255], "{x} {y}");
        }
    }
}

#[test]
fn a_form_whose_values_were_set_without_drawing_them() {
    let annots = "<</Subtype/Widget/FT/Tx/Rect[10 60 90 90]/V(HHH)/AP<</N 6 0 R>>>>
         <</Subtype/Widget/FT/Btn/Ff 65536/Rect[10 20 90 50]/MK<</CA(HHH)>>/AP<</N 6 0 R>>>>";
    let red = "6 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 80 30]/Length 23>>stream
1 0 0 rg 0 0 80 30 re f
endstream endobj";
    // The form says so: the text is written from its value, and the button keeps what it brings.
    let at = form("/NeedAppearances true", annots, red);
    assert_eq!(at(80, 75), [255, 255, 255]);
    assert!(ink(&at, 11, 70, 45, 80) > 40, "{}", ink(&at, 11, 70, 45, 80));
    assert!(near(at(80, 35), [255, 0, 0]));
    // When it does not, what the field brings is what shows.
    let at = form("", annots, red);
    assert!(near(at(80, 75), [255, 0, 0]));
    assert!(near(at(80, 35), [255, 0, 0]));
    assert_eq!(ink(&at, 10, 60, 90, 90), 0);
}

/// A font of boxes for the form to call Box, in objects 6 to 9: the glyph of each code from
/// 65 on is a box 7 high, as many thousandths wide as `wide` says, in a cell of 1000, and
/// stands for the character `said` gives it.
fn boxes(wide: &[u32], said: &[u32]) -> String {
    let n = wide.len();
    let names: String = (0..n).map(|i| format!("/g{i}")).collect();
    let procs: String = (0..n).map(|i| format!("/g{i} {} 0 R", 10 + i)).collect();
    let widths = "1000 ".repeat(n);
    let map: String = said.iter().enumerate().map(|(i, u)| format!("<{:02X}> <{u:04X}>\n", 65 + i)).collect();
    let map = format!("1 begincodespacerange <00> <FF> endcodespacerange\n{n} beginbfchar\n{map}endbfchar");
    let mut out = format!(
        "6 0 obj<</Type/Font/Subtype/Type3/FontBBox[0 0 1000 1000]/FontMatrix[0.001 0 0 0.001 0 0]/CharProcs<<{procs}>>\
         /Encoding<</Type/Encoding/Differences[65{names}]>>/FirstChar 65/LastChar {}/Widths[{widths}]/ToUnicode 7 0 R>>endobj
7 0 obj<</Length {}>>stream
{map}
endstream endobj\n",
        64 + n,
        map.len()
    );
    for (i, w) in wide.iter().enumerate() {
        let glyph = format!("1000 0 d0 0 0 {w} 700 re f");
        out += &format!("{} 0 obj<</Length {}>>stream\n{glyph}\nendstream endobj\n", 10 + i, glyph.len());
    }
    out
}

#[test]
fn text_that_reads_from_the_right() {
    // Alef is a wide box and bet a thin one; `x` is a box of middling width.
    let font = boxes(&[1000, 300, 600], &[0x5d0, 0x5d1, 0x78]);
    let at = page(
        "<</Subtype/Widget/FT/Tx/Rect[10 70 90 95]/DA(/Box 10 Tf 0 g)/V<FEFF05D005D1>>>
         <</Subtype/Widget/FT/Tx/Rect[10 40 90 65]/DA(/Box 10 Tf 0 g)/V<FEFF0078007805D005D1>>>
         <</Subtype/Widget/FT/Tx/Rect[10 10 90 35]/DA(/Box 10 Tf 0 g)/Q 2/V<FEFF05D005D1>>>",
        &font,
    );
    // Alef then bet were typed: bet is seen first from the left, in the cell from 12 to 22, and
    // alef fills the next one. The box still starts where the field says.
    assert_eq!(ink(&at, 12, 80, 15, 86), 18);
    assert_eq!(ink(&at, 16, 80, 22, 86), 0);
    assert_eq!(ink(&at, 22, 80, 32, 86), 60);
    assert_eq!(ink(&at, 33, 72, 88, 93), 0);
    // After Latin letters only the Hebrew is turned round: x, x, bet, alef.
    assert_eq!(ink(&at, 12, 50, 18, 56), 36);
    assert_eq!(ink(&at, 18, 50, 22, 56), 0);
    assert_eq!(ink(&at, 22, 50, 28, 56), 36);
    assert_eq!(ink(&at, 32, 50, 35, 56), 18);
    assert_eq!(ink(&at, 36, 50, 42, 56), 0);
    assert_eq!(ink(&at, 42, 50, 52, 56), 60);
    // Against the right side: bet from 68 and alef to 88.
    assert_eq!(ink(&at, 68, 20, 71, 26), 18);
    assert_eq!(ink(&at, 72, 20, 78, 26), 0);
    assert_eq!(ink(&at, 78, 20, 88, 26), 60);
    assert_eq!(ink(&at, 12, 12, 67, 33), 0);
}

#[test]
fn boxes_to_check_and_buttons_of_which_one_is_on() {
    let at = page(
        "<</Subtype/Widget/FT/Btn/Rect[10 60 40 90]/AS/Yes/V/Yes>>
         <</Subtype/Widget/FT/Btn/Rect[60 60 90 90]/AS/Off/V/Off/MK<</BC[0 0 1]>>>>
         <</Subtype/Widget/FT/Btn/Ff 32768/Rect[10 10 40 40]/AS/One/DA(1 0 0 rg /ZaDb 0 Tf)>>
         <</Subtype/Widget/FT/Btn/Rect[60 10 90 40]/V/On/MK<</CA(8)>>>>
         <</Subtype/Widget/FT/Btn/Ff 32768/Rect[45 45 55 55]/V/One>>",
        "",
    );
    // A check: its corner is low and left of the middle, and the long stroke ends up at the right.
    assert!(ink(&at, 19, 65, 25, 71) > 8);
    assert!(ink(&at, 29, 78, 35, 84) > 8);
    assert_eq!(ink(&at, 12, 78, 20, 88), 0);
    // A box that is off shows only its border.
    assert!(near(at(60, 75), [0, 0, 255]), "{:?}", at(60, 75));
    assert_eq!(ink(&at, 62, 62, 88, 88), 0);
    assert_eq!(at(75, 75), [255, 255, 255]);
    // The button that is on has a disc in the colour the field writes in, in the middle.
    assert!(near(at(25, 25), [255, 0, 0]), "{:?}", at(25, 25));
    assert!(near(at(20, 25), [255, 0, 0]), "{:?}", at(20, 25));
    assert_eq!(at(14, 25), [255, 255, 255]);
    assert_eq!(at(15, 15), [255, 255, 255]);
    // A box whose value says it is on, with the cross it asks for: both diagonals.
    assert!(ink(&at, 73, 23, 77, 27) > 12);
    assert!(ink(&at, 66, 16, 70, 20) > 6);
    assert!(ink(&at, 80, 16, 84, 20) > 6);
    assert!(ink(&at, 66, 30, 70, 34) > 6);
    assert_eq!(ink(&at, 73, 13, 77, 17), 0);
    // A button of a set does not know from the value of the set whether it is the one.
    assert_eq!(ink(&at, 45, 45, 55, 55), 0);
}
