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
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use h1_core::doc::Document;
use h1_render::page::AFTER;
use h1_render::{Fine, Renderer};

mod ordenes;

/// Counts the memory that is alive, so that no page takes more than a page needs.
#[global_allocator]
static MEMORY: h1_core::sys::Counted = h1_core::sys::Counted;

const NAME: &str = "H1st0ry";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Whose the program is, where it comes from and under what licence: what `NOTICE` says, in the
/// few lines that `--version` writes.
const ABOUT: &str = concat!(
    "H1st0ry PDF ",
    env!("CARGO_PKG_VERSION"),
    "\nCopyright 2026 felipe9962\nhttps://github.com/felipe9962/h1st0ry-pdf\n",
    "Licencia Apache-2.0, sin garantía. Quien lo redistribuya o derive de él conserva este aviso (NOTICE)."
);
/// Deep but legal nesting (forms, patterns) recurses; the stack is only committed as it is used.
const STACK: usize = 1 << 30;
/// How long a page may take to be read before what has been read of it is all that is drawn. There
/// are a few seconds more to paint it.
const PAGE_TIME: Duration = Duration::from_secs(24);
/// How long after its time to be read and painted a page is given up. Reading and painting stop by
/// themselves when their time is up, and leave what they have; this is for whatever does not look
/// at the clock, so that the program ends with an error and does not hang.
const LAST: Duration = Duration::from_secs(8);
/// The most memory in large blocks that the program takes before it ends with an error: more than
/// the object streams that are kept and a page with twice its room come to.
const MOST_MEMORY: usize = 12 << 30;
/// The most memory of every kind that the program has in use, as the system counts it, before it
/// ends with an error, on top of the file itself, which counts as it is read: what is not in
/// large blocks is told only this way.
const MOST_RESIDENT: usize = 16 << 30;

/// Thousandths of a second from the start by which the step in hand has to be over, for [`watch`].
static DUE: AtomicU64 = AtomicU64::new(u64::MAX);
/// The page in hand, or 0 while the document is opened.
static STEP: AtomicI64 = AtomicI64::new(0);

/// Says by when the step that begins has to be over: `time` after `from`, or whenever.
fn due(start: Instant, from: Instant, time: Option<Duration>) {
    let by = time.map_or(u64::MAX, |t| (from.saturating_duration_since(start) + t).as_millis() as u64);
    DUE.store(by, Ordering::Relaxed);
}

/// The last resort: ends the program, with the error said as that of the step in hand, when the
/// step is not over by the time it had to be or there is too much memory alive.
fn watch(start: Instant, file: usize) {
    loop {
        std::thread::sleep(Duration::from_millis(20));
        let late = start.elapsed().as_millis() as u64 > DUE.load(Ordering::Relaxed);
        let much = h1_core::sys::large() > MOST_MEMORY
            || h1_core::sys::most_resident().is_some_and(|m| m > MOST_RESIDENT.saturating_add(file));
        if !late && !much {
            continue;
        }
        let why = json_str(if late { "no se acaba a tiempo" } else { "pide demasiada memoria" });
        match STEP.load(Ordering::Relaxed) {
            0 => emit(format!("{{\"paso\":\"abrir\",\"error\":{why}}}")),
            n => emit(format!("{{\"paso\":\"pagina\",\"n\":{n},\"error\":{why}}}")),
        }
        std::process::exit(1);
    }
}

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
    if args.len() == 2 && matches!(args[1].to_str(), Some("--version" | "-V")) {
        println!("{ABOUT}");
        return 0;
    }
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

    // H1ST0RY_PLAZO=segundos is how long a page may take to be read; 0, as long as it takes.
    let patience = match std::env::var("H1ST0RY_PLAZO").ok().and_then(|v| v.trim().parse::<f64>().ok()) {
        Some(s) if s > 0.0 => Duration::try_from_secs_f64(s).ok(),
        Some(_) => None,
        None => Some(PAGE_TIME),
    };
    // Opening the document comes out of the time of the first page.
    let t = Instant::now();
    let start = t;
    let most = patience.map(|p| p + p.min(AFTER) + LAST);
    due(start, start, most);
    let path = std::path::PathBuf::from(&args[1]);
    let file = std::fs::metadata(&path).map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX));
    let _ = std::thread::Builder::new().spawn(move || watch(start, file));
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
    let mut failures = 0;
    let mut first = true;
    for a in &args[4..] {
        let n: i64 = a.to_string_lossy().trim().parse().unwrap_or(0);
        if n < 1 || n as u64 > count as u64 {
            emit(format!("{{\"paso\":\"pagina\",\"n\":{n},\"error\":\"la página no existe\"}}"));
            failures += 1;
            continue;
        }
        let t = Instant::now();
        let from = if std::mem::take(&mut first) { start } else { t };
        STEP.store(n, Ordering::Relaxed);
        due(start, from, most);
        let until = patience.and_then(|p| from.checked_add(p));
        let r = catch_unwind(AssertUnwindSafe(|| renderer.render_in_pieces(n as usize - 1, side, until)));
        let secs = t.elapsed().as_secs_f64();
        due(start, t, None);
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
                    eprintln!(
                        "pagina {n}: cruces {} por mil, trabajo {}, pase fino {}, memoria {} MB",
                        img.met,
                        img.work,
                        if img.fine { "sí" } else { "no" },
                        h1_core::sys::most_large() >> 20
                    );
                }
                let name = format!("{prefix}_p{n}.ppm");
                let head = format!("P6\n{} {}\n255\n", img.width, img.height);
                let ok = std::fs::File::create(&name).and_then(|mut f| {
                    f.write_all(head.as_bytes())?;
                    img.rgb.write_to(&mut f)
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
