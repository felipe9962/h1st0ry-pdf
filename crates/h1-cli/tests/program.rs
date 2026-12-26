//! The program as it is run: the adapter, which must not change, and the orders for people.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

fn stream(data: &str) -> String {
    format!("<</Length {}>>stream\n{data}\nendstream", data.len())
}

fn sample() -> String {
    let objects = [
        "<</Type/Catalog/Pages 2 0 R>>".to_string(),
        "<</Type/Pages/Kids[3 0 R 4 0 R]/Count 2/Resources<</Font<</F 5 0 R>>>>>>".to_string(),
        "<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 200]/Contents 6 0 R>>".to_string(),
        "<</Type/Page/Parent 2 0 R/MediaBox[0 0 595 842]/Contents 7 0 R>>".to_string(),
        "<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>".to_string(),
        stream("1 0 0 rg 30 20 150 100 re f BT /F 20 Tf 20 150 Td (Uno: ma\\361ana) Tj ET"),
        stream("BT /F 20 Tf 20 750 Td (Dos) Tj ET"),
        "<</Title(Prueba)/Author<FEFF00D1>/CreationDate(D:20240102030405Z)>>".to_string(),
    ];
    let mut pdf = "%PDF-1.6\n".to_string();
    for (i, o) in objects.iter().enumerate() {
        pdf.push_str(&format!("{} 0 obj{o}endobj\n", i + 1));
    }
    pdf + "trailer<</Root 1 0 R/Info 8 0 R>>\n%%EOF"
}

/// A folder of its own for a test.
struct Place(PathBuf);

impl Place {
    fn new(name: &str) -> Place {
        let dir = std::env::temp_dir().join(format!("h1st0ry-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.pdf"), sample()).unwrap();
        Place(dir)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_h1st0ry")).args(args).current_dir(&self.0).stdin(Stdio::null()).output().unwrap()
    }

    fn file(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.0.join(name)).unwrap()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn out(o: &Output) -> &str {
    std::str::from_utf8(&o.stdout).unwrap()
}

/// A line without the time it says things took.
fn timeless(line: &str) -> String {
    match line.split_once("\"s\":") {
        Some((a, b)) => format!("{a}\"s\":T{}", b.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.')),
        None => line.to_string(),
    }
}

#[test]
fn the_adapter_is_the_same() {
    let p = Place::new("adapter");
    for few in [&[][..], &["a.pdf"], &["a.pdf", "100"], &["a.pdf", "100", "x"]] {
        let o = p.run(few);
        assert_eq!(o.status.code(), Some(2));
        assert_eq!(out(&o), "");
        assert_eq!(o.stderr, b"uso: h1st0ry FICHERO.pdf LADO_PX PREFIJO PAGINA [PAGINA...]\n");
    }

    let o = p.run(&["a.pdf", "300", "x", "1", "2"]);
    assert_eq!(o.status.code(), Some(0));
    let lines: Vec<String> = out(&o).lines().map(timeless).collect();
    let motor = format!("{{\"paso\":\"motor\",\"nombre\":\"H1st0ry\",\"version\":\"{}\"}}", env!("CARGO_PKG_VERSION"));
    assert_eq!(
        lines,
        [
            motor.as_str(),
            "{\"paso\":\"abrir\",\"s\":T,\"paginas\":2}",
            "{\"paso\":\"pagina\",\"n\":1,\"s\":T,\"pt\":[300.000,200.000],\"px\":[300,200]}",
            "{\"paso\":\"pagina\",\"n\":2,\"s\":T,\"pt\":[595.000,842.000],\"px\":[212,300]}",
        ]
    );
    let image = p.file("x_p1.ppm");
    assert!(image.starts_with(b"P6\n300 200\n255\n"));
    assert_eq!(image.len(), 15 + 300 * 200 * 3);
    assert_eq!(image[15 + 3 * (300 * 130 + 100)..][..3], [255, 0, 0]);

    let o = p.run(&["a.pdf", "300", "y", "0", "9", "1"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out(&o).contains("{\"paso\":\"pagina\",\"n\":9,\"error\":\"la página no existe\"}\n"));
    assert_eq!(p.file("y_p1.ppm"), image);

    let o = p.run(&["no.pdf", "300", "z", "1"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out(&o).lines().nth(1).unwrap().starts_with("{\"paso\":\"abrir\",\"error\":"));
}

#[test]
fn the_program_says_whose_it_is() {
    let notice = include_str!("../../../NOTICE");
    let whose = notice.lines().nth(1).unwrap();
    assert!(whose.starts_with("Copyright "), "{whose}");
    let p = Place::new("about");
    for word in ["--version", "-V"] {
        let o = p.run(&[word]);
        assert_eq!(o.status.code(), Some(0));
        assert!(o.stderr.is_empty());
        let text = out(&o);
        assert!(text.starts_with(&format!("H1st0ry PDF {}\n{whose}\n", env!("CARGO_PKG_VERSION"))), "{text}");
        assert!(text.contains("https://github.com/felipe9962/h1st0ry-pdf\n") && text.contains("Apache-2.0"), "{text}");
    }
}

#[test]
fn a_document_called_like_an_order() {
    let p = Place::new("names");
    std::fs::copy(p.0.join("a.pdf"), p.0.join("info.pdf")).unwrap();
    let o = p.run(&["info.pdf", "50", "x", "1"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(out(&o).starts_with("{\"paso\":\"motor\""));
    assert_eq!(p.run(&["info", "info.pdf"]).status.code(), Some(0));
}

#[test]
fn info() {
    let p = Place::new("info");
    let o = p.run(&["info", "a.pdf"]);
    assert_eq!(o.status.code(), Some(0));
    for line in [
        "Páginas:           2",
        "Tamaño:            1: 300 × 200 pt (106 × 71 mm)",
        "                   2: 595 × 842 pt (210 × 297 mm, A4)",
        "Versión de PDF:    1.6",
        "Cifrado:           no",
        "Índice:            no",
        "Título:            Prueba",
        "Autor:             Ñ",
        "Creado:            2024-01-02 03:04:05 UTC",
    ] {
        assert!(out(&o).lines().any(|l| l == line), "{line:?} in {}", out(&o));
    }
    let o = p.run(&["info", "no.pdf"]);
    assert_eq!((o.status.code(), out(&o)), (Some(1), ""));
}

#[test]
fn text() {
    let p = Place::new("text");
    assert_eq!(out(&p.run(&["texto", "a.pdf"])), "Uno: mañana\n\x0cDos\n");
    assert_eq!(out(&p.run(&["texto", "a.pdf", "-p", "2"])), "Dos\n");
    let o = p.run(&["texto", "-p", "3", "a.pdf"]);
    assert_eq!((o.status.code(), out(&o)), (Some(1), ""));
}

#[test]
fn images() {
    let p = Place::new("images");
    assert_eq!(p.run(&["a.pdf", "842", "x", "2"]).status.code(), Some(0));
    assert_eq!(p.run(&["dibujar", "a.pdf", "-o", "y.ppm", "-p", "2", "--ppp", "72"]).status.code(), Some(0));
    assert_eq!(p.file("y.ppm"), p.file("x_p2.ppm"));

    let o = p.run(&["dibujar", "a.pdf", "-o", "z.png", "--ancho", "450"]);
    assert_eq!((o.status.code(), out(&o)), (Some(0), ""));
    let png = p.file("z.png");
    assert_eq!(png[..8], *b"\x89PNG\r\n\x1a\n");
    assert_eq!(png[16..20], 450u32.to_be_bytes());
    assert_eq!(png[20..24], 300u32.to_be_bytes());
    assert_eq!(p.run(&["dibujar", "a.pdf", "-o", "w.gif"]).status.code(), Some(2));
    assert!(!p.0.join("w.gif").exists());
}

/// A zlib stream of stored blocks.
fn stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let n = data.chunks(65535).len();
    for (i, c) in data.chunks(65535).enumerate() {
        out.push((i + 1 == n) as u8);
        out.extend((c.len() as u16).to_le_bytes());
        out.extend((!(c.len() as u16)).to_le_bytes());
        out.extend(c);
    }
    out.extend([0; 4]);
    out
}

/// A picture whose data went through its codec and then through Flate says nothing of how many bytes
/// come out of the Flate, only that they cannot be more than 1032 times what goes in. Asking for that
/// much room was asking for hundreds of megabytes for a picture of some hundreds of kilobytes.
#[test]
fn a_picture_packed_twice_asks_for_little() {
    let p = Place::new("twice");
    let mut inner = vec![0xff, 0xd8];
    inner.extend((0..300_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8));
    let data = stored(&inner);
    let mut pdf = b"%PDF-1.6\n".to_vec();
    let mut add = |n: usize, head: &str, body: &[u8]| {
        pdf.extend(format!("{n} 0 obj{head}").bytes());
        if !body.is_empty() {
            pdf.extend(b"stream\n");
            pdf.extend(body);
            pdf.extend(b"\nendstream");
        }
        pdf.extend(b"endobj\n");
    };
    add(1, "<</Type/Catalog/Pages 2 0 R>>", b"");
    add(2, "<</Type/Pages/Kids[3 0 R]/Count 1>>", b"");
    add(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]/Resources<</XObject<</I 5 0 R>>>>/Contents 4 0 R>>", b"");
    let content = b"q 180 0 0 180 10 10 cm /I Do Q 0 0 1 rg 20 20 50 50 re f";
    add(4, &format!("<</Length {}>>", content.len()), content);
    let head = format!("<</Type/XObject/Subtype/Image/Width 640/Height 480/ColorSpace/DeviceRGB/BitsPerComponent 8/Filter[/FlateDecode/DCTDecode]/Length {}>>", data.len());
    add(5, &head, &data);
    pdf.extend(b"trailer<</Root 1 0 R>>\n%%EOF");
    std::fs::write(p.0.join("twice.pdf"), pdf).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_h1st0ry"))
        .args(["twice.pdf", "300", "t", "1"])
        .env("H1ST0RY_TRAZA", "1")
        .current_dir(&p.0)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0));
    let said = String::from_utf8_lossy(&o.stderr).into_owned();
    let mb: usize = said.split("memoria ").nth(1).and_then(|r| r.split(' ').next()).and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{said}"));
    assert!(mb < 16, "{mb} MB of large blocks at once for a picture of 300 kB: {said}");
    // The page is still drawn: the square that comes after the picture is there.
    let ppm = p.file("t_p1.ppm");
    let at = ppm.len() - 300 * 3 * 60 + 60 * 3;
    assert_eq!(ppm[at..at + 3], [0, 0, 255]);
}
