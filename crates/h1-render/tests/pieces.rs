//! Large content, decoded, read and run by several threads, against the same content read in order:
//! however it is packed, and whether the page holds it or a form that the page draws.

use std::fmt::Write;

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

/// Xorshift: the same content every time.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 11) % n
    }

    fn f(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.below(1 << 30) as f64 / (1u64 << 30) as f64
    }

    /// A number written in one of the ways there are.
    fn num(&mut self, v: f64) -> String {
        match self.below(12) {
            0 => format!("{v:.0}"),
            1 => format!("{v:.1}"),
            2 => format!("{v:+.3}"),
            3 => format!("{v:.9}"),
            4 => format!("{v:.2}000"),
            5 if v.abs() < 1.0 => format!("{v:.3}").replacen("0.", ".", 1),
            6 => format!("{v:.0}."),
            _ => format!("{v:.3}"),
        }
    }

    fn sep(&mut self) -> &'static str {
        [" ", " ", " ", " ", " ", " ", "\n", "\r\n", "  ", "\t", " %(remark)[BI\n"][self.below(11) as usize]
    }

    /// `op` with these operands.
    fn op(&mut self, out: &mut String, operands: &[f64], op: &str) {
        for &v in operands {
            *out += &self.num(v);
            *out += self.sep();
        }
        *out += op;
        *out += self.sep();
    }
}

/// `m l l l l l h`, `re`, and now and then something else, stroked as one.
fn lines(r: &mut Rng, out: &mut String, n: usize) {
    let s = r.f(0.5, 6.0);
    let w = r.f(0.0, 0.05);
    r.op(out, &[w], "w");
    for _ in 0..n {
        let (x, y) = (r.f(-20.0, 610.0), r.f(-20.0, 610.0));
        match r.below(8) {
            0 => {
                r.op(out, &[x, y], "m");
                r.op(out, &[x + s, y], "l");
                r.op(out, &[x + s, y + s], "l");
                *out += "h ";
            }
            1 => {
                r.op(out, &[x, y], "m");
                r.op(out, &[x + s, y, x + s, y + s, x, y + s], "c");
            }
            _ => r.op(out, &[x, y, s, s * 0.7], "re"),
        }
    }
    *out += "S\n";
}

/// Outlines most of which are smaller than a pixel.
fn specks(r: &mut Rng, out: &mut String, n: usize) {
    for _ in 0..n {
        let s = if r.below(40) == 0 { r.f(1.0, 30.0) } else { r.f(0.01, 0.8) };
        let (x, y) = (r.f(0.0, 600.0), r.f(0.0, 600.0));
        if r.below(3) > 0 {
            let c = [r.f(0.0, 1.0), r.f(0.0, 1.0), r.f(0.0, 1.0)];
            r.op(out, &c, "rg");
        }
        r.op(out, &[x, y], "m");
        for _ in 0..1 + r.below(5) {
            let a: Vec<f64> = (0..6).map(|i| if i % 2 == 0 { x } else { y } + r.f(-s, s)).collect();
            match r.below(6) {
                0 => r.op(out, &a, "c"),
                1 => r.op(out, &a[..4], "v"),
                2 => r.op(out, &a[..4], "y"),
                _ => r.op(out, &a[..2], "l"),
            }
        }
        if r.below(2) == 0 {
            *out += "h ";
        }
        *out += ["f ", "f ", "f ", "f* ", "F ", "b ", "B* "][r.below(7) as usize];
    }
}

/// Areas filled with rows of dots and small squares that overlap, some under a clip.
fn dots(r: &mut Rng, out: &mut String, n: usize) {
    let w = r.f(0.2, 1.8);
    *out += "q 1 J ";
    r.op(out, &[w], "w");
    let (x0, y0) = (r.f(0.0, 500.0), r.f(0.0, 500.0));
    if r.below(2) == 0 {
        let clip = [x0 + r.f(0.0, 20.0), y0 + r.f(0.0, 20.0), r.f(20.0, 80.0), r.f(20.0, 80.0)];
        r.op(out, &clip, "re");
        *out += "W n ";
    }
    for _ in 0..1 + n / 100 {
        if r.below(20) == 0 {
            let c = [r.f(0.0, 1.0), r.f(0.0, 1.0), r.f(0.0, 1.0)];
            r.op(out, &c, "rg");
            r.op(out, &c, "RG");
        }
        if r.below(60) == 0 {
            let bar = [x0 + r.f(0.0, 90.0), y0, r.f(0.5, 9.0), 90.0];
            r.op(out, &bar, "re");
            *out += "f ";
        }
        let y = y0 + (r.below(500) as f64) * 0.2;
        let kind = r.below(3);
        for i in 0..100 {
            let x = x0 + i as f64;
            match kind {
                0 => {
                    r.op(out, &[x, y, w * 0.8, w * 0.8], "re");
                    *out += "f ";
                    continue;
                }
                1 => write!(out, "{x} {y} m {x} {y} l ").unwrap(),
                _ => write!(out, "{x} {y} m {} {y} l ", x + 0.02).unwrap(),
            }
            r.op(out, &[], "S");
        }
    }
    *out += "Q ";
}

fn words(r: &mut Rng, out: &mut String, n: usize) {
    let string = |r: &mut Rng| -> String {
        let most = if r.below(30) == 0 { 90 } else { 14 };
        let len = r.below(most);
        if r.below(6) == 0 {
            return format!("<{}>", (0..len).map(|_| format!("{:02x}", 32 + r.below(90))).collect::<String>());
        }
        let mut s = String::from("(");
        for _ in 0..len {
            match r.below(40) {
                0 => s += "\\(",
                1 => s += "\\101",
                2 => s += "(in)",
                3 => s += "\\\\",
                _ => s.push((b'A' + r.below(26) as u8 + if r.below(4) == 0 { 0 } else { 32 }) as char),
            }
        }
        s + ")"
    };
    let mut inside = false;
    for _ in 0..n {
        if !inside || r.below(5) == 0 {
            if inside {
                *out += "ET\n";
            }
            *out += "BT ";
            inside = true;
        }
        if r.below(3) == 0 {
            let size = if r.below(20) == 0 { r.f(5.0, 40.0) } else { r.f(0.3, 3.0) };
            *out += ["/F1", "/bQWUV", "/F1", "/a#20long#20name"][r.below(4) as usize];
            *out += " ";
            r.op(out, &[size], "Tf");
        }
        let (x, y) = (r.f(0.0, 600.0), r.f(0.0, 600.0));
        match r.below(4) {
            0 => r.op(out, &[x / 9.0 - 30.0, y / 9.0 - 30.0], "Td"),
            1 => {
                let a = r.f(-1.0, 1.0);
                r.op(out, &[1.0, a, -a, 1.0, x, y], "Tm")
            }
            _ => r.op(out, &[1.0, 0.0, 0.0, 1.0, x, y], "Tm"),
        }
        match r.below(20) {
            0 => r.op(out, &[60.0], "Tz"),
            1 => r.op(out, &[100.0], "Tz"),
            2 => r.op(out, &[0.2], "Tc"),
            3 => r.op(out, &[0.0], "Tc"),
            4 => r.op(out, &[1.5], "TL"),
            5 => *out += "T* ",
            6 => *out += "1 Tr ",
            7..=14 => *out += "0 Tr ",
            _ => {}
        }
        if r.below(2) == 0 {
            *out += &string(r);
            *out += " Tj\n";
        } else {
            *out += "[";
            for _ in 0..r.below(6) {
                *out += &string(r);
                if r.below(2) == 0 {
                    let v = r.f(-300.0, 300.0);
                    write!(out, "{v:.0}").unwrap();
                }
            }
            *out += "]TJ\n";
        }
    }
    *out += "ET 0 Tr 100 Tz 0 Tc\n";
}

fn states(r: &mut Rng, out: &mut String, n: usize) {
    let mut open = 0;
    for _ in 0..n {
        match r.below(14) {
            0 if open < 20 => {
                *out += "q ";
                open += 1;
            }
            1 if open > 0 => {
                *out += "Q ";
                open -= 1;
            }
            2 if open > 0 => {
                let a = [r.f(0.7, 1.3), r.f(-0.2, 0.2), r.f(-0.2, 0.2), r.f(0.7, 1.3), r.f(-20.0, 20.0), r.f(-20.0, 20.0)];
                r.op(out, &a, "cm");
            }
            3 if open > 0 => {
                let a = [r.f(0.0, 300.0), r.f(0.0, 300.0), r.f(100.0, 500.0), r.f(100.0, 500.0)];
                r.op(out, &a, "re");
                *out += "W n ";
            }
            4 => *out += ["/G1 gs ", "/G2 gs ", "/Nothing gs "][r.below(3) as usize],
            5 => *out += ["[3 1 2] 0 d ", "[] 0 d ", "1 J ", "0 J ", "2 j "][r.below(5) as usize],
            6 => {
                let v = r.f(0.0, 4.0);
                r.op(out, &[v], "w")
            }
            7 => {
                let c = [r.f(0.0, 1.0), r.f(0.0, 1.0), r.f(0.0, 1.0)];
                r.op(out, &c, "RG")
            }
            8 => *out += ["/DeviceCMYK cs .1 .5 0 .2 sc ", "0.4 g ", "/CS1 cs 0.7 scn ", "1 0 0 0 k "][r.below(4) as usize],
            9 => *out += "/Tag <</A (x) /B [1 2 /C]>> BDC EMC ",
            10 => *out += "1 2 3 unknown 5 ",
            _ => {
                let (x, y) = (r.f(0.0, 600.0), r.f(0.0, 600.0));
                let a = [r.f(0.0, 600.0), r.f(0.0, 600.0)];
                r.op(out, &[x, y], "m");
                r.op(out, &a, "l");
                if r.below(2) == 0 {
                    *out += "S\n";
                } else {
                    r.op(out, &[x + 9.0, y - 30.0], "l");
                    *out += "f\n";
                }
            }
        }
    }
    *out += &"Q ".repeat(open);
    *out += "\n/G1 gs [] 0 d 0 J 0 j 0 0 0 rg 0 0 0 RG\n";
}

/// Some of the above under a clip of one shape.
fn clipped(r: &mut Rng, out: &mut String, n: usize) {
    *out += "q ";
    let (x, y, s) = (r.f(0.0, 400.0), r.f(0.0, 400.0), r.f(60.0, 500.0));
    match r.below(3) {
        0 => {
            r.op(out, &[x, y], "m");
            let (a, b) = (r.f(0.0, s), r.f(0.0, s));
            r.op(out, &[x + s, y + a], "l");
            r.op(out, &[x + b, y + s], "l");
            *out += "h W n ";
        }
        // With a hole in it.
        1 => {
            r.op(out, &[x, y], "m");
            r.op(out, &[x + s, y, x + s, y + s, x, y + s], "c");
            r.op(out, &[x + s * 0.2, y + s * 0.3, s * 0.3, s * 0.3], "re");
            *out += "h W* n ";
        }
        // Of four sides, none of them between two rows or two columns of pixels.
        _ => {
            r.op(out, &[x + 0.37, y + 0.61, s * 0.713, s * 0.531], "re");
            *out += "W n ";
        }
    }
    let kinds: [Kind; 4] = [lines, specks, words, dots];
    kinds[r.below(4) as usize](r, out, n);
    *out += "Q\n";
}

/// `data` as a zlib stream of blocks that are stored as they are.
fn stored(data: &[u8]) -> Vec<u8> {
    let mut z = vec![0x78, 1];
    let n = data.len().div_ceil(65535);
    for (i, b) in data.chunks(65535).enumerate() {
        z.push((i + 1 == n) as u8);
        z.extend((b.len() as u16).to_le_bytes());
        z.extend((!(b.len() as u16)).to_le_bytes());
        z.extend(b);
    }
    z.extend([0; 4]);
    z
}

/// How a stream is packed.
#[derive(Clone, Copy, PartialEq)]
enum Pack {
    Plain,
    Deflated,
    /// Deflated, and that in hexadecimal.
    Hex,
}

/// Where the content is, and who reads it.
#[derive(Clone, Copy, PartialEq)]
enum Read {
    /// One thread, in order: what the others are held against.
    InOrder,
    Beside,
    /// The same, and all of it is in one form that the page draws.
    Form,
    /// In that form, and read in order.
    FormInOrder,
}

/// In order and as it is, or in pieces and deflated.
fn draw(contents: &[&str], pieces: bool, side: u32) -> Vec<u8> {
    if pieces { picture(contents, |_| Pack::Deflated, Read::Beside, side) } else { picture(contents, |_| Pack::Plain, Read::InOrder, side) }
}

/// Draws a page of these streams, deflated those that `pieces` says.
fn draw_with(contents: &[&str], pieces: impl Fn(usize) -> bool, side: u32) -> Vec<u8> {
    picture(contents, |i| if pieces(i) { Pack::Deflated } else { Pack::Plain }, Read::Beside, side)
}

const RESOURCES: &str = "/Font<</F1 5 0 R/bQWUV 6 0 R/a#20long#20name 5 0 R>>/ColorSpace<</CS1 7 0 R>>\
                         /ExtGState<</G1<</ca 1/CA 1/BM/Normal>>/G2<</ca .5/CA .6/BM/Multiply>>\
                         /Gm<</SMask<</S/Luminosity/G 8 0 R>>>>/Gd<</SMask<</S/Luminosity/G 8 0 R>>/BM/Darken>>>>";

/// A soft mask: darker around, lighter in the middle, with a bar across.
const MASK: &str = "8 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 600 600]/Group<</S/Transparency/CS/DeviceGray>>/Length 70>>stream
.3 g 0 0 600 600 re f 1 g 100 100 400 400 re f .6 g 250 0 100 600 re f
endstream endobj
";

fn stream(pdf: &mut Vec<u8>, n: usize, dict: &str, data: &[u8], pack: Pack) {
    let (bytes, filter) = match pack {
        Pack::Plain => (data.to_vec(), ""),
        Pack::Deflated => (stored(data), "/Filter/FlateDecode"),
        Pack::Hex => {
            let mut hex = String::new();
            for (i, b) in stored(data).iter().enumerate() {
                write!(hex, "{b:02x}{}", if i % 40 == 39 { "\n" } else { "" }).unwrap();
            }
            hex.push('>');
            (hex.into_bytes(), "/Filter[/ASCIIHexDecode/FlateDecode]")
        }
    };
    pdf.extend(format!("{n} 0 obj<<{dict}{filter}/Length {}>>stream\n", bytes.len()).bytes());
    pdf.extend(bytes);
    pdf.extend(b"\nendstream endobj\n");
}

/// Draws a page of these streams, each packed as `pack` says.
fn picture(contents: &[&str], pack: impl Fn(usize) -> Pack, read: Read, side: u32) -> Vec<u8> {
    let pdf = page_of(contents, pack, read);
    let mut renderer = Renderer::new(Document::from_bytes(pdf).unwrap());
    renderer.fine = Fine::Never;
    renderer.in_order = matches!(read, Read::InOrder | Read::FormInOrder);
    let r = renderer.render(0, side, None).unwrap();
    assert!(!r.partial);
    r.rgb
}

/// A file of one page with these streams, each packed as `pack` says.
fn page_of(contents: &[&str], pack: impl Fn(usize) -> Pack, read: Read) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj
6 0 obj<</Type/Font/Subtype/Type1/BaseFont/Times-Italic/Encoding/WinAnsiEncoding>>endobj
7 0 obj[/CalGray<</WhitePoint[0.95 1 1.09]/Gamma 1.8>>]endobj
"
    .to_vec();
    pdf.extend(MASK.bytes());
    let mut refs = String::new();
    let mut forms = "";
    if matches!(read, Read::Form | Read::FormInOrder) {
        // What the streams of a page hold, each followed by a line feed.
        let all = contents.iter().flat_map(|c| [c, "\n"]).collect::<String>();
        let dict = format!("/Type/XObject/Subtype/Form/BBox[0 0 600 600]/Resources<<{RESOURCES}>>");
        stream(&mut pdf, 10, &dict, all.as_bytes(), pack(0));
        stream(&mut pdf, 11, "", b"/Fm Do", Pack::Plain);
        refs += "11 0 R";
        forms = "/XObject<</Fm 10 0 R>>";
    } else {
        for (i, c) in contents.iter().enumerate() {
            let n = 10 + i;
            write!(refs, "{n} 0 R ").unwrap();
            stream(&mut pdf, n, "", c.as_bytes(), pack(i));
        }
    }
    pdf.extend(
        format!(
            "3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 600 600]/Contents[{refs}]/Resources<<{RESOURCES}{forms}>>>>endobj
trailer<</Root 1 0 R>>\n%%EOF"
        )
        .bytes(),
    );
    pdf
}

/// Whether two pictures are the same but for the last bit of the sums.
fn alike(what: &str, a: &[u8], b: &[u8], side: u32) {
    let (mut most, mut n, mut first) = (0, 0, None);
    for (i, (a, b)) in a.iter().zip(b).enumerate() {
        let d = a.abs_diff(*b);
        if d > 0 {
            n += 1;
            most = most.max(d);
            first = first.or((d > 1).then_some((i / 3 % side as usize, i / 3 / side as usize)));
        }
    }
    let ink = a.iter().filter(|&&v| v != 255).count();
    assert!(ink > a.len() / 50, "{what}: {ink}");
    assert!(most <= 1 && n * 100 <= a.len(), "{what} at {side}: {n} of {} differ, by {most}, first at {first:?}", a.len());
}

/// The same picture in order and in pieces, however the content is packed.
fn same(what: &str, contents: &[&str], side: u32) {
    let a = picture(contents, |_| Pack::Plain, Read::InOrder, side);
    alike(&format!("{what}, deflated"), &a, &picture(contents, |_| Pack::Deflated, Read::Beside, side), side);
    alike(&format!("{what}, as it is"), &a, &picture(contents, |_| Pack::Plain, Read::Beside, side), side);
}

type Kind = fn(&mut Rng, &mut String, usize);

/// At least `len` bytes of stretches of these kinds.
fn content(seed: u64, len: usize, kinds: &[(Kind, usize)]) -> String {
    content_cut(seed, len, kinds).0
}

/// The same, and where each stretch ends: between two of them one stream may end and another begin.
fn content_cut(seed: u64, len: usize, kinds: &[(Kind, usize)]) -> (String, Vec<usize>) {
    let mut r = Rng(seed | 1);
    let mut out = String::with_capacity(len + 65536);
    let mut ends = Vec::new();
    while out.len() < len {
        let (kind, n) = kinds[r.below(kinds.len() as u64) as usize];
        let n = 1 + r.below(n as u64) as usize;
        kind(&mut r, &mut out, n);
        out += "\n";
        ends.push(out.len());
    }
    (out, ends)
}

#[test]
fn one_kind_at_a_time() {
    let kinds: [(&str, Kind, usize); 6] = [
        ("lines", lines, 150_000),
        ("specks", specks, 60_000),
        ("words", words, 30_000),
        ("states", states, 4000),
        ("dots", dots, 60_000),
        ("clipped", clipped, 20_000),
    ];
    for (i, (name, kind, n)) in kinds.into_iter().enumerate() {
        let c = content(1000 + i as u64, 9 << 20, &[(kind, n)]);
        same(name, &[&c], if i % 2 == 0 { 150 } else { 420 });
    }
}

#[test]
fn all_kinds_together() {
    let kinds: [(Kind, usize); 6] = [(lines, 20_000), (specks, 8000), (words, 5000), (states, 500), (dots, 8000), (clipped, 3000)];
    for seed in 1..=3 {
        let c = content(seed, 6 << 20, &kinds);
        // Small streams before, between and after the big ones; the cuts leave operands without operator.
        let small = content(seed + 50, 1 << 18, &kinds);
        let space = |from: usize| from + small[from..].find(' ').unwrap();
        let (i, j) = (space(small.len() / 3), space(small.len() / 2));
        same("all", &[&small[..i], &small[i..j], &small[j..], &c, &small, &c[..5 << 20], "\n"], 100 + 170 * seed as u32);
    }
}

/// Remarks and a state operator now and then: as many bytes as it takes to be read in pieces.
fn filler() -> String {
    format!("%{}\n0 w ", "x".repeat(98)).repeat(42 << 10)
}

#[test]
fn the_last_speck_of_a_long_path() {
    // Four parts of a path, to the operator, and a speck after them, filled all at once.
    let mut c = "n ".repeat(70) + "0 Tr ";
    for i in 0..4 * 4096 {
        write!(c, "{} {} 3 3 re ", 20 + i % 128 * 4, 20 + i / 128 * 4).unwrap();
    }
    c += "300 590 m 300.5 590 l 300 590.5 l f\n";
    same("speck", &[&(c + &filler())], 300);
}

#[test]
fn what_is_dropped_is_not_waited_for() {
    // A stream read whole before a big one. The first stretch run on its own turns out to need the text
    // position from before it: all that waits for a thread is dropped, and the page is run in order.
    let lines = "10 10 m 500 400 l S ".repeat(1500);
    let mut c = format!("BT ET {lines} 5 5 Td {lines}");
    c += &filler().repeat(3);
    let (told, hears) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let filler = filler();
        let contents = [&c[..], &c[..], &filler[..]];
        let _ = told.send((draw(&contents, false, 100), draw_with(&contents, |i| i == 2, 100)));
    });
    let (a, b) = hears.recv_timeout(std::time::Duration::from_secs(120)).expect("it never ends");
    assert!(a == b);
}

#[test]
fn small_streams_after_operands_without_end() {
    // Each of the small streams may bring the operator that a megabyte of numbers waits for.
    let big = filler() + "10 10 80 80 re f " + &"1 ".repeat(500_000);
    let mut contents = vec!["1 "; 3000];
    contents[0] = &big;
    contents.push("40 40 30 30 re 1 0 0 rg f\n");
    let from = std::time::Instant::now();
    let a = draw_with(&contents, |i| i == 0, 100);
    assert!(from.elapsed().as_secs() < 20, "{:?}", from.elapsed());
    assert!(a == draw(&contents, false, 100));
}

/// Paths so long that they are only noted until something paints them, each ending in an outline
/// smaller than a pixel: that one does not go without the rest.
#[test]
fn a_tiny_outline_ends_a_long_path() {
    let mut c = String::new();
    for k in 0..12 {
        let (x, y) = (k % 4 * 150, k / 4 * 150);
        write!(c, "{} 0 {} rg {x} {y} 140 140 re ", k % 3, (k + 1) % 2).unwrap();
        for _ in 0..50 + k {
            write!(c, "{x} {y} m ").unwrap();
            c += &format!("{} {y} l ", x + 9).repeat(2100);
        }
        write!(c, "{} {y} m {}.3 {y} l {}.3 {y}.3 l h f ", x + 145, x + 145, x + 145).unwrap();
    }
    let rgb = draw(&[&c], true, 60);
    for k in 0..12 {
        let at = ((59 - (k / 4 * 15 + 7)) * 60 + k % 4 * 15 + 7) * 3;
        assert_eq!(rgb[at..at + 3], [(k % 3).min(1) as u8 * 255, 0, ((k + 1) % 2) as u8 * 255], "path {k}");
    }
}

/// Megabytes of content in streams of a few kilobytes each, as some writers leave it: none of them
/// is much, all of them are.
#[test]
fn thousands_of_short_streams() {
    let kinds: [(Kind, usize); 6] = [(lines, 60), (specks, 40), (words, 20), (states, 30), (dots, 40), (clipped, 12)];
    for seed in 1..=2 {
        let (c, ends) = content_cut(seed + 20, 5 << 20, &kinds);
        let mut contents = Vec::new();
        let mut from = 0;
        for &e in &ends {
            if e - from >= 2000 {
                contents.push(&c[from..e]);
                from = e;
            }
        }
        contents.push(&c[from..]);
        assert!(contents.len() > 1000, "{}", contents.len());
        let side = 130 + 150 * seed as u32;
        let a = picture(&contents, |_| Pack::Plain, Read::InOrder, side);
        alike("short, deflated", &a, &picture(&contents, |_| Pack::Deflated, Read::Beside, side), side);
        alike("short, as they are", &a, &picture(&contents, |_| Pack::Plain, Read::Beside, side), side);
        alike("short, each its way", &a, &picture(&contents, |i| [Pack::Plain, Pack::Deflated, Pack::Hex][i % 3], Read::Beside, side), side);
    }
}

/// A filter before the one that deflates: undone by one thread, and the rest as ever.
#[test]
fn deflated_and_then_some() {
    let kinds: [(Kind, usize); 6] = [(lines, 20_000), (specks, 8000), (words, 5000), (states, 500), (dots, 8000), (clipped, 3000)];
    let c = content(77, 5 << 20, &kinds);
    let small = content(78, 1 << 16, &kinds);
    let contents = [&small[..], &c[..], &small[..]];
    let a = picture(&contents, |_| Pack::Plain, Read::InOrder, 310);
    alike("hex", &a, &picture(&contents, |_| Pack::Hex, Read::Beside, 310), 310);
}

/// The content of a page inside a form that the page draws: the same picture, read the same way.
#[test]
fn content_in_a_form() {
    let kinds: [(Kind, usize); 6] = [(lines, 20_000), (specks, 8000), (words, 5000), (states, 500), (dots, 8000), (clipped, 3000)];
    for (seed, pack) in [(1, Pack::Deflated), (2, Pack::Plain), (3, Pack::Hex)] {
        let c = content(seed + 30, 6 << 20, &kinds);
        let side = 120 + 140 * seed as u32;
        let a = picture(&[&c], |_| Pack::Plain, Read::InOrder, side);
        alike("form, in order", &a, &picture(&[&c], |_| pack, Read::FormInOrder, side), side);
        alike("form", &a, &picture(&[&c], |_| pack, Read::Form, side), side);
    }
}

/// A page that draws forms with much in them, in the ways a page may: `page` is its content and
/// `forms` those it may name, `/Fa`, `/Fb`… with what goes in their dictionaries.
fn scene(page: &str, forms: &[(&str, &str, Pack)], in_order: bool, side: u32) -> Vec<u8> {
    scene_on("", page, forms, in_order, side)
}

/// The same, with `sheet` in the dictionary of the page.
fn scene_on(sheet: &str, page: &str, forms: &[(&str, &str, Pack)], in_order: bool, side: u32) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj
6 0 obj<</Type/Font/Subtype/Type1/BaseFont/Times-Italic/Encoding/WinAnsiEncoding>>endobj
7 0 obj[/CalGray<</WhitePoint[0.95 1 1.09]/Gamma 1.8>>]endobj
"
    .to_vec();
    pdf.extend(MASK.bytes());
    let names: String = (0..forms.len()).map(|i| format!("/F{} {} 0 R", (b'a' + i as u8) as char, 20 + i)).collect();
    let resources = format!("{RESOURCES}/XObject<<{names}>>");
    for (i, (dict, content, pack)) in forms.iter().enumerate() {
        let dict = format!("/Type/XObject/Subtype/Form/BBox[0 0 600 600]/Resources<<{resources}>>{dict}");
        stream(&mut pdf, 20 + i, &dict, content.as_bytes(), *pack);
    }
    stream(&mut pdf, 10, "", page.as_bytes(), Pack::Plain);
    pdf.extend(format!("3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 600 600]/Contents 10 0 R/Resources<<{resources}>>{sheet}>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF").bytes());
    let mut renderer = Renderer::new(Document::from_bytes(pdf).unwrap());
    renderer.fine = Fine::Never;
    renderer.in_order = in_order;
    let r = renderer.render(0, side, None).unwrap();
    assert!(!r.partial);
    r.rgb
}

/// What a form does to the graphics state stays in it, and what it is drawn in is not its own to
/// restore, whoever runs its content; nor does a form draw itself.
#[test]
fn a_form_keeps_to_itself() {
    let kinds: [(Kind, usize); 6] = [(lines, 9000), (specks, 4000), (words, 2000), (states, 300), (dots, 4000), (clipped, 1500)];
    let body = content(41, 5 << 20, &kinds);
    // More `Q` than `q`, a colour, a clip and a state left open, itself, and a small form among it all.
    let cut = body[..body.len() / 2].rfind("\n").unwrap();
    let heavy = format!(
        "Q Q Q 0 0.5 0 rg 3 w {} /Fa Do /Fb Do Q Q {} q 1 0 0 rg 0 0 1 RG 7 w 100 100 300 300 re W n q /G2 gs 0.9 0 0 0.9 5 5 cm\n",
        &body[..cut],
        &body[cut..]
    );
    let small = "q 0.2 0.4 0.9 rg 40 500 80 60 re f Q Q Q 1 0 1 rg 130 500 30 60 re f";
    let other = content(42, 5 << 20, &kinds);
    // The page draws it as it is, smaller, as one thing that lets what is under it show, and from
    // inside a small form; what it paints after each is painted as if the form had not been.
    let page = "q 0 0 1 rg 0 1 0 RG 5 w /Fa Do 20 20 60 60 re B Q \
                q 0.4 0 0 0.4 330 20 cm /Fa Do 0 0 80 80 re f Q \
                q /G2 gs 0.5 0 0 0.5 0 300 cm /Fc Do Q \
                q 0.3 0 0 0.3 400 400 cm /Fd Do Q 300 300 40 40 re f";
    let forms = |pack: Pack, group: Pack| {
        [
            ("", &heavy[..], pack),
            ("", small, Pack::Plain),
            ("/Group<</S/Transparency>>", &other[..], group),
            ("", "0 1 1 rg /Fa Do 10 10 90 90 re f", Pack::Plain),
        ]
    };
    for side in [140, 333] {
        let a = scene(page, &forms(Pack::Plain, Pack::Plain), true, side);
        alike("forms, deflated", &a, &scene(page, &forms(Pack::Deflated, Pack::Hex), false, side), side);
        alike("forms, as they are", &a, &scene(page, &forms(Pack::Plain, Pack::Deflated), false, side), side);
    }
}

/// Content read in pieces where paint is not just laid on the page: in the group of the page and in
/// groups of every kind, with a blend mode, under a soft mask. The same picture as in order.
#[test]
fn in_groups_and_under_masks() {
    let kinds: [(Kind, usize); 6] = [(lines, 9000), (specks, 4000), (words, 2000), (states, 300), (dots, 4000), (clipped, 1500)];
    let body = content(51, 5 << 20, &kinds);
    let back = "0.9 0.8 0.5 rg 0 0 600 600 re f 0.2 0.5 0.7 rg 150 0 200 600 re f ";
    let sheet = "/Group<</S/Transparency/CS/DeviceRGB>>";
    let veiled = |gs: &str| format!("{back}/{gs} gs {body}");
    // The page that holds the content, with what is in its dictionary; or the form that does, with
    // what is in its own, and what the page paints it with.
    let cases: [(&str, &str, String, &str); 9] = [
        ("the group of the page", sheet, format!("{back}{body}"), ""),
        ("a soft mask", "", veiled("Gm"), ""),
        ("a soft mask and a blend mode, in the group of the page", sheet, veiled("Gd"), ""),
        ("a form in the group of the page", sheet, format!("{back}/Fa Do"), ""),
        ("a group apart", "", format!("{back}/Fa Do"), "/Group<</S/Transparency/I true>>"),
        ("a knockout group", "", format!("{back}/Fa Do"), "/Group<</S/Transparency/K true>>"),
        ("a knockout group apart, in the group of the page", sheet, format!("{back}/Fa Do"), "/Group<</S/Transparency/I true/K true>>"),
        ("a group that lets through", "", format!("{back}/G2 gs /Fa Do"), "/Group<</S/Transparency>>"),
        ("a form under a soft mask", "", format!("{back}/Gd gs /Fa Do"), ""),
    ];
    for (i, (what, sheet, page, dict)) in cases.iter().enumerate() {
        let side = 150 + 37 * i as u32;
        let forms = |pack: Pack| [(*dict, &body[..], pack)];
        let a = scene_on(sheet, page, &forms(Pack::Plain), true, side);
        alike(what, &a, &scene_on(sheet, page, &forms(Pack::Deflated), false, side), side);
    }
}

/// Where the tape of a unit ends is nowhere in the picture. Runs of plain paint over each other
/// are told from what is next to them and laid another way, to the last bit the same but for the
/// borders that two shapes share, which are looked for among those laid together: a run cut where a
/// unit ends lost the ones across the cut, and thin lines that cross left pixels a quarter off.
#[test]
fn where_a_unit_ends() {
    let kinds: [(Kind, usize); 6] = [(lines, 20_000), (specks, 8000), (words, 5000), (states, 500), (dots, 8000), (clipped, 3000)];
    let (c, ends) = content_cut(33, 6 << 20, &kinds);
    let part = |i: usize| &c[if i == 0 { 0 } else { ends[i - 1] }..ends[i]];
    // Strokes of thousands of thin lines each, a few to a unit, and enough after them to be read in pieces.
    let text: String = [0, 3, 4, 5, 6, 7, 8].iter().map(|&i| part(i)).chain([&filler()[..]]).collect();
    same("cut", &[&text], 400);
}
