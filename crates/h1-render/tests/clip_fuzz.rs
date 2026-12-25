//! Random small pages of nested clips: against a sampler written the slow way, against themselves with
//! other numbers of threads, and against the same content drawn straight on a layer. The scenes are the
//! same every time. `H1_FUZZ_ROUNDS` asks for more of them and `H1_FUZZ_SEED` for others.

use std::rc::Rc;

use h1_core::doc::Document;
use h1_core::geom::{Point, Rect};
use h1_core::path::flatten_cubic;
use h1_render::{Fine, Rendered, Renderer};

const SIDE: usize = 40;

/// Xorshift: the same scenes every time.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        r.next();
        r.next();
        r
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 11) as usize % n
    }

    fn f(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn rounds(few: u64) -> std::ops::Range<u64> {
    let var = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let first = var("H1_FUZZ_SEED").unwrap_or(1);
    first..first + var("H1_FUZZ_ROUNDS").unwrap_or(few)
}

// ---------------------------------------------------------------- shapes

/// An outline in the space of the page, straight (`contours`) and as operators (`ops`).
#[derive(Clone)]
struct Outline {
    ops: String,
    contours: Vec<Vec<[f64; 2]>>,
    even_odd: bool,
    /// How far from the outline the renderer may put it.
    slack: f64,
}

/// How a coordinate is written, which is also how far it is rounded.
fn round(v: f64) -> f64 {
    (v * 4096.0).round() / 4096.0
}

fn polygon(contours: Vec<Vec<[f64; 2]>>, even_odd: bool) -> Outline {
    let mut ops = String::new();
    for c in &contours {
        for (i, p) in c.iter().enumerate() {
            ops += &format!("{} {} {} ", p[0], p[1], if i == 0 { "m" } else { "l" });
        }
        ops += "h ";
    }
    Outline { ops, contours, even_odd, slack: 1e-6 }
}

fn boxed(x: f64, y: f64, w: f64, h: f64, even_odd: bool) -> Outline {
    Outline { ops: format!("{x} {y} {w} {h} re "), ..polygon(vec![vec![[x, y], [x + w, y], [x + w, y + h], [x, y + h]]], even_odd) }
}

/// A closed outline of curves through `around` points.
fn blob(r: &mut Rng, around: usize, even_odd: bool) -> Outline {
    let s = SIDE as f64;
    let at = |r: &mut Rng| [round(r.f(-4.0, s + 4.0)), round(r.f(-4.0, s + 4.0))];
    let first = at(r);
    let mut ops = format!("{} {} m ", first[0], first[1]);
    let mut cur = first;
    let mut line = vec![first];
    let guard = Rect::new(-1e4, -1e4, 1e4, 1e4);
    for i in 0..around {
        let (a, b, c) = (at(r), at(r), if i + 1 == around { first } else { at(r) });
        ops += &format!("{} {} {} {} {} {} c ", a[0], a[1], b[0], b[1], c[0], c[1]);
        let p = |v: [f64; 2]| Point::new(v[0], v[1]);
        flatten_cubic(p(cur), p(a), p(b), p(c), &guard, 1e-4, &mut |x, y| line.push([x, y]));
        cur = c;
    }
    ops += "h ";
    Outline { ops, contours: vec![line], even_odd, slack: 0.04 }
}

fn shape(r: &mut Rng, curves: bool) -> Outline {
    let s = SIDE as f64;
    let eo = r.below(2) == 0;
    let at = |r: &mut Rng, g: f64| [(r.f(-3.0, s + 3.0) * g).round() / g, (r.f(-3.0, s + 3.0) * g).round() / g];
    let grid = [4096.0, 4096.0, 16.0, 8.0, 1.0][r.below(5)];
    match r.below(if curves { 15 } else { 13 }) {
        0 | 1 => polygon(vec![(0..3).map(|_| at(r, grid)).collect()], eo),
        2 => {
            let (c, d, a) = (at(r, grid), r.f(3.0, s * 0.8), r.f(0.0, 7.0));
            let p = |k: usize| {
                let a = a + (k * 2) as f64 * std::f64::consts::TAU / 5.0;
                [round(c[0] + d * a.cos()), round(c[1] + d * a.sin())]
            };
            polygon(vec![(0..5).map(p).collect()], eo)
        }
        3 | 4 => {
            let (a, b) = (at(r, grid), at(r, grid));
            boxed(a[0], a[1], b[0] - a[0], b[1] - a[1], eo)
        }
        // Thinner than a sample, or little more, along any direction.
        5 | 6 => {
            let (a, b) = (at(r, grid), at(r, grid));
            let w = [0.001, 0.02, 0.1, 0.2, 0.5][r.below(5)];
            let (dx, dy) = (round(r.f(-w, w)), round(r.f(-w, w)));
            polygon(vec![vec![a, b, [b[0] + dx, b[1] + dy], [a[0] + dx, a[1] + dy]]], eo)
        }
        // Most of the page but for some slits: the two rules see different holes.
        7 => {
            let mut c = vec![vec![[-2.0, -2.0], [s + 2.0, -2.0], [s + 2.0, s + 2.0], [-2.0, s + 2.0]]];
            for _ in 0..1 + r.below(6) {
                let (a, b) = (at(r, grid), at(r, grid));
                let w = round(r.f(0.0, 0.6));
                c.push(vec![a, [a[0] + w, a[1]], [b[0] + w, b[1]], b]);
            }
            polygon(c, eo)
        }
        // More crossings on a row than are kept at hand.
        8 => polygon(vec![(0..5 + r.below(40)).map(|_| at(r, grid)).collect()], eo),
        9 => polygon((0..1 + r.below(4)).map(|_| (0..3 + r.below(3)).map(|_| at(r, grid)).collect()).collect(), eo),
        // A comb: straight up and down, on the grid.
        10 => {
            let n = 2 + r.below(12);
            let mut p = vec![[0.0, 0.0]];
            for i in 0..n {
                let (x, y) = ((s * i as f64 / n as f64 * 16.0).round() / 16.0, at(r, 16.0)[1]);
                p.push([x, y]);
                p.push([((s * (i as f64 + 0.5) / n as f64) * 16.0).round() / 16.0, y]);
                p.push([p[p.len() - 1][0], 0.0]);
            }
            polygon(vec![p], eo)
        }
        // Nothing, or no more than a point or a line.
        11 if r.below(4) == 0 => {
            let (a, b) = (at(r, grid), at(r, grid));
            polygon(vec![[vec![a], vec![a, a], vec![a, b], vec![a, b, a]][r.below(4)].clone()], eo)
        }
        // Far beyond the page.
        11 | 12 => {
            let far = [60.0, 500.0, 9000.0][r.below(3)];
            polygon(vec![(0..3 + r.below(3)).map(|_| [round(r.f(-far, far)), round(r.f(-far, far))]).collect()], eo)
        }
        _ => {
            let n = 1 + r.below(4);
            blob(r, n, eo)
        }
    }
}

// ---------------------------------------------------------------- the slow way

/// Samples of the page, eight each way for every pixel, row by row from the top.
const ACROSS: usize = SIDE * 8;

/// For each sample, whether it is inside (1), and whether it is too near the outline to say (2).
fn samples(o: &Outline) -> Rc<Vec<u8>> {
    let mut out = vec![0u8; ACROSS * ACROSS];
    let place = |k: usize| (k as f64 + 0.5) / 8.0;
    let sides = || o.contours.iter().flat_map(|c| (0..c.len()).map(|i| (c[i], c[(i + 1) % c.len()])));
    for (v, row) in out.chunks_exact_mut(ACROSS).enumerate() {
        let y = SIDE as f64 - place(v);
        let mut cross: Vec<(f64, i32, bool)> = Vec::new();
        for (a, b) in sides() {
            // The page grows upwards and samples are taken downwards: the lower end is in.
            let (p, q, dir) = if a[1] < b[1] { (a, b, 1) } else { (b, a, -1) };
            if p[1] < y && y <= q[1] {
                cross.push((p[0] + (y - p[1]) * (q[0] - p[0]) / (q[1] - p[1]), dir, p[0] != q[0]));
            }
        }
        cross.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut wind, mut next) = (0, 0);
        for (u, s) in row.iter_mut().enumerate() {
            while next < cross.len() && cross[next].0 <= place(u) {
                wind += cross[next].1;
                next += 1;
            }
            *s = (if o.even_odd { wind & 1 != 0 } else { wind != 0 }) as u8;
        }
        // Straight sides are followed to the last bits.
        for &(at, _, leans) in &cross {
            let u = (at * 8.0 - 0.5).round();
            if leans && u >= 0.0 && u < ACROSS as f64 && (place(u as usize) - at).abs() < o.slack {
                row[u as usize] |= 2;
            }
        }
    }
    // Curves, to within a distance.
    if o.slack > 1e-3 {
        for (a, b) in sides() {
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let l = dx * dx + dy * dy;
            let range = |a: f64, b: f64| {
                let k = |v: f64| (v * 8.0 - 0.5).clamp(0.0, ACROSS as f64) as usize;
                k(a.min(b) - o.slack)..(k(a.max(b) + o.slack) + 2).min(ACROSS)
            };
            for v in range(SIDE as f64 - a[1], SIDE as f64 - b[1]) {
                for u in range(a[0], b[0]) {
                    let (x, y) = (place(u), SIDE as f64 - place(v));
                    let t = if l > 0.0 { (((x - a[0]) * dx + (y - a[1]) * dy) / l).clamp(0.0, 1.0) } else { 0.0 };
                    if (a[0] + t * dx - x).hypot(a[1] + t * dy - y) < o.slack {
                        out[v * ACROSS + u] |= 2;
                    }
                }
            }
        }
    }
    Rc::new(out)
}

struct Fill {
    /// The samples of its clips and of itself.
    shapes: Vec<Rc<Vec<u8>>>,
    rgb: [f32; 3],
}

/// The picture, and for each pixel how far from it one may be.
fn sampled(fills: &[Fill]) -> (Vec<[f32; 3]>, Vec<f32>) {
    let (mut rgb, mut slack) = (Vec::new(), Vec::new());
    for py in 0..SIDE {
        for px in 0..SIDE {
            let (mut sum, mut doubts) = ([0.0f32; 3], 0);
            for k in 0..64 {
                let at = (py * 8 + k / 8) * ACROSS + px * 8 + k % 8;
                let mut c = [1.0f32; 3];
                let mut doubt = false;
                for f in fills.iter().rev() {
                    let all = f.shapes.iter().all(|s| s[at] & 1 != 0);
                    doubt |= f.shapes.iter().all(|s| s[at] != 0) && f.shapes.iter().any(|s| s[at] & 2 != 0);
                    if all {
                        c = f.rgb;
                        break;
                    }
                }
                doubts += doubt as usize;
                for j in 0..3 {
                    sum[j] += c[j];
                }
            }
            rgb.push(sum.map(|v| v / 64.0 * 255.0));
            slack.push(1.01 + doubts as f32 * 4.0);
        }
    }
    (rgb, slack)
}

// ---------------------------------------------------------------- pages

fn page(content: &str, resources: &str, objects: &str, group: bool, side: u32) -> Rendered {
    page_of([0, 0, SIDE, SIDE].map(|v| v as i32), content, resources, objects, group, side)
}

fn page_of(area: [i32; 4], content: &str, resources: &str, objects: &str, group: bool, side: u32) -> Rendered {
    let [x0, y0, x1, y1] = area;
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[{x0} {y0} {x1} {y1}]{}/Contents 4 0 R/Resources<<{resources}>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
{objects}
trailer<</Root 1 0 R>>
%%EOF",
        if group { "/Group<</S/Transparency/I true>>" } else { "" },
        content.len(),
    );
    let mut renderer = Renderer::new(Document::from_bytes(pdf.into_bytes()).unwrap());
    renderer.fine = Fine::Never;
    renderer.render(0, side, None).unwrap()
}

/// Opaque paint of all that at least two shapes that cut each other let through, which is where
/// every sample is either in or out. A shape is painted as one clip more and all it lets through:
/// painted as a shape its edges are smooth, as under no clip (see `nests.rs`).
fn solid_scene(seed: u64) -> (String, Vec<Fill>) {
    let mut r = Rng::new(seed);
    let s = SIDE as f64;
    let curves = seed % 3 == 0;
    let mut out = String::new();
    let mut clips = Vec::new();
    let (a, b) = (round(r.f(0.0, 6.0)), round(r.f(0.0, 6.0)));
    for o in [
        polygon(vec![vec![[a, 1.0], [s - 1.0, 0.0], [s - b, s - 2.0]]], false),
        polygon(vec![vec![[0.0, b], [s - a, 0.0], [s, s - 9.0], [2.0, s - 1.0]]], true),
    ] {
        out += &format!("{}{} n\n", o.ops, if o.even_odd { "W*" } else { "W" });
        clips.push(samples(&o));
    }
    let mut saved: Vec<Vec<Rc<Vec<u8>>>> = Vec::new();
    let mut fills = Vec::new();
    let mut seen: Vec<Outline> = Vec::new();
    for _ in 0..6 + r.below(30) {
        // The same outline again now and then: the edges two shapes share are the ones that bleed.
        let o = if !seen.is_empty() && r.below(4) == 0 {
            let i = r.below(seen.len());
            let mut o = seen[i].clone();
            o.even_odd = r.below(2) == 0;
            o
        } else {
            shape(&mut r, curves)
        };
        seen.push(o.clone());
        let c = [r.below(11) as f32 / 10.0, r.below(11) as f32 / 10.0, r.below(11) as f32 / 10.0];
        let rgb = format!("{} {} {} rg ", c[0], c[1], c[2]);
        let w = if o.even_odd { "W*" } else { "W" };
        let all = format!("-1 -1 {} {} re f", s + 2.0, s + 2.0);
        let it = samples(&o);
        let with = |clips: &[Rc<Vec<u8>>]| clips.iter().chain([&it]).cloned().collect();
        match r.below(12) {
            0 | 1 => {
                out += &format!("{}{w} n\n", o.ops);
                clips.push(it);
            }
            // All of it that the clips let through, and then it is one of them.
            2 => {
                out += &format!("q {}{w} n {rgb}{all} Q {}{w} n\n", o.ops, o.ops);
                fills.push(Fill { shapes: with(&clips), rgb: c });
                clips.push(it);
            }
            3 | 4 if saved.len() < 9 => {
                out += "q\n";
                saved.push(clips.clone());
            }
            5 | 6 | 7 if !saved.is_empty() => {
                out += "Q\n";
                clips = saved.pop().unwrap();
            }
            8 | 9 => {
                out += &format!("{rgb}{all}\n");
                fills.push(Fill { shapes: clips.clone(), rgb: c });
            }
            _ => {
                out += &format!("q {}{w} n {rgb}{all} Q\n", o.ops);
                fills.push(Fill { shapes: with(&clips), rgb: c });
            }
        }
    }
    (out, fills)
}

#[test]
fn opaque_fills_are_what_the_samples_say() {
    for seed in rounds(120) {
        let (content, fills) = solid_scene(seed);
        // Alone, across the border of two bands of 64 rows, and over many bands of 8.
        let area = match seed % 32 {
            0 => [-2000, -5, 2096, 47],
            1..=15 => [-3, -44, 45, 84],
            _ => [0, 0, 40, 40],
        };
        let (left, top, wide) = (-area[0] as usize, area[3] as usize - SIDE, (area[2] - area[0]) as usize);
        let got = page_of(area, &content, "", "", false, wide.max((area[3] - area[1]) as usize) as u32);
        assert_eq!(got.width, wide);
        let (want, slack) = sampled(&fills);
        for (i, (w, s)) in want.iter().zip(&slack).enumerate() {
            for j in 0..3 {
                let g = got.rgb[((i / SIDE + top) * wide + i % SIDE + left) * 3 + j] as f32;
                assert!((g - w[j]).abs() <= *s, "seed {seed}, pixel {},{}: {g} and not {} ± {s}\n{content}", i % SIDE, i / SIDE, w[j]);
            }
        }
    }
}

// ---------------------------------------------------------------- everything

const FONT: &str = "20 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj
21 0 obj<</Type/Font/Subtype/Type3/FontBBox[0 0 1 1]/FontMatrix[1 0 0 1 0 0]/FirstChar 65/LastChar 66/Widths[1 1]\
/Encoding<</Differences[65/a/b]>>/CharProcs<</a 22 0 R/b 23 0 R>>/Resources<<>>>>endobj
22 0 obj<</Length 86>>stream
1 0 0 0 1 1 d1 0 0 m 1 0 l .5 1 l h W n 0 .4 m 1 .1 l 1 1 l 0 1 l h W n 0 0 1 1 re f
endstream endobj
23 0 obj<</Length 78>>stream
1 0 d0 q 0 0 m 1 0 l 1 1 l h W* n 1 0 0 rg 0 0 1 1 re f Q 0 0 1 rg 0 .5 .5 .5 re f
endstream endobj
";

/// A number that no page has, or hardly.
fn wild(r: &mut Rng) -> f64 {
    let v = r.f(-1.0, 1.0);
    let k = [1e-300, 1e-9, 1e-3, 40.0, 1e3, 1e5, 3e7, 2.2e9, 1e10, 1e19, 1e37, 4e38, 1e155, 1e200, 1e308][r.below(15)];
    match r.below(20) {
        0 => 0.0,
        1 => 2147483647.0,
        2 => -2147483648.0,
        3 => 268435455.96875,
        4 => k,
        _ => v * k,
    }
}

struct Mix {
    /// Paint is never opaque, and all of it is laid by coverage.
    faint: bool,
    /// Coordinates that no page has.
    wild: bool,
    /// Operators without operands, `Q` without `q`…
    broken: bool,
}

/// Any of what there is to paint, through any of what there is to clip with.
fn any_scene(r: &mut Rng, mix: &Mix, n: usize, depth: usize) -> String {
    let s = SIDE as f64;
    let mut out = String::new();
    let mut open = 0;
    for _ in 0..n {
        let mut o = shape(r, true);
        if mix.wild && r.below(3) == 0 {
            o.ops = String::new();
            for i in 0..1 + r.below(6) {
                let a: Vec<String> = (0..6).map(|_| if r.below(3) == 0 { round(r.f(0.0, s)) } else { wild(r) }).map(|v| format!("{v:.12}")).collect();
                o.ops += &match r.below(8) {
                    0 => format!("{} re ", a[..4].join(" ")),
                    1 | 2 if i > 0 => format!("{} c ", a.join(" ")),
                    3 => format!("{} v ", a[..4].join(" ")),
                    4 => "h ".to_string(),
                    _ => format!("{} {} ", a[..2].join(" "), if i == 0 { "m" } else { "l" }),
                };
            }
        }
        let (w, f) = if o.even_odd { ("W*", "f*") } else { ("W", "f") };
        match r.below(30) {
            0..=6 => out += &format!("{}{w} n\n", o.ops),
            7 => out += &format!("{}{w} {}\n", o.ops, ["f", "f*", "S", "B", "b*", "s", "B*"][r.below(7)]),
            8..=10 if open < 12 => {
                out += "q\n";
                open += 1;
            }
            11..=13 if open > 0 => {
                out += "Q\n";
                open -= 1;
            }
            14 => {
                let names = if mix.faint { ["/A gs\n", "/B gs\n", "/A gs\n", "/M gs\n"] } else { ["/A gs\n", "/O gs\n", "/M gs\n", "/O gs\n"] };
                out += names[r.below(4)];
            }
            15 | 16 => out += &format!("{:.2} {:.2} {:.2} {}\n", r.f(0.0, 1.0), r.f(0.0, 1.0), r.f(0.0, 1.0), ["rg", "RG"][r.below(2)]),
            17 => out += &format!("{:.2} w {}{}\n", r.f(0.0, 6.0) * r.f(0.0, 1.0), o.ops, ["S", "B", "b*"][r.below(3)]),
            18 | 19 => out += &format!("-1 -1 {} {} re {f}\n", s + 2.0, s + 2.0),
            20 if depth > 0 => out += ["/F0 Do\n", "/F1 Do\n", "/F2 Do\n", "/F3 Do\n"][r.below(4)],
            21 if depth > 0 => out += &format!("/Pattern cs /{} scn {}{f} 0 g\n", ["P0", "P1", "P2", "S0"][r.below(4)], o.ops),
            22 => out += &format!("q {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} cm /I Do Q\n", r.f(-9.0, s), r.f(-9.0, 9.0), r.f(-9.0, 9.0), r.f(1.0, s), r.f(0.0, s), r.f(0.0, s)),
            23 => out += "/S1 sh\n",
            24 | 25 => {
                let mode = r.below(8);
                let font = if r.below(3) == 0 { "/T3" } else { "/H" };
                out += &format!("BT {font} {:.1} Tf {mode} Tr {:.1} {:.1} Td (AB) Tj 2 1 Td (BA) Tj ET\n", r.f(4.0, 50.0), r.f(-9.0, 30.0), r.f(-9.0, 30.0));
            }
            26 if mix.broken => {
                let what = [
                    "Q ", "W ", "W* ", "f* ", "n ", "f ", "W n ", "W* f ", "sc ", "1 sc ", ".2 .4 scn ", ".1 .2 .3 .4 scn ", "/DeviceRGB cs .3 scn ", "rg ",
                    "1 rg ", "g ", "re ", "1 2 re ", "h ", "l ", "4 l ", "3 3 l ", "9 9 9 9 v ", "1 1 9 9 y ", "5 m ", "c ", "9 9 m W n ", "h h W n ",
                ];
                for _ in 0..1 + r.below(4) {
                    out += what[r.below(what.len())];
                }
                out += "\n";
            }
            27 if mix.wild => {
                let a: Vec<String> = (0..6).map(|_| format!("{:.12}", if r.below(4) == 0 { wild(r) } else { r.f(-2.0, 2.0) })).collect();
                out += &format!("q {} cm {}{f} Q\n", a.join(" "), o.ops);
            }
            28 if depth > 0 => out += ["/K gs\n", "/N gs\n", "/N gs\n"][r.below(3)],
            _ => out += &format!("{}{f}\n", o.ops),
        }
    }
    if mix.broken && r.below(2) == 0 {
        // What is left open is closed by the end of the content.
        return out;
    }
    out + &"Q ".repeat(open)
}

/// A page of anything, with the objects it names: its content, its resources and those.
fn any_page(seed: u64, mix: &Mix) -> (String, String, String) {
    let mut r = Rng::new(seed ^ 0x5bd1);
    let n = 6 + r.below(40);
    let content = any_scene(&mut r, mix, n, 1);
    let mut objects = String::from(FONT);
    let s = SIDE;
    let names = "/Font<</H 20 0 R/T3 21 0 R>>/XObject<</I 40 0 R>>/Shading<</S1 41 0 R>>/ExtGState<</A 42 0 R/B 43 0 R/M 44 0 R/O 45 0 R/N 45 0 R/K 45 0 R>>";
    for i in 0..4 {
        // What is in a group or in a cell starts again without the alpha of the page.
        let alpha = if mix.faint { "/B gs\n" } else { "" };
        let form = format!("{alpha}{}", any_scene(&mut r, mix, 12, 0));
        let group = ["", "/Group<</S/Transparency/I true>>", "/Group<</S/Transparency>>", "/Group<</S/Transparency/K true>>"][i];
        objects += &format!(
            "{} 0 obj<</Subtype/Form/BBox[{} 0 {s} {s}]{group}/Resources<<{names}>>/Length {}>>stream\n{form}\nendstream endobj\n",
            30 + i,
            i * 3,
            form.len()
        );
        if i < 3 {
            let cell = format!("{alpha}{}", any_scene(&mut r, mix, 8, 0));
            let (bx, by) = [(400, 400), (7, 9), (30, 11)][i];
            objects += &format!(
                "{} 0 obj<</PatternType 1/PaintType 1/TilingType 1/BBox[0 0 {bx} {by}]/XStep {bx}/YStep {by}{}/Resources<<{names}>>/Length {}>>stream\n{cell}\nendstream endobj\n",
                35 + i,
                ["", "/Matrix[1 .2 -.1 1 3 0]", ""][i],
                cell.len()
            );
        }
    }
    let o = if mix.faint { ".8" } else { "1" };
    objects += &format!(
        "38 0 obj<</PatternType 2/Shading 41 0 R>>endobj
40 0 obj<</Subtype/Image/Width 3/Height 3/BitsPerComponent 8/ColorSpace/DeviceGray/Filter/ASCIIHexDecode/Length 19>>stream
00FF80C01040A0E020>
endstream endobj
41 0 obj<</ShadingType 2/ColorSpace/DeviceRGB/Coords[0 0 {s} {s}]/Extend[true false]/Function<</FunctionType 2/N 1/Domain[0 1]/C0[1 0 0]/C1[0 .6 1]>>>>endobj
42 0 obj<</ca .5/CA .7/BM/Normal>>endobj
43 0 obj<</ca .9/CA .4/BM/Normal>>endobj
44 0 obj<</ca .75/CA .6/BM/Multiply>>endobj
45 0 obj<</ca {o}/CA {o}/BM/Normal>>endobj
46 0 obj<</SMask<</S/Luminosity/G 31 0 R>>>>endobj
47 0 obj<</SMask/None>>endobj
"
    );
    let own = names.replace("/K 45 0 R", "/K 46 0 R").replace("/N 45 0 R", "/N 47 0 R").replace("/I 40 0 R", "/I 40 0 R/F0 30 0 R/F1 31 0 R/F2 32 0 R/F3 33 0 R");
    (content, format!("{own}/Pattern<</P0 35 0 R/P1 36 0 R/P2 37 0 R/S0 38 0 R>>"), objects)
}

fn mix_of(seed: u64) -> Mix {
    Mix { faint: seed % 5 == 0, wild: seed % 3 == 0, broken: seed % 2 == 0 }
}

/// Every scene in turn, drawn in this process with the threads it has.
fn all_scenes(few: u64) -> Vec<u8> {
    let mut all = Vec::new();
    for seed in rounds(few) {
        if std::env::var_os("H1_FUZZ_TELL").is_some() {
            eprintln!("seed {seed}");
        }
        let (content, resources, objects) = any_page(seed, &mix_of(seed));
        let side = [SIDE as u32, 97, 300][seed as usize % 3];
        let rgb = page(&content, &resources, &objects, seed % 4 == 0, side).rgb;
        // Enough of it to tell one picture from another.
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for b in rgb {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
        all.extend(h.to_le_bytes());
    }
    all
}

#[test]
fn any_content_is_the_same_with_any_threads() {
    const FEW: u64 = 90;
    if let Ok(n) = std::env::var("H1_FUZZ_THREADS") {
        h1_core::sys::set_threads(n.parse().unwrap());
        std::fs::write(std::env::var("H1_FUZZ_OUT").unwrap(), all_scenes(FEW)).unwrap();
        return;
    }
    let base = std::env::temp_dir().join(format!("h1_clip_fuzz_{}", std::process::id()));
    let mut told: Vec<Vec<u8>> = Vec::new();
    for threads in [1, 2, 4] {
        let out = base.with_extension(format!("t{threads}"));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "any_content_is_the_same_with_any_threads", "--nocapture"])
            .env("H1_FUZZ_THREADS", threads.to_string())
            .env("H1_FUZZ_OUT", &out)
            .status()
            .unwrap();
        assert!(status.success(), "with {threads} threads");
        told.push(std::fs::read(&out).unwrap());
        let _ = std::fs::remove_file(&out);
    }
    for (i, seed) in rounds(FEW).enumerate() {
        for t in &told[1..] {
            assert_eq!(told[0][i * 8..i * 8 + 8], t[i * 8..i * 8 + 8], "seed {seed}");
        }
    }
}

#[test]
fn faint_paint_is_the_same_on_a_layer() {
    for seed in rounds(60) {
        let (content, resources, objects) = any_page(seed, &Mix { faint: true, wild: false, broken: false });
        let content = format!("/B gs\n{content}");
        // On a page that is a group, and in a cell as large as the page, which is drawn on a layer.
        // (Among very many seeds a few differ by more: a pattern whose cells are just few enough to be
        // drawn one by one here is painted from a texture there, where its box is a pixel larger.)
        let taped = page(&content, &resources, &objects, true, SIDE as u32);
        let cell = format!(
            "{objects}50 0 obj<</PatternType 1/PaintType 1/TilingType 1/BBox[0 0 {SIDE} {SIDE}]/XStep 400/YStep 400/Resources<<{resources}>>/Length {}>>stream\n{content}\nendstream endobj\n",
            content.len()
        );
        let drawn = page("/Pattern cs /Cell scn 0 0 40 40 re f", "/Pattern<</Cell 50 0 R>>", &cell, false, SIDE as u32);
        let (mut most, mut at) = (0, 0);
        for (i, (a, b)) in taped.rgb.iter().zip(&drawn.rgb).enumerate() {
            if a.abs_diff(*b) > most {
                (most, at) = (a.abs_diff(*b), i / 3);
            }
        }
        assert!(most <= 2, "seed {seed}: {most} apart at {},{}\n{content}", at % SIDE, at / SIDE);
    }
}

/// `data` as a zlib stream of blocks that are stored as they are.
fn stored(data: &[u8]) -> Vec<u8> {
    let mut z = vec![0x78, 1];
    let n = data.len().div_ceil(65535);
    for (i, b) in data.chunks(65535).enumerate() {
        z.push((i + 1 == n) as u8);
        z.extend((b.len() as u16).to_le_bytes());
        z.extend((!(b.len() as u16)).to_le_bytes());
        z.extend(b);
    }
    z.extend([0; 4]);
    z
}

#[test]
fn large_content_is_read_in_pieces_like_in_order() {
    const LEN: usize = 9 << 19;
    for round in rounds(1) {
        // Scenes side by side, each within enough `q` for the `Q` it has too many of.
        let mut content = String::with_capacity(LEN + (1 << 20));
        let mut at = 0;
        while content.len() < LEN {
            let seed = round * 100_000 + at;
            let scene = any_page(seed, &mix_of(seed)).0;
            let (mut depth, mut least) = (0i32, 0i32);
            for t in scene.split_ascii_whitespace() {
                depth += (t == "q") as i32 - (t == "Q") as i32;
                least = least.min(depth);
            }
            content += &"q ".repeat((1 - least) as usize);
            content += &format!("1 0 0 1 {} {} cm {}", at % 15 * 40, at / 15 % 15 * 40, if at % 2 == 0 { "-2 -2 44 44 re W n " } else { "" });
            content += &scene;
            content += " n ";
            content += &"Q ".repeat((depth + 1 - least) as usize);
            content += "\n";
            at += 1;
        }
        let (_, resources, objects) = any_page(round, &mix_of(round));
        let draw = |pieces: bool| {
            let (bytes, filter) = if pieces { (stored(content.as_bytes()), "/Filter/FlateDecode") } else { (content.as_bytes().to_vec(), "") };
            let mut pdf = format!(
                "%PDF-1.7\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n{objects}\
                 3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 600 600]/Contents 4 0 R/Resources<<{resources}>>>>endobj\n\
                 4 0 obj<<{filter}/Length {}>>stream\n",
                bytes.len()
            )
            .into_bytes();
            pdf.extend(bytes);
            pdf.extend(b"\nendstream endobj\ntrailer<</Root 1 0 R>>\n%%EOF");
            let mut renderer = Renderer::new(Document::from_bytes(pdf).unwrap());
            renderer.fine = Fine::Never;
            renderer.render(0, 600, None).unwrap().rgb
        };
        let (a, b) = (draw(false), draw(true));
        assert!(a.iter().filter(|&&v| v != 255).count() > a.len() / 3);
        let far: Vec<usize> = (0..a.len() / 3).filter(|i| (0..3).any(|j| a[i * 3 + j].abs_diff(b[i * 3 + j]) > 1)).collect();
        assert!(far.is_empty(), "round {round}: {} pixels, first {},{} of {at} scenes", far.len(), far[0] % 600, far[0] / 600);
    }
}
