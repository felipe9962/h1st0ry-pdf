//! `imgdump FILE.pdf OBJNUM W H [x0 y0 x1 y1] OUT.ppm`: draws an image object, or a rectangle of it, over
//! white, and tells how long it took and the most memory it needed.

use h1_core::doc::Document;
use h1_core::object::{ObjRef, Object};
use h1_image::Image;
use std::io::Write;
use std::time::Instant;

fn main() {
    if let Err(e) = run() {
        eprintln!("imgdump: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 5 && args.len() != 9 {
        return Err("usage: imgdump FILE.pdf OBJNUM W H [x0 y0 x1 y1] OUT.ppm".into());
    }
    let num = |i: usize| args[i].parse::<u32>().map_err(|e| format!("{}: {e}", args[i]));
    let (obj, w, h) = (num(1)?, num(2)?, num(3)?);

    let t = Instant::now();
    let doc = Document::open(args[0].as_ref()).map_err(|e| format!("{}: {e:?}", args[0]))?;
    let Object::Stream(s) = doc.get(ObjRef { num: obj, generation: 0 }) else {
        return Err(format!("object {obj} is not a stream"));
    };
    let img = Image::load(&doc, &s, None).ok_or("not an image that can be drawn")?;
    eprintln!("open {:?}", t.elapsed());
    eprintln!(
        "{} x {}, mask {}, interpolate {}, alpha {}",
        img.width, img.height, img.is_mask, img.interpolate, img.has_alpha
    );
    let mut src = [0.0, 0.0, img.width as f64, img.height as f64];
    if args.len() == 9 {
        for (v, a) in src.iter_mut().zip(&args[4..8]) {
            *v = a.parse().map_err(|e| format!("{a}: {e}"))?;
        }
    }

    let t = Instant::now();
    let pix = img.render(&doc, src, w, h, [0.0; 3], None).ok_or("cannot be decoded")?;
    eprintln!("render {:?}", t.elapsed());
    let t = Instant::now();
    if img.render(&doc, src, w, h, [0.0; 3], Some(t + std::time::Duration::from_millis(500))).is_some() {
        eprintln!("again {:?}", t.elapsed());
    }

    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    for p in pix.data.as_chunks::<4>().0 {
        out.extend(p[..3].iter().map(|c| ((c + 1.0 - p[3]).clamp(0.0, 1.0) * 255.0 + 0.5) as u8));
    }
    let name = &args[args.len() - 1];
    std::fs::File::create(name).and_then(|mut f| f.write_all(&out)).map_err(|e| format!("{name}: {e}"))?;
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        s.lines().filter(|l| l.starts_with("VmHWM") || l.starts_with("VmRSS")).for_each(|l| eprintln!("{l}"));
    }
    Ok(())
}
