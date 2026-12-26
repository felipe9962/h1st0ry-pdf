//! From packed samples to rows that can be added up: values that map linearly to device RGB, or device
//! RGB itself in 16 bits when the way there is not linear, or 16-bit premultiplied RGBA.

use crate::reduce::Row;
use h1_color::{ColorSpace, MAX_ARITY};
use std::sync::Arc;

/// How the samples are packed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Packing {
    /// Components per sample.
    pub nc: usize,
    /// 1, 2, 4, 8 or 16.
    pub bpc: u32,
}

impl Packing {
    pub fn stride(&self, width: u32) -> usize {
        (width as usize * self.nc * self.bpc as usize).div_ceil(8)
    }
}

/// From a sum of values to a colour: `lo + (hi - lo) * value / max`, per channel.
#[derive(Clone, Copy, Debug)]
pub struct Linear {
    pub lo: [f64; 3],
    pub hi: [f64; 3],
}

enum Kind {
    /// The samples map linearly: one component to a grey or between two colours, or three to RGB.
    Linear(Linear),
    /// One component of up to 8 bits.
    Table(Vec<[u16; 3]>),
    /// Anything else, through the colour space.
    General { cs: Arc<ColorSpace>, lo: Vec<f32>, step: Vec<f32> },
}

/// What the rows of `Converter::row` hold.
#[derive(Clone, Copy, Debug)]
pub enum Format {
    /// One value per pixel, from 0 to `max`.
    One(Linear, f64),
    /// Three values per pixel, from 0 to `max`.
    Three(Linear, f64),
}

pub struct Converter {
    pub packing: Packing,
    kind: Kind,
    /// Ranges of the colour key, one per component.
    pub key: Option<Vec<(u32, u32)>>,
}

const GENERAL_CACHE: usize = 1024;

/// Buffers for the conversion of rows, to be reused.
#[derive(Default)]
pub struct Scratch {
    b8: Vec<u8>,
    pub b16: Vec<u16>,
    pub rgb: Vec<u16>,
    comps: Vec<u32>,
    cache: Vec<(u64, [u16; 3])>,
}

pub fn to16(v: f32) -> u16 {
    // NaN ends up as 0.
    (v.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16
}

fn rgb16(c: [f32; 3]) -> [u16; 3] {
    c.map(to16)
}

impl Converter {
    /// `decode` has two numbers per component, if given and long enough.
    pub fn new(cs: &Arc<ColorSpace>, bpc: u32, decode: Option<&[f64]>, key: Option<&[(u32, u32)]>) -> Converter {
        let nc = cs.ncomp().max(1);
        let packing = Packing { nc, bpc };
        let max = ((1u32 << bpc) - 1) as f32;
        let decode = decode.filter(|d| d.len() >= 2 * nc && d.iter().all(|v| v.is_finite()));
        let range = |i: usize| match decode {
            Some(d) => (d[2 * i] as f32, d[2 * i + 1] as f32),
            None => cs.default_decode(i, bpc),
        };
        let key = key.filter(|k| k.len() >= nc).map(|k| k[..nc].to_vec());
        let inside = |(a, b): (f32, f32)| (0.0..=1.0).contains(&a) && (0.0..=1.0).contains(&b);
        let two = |f: &dyn Fn(f32) -> [f32; 3]| {
            let (a, b) = range(0);
            Linear { lo: f(a).map(|v| v.clamp(0.0, 1.0) as f64), hi: f(b).map(|v| v.clamp(0.0, 1.0) as f64) }
        };
        let kind = match &**cs {
            ColorSpace::Gray if inside(range(0)) => Kind::Linear(two(&|v| [v; 3])),
            ColorSpace::Rgb if (0..3).all(|i| inside(range(i))) => Kind::Linear(Linear {
                lo: std::array::from_fn(|i| range(i).0 as f64),
                hi: std::array::from_fn(|i| range(i).1 as f64),
            }),
            _ if nc == 1 && bpc == 1 => Kind::Linear(two(&|v| cs.to_rgb(&[v]))),
            _ if nc == 1 && bpc <= 8 => {
                let (a, b) = range(0);
                Kind::Table((0..1u32 << bpc).map(|v| rgb16(cs.to_rgb(&[a + v as f32 * (b - a) / max]))).collect())
            }
            _ => Kind::General {
                cs: cs.clone(),
                lo: (0..nc).map(|i| range(i).0).collect(),
                step: (0..nc).map(|i| (range(i).1 - range(i).0) / max).collect(),
            },
        };
        Converter { packing, kind, key }
    }

    /// For a stencil: one bit, whose values come out as they are.
    pub fn bits() -> Converter {
        Converter {
            packing: Packing { nc: 1, bpc: 1 },
            kind: Kind::Linear(Linear { lo: [0.0; 3], hi: [1.0; 3] }),
            key: None,
        }
    }

    pub fn format(&self) -> Format {
        let unit = Linear { lo: [0.0; 3], hi: [1.0; 3] };
        match &self.kind {
            Kind::Linear(l) if self.packing.nc == 1 => Format::One(*l, self.linear_max()),
            Kind::Linear(l) => Format::Three(*l, self.linear_max()),
            _ => Format::Three(unit, 65535.0),
        }
    }

    /// Whether `row` gives bytes, one for each value of a sample as it is written: values that map
    /// linearly, of eight bits at the most.
    pub fn narrow(&self) -> bool {
        matches!(self.kind, Kind::Linear(_)) && self.packing.bpc <= 8
    }

    fn linear_max(&self) -> f64 {
        match self.packing.bpc {
            16 => 65535.0,
            8 => 255.0,
            b => ((1u32 << b) - 1) as f64,
        }
    }

    /// Columns `xa..xb` of a row, in the form that `format` says. Eight-bit rows are not even copied.
    pub fn row<'a>(&self, raw: &'a [u8], xa: usize, xb: usize, s: &'a mut Scratch) -> Row<'a> {
        let Packing { nc, bpc } = self.packing;
        match &self.kind {
            Kind::Linear(_) if bpc == 8 => Row::U8(&raw[xa * nc..xb * nc]),
            Kind::Linear(_) if bpc == 16 => {
                s.b16.clear();
                s.b16.extend(raw[xa * nc * 2..xb * nc * 2].as_chunks::<2>().0.iter().map(|b| u16::from_be_bytes(*b)));
                Row::U16(&s.b16)
            }
            Kind::Linear(_) => {
                unpack8(raw, bpc, xa * nc, xb * nc, &mut s.b8);
                Row::U8(&s.b8)
            }
            Kind::Table(t) => {
                s.b16.clear();
                if bpc == 8 {
                    s.b16.extend(raw[xa..xb].iter().flat_map(|&v| t[v as usize]));
                } else {
                    unpack8(raw, bpc, xa, xb, &mut s.b8);
                    s.b16.extend(s.b8.iter().flat_map(|&v| t[v as usize]));
                }
                Row::U16(&s.b16)
            }
            Kind::General { cs, lo, step } => {
                self.general(cs, lo, step, raw, xa, xb, s);
                Row::U16(&s.b16)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn general(&self, cs: &ColorSpace, lo: &[f32], step: &[f32], raw: &[u8], xa: usize, xb: usize, s: &mut Scratch) {
        let Packing { nc, bpc } = self.packing;
        unpack32(raw, bpc, xa * nc, xb * nc, &mut s.comps);
        s.cache.resize(GENERAL_CACHE, (u64::MAX, [0; 3]));
        // An all-ones pixel looks like an empty entry, and is just worked out each time.
        let cacheable = nc as u32 * bpc <= 64;
        s.b16.clear();
        s.b16.reserve((xb - xa) * 3);
        let mut c = [0.0f32; MAX_ARITY];
        let used = nc.min(MAX_ARITY);
        for px in s.comps.chunks_exact(nc) {
            let mut k = u64::MAX;
            let mut slot = 0;
            if cacheable {
                k = px.iter().fold(0u64, |k, &v| k << (bpc & 63) | v as u64);
                slot = (k.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize;
                if k != u64::MAX && s.cache[slot].0 == k {
                    s.b16.extend_from_slice(&s.cache[slot].1);
                    continue;
                }
            }
            for i in 0..used {
                c[i] = lo[i] + px[i] as f32 * step[i];
            }
            let v = rgb16(cs.to_rgb(&c[..used]));
            if cacheable {
                s.cache[slot] = (k, v);
            }
            s.b16.extend_from_slice(&v);
        }
    }

    /// Device RGB of columns `xa..xb` in 16 bits, whatever the format, appended to `out`.
    pub fn rgb(&self, raw: &[u8], xa: usize, xb: usize, s: &mut Scratch, out: &mut Vec<u16>) {
        let max = self.linear_max();
        let Kind::Linear(l) = &self.kind else {
            if let Row::U16(r) = self.row(raw, xa, xb, s) {
                out.extend_from_slice(r);
            }
            return;
        };
        let scale: [(f64, f64); 3] =
            std::array::from_fn(|c| (l.lo[c] * 65535.0 + 0.5, (l.hi[c] - l.lo[c]) * 65535.0 / max));
        let one = self.packing.nc == 1;
        match self.row(raw, xa, xb, s) {
            Row::U8(r) => {
                let t: [[u16; 256]; 3] =
                    std::array::from_fn(|c| std::array::from_fn(|v| (scale[c].0 + scale[c].1 * v as f64) as u16));
                if one {
                    out.extend(r.iter().flat_map(|&v| [t[0][v as usize], t[1][v as usize], t[2][v as usize]]));
                } else {
                    out.extend(
                        r.as_chunks::<3>()
                            .0
                            .iter()
                            .flat_map(|p| [t[0][p[0] as usize], t[1][p[1] as usize], t[2][p[2] as usize]]),
                    );
                }
            }
            Row::U16(r) => {
                let f = |c: usize, v: u16| (scale[c].0 + scale[c].1 * v as f64) as u16;
                if one {
                    out.extend(r.iter().flat_map(|&v| [f(0, v), f(1, v), f(2, v)]));
                } else {
                    out.extend(r.as_chunks::<3>().0.iter().flat_map(|p| [f(0, p[0]), f(1, p[1]), f(2, p[2])]));
                }
            }
        }
    }

    /// Opacity by the colour key of columns `xa..xb`, appended to `out`: none where every component is
    /// within its range.
    pub fn key_row(&self, raw: &[u8], xa: usize, xb: usize, s: &mut Scratch, out: &mut Vec<u16>) {
        let Packing { nc, bpc } = self.packing;
        let Some(key) = &self.key else {
            out.resize(out.len() + xb - xa, 65535);
            return;
        };
        unpack32(raw, bpc, xa * nc, xb * nc, &mut s.comps);
        out.extend(s.comps.chunks_exact(nc).map(|px| {
            let hit = px.iter().zip(key).all(|(&v, &(a, b))| a <= v && v <= b);
            if hit { 0 } else { 65535 }
        }));
    }
}

/// How colour and opacity go together.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Blend {
    Straight,
    /// The colour comes multiplied by its opacity.
    Done,
    /// The colour was blended with this one beforehand: `c' = m + a (c - m)`.
    Matte([f32; 3]),
}

impl Blend {
    /// The colour times its opacity.
    #[inline(always)]
    pub fn premultiply(&self, c: [u16; 3], a: u16) -> [u16; 3] {
        match self {
            Blend::Straight => c.map(|c| ((c as u32 * a as u32 + 32767) / 65535) as u16),
            Blend::Done => c.map(|c| c.min(a)),
            Blend::Matte(m) => {
                let rest = (65535 - a) as f32;
                std::array::from_fn(|i| (c[i] as f32 - m[i] * rest + 0.5).clamp(0.0, a as f32) as u16)
            }
        }
    }
}

/// Values of samples `a..b` of a row of 1, 2 or 4 bits, one per byte.
fn unpack8(raw: &[u8], bpc: u32, a: usize, b: usize, out: &mut Vec<u8>) {
    let per = 8 / bpc as usize;
    let (first, last) = (a / per, b.div_ceil(per));
    out.clear();
    out.reserve((last - first) * per);
    let raw = &raw[first..last];
    match bpc {
        1 => out.extend(raw.iter().flat_map(|&v| BITS[v as usize])),
        2 => out.extend(raw.iter().flat_map(|&v| [v >> 6, v >> 4 & 3, v >> 2 & 3, v & 3])),
        _ => out.extend(raw.iter().flat_map(|&v| [v >> 4, v & 15])),
    }
    out.truncate(b - first * per);
    out.drain(..a - first * per);
}

static BITS: [[u8; 8]; 256] = {
    let mut t = [[0u8; 8]; 256];
    let mut i = 0;
    while i < 256 {
        let mut b = 0;
        while b < 8 {
            t[i][b] = (i >> (7 - b) & 1) as u8;
            b += 1;
        }
        i += 1;
    }
    t
};

/// Values of components `a..b` of a row.
fn unpack32(raw: &[u8], bpc: u32, a: usize, b: usize, out: &mut Vec<u32>) {
    out.clear();
    match bpc {
        8 => out.extend(raw[a..b].iter().map(|&v| v as u32)),
        16 => out.extend(raw[2 * a..2 * b].as_chunks::<2>().0.iter().map(|v| u16::from_be_bytes(*v) as u32)),
        _ => {
            let per = 8 / bpc as usize;
            let mask = (1u32 << bpc) - 1;
            out.extend((a..b).map(|i| raw[i / per] as u32 >> (8 - bpc as usize * (i % per + 1)) & mask));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacking() {
        let raw = [0b1011_0001, 0xa5, 0x3c];
        let mut s8 = Vec::new();
        let mut s32 = Vec::new();
        for bpc in [1u32, 2, 4] {
            let n = 24 / bpc as usize;
            for a in 0..n {
                for b in a..=n {
                    unpack8(&raw, bpc, a, b, &mut s8);
                    unpack32(&raw, bpc, a, b, &mut s32);
                    assert_eq!(s8.len(), b - a);
                    for (k, i) in (a..b).enumerate() {
                        let word = u32::from_be_bytes([0, raw[0], raw[1], raw[2]]);
                        let want = word >> (24 - bpc as usize * (i + 1)) & ((1 << bpc) - 1);
                        assert_eq!((s8[k] as u32, s32[k]), (want, want));
                    }
                }
            }
        }
        unpack32(&[0x12, 0x34, 0xff, 0xfe], 16, 1, 2, &mut s32);
        assert_eq!(s32, [0xfffe]);
    }

    #[test]
    fn matte_undoes_blending() {
        let (c, m, a) = (0.8f32, 0.3f32, 0.4f32);
        let mixed = m + a * (c - m);
        let got = Blend::Matte([m; 3]).premultiply([to16(mixed); 3], to16(a));
        assert!((got[0] as f32 / 65535.0 - c * a).abs() < 1e-4);
        assert_eq!(Blend::Matte([m; 3]).premultiply([to16(m); 3], 0), [0; 3]);
        assert_eq!(Blend::Matte([m; 3]).premultiply([12345; 3], 65535), [12345; 3]);
        assert_eq!(Blend::Straight.premultiply([65535, 0, 30000], 65535), [65535, 0, 30000]);
        assert_eq!(Blend::Done.premultiply([65535, 0, 30000], 40000), [40000, 0, 30000]);
    }
}
