//! Shadings: function-based, axial, radial and meshes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use h1_core::doc::Document;
use h1_core::geom::{IRect, Matrix, Rect};
use h1_core::object::{Dict, Object};
use h1_core::sys::{SharedMut, pool};
use h1_mesh::{Limits, Mesh, MeshParams, Placed};

use crate::canvas::Shader;
use crate::color::ColorSpace;
use crate::function::{Function, MAX_ARITY};
use crate::tex::LayerShader;

/// Entries of the colour table of a one-input shading.
const LUT: usize = 1024;

/// Pixels a shading may be evaluated over in one go.
const MAX_AREA: i64 = 1 << 28;
/// Points of a function-based shading worked out in one go.
const FUNCTION_BLOCK: usize = 1 << 13;
/// How far the colour in the middle of a sample of a function-based shading may be from the mean
/// of those beside it, across and down together, before the sample is worked out finer. The mean
/// of a colour that bends over a sample is off its middle by a twenty-fourth of that.
const FUNCTION_BEND: f32 = 1.0 / 32.0;
/// Points each way of a sample worked out finer.
const FUNCTION_FINE: usize = 4;
/// How far, in last figures of its two numbers, a point is moved for each further answer of a
/// calculator that cannot settle on one. The first is asked of every pixel where the colour bends.
const FUNCTION_ASIDE: [(i8, i8); 15] =
    [(1, 1), (-1, 2), (2, -1), (-2, -2), (3, 1), (-3, -1), (1, -3), (-1, 3), (4, 2), (-4, -2), (2, 4), (-2, -4), (5, -3), (-5, 3), (3, 5)];
/// How far a colour has to go, when its point moves by a last figure, to count as moved.
const FUNCTION_MOVED: f32 = 1.0 / 512.0;
/// Rows of a mesh painted in one go.
const MESH_ROWS: usize = 16;

pub enum Kind {
    Function { domain: [f64; 4], matrix: Matrix },
    Axial { coords: [f64; 4], extend: [bool; 2] },
    Radial { coords: [f64; 6], extend: [bool; 2] },
    Mesh { params: MeshParams, data: Vec<u8> },
}

pub struct Shading {
    pub kind: Kind,
    pub cs: Arc<ColorSpace>,
    pub func: Option<Function>,
    /// Domain of the parametric variable (axial, radial, meshes with a function).
    pub t: [f64; 2],
    pub background: Option<[f32; 3]>,
    pub bbox: Option<Rect>,
}

fn bools(doc: &Document, d: &Dict, key: &[u8]) -> [bool; 2] {
    let o = doc.resolve_key(d, key);
    let mut out = [false; 2];
    if let Some(a) = o.as_array() {
        for (i, v) in a.iter().take(2).enumerate() {
            out[i] = doc.resolve(v).as_bool().unwrap_or(false);
        }
    }
    out
}

impl Shading {
    pub fn load(doc: &Document, obj: &Object, res: Option<&Dict>) -> Option<Shading> {
        let obj = doc.resolve(obj);
        let (dict, stream) = match &obj {
            Object::Dict(d) => (&**d, None),
            Object::Stream(s) => (&s.dict, Some(s)),
            _ => return None,
        };
        let ty = doc.key_int(dict, b"ShadingType")?;
        let cs = ColorSpace::load(doc, &doc.resolve_key(dict, b"ColorSpace"), res)?;
        if cs.is_pattern() {
            return None;
        }
        let ncomp = cs.ncomp();
        let fobj = doc.resolve_key(dict, b"Function");
        let func = if fobj.is_null() { None } else { Some(Function::load(doc, &fobj)?) };
        // A function of the wrong number of variables cannot be evaluated along the shading: viewers
        // paint nothing rather than guess.
        let variables = if ty == 1 { 2 } else { 1 };
        if func.as_ref().is_some_and(|f| f.n_in != variables) {
            return None;
        }
        let background = doc.key_nums(dict, b"Background").map(|v| {
            let c: Vec<f32> = v.iter().map(|x| *x as f32).collect();
            cs.to_rgb(&c)
        });
        let bbox = doc.key_nums(dict, b"BBox").filter(|v| v.len() >= 4).map(|v| Rect::from_corners(v[0], v[1], v[2], v[3]));
        let dom = doc.key_nums(dict, b"Domain").unwrap_or_default();
        let mut t = [0.0, 1.0];
        let kind = match ty {
            1 => {
                func.as_ref()?;
                let d = if dom.len() >= 4 { [dom[0], dom[1], dom[2], dom[3]] } else { [0.0, 1.0, 0.0, 1.0] };
                let matrix = doc.key_nums(dict, b"Matrix").and_then(|v| Matrix::from_slice(&v)).unwrap_or(Matrix::IDENTITY);
                Kind::Function { domain: d, matrix }
            }
            2 | 3 => {
                func.as_ref()?;
                if dom.len() >= 2 {
                    t = [dom[0], dom[1]];
                }
                let c = doc.key_nums(dict, b"Coords")?;
                let extend = bools(doc, dict, b"Extend");
                if ty == 2 {
                    if c.len() < 4 {
                        return None;
                    }
                    Kind::Axial { coords: [c[0], c[1], c[2], c[3]], extend }
                } else {
                    if c.len() < 6 {
                        return None;
                    }
                    Kind::Radial { coords: [c[0], c[1], c[2], c[3], c[4], c[5]], extend }
                }
            }
            4..=7 => {
                let s = stream?;
                let decode: Vec<f32> = doc.key_nums(dict, b"Decode")?.iter().map(|v| *v as f32).collect();
                if func.is_some() && decode.len() >= 6 {
                    t = [decode[4] as f64, decode[5] as f64];
                }
                let params = MeshParams {
                    shading_type: ty as u8,
                    bits_per_coordinate: doc.key_int(dict, b"BitsPerCoordinate").unwrap_or(0).clamp(0, 255) as u8,
                    bits_per_component: doc.key_int(dict, b"BitsPerComponent").unwrap_or(0).clamp(0, 255) as u8,
                    bits_per_flag: doc.key_int(dict, b"BitsPerFlag").unwrap_or(8).clamp(0, 255) as u8,
                    vertices_per_row: doc.key_int(dict, b"VerticesPerRow").unwrap_or(0).clamp(0, u32::MAX as i64) as u32,
                    decode,
                    ncomp: if func.is_some() { 1 } else { ncomp },
                };
                Kind::Mesh { params, data: doc.stream_bytes(s) }
            }
            _ => return None,
        };
        if !(t[0].is_finite() && t[1].is_finite()) {
            return None;
        }
        Some(Shading { kind, cs, func, t, background, bbox })
    }

    /// Colour of the given function inputs (or colour components when the
    /// shading has no function).
    fn color(&self, input: &[f64]) -> [f32; 3] {
        let mut c = [0.0f32; MAX_ARITY];
        let n = self.cs.ncomp().min(MAX_ARITY);
        match &self.func {
            Some(f) => {
                let mut out = [0.0f64; MAX_ARITY];
                f.eval(input, &mut out[..n]);
                for i in 0..n {
                    c[i] = out[i] as f32;
                }
            }
            None => {
                for i in 0..n {
                    c[i] = input.get(i).copied().unwrap_or(0.0) as f32;
                }
            }
        }
        self.cs.to_rgb(&c[..n])
    }

    fn lut(&self) -> Arc<[[f32; 3]]> {
        (0..LUT)
            .map(|i| {
                let t = self.t[0] + (self.t[1] - self.t[0]) * i as f64 / (LUT - 1) as f64;
                self.color(&[t])
            })
            .collect()
    }

    /// A paint source for `region`; `m` maps shading space to device space.
    /// With `pattern`, pixels the shading leaves out show its background. With `mean`, the
    /// target is one whose samples are brought down to the pixels of the page, as the texture
    /// of a group is, and each holds the mean of a function-based shading over it.
    fn shader(self: &Arc<Self>, m: &Matrix, region: IRect, pattern: bool, mean: bool, recent: &mut Recent) -> Option<Arc<dyn Shader>> {
        if region.is_empty() {
            return None;
        }
        let background = if pattern { self.background } else { None };
        match &self.kind {
            Kind::Axial { coords, extend } => {
                let inv = m.invert()?;
                let (lut, one) = recent.lut_told(self);
                Some(Arc::new(Gradient { sh: self.clone(), inv, lut, one, radial: None, axial: *coords, extend: *extend, background }))
            }
            Kind::Radial { coords, extend } => {
                let inv = m.invert()?;
                let (lut, one) = recent.lut_told(self);
                Some(Arc::new(Gradient { sh: self.clone(), inv, lut, one, radial: Some(*coords), axial: [0.0; 4], extend: *extend, background }))
            }
            Kind::Function { domain, matrix } => {
                let inv = matrix.then(m).invert()?;
                let binv = if self.bbox.is_some() { m.invert() } else { None };
                let w = region.width() as usize;
                let h = region.height() as usize;
                if (w as i64) * (h as i64) > MAX_AREA {
                    return None;
                }
                let mut data = vec![0.0f32; w * h * 4];
                {
                    let this = &**self;
                    let domain = *domain;
                    let n = this.cs.ncomp().min(MAX_ARITY);
                    // A function of the right shape is given whole blocks of
                    // points, which is what a calculator program wants.
                    let many = this.func.as_ref().filter(|f| f.n_in == 2 && f.n_out == n && n > 0);
                    if let Some(p) = many.and_then(|f| f.program()) {
                        p.prepare();
                    }
                    let rows = (FUNCTION_BLOCK / w.max(1)).max(1);
                    // Whether the middle (fx, fy) of a pixel, (px, py) to the function, is painted by it.
                    let within = |px: f64, py: f64, fx: f64, fy: f64| -> bool {
                        let mut inside = px >= domain[0] && px <= domain[1] && py >= domain[2] && py <= domain[3];
                        if inside {
                            if let (Some(b), Some(bi)) = (&this.bbox, &binv) {
                                let q = bi.apply(fx, fy);
                                inside = q.x >= b.x0 && q.x <= b.x1 && q.y >= b.y0 && q.y <= b.y1;
                            }
                        }
                        inside
                    };
                    let shared = SharedMut::new(&mut data[..]);
                    pool().run(h.div_ceil(rows), |block| {
                        let (r0, r1) = (block * rows, ((block + 1) * rows).min(h));
                        // SAFETY: each task writes only its own rows.
                        let all = unsafe { shared.get() };
                        let out = &mut all[r0 * w * 4..r1 * w * 4];
                        let room = if many.is_some() { (r1 - r0) * w } else { 0 };
                        let mut at: Vec<u32> = Vec::with_capacity(room);
                        let mut xs: Vec<f64> = Vec::with_capacity(2 * room);
                        for (y, row) in (r0..r1).zip(out.chunks_exact_mut(4 * w)) {
                            let first = ((y - r0) * w) as u32;
                            let fy = (region.y0 + y as i32) as f64 + 0.5;
                            for (x, o) in row.chunks_exact_mut(4).enumerate() {
                                let fx = (region.x0 + x as i32) as f64 + 0.5;
                                let p = inv.apply(fx, fy);
                                if !within(p.x, p.y, fx, fy) {
                                    if let Some(bg) = background {
                                        o.copy_from_slice(&[bg[0], bg[1], bg[2], 1.0]);
                                    }
                                } else if many.is_some() {
                                    at.push(first + x as u32);
                                    xs.extend_from_slice(&[p.x, p.y]);
                                } else {
                                    let c = this.color(&[p.x, p.y]);
                                    o.copy_from_slice(&[c[0], c[1], c[2], 1.0]);
                                }
                            }
                        }
                        let Some(f) = many else { return };
                        let mut ys = vec![0.0f64; at.len() * n];
                        f.eval_many(&mut xs, &mut ys);
                        let mut c = [0.0f32; MAX_ARITY];
                        for (k, y) in at.iter().zip(ys.chunks_exact(n)) {
                            for (c, y) in c.iter_mut().zip(y) {
                                *c = *y as f32;
                            }
                            let c = this.cs.to_rgb(&c[..n]);
                            let k = *k as usize * 4;
                            out[k..k + 4].copy_from_slice(&[c[0], c[1], c[2], 1.0]);
                        }
                    });
                    // On the page a pixel shows the function at its middle. The samples of a texture are
                    // brought down to pixels, and there the middle of a sample is its mean only while the
                    // colour goes straight across it. Where it bends, and most of all where it goes up and
                    // down within a sample, the middle is one colour of many: those samples are found, and
                    // then worked out again as the mean of several.
                    // A calculator can go round on a point so long that what it answers hangs on the last
                    // figure of the numbers it was given: no arithmetic of this width can tell the colour
                    // of that pixel, and the one it gives is as good as any other it could have given.
                    // So, on the page, where the colour bends the calculator is asked again a last figure
                    // aside, and a pixel whose colour moves at that takes the mean of what it answers a
                    // few last figures around: that is nearer, on the whole, to any one of them.
                    let asked = many.filter(|f| !mean && f.program().is_some());
                    if mean || asked.is_some() {
                        let bent: Vec<Mutex<Vec<u32>>> = (0..h.div_ceil(rows)).map(|_| Mutex::new(Vec::new())).collect();
                        let seen = &data[..];
                        pool().run(bent.len(), |block| {
                            let (r0, r1) = (block * rows, ((block + 1) * rows).min(h));
                            let at = |x: usize, y: usize| &seen[(y * w + x) * 4..(y * w + x) * 4 + 3];
                            let mut list = Vec::new();
                            for y in r0..r1 {
                                let (up, down) = (y.saturating_sub(1), (y + 1).min(h - 1));
                                for x in 0..w {
                                    let (c, l, r, u, d) = (at(x, y), at(x.saturating_sub(1), y), at((x + 1).min(w - 1), y), at(x, up), at(x, down));
                                    if (0..3).any(|i| (l[i] + r[i] - 2.0 * c[i]).abs() + (u[i] + d[i] - 2.0 * c[i]).abs() > FUNCTION_BEND) {
                                        list.push((y * w + x) as u32);
                                    }
                                }
                            }
                            if let Ok(mut b) = bent[block].lock() {
                                *b = list;
                            }
                        });
                        let shared = SharedMut::new(&mut data[..]);
                        pool().run(if asked.is_some() { bent.len() } else { 0 }, |block| {
                            let (Ok(list), Some(f)) = (bent[block].lock(), asked) else { return };
                            // SAFETY: each task reads and writes only pixels of its own rows.
                            let all = unsafe { shared.get() };
                            let colour = |y: &[f64]| -> [f32; 3] {
                                let mut c = [0.0f32; MAX_ARITY];
                                for (c, y) in c.iter_mut().zip(y) {
                                    *c = *y as f32;
                                }
                                let c = this.cs.to_rgb(&c[..n]);
                                [c[0], c[1], c[2]]
                            };
                            let aside = |p: &[f64], (i, j): (i8, i8)| -> [f64; 2] {
                                let to = |v: f64, k: i8, lo: f64, hi: f64| (v * (1.0 + k as f64 * f64::EPSILON)).clamp(lo, hi);
                                [to(p[0], i, domain[0], domain[1]), to(p[1], j, domain[2], domain[3])]
                            };
                            let mut at: Vec<usize> = Vec::with_capacity(list.len());
                            let mut mid: Vec<f64> = Vec::with_capacity(2 * list.len());
                            let mut xs: Vec<f64> = Vec::with_capacity(2 * list.len());
                            for &k in list.iter() {
                                let (x, y) = (k as usize % w, k as usize / w);
                                let (fx, fy) = ((region.x0 + x as i32) as f64 + 0.5, (region.y0 + y as i32) as f64 + 0.5);
                                let p = inv.apply(fx, fy);
                                if within(p.x, p.y, fx, fy) {
                                    at.push(k as usize * 4);
                                    mid.extend_from_slice(&[p.x, p.y]);
                                    xs.extend_from_slice(&aside(&[p.x, p.y], FUNCTION_ASIDE[0]));
                                }
                            }
                            if at.is_empty() {
                                return;
                            }
                            let mut ys = vec![0.0f64; at.len() * n];
                            f.eval_many(&mut xs, &mut ys);
                            // The pixels that moved, each with the sum of its two answers so far.
                            let mut open: Vec<(usize, [f32; 3])> = Vec::new();
                            xs.clear();
                            for ((k, p), y) in at.iter().zip(mid.chunks_exact(2)).zip(ys.chunks_exact(n)) {
                                let (was, now) = (&all[*k..*k + 3], colour(y));
                                if (0..3).any(|i| (was[i] - now[i]).abs() > FUNCTION_MOVED) {
                                    open.push((*k, [was[0] + now[0], was[1] + now[1], was[2] + now[2]]));
                                    for &by in &FUNCTION_ASIDE[1..] {
                                        xs.extend_from_slice(&aside(p, by));
                                    }
                                }
                            }
                            if open.is_empty() {
                                return;
                            }
                            ys.clear();
                            ys.resize(xs.len() / 2 * n, 0.0);
                            f.eval_many(&mut xs, &mut ys);
                            let more = (FUNCTION_ASIDE.len() - 1) * n;
                            let each = 1.0 / (FUNCTION_ASIDE.len() + 1) as f32;
                            for ((k, mut sum), ys) in open.into_iter().zip(ys.chunks_exact(more)) {
                                for y in ys.chunks_exact(n) {
                                    let c = colour(y);
                                    sum = [sum[0] + c[0], sum[1] + c[1], sum[2] + c[2]];
                                }
                                all[k..k + 3].copy_from_slice(&[sum[0] * each, sum[1] * each, sum[2] * each]);
                            }
                        });
                        pool().run(if mean { bent.len() } else { 0 }, |block| {
                            let Ok(list) = bent[block].lock() else { return };
                            let fine = FUNCTION_FINE;
                            let mut at: Vec<usize> = Vec::with_capacity(list.len());
                            let mut xs: Vec<f64> = Vec::with_capacity(2 * fine * fine * list.len());
                            for &k in list.iter() {
                                let (x, y) = (k as usize % w, k as usize / w);
                                let (fx, fy) = ((region.x0 + x as i32) as f64, (region.y0 + y as i32) as f64);
                                let p = inv.apply(fx + 0.5, fy + 0.5);
                                if !within(p.x, p.y, fx + 0.5, fy + 0.5) {
                                    continue;
                                }
                                at.push(k as usize * 4);
                                for j in 0..fine {
                                    for i in 0..fine {
                                        let q = inv.apply(fx + (i as f64 + 0.5) / fine as f64, fy + (j as f64 + 0.5) / fine as f64);
                                        xs.extend_from_slice(&[q.x.clamp(domain[0], domain[1]), q.y.clamp(domain[2], domain[3])]);
                                    }
                                }
                            }
                            if at.is_empty() {
                                return;
                            }
                            let mut ys = Vec::new();
                            if let Some(f) = many {
                                ys.resize(xs.len() / 2 * n, 0.0f64);
                                f.eval_many(&mut xs, &mut ys);
                            }
                            // SAFETY: each task writes only pixels of its own rows.
                            let all = unsafe { shared.get() };
                            let each = 1.0 / (fine * fine) as f32;
                            let mut c = [0.0f32; MAX_ARITY];
                            for (i, k) in at.iter().enumerate() {
                                let mut sum = [0.0f32; 3];
                                for s in i * fine * fine..(i + 1) * fine * fine {
                                    let rgb = if many.is_some() {
                                        for (c, y) in c.iter_mut().zip(&ys[s * n..(s + 1) * n]) {
                                            *c = *y as f32;
                                        }
                                        this.cs.to_rgb(&c[..n])
                                    } else {
                                        this.color(&xs[s * 2..s * 2 + 2])
                                    };
                                    sum = [sum[0] + rgb[0], sum[1] + rgb[1], sum[2] + rgb[2]];
                                }
                                all[*k..*k + 3].copy_from_slice(&[sum[0] * each, sum[1] * each, sum[2] * each]);
                            }
                        });
                    }
                }
                Some(Arc::new(LayerShader::new(region, data)))
            }
            Kind::Mesh { params, data } => {
                let to_device = [m.a as f32, m.b as f32, m.c as f32, m.d as f32, m.e as f32, m.f as f32];
                let each: h1_mesh::Each = &|n, f| pool().run(n, f);
                let mesh = recent.mesh(self, m, || h1_mesh::decode_on(each, params, data, to_device, &Limits::default()).ok())?;
                let placed = Placed::new(each, &mesh, to_device);
                // Without a background there is nothing to paint outside the mesh.
                let region = match (background, placed.extent()) {
                    (Some(_), _) => region,
                    (None, Some([x0, y0, x1, y1])) => region.intersect(&IRect::covering(&Rect::new(x0, y0, x1, y1))),
                    (None, None) => return None,
                };
                if region.is_empty() {
                    return None;
                }
                let w = region.width() as usize;
                let h = region.height() as usize;
                if (w as i64) * (h as i64) > MAX_AREA {
                    return None;
                }
                let nc = mesh.ncomp;
                let lut = if self.func.is_some() { Some(recent.lut(self)) } else { None };
                let binv = if self.bbox.is_some() { m.invert() } else { None };
                let mut out = vec![0.0f32; w * h * 4];
                let shared = SharedMut::new(&mut out[..]);
                pool().run(h.div_ceil(MESH_ROWS), |band| {
                    let y0 = band * MESH_ROWS;
                    let rows = MESH_ROWS.min(h - y0);
                    let mut vals = vec![0.0f32; w * rows * nc];
                    let mut mask = vec![0u8; w * rows];
                    placed.rasterize(region.x0, region.y0 + y0 as i32, w, rows, &mut vals, &mut mask);
                    // SAFETY: each task writes only its own rows.
                    let all = unsafe { shared.get() };
                    for (i, o) in all[y0 * w * 4..(y0 + rows) * w * 4].chunks_exact_mut(4).enumerate() {
                        let mut inside = mask[i] != 0;
                        if inside {
                            if let (Some(b), Some(bi)) = (&self.bbox, &binv) {
                                let (x, y) = (region.x0 + (i % w) as i32, region.y0 + (y0 + i / w) as i32);
                                let q = bi.apply(x as f64 + 0.5, y as f64 + 0.5);
                                inside = q.x >= b.x0 && q.x <= b.x1 && q.y >= b.y0 && q.y <= b.y1;
                            }
                        }
                        if inside {
                            let v = &vals[i * nc..(i + 1) * nc];
                            let c = if let Some(lut) = &lut {
                                lut_at(lut, (v[0] as f64 - self.t[0]) / (self.t[1] - self.t[0]))
                            } else {
                                self.cs.to_rgb(v)
                            };
                            o.copy_from_slice(&[c[0], c[1], c[2], 1.0]);
                        } else if let Some(bg) = background {
                            o.copy_from_slice(&[bg[0], bg[1], bg[2], 1.0]);
                        }
                    }
                });
                Some(Arc::new(LayerShader::new(region, out)))
            }
        }
    }
}

/// Shadings painted a short while ago: the same one is often painted again, whole or in pieces.
#[derive(Default)]
pub struct Recent {
    luts: VecDeque<(Arc<Shading>, Arc<[[f32; 3]]>, bool)>,
    meshes: VecDeque<(Arc<Shading>, Matrix, Arc<Mesh>)>,
    shaders: VecDeque<(Arc<Shading>, Matrix, IRect, [bool; 2], Arc<dyn Shader>)>,
}

/// How many of a kind are kept, if they are not larger than `RECENT_BYTES` in all.
const RECENT: usize = 8;
const RECENT_BYTES: usize = 64 << 20;

/// Drops the oldest ones until the rest are few and small. A single one always stays.
pub fn keep_few<T>(list: &mut VecDeque<T>, bytes: impl Fn(&T) -> usize) {
    let mut sum: usize = list.iter().map(&bytes).sum();
    while list.len() > 1 && (list.len() > RECENT || sum > RECENT_BYTES) {
        sum -= list.pop_front().map_or(0, |t| bytes(&t));
    }
}

impl Recent {
    /// See [`Shading::shader`].
    pub fn shader(&mut self, s: &Arc<Shading>, m: &Matrix, region: IRect, pattern: bool, mean: bool) -> Option<Arc<dyn Shader>> {
        let pattern = pattern && s.background.is_some();
        let mean = mean && matches!(s.kind, Kind::Function { .. });
        let how = [pattern, mean];
        let same = |(of, at, r, h, _): &&(Arc<Shading>, Matrix, IRect, [bool; 2], _)| Arc::ptr_eq(of, s) && at == m && *r == region && *h == how;
        if let Some((.., shader)) = self.shaders.iter().find(same) {
            return Some(shader.clone());
        }
        let shader = s.shader(m, region, pattern, mean, self)?;
        self.shaders.push_back((s.clone(), *m, region, how, shader.clone()));
        keep_few(&mut self.shaders, |(.., shader)| {
            let mut sum = 0;
            shader.holds(&mut |_, bytes| sum += bytes);
            sum
        });
        Some(shader)
    }

    fn lut(&mut self, s: &Arc<Shading>) -> Arc<[[f32; 3]]> {
        self.lut_told(s).0
    }

    /// The table of colours of a shading, and whether they are all the one colour.
    fn lut_told(&mut self, s: &Arc<Shading>) -> (Arc<[[f32; 3]]>, bool) {
        if let Some((_, lut, one)) = self.luts.iter().find(|(of, ..)| Arc::ptr_eq(of, s)) {
            return (lut.clone(), *one);
        }
        let lut = s.lut();
        let one = lut.iter().all(|c| *c == lut[0] && c.iter().all(|v| v.is_finite()));
        self.luts.push_back((s.clone(), lut.clone(), one));
        keep_few(&mut self.luts, |(_, l, _)| std::mem::size_of_val(&**l));
        (lut, one)
    }

    fn mesh(&mut self, s: &Arc<Shading>, m: &Matrix, decode: impl FnOnce() -> Option<Mesh>) -> Option<Arc<Mesh>> {
        if let Some((.., mesh)) = self.meshes.iter().find(|(of, at, _)| Arc::ptr_eq(of, s) && at == m) {
            return Some(mesh.clone());
        }
        let mesh = Arc::new(decode()?);
        self.meshes.push_back((s.clone(), *m, mesh.clone()));
        keep_few(&mut self.meshes, |(.., m)| std::mem::size_of_val(&m.verts[..]) + std::mem::size_of_val(&m.tris[..]));
        Some(mesh)
    }
}

#[inline]
fn lut_at(lut: &[[f32; 3]], s: f64) -> [f32; 3] {
    let s = if s.is_nan() { 0.0 } else { s.clamp(0.0, 1.0) };
    let f = s * (LUT - 1) as f64;
    let i = (f as usize).min(LUT - 2);
    let k = (f - i as f64) as f32;
    let (a, b) = (lut[i], lut[i + 1]);
    [a[0] + (b[0] - a[0]) * k, a[1] + (b[1] - a[1]) * k, a[2] + (b[2] - a[2]) * k]
}

struct Gradient {
    sh: Arc<Shading>,
    /// Device space to shading space.
    inv: Matrix,
    lut: Arc<[[f32; 3]]>,
    /// Whether the colours of the table are all the one colour.
    one: bool,
    radial: Option<[f64; 6]>,
    axial: [f64; 4],
    extend: [bool; 2],
    background: Option<[f32; 3]>,
}

impl Gradient {
    /// Whether it paints every point of the plane: one between two lines that goes on beyond both,
    /// or one between two circles, one inside the other, that does.
    fn everywhere(&self) -> bool {
        if self.extend != [true, true] || self.sh.bbox.is_some() || !self.inv.is_finite() {
            return false;
        }
        match &self.radial {
            None => {
                let [x0, y0, x1, y1] = self.axial;
                let (dx, dy) = (x1 - x0, y1 - y0);
                dx * dx + dy * dy > 0.0 && [x0, y0, x1, y1].iter().all(|v| v.is_finite())
            }
            Some(c) => {
                let [x0, y0, r0, x1, y1, r1] = *c;
                let (dx, dy, dr) = (x1 - x0, y1 - y0, r1 - r0);
                // Well inside: where the circles all but touch, the one through a point is found
                // with too little to spare.
                c.iter().all(|v| v.is_finite()) && r0 >= 0.0 && r1 >= 0.0 && dx * dx + dy * dy < 0.98 * dr * dr
            }
        }
    }

    /// Position along the gradient (0 at the start, 1 at the end), or `None`
    /// where the shading does not paint.
    #[inline]
    fn param(&self, x: f64, y: f64) -> Option<f64> {
        let s = match &self.radial {
            None => {
                let [x0, y0, x1, y1] = self.axial;
                let (dx, dy) = (x1 - x0, y1 - y0);
                let len = dx * dx + dy * dy;
                if len > 0.0 { ((x - x0) * dx + (y - y0) * dy) / len } else { return None }
            }
            Some([x0, y0, r0, x1, y1, r1]) => {
                // Circles centred at c0 + s·(c1 − c0) with radius r0 + s·(r1 − r0):
                // the pixel takes the largest valid s whose circle passes through it.
                let (dx, dy, dr) = (x1 - x0, y1 - y0, r1 - r0);
                let (px, py) = (x - x0, y - y0);
                let a = dx * dx + dy * dy - dr * dr;
                let b = px * dx + py * dy + r0 * dr;
                let c = px * px + py * py - r0 * r0;
                let ok = |s: f64| -> bool {
                    s.is_finite() && r0 + s * dr >= 0.0 && (s >= 0.0 || self.extend[0]) && (s <= 1.0 || self.extend[1])
                };
                if a.abs() < 1e-12 * (dx * dx + dy * dy + dr * dr).max(1e-300) {
                    if b == 0.0 {
                        return None;
                    }
                    let s = c / (2.0 * b);
                    if ok(s) { s } else { return None }
                } else {
                    let disc = b * b - a * c;
                    if disc < 0.0 {
                        return None;
                    }
                    let q = disc.sqrt();
                    let (s1, s2) = ((b + q) / a, (b - q) / a);
                    let (hi, lo) = if s1 >= s2 { (s1, s2) } else { (s2, s1) };
                    if ok(hi) {
                        hi
                    } else if ok(lo) {
                        lo
                    } else {
                        return None;
                    }
                }
            }
        };
        if s < 0.0 {
            if self.extend[0] { Some(0.0) } else { None }
        } else if s > 1.0 {
            if self.extend[1] { Some(1.0) } else { None }
        } else if s.is_nan() {
            None
        } else {
            Some(s)
        }
    }
}

impl Shader for Gradient {
    fn holds(&self, note: &mut dyn FnMut(usize, usize)) {
        note(Arc::as_ptr(&self.lut) as *const () as usize, std::mem::size_of_val(&*self.lut));
    }

    fn hides(&self, _r: IRect) -> bool {
        // An axial one that goes on beyond both ends paints the whole plane.
        let [x0, y0, x1, y1] = self.axial;
        let (dx, dy) = (x1 - x0, y1 - y0);
        let all = self.radial.is_none() && self.extend == [true, true] && self.sh.bbox.is_none() && dx * dx + dy * dy > 0.0 && [x0, y0, x1, y1].iter().all(|v| v.is_finite());
        (all || self.background.is_some()) && self.inv.is_finite()
    }

    /// The pixels are made as they are asked for, from a table of colours that it keeps.
    fn light(&self) -> bool {
        true
    }

    fn flat(&self) -> Option<[f32; 3]> {
        (self.one && self.everywhere()).then(|| self.lut[0])
    }

    fn row(&self, y: i32, x0: i32, out: &mut [f32]) {
        let m = &self.inv;
        let fy = y as f64 + 0.5;
        let bbox = self.sh.bbox;
        for (i, o) in out.chunks_exact_mut(4).enumerate() {
            let fx = (x0 + i as i32) as f64 + 0.5;
            let u = m.a * fx + m.c * fy + m.e;
            let v = m.b * fx + m.d * fy + m.f;
            let mut s = self.param(u, v);
            if let Some(b) = &bbox {
                if !(u >= b.x0 && u <= b.x1 && v >= b.y0 && v <= b.y1) {
                    s = None;
                }
            }
            match s {
                Some(s) => {
                    let c = lut_at(&self.lut, s);
                    o.copy_from_slice(&[c[0], c[1], c[2], 1.0]);
                }
                None => match self.background {
                    Some(bg) => o.copy_from_slice(&[bg[0], bg[1], bg[2], 1.0]),
                    None => o.fill(0.0),
                },
            }
        }
    }
}
