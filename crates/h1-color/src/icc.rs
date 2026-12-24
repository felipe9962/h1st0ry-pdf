//! ICC profiles of the simple kind: three primaries and a tone curve for each (monitors, working
//! spaces), or one curve for a grey. The profiles that carry tables for the whole conversion are
//! left to the alternative space of the PDF.

/// Samples kept of each tone curve.
pub const SAMPLES: usize = 4096;
/// The longest curve a profile may bring.
const MAX_CURVE: usize = 1 << 16;

/// The white of the profile connection space.
pub const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

/// What a profile of this kind says.
#[derive(Debug, Clone, PartialEq)]
pub enum Profile {
    /// The curves of red, green and blue, and the XYZ (under D50) of each primary:
    /// `[XR YR ZR XG YG ZG XB YB ZB]`.
    Rgb { tone: [Vec<f32>; 3], primaries: [f64; 9] },
    /// The curve from the component to the luminance, white being 1.
    Gray { tone: Vec<f32> },
}

fn u32_at(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn u16_at(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

/// A signed number with sixteen bits of fraction.
fn fixed_at(d: &[u8], at: usize) -> Option<f64> {
    Some(u32_at(d, at)? as i32 as f64 / 65536.0)
}

/// The bytes of a tag.
fn tag<'a>(d: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    let count = u32_at(d, 128)? as usize;
    (0..count.min(1024)).find_map(|i| {
        let at = 132 + 12 * i;
        if d.get(at..at + 4)? != name {
            return None;
        }
        let (from, len) = (u32_at(d, at + 4)? as usize, u32_at(d, at + 8)? as usize);
        d.get(from..from.checked_add(len)?)
    })
}

fn xyz(d: &[u8], name: &[u8; 4]) -> Option<[f64; 3]> {
    let t = tag(d, name)?;
    if t.get(..4)? != b"XYZ " {
        return None;
    }
    let v = [fixed_at(t, 8)?, fixed_at(t, 12)?, fixed_at(t, 16)?];
    v.iter().all(|x| x.is_finite()).then_some(v)
}

/// A tone curve, sampled: from the component, 0 to 1, to its linear value.
fn curve(d: &[u8], name: &[u8; 4]) -> Option<Vec<f32>> {
    let t = tag(d, name)?;
    let sample = |f: &dyn Fn(f64) -> f64| -> Vec<f32> {
        (0..SAMPLES)
            .map(|i| {
                let v = f(i as f64 / (SAMPLES - 1) as f64);
                if v.is_finite() { v.clamp(0.0, 1.0) as f32 } else { 0.0 }
            })
            .collect()
    };
    match t.get(..4)? {
        b"curv" => {
            let n = u32_at(t, 8)? as usize;
            match n {
                0 => Some(sample(&|x| x)),
                1 => {
                    let g = u16_at(t, 12)? as f64 / 256.0;
                    (g > 0.0).then(|| sample(&|x| x.powf(g)))
                }
                _ if n <= MAX_CURVE => {
                    let table: Vec<f64> = (0..n).map(|i| u16_at(t, 12 + 2 * i).map(|v| v as f64 / 65535.0)).collect::<Option<_>>()?;
                    Some(sample(&|x| {
                        let p = x * (n - 1) as f64;
                        let i = (p as usize).min(n - 2);
                        table[i] + (table[i + 1] - table[i]) * (p - i as f64)
                    }))
                }
                _ => None,
            }
        }
        b"para" => {
            let kind = u16_at(t, 8)?;
            let count = match kind {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return None,
            };
            let p: Vec<f64> = (0..count).map(|i| fixed_at(t, 12 + 4 * i)).collect::<Option<_>>()?;
            let (g, a, b) = (p[0], p.get(1).copied().unwrap_or(1.0), p.get(2).copied().unwrap_or(0.0));
            let power = move |x: f64| (a * x + b).max(0.0).powf(g);
            Some(match kind {
                0 => sample(&|x| x.powf(g)),
                1 => sample(&|x| if a != 0.0 && x >= -b / a { power(x) } else { 0.0 }),
                2 => sample(&|x| if a != 0.0 && x >= -b / a { power(x) + p[3] } else { p[3] }),
                3 => sample(&|x| if x >= p[4] { power(x) } else { p[3] * x }),
                _ => sample(&|x| if x >= p[4] { power(x) + p[5] } else { p[3] * x + p[6] }),
            })
        }
        _ => None,
    }
}

impl Profile {
    /// Reads a profile of `n` components; `None` for any this module does not take.
    pub fn parse(d: &[u8], n: usize) -> Option<Profile> {
        if d.get(36..40)? != b"acsp" {
            return None;
        }
        let (space, pcs) = (d.get(16..20)?, d.get(20..24)?);
        // A table for the whole conversion has the say over the primaries, and is not read here.
        if tag(d, b"A2B0").is_some() || tag(d, b"A2B1").is_some() {
            return None;
        }
        match (n, space) {
            (3, b"RGB ") if pcs == b"XYZ " => {
                let (r, g, b) = (xyz(d, b"rXYZ")?, xyz(d, b"gXYZ")?, xyz(d, b"bXYZ")?);
                let tone = [curve(d, b"rTRC")?, curve(d, b"gTRC")?, curve(d, b"bTRC")?];
                Some(Profile::Rgb { tone, primaries: [r[0], r[1], r[2], g[0], g[1], g[2], b[0], b[1], b[2]] })
            }
            (1, b"GRAY") => {
                let mut tone = curve(d, b"kTRC")?;
                if pcs == b"Lab " {
                    // The curve gives the lightness, and the luminance comes from that.
                    for v in &mut tone {
                        let f = (*v as f64 * 100.0 + 16.0) / 116.0;
                        let y = if f > 6.0 / 29.0 { f * f * f } else { 3.0 * (6.0f64 / 29.0).powi(2) * (f - 4.0 / 29.0) };
                        *v = y.clamp(0.0, 1.0) as f32;
                    }
                } else if pcs != b"XYZ " {
                    return None;
                }
                Some(Profile::Gray { tone })
            }
            _ => None,
        }
    }
}

/// The value of a sampled curve at `x`, 0 to 1.
#[inline]
pub fn at(tone: &[f32], x: f32) -> f32 {
    // What is not a number counts as nothing.
    let x = if x > 0.0 { x.min(1.0) } else { 0.0 };
    let p = x * (tone.len() - 1) as f32;
    let i = (p as usize).min(tone.len() - 2);
    tone[i] + (tone[i + 1] - tone[i]) * (p - i as f32)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn fixed(v: f64) -> [u8; 4] {
        ((v * 65536.0).round() as i32).to_be_bytes()
    }

    pub fn xyz_tag(v: [f64; 3]) -> Vec<u8> {
        let mut t = b"XYZ \0\0\0\0".to_vec();
        v.iter().for_each(|x| t.extend(fixed(*x)));
        t
    }

    pub fn gamma_tag(g: f64) -> Vec<u8> {
        let mut t = b"curv\0\0\0\0\0\0\0\x01".to_vec();
        t.extend(((g * 256.0).round() as u16).to_be_bytes());
        t
    }

    pub fn table_tag(values: &[u16]) -> Vec<u8> {
        let mut t = b"curv\0\0\0\0".to_vec();
        t.extend((values.len() as u32).to_be_bytes());
        values.iter().for_each(|v| t.extend(v.to_be_bytes()));
        t
    }

    pub fn para_tag(kind: u16, p: &[f64]) -> Vec<u8> {
        let mut t = b"para\0\0\0\0".to_vec();
        t.extend(kind.to_be_bytes());
        t.extend([0, 0]);
        p.iter().for_each(|x| t.extend(fixed(*x)));
        t
    }

    /// A profile with these tags.
    pub fn profile(space: &[u8; 4], pcs: &[u8; 4], tags: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut d = vec![0u8; 128];
        d[12..16].copy_from_slice(b"mntr");
        d[16..20].copy_from_slice(space);
        d[20..24].copy_from_slice(pcs);
        d[36..40].copy_from_slice(b"acsp");
        d.extend((tags.len() as u32).to_be_bytes());
        let mut at = 132 + 12 * tags.len();
        for (name, body) in tags {
            d.extend(*name);
            d.extend((at as u32).to_be_bytes());
            d.extend((body.len() as u32).to_be_bytes());
            at += body.len();
        }
        tags.iter().for_each(|(_, body)| d.extend(body));
        let n = d.len() as u32;
        d[..4].copy_from_slice(&n.to_be_bytes());
        d
    }

    /// The primaries of sRGB under D50, as its profiles have them.
    pub const SRGB: [[f64; 3]; 3] = [[0.4361, 0.2225, 0.0139], [0.3851, 0.7169, 0.0971], [0.1431, 0.0606, 0.7141]];

    pub fn rgb_profile(primaries: [[f64; 3]; 3], curve: Vec<u8>) -> Vec<u8> {
        profile(
            b"RGB ",
            b"XYZ ",
            &[
                (b"rXYZ", xyz_tag(primaries[0])),
                (b"gXYZ", xyz_tag(primaries[1])),
                (b"bXYZ", xyz_tag(primaries[2])),
                (b"rTRC", curve.clone()),
                (b"gTRC", curve.clone()),
                (b"bTRC", curve),
            ],
        )
    }

    #[test]
    fn curves() {
        let tone = |t: Vec<u8>| curve(&profile(b"GRAY", b"XYZ ", &[(b"kTRC", t)]), b"kTRC").unwrap();
        let near = |a: f32, b: f64| (a as f64 - b).abs() < 2e-4;
        let g = tone(gamma_tag(1.8));
        assert!(near(at(&g, 0.5), 0.5f64.powf(1.8)) && at(&g, 0.0) == 0.0 && at(&g, 1.0) == 1.0);
        let identity = tone(table_tag(&[]));
        assert!(near(at(&identity, 0.3), 0.3));
        let t = tone(table_tag(&[0, 6553, 65535]));
        assert!(near(at(&t, 0.25), 0.05) && near(at(&t, 0.75), 0.55));
        // The curve of sRGB, as its newer profiles write it.
        let s = tone(para_tag(3, &[2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045]));
        assert!(near(at(&s, 0.5), 0.21404) && near(at(&s, 0.02), 0.02 / 12.92));
        let p = tone(para_tag(4, &[2.0, 1.0, 0.0, 0.5, 0.5, 0.1, 0.05]));
        assert!(near(at(&p, 0.2), 0.15) && near(at(&p, 0.8), 0.74));
        assert!(near(at(&tone(para_tag(0, &[2.0])), 0.5), 0.25));
        // Out of range, and what is not a number.
        assert_eq!((at(&g, -3.0), at(&g, 7.0), at(&g, f32::NAN)), (0.0, 1.0, 0.0));
    }

    #[test]
    fn profiles() {
        let rgb = rgb_profile(SRGB, gamma_tag(2.2));
        let Some(Profile::Rgb { tone, primaries }) = Profile::parse(&rgb, 3) else { panic!("not read") };
        assert!((primaries[3] - 0.3851).abs() < 1e-4 && (primaries[8] - 0.7141).abs() < 1e-4);
        assert!(tone.iter().all(|t| t.len() == SAMPLES));
        // The number of components has to be the one of the profile.
        assert_eq!(Profile::parse(&rgb, 1), None);
        assert_eq!(Profile::parse(&rgb, 4), None);
        let gray = profile(b"GRAY", b"XYZ ", &[(b"kTRC", gamma_tag(1.8))]);
        assert!(matches!(Profile::parse(&gray, 1), Some(Profile::Gray { .. })));
        assert_eq!(Profile::parse(&gray, 3), None);
        // With lightness for a connection space, half the way is not half the light.
        let lab = profile(b"GRAY", b"Lab ", &[(b"kTRC", table_tag(&[]))]);
        let Some(Profile::Gray { tone }) = Profile::parse(&lab, 1) else { panic!("not read") };
        assert!((at(&tone, 0.5) - 0.18419).abs() < 2e-4, "{}", at(&tone, 0.5));
        // One with a table for the whole conversion is not for this module.
        let mut tags = vec![(b"A2B0", vec![0u8; 8])];
        tags.push((b"kTRC", gamma_tag(1.8)));
        assert_eq!(Profile::parse(&profile(b"GRAY", b"XYZ ", &tags), 1), None);
    }

    #[test]
    fn damaged_profiles() {
        let good = rgb_profile(SRGB, table_tag(&[0, 100, 5000, 65535]));
        assert!(Profile::parse(&good, 3).is_some());
        // Cut anywhere, with any byte changed: never a panic.
        for n in 0..good.len() {
            let _ = Profile::parse(&good[..n], 3);
            for v in [0u8, 0x7f, 0xff] {
                let mut d = good.clone();
                d[n] = v;
                let _ = Profile::parse(&d, 3);
                let _ = Profile::parse(&d, 1);
            }
        }
        assert_eq!(Profile::parse(b"", 3), None);
        // A curve of no entries at all but a count of millions.
        let mut huge = b"curv\0\0\0\0".to_vec();
        huge.extend(u32::MAX.to_be_bytes());
        assert_eq!(Profile::parse(&profile(b"GRAY", b"XYZ ", &[(b"kTRC", huge)]), 1), None);
        assert_eq!(Profile::parse(&profile(b"GRAY", b"XYZ ", &[(b"kTRC", gamma_tag(0.0))]), 1), None);
    }
}
