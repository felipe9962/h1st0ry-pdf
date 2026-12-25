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

/// Thirty thousand clips on a page 700 across, each inside the one before and with the whole page
/// painted under it.
fn onion() -> String {
    onion_under("0 0 700 700 re f")
}

/// The same clips with the page painted under each of them in the given way.
fn onion_under(paint: &str) -> String {
    let mut onion = String::new();
    for i in 0..30_000 {
        onion += &onion_clip(i);
        onion += &format!("W n .{} .{} .{} rg {paint}\n", i * 7 % 10, i * 3 % 10, i % 10);
    }
    onion
}

/// The outline of one of those clips.
fn onion_clip(i: usize) -> String {
    let turn = i as f64 * 0.37;
    let (cx, cy, r) = (350.0 + 9.0 * turn.cos(), 350.0 + 9.0 * turn.sin(), 335.0 - i as f64 * 0.01);
    let mut clip = String::new();
    for k in 0..16 {
        let a = (k as f64 + 0.5) * std::f64::consts::PI / 8.0;
        clip += &format!("{:.3} {:.3} {} ", cx + r * a.cos(), cy + r * a.sin(), if k == 0 { "m" } else { "l" });
    }
    clip + "h "
}

/// Two thousand round clips on a page 1000 across, their middles going once around that of the
/// page, each with a colour and `paint` under it; and the outline of the first of them.
fn round_onion(paint: &str) -> (String, String) {
    use std::f64::consts::{FRAC_PI_4, PI, TAU};
    let h = 4.0 / 3.0 * (PI / 16.0).tan();
    let (mut onion, mut first) = (String::new(), String::new());
    for n in 0..2000 {
        let (s, c) = (TAU * n as f64 / 2000.0).sin_cos();
        let (cx, cy, r) = (500.0 + 4.0 * c, 500.0 + 4.0 * s, 480.0);
        let mut clip = format!("{:.3} {:.3} m ", cx + r, cy);
        for i in 0..8 {
            let ((s0, c0), (s1, c1)) = ((i as f64 * FRAC_PI_4).sin_cos(), ((i + 1) as f64 * FRAC_PI_4).sin_cos());
            let (p0, p1) = ((cx + r * c0, cy + r * s0), (cx + r * c1, cy + r * s1));
            clip += &format!(
                "{:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c ",
                p0.0 - h * r * s0,
                p0.1 + h * r * c0,
                p1.0 + h * r * s1,
                p1.1 - h * r * c1,
                p1.0,
                p1.1
            );
        }
        if n == 0 {
            first = clip.clone();
        }
        onion += &format!("{clip}W n {:.3} {:.3} {:.3} rg {paint}\n", (n * 7 % 97) as f64 / 97.0, (n * 3 % 89) as f64 / 89.0, (n % 83) as f64 / 83.0);
    }
    (onion, first)
}

/// How many values of two pictures are further apart than `by`.
fn further(a: &[u8], b: &[u8], by: u8) -> usize {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).filter(|&(&a, &b)| a.abs_diff(b) > by).count()
}

/// The picture of a page 700 across, and how long it took.
fn timed(content: &str, resources: &str, objects: &str) -> (Vec<u8>, std::time::Duration) {
    let begun = std::time::Instant::now();
    let img = render_pdf(content, resources, objects, 700.0, 700.0, 700);
    (img.rgb, begun.elapsed())
}

#[test]
fn an_onion_in_a_knockout_group_is_peeled_like_one_on_the_page() {
    // Thousands of clips, each inside the one before and with the whole page painted under it, are
    // resolved by samples and from the front. So they are in a knockout group, where paint that hides
    // what is under it is what it is anywhere: there every coat used to be painted in full, which
    // took minutes.
    let onion = onion();
    let (page, plain) = timed(&onion, "", "");
    assert!(page.iter().any(|&v| v != 255));
    for kind in ["/K true", "/K true/I true"] {
        let form = format!(
            "9 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 700 700]/Group<</S/Transparency{kind}>>/Length {}>>stream\n{onion}\nendstream endobj",
            onion.len()
        );
        let (inside, took) = timed("/F Do", "/XObject<</F 9 0 R>>", &form);
        let far = page.iter().zip(&inside).filter(|&(&a, &b)| a.abs_diff(b) > 1).count();
        assert_eq!(far, 0, "{kind}: {far} values are not those of the page");
        assert!(took < plain * 8 + std::time::Duration::from_secs(2), "{kind}: {took:?}, and {plain:?} on the page");
    }
}

#[test]
fn an_onion_is_peeled_whatever_covers_the_page() {
    // What is painted under each clip covers all that the clip lets through, and that is all that
    // counts: not that it is a rectangle with level sides. A square askew, a triangle, a circle,
    // a path that goes twice around: each used to be met with the clips sample by sample, every
    // one of them in full.
    let (page, plain) = timed(&onion(), "", "");
    let ways = [
        ("askew", "-400 150 m 550 -400 l 1100 550 l 150 1100 l h f"),
        ("askew by the matrix", "q .94 .342 -.342 .94 0 0 cm -400 -400 1800 1500 re f Q"),
        ("triangle", "-2000 -50 m 2700 -50 l 350 3000 l f"),
        ("circle", "950 350 m 950 681.4 681.4 950 350 950 c 18.6 950 -250 681.4 -250 350 c -250 18.6 18.6 -250 350 -250 c 681.4 -250 950 18.6 950 350 c f"),
        ("twice around", "-9 -9 m 709 -9 l 709 709 l -9 709 l h -20 -20 m 720 -20 l 720 720 l -20 720 l h f"),
        ("holes that are none", "-9 -9 718 718 re -30 -30 m 730 -30 l 730 730 l -30 730 l h -20 -20 m -20 720 l 720 720 l 720 -20 l h f*"),
    ];
    for (name, paint) in ways {
        let (seen, took) = timed(&onion_under(paint), "", "");
        let far = page.iter().zip(&seen).filter(|&(&a, &b)| a != b).count();
        assert_eq!(far, 0, "{name}: {far} values are not those of the page under a rectangle");
        assert!(took < plain * 8 + std::time::Duration::from_secs(2), "{name}: {took:?}, and {plain:?} under a rectangle");
    }
    // What leaves a part of the page out is not all that the clips let through.
    let (seen, _) = timed(&onion_under("-400 150 m 550 -400 l 1100 550 l 150 1100 l h -9 300 m 400 300 l 400 400 l -9 400 l h f*"), "", "");
    assert!(seen != page);
}

#[test]
fn an_onion_is_peeled_with_a_line_around_each_coat() {
    // The page filled and stroked as one object under each clip: the line runs along the edge of
    // the page, where no clip lets anything through, and what is left is the fill. Every line used
    // to be met with all the clips of its coat.
    let (page, plain) = timed(&onion(), "", "");
    for paint in ["0 0 700 700 re B", "-20 -20 740 740 re B", "-20 -20 740 740 re b*", "6 w -20 -20 m 720 -20 l 720 720 l -20 720 l b"] {
        let (seen, took) = timed(&onion_under(paint), "", "");
        assert_eq!(further(&seen, &page, 0), 0, "{paint}");
        assert!(took < plain * 8 + std::time::Duration::from_secs(2), "{paint}: {took:?}, and {plain:?} with no line");
    }
}

#[test]
fn an_onion_is_peeled_with_more_painted_on_each_coat() {
    // On every coat, after the page, something that covers a part of it: a bar, a frame, a line
    // around a square. What is seen at the end is the onion with that painted once on top of it
    // under its first clip, for every sample keeps the last coat that reached it and has that
    // over it where it falls. Each of those used to be met with the clips of its coat, all of them.
    let (_, plain) = timed(&onion(), "", "");
    let ways = [
        ("bar", "0 g 345 0 10 700 re f", 0),
        ("frame", "0 g 140 140 420 420 re 210 210 280 280 re f*", 0),
        ("line around a square", "2 w 140 140 420 420 re S", 0),
        // Edges that cut through pixels: there the one counts samples and the other measures.
        ("bar askew", "1 0 0 rg 300 -10 m 330 -10 l 420 710 l 390 710 l f", 6),
        ("disc", "0 1 0 rg 450 350 m 450 405.2 405.2 450 350 450 c 294.8 450 250 405.2 250 350 c 250 294.8 294.8 250 350 250 c 405.2 250 450 294.8 450 350 c f", 6),
    ];
    for (name, more, by) in ways {
        let (seen, took) = timed(&onion_under(&format!("0 0 700 700 re f {more}")), "", "");
        let (same, _) = timed(&format!("q {} Q q {}W n {more} Q", onion(), onion_clip(0)), "", "");
        let far = further(&seen, &same, by);
        assert_eq!(far, 0, "{name}: {far} values are not those of the onion with it on top");
        assert!(took < plain * 16 + std::time::Duration::from_secs(4), "{name}: {took:?}, and {plain:?} without it");
    }
}

#[test]
fn an_onion_is_peeled_under_coats_of_a_part_of_the_page() {
    // Coats that leave a half of the page out are the onion seen through that half; coats that
    // cover it in pieces, in one path or in several, are the onion.
    let (page, plain) = timed(&onion(), "", "");
    let (left, _) = timed(&format!("q 0 0 350 700 re W n {} Q", onion()), "", "");
    let ways = [
        ("left half", "0 0 350 700 re f", &left),
        ("two halves", "0 0 350 700 re f 350 0 350 700 re f", &page),
        ("two fills that overlap", "0 0 420 700 re f 280 0 420 700 re f", &page),
        ("two pieces that overlap", "0 0 420 700 re 280 0 420 700 re f", &page),
        ("four quarters", "0 0 350 350 re 350 0 350 350 re 0 350 350 350 re 350 350 350 350 re f", &page),
        ("two triangles", "0 0 m 700 0 l 700 700 l h 0 0 m 700 700 l 0 700 l h f", &page),
    ];
    for (name, paint, same) in ways {
        let (seen, took) = timed(&onion_under(paint), "", "");
        // A sample that lies on the very side of a clip is taken in or left out: one of the 64 of
        // a pixel, here and there.
        let far = further(&seen, same, 4);
        assert_eq!(far, 0, "{name}: {far} values are not those of the onion");
        assert!(further(&seen, same, 1) < 12, "{name}");
        assert!(took < plain * 16 + std::time::Duration::from_secs(4), "{name}: {took:?}, and {plain:?} under a rectangle");
    }
}

#[test]
fn round_clips_cut_every_part_of_a_coat_at_the_same_samples() {
    // Where the edge of a curve falls is found for the rows at hand, and not quite alike for other
    // rows: the parts of one coat, each with rows of its own, are cut by one look at every clip, or
    // a sample at an edge is left in two of them and painted twice, or in none.
    let side = |content: &str| render_pdf(content, "", "", 1000.0, 1000.0, 1000).rgb;
    let (onion, first) = round_onion("0 0 1000 1000 re f");
    let page = side(&onion);
    assert!(page.iter().any(|&v| v != 255));
    let half = side(&round_onion("0 0 500 1000 re f").0);
    assert_eq!(further(&half, &side(&format!("q 0 0 500 1000 re W n {onion} Q")), 0), 0, "half of the page");
    let bar = "0 g 495 0 10 1000 re f";
    let barred = side(&round_onion(&format!("0 0 1000 1000 re f {bar}")).0);
    assert_eq!(further(&barred, &side(&format!("q {onion} Q q {first}W n {bar} Q")), 0), 0, "a bar on each coat");
    // The pieces of one coat start anew from the clips now and then, and from there the edges of
    // the curves are found once more: what moves is within what a curve is known to.
    for paint in ["0 0 600 1000 re f 400 0 600 1000 re f", "0 0 600 1000 re 400 0 600 1000 re f"] {
        let seen = side(&round_onion(paint).0);
        assert_eq!(further(&seen, &page, 16), 0, "{paint}");
        assert!(further(&seen, &page, 0) < page.len() / 1000, "{paint}");
    }
}

#[test]
fn an_onion_is_peeled_under_shadings_and_patterns() {
    // A shading over the page under every clip, or a pattern of one: nothing can be seen through
    // it, so the coat under it is hidden as under a colour, and what is left at the end is the
    // shading through the first clip. Each one used to be painted in full, all over what its clip
    // let through.
    let resources = "/Shading<</S 9 0 R>>/Pattern<</P 10 0 R>>";
    let objects = "9 0 obj<</ShadingType 2/ColorSpace/DeviceRGB/Coords[0 0 700 700]/Function<</FunctionType 2/Domain[0 1]/C0[1 .2 .1]/C1[.1 .3 1]/N 1>>/Extend[true true]>>endobj
10 0 obj<</Type/Pattern/PatternType 2/Shading 9 0 R>>endobj";
    let (_, plain) = timed(&onion(), "", "");
    let (same, _) = timed(&format!("{}W n /S sh", onion_clip(0)), resources, objects);
    assert!(same.iter().any(|&v| v != 255));
    // A bar that keeps away from the edge of the first clip, where one thing painted over another
    // under the same edge would let the first show.
    let bar = "0 g 345 100 10 500 re f";
    let (barred, _) = timed(&format!("{}W n /S sh {bar}", onion_clip(0)), resources, objects);
    let ways = [
        ("shading", "/S sh", &same),
        ("pattern", "/Pattern cs /P scn 0 0 700 700 re f", &same),
        ("pattern under a path askew", "/Pattern cs /P scn -400 150 m 550 -400 l 1100 550 l 150 1100 l h f", &same),
        ("shading, and a bar", "/S sh 0 g 345 100 10 500 re f", &barred),
    ];
    for (name, paint, same) in ways {
        let (seen, took) = timed(&onion_under(paint), resources, objects);
        // Where the first clip cuts through a pixel the one counts samples and the other measures.
        let far = further(&seen, same, 16);
        assert_eq!(far, 0, "{name}: {far} values are not those of the shading under the first clip");
        assert!(further(&seen, same, 0) < same.len() / 100, "{name}");
        assert!(took < plain * 16 + std::time::Duration::from_secs(4), "{name}: {took:?}, and {plain:?} under a colour");
    }
}

#[test]
fn an_onion_is_peeled_under_tiles_that_hide() {
    // Tiles that fill their cells let nothing be seen between them, wherever they are looked at:
    // each coat of them hides the one under it, and what is left is the tiling through the first
    // clip. (Colours in fifths: a tenth falls half way between two levels, where the last bit of
    // a sum decides.)
    let resources = "/Pattern<</T 9 0 R/U 10 0 R>>/ColorSpace<</Own[/Pattern/DeviceRGB]>>";
    let objects = "9 0 obj<</Type/Pattern/PatternType 1/PaintType 1/TilingType 1/BBox[0 0 7 7]/XStep 7/YStep 7/Resources<<>>/Length 48>>stream
1 .8 .2 rg 0 0 7 7 re f .2 .4 .6 rg 1 1 3 3 re f
endstream endobj
10 0 obj<</Type/Pattern/PatternType 1/PaintType 2/TilingType 1/BBox[0 0 5 9]/XStep 5/YStep 9/Matrix[.8 .6 -.6 .8 3 2]/Resources<<>>/Length 12>>stream
0 0 5 9 re f
endstream endobj";
    let (_, plain) = timed(&onion(), "", "");
    let ways = [("tiles with their colours", "/Pattern cs /T scn"), ("tiles askew, of the colour of the state", "/Own cs .2 .6 .4 /U scn")];
    for (name, ink) in ways {
        let (same, _) = timed(&format!("{}W n {ink} 0 0 700 700 re f", onion_clip(0)), resources, objects);
        assert!(same.iter().any(|&v| v != 255), "{name}");
        let (seen, took) = timed(&onion_under(&format!("{ink} 0 0 700 700 re f")), resources, objects);
        // Where the first clip cuts through a pixel the one counts samples and the other measures.
        let far = further(&seen, &same, 16);
        assert_eq!(far, 0, "{name}: {far} values are not those of the tiling under the first clip");
        assert!(further(&seen, &same, 0) < same.len() / 100, "{name}");
        assert!(took < plain * 16 + std::time::Duration::from_secs(4), "{name}: {took:?}, and {plain:?} under a colour");
    }
}

#[test]
fn an_image_of_one_sample_is_the_fill_of_its_square() {
    // One sample, with no opacity of its own, is its colour all over the square of the image: it is
    // painted as that square filled, which is the same picture and has no pixels to be made first.
    let resources = "/XObject<</I 9 0 R/M 10 0 R/N 11 0 R/R 12 0 R/W 13 0 R>>/Pattern<</P 15 0 R>>/ExtGState<</G<</ca .5/BM/Multiply>>>>";
    let objects = "9 0 obj<</Type/XObject/Subtype/Image/Width 1/Height 1/ColorSpace/DeviceRGB/BitsPerComponent 8/Filter/ASCIIHexDecode/Length 7>>stream
4090e0>
endstream endobj
10 0 obj<</Type/XObject/Subtype/Image/Width 1/Height 1/ImageMask true/Filter/ASCIIHexDecode/Length 3>>stream
00>
endstream endobj
11 0 obj<</Type/XObject/Subtype/Image/Width 1/Height 1/ImageMask true/Filter/ASCIIHexDecode/Length 3>>stream
80>
endstream endobj
12 0 obj<</Type/XObject/Subtype/Image/Width 1/Height 1/ImageMask true/Decode[1 0]/Filter/ASCIIHexDecode/Length 3>>stream
80>
endstream endobj
13 0 obj<</Type/XObject/Subtype/Image/Width 2/Height 1/ColorSpace/DeviceRGB/BitsPerComponent 8/Filter/ASCIIHexDecode/Length 13>>stream
4090e04090e0>
endstream endobj
14 0 obj<</ShadingType 2/ColorSpace/DeviceRGB/Coords[0 0 100 100]/Function<</FunctionType 2/Domain[0 1]/C0[1 .2 .1]/C1[.1 .3 1]/N 1>>/Extend[true true]>>endobj
15 0 obj<</Type/Pattern/PatternType 2/Shading 14 0 R>>endobj";
    let page = |content: &str| render_pdf(content, resources, objects, 100.0, 100.0, 300).rgb;
    let blue = ".25098 .56471 .87843 rg";
    let under = "1 .8 .2 rg 0 0 100 60 re f";
    let pairs = [
        ("upright", "q 60 0 0 40 20 30 cm /I Do Q".to_string(), format!("{blue} 20 30 60 40 re f")),
        ("between pixels", "q 60.4 0 0 40.7 20.3 30.1 cm /I Do Q".into(), format!("{blue} 20.3 30.1 60.4 40.7 re f")),
        ("upside down", "q -60.4 0 0 -40.7 80.7 70.8 cm /I Do Q".into(), format!("{blue} 20.3 30.1 60.4 40.7 re f")),
        ("turned", "q 40 30 -30 40 50 10 cm /I Do Q".into(), format!("{blue} q 40 30 -30 40 50 10 cm 0 0 1 1 re f Q")),
        ("in the content", "q 60 0 0 40 20 30 cm BI /W 1 /H 1 /CS /RGB /BPC 8 /F /AHx ID 4090e0> EI Q".into(), format!("{blue} 20 30 60 40 re f")),
        ("the colour of the state is left alone", "1 0 0 rg q 60 0 0 40 20 30 cm /I Do Q 0 0 30 30 re f".into(), format!("{blue} 20 30 60 40 re f 1 0 0 rg 0 0 30 30 re f")),
        ("see-through and mixed", format!("{under} /G gs q 60.4 0 0 40.7 20.3 30.1 cm /I Do Q"), format!("{under} /G gs {blue} 20.3 30.1 60.4 40.7 re f")),
        ("under a clip", "20 50 m 50 12 l 83 47 l 55 90 l h W n q 100 0 0 100 0 0 cm /I Do Q".into(), format!("20 50 m 50 12 l 83 47 l 55 90 l h W n {blue} 0 0 100 100 re f")),
        ("stencil", ".9 .3 .1 rg q 60.4 0 0 40.7 20.3 30.1 cm /M Do Q".into(), ".9 .3 .1 rg 20.3 30.1 60.4 40.7 re f".into()),
        ("stencil that lets nothing through", ".9 .3 .1 rg q 60 0 0 40 20 30 cm /N Do Q".into(), String::new()),
        ("stencil the other way around", ".9 .3 .1 rg q 60 0 0 40 20 30 cm /R Do Q".into(), ".9 .3 .1 rg 20 30 60 40 re f".into()),
        ("stencil over a pattern", "/Pattern cs /P scn q 60.4 0 0 40.7 20.3 30.1 cm /M Do Q".into(), "/Pattern cs /P scn 20.3 30.1 60.4 40.7 re f".into()),
        // And so do two samples of one colour look, which go the way of every other image.
        ("two samples", "q 60 0 0 40 20 30 cm /W Do Q".into(), format!("{blue} 20 30 60 40 re f")),
    ];
    for (name, image, fill) in pairs {
        let (seen, same) = (page(&image), page(&fill));
        assert_eq!(further(&seen, &same, 1), 0, "{name}");
        assert_eq!(seen.iter().any(|&v| v != 255), !fill.is_empty(), "{name}");
    }
    // Under every clip of the onion, such an image is a coat like any other.
    let image = "/XObject<</I 9 0 R>>";
    let (_, plain) = timed(&onion(), "", "");
    let (same, _) = timed(&format!("{}W n {blue} 0 0 700 700 re f", onion_clip(0)), "", "");
    for paint in ["q 700 0 0 700 0 0 cm /I Do Q", "q 900 400 -400 900 100 -300 cm /I Do Q", "q 700 0 0 700 0 0 cm BI /W 1 /H 1 /CS /RGB /BPC 8 /F /AHx ID 4090e0> EI Q"] {
        let (seen, took) = timed(&onion_under(paint), image, objects);
        // Where the first clip cuts through a pixel the one counts samples and the other measures.
        assert_eq!(further(&seen, &same, 16), 0, "{paint}");
        assert!(further(&seen, &same, 1) < same.len() / 100, "{paint}");
        assert!(took < plain * 16 + std::time::Duration::from_secs(4), "{paint}: {took:?}, and {plain:?} under a rectangle");
    }
}

#[test]
fn one_clip_is_filled_alike_by_whatever_covers_it() {
    // Under a single clip too: what covers all that it lets through is its rectangle, whatever
    // its own outline, so the picture is that of a rectangle painted there.
    let clip = "20 50 m 50 12 l 83 47 l 55 90 l h W n .2 .5 .8 rg ";
    let page = render_pdf(&format!("{clip}0 0 100 100 re f"), "", "", 100.0, 100.0, 300).rgb;
    assert!(page.iter().any(|&v| v != 255));
    for paint in [
        "-90 50 m 50 -90 l 190 50 l 50 190 l h f",
        "-300 -10 m 400 -10 l 50 500 l f*",
        "150 50 m 150 105.2 105.2 150 50 150 c -5.2 150 -50 105.2 -50 50 c -50 -5.2 -5.2 -50 50 -50 c 105.2 -50 150 -5.2 150 50 c f",
        "q .8 .6 -.6 .8 0 0 cm -100 -200 400 400 re f Q",
    ] {
        let seen = render_pdf(&format!("{clip}{paint}"), "", "", 100.0, 100.0, 300).rgb;
        assert!(seen == page, "{paint}");
    }
    // With a corner of the clip left out it is another picture.
    let seen = render_pdf(&format!("{clip}-90 50 m 50 -90 l 80 50 l 50 190 l h f"), "", "", 100.0, 100.0, 300).rgb;
    assert!(seen != page);
}

#[test]
fn an_onion_of_coats_that_let_see_through_is_peeled_too() {
    // The same clips with every coat at half its opacity, or multiplied by what is under it: each
    // one painted in full was the whole page thirty thousand times.
    let onion = onion();
    let (page, plain) = timed(&onion, "", "");
    for veil in ["/H", "/M", "/S"] {
        let (seen, took) = timed(&format!("{veil} gs\n{onion}"), "/ExtGState<</H<</ca .5>>/M<</BM/Multiply>>/S<</BM/Screen/ca .25>>>>", "");
        assert!(seen != page, "{veil} changes nothing");
        assert!(took < plain * 8 + std::time::Duration::from_secs(2), "{veil}: {took:?}, and {plain:?} with paint that hides");
    }
}

#[test]
fn coats_that_let_see_through_add_up_at_each_sample_of_a_chain_of_clips() {
    // Clips with a notch, each inside the one before and with every edge on an eighth of a pixel, and
    // all that each lets through painted so that what is under it shows: at part of its opacity,
    // multiplied, screened. A sample has over it the coats of the clips it is in, and a pixel is the
    // mean of its samples: worked out here sample by sample with the formulas of the standard, on
    // the page, in a group that starts with nothing under it and in one that starts with the page.
    const BACK: [f64; 3] = [0.9, 0.8, 0.6];
    let edges = |j: usize| (2.0 + j as f64 * 0.375, 62.0 - j as f64 * 0.625);
    let colour = |j: usize| [(j * 7 % 10) as f64 / 10.0, (j * 3 % 10) as f64 / 10.0, (j % 10) as f64 / 10.0];
    // The name of each way of painting, its opacity and its blend mode: normal, multiply, screen, exclusion.
    let ways: [(&str, f64, usize); 6] = [("/H", 0.5, 0), ("/M", 1.0, 1), ("/N", 0.6, 1), ("/S", 0.7, 2), ("/X", 0.8, 3), ("/O", 1.0, 0)];
    let resources = "/ExtGState<</H<</ca .5/BM/Normal>>/M<</ca 1/BM/Multiply>>/N<</ca .6/BM/Multiply>>/S<</ca .7/BM/Screen>>/X<</ca .8/BM/Exclusion>>/O<</ca 1/BM/Normal>>>>";
    let blend = |mode: usize, under: f64, over: f64| match mode {
        0 => over,
        1 => under * over,
        2 => under + over - under * over,
        _ => under + over - 2.0 * under * over,
    };
    for (what, picked) in [("see-through", &[0][..]), ("multiplied", &[1]), ("multiplied in part", &[2]), ("screened", &[3]), ("excluded", &[4]), ("one of each", &[0, 1, 2, 3, 4, 5])] {
        let mut chain = String::new();
        for j in 0..40 {
            let (lo, hi) = edges(j);
            let [r, g, b] = colour(j);
            let name = ways[picked[j % picked.len()]].0;
            chain += &format!("{lo} {lo} m {hi} {lo} l {hi} {n} l {n} {n} l {n} {hi} l {lo} {hi} l h W n {r} {g} {b} rg {name} gs 0 0 64 64 re f\n", n = hi - 10.0);
        }
        // What the coats over the sample at `(x, y)` make of `under`, premultiplied with its alpha.
        let coated = |x: f64, y: f64, mut under: [f64; 4]| {
            for j in 0..40 {
                let (lo, hi) = edges(j);
                if !(x > lo && x < hi && y > lo && y < hi) || x > hi - 10.0 && y > hi - 10.0 {
                    break;
                }
                let (_, alpha, mode) = ways[picked[j % picked.len()]];
                let a = under[3];
                for (u, s) in under.iter_mut().zip(colour(j)) {
                    let straight = if a > 0.0 { *u / a } else { 0.0 };
                    *u = (1.0 - alpha) * *u + alpha * ((1.0 - a) * s + a * blend(mode, straight, s));
                }
                under[3] = a + alpha - a * alpha;
            }
            under
        };
        let back = format!("{} {} {} rg 0 0 64 64 re f\n", BACK[0], BACK[1], BACK[2]);
        let form = |group: &str| format!("9 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 64 64]/Resources<<{resources}>>/Group<</S/Transparency{group}>>/Length {}>>stream\n{chain}\nendstream endobj", chain.len());
        for (place, alone) in [("on the page", false), ("in a group of its own", true), ("in a group over the page", false)] {
            let img = match place {
                "on the page" => render_pdf(&format!("{back}{chain}"), resources, "", 64.0, 64.0, 64),
                "in a group of its own" => render_pdf(&format!("{back}/F Do"), "/XObject<</F 9 0 R>>", &form("/I true"), 64.0, 64.0, 64),
                _ => render_pdf(&format!("{back}/F Do"), "/XObject<</F 9 0 R>>", &form(""), 64.0, 64.0, 64),
            };
            let mut far = 0;
            for py in 0..64 {
                for px in 0..64 {
                    let mut sum = [0.0; 3];
                    for v in 0..8 {
                        for u in 0..8 {
                            let (x, y) = (px as f64 + (u as f64 + 0.5) / 8.0, 64.0 - (py as f64 + (v as f64 + 0.5) / 8.0));
                            let got = coated(x, y, if alone { [0.0; 4] } else { [BACK[0], BACK[1], BACK[2], 1.0] });
                            for j in 0..3 {
                                sum[j] += got[j] + (1.0 - got[3]) * BACK[j];
                            }
                        }
                    }
                    let o = (py * 64 + px) * 3;
                    for j in 0..3 {
                        let want = (sum[j] / 64.0 * 255.0).round() as i32;
                        if (img.rgb[o + j] as i32 - want).abs() > 1 {
                            far += 1;
                            if far < 4 {
                                eprintln!("{what} {place}: at {px}, {py} channel {j}: {} for {want}", img.rgb[o + j]);
                            }
                        }
                    }
                }
            }
            assert_eq!(far, 0, "{what} {place}: {far} values are not what the samples come to");
        }
    }
}

#[test]
fn an_onion_mixed_in_any_way_is_peeled_too() {
    // The same clips with every coat mixed with what is under it in a way that has no short form,
    // over a page that is not all one colour; in a knockout group, at half their opacity; under a
    // soft mask of two greys. Each coat painted in full was the whole page thirty thousand times.
    let onion = onion();
    let (page, plain) = timed(&onion, "", "");
    let soon = |what: &str, seen: &[u8], took: std::time::Duration| {
        assert!(seen != page, "{what} changes nothing");
        assert!(took < plain * 8 + std::time::Duration::from_secs(2), "{what}: {took:?}, and {plain:?} with paint that hides");
    };
    let back = "1 .8 .6 rg 0 0 400 700 re f .5 .9 .7 rg 300 100 400 300 re f .8 .8 1 rg 100 450 500 200 re f\n";
    let states = "/ExtGState<</D<</BM/Darken>>/F<</BM/Difference>>/L<</BM/Luminosity/ca .5>>/O<</BM/Overlay/ca .7>>/H<</ca .5>>/W<</SMask<</S/Luminosity/G 8 0 R>>>>>>";
    for way in ["/D", "/F", "/L", "/O"] {
        let (seen, took) = timed(&format!("{back}{way} gs\n{onion}"), states, "");
        soon(way, &seen, took);
    }
    for kind in ["/K true", "/K true/I true"] {
        let inside = format!("/H gs\n{onion}");
        let form = format!(
            "9 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 700 700]/Resources<<{states}>>/Group<</S/Transparency{kind}>>/Length {}>>stream\n{inside}\nendstream endobj",
            inside.len()
        );
        let (seen, took) = timed(&format!("{back}/F Do"), "/XObject<</F 9 0 R>>", &form);
        soon(kind, &seen, took);
    }
    let greys = ".3 g 0 0 350 700 re f .9 g 350 0 350 700 re f";
    let mask = format!("8 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 700 700]/Group<</S/Transparency/CS/DeviceGray>>/Length {}>>stream\n{greys}\nendstream endobj", greys.len());
    let (seen, took) = timed(&format!("{back}/W gs\n{onion}"), states, &mask);
    soon("under a mask", &seen, took);
}

#[test]
fn coats_mixed_in_any_way_add_up_at_each_sample_of_a_chain_of_clips() {
    // The notched clips again, with coats mixed with what is under them in the ways that have no
    // short form, one way to a chain and all of them in one: on the page, in groups, in knockout
    // groups, where a sample shows the last coat over it laid on what the group began with, and
    // under a soft mask of two greys, where a coat is as opaque as the mask lets it be. Worked out
    // here sample by sample with the formulas of the standard.
    const BACK: [f64; 3] = [0.9, 0.8, 0.6];
    let edges = |j: usize| (2.0 + j as f64 * 0.375, 62.0 - j as f64 * 0.625);
    let colour = |j: usize| [(j * 7 % 10) as f64 / 10.0, (j * 3 % 10) as f64 / 10.0, (j % 10) as f64 / 10.0];
    let ways: [(&str, f64); 9] = [
        ("Darken", 1.0),
        ("Lighten", 0.6),
        ("Difference", 1.0),
        ("Overlay", 0.5),
        ("HardLight", 0.7),
        ("ColorDodge", 0.5),
        ("SoftLight", 1.0),
        ("Luminosity", 0.8),
        ("Normal", 0.5),
    ];
    let states: String = ways.iter().map(|(mode, alpha)| format!("/{mode}<</ca {alpha}/BM/{mode}>>")).collect();
    let resources = format!("/ExtGState<<{states}/Masked<</SMask<</S/Luminosity/G 8 0 R>>>>>>");
    fn lum(c: [f64; 3]) -> f64 {
        0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
    }
    fn mixed(mode: &str, under: [f64; 3], over: [f64; 3]) -> [f64; 3] {
        if mode == "Luminosity" {
            // The colour under it with the luminosity of the coat, brought back into range.
            let d = lum(over) - lum(under);
            let c = under.map(|v| v + d);
            let (l, lo, hi) = (lum(c), c.iter().cloned().fold(1.0, f64::min), c.iter().cloned().fold(0.0, f64::max));
            return c.map(|v| {
                let mut v = v;
                if lo < 0.0 {
                    v = l + (v - l) * l / (l - lo);
                }
                if hi > 1.0 {
                    v = l + (v - l) * (1.0 - l) / (hi - l);
                }
                v
            });
        }
        let hard = |b: f64, s: f64| if s <= 0.5 { b * 2.0 * s } else { b + (2.0 * s - 1.0) - b * (2.0 * s - 1.0) };
        std::array::from_fn(|j| {
            let (b, s) = (under[j], over[j]);
            match mode {
                "Darken" => b.min(s),
                "Lighten" => b.max(s),
                "Difference" => (b - s).abs(),
                "Overlay" => hard(s, b),
                "HardLight" => hard(b, s),
                "ColorDodge" => {
                    if s < 1.0 {
                        (b / (1.0 - s)).min(1.0)
                    } else {
                        1.0
                    }
                }
                "SoftLight" => {
                    if s <= 0.5 {
                        b - (1.0 - 2.0 * s) * b * (1.0 - b)
                    } else {
                        let d = if b <= 0.25 { ((16.0 * b - 12.0) * b + 4.0) * b } else { b.sqrt() };
                        b + (2.0 * s - 1.0) * (d - b)
                    }
                }
                _ => s,
            }
        })
    }
    let all: Vec<usize> = (0..ways.len()).collect();
    let mut chains: Vec<(&str, Vec<usize>)> = ways[..8].iter().enumerate().map(|(k, w)| (w.0, vec![k])).collect();
    chains.push(("one of each", all));
    for (what, picked) in &chains {
        let mut chain = String::new();
        for j in 0..40 {
            let (lo, hi) = edges(j);
            let [r, g, b] = colour(j);
            let name = ways[picked[j % picked.len()]].0;
            chain += &format!("{lo} {lo} m {hi} {lo} l {hi} {n} l {n} {n} l {n} {hi} l {lo} {hi} l h W n {r} {g} {b} rg /{name} gs 0 0 64 64 re f\n", n = hi - 10.0);
        }
        // What the coats over the sample at `(x, y)` make of `under`, premultiplied with its alpha,
        // with `veil` of each let through; in a knockout group only the last of them counts.
        let coated = |x: f64, y: f64, under: [f64; 4], veil: f64, knockout: bool| {
            let mut now = under;
            for j in 0..40 {
                let (lo, hi) = edges(j);
                if !(x > lo && x < hi && y > lo && y < hi) || x > hi - 10.0 && y > hi - 10.0 {
                    break;
                }
                let (mode, alpha) = ways[picked[j % picked.len()]];
                let alpha = alpha * veil;
                let base = if knockout { under } else { now };
                let a = base[3];
                let straight = if a > 0.0 { [base[0] / a, base[1] / a, base[2] / a] } else { [0.0; 3] };
                let over = colour(j);
                let mix = if a > 0.0 { mixed(mode, straight, over) } else { over };
                for k in 0..3 {
                    now[k] = (1.0 - alpha) * base[k] + alpha * ((1.0 - a) * over[k] + a * mix[k]);
                }
                now[3] = a + alpha - a * alpha;
            }
            now
        };
        let back = format!("{} {} {} rg 0 0 64 64 re f\n", BACK[0], BACK[1], BACK[2]);
        let form = |group: &str| format!("9 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 64 64]/Resources<<{resources}>>/Group<</S/Transparency{group}>>/Length {}>>stream\n{chain}\nendstream endobj", chain.len());
        let greys = ".3 g 0 0 32 64 re f .9 g 32 0 32 64 re f";
        let mask = format!("8 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 64 64]/Group<</S/Transparency/CS/DeviceGray>>/Length {}>>stream\n{greys}\nendstream endobj", greys.len());
        let inside = "/XObject<</F 9 0 R>>";
        for (place, alone, knockout, masked) in [
            ("on the page", false, false, false),
            ("in a group of its own", true, false, false),
            ("in a group over the page", false, false, false),
            ("in a knockout group of its own", true, true, false),
            ("in a knockout group over the page", false, true, false),
            ("under a mask", false, false, true),
        ] {
            let img = match place {
                "on the page" => render_pdf(&format!("{back}{chain}"), &resources, "", 64.0, 64.0, 64),
                "in a group of its own" => render_pdf(&format!("{back}/F Do"), inside, &form("/I true"), 64.0, 64.0, 64),
                "in a group over the page" => render_pdf(&format!("{back}/F Do"), inside, &form(""), 64.0, 64.0, 64),
                "in a knockout group of its own" => render_pdf(&format!("{back}/F Do"), inside, &form("/I true/K true"), 64.0, 64.0, 64),
                "in a knockout group over the page" => render_pdf(&format!("{back}/F Do"), inside, &form("/K true"), 64.0, 64.0, 64),
                _ => render_pdf(&format!("{back}/Masked gs\n{chain}"), &resources, &mask, 64.0, 64.0, 64),
            };
            let mut far = 0;
            for py in 0..64 {
                for px in 0..64 {
                    let veil = if !masked {
                        1.0
                    } else if px < 32 {
                        0.3
                    } else {
                        0.9
                    };
                    let mut sum = [0.0; 3];
                    for v in 0..8 {
                        for u in 0..8 {
                            let (x, y) = (px as f64 + (u as f64 + 0.5) / 8.0, 64.0 - (py as f64 + (v as f64 + 0.5) / 8.0));
                            let got = coated(x, y, if alone { [0.0; 4] } else { [BACK[0], BACK[1], BACK[2], 1.0] }, veil, knockout);
                            for j in 0..3 {
                                sum[j] += got[j] + (1.0 - got[3]) * BACK[j];
                            }
                        }
                    }
                    let o = (py * 64 + px) * 3;
                    for j in 0..3 {
                        let want = (sum[j] / 64.0 * 255.0).round() as i32;
                        if (img.rgb[o + j] as i32 - want).abs() > 1 {
                            far += 1;
                            if far < 4 {
                                eprintln!("{what} {place}: at {px}, {py} channel {j}: {} for {want}", img.rgb[o + j]);
                            }
                        }
                    }
                }
            }
            assert_eq!(far, 0, "{what} {place}: {far} values are not what the samples come to");
        }
    }
}

#[test]
fn a_soft_mask_that_lets_everything_through_is_no_mask() {
    // White wherever paint can get to, it changes nothing and nothing is any slower under it: the
    // onion is peeled as it is with none. White only inside its own box, it still hides what is
    // painted outside it.
    let mask = |bbox: &str| {
        let white = "1 g 0 0 700 700 re f";
        format!("9 0 obj<</Type/XObject/Subtype/Form/BBox[{bbox}]/Group<</S/Transparency/CS/DeviceGray>>/Length {}>>stream\n{white}\nendstream endobj", white.len())
    };
    let under = "/ExtGState<</W<</SMask<</S/Luminosity/G 9 0 R>>>>>>";
    let onion = onion();
    let (page, plain) = timed(&onion, "", "");
    let (seen, took) = timed(&format!("/W gs\n{onion}"), under, &mask("0 0 700 700"));
    assert!(seen == page, "a white mask changes the page");
    assert!(took < plain * 8 + std::time::Duration::from_secs(2), "{took:?}, and {plain:?} with no mask");

    let square = "0 0 1 rg 100 100 500 500 re f\n";
    let (bare, _) = timed(square, "", "");
    let (whole, _) = timed(&format!("/W gs {square}"), under, &mask("0 0 700 700"));
    let (half, _) = timed(&format!("/W gs {square}"), under, &mask("0 0 350 700"));
    assert!(whole == bare);
    let at = |img: &[u8], x: usize, y: usize| [img[(y * 700 + x) * 3], img[(y * 700 + x) * 3 + 1], img[(y * 700 + x) * 3 + 2]];
    for y in [150, 350, 550] {
        for x in [150, 250, 345] {
            assert_eq!(at(&half, x, y), [0, 0, 255], "at {x}, {y}");
        }
        for x in [355, 450, 550] {
            assert_eq!(at(&half, x, y), [255, 255, 255], "at {x}, {y}");
        }
    }
}
