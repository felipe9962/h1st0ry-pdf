//! An image may lie on the page turned a quarter, upside down or mirrored. Each of its samples is
//! then one pixel of the page, the one that its matrix says, in images that one thread puts the
//! way the device runs and in those that several do, a few rows each.

use h1_core::doc::Document;
use h1_render::Renderer;

/// Samples that say where they are, and something that does not repeat.
fn samples(w: usize, h: usize) -> Vec<u8> {
    let mut seed = 0x2545_f491u32;
    let mut out = Vec::with_capacity(w * h * 3);
    for i in 0..w * h {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        out.extend([(i % w) as u8, (i / w) as u8, (seed >> 24) as u8]);
    }
    out
}

/// A page that is all one image of `w` by `h` samples under this matrix, at a pixel a sample.
fn page(w: usize, h: usize, m: [f64; 6], data: &[u8]) -> (usize, usize, Vec<u8>) {
    let turned = m[0] == 0.0;
    let (pw, ph) = if turned { (h, w) } else { (w, h) };
    let content = format!("q {} {} {} {} {} {} cm /Im Do Q", m[0], m[1], m[2], m[3], m[4], m[5]);
    let mut pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 {pw} {ph}]/Contents 4 0 R/Resources<</XObject<</Im 5 0 R>>>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
5 0 obj<</Type/XObject/Subtype/Image/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/DeviceRGB/Length {}>>stream
",
        content.len(),
        data.len(),
    )
    .into_bytes();
    pdf.extend_from_slice(data);
    pdf.extend_from_slice(b"\nendstream endobj\ntrailer<</Root 1 0 R>>\n%%EOF");
    let mut renderer = Renderer::new(Document::from_bytes(pdf).unwrap());
    let got = renderer.render(0, pw.max(ph) as u32, None).unwrap();
    assert_eq!((got.width, got.height), (pw, ph), "{m:?}");
    (pw, ph, got.rgb)
}

#[test]
fn every_way_an_image_may_lie() {
    // The larger is put the way the device runs in lots of rows, with a lot at the end that is not
    // whole; the smaller by one thread, in one go.
    for (w, h) in [(310usize, 270usize), (40, 24), (1, 300), (300, 1), (257, 256)] {
        let data = samples(w, h);
        let (fw, fh) = (w as f64, h as f64);
        let ways = [
            [fw, 0.0, 0.0, fh, 0.0, 0.0],
            [-fw, 0.0, 0.0, fh, fw, 0.0],
            [fw, 0.0, 0.0, -fh, 0.0, fh],
            [-fw, 0.0, 0.0, -fh, fw, fh],
            [0.0, fw, fh, 0.0, 0.0, 0.0],
            [0.0, fw, -fh, 0.0, fh, 0.0],
            [0.0, -fw, fh, 0.0, 0.0, fw],
            [0.0, -fw, -fh, 0.0, fh, fw],
        ];
        for m in ways {
            let (pw, ph, rgb) = page(w, h, m, &data);
            assert_eq!(rgb.len(), pw * ph * 3);
            let det = m[0] * m[3] - m[1] * m[2];
            for py in 0..ph {
                for px in 0..pw {
                    // The middle of the pixel, in the page and then in the square of the image.
                    let (x, y) = (px as f64 + 0.5 - m[4], ph as f64 - py as f64 - 0.5 - m[5]);
                    let (u, v) = ((m[3] * x - m[2] * y) / det, (m[0] * y - m[1] * x) / det);
                    let (col, row) = ((u * fw) as usize, ((1.0 - v) * fh) as usize);
                    assert!(col < w && row < h, "{w}x{h} {m:?}: pixel {px},{py}");
                    let (got, want) = (&rgb[(py * pw + px) * 3..][..3], &data[(row * w + col) * 3..][..3]);
                    assert!(got == want, "{w}x{h} {m:?}: pixel {px},{py} is {got:?} and not {want:?}");
                }
            }
        }
    }
}
