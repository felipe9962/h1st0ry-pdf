//! Prints what `h1-font` makes of the fonts of a PDF page.
//!
//! ```text
//! fontdump FILE.pdf [TEXT | <HEX>] [--page N | --all] [--quiet] [--sheet OUT.pdf]
//! ```
//!
//! Without a string every one-byte code is shown (two-byte codes 0 to 255 for Type 0 fonts).
//! `--page` counts from 1. `--all` takes every font object of the file, whether a page names it or
//! not. `--quiet` prints one line per font. `--sheet` writes the glyphs, drawn
//! as filled paths, to a PDF with one page per font.
#![forbid(unsafe_code)]

use h1_core::doc::Document;
use h1_core::object::{Dict, ObjRef, Object};
use h1_core::path::{Path, Verb};
use h1_font::{Font, Glyph, NO_GLYPH};
use std::fmt::Write as _;
use std::process::ExitCode;
use std::time::Instant;

struct Options {
    file: String,
    text: Option<Vec<u8>>,
    page: Option<usize>,
    quiet: bool,
    sheet: Option<String>,
}

fn options() -> Option<Options> {
    let mut args = std::env::args().skip(1);
    let mut o = Options { file: String::new(), text: None, page: Some(0), quiet: false, sheet: None };
    while let Some(a) = args.next() {
        match a.as_str() {
            "--all" => o.page = None,
            "--quiet" => o.quiet = true,
            "--page" => o.page = Some(args.next()?.parse::<usize>().ok()?.checked_sub(1)?),
            "--sheet" => o.sheet = Some(args.next()?),
            _ if o.file.is_empty() => o.file = a,
            _ => o.text = Some(hex(&a).unwrap_or_else(|| a.into_bytes())),
        }
    }
    (!o.file.is_empty()).then_some(o)
}

/// `<0041>` → bytes.
fn hex(s: &str) -> Option<Vec<u8>> {
    let digits = s.strip_prefix('<')?.strip_suffix('>')?.as_bytes();
    digits.chunks(2).map(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()).collect()
}

fn main() -> ExitCode {
    let Some(o) = options() else {
        eprintln!("usage: fontdump FILE.pdf [TEXT | <HEX>] [--page N | --all] [--quiet] [--sheet OUT.pdf]");
        return ExitCode::from(2);
    };
    let doc = match Document::open(std::path::Path::new(&o.file)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{}: {e:?}", o.file);
            return ExitCode::FAILURE;
        }
    };
    let mut sheets = Vec::new();
    if let Some(page) = o.page {
        let info = match doc.page(page) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("page {}: {e:?}", page + 1);
                return ExitCode::FAILURE;
            }
        };
        let fonts = info.resources.as_deref().and_then(|r| doc.key_dict(r, b"Font"));
        for (key, value) in fonts.iter().flat_map(|f| f.iter()) {
            let resolved = doc.resolve(value);
            let Some(dict) = resolved.as_dict() else { continue };
            let label = format!("page {} /{}", page + 1, String::from_utf8_lossy(key.as_bytes()));
            sheets.extend(dump(&doc, dict, &label, &o));
        }
    } else {
        for num in 0..doc.xref_size().min(1 << 20) {
            let object = doc.get(ObjRef { num, generation: 0 });
            let Object::Dict(dict) = &object else { continue };
            let is = |key: &[u8], names: &[&[u8]]| {
                doc.resolve_key(dict, key).as_name().is_some_and(|n| names.contains(&n))
            };
            if is(b"Type", &[b"Font"]) && !is(b"Subtype", &[b"CIDFontType0", b"CIDFontType2"]) {
                sheets.extend(dump(&doc, dict, &format!("object {num}"), &o));
            }
        }
    }
    if let Some(path) = &o.sheet
        && let Err(e) = std::fs::write(path, sheet_pdf(&sheets))
    {
        eprintln!("{path}: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Prints one font; returns the content stream of its sheet when one is wanted.
fn dump(doc: &Document, dict: &Dict, label: &str, o: &Options) -> Option<String> {
    let start = Instant::now();
    let font = Font::load(doc, dict);
    let loaded = start.elapsed();
    let two_bytes = matches!(doc.resolve_key(dict, b"Subtype"), Object::Name(n) if n.as_bytes() == b"Type0");
    let text = o.text.clone().unwrap_or_else(|| {
        (0..=255u8).flat_map(|c| if two_bytes { vec![0, c] } else { vec![c] }).collect()
    });
    let mut glyphs = Vec::new();
    font.decode(&text, &mut glyphs);
    let drawn = glyphs.iter().filter(|g| font.outline(g.glyph).is_some()).count();
    println!("{label}: {font:?} load {loaded:.1?}, {} characters, {drawn} with outline", glyphs.len());
    if let Some(t) = font.type3() {
        println!("  matrix {:?} bbox {:?} resources {}", t.matrix, t.bbox, t.resources.is_some());
    }
    if !o.quiet {
        for g in &glyphs {
            line(doc, &font, g, o.text.is_some());
        }
    }
    o.sheet.as_ref().map(|_| sheet(&font, &glyphs))
}

fn line(doc: &Document, font: &Font, g: &Glyph, always: bool) {
    let outline = font.outline(g.glyph);
    if !always && g.glyph == NO_GLYPH && g.advance == 0.0 {
        return;
    }
    let mut s = format!("  {:04x}", g.code);
    if g.glyph == NO_GLYPH {
        s.push_str("  no glyph");
    } else {
        let _ = write!(s, "  glyph {}:{}", g.glyph >> 24, g.glyph & 0xff_ffff);
    }
    if let Some(name) = font.glyph_name(g.glyph) {
        let _ = write!(s, " {name}");
    }
    let _ = write!(s, "  advance {:.4}", g.advance);
    if g.x_scale != 1.0 {
        let _ = write!(s, "  x_scale {:.3}", g.x_scale);
    }
    if font.vertical() {
        let _ = write!(s, "  v_advance {:.3} v_origin {:.3?}", g.v_advance, g.v_origin);
    }
    if g.is_space {
        s.push_str("  space");
    }
    if let Some(p) = outline {
        let b = p.bounds();
        let _ = write!(s, "  box {:.3} {:.3} {:.3} {:.3}  {} segments", b.x0, b.y0, b.x1, b.y1, p.verbs.len());
    }
    if let Some(stream) = font.type3().and_then(|t| t.char_proc(g.code)) {
        let _ = write!(s, "  procedure of {} bytes", doc.stream_bytes(&stream).len());
    }
    println!("{s}");
}

const CELL: f64 = 36.0;

fn sheet(font: &Font, glyphs: &[Glyph]) -> String {
    let mut s = String::from("0.8 G 0.3 w\n");
    for (i, g) in glyphs.iter().take(256).enumerate() {
        let x = 10.0 + (i % 16) as f64 * CELL;
        let y = 10.0 + (15 - i / 16) as f64 * CELL;
        let _ = writeln!(s, "{x} {y} {CELL} {CELL} re S");
        let Some(p) = font.outline(g.glyph) else { continue };
        let _ = writeln!(s, "q {} 0 0 24 {} {} cm", 24.0 * g.x_scale, x + 5.0, y + 9.0);
        path_ops(&p, &mut s);
        s.push_str("f Q\n");
    }
    s
}

fn path_ops(p: &Path, s: &mut String) {
    let mut pts = p.pts.iter().copied();
    let mut at = (0.0, 0.0);
    let mut next = |at: &mut (f64, f64)| {
        if let Some(q) = pts.next() {
            *at = (q.x, q.y);
        }
        *at
    };
    for v in &p.verbs {
        let _ = match v {
            Verb::Move => {
                let (x, y) = next(&mut at);
                writeln!(s, "{x:.5} {y:.5} m")
            }
            Verb::Line => {
                let (x, y) = next(&mut at);
                writeln!(s, "{x:.5} {y:.5} l")
            }
            Verb::Quad => {
                let (x0, y0) = at;
                let (cx, cy) = next(&mut at);
                let (x, y) = next(&mut at);
                let third = |a: f64, c: f64| a + (c - a) * 2.0 / 3.0;
                let (ax, ay, bx, by) = (third(x0, cx), third(y0, cy), third(x, cx), third(y, cy));
                writeln!(s, "{ax:.5} {ay:.5} {bx:.5} {by:.5} {x:.5} {y:.5} c")
            }
            Verb::Cubic => {
                let (ax, ay) = next(&mut at);
                let (bx, by) = next(&mut at);
                let (x, y) = next(&mut at);
                writeln!(s, "{ax:.5} {ay:.5} {bx:.5} {by:.5} {x:.5} {y:.5} c")
            }
            Verb::Close => writeln!(s, "h"),
        };
    }
}

fn sheet_pdf(pages: &[String]) -> Vec<u8> {
    let size = 20.0 + 16.0 * CELL;
    let kids: String = (0..pages.len()).map(|i| format!("{} 0 R ", 3 + 2 * i)).collect();
    let mut objects = vec![
        "<</Type/Catalog/Pages 2 0 R>>".to_string(),
        format!("<</Type/Pages/Kids[{kids}]/Count {}/MediaBox[0 0 {size} {size}]>>", pages.len()),
    ];
    for (i, p) in pages.iter().enumerate() {
        objects.push(format!("<</Type/Page/Parent 2 0 R/Resources<<>>/Contents {} 0 R>>", 4 + 2 * i));
        objects.push(format!("<</Length {}>>\nstream\n{p}\nendstream", p.len() + 1));
    }
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(out.len());
        let _ = write!(out, "{} 0 obj\n{o}\nendobj\n", i + 1);
    }
    let xref = out.len();
    let _ = write!(out, "xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for o in offsets {
        let _ = writeln!(out, "{o:010} 00000 n ");
    }
    let _ = write!(out, "trailer\n<</Root 1 0 R/Size {}>>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1);
    out.into_bytes()
}
