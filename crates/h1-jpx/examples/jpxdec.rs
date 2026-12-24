//! Decode a JPEG 2000 file and write the 8-bit samples to a PAM file.
//!
//! `cargo run --release --example jpxdec -- in.jp2 [out.pam] [reduce]`

use std::io::Write;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(input) = args.get(1) else {
        eprintln!("usage: jpxdec in.jp2 [out.pam|-] [reduce]");
        std::process::exit(2);
    };
    let reduce = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(0u8);
    let data = match std::fs::read(input) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{input}: {e}");
            std::process::exit(1);
        }
    };
    match h1_jpx::info(&data) {
        Ok(i) => eprintln!("{i:?}"),
        Err(e) => eprintln!("info: {e}"),
    }
    let start = Instant::now();
    let img = match h1_jpx::decode(&data, reduce, &h1_jpx::Limits::default()) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("decode: {e}");
            std::process::exit(1);
        }
    };
    eprintln!(
        "{}x{} components={} {:?} alpha={} premultiplied={} in {:.3} s",
        img.width,
        img.height,
        img.components,
        img.color_space,
        img.alpha.is_some(),
        img.premultiplied_alpha,
        start.elapsed().as_secs_f64()
    );
    let Some(output) = args.get(2).filter(|o| *o != "-") else {
        return;
    };
    let nc = img.components as usize;
    let depth = nc + usize::from(img.alpha.is_some());
    let mut out = format!(
        "P7\nWIDTH {}\nHEIGHT {}\nDEPTH {depth}\nMAXVAL 255\nENDHDR\n",
        img.width, img.height
    )
    .into_bytes();
    match &img.alpha {
        None => out.extend_from_slice(&img.data),
        Some(alpha) => {
            for (px, a) in img.data.chunks_exact(nc).zip(alpha) {
                out.extend_from_slice(px);
                out.push(*a);
            }
        }
    }
    if let Err(e) = std::fs::File::create(output).and_then(|mut f| f.write_all(&out)) {
        eprintln!("{output}: {e}");
        std::process::exit(1);
    }
}
