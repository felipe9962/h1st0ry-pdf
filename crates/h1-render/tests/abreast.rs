//! The images that a page draws are read together before the first of them is drawn, by as many
//! threads as there are, and those with an opacity for each sample are made by rows as the page
//! is painted. Neither changes a pixel: the page is the one that draws each image from inside a
//! form of its own, where there is no other image to read with it, and what shows through an
//! image is what the definition says.

use h1_core::doc::Document;
use h1_render::Renderer;

/// Bytes that do not repeat.
fn noise(n: usize, mut seed: u32) -> Vec<u8> {
    (0..n)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        })
        .collect()
}

/// A document of one page of `side` points with this content, these images as `/I0`, `/I1`... and,
/// when `apart`, each of them drawn from inside a form `/F0`, `/F1`... of its own.
fn page(side: usize, content: &str, images: &[(String, Vec<u8>)], apart: bool) -> Vec<u8> {
    let n = images.len();
    // Objects: 1 catalog, 2 pages, 3 page, 4 content, then the images, then the forms.
    let names = |tag: &str, from: usize| (0..n).map(|i| format!("/{tag}{i} {} 0 R", from + i)).collect::<String>();
    let mut objects: Vec<Vec<u8>> = vec![
        b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
        b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec(),
        format!(
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 {side} {side}]/Contents 4 0 R/Resources<</XObject<<{}{}>>>>>>",
            names("I", 5),
            names("F", 5 + n)
        )
        .into_bytes(),
    ];
    let stream = |dict: &str, data: &[u8]| {
        let mut o = format!("<<{dict}/Length {}>>stream\n", data.len()).into_bytes();
        o.extend_from_slice(data);
        o.extend_from_slice(b"\nendstream");
        o
    };
    let content = if apart { content.replace("/I", "/F") } else { content.to_string() };
    objects.push(stream("", content.as_bytes()));
    for (dict, data) in images {
        objects.push(stream(&format!("/Type/XObject/Subtype/Image{dict}"), data));
    }
    for i in 0..n {
        let dict = format!("/Type/XObject/Subtype/Form/BBox[0 0 1 1]/Resources<</XObject<</I{i} {} 0 R>>>>", 5 + i);
        objects.push(stream(&dict, format!("/I{i} Do").as_bytes()));
    }
    let mut pdf = b"%PDF-1.7\n".to_vec();
    for (i, o) in objects.iter().enumerate() {
        pdf.extend(format!("{} 0 obj\n", i + 1).bytes());
        pdf.extend_from_slice(o);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    pdf.extend_from_slice(b"trailer<</Root 1 0 R>>\n%%EOF");
    pdf
}

fn drawn(pdf: Vec<u8>, side: usize) -> Vec<u8> {
    let mut renderer = Renderer::new(Document::from_bytes(pdf).unwrap());
    let got = renderer.render(0, side as u32, None).unwrap();
    assert_eq!((got.width, got.height), (side, side));
    got.rgb
}

/// Colours with a soft mask on their own grid (object `mask`), and the mask.
fn veiled(w: usize, h: usize, mask: usize, seed: u32) -> [(String, Vec<u8>); 2] {
    [
        (format!("/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/DeviceRGB/SMask {mask} 0 R"), noise(w * h * 3, seed)),
        (format!("/Width {w}/Height {h}/BitsPerComponent 8/ColorSpace/DeviceGray"), noise(w * h, seed ^ 0x5bd1_e995)),
    ]
}

#[test]
fn read_together_or_one_by_one() {
    let side = 240;
    // I0 with its mask I1, I2 with I3, I4 bare, I5 with a mask on another grid (I6), I7 with a
    // stencil over it (I8): the masks are images of the page too, so that every object has a name.
    let [a, am] = veiled(40, 30, 6, 1);
    let [b, bm] = veiled(64, 48, 8, 2);
    let bare = (String::from("/Width 50/Height 50/BitsPerComponent 8/ColorSpace/DeviceRGB"), noise(50 * 50 * 3, 3));
    let other = (String::from("/Width 30/Height 30/BitsPerComponent 8/ColorSpace/DeviceRGB/SMask 11 0 R"), noise(30 * 30 * 3, 4));
    let other_mask = (String::from("/Width 15/Height 15/BitsPerComponent 8/ColorSpace/DeviceGray"), noise(15 * 15, 5));
    let cut = (String::from("/Width 20/Height 20/BitsPerComponent 8/ColorSpace/DeviceGray/Mask 13 0 R"), noise(20 * 20, 6));
    let stencil = (String::from("/Width 20/Height 20/ImageMask true/BitsPerComponent 1"), noise(3 * 20, 7));
    let images = [a, am, b, bm, bare, other, other_mask, cut, stencil];
    // Something under them all; then each as it is, smaller, larger, mirrored, upside down, turned,
    // twice at two sizes, under transforms that are saved and put back, and one off the page.
    let content = "0.9 0.6 0.2 rg 0 0 240 240 re f 0.1 0.3 0.8 rg 20 20 200 90 re f \
        q 40 0 0 30 10 200 cm /I0 Do Q \
        q 32 0 0 24 60 200 cm /I2 Do Q \
        q 1 0 0 1 100 120 cm q 80 0 0 80 0 0 cm /I4 Do Q q 20 0 0 15 90 5 cm /I0 Do Q Q \
        q 30 0 0 30 10 150 cm /I5 Do Q \
        q 20 0 0 20 60 150 cm /I7 Do Q \
        q -64 0 0 48 230 60 cm /I2 Do Q \
        q 40 0 0 -30 10 100 cm /I0 Do Q \
        q 0 40 30 0 20 10 cm /I0 Do Q \
        q 2 0 0 2 0 0 cm 16 0 0 12 60 5 cm /I2 Do Q \
        q 64 0 0 48 400 400 cm /I2 Do Q \
        q 10 0 0 10 200 200 cm /I4 Do Q";
    let together = drawn(page(side, content, &images, false), side);
    let apart = drawn(page(side, content, &images, true), side);
    let differ = together.iter().zip(&apart).filter(|(a, b)| a != b).count();
    assert_eq!(differ, 0, "{differ} values differ");
    // And the same again from the same document: nothing that was kept changes it.
    let pdf = page(side, content, &images, false);
    let mut renderer = Renderer::new(Document::from_bytes(pdf).unwrap());
    let first = renderer.render(0, side as u32, None).unwrap().rgb;
    let second = renderer.render(0, side as u32, None).unwrap().rgb;
    assert!(first == together && second == together);
}

/// What shows through an image with an opacity for each sample, drawn a pixel a sample on a flat
/// colour: of each pixel, its colour as far as its opacity goes and the paper's for the rest.
#[test]
fn what_shows_through() {
    let (w, h, side) = (160usize, 120usize, 200usize);
    let [colours, mask] = veiled(w, h, 6, 9);
    let content = format!("0.2 0.8 0.4 rg 0 0 {side} {side} re f q {w} 0 0 {h} 20 40 cm /I0 Do Q");
    let got = drawn(page(side, &content, &[colours.clone(), mask.clone()], false), side);
    let paper = [0.2f64, 0.8, 0.4];
    let mut worst = 0.0f64;
    for y in 0..side {
        for x in 0..side {
            // The image lies from 40 to 160 points up the page: its first row is the highest.
            let inside = (20..20 + w).contains(&x) && (side - 40 - h..side - 40).contains(&y);
            for c in 0..3 {
                let want = if inside {
                    let (ix, iy) = (x - 20, y - (side - 40 - h));
                    let a = mask.1[iy * w + ix] as f64 / 255.0;
                    a * colours.1[(iy * w + ix) * 3 + c] as f64 / 255.0 + (1.0 - a) * paper[c]
                } else {
                    paper[c]
                };
                worst = worst.max((got[(y * side + x) * 3 + c] as f64 / 255.0 - want).abs());
            }
        }
    }
    assert!(worst <= 0.6 / 255.0, "off by {}", worst * 255.0);
}
