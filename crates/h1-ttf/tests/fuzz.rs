//! Deterministic mutation-fuzz test asserting no panics, overflows, OOM,
//! or non-termination across 25,000 mutated font inputs.

use h1_ttf::{Font, OutlineSink};

struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next_u64() as usize) % bound
    }
}

struct CheckingSink {
    ops: usize,
}

impl OutlineSink for CheckingSink {
    fn move_to(&mut self, x: f32, y: f32) {
        assert!(x.is_finite() && y.is_finite());
        self.ops += 1;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        assert!(x.is_finite() && y.is_finite());
        self.ops += 1;
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        assert!(cx.is_finite() && cy.is_finite() && x.is_finite() && y.is_finite());
        self.ops += 1;
    }

    fn close(&mut self) {
        self.ops += 1;
    }
}

fn mutate(rng: &mut XorShift64, buf: &mut Vec<u8>) {
    let mutations = 1 + rng.next_usize(6);
    for _ in 0..mutations {
        match rng.next_usize(8) {
            0 => {
                // Single byte overwrite
                if !buf.is_empty() {
                    let i = rng.next_usize(buf.len());
                    buf[i] = rng.next_u64() as u8;
                }
            }
            1 => {
                // Bit flip
                if !buf.is_empty() {
                    let i = rng.next_usize(buf.len());
                    buf[i] ^= 1u8 << (rng.next_usize(8));
                }
            }
            2 => {
                // Interesting u16 boundary overwrite
                if buf.len() >= 2 {
                    const VALS: [u16; 8] = [0, 1, 2, 0x7FFF, 0x8000, 0xFFFE, 0xFFFF, 258];
                    let i = rng.next_usize(buf.len() - 1);
                    let v = VALS[rng.next_usize(VALS.len())];
                    buf[i..i + 2].copy_from_slice(&v.to_be_bytes());
                }
            }
            3 => {
                // Interesting u32 boundary overwrite
                if buf.len() >= 4 {
                    const VALS: [u32; 7] = [
                        0,
                        1,
                        12,
                        0x0001_0000,
                        0x7FFF_FFFF,
                        0x8000_0000,
                        0xFFFF_FFFF,
                    ];
                    let i = rng.next_usize(buf.len() - 3);
                    let v = VALS[rng.next_usize(VALS.len())];
                    buf[i..i + 4].copy_from_slice(&v.to_be_bytes());
                }
            }
            4 => {
                // Truncate
                if !buf.is_empty() {
                    let new_len = rng.next_usize(buf.len());
                    buf.truncate(new_len);
                }
            }
            5 => {
                // Delete small slice
                if buf.len() >= 2 {
                    let start = rng.next_usize(buf.len());
                    let max_del = (buf.len() - start).min(64);
                    let del = 1 + rng.next_usize(max_del);
                    buf.drain(start..start + del);
                }
            }
            6 => {
                // Insert / duplicate small chunk (capped to keep buffers compact)
                if !buf.is_empty() && buf.len() < 16_384 {
                    let src = rng.next_usize(buf.len());
                    let len = (1 + rng.next_usize(32)).min(buf.len() - src);
                    let chunk = buf[src..src + len].to_vec();
                    let dst = rng.next_usize(buf.len() + 1);
                    buf.splice(dst..dst, chunk);
                }
            }
            _ => {
                // Overwrite signature with ttcf/OTTO/true/0x00010000
                if buf.len() >= 4 {
                    const SIGS: [[u8; 4]; 4] = [
                        [0x00, 0x01, 0x00, 0x00],
                        *b"true",
                        *b"OTTO",
                        *b"ttcf",
                    ];
                    buf[0..4].copy_from_slice(&SIGS[rng.next_usize(SIGS.len())]);
                }
            }
        }
    }
}

fn exercise_font(font: &Font<'_>, rng: &mut XorShift64) {
    assert_ne!(font.units_per_em(), 0);
    let ng = font.num_glyphs();
    let _ = font.has_glyf();
    let _ = font.ascender();
    let _ = font.descender();
    let _ = font.table(b"CFF ");
    let _ = font.table(b"glyf");
    let subtables = font.cmap_subtables();

    let gids = [
        0u16,
        1,
        2,
        ng.saturating_sub(1),
        ng,
        u16::MAX,
        rng.next_u64() as u16,
    ];
    for gid in gids {
        let mut sink = CheckingSink { ops: 0 };
        let _ = font.outline(gid, &mut sink);
        let _ = font.advance_width(gid);
        let _ = font.left_side_bearing(gid);
        let _ = font.glyph_bbox(gid);
        if let Some(name) = font.glyph_name(gid) {
            let _ = font.glyph_by_name(&name);
        }
    }

    let codes = [0u32, 0x20, 0x41, 0x8140, 0xFFFF, 0x10300, 0x1F600, u32::MAX];
    for cp in codes {
        let _ = font.glyph_for_unicode(cp);
    }
    let _ = font.glyph_for_mac_roman(b'A');
    let _ = font.glyph_for_mac_roman(0xFF);
    let _ = font.glyph_for_symbol(0x41);
    let _ = font.glyph_for_symbol(0x00);
    let _ = font.glyph_by_name("A");
    let _ = font.glyph_by_name(".notdef");

    if let Some(&(pid, eid, _)) = subtables.first() {
        let _ = font.glyph_index(pid, eid, 0x41);
        let _ = font.glyph_index(pid, eid, 0xFFFF);
        let _ = font.glyph_index(pid, eid, 0x1F600);
    }
}

fn make_seed_ttc(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"ttcf");
    out.extend_from_slice(&2u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&2u32.to_be_bytes());
    let off_a = 20u32;
    let off_b = off_a + a.len() as u32;
    out.extend_from_slice(&off_a.to_be_bytes());
    out.extend_from_slice(&off_b.to_be_bytes());
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    out
}

#[test]
fn deterministic_mutation_fuzz_25000() {
    const ITERATIONS: usize = 25_000;

    let dj: &[u8] = include_bytes!("data/dejavu_sans_sub.ttf");
    let noto: &[u8] = include_bytes!("data/noto_sans_sub.ttf");
    let lib: &[u8] = include_bytes!("data/liberation_serif_sub.ttf");
    let xform: &[u8] = include_bytes!("data/dejavu_mono_xform.ttf");
    let ttc = make_seed_ttc(dj, noto);
    let mut otto = xform.to_vec();
    otto[0..4].copy_from_slice(b"OTTO");

    let seeds: [&[u8]; 6] = [dj, noto, lib, xform, &ttc, &otto];

    let mut rng = XorShift64::new(0x5EED_CAFE_BEEF_1234);
    let mut parsed_ok = 0usize;

    for iter in 0..ITERATIONS {
        let mut buf = if iter % 20 == 0 {
            // Pure random bytes (0..512 bytes)
            let len = rng.next_usize(512);
            (0..len).map(|_| rng.next_u64() as u8).collect::<Vec<u8>>()
        } else {
            let base = seeds[rng.next_usize(seeds.len())];
            let mut v = base.to_vec();
            mutate(&mut rng, &mut v);
            v
        };

        // Test face 0 and occasionally non-zero indices
        if let Ok(font) = Font::parse(&buf, 0) {
            parsed_ok += 1;
            exercise_font(&font, &mut rng);
        }
        if iter % 8 == 0 {
            let idx = if iter % 16 == 0 { 1 } else { u32::MAX };
            if let Ok(font) = Font::parse(&buf, idx) {
                exercise_font(&font, &mut rng);
            }
        }
        // Keep compiler from optimizing away buffer mutations
        buf.clear();
    }

    // Ensure a meaningful fraction of mutated inputs actually passed parse and exercised deep paths
    assert!(
        parsed_ok > ITERATIONS / 4,
        "expected many mutated fonts to pass parse, got {parsed_ok}"
    );
}
