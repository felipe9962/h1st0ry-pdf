//! What the program does for a person: `ver`, `info`, `texto` and `dibujar`. The first argument
//! says which; with any other one the program is the adapter in `main.rs`.

use std::ffi::{OsStr, OsString};
use std::io::{self, BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use h1_core::doc::Document;
use h1_core::meta::{DocumentInfo, PageLabels, for_each_page, format_pdf_date};
use h1_render::page::MAX_SIDE;
use h1_render::{PageFrame, Renderer, TextExtractor};
use h1_view::{Options, Viewer};

use crate::panic_text;

const HELP: &[(&str, &str)] = &[
    (
        "ver",
        "uso: h1st0ry ver FICHERO.pdf [--puerto N] [--no-abrir] [--clave CONTRASEÑA]\n\
         Abre el documento en el navegador. El visor termina al cerrar la pestaña o con Ctrl+C.",
    ),
    ("info", "uso: h1st0ry info FICHERO.pdf [--clave CONTRASEÑA]\nMuestra los datos del documento."),
    (
        "texto",
        "uso: h1st0ry texto FICHERO.pdf [-p 1-3,7] [--clave CONTRASEÑA]\n\
         Escribe el texto en la salida, con un salto de página (FF) entre página y página.",
    ),
    (
        "dibujar",
        "uso: h1st0ry dibujar FICHERO.pdf -o SALIDA.png [-p N] [--ancho PX | --ppp N] [--clave CONTRASEÑA]\n\
         Dibuja una página en un fichero .png o .ppm; a 150 puntos por pulgada si no se dice otra cosa.",
    ),
];

/// What was asked for.
#[derive(Debug, Default, PartialEq)]
struct Order {
    file: PathBuf,
    password: Option<Vec<u8>>,
    pages: Option<String>,
    out: Option<PathBuf>,
    width: Option<u32>,
    dpi: Option<f64>,
    port: u16,
    stay: bool,
    help: bool,
}

/// Runs an order; `None` when the first argument is not one.
pub fn run(args: &[OsString]) -> Option<i32> {
    let word = args.get(1)?.to_str()?;
    let (_, help) = HELP.iter().find(|(w, _)| *w == word)?;
    let order = match parse(word, &args[2..]) {
        Ok(o) if o.help => {
            println!("{help}");
            return Some(0);
        }
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n{help}");
            return Some(2);
        }
    };
    let done = catch_unwind(AssertUnwindSafe(|| match word {
        "ver" => view(&order),
        "info" => info(&order),
        "texto" => text(&order),
        _ => draw(&order),
    }));
    Some(match done.unwrap_or_else(|p| Err(panic_text(p))) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{}: {e}", order.file.display());
            1
        }
    })
}

fn parse(word: &str, args: &[OsString]) -> Result<Order, String> {
    let mut order = Order::default();
    let mut file = None;
    let mut args = args.iter();
    let mut plain = false;
    while let Some(a) = args.next() {
        let text = a.to_string_lossy();
        if plain || !text.starts_with('-') || text == "-" {
            if file.replace(PathBuf::from(a)).is_some() {
                return Err(format!("sobra «{text}»"));
            }
            continue;
        }
        let mut value = || args.next().ok_or_else(|| format!("falta el valor de {text}"));
        let wrong = |v: &OsStr| format!("«{}» no vale para {text}", v.to_string_lossy());
        match (word, &*text) {
            (_, "--") => plain = true,
            (_, "-h" | "--ayuda" | "--help") => return Ok(Order { help: true, ..order }),
            (_, "--clave") => order.password = Some(value()?.as_encoded_bytes().to_vec()),
            ("ver", "--puerto") => {
                let v = value()?;
                order.port = v.to_str().and_then(|v| v.parse().ok()).ok_or_else(|| wrong(v))?;
            }
            ("ver", "--no-abrir") => order.stay = true,
            ("texto" | "dibujar", "-p") => order.pages = Some(value()?.to_string_lossy().into_owned()),
            ("dibujar", "-o") => order.out = Some(PathBuf::from(value()?)),
            ("dibujar", "--ancho") => {
                let v = value()?;
                let n = v.to_str().and_then(|v| v.parse().ok()).filter(|n| (1..=MAX_SIDE).contains(n));
                order.width = Some(n.ok_or_else(|| wrong(v))?);
            }
            ("dibujar", "--ppp") => {
                let v = value()?;
                let n = v.to_str().and_then(|v| v.parse().ok()).filter(|n: &f64| *n >= 1.0 && *n <= 1e5);
                order.dpi = Some(n.ok_or_else(|| wrong(v))?);
            }
            _ => return Err(format!("no conozco la opción {text}")),
        }
    }
    order.file = file.ok_or("falta el fichero")?;
    if word == "dibujar" {
        let out = order.out.as_deref().ok_or("falta el fichero de salida (-o)")?;
        kind(out)?;
        if order.width.is_some() && order.dpi.is_some() {
            return Err("--ancho y --ppp no van juntos".to_string());
        }
    }
    Ok(order)
}

#[derive(Debug, PartialEq)]
enum Kind {
    Png,
    Ppm,
}

fn kind(out: &Path) -> Result<Kind, String> {
    match out.extension().and_then(OsStr::to_str).map(str::to_ascii_lowercase).as_deref() {
        Some("png") => Ok(Kind::Png),
        Some("ppm") => Ok(Kind::Ppm),
        _ => Err(format!("«{}» no acaba en .png ni en .ppm", out.display())),
    }
}

/// Reads `1-3,7`, `5-` or `-2` as page indices from zero.
fn pages(list: &str, count: usize) -> Result<Vec<usize>, String> {
    let mut out = Vec::new();
    for part in list.split(',').map(str::trim) {
        let wrong = || format!("no entiendo las páginas «{part}»");
        let number = |s: &str, none: usize| match s.trim() {
            "" => Ok(none),
            s => s.parse::<usize>().map_err(|_| wrong()),
        };
        let (a, b) = match part.split_once('-') {
            _ if part.is_empty() || part == "-" => return Err(wrong()),
            Some((a, b)) => (number(a, 1)?, number(b, count)?),
            None => (number(part, 0)?, number(part, 0)?),
        };
        for n in [a, b] {
            if n < 1 || n > count {
                return Err(format!("no hay página {n}: el documento tiene {count}"));
            }
        }
        if a > b {
            return Err(wrong());
        }
        // Repeating a long range over and over is nothing anybody means.
        if out.len() + (b - a + 1) > 4 * count + 1000 {
            return Err("son demasiadas páginas".to_string());
        }
        out.extend(a - 1..b);
    }
    Ok(out)
}

fn open(order: &Order) -> Result<Document, String> {
    h1_view::load(&order.file, order.password.as_deref()).map_err(|e| match Document::is_password_error(&e) {
        true if order.password.is_some() => "la contraseña no es correcta".to_string(),
        true => "hace falta una contraseña (--clave)".to_string(),
        false => e.msg,
    })
}

/// Writes to the standard output. Whoever was reading may leave early, and that is no failure.
fn print(write: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> Result<(), String> {
    let mut out = BufWriter::new(io::stdout().lock());
    match write(&mut out).and_then(|()| out.flush()) {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}

fn view(order: &Order) -> Result<(), String> {
    let options = Options { path: order.file.clone(), port: order.port, password: order.password.clone() };
    let viewer = Viewer::start(&options).map_err(|e| match Document::is_password_error(&e) {
        true => "la contraseña no es correcta".to_string(),
        false => e.msg,
    })?;
    let url = viewer.url();
    println!("{url}");
    let _ = io::stdout().flush();
    if !order.stay && !h1_view::open_browser(&url) {
        eprintln!("No he podido abrir el navegador: abre tú esa dirección.");
    }
    eprintln!("El visor termina al cerrar la pestaña, o con Ctrl+C.");
    viewer.run();
    Ok(())
}

fn info(order: &Order) -> Result<(), String> {
    let doc = open(order)?;
    let info = DocumentInfo::read(&doc);
    let yes = |b: bool| if b { "sí" } else { "no" }.to_string();
    let count = doc.page_count();
    let mut rows: Vec<(&str, String)> = vec![("Páginas", count.to_string())];
    for (first, last, [w, h]) in sizes(&doc) {
        let which = match first == last {
            true if count == 1 => String::new(),
            true => format!("{}: ", first + 1),
            false if last - first + 1 == count => String::new(),
            false => format!("{}-{}: ", first + 1, last + 1),
        };
        let name = paper(w, h).map_or(String::new(), |n| format!(", {n}"));
        let mm = |v: f64| v * 25.4 / 72.0;
        rows.push(("Tamaño", format!("{which}{} × {} pt ({:.0} × {:.0} mm{name})", short(w), short(h), mm(w), mm(h))));
    }
    rows.push(("Versión de PDF", info.pdf_version));
    rows.push(("Cifrado", info.encryption_desc.unwrap_or_else(|| yes(info.encrypted))));
    rows.push(("Índice", yes(info.has_outline)));
    if !PageLabels::read(&doc).is_empty() {
        rows.push(("Numeración propia", yes(true)));
    }
    let facts = [
        ("Título", info.title),
        ("Autor", info.author),
        ("Asunto", info.subject),
        ("Palabras clave", info.keywords),
        ("Creado con", info.creator),
        ("Generado por", info.producer),
        ("Creado", info.creation_date.map(|d| format_pdf_date(&d))),
        ("Modificado", info.mod_date.map(|d| format_pdf_date(&d))),
    ];
    rows.extend(facts.into_iter().filter_map(|(n, v)| Some((n, one_line(&v?)))).filter(|(_, v)| !v.is_empty()));
    print(|out| {
        let mut before = "";
        for (name, value) in &rows {
            let label = if *name == before { String::new() } else { format!("{name}:") };
            writeln!(out, "{label:<19}{value}")?;
            before = name;
        }
        Ok(())
    })
}

/// A value of the document in one line, without what could play tricks on a terminal.
fn one_line(s: &str) -> String {
    let clean: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    clean.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Runs of pages of the same size: the first, the last and the size, a dozen of them at most.
fn sizes(doc: &Document) -> Vec<(usize, usize, [f64; 2])> {
    let mut out: Vec<(usize, usize, [f64; 2])> = Vec::new();
    for_each_page(doc, Duration::from_secs(10), |i, page| {
        let Some(page) = page else { return };
        let size = PageFrame::of(&page).size();
        let full = out.len() == 12;
        match out.last_mut() {
            Some((_, last, s)) if *last + 1 == i && (0..2).all(|k| (s[k] - size[k]).abs() < 0.05) => *last = i,
            _ if full => {}
            _ => out.push((i, i, size)),
        }
    });
    out
}

fn short(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn paper(w: f64, h: f64) -> Option<&'static str> {
    const KNOWN: [(&str, f64, f64); 8] = [
        ("A3", 841.89, 1190.55),
        ("A4", 595.28, 841.89),
        ("A5", 419.53, 595.28),
        ("A6", 297.64, 419.53),
        ("B5", 498.9, 708.66),
        ("carta", 612.0, 792.0),
        ("legal", 612.0, 1008.0),
        ("tabloide", 792.0, 1224.0),
    ];
    let (a, b) = (w.min(h), w.max(h));
    KNOWN.iter().find(|(_, x, y)| (a - x).abs() < 1.5 && (b - y).abs() < 1.5).map(|k| k.0)
}

fn text(order: &Order) -> Result<(), String> {
    let doc = open(order)?;
    let wanted = match &order.pages {
        Some(list) => pages(list, doc.page_count())?,
        None => (0..doc.page_count()).collect(),
    };
    let mut reader = TextExtractor::new(Arc::new(doc));
    let mut failures = 0;
    print(|out| {
        for (k, &i) in wanted.iter().enumerate() {
            if k > 0 {
                out.write_all(b"\x0c")?;
            }
            let got = catch_unwind(AssertUnwindSafe(|| reader.page(i, None)));
            match got.unwrap_or_else(|p| Err(h1_core::error::Error::new(panic_text(p)))) {
                Ok(t) => out.write_all(t.plain().as_bytes())?,
                Err(e) => {
                    eprintln!("página {}: {}", i + 1, e.msg);
                    failures += 1;
                    reader.reset();
                }
            }
        }
        Ok(())
    })?;
    match failures {
        0 => Ok(()),
        n => Err(format!("no se han podido leer {n} páginas")),
    }
}

fn draw(order: &Order) -> Result<(), String> {
    let doc = open(order)?;
    let wanted = pages(order.pages.as_deref().unwrap_or("1"), doc.page_count())?;
    let [page] = wanted[..] else { return Err("se dibuja una sola página cada vez".to_string()) };
    let frame = PageFrame::of(&doc.page(page).map_err(|e| e.msg)?);
    let side = match order.width {
        Some(w) => side_for_width(&frame, w),
        None => {
            let long = frame.size()[0].max(frame.size()[1]);
            (long * order.dpi.unwrap_or(150.0) / 72.0).round().max(1.0)
        }
    };
    if side > f64::from(MAX_SIDE) {
        return Err(format!("la imagen saldría demasiado grande: el lado mayor no puede pasar de {MAX_SIDE} píxeles"));
    }
    let image = Renderer::new(doc).render(page, side as u32, None).map_err(|e| e.msg)?;
    let out = order.out.as_deref().unwrap_or(Path::new(""));
    let bytes = match kind(out)? {
        Kind::Png => h1_view::png::encode(image.width, image.height, &image.rgb),
        Kind::Ppm => {
            let mut b = format!("P6\n{} {}\n255\n", image.width, image.height).into_bytes();
            b.extend_from_slice(&image.rgb);
            b
        }
    };
    std::fs::write(out, bytes).map_err(|e| format!("{}: {e}", out.display()))
}

/// The longest side in pixels that makes a page `width` pixels wide.
fn side_for_width(frame: &PageFrame, width: u32) -> f64 {
    let [w, h] = frame.size();
    let side = (f64::from(width) * w.max(h) / w).round();
    // The other side is rounded from the longest one, which can leave the width a pixel off.
    let hits = |s: &f64| *s >= 1.0 && *s <= f64::from(MAX_SIDE) && frame.pixels(*s as u32).0 == width as usize;
    [side, side + 1.0, side - 1.0].into_iter().find(hits).unwrap_or(side)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn only_the_words_are_orders() {
        for line in ["h1st0ry", "h1st0ry a.pdf", "h1st0ry a.pdf 200 pre 1", "h1st0ry ver.pdf 200 pre 1", "h1st0ry VER a.pdf"] {
            assert_eq!(run(&args(line)), None, "{line}");
        }
        assert_eq!(run(&args("h1st0ry ver")), Some(2));
        assert_eq!(run(&args("h1st0ry info --ayuda")), Some(0));
        assert_eq!(run(&args("h1st0ry info /no/existe.pdf")), Some(1));
    }

    #[test]
    fn options() {
        let o = parse("ver", &args("a.pdf --puerto 8123 --no-abrir --clave ábc")).unwrap();
        assert_eq!((o.port, o.stay, o.password.as_deref()), (8123, true, Some("ábc".as_bytes())));
        let o = parse("dibujar", &args("-o x.PNG -p 3 --ancho 640 -- -raro.pdf")).unwrap();
        assert_eq!((o.file, o.width, o.pages.as_deref()), (PathBuf::from("-raro.pdf"), Some(640), Some("3")));
        for (word, line) in [
            ("ver", ""),
            ("ver", "a.pdf b.pdf"),
            ("ver", "a.pdf --puerto"),
            ("ver", "a.pdf --puerto 70000"),
            ("ver", "a.pdf -p 1"),
            ("info", "a.pdf --no-abrir"),
            ("dibujar", "a.pdf"),
            ("dibujar", "a.pdf -o x.jpg"),
            ("dibujar", "a.pdf -o x.png --ancho 0"),
            ("dibujar", "a.pdf -o x.png --ppp nan"),
            ("dibujar", "a.pdf -o x.png --ppp 72 --ancho 100"),
        ] {
            assert!(parse(word, &args(line)).is_err(), "{word} {line}");
        }
    }

    #[test]
    fn page_lists() {
        assert_eq!(pages("1-3,7", 9), Ok(vec![0, 1, 2, 6]));
        assert_eq!(pages("8-, 1", 9), Ok(vec![7, 8, 0]));
        assert_eq!(pages("-2", 9), Ok(vec![0, 1]));
        for wrong in ["", "-", "0", "10", "3-1", "1-10", "a", "1,,2", "1-2-3", "99999999999999999999999"] {
            assert!(pages(wrong, 9).is_err(), "{wrong}");
        }
        assert!(pages(&vec!["1-"; 100_000].join(","), 9).is_err());
    }

    #[test]
    fn values_fit_in_a_line() {
        assert_eq!(one_line(" a\u{1b}[31m\n b\t"), "a [31m b");
        assert_eq!((short(595.0), short(595.28), short(0.5)), ("595".into(), "595.28".into(), "0.5".into()));
        assert_eq!((paper(842.0, 595.0), paper(100.0, 100.0)), (Some("A4"), None));
    }
}
