//! `jpgdump FILE.jpg [DENOM] [OUT.ppm]`: decodes a JPEG and says what it is, or why it cannot be read.

use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        eprintln!("usage: jpgdump FILE.jpg [DENOM] [OUT.ppm]");
        std::process::exit(2);
    };
    let data = std::fs::read(path).expect("cannot read the file");
    println!("{:?}", h1_jpeg::info(&data));
    let denom = args.get(1).and_then(|d| d.parse().ok()).unwrap_or(1);
    match h1_jpeg::decode(&data, None, denom, &h1_jpeg::Limits::default()) {
        Ok(d) => {
            println!("{} x {}, {} components", d.width, d.height, d.components);
            if let (Some(out), 3) = (args.get(2), d.components) {
                let mut f = std::fs::File::create(out).expect("cannot write the image");
                write!(f, "P6\n{} {}\n255\n", d.width, d.height).and_then(|_| f.write_all(&d.data)).expect("cannot write the image");
            }
        }
        Err(e) => println!("error: {e}"),
    }
}
