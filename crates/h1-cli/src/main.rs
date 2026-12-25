//! `h1st0ry FILE.pdf SIDE_PX PREFIX PAGE [PAGE...]`
//!
//! Opens the document once and draws each page with its longest side at
//! SIDE_PX pixels into `PREFIX_pN.ppm`. One JSON line per step goes to the
//! standard output as soon as the step ends; writing the image is not part
//! of the step's time.
//!
//! With `ver`, `info`, `texto` or `dibujar` as the first argument it is a
//! reader for people instead: see `ordenes.rs`.

use std::ffi::OsString;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use h1_core::doc::Document;
use h1_render::{Fine, Renderer};

mod ordenes;

const NAME: &str = "H1st0ry";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Deep but legal nesting (forms, patterns) recurses; the stack is only committed as it is used.
const STACK: usize = 1 << 30;
/// How long a page may take to be read before what has been read of it is all that is drawn. There
/// is as long again to paint it.
const PAGE_TIME: Duration = Duration::from_secs(15);

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn emit(line: String) {
    let out = std::io::stdout();
    let mut out = out.lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn panic_text(p: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "internal error".to_string()
    }
}

fn run(args: Vec<OsString>) -> i32 {
    if let Some(code) = ordenes::run(&args) {
        return code;
    }
    if args.len() < 5 {
        eprintln!("uso: h1st0ry FICHERO.pdf LADO_PX PREFIJO PAGINA [PAGINA...]");
        return 2;
    }
    let side: u32 = args[2].to_string_lossy().trim().parse().unwrap_or(0);
    let prefix = args[3].to_string_lossy().into_owned();
    emit(format!("{{\"paso\":\"motor\",\"nombre\":{},\"version\":{}}}", json_str(NAME), json_str(VERSION)));

    let t = Instant::now();
    let path = std::path::PathBuf::from(&args[1]);
    let doc = match catch_unwind(AssertUnwindSafe(|| Document::open(&path))) {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => {
            emit(format!("{{\"paso\":\"abrir\",\"error\":{}}}", json_str(&e.msg)));
            return 1;
        }
        Err(p) => {
            emit(format!("{{\"paso\":\"abrir\",\"error\":{}}}", json_str(&panic_text(p))));
            return 1;
        }
    };
    let count = doc.page_count();
    emit(format!("{{\"paso\":\"abrir\",\"s\":{:.6},\"paginas\":{}}}", t.elapsed().as_secs_f64(), count));

    let mut renderer = Renderer::new(doc);
    // H1ST0RY_FINO=nunca|siempre takes the second, finer drawing of a page out of the renderer's hands.
    match std::env::var("H1ST0RY_FINO").as_deref() {
        Ok("nunca") => renderer.fine = Fine::Never,
        Ok("siempre") => renderer.fine = Fine::Always,
        _ => {}
    }
    // H1ST0RY_PLAZO=segundos is how long a page may take to be read; 0, as long as it takes.
    let patience = match std::env::var("H1ST0RY_PLAZO").ok().and_then(|v| v.trim().parse::<f64>().ok()) {
        Some(s) if s > 0.0 => Duration::try_from_secs_f64(s).ok(),
        Some(_) => None,
        None => Some(PAGE_TIME),
    };
    let mut failures = 0;
    for a in &args[4..] {
        let n: i64 = a.to_string_lossy().trim().parse().unwrap_or(0);
        if n < 1 || n as u64 > count as u64 {
            emit(format!("{{\"paso\":\"pagina\",\"n\":{n},\"error\":\"la página no existe\"}}"));
            failures += 1;
            continue;
        }
        let t = Instant::now();
        let until = patience.and_then(|p| t.checked_add(p));
        let r = catch_unwind(AssertUnwindSafe(|| renderer.render(n as usize - 1, side, until)));
        let secs = t.elapsed().as_secs_f64();
        match r {
            Ok(Ok(img)) => {
                emit(format!(
                    "{{\"paso\":\"pagina\",\"n\":{},\"s\":{:.6},\"pt\":[{:.3},{:.3}],\"px\":[{},{}]{}}}",
                    n,
                    secs,
                    img.pt[0],
                    img.pt[1],
                    img.width,
                    img.height,
                    if img.partial { ",\"parcial\":true" } else { "" }
                ));
                if std::env::var_os("H1ST0RY_TRAZA").is_some() {
                    eprintln!("pagina {n}: cruces {} por mil, trabajo {}, pase fino {}", img.met, img.work, if img.fine { "sí" } else { "no" });
                }
                let name = format!("{prefix}_p{n}.ppm");
                let head = format!("P6\n{} {}\n255\n", img.width, img.height);
                let ok = std::fs::File::create(&name).and_then(|mut f| {
                    f.write_all(head.as_bytes())?;
                    f.write_all(&img.rgb)
                });
                if let Err(e) = ok {
                    eprintln!("{name}: {e}");
                }
            }
            Ok(Err(e)) => {
                emit(format!("{{\"paso\":\"pagina\",\"n\":{},\"error\":{}}}", n, json_str(&e.msg)));
                failures += 1;
            }
            Err(p) => {
                emit(format!("{{\"paso\":\"pagina\",\"n\":{},\"error\":{}}}", n, json_str(&panic_text(p))));
                failures += 1;
                renderer.reset();
            }
        }
    }
    if failures > 0 { 1 } else { 0 }
}

fn main() {
    h1_core::prof::start();
    let args: Vec<OsString> = std::env::args_os().collect();
    let code = match std::thread::Builder::new().stack_size(STACK).spawn(move || run(args)) {
        Ok(h) => h.join().unwrap_or(1),
        Err(_) => 1,
    };
    h1_core::prof::report();
    // Nothing is left to save: skip tearing the address space down piece by piece.
    std::process::exit(code);
}
