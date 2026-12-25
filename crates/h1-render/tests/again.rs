//! What is painted over and over, and what is kept of it from one time to the next.

use std::time::{Duration, Instant};

use h1_core::doc::Document;
use h1_core::geom::IRect;
use h1_render::{Fine, Rendered, Renderer};

/// A page of 100 by 100 points with this content, these resources and these other objects, from number 10 on.
fn page(content: &str, resources: &str, objects: &str, side: u32) -> Rendered {
    let mut renderer = Renderer::new(document(content, resources, objects));
    renderer.fine = Fine::Never;
    renderer.render(0, side, None).unwrap()
}

fn document(content: &str, resources: &str, objects: &str) -> Document {
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<<{resources}>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
{objects}
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
    );
    Document::from_bytes(pdf.into_bytes()).unwrap()
}

/// Four pieces of content, `/R0` to `/R3` in each being its resource: one object for each, from
/// number `first` on, or (`own` false) the first of them for all.
fn draw(pieces: [&str; 4], kind: &str, first: u32, own: bool, objects: &str) -> Vec<u8> {
    let names: String = (0..4).map(|i| format!("/R{i} {} 0 R", if own { first + i } else { first })).collect();
    page(&pieces.join("\n"), &format!("/{kind}<<{names}>>"), objects, 200).rgb
}

fn colours(rgb: &[u8]) -> usize {
    rgb.chunks_exact(3).collect::<std::collections::HashSet<_>>().len()
}

#[test]
fn a_soft_mask_set_again() {
    // Four graphics states of the same kind, each with a mask form of its own: a ramp of greys.
    let ramp: String = (0..20).map(|i| format!("{:.2} g {} 0 5 100 re f ", i as f32 / 19.0, i * 5)).collect();
    let mut objects = String::new();
    for i in 0..4 {
        objects += &format!(
            "{} 0 obj<</SMask<</S/Luminosity/G {} 0 R>>>>endobj
{} 0 obj<</Type/XObject/Subtype/Form/BBox[2 2 98 98]/Group<</S/Transparency/CS/DeviceGray>>/Length {}>>stream
{ramp}
endstream endobj
",
            10 + i,
            20 + i,
            20 + i,
            ramp.len(),
        );
    }
    let pieces = [
        // Through a small clip; through a larger one, which what was kept does not reach; through
        // one within it; and turned.
        "q 10 10 30 30 re W n /R0 gs 1 0 0 rg 0 0 100 100 re f Q",
        "q 5 5 80 50 re W n /R1 gs 0 0 1 rg 30 0 40 100 re f Q",
        "q 20 20 30 30 re W n /R2 gs 0 1 0 rg 0 0 100 100 re f Q",
        "q 0 1 -1 0 100 0 cm 60 5 30 80 re W n /R3 gs 1 0 1 rg 0 0 100 100 re f Q",
    ];
    let own = draw(pieces, "ExtGState", 10, true, &objects);
    assert!(colours(&own) > 25, "{}", colours(&own));
    assert!(own == draw(pieces, "ExtGState", 10, false, &objects));
}

#[test]
fn a_shading_painted_again() {
    // A triangle in three colours, as a mesh: flag, x, y, r, g, b.
    let mesh = "00 0000 0000 FF0000 00 FFFF 0000 00FF00 00 8000 FFFF 0000FF>";
    let mut objects = String::new();
    for i in 0..4 {
        objects += &format!(
            "{} 0 obj<</ShadingType 4/ColorSpace/DeviceRGB/Background[1 1 0]/BitsPerCoordinate 16/BitsPerComponent 8\
             /BitsPerFlag 8/Decode[10 90 10 90 0 1 0 1 0 1]/Filter/ASCIIHexDecode/Length {}>>stream
{mesh}
endstream endobj
{} 0 obj<</PatternType 2/Shading {} 0 R>>endobj
",
            10 + i,
            mesh.len(),
            20 + i,
            10 + i,
        );
    }
    let pieces = [
        "q 10 10 30 30 re W n /R0 sh Q",
        "q 5 25 80 50 re W n /R1 sh Q",
        "q 5 25 80 50 re W n 0.5 0 0 0.5 40 50 cm /R2 sh Q",
        "q 0.4 0 0 0.4 60 0 cm /R3 sh Q",
    ];
    let own = draw(pieces, "Shading", 10, true, &objects);
    assert!(colours(&own) > 1000, "{}", colours(&own));
    assert!(own == draw(pieces, "Shading", 10, false, &objects));

    // As a pattern it shows its background where the triangle does not reach.
    let pieces = [
        "/Pattern cs /R0 scn 10 10 30 30 re f",
        "/R1 scn 50 5 45 60 re f",
        "/R2 scn 10 10 30 30 re f",
        "/R3 scn 5 70 90 25 re f",
    ];
    let own = draw(pieces, "Pattern", 20, true, &objects);
    let at = |x: usize, y: usize| &own[((199 - y) * 200 + x) * 3..][..3];
    assert_eq!(at(184, 14), [255, 255, 0]);
    assert_eq!(at(4, 4), [255, 255, 255]);
    assert!(own == draw(pieces, "Pattern", 20, false, &objects));
}

#[test]
fn large_images_do_not_pile_up() {
    // A layer of 40 MB is made each time.
    let content: String = (0..60).map(|i| format!("q {0} 0 0 {0} 0 0 cm /I Do Q\n", 100.0 + i as f32 * 0.01)).collect();
    let pixels = "FF0000 00FF00 0000FF FFFFFF>";
    let objects = format!(
        "10 0 obj<</Type/XObject/Subtype/Image/Width 2/Height 2/ColorSpace/DeviceRGB/BitsPerComponent 8\
         /Filter/ASCIIHexDecode/Length {}>>stream
{pixels}
endstream endobj",
        pixels.len(),
    );
    let image = page(&content, "/XObject<</I 10 0 R>>", &objects, 1600);
    let at = |x: usize, y: usize| &image.rgb[(y * image.width + x) * 3..][..3];
    assert_eq!(at(100, 100), [255, 0, 0]);
    assert_eq!(at(1500, 100), [0, 255, 0]);
    assert_eq!(at(100, 1500), [0, 0, 255]);
    // Where the system tells: what this process has taken at most.
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        let peak = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).and_then(|v| v.trim().strip_suffix(" kB")?.parse::<u64>().ok());
        assert!(peak.is_none_or(|kb| kb < 1_200_000), "{peak:?} kB");
    }
}

/// A document whose pages, of 100 by 100 points, have these contents and share these forms, each an
/// isolated group the size of the page, by the names `/G0`, `/G1`…
fn groups(pages: &[&str], forms: &[String]) -> Renderer {
    let names: String = (0..forms.len()).map(|i| format!("/G{i} {} 0 R", 100 + i)).collect();
    let kids: String = (0..pages.len()).map(|i| format!("{} 0 R ", 10 + 2 * i)).collect();
    let mut pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[{kids}]/Count {}/MediaBox[0 0 100 100]/Resources 3 0 R>>endobj
3 0 obj<</XObject<<{names}>>>>endobj
",
        pages.len(),
    );
    for (i, content) in pages.iter().enumerate() {
        let n = 10 + 2 * i;
        pdf += &format!(
            "{n} 0 obj<</Type/Page/Parent 2 0 R/Contents {} 0 R>>endobj
{} 0 obj<</Length {}>>stream\n{content}\nendstream endobj\n",
            n + 1,
            n + 1,
            content.len(),
        );
    }
    for (i, content) in forms.iter().enumerate() {
        pdf += &format!(
            "{} 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Group<</S/Transparency/I true>>/Resources 3 0 R\
             /Length {}>>stream\n{content}\nendstream endobj\n",
            100 + i,
            content.len(),
        );
    }
    pdf += "trailer<</Root 1 0 R>>\n%%EOF";
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    renderer
}

#[test]
fn a_large_group_is_as_sharp_on_every_page() {
    // Lines one pixel wide that fill theirs, ten pixels apart, on a page of 1000 pixels: too large
    // for a texture that would keep them apart from the pixels beside them.
    let lines: String = (0..100).map(|i| format!("{} 0 0.1 100 re f ", i as f32 + 0.3)).collect();
    let mut renderer = groups(&["/G0 Do"; 3], &[lines]);
    for page in 0..3 {
        let image = renderer.render(page, 1000, None).unwrap();
        for x in 0..1000 {
            let want = if x % 10 == 3 { 0 } else { 255 };
            assert_eq!(image.rgb[(500 * 1000 + x) * 3], want, "page {page}, pixel {x}");
        }
    }
}

#[test]
fn painting_ends_when_time_runs_out() {
    // Read in no time, and most of a minute to paint: each of them lets the ones below show.
    let mut content = String::from("/G gs ");
    for i in 0..30000 {
        content += &format!(".{} g 0 {} 100 100 re f\n", i % 10, i % 7);
    }
    let mut renderer = Renderer::new(document(&content, "/ExtGState<</G<</ca .5>>>>", ""));
    renderer.fine = Fine::Never;
    let begun = Instant::now();
    let soon = || Some(Instant::now() + Duration::from_millis(500));
    assert!(renderer.render(0, 1500, soon()).unwrap().partial);
    let part = IRect { x0: 0, y0: 0, x1: 1500, y1: 1500 };
    assert!(renderer.render_region(0, 1500, part, soon()).unwrap().partial);
    assert!(begun.elapsed() < Duration::from_secs(20), "{:?}", begun.elapsed());
}

#[test]
fn slow_operators_look_at_the_clock() {
    // Fewer operators than are run between two looks, each of them slow: a dash pattern with next to no
    // length, and a shading that is never where it was.
    let dashes = format!("3 w [{} .1] 0 d {}", "0 ".repeat(50000), "0 0 m 100 90 l S 0 90 m 100 0 l S ".repeat(150));
    let shades: String = (0..900).map(|i| format!("1 0 0 1 0 .0{i:03} cm /S sh ")).collect();
    let mesh = "0000ffff".repeat(1 << 10) + &"ffff0000".repeat(1 << 10);
    let resources = "/Shading<</S 10 0 R>>";
    let objects = format!(
        "10 0 obj<</ShadingType 5/ColorSpace/DeviceGray/BitsPerCoordinate 8/BitsPerComponent 16/VerticesPerRow 2/Decode[0 100 0 100 0 1]/Filter/ASCIIHexDecode/Length {}>>stream
{mesh}
endstream endobj",
        mesh.len(),
    );
    for content in [dashes, shades] {
        let mut renderer = Renderer::new(document(&content, resources, &objects));
        renderer.fine = Fine::Never;
        let begun = Instant::now();
        assert!(renderer.render(0, 1500, Some(begun + Duration::from_millis(300))).unwrap().partial);
        // A couple of seconds here, minutes without looking; emulated and with others at work it takes over ten.
        assert!(begun.elapsed() < Duration::from_secs(60), "{:?}", begun.elapsed());
    }
}
