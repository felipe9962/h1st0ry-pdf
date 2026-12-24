//! Evaluates a type-4 function over a grid.
//!
//!     psbench PROGRAM_FILE N_IN N_OUT X0 X1 Y0 Y1 W H [THREADS] [OUT.ppm] [--check[=POINTS]]
//!
//! The first two inputs go over the rectangle, at pixel centres; the others
//! are zero. With three outputs the grid can be saved as a PPM. `--check`
//! compares a sample of the points (2000 unless told otherwise) with the
//! interpreter.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use h1_ps::Program;

const USAGE: &str = "psbench PROGRAM_FILE N_IN N_OUT X0 X1 Y0 Y1 W H [THREADS] [OUT.ppm] [--check[=POINTS]]";
/// Rows that a thread takes at a time.
const ROWS: usize = 64;

fn main() {
    if let Err(e) = work() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn work() -> Result<(), String> {
    let (flags, args): (Vec<String>, Vec<String>) = std::env::args().skip(1).partition(|a| a.starts_with("--"));
    let mut sample = None;
    for f in &flags {
        sample = match f.strip_prefix("--check") {
            Some("") => Some(2000),
            Some(n) => Some(n.trim_start_matches('=').parse().map_err(|_| USAGE)?),
            None => return Err(USAGE.into()),
        };
    }
    if !(9..=11).contains(&args.len()) {
        return Err(USAGE.into());
    }
    let int = |i: usize| args[i].parse::<usize>().map_err(|e| format!("{}: {e}", args[i]));
    let num = |i: usize| args[i].parse::<f64>().map_err(|e| format!("{}: {e}", args[i]));
    let (n_in, n_out) = (int(1)?, int(2)?);
    let (x0, x1, y0, y1) = (num(3)?, num(4)?, num(5)?, num(6)?);
    let (w, h) = (int(7)?, int(8)?);
    let threads = if args.len() > 9 { int(9)?.max(1) } else { std::thread::available_parallelism().map_or(1, |n| n.get()) };
    if n_in == 0 || n_out == 0 || w == 0 || h == 0 {
        return Err("nothing to do".into());
    }
    let src = std::fs::read(&args[0]).map_err(|e| format!("{}: {e}", args[0]))?;

    let t = Instant::now();
    let p = Program::parse(&src, n_in, n_out).ok_or("not a calculator function")?;
    let parse = t.elapsed();
    let t = Instant::now();
    p.prepare();
    println!("parse {parse:.2?}, analysis {:.2?}", t.elapsed());

    let mut xs = vec![0.0; w * h * n_in];
    for (i, x) in xs.chunks_exact_mut(n_in).enumerate() {
        x[0] = x0 + (x1 - x0) * ((i % w) as f64 + 0.5) / w as f64;
        if n_in > 1 {
            x[1] = y0 + (y1 - y0) * ((i / w) as f64 + 0.5) / h as f64;
        }
    }
    let mut out = vec![0.0; w * h * n_out];
    let failed = AtomicUsize::new(0);
    let t = Instant::now();
    {
        let bands = std::sync::Mutex::new(xs.chunks(ROWS * w * n_in).zip(out.chunks_mut(ROWS * w * n_out)));
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let band = bands.lock().ok().and_then(|mut b| b.next());
                        let Some((x, y)) = band else { break };
                        if !p.eval_many(x, y) {
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
    }
    let time = t.elapsed();
    println!("{} points, {threads} threads: {time:.3?} ({:.1} ns per point), {} bands with failures", w * h, time.as_nanos() as f64 / (w * h) as f64, failed.load(Ordering::Relaxed));
    println!("{}", p.describe());

    if let Some(n) = sample {
        check(&p, n, n_in, n_out, &xs, &out)?;
    }
    if let Some(name) = args.get(10) {
        if n_out != 3 {
            return Err("a picture needs three outputs".into());
        }
        let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
        ppm.extend(out.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8));
        std::fs::write(name, ppm).map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(())
}

/// Compares about `n` points spread over the grid with the interpreter.
fn check(p: &Program, n: usize, n_in: usize, n_out: usize, xs: &[f64], out: &[f64]) -> Result<(), String> {
    let total = xs.len() / n_in;
    // A step without common factors with the width visits every column.
    let step = (total / n.max(1)).max(1) | 1;
    let ids: Vec<usize> = (0..total).step_by(step).collect();
    let t = Instant::now();
    let next = AtomicUsize::new(0);
    let wrong = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(1, |n| n.get()) {
            s.spawn(|| {
                let mut y = vec![0.0; n_out];
                while let Some(&i) = ids.get(next.fetch_add(1, Ordering::Relaxed)) {
                    p.eval(&xs[i * n_in..][..n_in], &mut y);
                    let same = y.iter().zip(&out[i * n_out..]).all(|(a, b)| a.to_bits() == b.to_bits() || a.is_nan() && b.is_nan());
                    if !same && wrong.fetch_add(1, Ordering::Relaxed) < 5 {
                        eprintln!("point {i} {:?}: {:?}, the interpreter says {y:?}", &xs[i * n_in..][..n_in], &out[i * n_out..][..n_out]);
                    }
                }
            });
        }
    });
    let wrong = wrong.load(Ordering::Relaxed);
    println!("checked {} points in {:.2?}: {wrong} differ", ids.len(), t.elapsed());
    if wrong > 0 { Err("the results differ".into()) } else { Ok(()) }
}
