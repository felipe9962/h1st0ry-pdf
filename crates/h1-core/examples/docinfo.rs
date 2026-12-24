//! Developer tool: opens PDFs and prints page information with timings.
use std::time::Instant;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let path = &a[1];
    let pages: Vec<usize> = a[2..].iter().filter_map(|s| s.parse().ok()).collect();
    let t = Instant::now();
    let doc = match h1_core::doc::Document::open(std::path::Path::new(path)) {
        Ok(d) => d,
        Err(e) => {
            println!("{path}: ERROR {e}");
            return;
        }
    };
    println!("{path}: open {:.4}s pages={} xref={} enc={}", t.elapsed().as_secs_f64(), doc.page_count(), doc.xref_size(), doc.is_encrypted());
    for p in pages {
        let t = Instant::now();
        match doc.page(p - 1) {
            Ok(pi) => {
                let dt = t.elapsed().as_secs_f64();
                let t2 = Instant::now();
                let c = doc.page_content(&pi);
                println!(
                    "  page {p}: {:.4}s obj={} box={:?} rot={} uu={} res={} content={}B ({:.4}s) {:?}",
                    dt,
                    pi.id.num,
                    (pi.media_box.x0, pi.media_box.y0, pi.media_box.x1, pi.media_box.y1),
                    pi.rotate,
                    pi.user_unit,
                    pi.resources.is_some(),
                    c.len(),
                    t2.elapsed().as_secs_f64(),
                    String::from_utf8_lossy(&c[..c.len().min(70)])
                );
            }
            Err(e) => println!("  page {p}: ERROR {e}"),
        }
    }
    h1_core::sys::shutdown_pool();
}
