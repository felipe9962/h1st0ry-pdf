//! PDF functions (ISO 32000-1, 7.10): sampled, exponential, stitching and
//! PostScript calculator functions.

use std::collections::HashMap;
use std::sync::Arc;

use h1_core::doc::Document;
use h1_core::object::{Dict, ObjRef, Object};

use h1_ps::Program;

/// The most inputs or outputs a function may have.
pub const MAX_ARITY: usize = 32;

#[derive(Debug)]
pub struct Sampled {
    size: Vec<u32>,
    encode: Vec<f64>,
    decode: Vec<f64>,
    /// Samples scaled to 0..1, `n_out` per grid point; the first input
    /// varies fastest.
    samples: Vec<f32>,
}

#[derive(Debug)]
pub struct Stitch {
    funcs: Vec<Arc<Function>>,
    bounds: Vec<f64>,
    encode: Vec<f64>,
}

#[derive(Debug)]
pub enum Kind {
    Sampled(Sampled),
    Exp { c0: Vec<f64>, c1: Vec<f64>, n: f64 },
    Stitch(Stitch),
    Ps(Arc<Program>),
    /// Several one-output functions side by side (an array of functions).
    Join(Vec<Arc<Function>>),
    Identity,
}

#[derive(Debug)]
pub struct Function {
    pub kind: Kind,
    pub n_in: usize,
    pub n_out: usize,
    pub domain: Vec<f64>,
    pub range: Vec<f64>,
}

/// The functions loaded so far, or being loaded.
type Known = HashMap<ObjRef, Option<Arc<Function>>>;

impl Function {
    pub fn identity(n: usize) -> Function {
        Function { kind: Kind::Identity, n_in: n, n_out: n, domain: Vec::new(), range: Vec::new() }
    }

    /// Loads a function object: a dictionary, a stream, an array of
    /// functions or the name `Identity`. `None` when it cannot be used.
    pub fn load(doc: &Document, obj: &Object) -> Option<Function> {
        Function::load_depth(doc, obj, 0, &mut HashMap::new())
    }

    /// One of the functions another one is made of. The same one may be there many times, and be made
    /// of others that are: each is loaded once. One that contains itself is of no use.
    fn part(doc: &Document, obj: &Object, depth: usize, known: &mut Known) -> Option<Arc<Function>> {
        let Object::Ref(r) = obj else { return Function::load_depth(doc, obj, depth, known).map(Arc::new) };
        if let Some(f) = known.get(r) {
            return f.clone();
        }
        known.insert(*r, None);
        let f = Function::load_depth(doc, obj, depth, known).map(Arc::new);
        known.insert(*r, f.clone());
        f
    }

    fn load_depth(doc: &Document, obj: &Object, depth: usize, known: &mut Known) -> Option<Function> {
        if depth > 16 {
            return None;
        }
        let obj = doc.resolve(obj);
        if let Some(a) = obj.as_array() {
            if a.is_empty() || a.len() > MAX_ARITY {
                return None;
            }
            let mut funcs = Vec::with_capacity(a.len());
            for o in a {
                funcs.push(Function::part(doc, o, depth + 1, known)?);
            }
            let n_in = funcs[0].n_in;
            let n_out: usize = funcs.iter().map(|f| f.n_out).sum();
            if funcs.iter().any(|f| f.n_in != n_in) || n_out > MAX_ARITY {
                return None;
            }
            return Some(Function { kind: Kind::Join(funcs), n_in, n_out, domain: Vec::new(), range: Vec::new() });
        }
        if obj.is_name(b"Identity") {
            return Some(Function::identity(1));
        }
        let (dict, stream): (&Dict, _) = match &obj {
            Object::Dict(d) => (d, None),
            Object::Stream(s) => (&s.dict, Some(s)),
            _ => return None,
        };
        let domain = doc.key_nums(dict, b"Domain")?;
        if domain.len() < 2 || domain.len() % 2 != 0 || domain.len() / 2 > MAX_ARITY {
            return None;
        }
        let n_in = domain.len() / 2;
        let range = doc.key_nums(dict, b"Range").unwrap_or_default();
        if range.len() % 2 != 0 || range.len() / 2 > MAX_ARITY {
            return None;
        }
        let ty = doc.key_int(dict, b"FunctionType")?;
        let (kind, n_out) = match ty {
            0 => {
                let s = stream?;
                let n_out = range.len() / 2;
                if n_out == 0 {
                    return None;
                }
                let size: Vec<u32> = doc.key_nums(dict, b"Size")?.iter().map(|v| (*v as i64).clamp(1, 1 << 24) as u32).collect();
                if size.len() != n_in {
                    return None;
                }
                let bps = doc.key_int(dict, b"BitsPerSample")?;
                if !matches!(bps, 1 | 2 | 4 | 8 | 12 | 16 | 24 | 32) {
                    return None;
                }
                let total = size.iter().try_fold(n_out as u64, |a, &b| a.checked_mul(b as u64))?;
                if total > 1 << 26 {
                    return None;
                }
                let total = total as usize;
                let data = doc.stream_bytes(s);
                let mut samples = vec![0.0f32; total];
                let max = if bps == 32 { u32::MAX as f64 } else { ((1u64 << bps) - 1) as f64 };
                let mut bit = 0usize;
                for v in samples.iter_mut() {
                    let mut x = 0u64;
                    let mut need = bps as usize;
                    while need > 0 {
                        let byte = data.get(bit / 8).copied().unwrap_or(0) as u64;
                        let avail = 8 - bit % 8;
                        let take = avail.min(need);
                        x = (x << take) | ((byte >> (avail - take)) & ((1 << take) - 1));
                        bit += take;
                        need -= take;
                    }
                    *v = (x as f64 / max) as f32;
                }
                let mut encode = doc.key_nums(dict, b"Encode").unwrap_or_default();
                if encode.len() != n_in * 2 {
                    encode = size.iter().flat_map(|&s| [0.0, (s - 1) as f64]).collect();
                }
                let mut decode = doc.key_nums(dict, b"Decode").unwrap_or_default();
                if decode.len() != n_out * 2 {
                    decode = range.clone();
                }
                (Kind::Sampled(Sampled { size, encode, decode, samples }), n_out)
            }
            2 => {
                let c0 = doc.key_nums(dict, b"C0").unwrap_or_else(|| vec![0.0]);
                let mut c1 = doc.key_nums(dict, b"C1").unwrap_or_else(|| vec![1.0]);
                let n = doc.key_num(dict, b"N").unwrap_or(1.0);
                if c0.is_empty() || c0.len() > MAX_ARITY {
                    return None;
                }
                c1.resize(c0.len(), 0.0);
                let n_out = c0.len();
                (Kind::Exp { c0, c1, n }, n_out)
            }
            3 => {
                let fa = doc.resolve_key(dict, b"Functions");
                let fa = fa.as_array()?;
                if fa.is_empty() || fa.len() > 1 << 16 {
                    return None;
                }
                let mut funcs = Vec::with_capacity(fa.len());
                for o in fa {
                    funcs.push(Function::part(doc, o, depth + 1, known)?);
                }
                let n_out = funcs[0].n_out;
                if funcs.iter().any(|f| f.n_out != n_out) {
                    return None;
                }
                let mut bounds = doc.key_nums(dict, b"Bounds").unwrap_or_default();
                bounds.truncate(funcs.len() - 1);
                bounds.resize(funcs.len() - 1, domain[1]);
                let mut encode = doc.key_nums(dict, b"Encode").unwrap_or_default();
                if encode.len() < funcs.len() * 2 {
                    let from = encode.len() / 2;
                    encode.truncate(from * 2);
                    for _ in from..funcs.len() {
                        encode.extend_from_slice(&[0.0, 1.0]);
                    }
                }
                (Kind::Stitch(Stitch { funcs, bounds, encode }), n_out)
            }
            4 => {
                let s = stream?;
                let n_out = range.len() / 2;
                if n_out == 0 {
                    return None;
                }
                let code = doc.stream_bytes(s);
                let prog = Program::parse(&code, n_in, n_out)?;
                (Kind::Ps(Arc::new(prog)), n_out)
            }
            _ => return None,
        };
        if !range.is_empty() && range.len() / 2 != n_out {
            return None;
        }
        Some(Function { kind, n_in, n_out, domain, range })
    }

    #[inline]
    fn clip_in(&self, i: usize, v: f64) -> f64 {
        match self.domain.get(i * 2..i * 2 + 2) {
            Some(d) => {
                let v = if v.is_nan() { d[0] } else { v };
                v.max(d[0].min(d[1])).min(d[1].max(d[0]))
            }
            None => v,
        }
    }

    #[inline]
    fn clip_out(&self, out: &mut [f64]) {
        for (i, v) in out.iter_mut().enumerate() {
            if let Some(r) = self.range.get(i * 2..i * 2 + 2) {
                let x = if v.is_nan() { r[0] } else { *v };
                *v = x.max(r[0].min(r[1])).min(r[1].max(r[0]));
            } else if v.is_nan() {
                *v = 0.0;
            }
        }
    }

    /// Evaluates the function. `input` holds `n_in` values (missing ones
    /// count as zero) and `out` at least `n_out`.
    pub fn eval(&self, input: &[f64], out: &mut [f64]) {
        let n_out = self.n_out.min(out.len());
        let out = &mut out[..n_out];
        let mut x = [0.0f64; MAX_ARITY];
        let n_in = self.n_in.min(MAX_ARITY);
        for i in 0..n_in {
            x[i] = self.clip_in(i, input.get(i).copied().unwrap_or(0.0));
        }
        let x = &x[..n_in];
        match &self.kind {
            Kind::Identity => {
                for (o, v) in out.iter_mut().zip(x) {
                    *o = *v;
                }
            }
            Kind::Exp { c0, c1, n } => {
                let t = x[0];
                let p = if *n == 1.0 { t } else { t.powf(*n) };
                let p = if p.is_finite() { p } else { 0.0 };
                for (i, o) in out.iter_mut().enumerate() {
                    *o = c0[i] + p * (c1[i] - c0[i]);
                }
            }
            Kind::Stitch(s) => {
                let t = x[0];
                let k = s.funcs.len();
                let mut i = 0;
                while i + 1 < k && t >= s.bounds[i] {
                    i += 1;
                }
                // The last bound is closed on the right.
                let lo = if i == 0 { self.domain[0] } else { s.bounds[i - 1] };
                let hi = if i + 1 == k { self.domain[1] } else { s.bounds[i] };
                let (e0, e1) = (s.encode[i * 2], s.encode[i * 2 + 1]);
                let u = if hi == lo { e0 } else { e0 + (t - lo) * (e1 - e0) / (hi - lo) };
                s.funcs[i].eval(&[u], out);
            }
            Kind::Join(fs) => {
                let mut o = 0;
                for f in fs {
                    let n = f.n_out.min(out.len() - o);
                    f.eval(x, &mut out[o..o + n]);
                    o += n;
                    if o >= out.len() {
                        break;
                    }
                }
                return;
            }
            Kind::Ps(p) => {
                p.eval(x, out);
            }
            Kind::Sampled(s) => s.eval(x, &self.domain, out),
        }
        self.clip_out(out);
    }

    /// Evaluates one point after another: `inputs` holds `n_in` values per
    /// point and is clipped to the domain in place, `out` receives `n_out`
    /// values per point. The results are those of [`Function::eval`].
    pub fn eval_many(&self, inputs: &mut [f64], out: &mut [f64]) {
        let (i, o) = (self.n_in, self.n_out);
        if i == 0 || o == 0 {
            return;
        }
        let n = (inputs.len() / i).min(out.len() / o);
        let (inputs, out) = (&mut inputs[..n * i], &mut out[..n * o]);
        match &self.kind {
            Kind::Ps(p) if i <= MAX_ARITY && p.n_in == i && p.n_out == o => {
                for x in inputs.chunks_exact_mut(i) {
                    for (k, v) in x.iter_mut().enumerate() {
                        *v = self.clip_in(k, *v);
                    }
                }
                p.eval_many(inputs, out);
                out.chunks_exact_mut(o).for_each(|y| self.clip_out(y));
            }
            _ => {
                for (x, y) in inputs.chunks_exact(i).zip(out.chunks_exact_mut(o)) {
                    self.eval(x, y);
                }
            }
        }
    }

    /// Whether the function is a calculator program (expensive per call).
    pub fn program(&self) -> Option<&Arc<Program>> {
        match &self.kind {
            Kind::Ps(p) => Some(p),
            _ => None,
        }
    }
}

impl Sampled {
    fn eval(&self, x: &[f64], domain: &[f64], out: &mut [f64]) {
        let m = x.len();
        // Position on the sample grid for each input.
        let mut idx = [0usize; MAX_ARITY];
        let mut frac = [0.0f64; MAX_ARITY];
        for i in 0..m {
            let (d0, d1) = (domain[i * 2], domain[i * 2 + 1]);
            let (e0, e1) = (self.encode[i * 2], self.encode[i * 2 + 1]);
            let top = (self.size[i] - 1) as f64;
            let e = if d1 == d0 { e0 } else { e0 + (x[i] - d0) * (e1 - e0) / (d1 - d0) };
            let e = if e.is_nan() { 0.0 } else { e.clamp(0.0, top) };
            let f = e.floor().min((top - 1.0).max(0.0));
            idx[i] = f as usize;
            frac[i] = if self.size[i] > 1 { e - f } else { 0.0 };
        }
        let mut stride = [0usize; MAX_ARITY];
        let mut s = self.decode.len() / 2;
        for i in 0..m {
            stride[i] = s;
            s *= self.size[i] as usize;
        }
        let base: usize = (0..m).map(|i| idx[i] * stride[i]).sum();
        for o in out.iter_mut() {
            *o = 0.0;
        }
        if m > 12 {
            // Too many corners for multilinear interpolation: nearest.
            for (j, o) in out.iter_mut().enumerate() {
                *o = self.samples.get(base + j).copied().unwrap_or(0.0) as f64;
            }
        } else {
            for corner in 0..1usize << m {
                let mut w = 1.0;
                let mut off = base;
                for i in 0..m {
                    if corner >> i & 1 == 1 {
                        w *= frac[i];
                        if self.size[i] > 1 {
                            off += stride[i];
                        }
                    } else {
                        w *= 1.0 - frac[i];
                    }
                }
                if w == 0.0 {
                    continue;
                }
                for (j, o) in out.iter_mut().enumerate() {
                    *o += w * self.samples.get(off + j).copied().unwrap_or(0.0) as f64;
                }
            }
        }
        for (j, o) in out.iter_mut().enumerate() {
            let (d0, d1) = (self.decode[j * 2], self.decode[j * 2 + 1]);
            *o = d0 + *o * (d1 - d0);
        }
    }
}
