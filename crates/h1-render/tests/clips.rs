//! Nested clipping paths: exactness against 8×8 sampling, single-clip smoothness, `q`/`Q`,
//! even-odd rules, transparency groups, long chains and thread-count determinism.

use h1_core::doc::Document;
use h1_core::geom::{IRect, Matrix};
use h1_core::path::{Path, flatten_cubic};
use h1_core::raster::FillRule;
use h1_render::canvas::{Blend, Clip};
use h1_render::tape::Tape;
use h1_render::{Fine, Rendered, Renderer};

fn render_pdf(content: &str, resources: &str, objects: &str, w: f64, h: f64, side: u32) -> Rendered {
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 {w} {h}]/Contents 4 0 R/Resources<<{resources}>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
{objects}
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    renderer.render(0, side, None).unwrap()
}

fn px(img: &Rendered, x: usize, y: usize) -> [u8; 3] {
    let o = (y * img.width + x) * 3;
    [img.rgb[o], img.rgb[o + 1], img.rgb[o + 2]]
}

#[test]
fn nested_clips_sharing_edge_show_no_bleeding_and_single_clip_stays_smooth() {
    // A diagonal triangle cutting pixel centres across a 64×64 page: 40 nested copies of the
    // exact same clip must keep ~50% coverage on diagonal pixels instead of decaying as 0.5^40.
    let tri = "0 0 m 64 0 l 64 64 l h W n\n";
    let mut content = String::new();
    for _ in 0..40 {
        content.push_str(tri);
    }
    content.push_str("1 0 0 rg 0 0 64 64 re f\n");
    let nested = render_pdf(&content, "", "", 64.0, 64.0, 64);

    // Along the diagonal (x + y == 63 in device coords since y is flipped: PDF y = 64 - dev_y),
    // the line y_pdf = x_pdf passes straight through the 8 diagonal 8×8 sample centres (36/64
    // inclusive -> [255, 112, 112]). Compare 2 vs 40 nested copies: ZERO bleeding!
    let two = render_pdf(&format!("{tri}{tri}1 0 0 rg 0 0 64 64 re f\n"), "", "", 64.0, 64.0, 64);
    assert_eq!(nested.rgb, two.rgb, "40 nested copies bled relative to 2 nested copies");
    for i in 2..62 {
        let p = px(&nested, i, 63 - i);
        assert_eq!(p[0], 255, "red channel at ({i}, {})", 63 - i);
        assert!((p[1] as i32 - 112).abs() <= 1, "unexpected diagonal coverage at ({i}, {}): {p:?}", 63 - i);
        assert!((p[2] as i32 - 112).abs() <= 1, "unexpected diagonal coverage at ({i}, {}): {p:?}", 63 - i);
    }
    // Deep inside the triangle is pure red, outside is pure white.
    assert_eq!(px(&nested, 55, 55), [255, 0, 0]);
    assert_eq!(px(&nested, 8, 8), [255, 255, 255]);

    // A single shallow-slope clip (depth == 1) must stay smooth at 256 levels, NOT quantised to 65.
    let single_content = "0 10 m 512 11 l 512 30 l 0 30 l h W n 0 0 0 rg 0 0 512 64 re f\n";
    let single = render_pdf(single_content, "", "", 512.0, 64.0, 512);
    let mut levels = std::collections::HashSet::new();
    for x in 0..512 {
        for y in 0..64 {
            let v = px(&single, x, y)[0];
            if v > 0 && v < 255 {
                levels.insert(v);
            }
        }
    }
    assert!(levels.len() > 150, "single clip degraded to {} grey levels (expected smooth 256-level AA)", levels.len());
}

// -----------------------------------------------------------------------------
// Brute-force 8×8 reference evaluator for random scenes
// -----------------------------------------------------------------------------

#[derive(Clone)]
struct PolyShape {
    /// Device-space polylines (already flattened for cubics).
    contours: Vec<Vec<[f64; 2]>>,
    even_odd: bool,
}

impl PolyShape {
    fn contains(&self, x: f64, y: f64) -> bool {
        let mut wind = 0i32;
        for c in &self.contours {
            if c.len() < 2 {
                continue;
            }
            for i in 0..c.len() {
                let a = c[i];
                let b = c[(i + 1) % c.len()];
                if a[1] == b[1] {
                    continue;
                }
                let (p, q, dir) = if a[1] < b[1] { (a, b, 1) } else { (b, a, -1) };
                if p[1] <= y && y < q[1] {
                    let xc = p[0] + (y - p[1]) * (q[0] - p[0]) / (q[1] - p[1]);
                    if xc <= x {
                        wind += dir;
                    }
                }
            }
        }
        if self.even_odd { (wind & 1) != 0 } else { wind != 0 }
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn f64(&mut self, lo: f64, hi: f64) -> f64 {
        let u = (self.next() >> 11) as f64 / ((1u64 << 53) as f64);
        lo + u * (hi - lo)
    }
    fn usize(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

/// Generates a random shape (triangle, 5-point star, rect, or 4-cubic oval) in PDF user space
/// `[0..side] × [0..side]`, returning both its PDF path operators and its device-space `PolyShape`.
fn random_shape(rng: &mut Rng, side: f64, even_odd: bool, allow_cubic: bool) -> (String, PolyShape) {
    let kind = rng.usize(if allow_cubic { 4 } else { 3 });
    let r3 = |v: f64| (v * 1000.0).round() / 1000.0;
    let to_dev = |x: f64, y: f64| [x, side - y];
    match kind {
        0 => {
            // Triangle
            let pts = [
                (r3(rng.f64(1.0, side - 1.0)), r3(rng.f64(1.0, side - 1.0))),
                (r3(rng.f64(1.0, side - 1.0)), r3(rng.f64(1.0, side - 1.0))),
                (r3(rng.f64(1.0, side - 1.0)), r3(rng.f64(1.0, side - 1.0))),
            ];
            let pdf = format!("{:.3} {:.3} m {:.3} {:.3} l {:.3} {:.3} l h ", pts[0].0, pts[0].1, pts[1].0, pts[1].1, pts[2].0, pts[2].1);
            let contour = pts.iter().map(|&(x, y)| to_dev(x, y)).collect();
            (pdf, PolyShape { contours: vec![contour], even_odd })
        }
        1 => {
            // Self-intersecting 5-point pentagram (exercises non-zero vs even-odd strongly)
            let cx = rng.f64(6.0, side - 6.0);
            let cy = rng.f64(6.0, side - 6.0);
            let r = rng.f64(5.0, side * 0.45);
            let a0 = rng.f64(0.0, std::f64::consts::TAU);
            let mut pdf = String::new();
            let mut contour = Vec::with_capacity(5);
            for k in 0..5 {
                let ang = a0 + (k * 2) as f64 * std::f64::consts::TAU / 5.0;
                let (x, y) = (r3(cx + r * ang.cos()), r3(cy + r * ang.sin()));
                pdf += &format!("{x:.3} {y:.3} {} ", if k == 0 { "m" } else { "l" });
                contour.push(to_dev(x, y));
            }
            pdf += "h ";
            (pdf, PolyShape { contours: vec![contour], even_odd })
        }
        2 => {
            // Axis-aligned rectangle with fractional edges
            let x0 = r3(rng.f64(1.0, side * 0.6));
            let y0 = r3(rng.f64(1.0, side * 0.6));
            let w = r3(rng.f64(4.0, side - x0 - 0.5));
            let h = r3(rng.f64(4.0, side - y0 - 0.5));
            let pdf = format!("{x0:.3} {y0:.3} {w:.3} {h:.3} re ");
            let contour = vec![to_dev(x0, y0), to_dev(x0 + w, y0), to_dev(x0 + w, y0 + h), to_dev(x0, y0 + h)];
            (pdf, PolyShape { contours: vec![contour], even_odd })
        }
        _ => {
            // 4-cubic ellipse
            let cx = r3(rng.f64(6.0, side - 6.0));
            let cy = r3(rng.f64(6.0, side - 6.0));
            let rx = r3(rng.f64(4.0, side * 0.42));
            let ry = r3(rng.f64(4.0, side * 0.42));
            let k = 0.552284749831;
            let p = [(r3(cx + rx), cy), (cx, r3(cy + ry)), (r3(cx - rx), cy), (cx, r3(cy - ry))];
            let c = [
                ((r3(cx + rx), r3(cy + k * ry)), (r3(cx + k * rx), r3(cy + ry))),
                ((r3(cx - k * rx), r3(cy + ry)), (r3(cx - rx), r3(cy + k * ry))),
                ((r3(cx - rx), r3(cy - k * ry)), (r3(cx - k * rx), r3(cy - ry))),
                ((r3(cx + k * rx), r3(cy - ry)), (r3(cx + rx), r3(cy - k * ry))),
            ];
            let mut pdf = format!("{:.3} {:.3} m ", p[0].0, p[0].1);
            let mut contour = vec![to_dev(p[0].0, p[0].1)];
            let guard = h1_core::geom::Rect::new(-100.0, -100.0, side + 100.0, side + 100.0);
            for i in 0..4 {
                let p0 = p[i];
                let (c1, c2) = c[i];
                let p3 = p[(i + 1) % 4];
                pdf += &format!("{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c ", c1.0, c1.1, c2.0, c2.1, p3.0, p3.1);
                let d0 = to_dev(p0.0, p0.1);
                let d1 = to_dev(c1.0, c1.1);
                let d2 = to_dev(c2.0, c2.1);
                let d3 = to_dev(p3.0, p3.1);
                flatten_cubic(
                    h1_core::geom::Point::new(d0[0], d0[1]),
                    h1_core::geom::Point::new(d1[0], d1[1]),
                    h1_core::geom::Point::new(d2[0], d2[1]),
                    h1_core::geom::Point::new(d3[0], d3[1]),
                    &guard,
                    1e-4,
                    &mut |x, y| contour.push([x, y]),
                );
            }
            pdf += "h ";
            (pdf, PolyShape { contours: vec![contour], even_odd })
        }
    }
}

fn brute_force_8x8(side: usize, ops: &[(Vec<PolyShape>, Option<PolyShape>, [f32; 3])]) -> Vec<u8> {
    let mut rgb = vec![0u8; side * side * 3];
    for y in 0..side {
        for x in 0..side {
            let mut sum = [0.0f32; 3];
            for v in 0..8 {
                let sy = y as f64 + (v as f64 + 0.5) * 0.125;
                for u in 0..8 {
                    let sx = x as f64 + (u as f64 + 0.5) * 0.125;
                    let mut col = [1.0f32; 3];
                    for (clips, fill, c) in ops.iter().rev() {
                        if fill.as_ref().is_none_or(|f| f.contains(sx, sy)) && clips.iter().all(|cl| cl.contains(sx, sy)) {
                            col = *c;
                            break;
                        }
                    }
                    sum[0] += col[0];
                    sum[1] += col[1];
                    sum[2] += col[2];
                }
            }
            let o = (y * side + x) * 3;
            for j in 0..3 {
                rgb[o + j] = ((sum[j] * (1.0 / 64.0)) * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
    rgb
}

#[test]
fn random_small_scenes_match_brute_force_8x8() {
    let side = 32usize;
    let mut rng = Rng(0xC3B0_11A5_2026_0001);
    for round in 0..24 {
        let allow_cubic = round >= 12;
        let mut pdf = String::new();
        let mut stack: Vec<Vec<PolyShape>> = Vec::new();
        let mut clips: Vec<PolyShape> = Vec::new();
        let mut ops: Vec<(Vec<PolyShape>, Option<PolyShape>, [f32; 3])> = Vec::new();

        // Start with at least 2 nested clips so every scene enters the nested 8×8 path.
        for _ in 0..2 {
            let eo = rng.usize(2) == 1;
            // A rectangle and another shape are a single one, painted by exact area.
            let (s, poly) = loop {
                let (s, poly) = random_shape(&mut rng, side as f64, eo, allow_cubic);
                if !s.ends_with("re ") {
                    break (s, poly);
                }
            };
            pdf += &s;
            pdf += if eo { "W* n\n" } else { "W n\n" };
            clips.push(poly);
        }

        let steps = 8 + rng.usize(10);
        for _ in 0..steps {
            match rng.usize(10) {
                0..=4 => {
                    // Add a clip (NonZero or EvenOdd) and paint full page or a partial shape.
                    let eo = rng.usize(2) == 1;
                    let (s, poly) = random_shape(&mut rng, side as f64, eo, allow_cubic);
                    pdf += &s;
                    pdf += if eo { "W* n\n" } else { "W n\n" };
                    clips.push(poly);
                }
                5 if stack.len() < 4 => {
                    pdf += "q\n";
                    stack.push(clips.clone());
                }
                6 if !stack.is_empty() => {
                    pdf += "Q\n";
                    clips = stack.pop().unwrap();
                }
                _ => {
                    // Paint either the full page or all of a random shape with an opaque colour.
                    let c = [rng.f64(0.0, 1.0) as f32, rng.f64(0.0, 1.0) as f32, rng.f64(0.0, 1.0) as f32];
                    // Quantise colour decimals to match PDF text exactly.
                    let c = [(c[0] * 1000.0).round() / 1000.0, (c[1] * 1000.0).round() / 1000.0, (c[2] * 1000.0).round() / 1000.0];
                    pdf += &format!("{:.3} {:.3} {:.3} rg ", c[0], c[1], c[2]);
                    if rng.usize(3) != 0 {
                        pdf += &format!("0 0 {side} {side} re f\n");
                        ops.push((clips.clone(), None, c));
                    } else {
                        // All of a shape that the clips let through: the shape is one clip more. Painted
                        // as a shape its own edges are smooth, as under no clip, and not of the samples.
                        let feo = rng.usize(2) == 1;
                        let (fs, fpoly) = random_shape(&mut rng, side as f64, feo, false);
                        pdf += "q ";
                        pdf += &fs;
                        pdf += if feo { "W* n " } else { "W n " };
                        pdf += &format!("0 0 {side} {side} re f Q\n");
                        ops.push((clips.clone(), Some(fpoly), c));
                    }
                }
            }
        }
        // Always paint once at the end so the clip chain is exercised even if the loop only clipped.
        let c = [0.2f32, 0.7f32, 0.4f32];
        pdf += &format!("0.200 0.700 0.400 rg 0 0 {side} {side} re f\n");
        ops.push((clips.clone(), None, c));
        while !stack.is_empty() {
            pdf += "Q\n";
            stack.pop();
        }

        let got = render_pdf(&pdf, "", "", side as f64, side as f64, side as u32);
        let want = brute_force_8x8(side, &ops);
        let max_d = got.rgb.iter().zip(&want).map(|(&a, &b)| a.abs_diff(b)).max().unwrap_or(0);
        let mean_d: f64 = got.rgb.iter().zip(&want).map(|(&a, &b)| a.abs_diff(b) as f64).sum::<f64>() / want.len() as f64;
        if allow_cubic {
            // Flattening tolerance 0.015 px can shift at most a handful of samples right on a curve.
            assert!(mean_d < 0.05 && max_d <= 8, "cubic round {round}: mean_d={mean_d:.4} max_d={max_d}\n{pdf}");
        } else {
            // Straight polygons must match the 8×8 point sampler to <= 1 LSB (f32 rounding).
            assert!(max_d <= 1, "poly round {round}: mean_d={mean_d:.4} max_d={max_d}\n{pdf}");
        }
    }
}

#[test]
fn q_restore_and_even_odd_clips() {
    // Nested `q`/`Q` with shared diagonal edges across branches, plus EvenOdd ring clip (`W*`).
    let side = 40usize;
    let pdf = "\
q
  4 4 32 32 re 12 12 16 16 re W* n
  0 0 m 40 0 l 40 40 l h W n
  1 0 0 rg 0 0 40 40 re f
  q
    8 8 24 24 re W n
    0 0 1 rg 0 0 40 40 re f
  Q
  0 1 0 rg 0 0 20 20 re f
Q
0 0 m 40 0 l 40 40 l h W n
0 0 m 40 0 l 40 40 l h W n
0.5 0.5 0 rg 0 0 10 10 re f
";
    let img = render_pdf(pdf, "", "", side as f64, side as f64, side as u32);
    // Inside the EvenOdd hole (PDF x=20, y=20 -> dev x=20, y=20): untouched white!
    assert_eq!(px(&img, 20, 20), [255, 255, 255]);
    // Inside outer ring, below diagonal, inside inner 8..32 box (PDF x=30, y=10 -> dev x=30, y=30): blue!
    assert_eq!(px(&img, 30, 30), [0, 0, 255]);
    // Inside outer ring, below diagonal, outside inner 8..32 box (PDF x=34, y=6 -> dev x=34, y=34): red!
    assert_eq!(px(&img, 34, 34), [255, 0, 0]);
    // Restored after inner Q: green inside 0..20 × 0..20 and ring and below diagonal (PDF x=10, y=6 -> dev x=10, y=34): green!
    assert_eq!(px(&img, 10, 34), [0, 255, 0]);
    // Restored after outer Q: olive inside 0..10 × 0..10 and below diagonal (PDF x=8, y=2 -> dev x=8, y=38): [128, 128, 0]!
    let olive = px(&img, 8, 38);
    assert!(olive[0].abs_diff(128) <= 1 && olive[1].abs_diff(128) <= 1 && olive[2] == 0, "{olive:?}");
    // Above diagonal inside 0..10 × 0..10 (PDF x=2, y=8 -> dev x=2, y=32): white!
    assert_eq!(px(&img, 2, 32), [255, 255, 255]);
}

#[test]
fn nested_clips_inside_transparency_groups() {
    // Nested shared-edge clips inside isolated, non-isolated, and knockout transparency groups,
    // plus a nested clip applied when compositing the group onto the page.
    let inner = "\
0 0 m 64 0 l 64 64 l h W n
0 0 m 64 0 l 64 64 l h W n
1 0 0 rg 0 0 64 64 re f
20 0 m 64 0 l 64 44 l h W n
0 0 1 rg 0 0 64 64 re f
";
    for (group_dict, gs_dict) in [
        ("/Group<</S/Transparency/I true>>", "/ca 0.5"),
        ("/Group<</S/Transparency/I false>>", "/ca 0.5"),
        ("/Group<</S/Transparency/I false/BM/Multiply>>", "/ca 0.5/BM/Multiply"),
        ("/Group<</S/Transparency/I true/K true>>", "/ca 1.0"),
    ] {
        let objects = format!(
            "10 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 64 64]{group_dict}/Length {}>>stream\n{inner}endstream endobj\n\
             11 0 obj<<{gs_dict}>>endobj\n",
            inner.len(),
        );
        // Also clip the group itself with two nested copies of a large triangle.
        let content = "0 0 m 64 0 l 64 64 l h W n 0 0 m 64 0 l 64 64 l h W n /G gs /F Do\n";
        let img = render_pdf(content, "/XObject<</F 10 0 R>>/ExtGState<</G 11 0 R>>", &objects, 64.0, 64.0, 64);
        // Outside outer triangle (dev 8, 8): white.
        assert_eq!(px(&img, 8, 8), [255, 255, 255], "{group_dict}");
        // Inside red-only zone (dev 30, 50 -> PDF 30, 14: x-y=16 < 20, x>y): red at group alpha!
        let r = px(&img, 30, 50);
        // Inside blue zone (dev 50, 50 -> PDF 50, 14: x-y=36 > 20): blue at group alpha!
        let b = px(&img, 50, 50);
        if gs_dict.contains("0.5") {
            assert!(r[0] == 255 && r[1].abs_diff(128) <= 3 && r[2].abs_diff(128) <= 3, "{group_dict} r={r:?}");
            assert!(b[0].abs_diff(128) <= 3 && b[1].abs_diff(128) <= 3 && b[2] == 255, "{group_dict} b={b:?}");
        } else {
            assert_eq!(r, [255, 0, 0], "{group_dict}");
            assert_eq!(b, [0, 0, 255], "{group_dict}");
        }
    }
}

#[test]
fn long_clip_chain_no_stack_overflow_or_memory_explosion() {
    // Run on a tiny 512 KB stack: 150,000 nested clips (> MAX_CLIP_DEPTH = 131,072) exercises
    // both long lazy chains, parallel baking to BitCov, and iterative Drop of deep Arc chains.
    let h = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(|| {
            let lim = IRect::new(0, 0, 64, 64);
            let mut clip = Clip::rect(lim);
            let mut p = Path::new();
            p.move_to(4.0, 4.0);
            p.line_to(60.0, 4.0);
            p.line_to(60.0, 60.0);
            p.close();
            for _ in 0..150_000 {
                clip = clip.intersect_path(&p, &Matrix::IDENTITY, FillRule::NonZero, lim).unwrap();
            }
            assert!(!clip.is_empty());
            // Also build a 100,000-node unbaked chain and drop it on this small stack.
            let mut chain = Clip::rect(lim);
            for _ in 0..100_000 {
                chain = chain.intersect_path(&p, &Matrix::IDENTITY, FillRule::NonZero, lim).unwrap();
            }
            drop(chain);
            drop(clip);
        })
        .unwrap();
    h.join().unwrap();

    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        let peak = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).and_then(|v| v.trim().strip_suffix(" kB")?.parse::<u64>().ok());
        assert!(peak.is_none_or(|kb| kb < 1_000_000), "memory exploded: {peak:?} kB");
    }
}

fn determinism_scene() -> Vec<u8> {
    let side = 256usize;
    let mut rng = Rng(0xDEAD_BEEF_CAFE_0042);
    let mut pdf = String::new();
    let mut depth = 0usize;
    for step in 0..160 {
        if step % 25 == 0 && depth < 3 {
            pdf += "q\n";
            depth += 1;
        } else if step % 37 == 0 && depth > 0 {
            pdf += "Q\n";
            depth -= 1;
        }
        let eo = step % 3 == 0;
        let (s, _) = random_shape(&mut rng, side as f64, eo, step % 2 == 0);
        pdf += &s;
        pdf += if eo { "W* n\n" } else { "W n\n" };
        let r = rng.f64(0.0, 1.0);
        let g = rng.f64(0.0, 1.0);
        let b = rng.f64(0.0, 1.0);
        pdf += &format!("{r:.3} {g:.3} {b:.3} rg 0 0 {side} {side} re f\n");
    }
    while depth > 0 {
        pdf += "Q\n";
        depth -= 1;
    }
    render_pdf(&pdf, "", "", side as f64, side as f64, side as u32).rgb
}

#[test]
fn same_picture_across_thread_counts() {
    if let Ok(val) = std::env::var("H1_CLIP_DET_CHILD") {
        let n: usize = val.parse().unwrap();
        h1_core::sys::set_threads(n);
        let rgb = determinism_scene();
        let out = std::env::var("H1_CLIP_DET_OUT").unwrap();
        std::fs::write(out, rgb).unwrap();
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let base = std::env::temp_dir().join(format!("h1_clip_det_{}", std::process::id()));
    let mut results = Vec::new();
    for threads in [1usize, 2, 4] {
        let out = base.with_extension(format!("t{threads}.bin"));
        let status = std::process::Command::new(&exe)
            .args(["--exact", "same_picture_across_thread_counts", "--nocapture"])
            .env("H1_CLIP_DET_CHILD", threads.to_string())
            .env("H1_CLIP_DET_OUT", &out)
            .status()
            .unwrap();
        assert!(status.success(), "child with {threads} threads failed");
        let bytes = std::fs::read(&out).unwrap();
        let _ = std::fs::remove_file(&out);
        results.push((threads, bytes));
    }
    for (threads, bytes) in &results[1..] {
        assert_eq!(&results[0].1, bytes, "1-thread vs {threads}-thread output differed");
    }
}

/// The largest difference between two pictures.
fn apart(a: &Rendered, b: &Rendered) -> u8 {
    a.rgb.iter().zip(&b.rgb).map(|(&a, &b)| a.abs_diff(b)).max().unwrap_or(0)
}

#[test]
fn rectangles_over_one_shape_keep_it_exact() {
    let page = "0 0.4 0.9 rg 0 0 64 64 re f\n";
    let draw = |clips: &str| render_pdf(&format!("{clips}{page}"), "", "", 64.0, 64.0, 64);
    // Rectangles in rectangles are the one they share.
    let one = draw("10.27 12.61 30.17 20.44 re W n\n");
    let two = draw("10.27 3.3 40.7 29.75 re W n 1.1 12.61 39.34 45.9 re W n\n");
    assert!(apart(&one, &two) <= 1);
    assert!(apart(&one, &draw("10.27 3.3 40.7 29.75 re W n 0 0 64 64 re W n 1.1 12.61 39.34 45.9 re W n\n")) <= 1);
    // A triangle and a rectangle, in either order, are the polygon they share.
    let (tri, rect) = ("0 0 m 64 0 l 64 64 l h W n\n", "20.3 5.55 30.3 51.2 re W n\n");
    let both = draw("20.3 5.55 m 50.6 5.55 l 50.6 50.6 l 20.3 20.3 l h W n\n");
    assert!(apart(&both, &draw(&format!("{tri}{rect}"))) <= 1);
    assert!(apart(&both, &draw(&format!("{rect}{tri}"))) <= 1);
    assert!(apart(&both, &draw(&format!("20.3 0 43.7 64 re W n {tri} 0 5.55 50.6 58 re W n\n"))) <= 1);
    // Two contours, one going on from where the other was closed, with a hole by either rule.
    for (op, inner) in [("W", "30 20 m 20 20 l 20 40 l 40 40 l 40 20 l h"), ("W*", "30 20 m 40 20 l 40 40 l 20 40 l 20 20 l h")] {
        let ring = format!("10 10 m 50 10 l 50 50 l 10 50 l h {inner} {op} n\n");
        let cut = draw(&format!("{ring} 5.5 5.5 20.25 60 re W n\n"));
        assert_eq!(px(&cut, 15, 34), [0, 102, 230]);
        assert_eq!(px(&cut, 22, 34), [255, 255, 255]);
        assert_eq!(px(&cut, 22, 50), [0, 102, 230]);
        assert_eq!(px(&cut, 25, 50), [64, 140, 236]);
        assert_eq!(px(&cut, 27, 50), [255, 255, 255]);
    }
}

#[test]
fn a_long_path_clips_like_a_short_one() {
    let page = "0 g 0 0 200 200 re f\n";
    let k = 0.5522847498 * 90.3;
    let (a, b) = (100.0 + k, 100.0 - k);
    let corners = [(190.3, 100.0), (100.0, 190.3), (9.7, 100.0), (100.0, 9.7), (190.3, 100.0)];
    let handles = [[(190.3, a), (a, 190.3)], [(b, 190.3), (9.7, a)], [(9.7, b), (b, 9.7)], [(a, 9.7), (190.3, b)]];
    let mut round = String::from("190.3 100 m ");
    let mut many = round.clone();
    for (ends, [c, d]) in corners.windows(2).zip(handles) {
        round += &format!("{} {} {} {} {} {} c ", c.0, c.1, d.0, d.1, ends[1].0, ends[1].1);
        for i in 1..=2250 {
            let t = i as f64 / 2250.0;
            let u = 1.0 - t;
            let at = |p: f64, q: f64, r: f64, s: f64| u * u * u * p + 3.0 * u * u * t * q + 3.0 * u * t * t * r + t * t * t * s;
            many += &format!("{:.5} {:.5} l\n", at(ends[0].0, c.0, d.0, ends[1].0), at(ends[0].1, c.1, d.1, ends[1].1));
        }
    }
    round += "h W n\n";
    many += "h W n\n";
    let rect = "30.4 -5 100.9 111.3 re W n\n";
    for (a, b) in [(round.clone(), many.clone()), (format!("{rect}{round}"), format!("{rect}{many}"))] {
        let a = render_pdf(&format!("{a}{page}"), "", "", 200.0, 200.0, 600);
        let b = render_pdf(&format!("{b}{page}"), "", "", 200.0, 200.0, 600);
        assert!(apart(&a, &b) <= 6, "{}", apart(&a, &b));
    }
    // Over a rectangle that comes later it is one more shape.
    let a = render_pdf(&format!("{round}{rect}{page}"), "", "", 200.0, 200.0, 600);
    let b = render_pdf(&format!("{many}{rect}{page}"), "", "", 200.0, 200.0, 600);
    assert!(apart(&a, &b) <= 48, "{}", apart(&a, &b));
}

#[test]
fn seventy_thousand_edges_on_a_row_count_right() {
    // Slivers that cross every sample row of the page, next to a square, all under a second clip.
    let mut content = String::from("0 0 m 64 0 l 32 90 l h W n\n40 20 m 60 20 l 60 40 l 40 40 l h\n");
    for _ in 0..35_000 {
        content += "10 1 m 10.3 63 l 10.6 1 l h\n";
    }
    content += "W* n 0 g 0 0 64 64 re f\n";
    let img = render_pdf(&content, "", "", 64.0, 64.0, 64);
    assert_eq!(px(&img, 45, 34), [0, 0, 0]);
    assert_eq!(px(&img, 10, 34), [255, 255, 255]);
    assert_eq!(px(&img, 30, 34), [255, 255, 255]);
}

#[test]
fn a_corner_between_two_samples_holds_none() {
    // Triangles that end in a point: where both sides cross a row of samples between the same two,
    // nothing of the row is left. Their upright side lies on the edge of a pixel, and what is painted
    // through them is not opaque. Elsewhere there is more of the same clip, further to the right.
    let first = "1 0 m 63 0 l 63 63 l 1 63 l h 2 2 m 4 4 l 2 4 l h W n\n";
    for second in ["40 10 m 40 30 l 30 10 l h", "40 10 m 40 30.3 l 38.6 10 l h", "40 30 m 40 10 l 38 30 l h"] {
        let second = format!("{second} 50 40 m 60 40 l 60 50 l h W n\n");
        for paint in ["/A gs 1 0 0 rg 0 0 64 64 re f\n", "/A gs 1 0 0 rg 20 0 30 30 re f\n", "1 0 0 rg 0 0 64 64 re f\n"] {
            let img = render_pdf(&format!("{first}{second}{paint}"), "/ExtGState<</A<</ca .5>>>>", "", 64.0, 64.0, 64);
            let ink = |x: usize| (24..64).map(|y| 255 - px(&img, x, y)[2] as u32).sum::<u32>();
            assert!(ink(39) > 255 && ink(40) == 0, "{second}{paint}: {} {}", ink(39), ink(40));
        }
    }
}

#[test]
fn a_level_edge_beside_narrow_paint_still_clips() {
    // The second clip has one edge that is exactly level. The paint is a narrow sliver across it, far
    // from every other edge, so that only the level edge parts what is seen from what is not.
    let first = "1 0 m 63 0 l 63 63 l 1 62 l h W n\n";
    let above = "4 20.5 m 60 20.5 l 60 60 l 30 63 l 4 60 l h W n\n";
    let below = "4 20.5 m 60 20.5 l 60 3 l 30 1 l 4 3 l h W n\n";
    let curved = "4 20.5 m 20 20.5 40 20.5 60 20.5 c 60 60 l 30 63 l 4 60 l h W n\n";
    let sliver = "30 10 m 32 10 l 33 30 l 31 30 l h f\n";
    for (second, over, under) in [(above, true, false), (below, false, true), (curved, true, false)] {
        for paint in ["1 0 0 rg ", "/A gs 1 0 0 rg "] {
            for sliver in [sliver, "31 10 2 20 re f\n"] {
                let img = render_pdf(&format!("{first}{second}{paint}{sliver}"), "/ExtGState<</A<</ca .5>>>>", "", 64.0, 64.0, 64);
                let ink = |rows: std::ops::Range<usize>| rows.map(|y| (0..64).map(|x| 255 - px(&img, x, y)[2] as u32).sum::<u32>()).collect::<Vec<_>>();
                assert!(ink(34..43).iter().all(|&v| (v > 200) == over && (v > 0) == over), "{second}{paint}{sliver}: {:?}", ink(34..43));
                assert!(ink(44..54).iter().all(|&v| (v > 200) == under && (v > 0) == under), "{second}{paint}{sliver}: {:?}", ink(44..54));
            }
        }
    }
}

#[test]
fn the_clip_a_group_is_laid_through_counts_for_the_tape() {
    // The tape keeps the clip until it is played, and is played ahead of time once it keeps too much.
    let all = IRect { x0: 0, y0: 0, x1: 64, y1: 64 };
    let teeth = |n: usize| {
        let mut p = Path::new();
        p.move_to(0.0, 0.0);
        for i in 0..n {
            p.line_to(64.0 * i as f64 / n as f64, 60.0);
            p.line_to(64.0 * (i as f64 + 0.5) / n as f64, 4.0);
        }
        p.close();
        Clip::rect(all).intersect_path(&p, &Matrix::IDENTITY, FillRule::NonZero, all).unwrap()
    };
    let work = |clip: &Clip| {
        let mut t = Tape::new(64, 64);
        t.push(all, true, false, false);
        t.pop(clip, 1.0, Blend::Normal, None);
        t.finish_of(1).work
    };
    let (few, many) = (work(&teeth(2)), work(&teeth(3000)));
    assert!(many > few + 6000 * 16, "{few} and {many}");
}

#[test]
fn a_deep_chain_is_resolved_like_a_short_one() {
    // The same clips, one inside another and side by side, with paint that is not opaque at every
    // level: first below two shapes that hold the whole page, then below forty. On the page, and in a
    // cell as large as the page, which is drawn at once.
    let mut s = 7u64;
    let mut below = |n: u64| {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (s >> 33) % n
    };
    for round in 0..12 {
        let mut scene = String::new();
        // How many clips are on at each `q`, so that the short chain stays short.
        let mut on = vec![0];
        for _ in 0..120 {
            match below(8) {
                0..=2 if *on.last().unwrap() < 12 => {
                    *on.last_mut().unwrap() += 1;
                    let p: Vec<u64> = (0..8).map(|i| below(70) + [0, 0, 130, 0, 130, 130, 0, 130][i]).collect();
                    let rule = ["W", "W*"][below(2) as usize];
                    scene += &format!("{} {} m {} {}.3 l {} {} l {}.7 {} l h {rule} n\n", p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]);
                }
                3 => {
                    on.push(*on.last().unwrap());
                    scene += "q\n";
                }
                4 if on.len() > 1 => {
                    on.pop();
                    scene += "Q\n";
                }
                _ => scene += &format!(".{} .{} .{} rg {} {} {} {} re f\n", below(10), below(10), below(10), below(150), below(150), 1 + below(90), 1 + below(90)),
            }
        }
        scene += &"Q\n".repeat(on.len() - 1);
        let through = |covers: usize| {
            let content = format!("/A gs\n{}{scene}", "-9 -9 m 900 -8 l -8 900 l h W n\n".repeat(covers));
            let cell = format!(
                "9 0 obj<</PatternType 1/PaintType 1/TilingType 1/BBox[0 0 200 200]/XStep 900/YStep 900/Resources<</ExtGState<</A<</ca .5>>>>>>/Length {}>>stream\n{content}\nendstream endobj",
                content.len()
            );
            let page = render_pdf(&content, "/ExtGState<</A<</ca .5>>>>", "", 200.0, 200.0, 200);
            let drawn = render_pdf("/Pattern cs /P scn 0 0 200 200 re f", "/Pattern<</P 9 0 R>>", &cell, 200.0, 200.0, 200);
            (page.rgb, drawn.rgb)
        };
        let (short, long) = (through(2), through(40));
        assert!(short.0.iter().any(|&v| v != 255), "round {round} shows nothing");
        assert!(short.0 == long.0, "round {round} on the page");
        assert!(short.1 == long.1, "round {round} in a cell");
    }
}

#[test]
fn paint_at_every_level_of_a_deep_chain_ends_soon() {
    // Going through the whole chain for each of them took the square of the depth: minutes.
    let mut content = String::from("/A gs\n");
    for i in 0..60_000 {
        content += &format!("0 0.{} m 64 0 l 63.{} 64 l 0 64 l h W n {} {} 2 2 re f\n", i % 10, i % 7, i % 61, i * 7 % 61);
    }
    let begun = std::time::Instant::now();
    let img = render_pdf(&content, "/ExtGState<</A<</ca .5>>>>", "", 64.0, 64.0, 64);
    // What is painted over a thousand times.
    assert!(px(&img, 30, 36)[0] < 9);
    assert!(begun.elapsed().as_secs() < 60, "{:?}", begun.elapsed());
}

#[test]
fn a_clip_of_many_thousands_of_edges_takes_the_grid_of_sums() {
    // So many edges cross every sample row that their crossings are summed on a grid instead of
    // listed. Teeth on the even columns, each one a hundred times; then two blocks that touch at
    // x = 50 and turn opposite ways, three thousand times each, so that the winding number goes
    // from far below zero to far above it on one sample.
    let under = "-10 -10 m 110 -10 l 120 50 l 110 110 l -10 110 l h W n\n";
    let mut comb = String::from(under);
    for _ in 0..100 {
        for i in 0..50 {
            comb += &format!("{} 0 1 100 re\n", 2 * i);
        }
    }
    for (rule, copies) in [("W", 100), ("W*", 101)] {
        let mut content = comb.clone();
        if copies == 101 {
            for i in 0..50 {
                content += &format!("{} 0 1 100 re\n", 2 * i);
            }
        }
        content += &format!("{rule} n 1 0 0 rg 0 0 100 100 re f\n");
        let img = render_pdf(&content, "", "", 100.0, 100.0, 100);
        for y in [0, 37, 63, 64, 99] {
            for x in 0..100 {
                let want = if x % 2 == 0 { [255, 0, 0] } else { [255, 255, 255] };
                assert_eq!(px(&img, x, y), want, "{rule} at {x}, {y}");
            }
        }
    }
    for (rule, copies) in [("W", 3000), ("W*", 3001)] {
        let mut content = String::from(under);
        for _ in 0..copies {
            content += "10 0 m 10 100 l 50 100 l 50 0 l h 50 0 m 90 0 l 90 100 l 50 100 l h\n";
        }
        content += &format!("{rule} n 0 0 1 rg 0 0 100 100 re f\n");
        let img = render_pdf(&content, "", "", 100.0, 100.0, 100);
        for y in [0, 50, 99] {
            for x in 0..100 {
                let want = if (10..90).contains(&x) { [0, 0, 255] } else { [255, 255, 255] };
                assert_eq!(px(&img, x, y), want, "{rule} at {x}, {y}");
            }
        }
    }
}
