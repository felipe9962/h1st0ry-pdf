use super::*;
use crate::reduce::Row;
use crate::source::Access;
use crate::stream::Cuts;
use h1_color::ColorSpace;
use h1_core::filters::PredictorParams;
use std::borrow::Cow;
use std::time::Duration;

pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    /// A rectangle about an image of this size: inside, across its borders, of a few samples or of all.
    fn rect(&mut self, w: usize, h: usize) -> [f64; 4] {
        let mut side = |n: usize| {
            let n = n as f64;
            match self.below(5) {
                0 => (0.0, n),
                1 => (-self.unit() * n, n + self.unit() * n),
                2 => {
                    let a = self.unit() * n;
                    (a, a + 0.05 + 0.3 * self.unit())
                }
                3 => (self.below(n as usize) as f64, n + 1.0 + self.below(3) as f64),
                _ => {
                    let a = (1.4 * self.unit() - 0.2) * n;
                    (a, a + 0.1 + self.unit() * n)
                }
            }
        };
        let ((x0, x1), (y0, y1)) = (side(w), side(h));
        [x0, y0, x1, y1]
    }
}

/// A document with these streams as objects 3, 4...
fn document(streams: &[(String, Vec<u8>)]) -> Document {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut at = Vec::new();
    let fixed = ["<</Type/Catalog/Pages 2 0 R>>", "<</Type/Pages/Kids[]/Count 0>>"];
    for (i, d) in fixed.iter().enumerate() {
        at.push(out.len());
        out.extend(format!("{} 0 obj\n{d}\nendobj\n", i + 1).bytes());
    }
    for (i, (d, data)) in streams.iter().enumerate() {
        at.push(out.len());
        out.extend(format!("{} 0 obj\n<</Length {} {d}>>\nstream\n", i + 3, data.len()).bytes());
        out.extend(data);
        out.extend(b"\nendstream\nendobj\n");
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", at.len() + 1).bytes());
    at.iter().for_each(|a| out.extend(format!("{a:010} 00000 n \n").bytes()));
    out.extend(format!("trailer\n<</Root 1 0 R/Size {}>>\nstartxref\n{xref}\n%%EOF\n", at.len() + 1).bytes());
    Document::from_bytes(out).unwrap()
}

fn load(doc: &Document, i: u32) -> Option<Image> {
    let Object::Stream(s) = doc.get(ObjRef { num: 3 + i, generation: 0 }) else { panic!("no stream {i}") };
    Image::load(doc, &s, None)
}

/// Samples as the reference sees them: colour and opacity.
#[derive(Clone)]
struct Flat {
    w: usize,
    h: usize,
    px: Vec<[f64; 4]>,
}

/// The definition, to the letter: every output pixel looks at every sample of the image and of its mask.
fn reference(base: &Flat, mask: Option<&Flat>, src: [f64; 4], w: usize, h: usize) -> Vec<[f64; 4]> {
    let one = Flat { w: 1, h: 1, px: vec![[1.0; 4]] };
    let mask = mask.unwrap_or(&one);
    let (dx, dy) = ((src[2] - src[0]) / w as f64, (src[3] - src[1]) / h as f64);
    // Lengths of the pieces of an axis: (output cell, sample, sample of the mask, length).
    let pieces = |a: f64, d: f64, cells: usize, n: usize, m: usize| {
        let k = n as f64 / m as f64;
        let mut out = Vec::new();
        for c in 0..cells {
            for i in 0..n {
                for j in 0..m {
                    let lo = (a + d * c as f64).max(i as f64).max(j as f64 * k);
                    let hi = (a + d * (c + 1) as f64).min((i + 1) as f64).min((j + 1) as f64 * k);
                    if hi > lo {
                        out.push((c, i, j, (hi - lo) / d));
                    }
                }
            }
        }
        out
    };
    let mut out = vec![[0.0; 4]; w * h];
    let across = pieces(src[0], dx, w, base.w, mask.w);
    for (oy, y, my, ky) in pieces(src[1], dy, h, base.h, mask.h) {
        for &(ox, x, mx, kx) in &across {
            let c = base.px[y * base.w + x];
            let a = c[3] * mask.px[my * mask.w + mx][3] * kx * ky;
            let o = &mut out[oy * w + ox];
            for i in 0..3 {
                o[i] += c[i] * a;
            }
            o[3] += a;
        }
    }
    out
}

#[track_caller]
fn check(got: &Pixmap, want: &[[f64; 4]], tol: f64, what: &str) {
    assert_eq!(got.data.len(), want.len() * 4);
    for (i, (g, w)) in got.data.chunks_exact(4).zip(want).enumerate() {
        for c in 0..4 {
            assert!((g[c] as f64 - w[c]).abs() <= tol, "{what}: pixel {i}, {g:?} is not {w:?}");
            assert!(g[c] >= 0.0 && g[c] <= g[3] && g[3] <= 1.0, "{what}: pixel {i}, {g:?}");
        }
    }
}

/// Half a step of 16 bits, which is what a colour may be rounded to on the way, and a bit more.
const FINE: f64 = 1.2e-5;

/// Packs components into rows padded to bytes.
fn pack(v: &[u32], per_row: usize, bpc: u32) -> Vec<u8> {
    let mut out = Vec::new();
    for row in v.chunks(per_row) {
        let (mut acc, mut n) = (0u64, 0);
        for &c in row {
            acc = acc << bpc | c as u64;
            n += bpc;
            while n >= 8 {
                n -= 8;
                out.push((acc >> n) as u8);
            }
        }
        if n > 0 {
            out.push((acc << (8 - n)) as u8);
        }
    }
    out
}

fn draw(img: &Image, doc: &Document, src: [f64; 4], w: usize, h: usize) -> Pixmap {
    img.render(doc, src, w as u32, h as u32, [0.2, 0.4, 0.9], None).expect("drawn")
}

/// Draws a few rectangles and compares them with the reference.
#[track_caller]
fn compare(rng: &mut Rng, streams: &[(String, Vec<u8>)], base: &Flat, mask: Option<&Flat>, tol: f64) {
    let doc = document(streams);
    let img = load(&doc, 0).unwrap_or_else(|| panic!("{}", streams[0].0));
    assert_eq!((img.width as usize, img.height as usize), (base.w, base.h));
    for _ in 0..6 {
        let (w, h) = (1 + rng.below(9), 1 + rng.below(9));
        let src = rng.rect(base.w, base.h);
        let got = draw(&img, &doc, src, w, h);
        check(&got, &reference(base, mask, src, w, h), tol, &format!("{} {src:?} {w}x{h}", streams[0].0));
    }
}

#[test]
fn exact_averages() {
    let mut rng = Rng(1);
    for _ in 0..150 {
        let (w, h) = (1 + rng.below(12), 1 + rng.below(12));
        for (nc, cs) in [(1, "DeviceGray"), (3, "DeviceRGB")] {
            let data = rng.bytes(w * h * nc);
            let px = data.chunks(nc).map(|p| {
                let c = |i: usize| p[i % nc] as f64 / 255.0;
                [c(0), c(1), c(2), 1.0]
            });
            let flat = Flat { w, h, px: px.collect() };
            let d = format!("/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/{cs}");
            compare(&mut rng, &[(d, data)], &flat, None, 1e-6);
        }
    }
}

/// Cells of one, two and three samples, and of a few more: each is the sum that the definition says,
/// up to the last sample of the row, which has nothing after it.
#[test]
fn exact_averages_of_narrow_cells() {
    let mut rng = Rng(21);
    for (w, h, nc, bpc, cs) in [
        (257usize, 13usize, 3usize, 8usize, "DeviceRGB"),
        (301, 9, 1, 8, "DeviceGray"),
        (130, 7, 3, 16, "DeviceRGB"),
        (97, 5, 1, 16, "DeviceGray"),
        (33, 11, 4, 8, "DeviceCMYK"),
    ] {
        let bytes = bpc / 8;
        let data = rng.bytes(w * h * nc * bytes);
        let value = |p: &[u8]| p.iter().fold(0u32, |v, b| v << 8 | *b as u32) as f64 / ((1u32 << bpc) - 1) as f64;
        let px = data.chunks(nc * bytes).map(|p| {
            let c = |i: usize| value(&p[i * bytes..][..bytes]);
            match nc {
                1 => [c(0), c(0), c(0), 1.0],
                3 => [c(0), c(1), c(2), 1.0],
                _ => [0.0; 4],
            }
        });
        let flat = Flat { w, h, px: px.collect() };
        let d = format!("/Width {w}/Height {h}/BitsPerComponent {bpc}/ColorSpace/{cs}");
        let doc = document(&[(d.clone(), data)]);
        let img = load(&doc, 0).unwrap();
        for ow in [w + 3, w, w - 1, w * 3 / 4, w * 2 / 3, w / 2 + 1, w / 2, w * 2 / 5, w / 3 + 1, w / 3, w / 4, w / 7] {
            for src in [
                [0.0, 0.0, w as f64, h as f64],
                [0.3, 0.0, w as f64 - 0.6, h as f64],
                [-2.5, 1.25, w as f64 + 1.75, h as f64 - 0.5],
                [w as f64 * 0.5 + 0.2, 0.5, w as f64, h as f64 - 0.25],
            ] {
                let oh = 1 + rng.below(h + 2);
                let got = draw(&img, &doc, src, ow, oh);
                if nc == 4 {
                    // Inks go through the colour conversion, which is not what is looked at here: the
                    // same drawing a row at a time has to give the same sums.
                    let one = draw(&img, &doc, [src[0], 0.0, src[2], h as f64], ow, h);
                    let whole = draw(&img, &doc, [src[0], 0.0, src[2], h as f64], ow, 1);
                    for x in 0..ow {
                        for c in 0..4 {
                            let sum: f64 = (0..h).map(|y| one.data[(y * ow + x) * 4 + c] as f64).sum();
                            let v = whole.data[x * 4 + c] as f64;
                            assert!((sum / h as f64 - v).abs() < 1e-5, "{d} {src:?} {ow}: {x} {c}");
                        }
                    }
                } else {
                    check(&got, &reference(&flat, None, src, ow, oh), FINE, &format!("{d} {src:?} {ow}x{oh}"));
                }
            }
        }
    }
}

/// Enough rows and columns for several bands and whole accumulators.
#[test]
fn exact_averages_of_larger_images() {
    let mut rng = Rng(2);
    let (w, h) = (700, 1100);
    let data = rng.bytes(w * h * 3);
    let doc = document(&[(format!("/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/DeviceRGB"), data.clone())]);
    let img = load(&doc, 0).unwrap();
    let px = data.chunks(3).map(|p| [p[0] as f64 / 255.0, p[1] as f64 / 255.0, p[2] as f64 / 255.0, 1.0]);
    let flat = Flat { w, h, px: px.collect() };
    for (src, ow, oh) in [
        ([0.0, 0.0, 700.0, 1100.0], 7, 9),
        ([-13.7, -50.2, 800.0, 1200.5], 31, 40),
        ([0.0, 0.0, 700.0, 1100.0], 1, 1),
        ([100.25, 300.5, 130.75, 320.0], 200, 170),
    ] {
        // Rows and columns apart, or it would take too long.
        let (dx, dy) = ((src[2] - src[0]) / ow as f64, (src[3] - src[1]) / oh as f64);
        let over = |a: f64, d: f64, c: usize, i: usize| {
            ((a + d * (c + 1) as f64).min(i as f64 + 1.0) - (a + d * c as f64).max(i as f64)).max(0.0) / d
        };
        let mut rows = vec![[0.0f64; 4]; h * ow];
        for y in 0..h {
            for o in 0..ow {
                let from = (src[0] + dx * o as f64).floor().max(0.0) as usize;
                let to = ((src[0] + dx * (o + 1) as f64).ceil().max(0.0) as usize).min(w);
                for x in from..to {
                    let k = over(src[0], dx, o, x);
                    (0..4).for_each(|c| rows[y * ow + o][c] += k * flat.px[y * w + x][c]);
                }
            }
        }
        let mut want = vec![[0.0f64; 4]; oh * ow];
        for o in 0..oh {
            for y in 0..h {
                let k = over(src[1], dy, o, y);
                if k > 0.0 {
                    for x in 0..ow {
                        (0..4).for_each(|c| want[o * ow + x][c] += k * rows[y * ow + x][c]);
                    }
                }
            }
        }
        check(&draw(&img, &doc, src, ow, oh), &want, 1e-6, &format!("{src:?}"));
    }
}

#[test]
fn every_depth_space_and_decode() {
    let mut rng = Rng(3);
    let tint = "[/Separation/Spot/DeviceCMYK<</FunctionType 2/Domain[0 1]/C0[0 0 0 0]/C1[0.1 0.8 0.5 0.2]/N 1.5>>]";
    let spaces = [
        "/DeviceGray".to_string(),
        "/DeviceRGB".to_string(),
        "/DeviceCMYK".to_string(),
        "[/CalRGB<</WhitePoint[0.95 1 1.08]>>]".to_string(),
        "[/Lab<</WhitePoint[0.95 1 1.08]/Range[-100 100 -100 100]>>]".to_string(),
        "[/Indexed/DeviceRGB 3<ff0000 00ff00 0000ff 336699>]".to_string(),
        tint.to_string(),
    ];
    for spec in &spaces {
        // Read back through a document, as the crate does.
        let doc = document(&[(format!("/ColorSpace {spec}"), Vec::new())]);
        let Object::Stream(s) = doc.get(ObjRef { num: 3, generation: 0 }) else { panic!() };
        let cs = ColorSpace::load(&doc, s.dict.get(b"ColorSpace").unwrap(), None).unwrap();
        let nc = cs.ncomp();
        for bpc in [1u32, 2, 4, 8, 16] {
            let indexed = matches!(*cs, ColorSpace::Indexed { .. });
            if indexed && bpc == 16 {
                continue;
            }
            let max = (1u32 << bpc) - 1;
            let mut decodes = vec![None];
            if indexed {
                decodes.push(Some(vec![max as f64, 0.0]));
            } else {
                let mut inverted = Vec::new();
                let mut part = Vec::new();
                for i in 0..nc {
                    let (a, b) = cs.default_decode(i, bpc);
                    inverted.extend([b as f64, a as f64]);
                    part.extend([(a * 0.75 + b * 0.25) as f64, (a * 0.125 + b * 0.875) as f64]);
                }
                decodes.extend([Some(inverted), Some(part)]);
            }
            for decode in decodes {
                let (w, h) = (1 + rng.below(11), 1 + rng.below(6));
                let v: Vec<u32> = (0..w * h * nc).map(|_| rng.next() as u32 & max).collect();
                let range = |i: usize| match &decode {
                    Some(d) => (d[2 * i], d[2 * i + 1]),
                    None => (cs.default_decode(i, bpc).0 as f64, cs.default_decode(i, bpc).1 as f64),
                };
                let px = v.chunks(nc).map(|p| {
                    let c: Vec<f32> = (0..nc)
                        .map(|i| (range(i).0 + p[i] as f64 * (range(i).1 - range(i).0) / max as f64) as f32)
                        .collect();
                    let c = cs.to_rgb(&c).map(|v| v.clamp(0.0, 1.0) as f64);
                    [c[0], c[1], c[2], 1.0]
                });
                let flat = Flat { w, h, px: px.collect() };
                let mut d = format!("/Width {w}/Height {h}/BitsPerComponent {bpc}/ColorSpace {spec}");
                if let Some(x) = &decode {
                    let x: Vec<String> = x.iter().map(|v| v.to_string()).collect();
                    d += &format!("/Decode[{}]", x.join(" "));
                }
                compare(&mut rng, &[(d, pack(&v, w * nc, bpc))], &flat, None, FINE);
            }
        }
    }
}

#[test]
fn stencils() {
    let mut rng = Rng(4);
    for inverted in [false, true] {
        for _ in 0..30 {
            let (w, h) = (1 + rng.below(20), 1 + rng.below(9));
            let v: Vec<u32> = (0..w * h).map(|_| rng.next() as u32 & 1).collect();
            let on = |v: u32| if (v == 1) == inverted { 1.0 } else { 0.0 };
            let flat = Flat { w, h, px: v.iter().map(|&v| [0.2, 0.4, 0.9, on(v)]).collect() };
            let d = format!(
                "/Width {w}/Height {h}/ImageMask true{}",
                if inverted { "/Decode[1 0]" } else { "/BitsPerComponent 1" }
            );
            compare(&mut rng, &[(d.clone(), pack(&v, w, 1))], &flat, None, 1e-6);
            let img = load(&document(&[(d, Vec::new())]), 0).unwrap();
            assert!(img.is_mask && !img.has_alpha);
        }
    }
}

/// A random RGB image, and its reference.
fn picture(rng: &mut Rng, w: usize, h: usize) -> (Vec<u8>, Flat) {
    let data = rng.bytes(w * h * 3);
    let px = data.chunks(3).map(|p| [p[0] as f64 / 255.0, p[1] as f64 / 255.0, p[2] as f64 / 255.0, 1.0]);
    let flat = Flat { w, h, px: px.collect() };
    (data, flat)
}

fn opacity(w: usize, h: usize, a: impl Iterator<Item = f64>) -> Flat {
    Flat { w, h, px: a.map(|a| [0.0, 0.0, 0.0, a]).collect() }
}

#[test]
fn soft_masks() {
    let mut rng = Rng(5);
    for round in 0..60 {
        let (w, h) = (1 + rng.below(9), 1 + rng.below(9));
        let (data, flat) = picture(&mut rng, w, h);
        // Half of the times on the same grid, and some on a much finer one.
        let (mw, mh) = match round % 6 {
            1 => (1 + rng.below(500), 1 + rng.below(40)),
            3 | 5 => (1 + rng.below(13), 1 + rng.below(13)),
            _ => (w, h),
        };
        let bpc = [1u32, 2, 4, 8, 16][round % 5];
        let max = (1u32 << bpc) - 1;
        let v: Vec<u32> = (0..mw * mh).map(|_| rng.next() as u32 & max).collect();
        let inverted = round % 3 == 0;
        let a = v.iter().map(|&v| {
            let a = v as f64 / max as f64;
            if inverted { 1.0 - a } else { a }
        });
        let mask = opacity(mw, mh, a);
        let base = format!("/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/DeviceRGB");
        // Its own mask, which is itself, counts for nothing.
        let soft = format!(
            "/Width {mw}/Height {mh}/BitsPerComponent {bpc}/ColorSpace/DeviceGray/SMask 4 0 R{}",
            if inverted { "/Decode[1 0]" } else { "" }
        );
        let streams = [(base + "/SMask 4 0 R", data), (soft, pack(&v, mw, bpc))];
        compare(&mut rng, &streams, &flat, Some(&mask), FINE);
        assert!(load(&document(&streams), 0).unwrap().has_alpha);
    }
}

#[test]
fn matte() {
    let mut rng = Rng(6);
    for round in 0..40 {
        let (w, h) = (1 + rng.below(9), 1 + rng.below(9));
        let k = if round % 2 == 0 { 1 } else { 2 };
        let m = [0.25, 0.5, 1.0];
        // Opacities that are not tiny, and colours that come out whole after blending with the matte.
        let av: Vec<u32> = (0..w * h * k * k).map(|_| 13107 * (1 + rng.below(5) as u32)).collect();
        let mask = opacity(w * k, h * k, av.iter().map(|&a| a as f64 / 65535.0));
        let (_, mut flat) = picture(&mut rng, w, h);
        let mut raw = Vec::new();
        for (i, p) in flat.px.iter_mut().enumerate() {
            let a = mask.px[(i / w * k) * w * k + i % w * k][3];
            for c in 0..3 {
                raw.push(((m[c] + a * (p[c] - m[c])) * 65535.0).round() as u32);
            }
        }
        // A finer mask has the same opacity all over each sample.
        let av: Vec<u32> = (0..h * k)
            .flat_map(|y| (0..w * k).map(move |x| (y / k * k, x / k * k)))
            .map(|(y, x)| av[y * w * k + x])
            .collect();
        let mask = opacity(w * k, h * k, av.iter().map(|&a| a as f64 / 65535.0));
        let base = format!("/Width {w}/Height {h}/BitsPerComponent 16/ColorSpace/DeviceRGB/SMask 4 0 R");
        let soft =
            format!("/Width {}/Height {}/BitsPerComponent 16/ColorSpace/DeviceGray/Matte[0.25 0.5 1]", w * k, h * k);
        let streams = [(base, pack(&raw, w * 3, 16)), (soft, pack(&av, w * k, 16))];
        compare(&mut rng, &streams, &flat, Some(&mask), 2.0 * FINE);
    }
}

#[test]
fn stencil_masks() {
    let mut rng = Rng(7);
    for round in 0..40 {
        let (w, h) = (1 + rng.below(9), 1 + rng.below(9));
        let (data, flat) = picture(&mut rng, w, h);
        let (mw, mh) = if round % 2 == 0 { (w, h) } else { (1 + rng.below(20), 1 + rng.below(20)) };
        let v: Vec<u32> = (0..mw * mh).map(|_| rng.next() as u32 & 1).collect();
        let inverted = round % 4 < 2;
        let mask = opacity(mw, mh, v.iter().map(|&v| ((v == 1) == inverted) as u32 as f64));
        let base = format!("/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/DeviceRGB/Mask 4 0 R");
        let d = format!(
            "/Width {mw}/Height {mh}/BitsPerComponent 1/ImageMask true{}",
            if inverted { "/Decode[1 0]" } else { "" }
        );
        compare(&mut rng, &[(base, data), (d, pack(&v, mw, 1))], &flat, Some(&mask), FINE);
    }
}

#[test]
fn colour_keys() {
    let mut rng = Rng(8);
    for bpc in [1u32, 2, 4, 8, 16] {
        for (nc, cs) in [(1, "DeviceGray"), (3, "DeviceRGB")] {
            let max = (1u32 << bpc) - 1;
            let (w, h) = (1 + rng.below(12), 1 + rng.below(9));
            // Few values, so that there are hits. The ranges are on them as they are, before /Decode.
            let few: Vec<u32> = (0..2).map(|_| rng.next() as u32 & max).collect();
            let v: Vec<u32> = (0..w * h * nc).map(|_| few[rng.below(2)]).collect();
            let hit = |p: &[u32]| p.iter().all(|&c| c == few[0]);
            let px = v.chunks(nc).map(|p| {
                let c = |i: usize| 1.0 - p[i % nc] as f64 / max as f64;
                [c(0), c(1), c(2), if hit(p) { 0.0 } else { 1.0 }]
            });
            let flat = Flat { w, h, px: px.collect() };
            let d = format!(
                "/Width {w}/Height {h}/BitsPerComponent {bpc}/ColorSpace/{cs}/Decode[{}]/Mask[{}]",
                "1 0 ".repeat(nc),
                format!("{0} {0} ", few[0]).repeat(nc)
            );
            let streams = [(d, pack(&v, w * nc, bpc))];
            assert!(load(&document(&streams), 0).unwrap().has_alpha);
            compare(&mut rng, &streams, &flat, None, FINE);
        }
    }
}

/// Masks that are missing, broken or make no sense are as if they were not there.
#[test]
fn broken_masks() {
    let mut rng = Rng(9);
    let (data, flat) = picture(&mut rng, 4, 3);
    let base = "/Width 4/Height 3/BitsPerComponent 8/ColorSpace/DeviceRGB";
    for (mask, other) in [
        ("/SMask 99 0 R", ""),
        ("/SMask 4 0 R", "/Width 4/Height 0/BitsPerComponent 8/ColorSpace/DeviceGray"),
        ("/SMask 4 0 R", "/Width 4/Height 3/BitsPerComponent 7/ColorSpace/DeviceGray"),
        ("/SMask 4 0 R", "/Width 4/Height 3/BitsPerComponent 8/ColorSpace/DeviceGray/Filter/DCTDecode"),
        ("/SMask 4 0 R", "/Width 4/Height 3/BitsPerComponent 8/ColorSpace/DeviceGray/Filter/JPXDecode"),
        ("/SMask/Name", ""),
        ("/Mask 4 0 R", "/Width 4/Height 3/BitsPerComponent 8/ColorSpace/DeviceGray"),
        ("/Mask[]", ""),
        ("/Mask[1 2]", ""),
        ("/Mask[(a) 2 3 4 5 6]", ""),
    ] {
        let streams = [(format!("{base}{mask}"), data.clone()), (other.to_string(), b"nothing".to_vec())];
        compare(&mut rng, &streams, &flat, None, 1e-6);
    }
}

#[test]
fn inline_images() {
    let doc = document(&[]);
    let get = |s: &str| {
        let d = document(&[(s.to_string(), Vec::new())]);
        let Object::Stream(s) = d.get(ObjRef { num: 3, generation: 0 }) else { panic!() };
        s.dict.clone()
    };
    let all = [0.0, 0.0, 2.0, 2.0];
    let want = |v: [f64; 4]| v.map(|v| [v, v, v, 1.0]);
    let d = get("/W 2/H 2/BPC 8/CS/G/F/AHx/D[1 0]/I true");
    let img = Image::load_inline(&doc, &d, b"00 ff 33 66>", None).unwrap();
    assert!(img.interpolate && !img.is_mask);
    check(&draw(&img, &doc, all, 2, 2), &want([1.0, 0.0, 0.8, 0.6]), 1e-6, "hex");
    // Palette, filters in a chain, and the long names.
    let d = get("/Width 2/H 2/BitsPerComponent 1/CS[/I/RGB 1<000000ffffff>]/F[/A85/RL]");
    let img = Image::load_inline(&doc, &d, &ascii85(&[1, 0x40, 0x80, 128]), None).unwrap();
    check(&draw(&img, &doc, all, 2, 2), &want([0.0, 1.0, 1.0, 0.0]), FINE, "palette");
    let d = get("/W 2/H 2/IM true/D[1 0]");
    let img = Image::load_inline(&doc, &d, &[0x40, 0x80], None).unwrap();
    assert!(img.is_mask);
    let c = [0.2, 0.4, 0.9, 1.0];
    check(&draw(&img, &doc, all, 2, 2), &[[0.0; 4], c, c, [0.0; 4]], 1e-6, "stencil");
    // A space from the resources, and a predictor.
    let res = get("/ColorSpace<</Mine[/Indexed/DeviceGray 2<0033ff>]>>");
    let d = get("/W 2/H 2/BPC 8/CS/Mine/F/Fl/DP<</Predictor 12/Columns 2>>");
    let img = Image::load_inline(&doc, &d, &zlib(&[2, 0, 1, 2, 2, 1]), Some(&res)).unwrap();
    check(&draw(&img, &doc, all, 2, 2), &want([0.0, 0.2, 1.0, 1.0]), FINE, "resources");
}

fn ascii85(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for c in data.chunks(4) {
        let mut b = [0u8; 4];
        b[..c.len()].copy_from_slice(c);
        let mut v = u32::from_be_bytes(b);
        let mut d = [0u8; 5];
        for x in d.iter_mut().rev() {
            *x = b'!' + (v % 85) as u8;
            v /= 85;
        }
        out.extend(&d[..c.len() + 1]);
    }
    out.extend(b"~>");
    out
}

/// A zlib stream of stored blocks.
fn zlib(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let n = data.chunks(65535).len();
    for (i, c) in data.chunks(65535).enumerate() {
        out.push((i + 1 == n) as u8);
        out.extend((c.len() as u16).to_le_bytes());
        out.extend((!(c.len() as u16)).to_le_bytes());
        out.extend(c);
    }
    out.extend([0; 4]);
    out
}

#[test]
fn truncated_data() {
    let mut rng = Rng(10);
    let (w, h) = (7, 5);
    let (data, flat) = picture(&mut rng, w, h);
    for keep in [0, 1, 20, 21, 22, 50, 63, 104] {
        // Rows that are there in part are completed with black; those that are not are transparent.
        let mut flat = flat.clone();
        for (i, p) in flat.px.iter_mut().enumerate() {
            for c in 0..3 {
                if i * 3 + c >= keep {
                    p[c] = 0.0;
                }
            }
            if i / w * w * 3 >= keep {
                p[3] = 0.0;
            }
        }
        let d = format!("/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/DeviceRGB");
        compare(&mut rng, &[(d.clone(), data[..keep].to_vec())], &flat, None, 1e-6);
        // Compressed, and cut there.
        let mut z = zlib(&data);
        z.truncate(7 + keep);
        compare(&mut rng, &[(d.clone() + "/Filter/FlateDecode", z)], &flat, None, 1e-6);
        // As a mask, what is missing hides.
        let gone = opacity(w, h, (0..w * h).map(|i| if i < keep { 1.0 } else { 0.0 }));
        let (data, flat) = picture(&mut rng, w, h);
        let m = format!("/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/DeviceGray");
        compare(&mut rng, &[(d + "/SMask 4 0 R", data), (m, vec![255; keep.min(w * h)])], &flat, Some(&gone), FINE);
    }
    // A stencil: the rest is not painted.
    for (extra, on) in [("", 0u8), ("/Decode[1 0]", 255)] {
        let doc = document(&[(format!("/Width 16/Height 3/ImageMask true{extra}"), vec![on; 3])]);
        let got = draw(&load(&doc, 0).unwrap(), &doc, [0.0, 0.0, 16.0, 3.0], 2, 3);
        let a: Vec<f32> = got.data.chunks(4).map(|p| p[3]).collect();
        assert_eq!(a, [1.0, 1.0, 1.0, 0.0, 0.0, 0.0]);
    }
}

#[test]
fn hostile_dictionaries() {
    let whole = |d: &str, data: &[u8]| {
        let doc = document(&[(d.to_string(), data.to_vec())]);
        let t = Instant::now();
        let img = load(&doc, 0);
        let mut n = 0;
        if let Some(img) = &img {
            let (w, h) = (img.width as f64, img.height as f64);
            for src in [[0.0, 0.0, w, h], [-1.0, -1.0, 3.0, 3.0], [w - 1.0, h - 1.0, w + 1.0, h + 1.0]] {
                n += img.render(&doc, src, 5, 5, [0.0; 3], Some(t + Duration::from_secs(5))).is_some() as u32;
            }
        }
        assert!(t.elapsed() < Duration::from_secs(8), "{d}");
        (img.is_some(), n)
    };
    let gray = "/BitsPerComponent 8/ColorSpace/DeviceGray";
    for d in [
        "",
        "/Width 0/Height 5/BitsPerComponent 8/ColorSpace/DeviceGray",
        "/Width 5/Height -5/BitsPerComponent 8/ColorSpace/DeviceGray",
        "/Width 5/BitsPerComponent 8/ColorSpace/DeviceGray",
        "/Width 5/Height 5/BitsPerComponent 3/ColorSpace/DeviceGray",
        "/Width 5/Height 5/BitsPerComponent 0/ColorSpace/DeviceGray",
        "/Width 5/Height 5/BitsPerComponent 4294967304/ColorSpace/DeviceGray",
        "/Width 2147483647/Height 2147483647/BitsPerComponent 16/ColorSpace/DeviceCMYK",
        "/Width 99999999999/Height 1/BitsPerComponent 8/ColorSpace/DeviceGray",
        "/Width/Name/Height[1]/BitsPerComponent 8/ColorSpace/DeviceGray",
        "/Width 2147483647/Height 2147483647/ImageMask true",
        "/Width 2147483647/Height 9/ImageMask true/Filter/CCITTFaxDecode",
        "/Filter/DCTDecode",
        "/Filter/JPXDecode",
    ] {
        assert!(!whole(d, b"0123456789").0, "{d}");
    }
    // Huge, with next to nothing inside.
    for d in [
        format!("/Width 16777216/Height 2147483647/ImageMask true"),
        format!("/Width 65535/Height 2147483647{gray}"),
        format!("/Width 16000000/Height 200000000{gray}"),
        format!("/Width 65535/Height 2147483647{gray}/Filter/FlateDecode"),
        format!("/Width 65535/Height 2147483647{gray}/Filter/FlateDecode/DecodeParms<</Predictor 15/Columns 65535>>"),
        format!("/Width 65535/Height 2147483647/ImageMask true/Filter/CCITTFaxDecode/DecodeParms<</K -1>>"),
        format!("/Width 65535/Height 2147483647{gray}/Filter/RunLengthDecode"),
        format!("/Width 3/Height 3{gray}/Filter/FlateDecode/DecodeParms<</Predictor 15/Columns 2147483647/Colors 77>>"),
        format!("/Width 3/Height 3{gray}/Filter[/FlateDecode/Nonsense/LZWDecode/ASCII85Decode]"),
        format!("/Width 3/Height 3/BitsPerComponent 8/ColorSpace/Nonsense"),
        format!("/Width 3/Height 3/BitsPerComponent 8/ColorSpace[/Indexed/DeviceRGB 255<00>]"),
        format!("/Width 3/Height 3{gray}/Decode[(x)]"),
        format!("/Width 3/Height 3{gray}/Decode[1e300 -1e300]"),
        format!("/Width 3/Height 3{gray}/SMask 3 0 R/Mask 3 0 R"),
    ] {
        whole(&d, &zlib(b"0123456789"));
        whole(&d, b"");
    }
    // Most of it missing, and the rest there to be seen.
    let (ok, n) = whole(&format!("/Width 30000/Height 2147483647{gray}"), &[200; 30000]);
    assert!(ok && n == 3);
}

#[test]
fn odd_requests() {
    let doc = document(&[("/Width 2/Height 2/BitsPerComponent 8/ColorSpace/DeviceGray".into(), vec![255; 4])]);
    let img = load(&doc, 0).unwrap();
    let all = [0.0, 0.0, 2.0, 2.0];
    let go = |src: [f64; 4], w, h| img.render(&doc, src, w, h, [0.0; 3], None);
    assert!(go(all, 0, 5).is_none() && go(all, 5, 0).is_none());
    assert!(go(all, u32::MAX, u32::MAX).is_none());
    assert!(go([1.0, 0.0, 1.0, 2.0], 2, 2).is_none());
    assert!(go([f64::NAN, 0.0, 1.0, 2.0], 2, 2).is_none());
    assert!(go([0.0, 0.0, f64::INFINITY, 2.0], 2, 2).is_none());
    // Outside, and so far away or so close that nothing can be seen.
    for src in [[5.0, 5.0, 6.0, 6.0], [-9.0, 0.0, 0.0, 2.0], [-1e14, -1e14, 1e14, 1e14]] {
        let p = go(src, 3, 3).unwrap();
        assert!(p.data.iter().all(|v| *v < 1e-6), "{src:?}");
    }
    let p = go([1.0, 1.0, 1.0 + 1e-12, 1.0 + 1e-12], 3, 3).unwrap();
    assert!(p.data.iter().all(|v| (*v - 1.0).abs() < 1e-3), "{:?}", p.data);
    assert!(img.render(&doc, all, 2, 2, [0.0; 3], Some(Instant::now())).is_none());
}

#[test]
fn kept_and_shared() {
    fn both<T: Send + Sync>() {}
    both::<Image>();
    let mut rng = Rng(11);
    let (data, flat) = picture(&mut rng, 40, 30);
    let doc = document(&[(
        "/Width 40/Height 30/BitsPerComponent 8/ColorSpace/DeviceRGB/Filter/FlateDecode".into(),
        zlib(&data),
    )]);
    let img = load(&doc, 0).unwrap();
    assert!(!img.base.is_cached());
    std::thread::scope(|s| {
        for t in 0..4 {
            let (img, doc, flat) = (&img, &doc, &flat);
            s.spawn(move || {
                let mut rng = Rng(100 + t);
                for _ in 0..20 {
                    let src = rng.rect(40, 30);
                    check(&draw(img, doc, src, 6, 5), &reference(flat, None, src, 6, 5), 1e-6, "shared");
                }
            });
        }
    });
    assert!(img.base.is_cached());
}

/// A JPEG and a fax image made elsewhere would only prove that their crates work: here it is enough that
/// they are reached, with a fax row of eight white pixels and one of eight black ones.
#[test]
fn fax() {
    // Group 3, one-dimensional: 8 white (10011), then 0 white (00110101) and 8 black (000101).
    let bits = "10011".to_string() + "00110101" + "000101";
    let v: Vec<u32> = bits.bytes().map(|b| (b - b'0') as u32).collect();
    for (black, stencil) in [(false, false), (true, false), (false, true)] {
        let d = format!(
            "/Width 8/Height 2/BitsPerComponent 1/Filter/CCITTFaxDecode/DecodeParms<</K 0/Columns 8/Rows 2/BlackIs1 \
             {black}>>{}",
            if stencil { "/ImageMask true" } else { "/ColorSpace/DeviceGray" }
        );
        let doc = document(&[(d, pack(&v, v.len(), 1))]);
        let got = draw(&load(&doc, 0).unwrap(), &doc, [0.0, 0.0, 8.0, 2.0], 1, 2);
        let (w, b) = ([1.0; 4], [0.0, 0.0, 0.0, 1.0]);
        let want = match (black, stencil) {
            // Black is 0, and 0 paints.
            (_, true) => [[0.0; 4], [0.2, 0.4, 0.9, 1.0]],
            (false, _) => [w, b],
            (true, _) => [b, w],
        };
        check(&got, &want, 1e-6, "fax");
    }
}

// Streaming.

const LEN_BASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];

/// Code lengths of a Huffman code for `freq`, none over `max`.
fn code_lengths(freq: &[u32], max: u8) -> Vec<u8> {
    let mut freq = freq.to_vec();
    loop {
        let mut lens = vec![0u8; freq.len()];
        let mut nodes: Vec<(u32, Vec<usize>)> =
            freq.iter().enumerate().filter(|f| *f.1 > 0).map(|(i, &f)| (f, vec![i])).collect();
        if nodes.len() == 1 {
            lens[nodes[0].1[0]] = 1;
        }
        while nodes.len() > 1 {
            nodes.sort_by(|a, b| b.0.cmp(&a.0));
            let (a, b) = (nodes.pop().unwrap(), nodes.pop().unwrap());
            let all = [a.1, b.1].concat();
            all.iter().for_each(|&i| lens[i] += 1);
            nodes.push((a.0 + b.0, all));
        }
        if lens.iter().all(|&l| l <= max) {
            return lens;
        }
        freq.iter_mut().filter(|f| **f > 0).for_each(|f| *f = *f / 2 + 1);
    }
}

fn codes(lens: &[u8]) -> Vec<(u32, u32)> {
    let mut out = vec![(0, 0); lens.len()];
    let mut code = 0u32;
    for l in 1..=15u8 {
        for (s, _) in lens.iter().enumerate().filter(|x| *x.1 == l) {
            out[s] = (code.reverse_bits() >> (32 - l as u32), l as u32);
            code += 1;
        }
        code <<= 1;
    }
    out
}

#[derive(Default)]
struct Enc {
    out: Vec<u8>,
    buf: u64,
    n: u32,
}

impl Enc {
    fn put(&mut self, v: u32, n: u32) {
        self.buf |= (v as u64) << self.n;
        self.n += n;
        while self.n >= 8 {
            self.out.push(self.buf as u8);
            self.buf >>= 8;
            self.n -= 8;
        }
    }

    /// A block of `(literal, 0)` and `(length, distance)` tokens, with a code of its own.
    fn block(&mut self, tokens: &[(u16, u16)], last: bool) {
        let sym = |v: u16, base: &[u16]| base.iter().rposition(|&b| b <= v).unwrap();
        // Extra bits: the gap to the next code.
        let extra = |s: usize, base: &[u16]| base.get(s + 1).map_or(13, |n| (n - base[s]).ilog2());
        let len_extra = |s: usize| {
            if s == 28 {
                0
            } else if s == 27 {
                5
            } else {
                extra(s, &LEN_BASE)
            }
        };
        let (mut lf, mut df) = (vec![0u32; 286], vec![0u32; 30]);
        lf[256] = 1;
        for &(a, d) in tokens {
            if d == 0 {
                lf[a as usize] += 1;
            } else {
                lf[257 + sym(a, &LEN_BASE)] += 1;
                df[sym(d, &DIST_BASE)] += 1;
            }
        }
        let (ll, dl) = (code_lengths(&lf, 15), code_lengths(&df, 15));
        let all = [&ll[..], &dl[..]].concat();
        let mut pf = vec![0u32; 19];
        all.iter().for_each(|&l| pf[l as usize] += 1);
        let pl = code_lengths(&pf, 7);
        self.put(last as u32 | 2 << 1, 3);
        self.put(286 - 257, 5);
        self.put(30 - 1, 5);
        self.put(19 - 4, 4);
        for o in [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15] {
            self.put(pl[o] as u32, 3);
        }
        let pc = codes(&pl);
        all.iter().for_each(|&l| self.put(pc[l as usize].0, pc[l as usize].1));
        let (lc, dc) = (codes(&ll), codes(&dl));
        for &(a, d) in tokens {
            if d == 0 {
                self.put(lc[a as usize].0, lc[a as usize].1);
            } else {
                let s = sym(a, &LEN_BASE);
                self.put(lc[257 + s].0, lc[257 + s].1);
                self.put((a - LEN_BASE[s]) as u32, len_extra(s));
                let s = sym(d, &DIST_BASE);
                self.put(dc[s].0, dc[s].1);
                self.put((d - DIST_BASE[s]) as u32, extra(s, &DIST_BASE));
            }
        }
        self.put(lc[256].0, lc[256].1);
    }
}

/// Compresses for real, if not well: the last place where the same four bytes were seen.
fn deflate(data: &[u8], tokens_per_block: usize, stored: bool) -> Vec<u8> {
    let mut e = Enc { out: vec![0x78, 0x9c], ..Default::default() };
    let mut seen = vec![usize::MAX; 1 << 14];
    let mut at = 0;
    let mut n = 0;
    while at < data.len() {
        let mut toks = Vec::new();
        while at < data.len() && toks.len() < tokens_per_block {
            let mut len = 0;
            if at + 4 <= data.len() {
                let key = u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
                let slot = &mut seen[(key.wrapping_mul(0x9e37_79b1) >> 18) as usize];
                let from = std::mem::replace(slot, at);
                if from != usize::MAX && at - from <= 32768 {
                    len = data[at..].iter().zip(&data[from..]).take(258).take_while(|(a, b)| a == b).count();
                }
                if len >= 4 {
                    toks.push((len as u16, (at - from) as u16));
                    at += len;
                }
            }
            if len < 4 {
                toks.push((data[at] as u16, 0));
                at += 1;
            }
        }
        n += 1;
        e.block(&toks, at == data.len());
        if stored && n % 3 == 0 && at < data.len() {
            // A block of another kind in between.
            let c = &data[at..(at + 700).min(data.len())];
            let last = at + c.len() == data.len();
            e.put(last as u32, 3);
            e.put(0, (8 - e.n) % 8);
            e.put(c.len() as u32, 16);
            e.put(!(c.len() as u32) & 0xffff, 16);
            c.iter().for_each(|&b| e.put(b as u32, 8));
            at += c.len();
        }
    }
    e.put(0, 7);
    e.out.extend([0; 4]);
    e.out
}

#[test]
fn the_encoder_works() {
    let data: Vec<u8> = (0..50000u32).map(|i| ((i * i) >> 9) as u8 & 0xf3).collect();
    for stored in [false, true] {
        let z = deflate(&data, 2000, stored);
        assert!(z.len() < data.len());
        assert!(h1_core::inflate::inflate(&z, true, 0, 1 << 20) == (data.clone(), true));
    }
}

/// Rows with these filters, of an image that is smooth in parts and has flat areas in others.
fn filtered(rng: &mut Rng, p: &PredictorParams, rows: usize, filters: &[u8]) -> Vec<u8> {
    let n = p.row_bytes();
    let bpp = p.bpp();
    let png = p.predictor > 2;
    let mut out = Vec::new();
    let mut above = vec![0u8; n];
    for y in 0..rows {
        let cur: Vec<u8> = (0..n)
            .map(|i| match (i / 700 + y / 40) % 3 {
                0 => (i / 9 + y * 2) as u8 & 0xfe | (rng.next() & 1) as u8,
                1 => 77,
                _ => (rng.next() & 0x1f) as u8,
            })
            .collect();
        if png {
            let f = filters[rng.below(filters.len())];
            out.push(f);
            for i in 0..n {
                let (a, b) = (if i < bpp { 0 } else { cur[i - bpp] as i32 }, above[i] as i32);
                let c = if i < bpp { 0 } else { above[i - bpp] as i32 };
                let q = a + b - c;
                let (pa, pb, pc) = ((q - a).abs(), (q - b).abs(), (q - c).abs());
                let paeth = if pa <= pb && pa <= pc {
                    a
                } else if pb <= pc {
                    b
                } else {
                    c
                };
                let guess = match f {
                    1 => a,
                    2 => b,
                    3 => (a + b) / 2,
                    4 => paeth,
                    _ => 0,
                };
                out.push(cur[i].wrapping_sub(guess as u8));
            }
            above = cur;
        } else {
            out.extend(cur);
        }
    }
    out
}

/// Streams `z` under several ways to cut the work, and compares with the same image in memory.
fn stream_like_memory(z: &[u8], p: PredictorParams, cs: usize, w: u32, h: u32, src: [f64; 4], out: (u32, u32)) {
    let conv = |cs| convert::Converter::new(&ColorSpace::device(cs), p.bpc, None, None);
    let stride = conv(cs).packing.stride(w);
    let samples = |body| Samples::plain(body, w, h, conv(cs));
    let plain = unfilter::unpredict(h1_core::inflate::inflate(z, true, 0, 1 << 30).0, &p);
    let total = (stride * h as usize).min(plain.len());
    let memory = samples(Body::Bytes(Cow::Owned(plain[..total].to_vec())));
    let mut want = vec![0.0f32; (out.0 * out.1 * 4) as usize];
    paint(&Painter::new(&memory, src, out.0, out.1, [0.0; 3]), &memory, &mut want, None).unwrap();
    let flate = samples(Body::Flate { data: Cow::Borrowed(z), predictor: p });
    let small = |threads, piece, most, most_marked| Cuts { threads, piece, most, most_marked, look: 3000 };
    for cuts in [
        Cuts::new(1),
        Cuts::new(3),
        small(1, 30_000, 100_000, 50_000),
        small(4, 30_000, 200_000, 100_000),
        small(3, 100_000, 60_000, 50_000),
        small(4, 60_000, 70_000, 10_000),
        small(7, 5_000, 300_000, 40_000),
    ] {
        let mut got = vec![0.0f32; want.len()];
        let painter = Painter::new(&flate, src, out.0, out.1, [0.0; 3]);
        let canvas = Canvas::new(&painter, &mut got);
        let r = stream::run(&painter, &flate, z, &p, &canvas, cuts, None);
        assert!(r.is_some());
        drop(canvas);
        for (i, (a, b)) in got.iter().zip(&want).enumerate() {
            assert!((a - b).abs() < 1e-6, "{p:?} {w}x{h} {src:?} {out:?}, {} threads: {i}: {a} {b}", cuts.threads);
        }
    }
}

#[test]
fn streaming_gives_the_same() {
    let mut rng = Rng(12);
    let shapes =
        [(3u32, 8u32, 401u32, 300usize), (1, 1, 5003, 700), (3, 16, 150, 333), (4, 8, 1, 60_000), (1, 8, 200_001, 4)];
    for (i, (colors, bpc, w, rows)) in shapes.into_iter().enumerate() {
        for (predictor, filters) in
            [(15, &[0u8, 1, 2, 3, 4][..]), (12, &[2]), (14, &[4]), (11, &[1]), (2, &[]), (1, &[])]
        {
            let p = PredictorParams { predictor, colors, bpc, columns: w };
            let data = filtered(&mut rng, &p, rows, filters);
            let z = deflate(&data, 1500 + 3000 * i, predictor % 2 == 0);
            let (fw, fh) = (w as f64, rows as f64);
            let nc = colors as usize;
            stream_like_memory(&z, p, nc, w, rows as u32, [0.0, 0.0, fw, fh], (11, 13));
            // Enlarged, with part of it outside; and of an image that should have had more rows.
            stream_like_memory(&z, p, nc, w, rows as u32, [-1.5, fh * 0.3, fw * 0.4, fh * 0.31 + 1.0], (9, 40));
            stream_like_memory(&z, p, nc, w, rows as u32 + 37, [0.0, -9.0, fw, fh + 50.0], (5, 70));
            // Cut or spoiled.
            stream_like_memory(&z[..z.len() * 2 / 3], p, nc, w, rows as u32, [0.0, 0.0, fw, fh], (6, 31));
            let mut bad = z.clone();
            bad[z.len() / 2..][..40].fill(0xa5);
            stream_like_memory(&bad, p, nc, w, rows as u32, [0.0, 0.0, fw, fh], (6, 31));
        }
    }
}

#[test]
fn streaming_keeps_to_the_deadline() {
    let mut rng = Rng(13);
    let p = PredictorParams { predictor: 15, colors: 3, bpc: 8, columns: 300 };
    let z = deflate(&filtered(&mut rng, &p, 2000, &[4]), 4000, false);
    let conv = convert::Converter::new(&ColorSpace::device(3), 8, None, None);
    let s = Samples::plain(Body::Flate { data: Cow::Borrowed(&z), predictor: p }, 300, 2000, conv);
    let painter = Painter::new(&s, [0.0, 0.0, 300.0, 2000.0], 5, 5, [0.0; 3]);
    let mut out = vec![0.0; 100];
    let canvas = Canvas::new(&painter, &mut out);
    assert!(stream::run(&painter, &s, &z, &p, &canvas, Cuts::new(3), Some(Instant::now())).is_none());
}

/// Images over the threshold, from their dictionary to the pixels: they are not kept, and the masks go
/// with them.
#[test]
fn large_images_are_streamed() {
    let (w, h) = (9000u32, 8000u32);
    let mut data = Vec::with_capacity((w as usize + 1) * h as usize);
    for y in 0..h {
        data.push(if y % 5 == 0 { 0 } else { 2 });
        let v = if y % 5 == 0 { 100u8 } else { (y % 5 == 1) as u8 * 50 };
        data.extend(std::iter::repeat_n(v, w as usize));
    }
    // 100 in one row and 150 in the other four: what is drawn below takes in whole groups of five.
    let grey = 140.0 / 255.0;
    let z = deflate(&data, 3000, false);
    drop(data);
    let d = format!(
        "/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/DeviceGray/Filter/FlateDecode/DecodeParms<</Predictor \
         15/Columns {w}>>"
    );
    let half = [255u8, 0, 51, 255];
    let doc = document(&[
        (d.clone(), z.clone()),
        (d.clone() + "/SMask 5 0 R", z.clone()),
        ("/Width 2/Height 2/BitsPerComponent 8/ColorSpace/DeviceGray".into(), half.to_vec()),
        (d + "/Mask[0 120]", z),
    ]);
    let img = load(&doc, 0).unwrap();
    let all = [0.0, 0.0, w as f64, h as f64];
    let got = draw(&img, &doc, all, 4, 8);
    check(&got, &[[grey, grey, grey, 1.0]; 32], 1e-6, "large");
    assert!(!img.base.is_cached());
    let got = draw(&img, &doc, [-9000.0, -1600.0, 18000.0, 6400.0], 3, 5);
    for (i, p) in got.data.chunks(4).enumerate() {
        let a = (i % 3 == 1 && i > 2) as u32 as f64;
        check(&Pixmap { width: 1, height: 1, data: p.to_vec() }, &[[grey * a, grey * a, grey * a, a]], 1e-6, "around");
    }
    let got = draw(&load(&doc, 1).unwrap(), &doc, all, 2, 2);
    let want: Vec<[f64; 4]> =
        half.iter().map(|&a| a as f64 / 255.0).map(|a| [grey * a, grey * a, grey * a, a]).collect();
    check(&got, &want, FINE, "large with a mask");
    let c = 0.8 * 150.0 / 255.0;
    let got = draw(&load(&doc, 3).unwrap(), &doc, all, 2, 2);
    check(&got, &[[c, c, c, 0.8]; 4], FINE, "large with a colour key");
}

/// The average colour times the average opacity, for when there is no other way.
#[test]
fn opacity_on_its_own() {
    let mut rng = Rng(14);
    let bytes = rng.bytes(35);
    let conv = convert::Converter::new(&ColorSpace::device(1), 8, None, None);
    let mut s = Samples::plain(Body::Bytes(Cow::Borrowed(&bytes)), 7, 5, conv);
    s.role = Role::Opacity;
    let flat = opacity(7, 5, bytes.iter().map(|&b| b as f64 / 255.0));
    for _ in 0..20 {
        let src = rng.rect(7, 5);
        let mut out = vec![0.0; 4 * 12];
        paint(&Painter::new(&s, src, 4, 3, [0.0; 3]).opacity(), &s, &mut out, None).unwrap();
        check(&Pixmap { width: 4, height: 3, data: out }, &reference(&flat, None, src, 4, 3), FINE, "opacity");
    }
}

/// Rows of 16 bits reach the accumulators as they are.
#[test]
fn rows_of_every_format() {
    let raw = [0x12, 0x34, 0xff, 0xff, 0x00, 0x01];
    let conv = convert::Converter::new(&ColorSpace::device(1), 16, None, None);
    let mut s = convert::Scratch::default();
    let Row::U16(r) = conv.row(&raw, 0, 3, &mut s) else { panic!() };
    assert_eq!(r, [0x1234, 0xffff, 1]);
    let conv = convert::Converter::new(&ColorSpace::device(3), 8, None, None);
    let Row::U8(r) = conv.row(&raw, 1, 2, &mut s) else { panic!() };
    assert_eq!(r, [0xff, 0x00, 0x01]);
}

// Image codecs. What they decode to is their own business: here, what is made of it.

macro_rules! sample {
    ($krate:literal, $name:literal) => {
        include_bytes!(concat!("../../", $krate, "/tests/data/", $name))
    };
}

/// What an image of `nc` components should look like, in a device colour space, before /Decode.
fn flat_of(data: &[u8], w: u32, h: u32, nc: usize, inverted: bool, alpha: Option<&[u8]>) -> Flat {
    let cs = ColorSpace::device(nc);
    let px = data.chunks(nc).enumerate().map(|(i, p)| {
        let c: Vec<f32> = p.iter().map(|&v| if inverted { 255 - v } else { v } as f32 / 255.0).collect();
        let c = cs.to_rgb(&c).map(|v| v as f64);
        [c[0], c[1], c[2], alpha.map_or(1.0, |a| a[i] as f64 / 255.0)]
    });
    Flat { w: w as usize, h: h as usize, px: px.collect() }
}

/// Draws a few rectangles of an image that is too large for `reference`, by one sample per pixel.
#[track_caller]
fn compare_samples(streams: &[(String, Vec<u8>)], flat: &Flat, tol: f64) {
    let doc = document(streams);
    let img = load(&doc, 0).unwrap_or_else(|| panic!("{}", streams[0].0));
    assert_eq!((img.width as usize, img.height as usize), (flat.w, flat.h));
    let got = draw(&img, &doc, [0.0, 0.0, flat.w as f64, flat.h as f64], flat.w, flat.h);
    let want: Vec<[f64; 4]> = flat.px.iter().map(|p| [p[0] * p[3], p[1] * p[3], p[2] * p[3], p[3]]).collect();
    check(&got, &want, tol, &streams[0].0);
}

#[test]
fn jpeg() {
    let limits = h1_jpeg::Limits { max_pixels: 1 << 20, max_alloc_bytes: 1 << 24, until: None };
    let rgb = sample!("h1-jpeg", "rgb_444.jpg").to_vec();
    let grey = sample!("h1-jpeg", "gray.jpg").to_vec();
    let ycck = sample!("h1-jpeg", "adobe_ycck.jpg").to_vec();
    for (data, cs) in [(&rgb, "DeviceRGB"), (&grey, "DeviceGray"), (&ycck, "DeviceCMYK")] {
        let raw = h1_jpeg::decode(data, None, 1, &limits).unwrap();
        let nc = raw.components as usize;
        for inverted in [false, true] {
            let flat = flat_of(&raw.data, raw.width, raw.height, nc, inverted, None);
            let decode = if inverted { format!("/Decode[{}]", "1 0 ".repeat(nc)) } else { String::new() };
            let d = format!("/Width {}/Height {}/ColorSpace/{cs}{decode}/Filter/DCTDecode", raw.width, raw.height);
            compare_samples(&[(d, data.clone())], &flat, FINE);
            // Without a size, a depth or a colour space, the codestream has them all.
            compare_samples(&[(format!("/Filter[/DCTDecode]{decode}"), data.clone())], &flat, FINE);
        }
    }
    // As the opacity of another image.
    let a = h1_jpeg::decode(&grey, None, 1, &limits).unwrap();
    let c = h1_jpeg::decode(&rgb, None, 1, &limits).unwrap();
    assert_eq!((a.width, a.height), (c.width, c.height));
    let flat = flat_of(&c.data, c.width, c.height, 3, false, Some(&a.data));
    let streams = [("/Filter/DCTDecode/SMask 4 0 R".into(), rgb), ("/Filter/DCTDecode".into(), grey)];
    compare_samples(&streams, &flat, FINE);
}

#[test]
fn jpeg_2000() {
    let limits = h1_jpx::Limits { max_pixels: 1 << 20, max_alloc_bytes: 1 << 26, until: None };
    let decode = |d: &[u8]| h1_jpx::decode(d, 0, &limits).unwrap();
    // The colour space may be missing, and then it is that of the codestream.
    for (data, cs) in [
        (&sample!("h1-jpx", "gray_53.jp2")[..], "/DeviceGray"),
        (&sample!("h1-jpx", "rct_53.jp2")[..], "/DeviceRGB"),
        (&sample!("h1-jpx", "cmyk.jp2")[..], "/DeviceCMYK"),
        (&sample!("h1-jpx", "palette_rgb.jp2")[..], "/DeviceRGB"),
    ] {
        let raw = decode(data);
        let flat = flat_of(&raw.data, raw.width, raw.height, raw.components as usize, false, None);
        for d in [
            "/Filter/JPXDecode".to_string(),
            format!("/Filter/JPXDecode/Width {}/Height {}/ColorSpace{cs}", raw.width, raw.height),
        ] {
            compare_samples(&[(d, data.to_vec())], &flat, FINE);
        }
    }
    // Opacity that comes with the colours counts only when the dictionary says so.
    let data = sample!("h1-jpx", "rgba.jp2").to_vec();
    let raw = decode(&data);
    let a = raw.alpha.as_deref().unwrap();
    let flat = |a| flat_of(&raw.data, raw.width, raw.height, 3, false, a);
    compare_samples(&[("/Filter/JPXDecode".into(), data.clone())], &flat(None), FINE);
    compare_samples(&[("/Filter/JPXDecode/SMaskInData 1".into(), data.clone())], &flat(Some(a)), FINE);
    let doc = document(&[("/Filter/JPXDecode/SMaskInData 2".into(), data)]);
    let img = load(&doc, 0).unwrap();
    assert!(img.has_alpha);
    let (w, h) = (raw.width as usize, raw.height as usize);
    let got = draw(&img, &doc, [0.0, 0.0, w as f64, h as f64], w, h);
    let want: Vec<[f64; 4]> = (0..w * h)
        .map(|i| {
            let c = |k: usize| raw.data[3 * i + k].min(a[i]) as f64 / 255.0;
            [c(0), c(1), c(2), a[i] as f64 / 255.0]
        })
        .collect();
    check(&got, &want, FINE, "multiplied beforehand");
}

/// Images that the codec shrinks keep their place, up to the last sample, and about the same colours.
#[test]
fn shrunk_by_the_codec() {
    for (d, data) in [
        ("/Filter/DCTDecode", &sample!("h1-jpeg", "rgb_444.jpg")[..]),
        ("/Filter/JPXDecode", &sample!("h1-jpx", "rct_53.jp2")[..]),
    ] {
        let doc = document(&[(d.into(), data.to_vec())]);
        let Object::Stream(s) = doc.get(ObjRef { num: 3, generation: 0 }) else { panic!() };
        let layer = Layer::load(&doc, &s, None, None).unwrap();
        let (w, h) = (layer.width as f64, layer.height as f64);
        let (across, down) = (layer.width / 8, layer.height / 8);
        let draw = |s: &Samples<'_>, k: f64, src: [f64; 4], w: u32, h: u32| {
            let mut out = vec![0.0; (w * h * 4) as usize];
            paint(&Painter::new(s, src.map(|v| v / k), w, h, [0.0; 3]), s, &mut out, None).unwrap();
            out
        };
        let blocks = [0.0, 0.0, across as f64 * 8.0, down as f64 * 8.0];
        let around = [-w / 4.0, -h / 4.0, w * 1.25, h * 1.25];
        let whole = layer.decode(&doc, 0, None).unwrap();
        let (full, edges) = (draw(&whole, 1.0, blocks, across, down), draw(&whole, 1.0, around, 7, 7));
        let off = |a: &[f32]| -> Vec<f32> { a.iter().zip(&full).map(|(a, b)| (a - b).abs()).collect() };
        for level in 1..=3 {
            let mut s = layer.decode(&doc, level, None).unwrap();
            let k = (1u32 << level) as f64;
            assert_eq!(s.extent.map(|v| v * k), [w, h]);
            for (a, b) in draw(&s, k, around, 7, 7).chunks(4).zip(edges.chunks(4)) {
                assert!((a[3] - b[3]).abs() < 1e-6, "{d} {level}: {a:?} {b:?}");
            }
            let got = draw(&s, k, blocks, across, down);
            if s.shift == 0.0 {
                // The average of each block of a JPEG is in the file.
                assert!(off(&got).iter().all(|v| *v < 0.015), "{d} {level}");
            } else {
                // A wavelet is not quite an average, but much closer to one where it belongs.
                let mean: f32 = off(&got).iter().sum::<f32>() / full.len() as f32;
                s.shift = 0.0;
                let apart = off(&draw(&s, k, blocks, across, down)).iter().sum::<f32>() / full.len() as f32;
                assert!(mean < 0.04 && mean < 0.5 * apart, "{d} {level}: {mean} {apart}");
            }
        }
    }
}

/// A JPEG that is drawn small is asked of its codec small, as far as leaves a sample for every pixel
/// of the output. One that is small already is asked whole, however small it is drawn.
#[test]
fn the_size_asked_of_a_jpeg() {
    let sized = |side: u16| {
        let mut data = sample!("h1-jpeg", "gray.jpg").to_vec();
        let sof = data.windows(2).position(|w| w == [0xff, 0xc0]).unwrap() + 5;
        let b = side.to_be_bytes();
        data[sof..][..4].copy_from_slice(&[b[0], b[1], b[0], b[1]]);
        data
    };
    let (small, large) = (sized(256), sized(2048));
    let shrunk = |data: &[u8], scale: f64| {
        let doc = document(&[("/Filter/DCTDecode".into(), data.to_vec())]);
        let Object::Stream(s) = doc.get(ObjRef { num: 3, generation: 0 }) else { panic!() };
        let layer = Layer::load(&doc, &s, None, None).unwrap();
        let Some(Access::Kept(got)) = layer.samples(&doc, scale, None) else { panic!("{scale}") };
        assert_eq!(got.extent[0], got.extent[1]);
        assert_eq!(got.width as f64, got.extent[0].ceil());
        layer.width as f64 / got.extent[0]
    };
    for (scale, want) in [(0.3, 1.0), (1.0, 1.0), (1.99, 1.0), (2.0, 2.0), (3.99, 2.0), (4.0, 4.0), (7.99, 4.0), (8.0, 8.0), (300.0, 8.0)] {
        assert_eq!(shrunk(&large, scale), want, "{scale}");
        assert_eq!(shrunk(&small, scale), 1.0, "{scale}");
    }
    // What is kept whole serves a smaller drawing, and what is kept small does not serve a larger one.
    let doc = document(&[("/Filter/DCTDecode".into(), large)]);
    let Object::Stream(s) = doc.get(ObjRef { num: 3, generation: 0 }) else { panic!() };
    let layer = Layer::load(&doc, &s, None, None).unwrap();
    let width = |scale: f64| {
        let Some(Access::Kept(got)) = layer.samples(&doc, scale, None) else { panic!("{scale}") };
        got.width
    };
    assert_eq!([width(4.0), width(8.0), width(2.0), width(1.0), width(8.0)], [512, 512, 1024, 2048, 2048]);
}

/// Headers that declare hundreds of millions of pixels, with data for next to none.
#[test]
fn codecs_with_far_too_many_pixels() {
    let mut data = sample!("h1-jpx", "gray_53.jp2").to_vec();
    let siz = data.windows(4).position(|w| w == [0xff, 0x4f, 0xff, 0x51]).unwrap() + 8;
    // The image and its only tile: 100 x 2000000.
    for (at, v) in [(0, 100u32), (4, 2_000_000), (16, 100), (20, 2_000_000)] {
        data[siz + at..][..4].copy_from_slice(&v.to_be_bytes());
    }
    let len = data.len();
    let doc = document(&[
        ("/Filter/JPXDecode".into(), data),
        ("/Width 1/Height 1/BitsPerComponent 8/ColorSpace/DeviceGray/SMask 3 0 R".into(), vec![255]),
    ]);
    let Object::Stream(s) = doc.get(ObjRef { num: 3, generation: 0 }) else { panic!() };
    let layer = Layer::load(&doc, &s, None, None).unwrap();
    assert_eq!((layer.width, layer.height), (100, 2_000_000));
    let Some(Access::Kept(got)) = layer.samples(&doc, 1.0, None) else { panic!() };
    assert!(got.width < 100 && got.width as u64 * got.height as u64 <= (1 << 24) + ((len as u64) << 10));
    // The next time it is there already.
    let Some(Access::Kept(again)) = layer.samples(&doc, 1.0, None) else { panic!() };
    assert!(Arc::ptr_eq(&got, &again));
    let p = load(&doc, 0).unwrap().render(&doc, [0.0, 0.0, 100.0, 2e6], 5, 5, [0.0; 3], None).unwrap();
    assert!(p.data.chunks(4).all(|p| (p[3] - 1.0).abs() < 1e-6));
    assert!(load(&doc, 1).unwrap().render(&doc, [0.0, 0.0, 1.0, 1.0], 5, 5, [0.0; 3], None).is_some());

    let mut data = sample!("h1-jpeg", "gray.jpg").to_vec();
    let sof = data.windows(2).position(|w| w == [0xff, 0xc0]).unwrap() + 5;
    data[sof..][..4].copy_from_slice(&[0x3e, 0x80, 0x3e, 0x80]);
    let doc = document(&[("/Filter/DCTDecode".into(), data)]);
    let img = load(&doc, 0).unwrap();
    assert_eq!((img.width, img.height), (16000, 16000));
    assert!(img.render(&doc, [0.0, 0.0, 16000.0, 16000.0], 5, 5, [0.0; 3], None).is_none());
}

/// Samples that begin before their place, in the image, in its mask, or in both.
#[test]
fn shifted_samples() {
    let mut rng = Rng(15);
    let shifts = [0.0, 0.25, 0.375];
    // Eight by eight cells for each sample.
    let fine = |w: usize, h: usize, shift: f64, px: &dyn Fn(usize) -> [f64; 4]| {
        let of = |v: usize, n: usize| ((v as f64 + 0.5) / 8.0 + shift) as usize % (n + 1);
        let at = |i: usize| of(i / (8 * w), h).min(h - 1) * w + of(i % (8 * w), w).min(w - 1);
        Flat { w: 8 * w, h: 8 * h, px: (0..64 * w * h).map(|i| px(at(i))).collect() }
    };
    for round in 0..60 {
        let (w, h) = (1 + rng.below(5), 1 + rng.below(5));
        let (mw, mh) = if round % 2 == 0 { (w, h) } else { (1 + rng.below(5), 1 + rng.below(5)) };
        let (data, alpha) = (rng.bytes(3 * w * h), rng.bytes(mw * mh));
        let conv = |nc| convert::Converter::new(&ColorSpace::device(nc), 8, None, None);
        let mut base = Samples::plain(Body::Bytes(Cow::Borrowed(&data)), w as u32, h as u32, conv(3));
        base.shift = shifts[rng.below(3)];
        let mut mask = Samples::plain(Body::Bytes(Cow::Borrowed(&alpha)), mw as u32, mh as u32, conv(1));
        mask.shift = shifts[rng.below(3)];
        mask.role = Role::Opacity;
        let c = |i: usize| data[i] as f64 / 255.0;
        let flat = fine(w, h, base.shift, &|i| [c(3 * i), c(3 * i + 1), c(3 * i + 2), 1.0]);
        let shade = fine(mw, mh, mask.shift, &|i| [0.0, 0.0, 0.0, alpha[i] as f64 / 255.0]);
        let src = rng.rect(w, h);
        let run = |mask: Option<&Samples<'_>>, want: Vec<[f64; 4]>| {
            let mut out = vec![0.0; 4 * 4 * 3];
            let mut p = Painter::new(&base, src, 4, 3, [0.0; 3]);
            if let Some(m) = mask {
                p = match m.same_grid(&base) {
                    true => p.with_alpha(Alpha::Mask(m), Blend::Straight),
                    false => p.with_mask(m, src, Blend::Straight),
                };
            }
            paint(&p, &base, &mut out, None).unwrap();
            check(&Pixmap { width: 4, height: 3, data: out }, &want, FINE, &format!("{w}x{h} {mw}x{mh} {src:?}"));
        };
        let src = src.map(|v| v * 8.0);
        run(None, reference(&flat, None, src, 4, 3));
        run(Some(&mask), reference(&flat, Some(&shade), src, 4, 3));
    }
}

#[test]
fn jbig2() {
    // A page of 8 x 2 with a region coded as fax: a white row and a black one.
    let segment = |n: u8, kind: u8, data: &[u8]| {
        let mut s = vec![0, 0, 0, n, kind, 0, 1];
        s.extend((data.len() as u32).to_be_bytes());
        s.extend(data);
        s
    };
    let size = [0u8, 0, 0, 8, 0, 0, 0, 2];
    let page = segment(0, 48, &[&size[..], &[0; 11]].concat());
    // V0; horizontal with no white and 8 black; end of the block.
    let bits = "1".to_string() + "001" + "00110101" + "000101" + "000000000001000000000001";
    let v: Vec<u32> = bits.bytes().map(|b| (b - b'0') as u32).collect();
    let region = segment(1, 38, &[&size[..], &[0; 9], &[1], &pack(&v, v.len(), 1)].concat());
    let (p, fill) = ([0.0, 0.0, 0.0, 1.0], [0.2, 0.4, 0.9, 1.0]);
    for (extra, want) in [
        ("/BitsPerComponent 1/ColorSpace/DeviceGray", [[1.0; 4], p]),
        ("/ImageMask true", [[0.0; 4], fill]),
        ("/ImageMask true/Decode[1 0]", [fill, [0.0; 4]]),
    ] {
        // The page may be among the globals.
        let d = format!("/Width 8/Height 2/Filter/JBIG2Decode{extra}");
        let doc = document(&[
            (d.clone(), [&page[..], &region].concat()),
            (d + "/DecodeParms<</JBIG2Globals 5 0 R>>", region.clone()),
            (String::new(), page.clone()),
        ]);
        for i in 0..2 {
            let got = draw(&load(&doc, i).unwrap(), &doc, [0.0, 0.0, 8.0, 2.0], 1, 2);
            check(&got, &want, 1e-6, extra);
        }
    }
}

/// An image kept to draw its pixels as they are asked for gives, whichever rows are asked for and
/// however many at a time, those of all its pixels drawn at once, value for value; and the opacity
/// of each is that of its column times that of its row.
#[test]
fn rows_drawn_as_they_are_asked_for() {
    let mut rng = Rng(0x0715);
    let fill = [0.2, 0.4, 0.9];
    let same = |a: &[f32], b: &[f32]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits());
    let mut kept = 0;
    for case in 0..120 {
        let (iw, ih) = (1 + rng.below(12), 1 + rng.below(12));
        let (nc, cs) = [(1, "DeviceGray"), (3, "DeviceRGB")][rng.below(2)];
        let doc = document(&[(format!("/Width {iw}/Height {ih}/BitsPerComponent 8/ColorSpace/{cs}"), rng.bytes(iw * ih * nc))]);
        let img = load(&doc, 0).unwrap();
        // Larger and smaller than the image, and across its borders.
        let (w, h) = (1 + rng.below(iw * 9), 1 + rng.below(ih * 9));
        let src = rng.rect(iw, ih);
        let what = format!("{case}: {iw}x{ih} {src:?} {w}x{h}");
        let per = [(src[2] - src[0]) / w as f64, (src[3] - src[1]) / h as f64];
        let Some(Straight::Pixels(whole)) = img.render_straight(&doc, src, w as u32, h as u32, fill, per, false, None) else { panic!("{what}") };
        let rows = match img.render_straight(&doc, src, w as u32, h as u32, fill, per, true, None) {
            Some(Straight::Rows(rows)) => rows,
            Some(Straight::Pixels(p)) => {
                assert!(same(&p.data, &whole.data), "{what}");
                continue;
            }
            None => panic!("{what}"),
        };
        kept += 1;
        assert_eq!(rows.size(), (w, h), "{what}");
        assert!(iw * ih * nc < w * h * 16, "{what}");
        let draw = |a: usize, b: usize| {
            let mut out = vec![7.0f32; (b - a) * w * 4];
            rows.draw(a..b, &mut out);
            assert!(same(&out, &whole.data[a * w * 4..b * w * 4]), "{what}: rows {a}..{b}");
        };
        draw(0, h);
        for y in (0..h).rev() {
            draw(y, y + 1);
        }
        for _ in 0..8 {
            let a = rng.below(h);
            draw(a, a + 1 + rng.below(h - a));
        }
        let (across, down) = rows.covers();
        assert_eq!((across.len(), down.len()), (w, h), "{what}");
        for (i, p) in whole.data.chunks_exact(4).enumerate() {
            assert_eq!(((across[i % w] * down[i / w]) as f32).to_bits(), p[3].to_bits(), "{what}: pixel {i}");
        }
    }
    assert!(kept > 40, "{kept}");
}

#[test]
fn the_room_of_a_flate_stage() {
    use crate::source::flate_room;
    // Samples that come straight out of it: what they are, or less when the data cannot give it.
    assert_eq!(flate_room(10_000, Some(30_000)), 30_000);
    assert_eq!(flate_room(10, Some(30_000)), 10 * 1032 + 64);
    // Before a codec or another filter, and when the samples are more than is ever kept: a little
    // more than what goes in.
    for coded in [10usize, 150_000, usize::MAX / 2] {
        let room = flate_room(coded, None);
        assert!(room >= coded && room <= coded.saturating_add(coded / 4).saturating_add(4096), "{coded}: {room}");
    }
}

/// An image drawn no smaller than it is takes the short way to its pixels when they are asked for by
/// rows, and they are those of the long way, value for value: all of it or a part, across its borders,
/// with one value in a sample or three, of any depth up to eight bits, and whatever its colours
/// run between.
#[test]
fn enlarged_images_take_the_short_way() {
    let mut rng = Rng(0x1019);
    let fill = [0.2, 0.4, 0.9];
    let same = |a: &[f32], b: &[f32]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits());
    let (mut short, mut long, mut edges) = (0, 0, 0);
    for case in 0..500 {
        let (iw, ih) = (1 + rng.below(24), 1 + rng.below(24));
        let (nc, cs) = [(1, "DeviceGray"), (3, "DeviceRGB")][rng.below(2)];
        let bpc = [8, 8, 8, 4, 2, 1][rng.below(6)];
        let decode = match (rng.below(4), nc) {
            (0, 1) => "/Decode[1 0]",
            (1, 1) => "/Decode[0.25 0.875]",
            (0, _) => "/Decode[1 0 0 1 0.5 0.25]",
            _ => "",
        };
        let stride = (iw * nc * bpc).div_ceil(8);
        let dict = format!("/Width {iw}/Height {ih}/BitsPerComponent {bpc}/ColorSpace/{cs}{decode}");
        let doc = document(&[(dict, rng.bytes(stride * ih))]);
        let img = load(&doc, 0).unwrap();
        // A stretch of the image, or one that goes beyond it, and at least a pixel for each sample
        // of it: but now and then fewer.
        let mut side = |n: usize| {
            let n = n as f64;
            let (a, b) = match rng.below(4) {
                0 => (0.0, n),
                1 => (rng.below(n as usize) as f64, n),
                _ => {
                    let (a, b) = ((1.3 * rng.unit() - 0.15) * n, (1.3 * rng.unit() - 0.15) * n);
                    (a.min(b), a.max(b) + 0.05)
                }
            };
            let grow = match rng.below(10) {
                0 => 0.4,
                1 | 2 => 1.0,
                _ => 1.0 + rng.unit() * rng.below(9) as f64,
            };
            (a, b, (((b - a) * grow).ceil() as usize).max(1))
        };
        let ((x0, x1, w), (y0, y1, h)) = (side(iw), side(ih));
        let src = [x0, y0, x1, y1];
        let what = format!("{case}: {iw}x{ih} of {nc} at {bpc} bits {decode}, {src:?} as {w}x{h}");
        let per = [(src[2] - src[0]) / w as f64, (src[3] - src[1]) / h as f64];
        let Some(Straight::Pixels(whole)) = img.render_straight(&doc, src, w as u32, h as u32, fill, per, false, None) else { panic!("{what}") };
        let Some(Straight::Rows(rows)) = img.render_straight(&doc, src, w as u32, h as u32, fill, per, true, None) else { continue };
        match rows.near() {
            Some(_) => short += 1,
            None => long += 1,
        }
        let (across, down) = rows.covers();
        edges += (rows.near().is_some() && across.iter().chain(down).any(|c| *c != 1.0 && *c != 0.0)) as usize;
        let draw = |a: usize, b: usize| {
            let mut out = vec![7.0f32; (b - a) * w * 4];
            rows.draw(a..b, &mut out);
            assert!(same(&out, &whole.data[a * w * 4..b * w * 4]), "{what}: rows {a}..{b}");
        };
        draw(0, h);
        for y in (0..h).rev().step_by(1 + h / 16) {
            draw(y, y + 1);
        }
        for _ in 0..6 {
            let a = rng.below(h);
            draw(a, a + 1 + rng.below(h - a));
        }
        // More rows than it has: those that it has not are left with nothing.
        let mut out = vec![7.0f32; 3 * w * 4];
        rows.draw(h - 1..h + 2, &mut out);
        assert!(same(&out[..w * 4], &whole.data[(h - 1) * w * 4..]) && out[w * 4..].iter().all(|v| v.to_bits() == 0), "{what}: past the end");
    }
    assert!(short > 200 && long > 10 && edges > 60, "{short} the short way, {long} the long one, {edges} with edges");
}

/// An image with an opacity for each of its samples is drawn by rows too, the opacity with the
/// colours: its pixels are those of the whole of it drawn at once, value for value, with a soft
/// mask of any depth, with a matte and with a stencil. A mask on another grid is not drawn so.
#[test]
fn rows_with_their_opacity() {
    let mut rng = Rng(0x1227);
    let fill = [0.2, 0.4, 0.9];
    let same = |a: &[f32], b: &[f32]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits());
    let (mut veiled, mut whole_only, mut see_through) = (0, 0, 0);
    for case in 0..240 {
        let (iw, ih) = (1 + rng.below(12), 1 + rng.below(12));
        let (nc, cs) = [(1, "DeviceGray"), (3, "DeviceRGB")][rng.below(2)];
        let kind = case % 8;
        let (mw, mh) = if kind == 7 { (iw + 1, ih + 2) } else { (iw, ih) };
        let bpc = [8usize, 16, 4, 1][rng.below(4)];
        let (mask, link, bits) = match kind {
            0 | 2 | 3 | 7 => (format!("/Width {mw}/Height {mh}/BitsPerComponent {bpc}/ColorSpace/DeviceGray"), "/SMask 4 0 R", bpc),
            1 => (format!("/Width {mw}/Height {mh}/BitsPerComponent {bpc}/ColorSpace/DeviceGray/Decode[1 0]"), "/SMask 4 0 R", bpc),
            4 | 5 => {
                let matte = if nc == 1 { "0.25" } else { "0.25 0.5 1" };
                (format!("/Width {mw}/Height {mh}/BitsPerComponent {bpc}/ColorSpace/DeviceGray/Matte[{matte}]"), "/SMask 4 0 R", bpc)
            }
            _ => (format!("/Width {mw}/Height {mh}/ImageMask true/BitsPerComponent 1"), "/Mask 4 0 R", 1),
        };
        let base = format!("/Width {iw}/Height {ih}/BitsPerComponent 8/ColorSpace/{cs}{link}");
        let doc = document(&[(base, rng.bytes(iw * ih * nc)), (mask, rng.bytes((mw * bits).div_ceil(8) * mh))]);
        let img = load(&doc, 0).unwrap();
        let (w, h) = (1 + rng.below(iw * 9), 1 + rng.below(ih * 9));
        let src = rng.rect(iw, ih);
        let what = format!("{case}: {iw}x{ih} of {nc}, mask {kind} at {bits} bits, {src:?} as {w}x{h}");
        let per = [(src[2] - src[0]) / w as f64, (src[3] - src[1]) / h as f64];
        let Some(Straight::Pixels(whole)) = img.render_straight(&doc, src, w as u32, h as u32, fill, per, false, None) else { panic!("{what}") };
        let rows = match img.render_straight(&doc, src, w as u32, h as u32, fill, per, true, None) {
            Some(Straight::Rows(rows)) => rows,
            Some(Straight::Pixels(p)) => {
                assert!(same(&p.data, &whole.data), "{what}");
                whole_only += 1;
                continue;
            }
            None => panic!("{what}"),
        };
        assert!(rows.veiled() && kind != 7, "{what}");
        veiled += 1;
        see_through += whole.data.chunks_exact(4).any(|p| p[3] > 0.0 && p[3] < 1.0) as usize;
        assert_eq!(rows.size(), (w, h), "{what}");
        let draw = |a: usize, b: usize| {
            let mut out = vec![7.0f32; (b - a) * w * 4];
            rows.draw(a..b, &mut out);
            assert!(same(&out, &whole.data[a * w * 4..b * w * 4]), "{what}: rows {a}..{b}");
        };
        draw(0, h);
        for y in (0..h).rev() {
            draw(y, y + 1);
        }
        for _ in 0..8 {
            let a = rng.below(h);
            draw(a, a + 1 + rng.below(h - a));
        }
    }
    assert!(veiled > 60 && whole_only > 30 && see_through > 40, "{veiled} by rows, {whole_only} whole, {see_through} seen through");
}
