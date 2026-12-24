//! How fast content is read: `tok_bench FILE [PIECE_BYTES]` reads the plain content stream in FILE
//! in pieces, on one thread, and says how many megabytes a second.

use std::time::Instant;

fn main() {
    h1_core::prof::start();
    let mut args = std::env::args().skip(1);
    let Some(file) = args.next() else {
        eprintln!("tok_bench FILE [PIECE_BYTES]");
        std::process::exit(2);
    };
    let piece = args.next().and_then(|a| a.parse().ok()).unwrap_or(8usize << 20);
    let data = std::fs::read(&file).expect("cannot read the file");
    let data = &data[..data.len().min(256 << 20)];
    let mut best = f64::MAX;
    let (mut ops, mut vals) = (0, 0);
    let mut c = h1_render::code::Code::default();
    for _ in 0..5 {
        let t = Instant::now();
        (ops, vals) = (0, 0);
        for (i, d) in data.chunks(piece).enumerate() {
            h1_render::code::tokenize_into(&mut c, d, i == 0, false);
            ops += c.ops.len();
            vals += c.vals.len();
        }
        best = best.min(t.elapsed().as_secs_f64());
    }
    h1_core::prof::report();
    println!("{:.0} MB/s  ({} ops, {} values, {} bytes)", data.len() as f64 / 1e6 / best, ops, vals, data.len());
}
