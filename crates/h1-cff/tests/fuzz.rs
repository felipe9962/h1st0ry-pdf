//! Deterministic mutation-fuzzing tests for both CFF and Type 1 parsers and outline interpreters.
//!
//! Runs >= 20,000 mutated CFF fonts and >= 20,000 mutated Type 1 fonts (outlining several glyphs
//! per parsed font) using a fixed-seed xorshift64 PRNG, asserting no panics, no non-finite output,
//! balanced contours, and bounded termination.

use std::path::Path;

use h1_cff::{CffFont, OutlineSink, Type1Font};

const CFF_FUZZ_ITERS: usize = 20_000;
const TYPE1_FUZZ_ITERS: usize = 20_000;

struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[inline]
    fn next_usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }
}

#[derive(Default)]
struct CheckingSink {
    open: bool,
    ops: usize,
}

impl OutlineSink for CheckingSink {
    fn move_to(&mut self, x: f32, y: f32) {
        assert!(x.is_finite() && y.is_finite(), "non-finite move_to({x}, {y})");
        assert!(!self.open, "move_to while contour still open");
        self.open = true;
        self.ops += 1;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        assert!(x.is_finite() && y.is_finite(), "non-finite line_to({x}, {y})");
        assert!(self.open, "line_to without open contour");
        self.ops += 1;
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        assert!(
            x1.is_finite()
                && y1.is_finite()
                && x2.is_finite()
                && y2.is_finite()
                && x.is_finite()
                && y.is_finite(),
            "non-finite curve_to"
        );
        assert!(self.open, "curve_to without open contour");
        self.ops += 1;
    }

    fn close(&mut self) {
        assert!(self.open, "close without open contour");
        self.open = false;
        self.ops += 1;
    }
}

fn mutate(rng: &mut XorShift64, seed: &[u8], out: &mut Vec<u8>) {
    out.clear();
    if rng.next_usize(20) == 0 {
        // Purely random short buffer (0..256 bytes)
        let len = rng.next_usize(256);
        out.resize(len, 0);
        for b in out.iter_mut() {
            *b = rng.next_u64() as u8;
        }
        return;
    }

    out.extend_from_slice(seed);
    let n_mutations = 1 + rng.next_usize(6);
    for _ in 0..n_mutations {
        if out.is_empty() {
            break;
        }
        match rng.next_usize(8) {
            // Bit flip
            0 => {
                let idx = rng.next_usize(out.len());
                let bit = 1u8 << (rng.next_u64() & 7);
                out[idx] ^= bit;
            }
            // Random byte overwrite
            1 => {
                let idx = rng.next_usize(out.len());
                out[idx] = rng.next_u64() as u8;
            }
            // Interesting boundary byte (0x00, 0x01, 0x0C, 0x13, 0x14, 0x1E, 0x7F, 0x80, 0xFF)
            2 => {
                const INTERESTING: [u8; 10] = [0x00, 0x01, 0x0C, 0x0E, 0x13, 0x14, 0x1E, 0x7F, 0x80, 0xFF];
                let idx = rng.next_usize(out.len());
                out[idx] = INTERESTING[rng.next_usize(INTERESTING.len())];
            }
            // Overwrite 2 or 4 bytes with extreme values (attacks counts/offsets)
            3 => {
                let idx = rng.next_usize(out.len());
                let val: [u8; 4] = match rng.next_usize(4) {
                    0 => [0xFF, 0xFF, 0xFF, 0xFF],
                    1 => [0x00, 0x00, 0x00, 0x00],
                    2 => [0x7F, 0xFF, 0xFF, 0xFF],
                    _ => [0x80, 0x00, 0x00, 0x00],
                };
                let take = (2 + (rng.next_usize(2) * 2)).min(out.len() - idx);
                out[idx..idx + take].copy_from_slice(&val[..take]);
            }
            // Truncate
            4 => {
                let new_len = rng.next_usize(out.len());
                out.truncate(new_len);
            }
            // Delete small slice
            5 => {
                let start = rng.next_usize(out.len());
                let del = (1 + rng.next_usize(16)).min(out.len() - start);
                out.drain(start..start + del);
            }
            // Insert small slice
            6 => {
                if out.len() < 64 * 1024 {
                    let pos = rng.next_usize(out.len() + 1);
                    let ins_len = 1 + rng.next_usize(8);
                    for _ in 0..ins_len {
                        let b = rng.next_u64() as u8;
                        out.insert(pos, b);
                    }
                }
            }
            // Corrupt header / early region specifically
            _ => {
                let idx = rng.next_usize(out.len().min(64));
                out[idx] = rng.next_u64() as u8;
            }
        }
    }
}

fn data_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(name)
}

#[test]
fn fuzz_cff_20k_mutations() {
    let seed1 = std::fs::read(data_path("source_sans_subset.cff")).expect("seed1");
    let seed2 = std::fs::read(data_path("source_han_sans_cid_subset.cff")).expect("seed2");
    let seeds: [&[u8]; 2] = [&seed1, &seed2];

    let mut rng = XorShift64::new(0xC0FF_EE01_2345_6789);
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut parsed_ok = 0usize;
    let mut glyphs_outlined = 0usize;

    for iter in 0..CFF_FUZZ_ITERS {
        let seed = seeds[iter % seeds.len()];
        mutate(&mut rng, seed, &mut buf);

        if let Ok(font) = CffFont::parse(&buf) {
            parsed_ok += 1;
            let n = font.num_glyphs();
            let _ = font.is_cid_keyed();
            let _ = font.font_matrix();
            let _ = font.glyph_by_code((rng.next_u64() & 0xFF) as u8);
            let _ = font.glyph_by_name("A");
            let _ = font.glyph_by_cid((rng.next_u64() & 0xFFFF) as u32);

            if n > 0 {
                // Outline up to 5 glyphs (including gid 0, last gid, and random gids)
                let picks = [
                    0,
                    n - 1,
                    (rng.next_u64() as u32) % n,
                    (rng.next_u64() as u32) % n,
                    (rng.next_u64() as u32) % n,
                ];
                for gid in picks {
                    let _ = font.font_matrix_for_glyph(gid);
                    let _ = font.glyph_name(gid);
                    let _ = font.cid_of_glyph(gid);
                    let mut sink = CheckingSink::default();
                    let _ = font.outline(gid, &mut sink);
                    assert!(!sink.open, "CFF fuzz iter {iter} gid {gid}: contour left open");
                    glyphs_outlined += 1;
                }
            }
            // Also probe out-of-range gid
            let _ = font.outline(n.saturating_add(5), &mut CheckingSink::default());
        }
    }

    assert!(parsed_ok > 1000, "expected many mutated CFF fonts to parse");
    assert!(glyphs_outlined > 5000);
}

#[test]
fn fuzz_type1_20k_mutations() {
    let seed_pfb = std::fs::read(data_path("urw_gothic_subset.pfb")).expect("seed_pfb");
    let seed_pfa = std::fs::read(data_path("urw_symbol_subset.pfa")).expect("seed_pfa");

    // Also build a raw PDF binary stream seed from the PFB
    let mut seed_raw = Vec::new();
    let mut pos = 0usize;
    while pos + 2 <= seed_pfb.len() && seed_pfb[pos] == 0x80 {
        let stype = seed_pfb[pos + 1];
        if stype == 3 {
            break;
        }
        let len = u32::from_le_bytes(seed_pfb[pos + 2..pos + 6].try_into().unwrap()) as usize;
        seed_raw.extend_from_slice(&seed_pfb[pos + 6..pos + 6 + len]);
        pos += 6 + len;
    }
    let seeds: [&[u8]; 3] = [&seed_pfb, &seed_pfa, &seed_raw];

    let mut rng = XorShift64::new(0x71BE_1000_CAFE_BABE);
    let mut buf = Vec::with_capacity(32 * 1024);
    let mut parsed_ok = 0usize;
    let mut glyphs_outlined = 0usize;

    for iter in 0..TYPE1_FUZZ_ITERS {
        let seed = seeds[iter % seeds.len()];
        mutate(&mut rng, seed, &mut buf);

        let l1 = match rng.next_usize(5) {
            0 => None,
            1 => Some(0),
            2 => Some(usize::MAX),
            3 => Some(rng.next_usize(buf.len().saturating_add(16))),
            _ => Some(buf.len() / 8),
        };
        let l2 = match rng.next_usize(5) {
            0 => None,
            1 => Some(0),
            2 => Some(usize::MAX),
            3 => Some(rng.next_usize(buf.len().saturating_add(16))),
            _ => Some(buf.len() / 2),
        };

        if let Ok(font) = Type1Font::parse(&buf, l1, l2) {
            parsed_ok += 1;
            let _ = font.font_matrix();
            let _ = font.encoding_name((rng.next_u64() & 0xFF) as u8);
            let names = font.glyph_names();
            if !names.is_empty() {
                for _ in 0..4 {
                    let name = &names[rng.next_usize(names.len())];
                    assert!(font.has_glyph(name));
                    let mut sink = CheckingSink::default();
                    let _ = font.outline(name, &mut sink);
                    assert!(
                        !sink.open,
                        "Type1 fuzz iter {iter} glyph {name}: contour left open"
                    );
                    glyphs_outlined += 1;
                }
            }
            let _ = font.outline("__missing__", &mut CheckingSink::default());
        }
    }

    assert!(parsed_ok > 1000, "expected many mutated Type 1 fonts to parse");
    assert!(glyphs_outlined > 4000);
}
