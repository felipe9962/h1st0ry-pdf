//! Colour spaces and their conversion to the device's RGB.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use h1_core::doc::Document;
use h1_core::object::{Dict, Name, Object, Stream};

use crate::function::{Function, MAX_ARITY};
use crate::icc;

#[derive(Debug)]
pub enum ColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Lab { white: [f64; 3], range: [f64; 4] },
    /// CalGray whose tones are visibly not those of the device space: the component, raised to
    /// `gamma`, is the luminance.
    CalGray { gamma: f64 },
    /// CalRGB whose colours are visibly not those of the device space: `to_linear` takes the
    /// components, raised to `gamma`, to linear sRGB.
    CalRgb { gamma: [f64; 3], to_linear: [[f64; 3]; 3] },
    /// ICCBased with a profile of three primaries whose colours are visibly not those of the
    /// device space: each component goes through its curve of `tone`, and `to_linear` takes
    /// the three to linear sRGB.
    IccRgb { tone: Box<[Vec<f32>; 3]>, to_linear: [[f32; 3]; 3] },
    /// ICCBased with a profile for greys whose tones are visibly not those of the device space:
    /// `tone` takes the component to the grey of the device.
    IccGray { tone: Vec<f32> },
    /// A palette: `rgb` holds the converted colour of every index.
    Indexed { base: Arc<ColorSpace>, rgb: Vec<[f32; 3]> },
    /// Separation and DeviceN: a tint transform into the alternate space.
    Tint { n: usize, alt: Arc<ColorSpace>, func: Function, none: bool },
    /// The Pattern space, with the underlying space of uncoloured patterns.
    Pattern(Option<Arc<ColorSpace>>),
}

const CMYK_GRID: usize = 17;
const CMYK_LUT_LEN: usize = CMYK_GRID * CMYK_GRID * CMYK_GRID * CMYK_GRID;

/// Evaluates the coated-press CMYK-to-sRGB physical model:
/// per-ink quartic dot gain, wet-on-wet ink trapping, Demichel-Neugebauer
/// mixing of the 16 primaries in a 3-band optical space, Saunderson-Yule-Nielsen
/// reflectance transfer, conversion to linear sRGB, and sRGB gamma with clipping.
fn cmyk_press_eval(c: f64, m: f64, y: f64, k: f64) -> [f32; 3] {
    // Per-ink dot-gain polynomials: a_i = x_i + x_i*(1 - x_i)*poly(x_i).
    const TONE: [[f64; 4]; 4] = [
        [0.62774, -0.49879, 0.45114, -0.10254],
        [0.49227, -0.12273, -0.14350, 0.16396],
        [0.63179, -0.44243, 0.08005, 0.39909],
        [0.54669, 0.05584, -0.29521, 0.20138],
    ];
    // Wet-ink trapping couplings between ink i and the other three inks.
    const TRAP: [[f64; 3]; 4] = [
        [0.01736, -0.04321, 0.08170],
        [-0.01366, 0.01974, 0.05396],
        [0.02599, -0.03748, 0.07108],
        [-0.03279, 0.01934, 0.04160],
    ];
    // 16 Neugebauer primaries in Yule-Nielsen optical space (C M Y K = 0000..1111).
    const PRIMARIES: [[f64; 3]; 16] = [
        [1.00000, 1.00000, 1.00000],
        [0.46406, 0.43959, 0.29959],
        [0.97752, 0.90754, 0.39021],
        [0.45943, 0.43497, 0.27989],
        [0.81068, 0.45630, 0.47817],
        [0.45794, 0.41872, 0.28057],
        [0.80767, 0.44947, 0.30164],
        [0.45793, 0.42192, 0.27671],
        [0.47865, 0.72669, 0.87496],
        [0.44340, 0.43278, 0.30050],
        [0.47891, 0.66869, 0.40080],
        [0.44157, 0.43221, 0.28219],
        [0.48870, 0.47040, 0.50067],
        [0.44539, 0.41823, 0.28402],
        [0.48218, 0.45776, 0.32500],
        [0.44435, 0.42152, 0.27750],
    ];
    const YN_EXP: [f64; 3] = [1.92531, 1.76399, 1.43108];
    const OFFSET: [f64; 3] = [0.21633, 0.22439, 0.16689];
    const SENSOR_TO_SRGB: M3 = [
        [1.48434, -0.41223, -0.07211],
        [-0.02677, 1.14902, -0.12225],
        [0.00694, -0.19064, 1.18370],
    ];

    let x = [c, m, y, k];
    let mut a = [0.0f64; 4];
    for i in 0..4 {
        let xi = x[i];
        let t = &TONE[i];
        let p = t[0] + xi * (t[1] + xi * (t[2] + xi * t[3]));
        a[i] = xi + xi * (1.0 - xi) * p;
    }
    let e = [
        a[0] + a[0] * (1.0 - a[0]) * (TRAP[0][0] * a[1] + TRAP[0][1] * a[2] + TRAP[0][2] * a[3]),
        a[1] + a[1] * (1.0 - a[1]) * (TRAP[1][0] * a[0] + TRAP[1][1] * a[2] + TRAP[1][2] * a[3]),
        a[2] + a[2] * (1.0 - a[2]) * (TRAP[2][0] * a[0] + TRAP[2][1] * a[1] + TRAP[2][2] * a[3]),
        a[3] + a[3] * (1.0 - a[3]) * (TRAP[3][0] * a[0] + TRAP[3][1] * a[1] + TRAP[3][2] * a[2]),
    ];

    let (ec, em, ey, ek) = (e[0], e[1], e[2], e[3]);
    let (c0, m0, y0, k0) = (1.0 - ec, 1.0 - em, 1.0 - ey, 1.0 - ek);
    let cm = [c0 * m0, c0 * em, ec * m0, ec * em];
    let yk = [y0 * k0, y0 * ek, ey * k0, ey * ek];

    let mut u = [0.0f64; 3];
    for i in 0..4 {
        for j in 0..4 {
            let w = cm[i] * yk[j];
            let p = &PRIMARIES[i * 4 + j];
            u[0] += w * p[0];
            u[1] += w * p[1];
            u[2] += w * p[2];
        }
    }
    let s = [0, 1, 2].map(|i| (u[i].max(0.0).powf(YN_EXP[i]) - OFFSET[i]) / (1.0 - OFFSET[i]));
    let lin = apply3(&SENSOR_TO_SRGB, s);
    lin.map(|v| srgb_gamma(v.clamp(0.0, 1.0)) as f32)
}

/// The nodes of the lattice of [`cmyk_to_rgb`]: the three values of each, and last whether they
/// are there. A node is worked out the first time it is asked for: a page uses few of them.
static CMYK_NODES: [[AtomicU32; 4]; CMYK_LUT_LEN] = [const { [const { AtomicU32::new(0) }; 4] }; CMYK_LUT_LEN];

/// The colour of node `i` of the lattice, counted with black first and cyan last.
#[inline(always)]
fn cmyk_node(i: usize) -> [f32; 3] {
    let n = &CMYK_NODES[i];
    if n[3].load(Ordering::Acquire) == 0 {
        return cmyk_node_made(n, i);
    }
    [0, 1, 2].map(|j| f32::from_bits(n[j].load(Ordering::Relaxed)))
}

#[cold]
fn cmyk_node_made(n: &[AtomicU32; 4], i: usize) -> [f32; 3] {
    let inv = 1.0 / (CMYK_GRID - 1) as f64;
    let at = |below: usize| (i / below % CMYK_GRID) as f64 * inv;
    let (c, m, y, k) = (at(CMYK_GRID * CMYK_GRID * CMYK_GRID), at(CMYK_GRID * CMYK_GRID), at(CMYK_GRID), at(1));
    let v = if i == 0 { [1.0; 3] } else { cmyk_press_eval(c, m, y, k) };
    // Two that get here at once store the same values; the mark goes last, for whoever sees it
    // to find them all.
    for j in 0..3 {
        n[j].store(v[j].to_bits(), Ordering::Relaxed);
    }
    n[3].store(1, Ordering::Release);
    v
}

/// CMYK without a profile: coated-press physical model evaluated, node by node as they are
/// needed, onto a 17⁴ sRGB lattice and interpolated by 4D Kuhn simplex (pentatope) lookup.
#[inline]
pub fn cmyk_to_rgb(c: f32, m: f32, y: f32, k: f32) -> [f32; 3] {
    const S_K: usize = 1;
    const S_Y: usize = CMYK_GRID;
    const S_M: usize = CMYK_GRID * CMYK_GRID;
    const S_C: usize = CMYK_GRID * CMYK_GRID * CMYK_GRID;
    const SCALE: f32 = (CMYK_GRID - 1) as f32;

    let clamp01 = |v: f32| if v > 0.0 { v.min(1.0) } else { 0.0 };
    let (sc, sm, sy, sk) = (clamp01(c) * SCALE, clamp01(m) * SCALE, clamp01(y) * SCALE, clamp01(k) * SCALE);
    // The cell of the lattice: the last node belongs to the cell before it.
    let cell = |s: f32| (s as usize).min(CMYK_GRID - 2);
    let (ic, im, iy, ik) = (cell(sc), cell(sm), cell(sy), cell(sk));
    let mut a = (sc - ic as f32, S_C);
    let mut b = (sm - im as f32, S_M);
    let mut d = (sy - iy as f32, S_Y);
    let mut e = (sk - ik as f32, S_K);

    // Branchless 5-compare sorting network: a.0 >= b.0 >= d.0 >= e.0.
    let cswap = |p: &mut (f32, usize), q: &mut (f32, usize)| {
        let lt = p.0 < q.0;
        let (pf, pi) = *p;
        let (qf, qi) = *q;
        p.0 = if lt { qf } else { pf };
        p.1 = if lt { qi } else { pi };
        q.0 = if lt { pf } else { qf };
        q.1 = if lt { pi } else { qi };
    };
    cswap(&mut a, &mut b);
    cswap(&mut d, &mut e);
    cswap(&mut a, &mut d);
    cswap(&mut b, &mut e);
    cswap(&mut b, &mut d);

    let i0 = ic * S_C + im * S_M + iy * S_Y + ik * S_K;
    let i1 = i0 + a.1;
    let i2 = i1 + b.1;
    let i3 = i2 + d.1;
    let i4 = i0 + (S_C + S_M + S_Y + S_K);

    let (v0, v1, v2, v3, v4) = (cmyk_node(i0), cmyk_node(i1), cmyk_node(i2), cmyk_node(i3), cmyk_node(i4));
    let w0 = 1.0 - a.0;
    let w1 = a.0 - b.0;
    let w2 = b.0 - d.0;
    let w3 = d.0 - e.0;
    let w4 = e.0;
    [
        w0 * v0[0] + w1 * v1[0] + w2 * v2[0] + w3 * v3[0] + w4 * v4[0],
        w0 * v0[1] + w1 * v1[1] + w2 * v2[1] + w3 * v3[1] + w4 * v4[1],
        w0 * v0[2] + w1 * v1[2] + w2 * v2[2] + w3 * v3[2] + w4 * v4[2],
    ]
}

#[inline]
fn srgb_gamma(v: f64) -> f64 {
    if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

/// The gamma of sRGB, sampled: from linear light to the component.
fn srgb_table() -> &'static [f32] {
    static TABLE: OnceLock<Vec<f32>> = OnceLock::new();
    TABLE.get_or_init(|| (0..=icc::SAMPLES).map(|i| srgb_gamma(i as f64 / icc::SAMPLES as f64) as f32).collect())
}

/// The space of an ICC profile of `n` components, when it is one of primaries and tone curves.
/// Most describe a monitor, sRGB in all but name: those are the device space, with its fast
/// paths. The others are converted.
fn icc_space(data: &[u8], n: usize) -> Option<ColorSpace> {
    let steps = [0.0f32, 0.25, 0.5, 0.75, 1.0];
    Some(match icc::Profile::parse(data, n)? {
        icc::Profile::Rgb { tone, primaries } => {
            let to_linear = cal_rgb_matrix(icc::D50, &primaries).map(|row| row.map(|v| v as f32));
            if !to_linear.iter().flatten().all(|v| v.is_finite()) {
                return None;
            }
            let cs = ColorSpace::IccRgb { tone: Box::new(tone), to_linear };
            let near = steps.iter().all(|&r| {
                steps.iter().all(|&g| steps.iter().all(|&b| cs.to_rgb(&[r, g, b]).iter().zip([r, g, b]).all(|(o, a)| (o - a).abs() < 0.05)))
            });
            if near { ColorSpace::Rgb } else { cs }
        }
        icc::Profile::Gray { mut tone } => {
            tone.iter_mut().for_each(|v| *v = srgb_gamma(*v as f64) as f32);
            let near = (0..=16).all(|i| (i as f32 / 16.0 - icc::at(&tone, i as f32 / 16.0)).abs() < 0.05);
            if near { ColorSpace::Gray } else { ColorSpace::IccGray { tone } }
        }
    })
}

/// Profiles whose space is remembered, and the most bytes of the stream of one that is.
const PROFILES_KEPT: usize = 32;
const PROFILE_KEPT_BYTES: usize = 256 << 10;

/// A profile that was read: its stream as the file has it, the filters that open it, how many
/// components were asked of it, and the space it gave, if any.
struct Read {
    raw: Vec<u8>,
    filters: Vec<Name>,
    n: usize,
    space: Option<Arc<ColorSpace>>,
}

/// The space of the profile in `s`, of `n` components (see [`icc_space`]). A document names the same
/// few profiles on every page and for every image, and reading one is opening its stream and working
/// out its curves: the last ones read are remembered by their bytes, and their space is given again.
fn icc_stream_space(doc: &Document, s: &Stream, n: usize) -> Option<Arc<ColorSpace>> {
    static READ: Mutex<VecDeque<Read>> = Mutex::new(VecDeque::new());
    let read = || icc_space(&doc.stream_bytes(s), n).map(Arc::new);
    let (raw, stages) = doc.stream_raw(s);
    // Filters with parameters are not told apart here, and a profile is not given any.
    if raw.len() > PROFILE_KEPT_BYTES || stages.iter().any(|(_, parms)| parms.is_some()) {
        return read();
    }
    let filters: Vec<Name> = stages.into_iter().map(|(name, _)| name).collect();
    let same = |r: &Read| r.n == n && r.raw.len() == raw.len() && r.filters == filters && r.raw[..] == raw[..];
    let kept = |m: &'static Mutex<VecDeque<Read>>| m.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = kept(&READ).iter().find(|r| same(r)) {
        return r.space.clone();
    }
    let space = read();
    let mut kept = kept(&READ);
    if kept.len() >= PROFILES_KEPT {
        kept.pop_front();
    }
    kept.push_back(Read { raw: raw.into_owned(), filters, n, space: space.clone() });
    space
}

fn lab_to_rgb(white: &[f64; 3], l: f64, a: f64, b: f64) -> [f32; 3] {
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let g = |t: f64| if t > 6.0 / 29.0 { t * t * t } else { 3.0 * (6.0 / 29.0) * (6.0 / 29.0) * (t - 4.0 / 29.0) };
    // Relative to the space's white, then to the D65 white of sRGB.
    let (x, y, z) = (g(fx) * 0.9505, g(fy), g(fz) * 1.089);
    let _ = white;
    let r = 3.2406 * x - 1.5372 * y - 0.4986 * z;
    let gg = -0.9689 * x + 1.8758 * y + 0.0415 * z;
    let bb = 0.0557 * x - 0.2040 * y + 1.0570 * z;
    [
        srgb_gamma(r.clamp(0.0, 1.0)) as f32,
        srgb_gamma(gg.clamp(0.0, 1.0)) as f32,
        srgb_gamma(bb.clamp(0.0, 1.0)) as f32,
    ]
}

type M3 = [[f64; 3]; 3];

fn mul3(a: &M3, b: &M3) -> M3 {
    let mut m = [[0.0; 3]; 3];
    for (i, row) in m.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..3).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    m
}

fn apply3(m: &M3, v: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|i| m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2])
}

const XYZ_TO_SRGB: M3 = [[3.2406, -1.5372, -0.4986], [-0.9689, 1.8758, 0.0415], [0.0557, -0.2040, 1.0570]];
const D65: [f64; 3] = [0.9505, 1.0, 1.089];

/// The matrix from the decoded components of a CalRGB space to linear sRGB: the space's own
/// matrix into XYZ, Bradford adaptation of its white to D65, and the sRGB primaries.
fn cal_rgb_matrix(white: [f64; 3], matrix: &[f64]) -> M3 {
    const BRADFORD: M3 = [[0.8951, 0.2664, -0.1614], [-0.7502, 1.7135, 0.0367], [0.0389, -0.0685, 1.0296]];
    const BRADFORD_INV: M3 = [[0.9869929, -0.1470543, 0.1599627], [0.4323053, 0.5183603, 0.0492912], [-0.0085287, 0.0400428, 0.9684867]];
    let (from, to) = (apply3(&BRADFORD, white), apply3(&BRADFORD, D65));
    let mut scale = [[0.0; 3]; 3];
    for i in 0..3 {
        scale[i][i] = if from[i].abs() > 1e-9 { to[i] / from[i] } else { 1.0 };
    }
    let adapt = mul3(&BRADFORD_INV, &mul3(&scale, &BRADFORD));
    // [XA YA ZA XB YB ZB XC YC ZC]: the columns are the components.
    let own = [0, 1, 2].map(|i| [matrix[i], matrix[3 + i], matrix[6 + i]]);
    mul3(&XYZ_TO_SRGB, &mul3(&adapt, &own))
}

fn cal_rgb_to_rgb(gamma: &[f64; 3], m: &M3, c: [f64; 3]) -> [f32; 3] {
    let lin = apply3(m, [0, 1, 2].map(|i| c[i].clamp(0.0, 1.0).powf(gamma[i])));
    lin.map(|v| srgb_gamma(v.clamp(0.0, 1.0)) as f32)
}

/// The grey of the device for a CalGray component: its luminance is the component raised to
/// the gamma of the space, whatever the white.
fn cal_gray_to_gray(gamma: f64, a: f64) -> f64 {
    // What is not a number counts as nothing.
    let a = if a > 0.0 { a.min(1.0) } else { 0.0 };
    srgb_gamma(a.powf(gamma))
}

/// Looks a name up in one category of a resource dictionary.
pub fn resource(doc: &Document, res: Option<&Dict>, category: &[u8], name: &[u8]) -> Option<Object> {
    let cat = doc.key_dict(res?, category)?;
    let o = cat.get(name)?;
    let o = doc.resolve(o);
    if o.is_null() { None } else { Some(o) }
}

impl ColorSpace {
    pub fn device(n: usize) -> Arc<ColorSpace> {
        Arc::new(match n {
            1 => ColorSpace::Gray,
            4 => ColorSpace::Cmyk,
            _ => ColorSpace::Rgb,
        })
    }

    /// Number of components of a colour in this space.
    pub fn ncomp(&self) -> usize {
        match self {
            ColorSpace::Gray | ColorSpace::CalGray { .. } | ColorSpace::IccGray { .. } | ColorSpace::Indexed { .. } => 1,
            ColorSpace::Rgb | ColorSpace::Lab { .. } | ColorSpace::CalRgb { .. } | ColorSpace::IccRgb { .. } => 3,
            ColorSpace::Cmyk => 4,
            ColorSpace::Tint { n, .. } => *n,
            ColorSpace::Pattern(base) => base.as_ref().map(|b| b.ncomp()).unwrap_or(0),
        }
    }

    pub fn is_pattern(&self) -> bool {
        matches!(self, ColorSpace::Pattern(_))
    }

    /// The initial colour of the space.
    pub fn initial(&self, out: &mut [f32]) {
        let n = self.ncomp().min(out.len());
        out[..n].fill(0.0);
        match self {
            ColorSpace::Cmyk if n == 4 => out[3] = 1.0,
            ColorSpace::Tint { .. } => out[..n].fill(1.0),
            ColorSpace::Lab { range, .. } if n == 3 => {
                out[1] = (0.0f64).clamp(range[0], range[1]) as f32;
                out[2] = (0.0f64).clamp(range[2], range[3]) as f32;
            }
            _ => {}
        }
    }

    /// The range of component `i` as image samples decode to it.
    pub fn default_decode(&self, i: usize, bpc: u32) -> (f32, f32) {
        match self {
            ColorSpace::Indexed { .. } => (0.0, ((1u64 << bpc.min(16)) - 1) as f32),
            ColorSpace::Lab { range, .. } => match i {
                0 => (0.0, 100.0),
                1 => (range[0] as f32, range[1] as f32),
                _ => (range[2] as f32, range[3] as f32),
            },
            _ => (0.0, 1.0),
        }
    }

    /// Converts a colour to RGB. Missing components count as zero.
    pub fn to_rgb(&self, c: &[f32]) -> [f32; 3] {
        let g = |i: usize| c.get(i).copied().unwrap_or(0.0);
        match self {
            ColorSpace::Gray => {
                let v = g(0).clamp(0.0, 1.0);
                [v, v, v]
            }
            ColorSpace::Rgb => [g(0).clamp(0.0, 1.0), g(1).clamp(0.0, 1.0), g(2).clamp(0.0, 1.0)],
            ColorSpace::Cmyk => cmyk_to_rgb(g(0), g(1), g(2), g(3)),
            ColorSpace::Lab { white, range } => lab_to_rgb(
                white,
                (g(0) as f64).clamp(0.0, 100.0),
                (g(1) as f64).clamp(range[0], range[1]),
                (g(2) as f64).clamp(range[2], range[3]),
            ),
            ColorSpace::CalGray { gamma } => [cal_gray_to_gray(*gamma, g(0) as f64) as f32; 3],
            ColorSpace::CalRgb { gamma, to_linear } => cal_rgb_to_rgb(gamma, to_linear, [g(0) as f64, g(1) as f64, g(2) as f64]),
            ColorSpace::IccRgb { tone, to_linear } => {
                let c = [0, 1, 2].map(|i| icc::at(&tone[i], g(i)));
                let table = srgb_table();
                to_linear.map(|row| icc::at(table, row[0] * c[0] + row[1] * c[1] + row[2] * c[2]))
            }
            ColorSpace::IccGray { tone } => [icc::at(tone, g(0)); 3],
            ColorSpace::Indexed { rgb, .. } => {
                if rgb.is_empty() {
                    return [0.0; 3];
                }
                let v = g(0);
                let i = if v.is_nan() { 0.0 } else { v.round().clamp(0.0, (rgb.len() - 1) as f32) };
                rgb[i as usize]
            }
            ColorSpace::Tint { n, alt, func, none } => {
                if *none {
                    return alt.to_rgb(&[0.0; 4][..alt.ncomp().min(4)]);
                }
                let mut x = [0.0f64; MAX_ARITY];
                for i in 0..(*n).min(MAX_ARITY) {
                    x[i] = g(i) as f64;
                }
                let mut y = [0.0f64; MAX_ARITY];
                let k = func.n_out.min(MAX_ARITY);
                func.eval(&x[..(*n).min(MAX_ARITY)], &mut y[..k]);
                let mut yf = [0.0f32; MAX_ARITY];
                for i in 0..k {
                    yf[i] = y[i] as f32;
                }
                alt.to_rgb(&yf[..k])
            }
            ColorSpace::Pattern(_) => [0.0; 3],
        }
    }

    /// Loads a colour space from an operand of `cs`, an image dictionary
    /// or a shading. Names are looked up in `res` first.
    pub fn load(doc: &Document, obj: &Object, res: Option<&Dict>) -> Option<Arc<ColorSpace>> {
        ColorSpace::load_depth(doc, obj, res, 0)
    }

    fn load_depth(doc: &Document, obj: &Object, res: Option<&Dict>, depth: usize) -> Option<Arc<ColorSpace>> {
        if depth > 8 {
            return None;
        }
        let obj = doc.resolve(obj);
        if let Some(name) = obj.as_name() {
            return Some(Arc::new(match name {
                b"DeviceGray" | b"G" | b"CalGray" => ColorSpace::Gray,
                b"DeviceRGB" | b"RGB" | b"CalRGB" => ColorSpace::Rgb,
                b"DeviceCMYK" | b"CMYK" => ColorSpace::Cmyk,
                b"Pattern" => ColorSpace::Pattern(None),
                _ => {
                    let o = resource(doc, res, b"ColorSpace", name)?;
                    if o.as_name() == Some(name) {
                        return None;
                    }
                    return ColorSpace::load_depth(doc, &o, res, depth + 1);
                }
            }));
        }
        let arr = match &obj {
            Object::Array(a) => a.clone(),
            // A bare ICC stream is sometimes written without its array.
            Object::Stream(s) => {
                let n = doc.key_int(&s.dict, b"N").unwrap_or(3);
                return Some(ColorSpace::device(n as usize));
            }
            _ => return None,
        };
        let kind = doc.resolve(arr.first()?);
        let kind = kind.as_name()?;
        let arg = |i: usize| arr.get(i).map(|o| doc.resolve(o)).unwrap_or(Object::Null);
        Some(Arc::new(match kind {
            b"DeviceGray" | b"G" => ColorSpace::Gray,
            b"CalGray" => {
                let d = arg(1);
                let gamma = d.as_dict().and_then(|d| doc.key_num(d, b"Gamma")).filter(|g| g.is_finite() && *g > 0.0).unwrap_or(1.0);
                // A gamma near that of a monitor leaves the tones where the device space has
                // them: that one stays the device space, with its fast paths.
                let near = (0..=16).all(|i| {
                    let a = i as f64 / 16.0;
                    (a - cal_gray_to_gray(gamma, a)).abs() < 0.05
                });
                if near { ColorSpace::Gray } else { ColorSpace::CalGray { gamma } }
            }
            b"DeviceRGB" | b"RGB" => ColorSpace::Rgb,
            b"CalRGB" => {
                let d = arg(1);
                let d = d.as_dict();
                let nums = |k: &[u8], n: usize| d.and_then(|d| doc.key_nums(d, k)).filter(|v| v.len() == n && v.iter().all(|x| x.is_finite()));
                let white = nums(b"WhitePoint", 3).filter(|w| w.iter().all(|x| *x > 0.0)).unwrap_or_else(|| D65.to_vec());
                let gamma = nums(b"Gamma", 3).filter(|g| g.iter().all(|x| *x > 0.0)).unwrap_or_else(|| vec![1.0; 3]);
                let matrix = nums(b"Matrix", 9).unwrap_or_else(|| vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
                let gamma = [gamma[0], gamma[1], gamma[2]];
                let to_linear = cal_rgb_matrix([white[0], white[1], white[2]], &matrix);
                // Most CalRGB spaces describe a monitor, sRGB in all but name: those stay the
                // device space, with its fast paths. The others are converted.
                let steps = [0.0, 0.25, 0.5, 0.75, 1.0];
                let near = steps.iter().all(|&r| {
                    steps.iter().all(|&g| {
                        steps.iter().all(|&b| {
                            let out = cal_rgb_to_rgb(&gamma, &to_linear, [r, g, b]);
                            [r, g, b].iter().zip(out).all(|(a, o)| (*a as f32 - o).abs() < 0.05)
                        })
                    })
                });
                if near { ColorSpace::Rgb } else { ColorSpace::CalRgb { gamma, to_linear } }
            }
            b"DeviceCMYK" | b"CMYK" => ColorSpace::Cmyk,
            b"Lab" => {
                let d = arg(1);
                let d = d.as_dict();
                let white = d.and_then(|d| doc.key_nums(d, b"WhitePoint")).filter(|w| w.len() == 3).unwrap_or_else(|| vec![0.9505, 1.0, 1.089]);
                let range = d.and_then(|d| doc.key_nums(d, b"Range")).filter(|w| w.len() == 4).unwrap_or_else(|| vec![-100.0, 100.0, -100.0, 100.0]);
                ColorSpace::Lab { white: [white[0], white[1], white[2]], range: [range[0], range[1], range[2], range[3]] }
            }
            b"ICCBased" => {
                let s = arg(1);
                let s = s.as_stream()?;
                let n = doc.key_int(&s.dict, b"N").unwrap_or(0);
                if (n == 1 || n == 3)
                    && let Some(cs) = icc_stream_space(doc, s, n as usize)
                {
                    return Some(cs);
                }
                if let Some(alt) = s.dict.get(b"Alternate") {
                    if let Some(cs) = ColorSpace::load_depth(doc, alt, res, depth + 1) {
                        if cs.ncomp() as i64 == n || n == 0 {
                            return Some(cs);
                        }
                    }
                }
                return match n {
                    1 | 3 | 4 => Some(ColorSpace::device(n as usize)),
                    _ => None,
                };
            }
            b"Indexed" | b"I" => {
                let base = ColorSpace::load_depth(doc, &arg(1), res, depth + 1)?;
                if base.is_pattern() || matches!(*base, ColorSpace::Indexed { .. }) {
                    return None;
                }
                let hival = arg(2).as_int()?.clamp(0, 255) as usize;
                let table = match arg(3) {
                    Object::Str(s) => s.to_vec(),
                    Object::Stream(s) => doc.stream_bytes(&s),
                    _ => Vec::new(),
                };
                let n = base.ncomp();
                let mut rgb = Vec::with_capacity(hival + 1);
                let mut comps = [0.0f32; MAX_ARITY];
                for i in 0..=hival {
                    for j in 0..n.min(MAX_ARITY) {
                        let v = table.get(i * n + j).copied().unwrap_or(0) as f32 / 255.0;
                        let (lo, hi) = base.default_decode(j, 8);
                        comps[j] = lo + v * (hi - lo);
                    }
                    rgb.push(base.to_rgb(&comps[..n.min(MAX_ARITY)]));
                }
                ColorSpace::Indexed { base, rgb }
            }
            b"Separation" | b"DeviceN" => {
                let names = arg(1);
                let (n, none) = match &names {
                    Object::Name(nm) => (1, nm.as_bytes() == b"None"),
                    Object::Array(a) => (a.len(), !a.is_empty() && a.iter().all(|o| doc.resolve(o).is_name(b"None"))),
                    _ => return None,
                };
                if n == 0 || n > MAX_ARITY {
                    return None;
                }
                let alt = ColorSpace::load_depth(doc, &arg(2), res, depth + 1)?;
                if alt.is_pattern() {
                    return None;
                }
                let func = Function::load(doc, &arg(3))?;
                if func.n_in != n || func.n_out < alt.ncomp() {
                    return None;
                }
                ColorSpace::Tint { n, alt, func, none }
            }
            b"Pattern" => {
                let base = match arg(1) {
                    Object::Null => None,
                    o => ColorSpace::load_depth(doc, &o, res, depth + 1).filter(|b| !b.is_pattern()),
                };
                ColorSpace::Pattern(base)
            }
            _ => return None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmyk_corners() {
        assert_eq!(cmyk_to_rgb(0.0, 0.0, 0.0, 0.0), [1.0, 1.0, 1.0]);
        assert_eq!(cmyk_to_rgb(1.0, 1.0, 1.0, 1.0), [0.0, 0.0, 0.0]);
        let k = cmyk_to_rgb(0.0, 0.0, 0.0, 1.0);
        for (got, want) in k.into_iter().zip([34.0 / 255.0, 31.0 / 255.0, 31.0 / 255.0]) {
            assert!((got - want).abs() < 4.0 / 255.0, "{k:?}");
        }
        // Single-ink ramps must stay monotonic on their absorbed channels.
        let mut prev = [1.0f32; 4];
        for step in 1..=20 {
            let t = step as f32 / 20.0;
            let cur = [
                cmyk_to_rgb(t, 0.0, 0.0, 0.0)[0],
                cmyk_to_rgb(0.0, t, 0.0, 0.0)[1],
                cmyk_to_rgb(0.0, 0.0, t, 0.0)[2],
                cmyk_to_rgb(0.0, 0.0, 0.0, t)[1],
            ];
            for i in 0..4 {
                assert!(cur[i] <= prev[i] + 1e-6, "ink {i} step {step}: {} > {}", cur[i], prev[i]);
            }
            prev = cur;
        }
        // Out-of-range and NaN inputs clamp cleanly.
        assert_eq!(cmyk_to_rgb(-0.5, f32::NAN, -1.0, 0.0), [1.0, 1.0, 1.0]);
        assert_eq!(cmyk_to_rgb(2.0, 2.0, 2.0, 2.0), [0.0, 0.0, 0.0]);
    }

    #[test]
    fn cmyk_reference() {
        // Coated-press reference points (8-bit sRGB) with tight tolerances.
        let cases: [([f32; 4], [f32; 3], f32); 11] = [
            ([0.1, 0.0, 0.0, 0.0], [225.0, 243.0, 253.0], 4.0),
            ([0.3, 0.0, 0.0, 0.0], [170.0, 224.0, 249.0], 4.0),
            ([0.5, 0.0, 0.0, 0.0], [109.0, 207.0, 246.0], 4.0),
            ([0.7, 0.0, 0.0, 0.0], [0.0, 192.0, 242.0], 4.0),
            ([1.0, 0.0, 0.0, 0.0], [0.0, 173.0, 239.0], 4.0),
            ([0.0, 1.0, 0.0, 0.0], [236.0, 0.0, 139.0], 4.0),
            ([0.0, 0.0, 1.0, 0.0], [255.0, 241.0, 0.0], 4.0),
            ([0.0, 1.0, 1.0, 0.0], [237.0, 28.0, 36.0], 4.0),
            ([1.0, 0.0, 1.0, 0.0], [0.0, 165.0, 80.0], 4.0),
            ([1.0, 1.0, 0.0, 0.0], [46.0, 48.0, 146.0], 4.0),
            ([0.0, 0.0, 0.0, 0.5], [147.0, 149.0, 151.0], 4.0),
        ];
        for (cmyk, want, tol) in cases {
            let got = cmyk_to_rgb(cmyk[0], cmyk[1], cmyk[2], cmyk[3]);
            for ch in 0..3 {
                let d = (got[ch] * 255.0 - want[ch]).abs();
                assert!(d <= tol, "cmyk {cmyk:?} ch {ch}: got {:.1}, want {}", got[ch] * 255.0, want[ch]);
            }
        }
    }

    #[test]
    fn cmyk_nodes_are_the_model_whoever_asks_first() {
        let inv = 1.0 / (CMYK_GRID - 1) as f64;
        let want = |i: usize| {
            let at = |below: usize| (i / below % CMYK_GRID) as f64 * inv;
            if i == 0 { [1.0; 3] } else { cmyk_press_eval(at(4913), at(289), at(17), at(1)) }
        };
        // Several threads ask for the same nodes at once, each from its own end.
        std::thread::scope(|s| {
            for t in 0..4usize {
                s.spawn(move || {
                    for k in 0..CMYK_LUT_LEN / 7 {
                        let i = (k * 7 + t * 3) % CMYK_LUT_LEN;
                        let i = if t % 2 == 0 { i } else { CMYK_LUT_LEN - 1 - i };
                        assert_eq!(cmyk_node(i), want(i), "node {i}");
                    }
                });
            }
        });
        // And asked for again, they are what they were.
        for i in (0..CMYK_LUT_LEN).step_by(97) {
            assert_eq!(cmyk_node(i), want(i), "node {i}");
        }
    }

    #[test]
    fn lab_neutral() {
        let v = lab_to_rgb(&[0.9505, 1.0, 1.089], 60.0, 0.0, 0.0);
        for c in v {
            assert!((c * 255.0 - 145.0).abs() < 1.5, "{c}");
        }
    }

    #[test]
    fn icc_spaces() {
        use crate::icc::tests::{SRGB, gamma_tag, para_tag, profile, rgb_profile};
        let levels = |cs: &ColorSpace, c: &[f32]| cs.to_rgb(c).map(|v| (v * 255.0).round() as i32);
        // sRGB by its numbers, with the curve written either way: the device space.
        let srgb_curve = para_tag(3, &[2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045]);
        for curve in [gamma_tag(2.2), srgb_curve.clone()] {
            assert!(matches!(icc_space(&rgb_profile(SRGB, curve), 3), Some(ColorSpace::Rgb)));
        }
        // The same primaries with the gamma of the monitors of old: lighter in the middle, with
        // white and black where they were.
        let Some(cs @ ColorSpace::IccRgb { .. }) = icc_space(&rgb_profile(SRGB, gamma_tag(1.8)), 3) else { panic!("not converted") };
        assert_eq!(cs.ncomp(), 3);
        assert_eq!(levels(&cs, &[0.5, 0.5, 0.5]), [146; 3]);
        assert_eq!(levels(&cs, &[1.0, 1.0, 1.0]), [255; 3]);
        assert_eq!(levels(&cs, &[0.0, 0.0, 0.0]), [0; 3]);
        assert_eq!(levels(&cs, &[f32::NAN, -1.0, 9.0]), [0, 0, 255]);
        // Wider primaries (those of Adobe RGB): its green is beyond what the device can show, and
        // the colours inside are more saturated than their numbers would be in the device space.
        let wide = [[0.6097, 0.3111, 0.0195], [0.2053, 0.6257, 0.0609], [0.1492, 0.0632, 0.7446]];
        let Some(cs @ ColorSpace::IccRgb { .. }) = icc_space(&rgb_profile(wide, srgb_curve), 3) else { panic!("not converted") };
        assert_eq!(levels(&cs, &[1.0, 1.0, 1.0]), [255; 3]);
        assert_eq!(levels(&cs, &[0.0, 1.0, 0.0]), [0, 255, 0]);
        // (Its red and its blue are those of the device: only what the green adds changes.)
        assert_eq!(levels(&cs, &[0.5, 0.25, 0.25]), [144, 64, 64]);
        let c = levels(&cs, &[0.25, 0.5, 0.25]);
        assert!(c[0] == 0 && (127..=128).contains(&c[1]) && c[2] < 64, "{c:?}");
        // Greys.
        let gray = |g| icc_space(&profile(b"GRAY", b"XYZ ", &[(b"kTRC", gamma_tag(g))]), 1);
        assert!(matches!(gray(2.2), Some(ColorSpace::Gray)));
        let Some(cs @ ColorSpace::IccGray { .. }) = gray(1.0) else { panic!("not converted") };
        assert_eq!((cs.ncomp(), levels(&cs, &[0.5]), levels(&cs, &[1.0])), (1, [188; 3], [255; 3]));
        // What is not such a profile is left for the alternative.
        assert!(icc_space(b"not a profile", 3).is_none());
        assert!(icc_space(&rgb_profile(SRGB, gamma_tag(1.8)), 1).is_none());
        assert!(icc_space(&rgb_profile([[f64::MAX; 3]; 3], gamma_tag(1.8)), 3).is_none_or(|c| levels(&c, &[1.0; 3]).iter().all(|v| (0..=255).contains(v))));
    }

    /// A document whose object 3 is an array naming the profile in object 4.
    fn with_profile(profile: &[u8]) -> Document {
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut at = Vec::new();
        let objects = ["<</Type/Catalog/Pages 2 0 R>>", "<</Type/Pages/Kids[]/Count 0>>", "[/ICCBased 4 0 R]"];
        for (i, d) in objects.iter().enumerate() {
            at.push(out.len());
            out.extend(format!("{} 0 obj\n{d}\nendobj\n", i + 1).bytes());
        }
        at.push(out.len());
        out.extend(format!("4 0 obj\n<</N 3/Length {}>>\nstream\n", profile.len()).bytes());
        out.extend(profile);
        out.extend(b"\nendstream\nendobj\n");
        let xref = out.len();
        out.extend(b"xref\n0 5\n0000000000 65535 f \n");
        at.iter().for_each(|a| out.extend(format!("{a:010} 00000 n \n").bytes()));
        out.extend(format!("trailer\n<</Root 1 0 R/Size 5>>\nstartxref\n{xref}\n%%EOF\n").bytes());
        Document::from_bytes(out).unwrap()
    }

    #[test]
    fn a_profile_is_read_once() {
        use crate::icc::tests::{SRGB, gamma_tag, rgb_profile};
        use h1_core::object::ObjRef;
        let space = |doc: &Document| ColorSpace::load(doc, &doc.get(ObjRef { num: 3, generation: 0 }), None).unwrap();
        let (dark, light) = (rgb_profile(SRGB, gamma_tag(1.8)), rgb_profile(SRGB, gamma_tag(1.2)));
        let (a, b, c) = (with_profile(&dark), with_profile(&dark), with_profile(&light));
        // The same bytes are the same space, in whichever document, and others are another.
        let (first, again, other, different) = (space(&a), space(&a), space(&b), space(&c));
        assert!(Arc::ptr_eq(&first, &again) && Arc::ptr_eq(&first, &other) && !Arc::ptr_eq(&first, &different));
        let Some(alone) = icc_space(&dark, 3) else { panic!("not read") };
        for v in [[0.0, 0.5, 1.0], [0.25, 0.75, 0.1]] {
            assert_eq!(first.to_rgb(&v), alone.to_rgb(&v));
            assert_ne!(first.to_rgb(&v), different.to_rgb(&v));
        }
        // As many components as were asked for, and not those of whoever asked first.
        assert!(icc_stream_space(&a, a.get(ObjRef { num: 4, generation: 0 }).as_stream().unwrap(), 1).is_none());
        // Many more than are kept, and the first is read again as it was.
        for i in 0..2 * PROFILES_KEPT {
            space(&with_profile(&rgb_profile(SRGB, gamma_tag(1.3 + i as f64 / 100.0))));
        }
        let late = space(&a);
        assert!(!Arc::ptr_eq(&first, &late));
        assert_eq!(first.to_rgb(&[0.2, 0.4, 0.6]), late.to_rgb(&[0.2, 0.4, 0.6]));
    }

    #[test]
    fn cal_gray() {
        // Linear light: half is a light grey. With the gamma of a monitor, the tone it names.
        for (gamma, a, want) in [(1.0, 0.5, 188.0), (1.0, 0.1, 89.0), (5.0, 0.75, 134.0), (2.2, 0.5, 128.0)] {
            let got = ColorSpace::CalGray { gamma }.to_rgb(&[a]);
            assert!(got.iter().all(|c| (c * 255.0 - want).abs() < 1.0), "{gamma} {a}: {got:?}");
        }
        assert_eq!(ColorSpace::CalGray { gamma: 3.0 }.to_rgb(&[f32::NAN, 7.0]), [0.0; 3]);
    }
}
