//! End-to-end tests: whole font dictionaries through `Font::load`.

use crate::testing::{dict, doc, doc_bytes, stream};
use crate::{Font, Glyph, NO_GLYPH};
use h1_core::doc::Document;
use h1_core::geom::Rect;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SANS: &[u8] = include_bytes!("../fonts/LiberationSans-Regular.ttf");

fn load(objects: &[&[u8]]) -> (Document, Font) {
    let d = doc_bytes(&objects.concat());
    let f = Font::load(&d, &dict(&d, 3));
    (d, f)
}

fn show(f: &Font, text: &[u8]) -> Vec<Glyph> {
    let mut v = Vec::new();
    f.decode(text, &mut v);
    v
}

fn bounds(f: &Font, g: &Glyph) -> Rect {
    f.outline(g.glyph).expect("an outline").bounds()
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-3
}

/// Every glyph can be asked for without trouble.
fn exercise(f: &Font) {
    let all: Vec<u8> = (0..=255u8).flat_map(|b| [b, b ^ 0x55]).collect();
    for g in show(f, &all) {
        assert!(g.advance.is_finite() && g.x_scale.is_finite() && g.v_advance.is_finite());
        if let Some(o) = f.outline(g.glyph) {
            let b = o.bounds();
            assert!(b.x0.is_finite() && b.y1.is_finite());
        }
    }
    assert!(f.outline(NO_GLYPH).is_none());
    assert!(f.outline(0x7f00_0000).is_none());
}

fn descriptor(num: u32, flags: u32, file: &str) -> Vec<u8> {
    format!("{num} 0 obj<</Type/FontDescriptor/FontName/X/Flags {flags}{file}>>endobj\n").into_bytes()
}

#[test]
fn embedded_truetype_with_differences() {
    let (_d, f) = load(&[
        b"3 0 obj<</Type/Font/Subtype/TrueType/BaseFont/ABCDEF+X/FirstChar 65/LastChar 67/Widths[667 500 700]\
          /FontDescriptor 4 0 R/Encoding<</BaseEncoding/WinAnsiEncoding/Differences[1/uni0394/Euro 66/glyph36/a.alt]>>>>endobj\n",
        &descriptor(4, 32, "/MissingWidth 250/FontFile2 5 0 R"),
        &stream(5, "", SANS),
    ]);
    assert!(f.is_embedded() && !f.vertical() && f.type3().is_none());
    assert_eq!(f.name(), "ABCDEF+X");
    let g = show(&f, b"A\x01\x02BC D");
    assert_eq!(f.glyph_name(g[0].glyph).as_deref(), Some("A"));
    assert!(near(g[0].advance, 0.667) && near(g[1].advance, 0.25) && near(g[3].advance, 0.5));
    assert_eq!(f.glyph_name(g[1].glyph).as_deref(), Some("Deltagreek"));
    assert_eq!(f.glyph_name(g[2].glyph).as_deref(), Some("Euro"));
    // `glyph36` is an index, and glyph 36 of this font is the A; `a.alt` falls back to `a`.
    assert_eq!(g[3].glyph, g[0].glyph);
    assert_eq!(f.glyph_name(g[4].glyph).as_deref(), Some("a"));
    assert!(g[5].is_space && !g[0].is_space && f.outline(g[5].glyph).is_none());
    let b = bounds(&f, &g[0]);
    assert!(b.height() > 0.65 && b.height() < 0.75 && b.width() < 0.7, "{b:?}");
    let once = f.outline(g[0].glyph).unwrap();
    assert!(Arc::ptr_eq(&once, &f.outline(g[0].glyph).unwrap()));
    exercise(&f);
}

#[test]
fn embedded_truetype_without_widths_uses_its_own() {
    let (_d, f) = load(&[
        b"3 0 obj<</Type/Font/Subtype/TrueType/BaseFont/X/FontDescriptor 4 0 R/Encoding/MacRomanEncoding>>endobj\n",
        &descriptor(4, 32, "/FontFile2 5 0 R"),
        &stream(5, "", SANS),
    ]);
    let g = show(&f, b"M\x80");
    assert!(near(g[0].advance, 0.833));
    assert_eq!(f.glyph_name(g[1].glyph).as_deref(), Some("Adieresis"));
}

/// A TrueType font keeps its first glyph for what it has no glyph for, and a code that finds none in an
/// embedded one draws it, at the width the file gives the code. A font that is not in the file has no such
/// glyph to draw.
#[test]
fn a_code_without_a_glyph_draws_the_first_of_a_truetype_font() {
    let font = b"3 0 obj<</Type/Font/Subtype/TrueType/BaseFont/ABCDEF+X/FirstChar 1/LastChar 2/Widths[400 300]\
          /FontDescriptor 4 0 R/Encoding<</BaseEncoding/WinAnsiEncoding/Differences[1/.notdef/nosuchname]>>>>endobj\n";
    let (_d, f) = load(&[font, &descriptor(4, 32, "/MissingWidth 250/FontFile2 5 0 R"), &stream(5, "", SANS)]);
    let first = crate::faces::handle(crate::faces::OWN, 0);
    assert!(f.outline(first).is_some(), "the font of this test has a first glyph to draw");
    let g = show(&f, b"\x01\x02A ");
    assert_eq!((g[0].glyph, g[1].glyph), (first, first));
    assert!(near(g[0].advance, 0.4) && near(g[1].advance, 0.3));
    assert!(g[2].glyph != first && g[3].glyph != first && f.outline(g[3].glyph).is_none());
    let (_d, f) = load(&[font, &descriptor(4, 32, "/MissingWidth 250")]);
    let g = show(&f, b"\x01\x02A");
    assert_eq!((g[0].glyph, g[1].glyph), (NO_GLYPH, NO_GLYPH));
    assert!(g[2].glyph != NO_GLYPH);
}

const TYPE0: &str = "/Type/Font/Subtype/Type0/BaseFont/X";

#[test]
fn composite_identity_and_metrics() {
    let font = format!(
        "3 0 obj<<{TYPE0}/Encoding/Identity-V/DescendantFonts[6 0 R]>>endobj\n\
         6 0 obj<</Type/Font/Subtype/CIDFontType2/BaseFont/X/FontDescriptor 4 0 R/CIDToGIDMap/Identity/DW 900\
         /W[36[667 700] 40 41 555]/DW2[800 -900]/W2[37[-500 100 600] 40 41 -250 1 2]>>endobj\n"
    );
    let (_d, f) = load(&[font.as_bytes(), &descriptor(4, 4, "/FontFile2 5 0 R"), &stream(5, "", SANS)]);
    assert!(f.vertical());
    let g = show(&f, &[0, 36, 0, 37, 0, 40, 0, 50, 0xff, 0xff, 0]);
    assert_eq!(f.glyph_name(g[0].glyph).as_deref(), Some("A"));
    assert_eq!(g.iter().map(|g| g.code).collect::<Vec<_>>()[..5], [36, 37, 40, 50, 0xffff]);
    let rows: Vec<_> = g[..4].iter().map(|g| (g.advance, g.v_advance, g.v_origin)).collect();
    let want = [
        (0.667, -0.9, [0.3335, 0.8]),
        (0.7, -0.5, [0.1, 0.6]),
        (0.555, -0.25, [0.001, 0.002]),
        (0.9, -0.9, [0.45, 0.8]),
    ];
    for (r, w) in rows.iter().zip(want) {
        assert!(near(r.0, w.0) && near(r.1, w.1) && near(r.2[0], w.2[0]) && near(r.2[1], w.2[1]), "{r:?} {w:?}");
    }
    // Beyond the font; and the lone byte at the end is not lost.
    assert_eq!(g[4].glyph, NO_GLYPH);
    assert!(g.len() <= 6);
    // A two-byte 32 is not a space for word spacing.
    assert!(!show(&f, &[0, 32])[0].is_space);
    exercise(&f);
}

#[test]
fn composite_with_gid_map_and_own_cmap() {
    let cmap = b"/CIDInit/ProcSet findresource begin begincmap 2 begincodespacerange <00> <7f> <8000> <80ff> endcodespacerange \
                 1 begincidrange <41> <43> 1 endcidrange 1 begincidchar <8001> 3 endcidchar endcmap";
    let font = format!(
        "3 0 obj<<{TYPE0}/Encoding 7 0 R/DescendantFonts 6 0 R>>endobj\n\
         6 0 obj[<</Subtype/CIDFontType2/FontDescriptor 4 0 R/CIDToGIDMap 8 0 R>>]endobj\n"
    );
    let (_d, f) = load(&[
        font.as_bytes(),
        &descriptor(4, 4, "/FontFile2 5 0 R"),
        &stream(5, "", SANS),
        &stream(7, "/Type/CMap", cmap),
        &stream(8, "", &[0, 0, 0, 36, 0, 37, 0, 38]),
    ]);
    let g = show(&f, b"A\x80\x01B");
    let names: Vec<_> = g.iter().map(|g| f.glyph_name(g.glyph).unwrap_or_default()).collect();
    assert_eq!(names, ["A", "C", "B"]);
    assert_eq!(g.iter().map(|g| g.code).collect::<Vec<_>>(), [0x41, 0x8001, 0x42]);
    assert!(near(g[0].advance, 1.0));
}

#[test]
fn composite_without_program_goes_through_unicode() {
    for (encoding, extra, text) in [
        ("/UniJIS-UCS2-H", "", &[0, 0x41][..]),
        ("/UniGB-UTF16-H", "", &[0, 0x41]),
        ("/90ms-RKSJ-H", "", b"A"),
        ("/GBK-EUC-H", "", b"A"),
        ("/Identity-H", "/ToUnicode 9 0 R", &[0, 1]),
    ] {
        let font = format!(
            "3 0 obj<<{TYPE0}/Encoding{encoding}{extra}/DescendantFonts[<</Subtype/CIDFontType2/BaseFont/Arial,Bold/DW 500>>]>>endobj\n"
        );
        let (_d, f) = load(&[
            font.as_bytes(),
            &stream(9, "", b"1 begincodespacerange <0000> <ffff> endcodespacerange 1 beginbfchar <0001> <0041> endbfchar"),
        ]);
        let g = show(&f, text);
        assert_eq!(g.len(), 1, "{encoding}");
        assert_eq!(f.glyph_name(g[0].glyph).as_deref(), Some("A"), "{encoding}");
        assert!(near(g[0].advance, 0.5));
        // 0.722 squeezed into the default width.
        assert!((g[0].x_scale - 0.5 / 0.722).abs() < 0.01, "{encoding} {}", g[0].x_scale);
    }
}

#[test]
fn standard_fonts_have_their_metrics() {
    for (name, code, width) in [
        ("Helvetica", b'M', 0.833),
        ("ArialMT", b'i', 0.222),
        ("Times-Bold", b'A', 0.722),
        ("TimesNewRomanPS-BoldItalicMT", b'A', 0.667),
        ("Courier-Oblique", b'i', 0.6),
        ("ABCDEF+CourierNew", b'W', 0.6),
        ("Symbol", b'a', 0.631),
        ("ZapfDingbats", b'4', 0.846),
    ] {
        let d = doc(&format!("3 0 obj<</Type/Font/Subtype/Type1/BaseFont/{name}>>endobj"));
        let f = Font::load(&d, &dict(&d, 3));
        let g = show(&f, &[code]);
        assert!(!f.is_embedded());
        assert!((g[0].advance - width).abs() < 0.0015, "{name} {}", g[0].advance);
        assert!(bounds(&f, &g[0]).height() > 0.3, "{name}");
        exercise(&f);
    }
}

#[test]
fn stand_ins_keep_the_declared_width() {
    let d = doc(
        "3 0 obj<</Type/Font/Subtype/Type1/BaseFont/Univers-Condensed/Encoding/WinAnsiEncoding/FirstChar 65/LastChar 68\
         /Widths[500 667 100 5000]/FontDescriptor<</Flags 32/MissingWidth 300>>>>endobj",
    );
    let f = Font::load(&d, &dict(&d, 3));
    let g = show(&f, b"ABCDZ");
    let x: Vec<f32> = g.iter().map(|g| g.x_scale).collect();
    assert!((x[0] - 0.75).abs() < 0.01 && x[1] == 1.0 && x[2] == 0.5 && x[3] == 2.0, "{x:?}");
    assert!(near(g[4].advance, 0.3));
}

#[test]
fn a_truetype_stand_in_without_encoding() {
    // The glyph a stand-in for Arial draws for code 0xF1 under each of these.
    let glyph = |rest: &str| {
        let d = doc(&format!("3 0 obj<</Type/Font/Subtype/TrueType/BaseFont/ArialMT{rest}>>endobj"));
        let f = Font::load(&d, &dict(&d, 3));
        assert!(!f.is_embedded());
        show(&f, &[0xf1])[0].glyph
    };
    let (ae, ntilde) = (glyph("/Encoding/StandardEncoding"), glyph("/Encoding/WinAnsiEncoding"));
    assert!(ae != ntilde && ae != NO_GLYPH && ntilde != NO_GLYPH);
    // One that says its characters are the Latin ones has them where the standard encoding does;
    // any other is taken for a font of Windows.
    assert_eq!(glyph("/FontDescriptor<</Flags 32>>"), ae);
    assert_eq!(glyph("/FontDescriptor<</Flags 4>>"), ntilde);
    assert_eq!(glyph("/FontDescriptor<</FontName/ArialMT>>"), ntilde);
    assert_eq!(glyph(""), ntilde);
}

#[test]
fn type3() {
    let (_d, f) = load(&[
        b"3 0 obj<</Type/Font/Subtype/Type3/Name/T/FontMatrix[.01 0 0 .01 0 0]/FontBBox[0 0 100 100]/FirstChar 65/LastChar 66\
          /Widths[80 40]/Encoding<</Differences[65/sq/none]>>/CharProcs<</sq 4 0 R>>/Resources 5 0 R>>endobj\n",
        &stream(4, "", b"80 0 0 0 80 80 d1 0 0 80 80 re f"),
        b"5 0 obj<</ProcSet[/PDF]>>endobj\n",
    ]);
    let t = f.type3().unwrap();
    assert!((t.matrix.a - 0.01).abs() < 1e-9 && t.bbox.x1 == 100.0);
    assert!(t.resources.as_ref().unwrap().contains(b"ProcSet"));
    assert!(t.char_proc(65).is_some() && t.char_proc(66).is_none() && t.char_proc(u32::MAX).is_none());
    let g = show(&f, b"AB C");
    assert_eq!((g[0].glyph, g[1].glyph), (65, NO_GLYPH));
    assert!(near(g[0].advance, 0.8) && near(g[1].advance, 0.4) && g[3].advance == 0.0);
    assert!(g[2].is_space && f.outline(65).is_none() && !f.is_embedded());
}

#[test]
fn damaged_programs_fall_back() {
    let mut scrambled = SANS[..60_000].to_vec();
    scrambled.iter_mut().skip(300).step_by(7).for_each(|b| *b = b.wrapping_mul(31).wrapping_add(17));
    let programs: [&[u8]; 9] = [
        b"",
        b"garbage",
        &SANS[..11],
        &SANS[..200],
        &SANS[..100_000],
        &scrambled,
        b"%!PS-AdobeFont-1.0: X\n/FontMatrix [0 0 0 0 0 0] readonly def currentfile eexec 0000",
        &[1, 0, 4, 4, 0, 1, 1, 1, 0xff, 0, 0],
        b"OTTO\0\x01\0\0\0\0\0\0CFF \0\0\0\0\xff\xff\xff\xff\xff\xff\xff\xff",
    ];
    for (i, p) in programs.iter().enumerate() {
        for key in ["FontFile", "FontFile2", "FontFile3"] {
            for (subtype, code) in [("Type1", &b"A"[..]), ("TrueType", b"A"), ("Type0", &[0, 36])] {
                let font = format!(
                    "3 0 obj<</Type/Font/Subtype/{subtype}/BaseFont/Helvetica/FontDescriptor 4 0 R/Encoding/{}\
                     /DescendantFonts[<</Subtype/CIDFontType2/BaseFont/Helvetica/FontDescriptor 4 0 R>>]>>endobj\n",
                    if subtype == "Type0" { "Identity-H" } else { "WinAnsiEncoding" }
                );
                let (_d, f) =
                    load(&[font.as_bytes(), &descriptor(4, 32, &format!("/{key} 5 0 R")), &stream(5, "/Length1 9999999", p)]);
                exercise(&f);
                let g = show(&f, code);
                assert_eq!(g.len(), 1);
                if !f.is_embedded() {
                    assert!(bounds(&f, &g[0]).height() > 0.6, "program {i} {key} {subtype}");
                }
            }
        }
    }
}

#[test]
fn nonsense_dictionaries() {
    for body in [
        "",
        "/Subtype/Type1",
        "/Subtype/TrueType/BaseFont 12/Encoding[1 2]/Widths 7/FirstChar(x)",
        "/Subtype/Type0",
        "/Subtype/Type0/DescendantFonts 3 0 R/Encoding 3 0 R",
        "/Subtype/Type0/DescendantFonts[3 0 R]/Encoding/Identity-H/FontDescriptor 3 0 R",
        "/Subtype/Type0/DescendantFonts[]/Encoding/No-Such-CMap/ToUnicode 3 0 R",
        "/Subtype/Type3",
        "/Subtype/Type3/CharProcs 3 0 R/Encoding 3 0 R/Resources 3 0 R/FontMatrix[0 0 0 0 0 0]/Widths[1e38 -1e38]/FirstChar 0",
        "/Subtype/Type3/FontMatrix[1e300 1 1 1e300 0 0]/Widths[1e300]/FirstChar 0/LastChar 0",
        "/Subtype/What/BaseFont/Arial",
        "/Subtype/CIDFontType2/BaseFont/Arial",
        "/BaseFont 3 0 R/FontDescriptor 3 0 R/FontFile2 3 0 R",
    ] {
        let d = doc(&format!("3 0 obj<</Type/Font{body}>>endobj"));
        let f = Font::load(&d, &dict(&d, 3));
        exercise(&f);
        assert!(!format!("{f:?}").is_empty());
        assert!(!show(&f, b"ab").is_empty(), "{body}");
    }
}

#[test]
fn absurd_width_arrays() {
    for (first, last) in [("-5", "300"), ("9999999999", "-1"), ("65", "9999999999999999999999"), ("255", "0"), ("70", "66")] {
        let d = doc(&format!(
            "3 0 obj<</Subtype/Type1/BaseFont/Helvetica/FirstChar {first}/LastChar {last}/Widths[1 2 3 1e39 null(x)]>>endobj"
        ));
        exercise(&Font::load(&d, &dict(&d, 3)));
    }
    // Shorter than it says: the rest falls back to /MissingWidth.
    let d = doc(
        "3 0 obj<</Subtype/Type1/BaseFont/Helvetica/FirstChar 65/LastChar 90/Widths[700 701]\
         /FontDescriptor<</MissingWidth 123>>>>endobj",
    );
    let g = show(&Font::load(&d, &dict(&d, 3)), b"ABC");
    assert!(near(g[0].advance, 0.7) && near(g[1].advance, 0.701) && near(g[2].advance, 0.123));
}

/// Generous for a loaded machine, far below what superlinear work would need.
const PATIENCE: Duration = Duration::from_secs(5);

#[test]
fn huge_width_arrays() {
    let start = Instant::now();
    let mut w = String::new();
    for i in 0..125_000 {
        w.push_str(&format!("{i}[{}]", 300 + i % 500));
    }
    let d = doc(&format!(
        "3 0 obj<<{TYPE0}/Encoding/Identity-H/DescendantFonts[<</Subtype/CIDFontType2/BaseFont/Arial/W[{w}]/W2[{w}]>>]>>endobj"
    ));
    let f = Font::load(&d, &dict(&d, 3));
    let g = show(&f, &[0, 7, 0xff, 0xff]);
    assert!(near(g[0].advance, 0.307) && near(g[1].advance, 0.335), "{g:?}");
    // Ranges that overlap and span everything.
    let ranges: String = (0..80_000).map(|i| format!("0 4294967295 {} ", i % 1000)).collect();
    let d = doc(&format!(
        "3 0 obj<<{TYPE0}/Encoding/Identity-H/DescendantFonts[<</Subtype/CIDFontType2/BaseFont/Arial/W[{ranges}]>>]>>endobj"
    ));
    exercise(&Font::load(&d, &dict(&d, 3)));
    assert!(start.elapsed() < PATIENCE, "{:?}", start.elapsed());
}

#[test]
fn hostile_cmaps() {
    let start = Instant::now();
    let mut bomb = b"1 begincodespacerange <0000> <ffff> endcodespacerange 1 begincidrange <0000> <ffff> 0 endcidrange ".to_vec();
    bomb.extend(std::iter::repeat_n(b'{', 4_000_000));
    let font = format!("3 0 obj<<{TYPE0}/Encoding 7 0 R/ToUnicode 7 0 R/DescendantFonts[<</Subtype/CIDFontType2/BaseFont/Arial>>]>>endobj\n");
    let (_d, f) = load(&[font.as_bytes(), &stream(7, "/Type/CMap", &bomb)]);
    assert_eq!(show(&f, &[0, 36])[0].code, 36);
    exercise(&f);
    // /UseCMap in circles, through itself and through another.
    let (_d, f) = load(&[
        font.as_bytes(),
        &stream(7, "/Type/CMap/UseCMap 8 0 R", b"1 begincidchar <0001> 5 endcidchar"),
        &stream(8, "/Type/CMap/WMode 1/UseCMap 7 0 R", b"1 begincidchar <0002> 6 endcidchar"),
    ]);
    assert_eq!(show(&f, &[0, 1, 0, 2]).len(), 2);
    exercise(&f);
    assert!(start.elapsed() < PATIENCE, "{:?}", start.elapsed());
}

#[test]
fn shared_between_threads() {
    let (_d, f) = load(&[
        b"3 0 obj<</Type/Font/Subtype/TrueType/BaseFont/X/FontDescriptor 4 0 R/Encoding/WinAnsiEncoding>>endobj\n",
        &descriptor(4, 32, "/FontFile2 5 0 R"),
        &stream(5, "", SANS),
    ]);
    let glyph = show(&f, b"g")[0].glyph;
    let outlines: Vec<_> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8).map(|_| s.spawn(|| f.outline(glyph).unwrap())).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert!(outlines.iter().all(|o| Arc::ptr_eq(o, &outlines[0])));
}

/// Type 1 encryption (Adobe Type 1 Font Format, 7.1).
fn encrypt(plain: &[u8], mut key: u16) -> Vec<u8> {
    [0u8; 4]
        .iter()
        .chain(plain)
        .map(|b| {
            let c = b ^ (key >> 8) as u8;
            key = u16::from(c).wrapping_add(key).wrapping_mul(52845).wrapping_add(22719);
            c
        })
        .collect()
}

/// A font whose glyphs are squares: (name, side, advance).
fn type1_program(encoding: &str, glyphs: &[(&str, i32, i32)]) -> Vec<u8> {
    let number = |v: i32| {
        let mut b = vec![255u8];
        b.extend_from_slice(&v.to_be_bytes());
        b
    };
    let mut private = format!("dup /Private 8 dict dup begin /lenIV 4 def /CharStrings {} dict dup begin\n", glyphs.len()).into_bytes();
    for (name, side, advance) in glyphs {
        // 0 w hsbw, 0 0 rmoveto, square, closepath, endchar.
        let ops: [(&[i32], u8); 7] =
            [(&[0, *advance], 13), (&[0, 0], 21), (&[*side], 6), (&[*side], 7), (&[-side], 6), (&[], 9), (&[], 14)];
        let mut code = Vec::new();
        for (args, op) in ops {
            args.iter().for_each(|a| code.extend(number(*a)));
            code.push(op);
        }
        let code = encrypt(&code, 4330);
        private.extend_from_slice(format!("/{name} {} RD ", code.len()).as_bytes());
        private.extend_from_slice(&code);
        private.extend_from_slice(b" ND\n");
    }
    private.extend_from_slice(b"end end readonly put mark currentfile closefile\n");
    let mut v = format!(
        "%!PS-AdobeFont-1.0: X\n/FontName /X def /FontMatrix [0.001 0 0 0.001 0 0] readonly def\n/Encoding {encoding}\n\
         currentfile eexec\n"
    )
    .into_bytes();
    v.extend(encrypt(&private, 55665));
    v
}

#[test]
fn embedded_type1() {
    let program = type1_program(
        "256 array 0 1 255 {1 index exch /.notdef put} for dup 1 /g20 put dup 34 /big put readonly def",
        &[("big", 900, 950), ("A", 600, 650), ("g20", 300, 350), (".notdef", 100, 150)],
    );
    let font = |encoding: &str| {
        load(&[
            format!("3 0 obj<</Type/Font/Subtype/Type1/BaseFont/X/FontDescriptor 4 0 R{encoding}>>endobj\n").as_bytes(),
            &descriptor(4, 32, "/FontFile 5 0 R"),
            &stream(5, "", &program),
        ])
        .1
    };
    let sizes = |f: &Font, text: &[u8]| -> Vec<(i32, i32)> {
        let round = |v: f64| (v * 1000.0).round() as i32;
        show(f, text)
            .iter()
            .map(|g| (f.outline(g.glyph).map_or(0, |o| round(o.bounds().width())), round(g.advance.into())))
            .collect()
    };
    let f = font("");
    assert!(f.is_embedded());
    assert_eq!(sizes(&f, b"\x01\"A"), [(300, 350), (900, 950), (0, 150)]);
    // A code the named encoding cannot show falls back to the font's own encoding; a name from
    // /Differences that the font lacks does not, and `g1` is no index here.
    let f = font("/Encoding<</BaseEncoding/WinAnsiEncoding/Differences[2/g20/g1 66/A/nothing]>>");
    assert_eq!(sizes(&f, b"AB\"\x02\x03C"), [(600, 650), (600, 650), (900, 950), (300, 350), (0, 150), (0, 150)]);
    // Handles do not depend on the order of a hash table.
    let handles = || show(&font(""), b"\x01\"").iter().map(|g| g.glyph).collect::<Vec<_>>();
    assert_eq!(handles(), handles());
    exercise(&f);
}

/// A string taken a piece at a time gives the characters that it gives whole, whatever the size
/// of the pieces, and every piece takes some of it.
#[test]
fn a_string_in_pieces_is_the_string() {
    fn pieces(f: &Font, text: &[u8], most: usize) -> Vec<Glyph> {
        let (mut all, mut rest) = (Vec::new(), text);
        while !rest.is_empty() {
            let before = all.len();
            let taken = f.decode_some(rest, most, &mut all);
            assert!(taken > 0 && taken <= rest.len() && all.len() - before <= most, "{taken} of {}", rest.len());
            rest = &rest[taken..];
        }
        all
    }
    let two = format!(
        "3 0 obj<<{TYPE0}/Encoding/Identity-H/DescendantFonts[6 0 R]>>endobj\n\
         6 0 obj<</Type/Font/Subtype/CIDFontType2/BaseFont/X/FontDescriptor 4 0 R/CIDToGIDMap/Identity/DW 900\
         /W[36[667 700] 40 41 555]>>endobj\n"
    );
    let (_d, two) = load(&[two.as_bytes(), &descriptor(4, 4, "/FontFile2 5 0 R"), &stream(5, "", SANS)]);
    let (_d, one) = load(&[b"3 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\n"]);
    let (_d, three) = load(&[
        b"3 0 obj<</Type/Font/Subtype/Type3/FontMatrix[.01 0 0 .01 0 0]/FontBBox[0 0 100 100]/FirstChar 65/LastChar 66\
          /Widths[80 40]/Encoding<</Differences[65/sq/none]>>/CharProcs<</sq 4 0 R>>>>endobj\n",
        &stream(4, "", b"80 0 0 0 80 80 d1 0 0 80 80 re f"),
    ]);
    let long: Vec<u8> = (0..10_001u32).map(|i| (i * 37 % 251) as u8).collect();
    // The last has a lone byte at its end.
    let texts: [&[u8]; 4] = [b"", b"Hello, world", &long, &[0, 36, 0, 37, 0, 40, 0, 50, 0xff, 0xff, 0]];
    for f in [&one, &two, &three] {
        for text in texts {
            let whole = format!("{:?}", show(f, text));
            for most in [1, 2, 3, 7, 4096, usize::MAX] {
                assert_eq!(format!("{:?}", pieces(f, text, most)), whole, "{} bytes by {most}", text.len());
            }
        }
    }
}
