//! Developer tool: inflates a zlib file and writes the result (for cross-checking against zlib).
use std::io::Write;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).unwrap();
    let t = std::time::Instant::now();
    let (out, ok) = h1_core::inflate::inflate(&data, true, 0, usize::MAX >> 2);
    let dt = t.elapsed().as_secs_f64();
    eprintln!("ok={ok} in={} out={} {:.3}s {:.0} MB/s", data.len(), out.len(), dt, out.len() as f64 / dt / 1e6);
    if a.len() > 2 {
        std::fs::File::create(&a[2]).unwrap().write_all(&out).unwrap();
    }
}
