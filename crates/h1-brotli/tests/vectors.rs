use h1_brotli::{decode, decode_with_prefix};
use std::path::PathBuf;

/// Deterministic xorshift64 PRNG matching the vector generator.
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_bytes(&mut self, n: usize) -> Vec<u8> {
        let mut out = vec![0u8; n];
        let mut i = 0;
        while i < n {
            let v = self.next_u64();
            for shift in (0..64).step_by(8) {
                if i >= n {
                    break;
                }
                out[i] = ((v >> shift) & 0xff) as u8;
                i += 1;
            }
        }
        out
    }
}

fn gen_english() -> Vec<u8> {
    let sentences: &[&[u8]] = &[
        b"The quick brown fox jumps over the lazy dog in Washington, D.C. and the United Kingdom.\n",
        b"According to the difference between European countries, it is possible to participate in the development of the federal government.\n",
        b"<div class=\"header\"><a href=\"http://www.example.com/index.php\" target=\"_blank\">Privacy Policy</a></div>\n",
        b"<!DOCTYPE html>\n<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><meta charset=\"utf-8\"/><link rel=\"stylesheet\" type=\"text/css\" href=\"/style.css\"/></head><body>\n",
        b"Traditionally, the International Airport and Harvard University have been associated with the programming language and computer science.\n",
        b"HOWEVER, THERE ARE MANY DIFFERENT TYPES OF TELECOMMUNICATIONS, INCLUDING THE OFFICIAL WEBSITE OF THE BOARD OF DIRECTORS.\n",
        b"Shortly afterwards, the general public accepted the possibility of collaborating with indigenous peoples throughout the world.\n",
        b"Information on the proceedings of the Academy of Sciences was published on several occasions during this period.\n",
        "Български и Українська інформація: программа позволяет создавать документы для пользователей.\n".as_bytes(),
        "भारत और हिंदी भाषा में जानकारी उपलब्ध है। यह एक परीक्षण वाक्य है।\n".as_bytes(),
        "Português (do Brasil) & Français: résumé, café, naïve, über, Ångström, \u{00a0}non-breaking space.\n".as_bytes(),
        b"var x = document.getElementById('main'); window.addEventListener('load', function() { return new Date().getTime(); });\n",
    ];
    let mut out = Vec::new();
    let mut rng = XorShift64::new(0x1234_5678_9abc_def0);
    for i in 0..140 {
        let idx = (rng.next_u64() % sentences.len() as u64) as usize;
        out.extend_from_slice(sentences[idx]);
        if i % 7 == 0 {
            let val = rng.next_u64() % 100_000;
            out.extend_from_slice(format!("Section {i}: value = {val}\n").as_bytes());
        }
    }
    out
}

fn gen_source() -> Vec<u8> {
    let funcs: &[&[u8]] = &[
        b"pub fn decode_block(input: &[u8], out: &mut Vec<u8>, limit: usize) -> Result<usize, Error> {\n",
        b"    let mut pos = 0usize;\n    let mut acc: u64 = 0;\n    let mut bits: u32 = 0;\n",
        b"    while pos < input.len() && out.len() < limit {\n",
        b"        let byte = input[pos];\n        pos += 1;\n",
        b"        acc |= (byte as u64) << bits;\n        bits += 8;\n",
        b"        if bits >= 16 {\n            let sym = (acc & 0x1ff) as usize;\n",
        b"            out.push((sym & 0xff) as u8);\n            acc >>= 9;\n            bits -= 9;\n        }\n",
        b"    }\n    Ok(out.len())\n}\n\n",
        b"#[derive(Debug, Clone, Copy, PartialEq, Eq)]\npub enum Status { Done, NeedInput, OutputFull, Corrupt }\n\n",
        b"impl Default for State {\n    fn default() -> Self { Self { ring: [16, 15, 11, 4], idx: 0 } }\n}\n\n",
    ];
    let mut out = Vec::new();
    for r in 0..25 {
        out.extend_from_slice(format!("// Module block {r}\n").as_bytes());
        for f in funcs {
            out.extend_from_slice(f);
        }
    }
    out
}

fn gen_repetitive() -> Vec<u8> {
    let mut out = Vec::new();
    out.resize(out.len() + 8000, b'A');
    for _ in 0..4000 {
        out.extend_from_slice(b"AB");
    }
    for _ in 0..3000 {
        out.extend_from_slice(b"XYZ");
    }
    for _ in 0..2000 {
        out.extend_from_slice(b"01234");
    }
    for _ in 0..1500 {
        out.extend_from_slice(b"abcdefg");
    }
    for _ in 0..1000 {
        out.extend_from_slice(b"hello_brotli!");
    }
    let pat257: Vec<u8> = (0..257).map(|i| ((i * 19 + 7) & 0xff) as u8).collect();
    for _ in 0..40 {
        out.extend_from_slice(&pat257);
    }
    out
}

fn gen_random(n: usize, seed: u64) -> Vec<u8> {
    XorShift64::new(seed).next_bytes(n)
}

fn gen_mixed() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&gen_english()[..4000]);
    for i in 0..2000i32 {
        let v = (((i * 37) % 500) - 250) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&gen_random(2048, 0xdead_beef_cafe_babe));
    for _ in 0..160 {
        out.extend_from_slice(b"repeat_pattern_1234567890");
    }
    out.extend_from_slice(&gen_source()[..4000]);
    let mut rng = XorShift64::new(0x9988_7766_5544_3322);
    for i in 0..1000u32 {
        let v = (i & 0xff) | (((rng.next_u64() & 0x3f) as u32) << 8) | ((i & 0x0f) << 16) | (0x40 << 24);
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn gen_large_2mb() -> Vec<u8> {
    let eng = gen_english();
    let src = gen_source();
    let mix = gen_mixed();
    let target = 2_400_000usize;
    let mut out = Vec::with_capacity(target + 8192);
    let mut rng = XorShift64::new(0x0102_0304_0506_0708);
    let mut chunk_id = 0usize;
    while out.len() < target {
        out.extend_from_slice(format!("=== CHUNK {chunk_id:05} ===\n").as_bytes());
        match chunk_id % 5 {
            0 => {
                let off = (rng.next_u64() % (eng.len() - 2000) as u64) as usize;
                out.extend_from_slice(&eng[off..off + 2000]);
            }
            1 => {
                let off = (rng.next_u64() % (src.len() - 2000) as u64) as usize;
                out.extend_from_slice(&src[off..off + 2000]);
            }
            2 => {
                if out.len() > 1_600_000 {
                    let back = out.len() - 1_550_000;
                    out.extend_from_within(back..back + 4096);
                } else {
                    out.extend_from_slice(&mix[..4096]);
                }
            }
            3 => {
                let base = (chunk_id * 13) & 0xff;
                for k in 0..1024 {
                    out.push(((base + (k & 31)) & 0xff) as u8);
                }
            }
            _ => {
                if out.len() > 2_150_000 {
                    let back = out.len() - 2_100_000;
                    out.extend_from_within(back..back + 8192);
                } else {
                    out.extend_from_slice(&eng[..2048]);
                }
            }
        }
        chunk_id += 1;
    }
    out.truncate(target);
    out
}

fn data_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(name)
}

fn load_vec(name: &str) -> Vec<u8> {
    std::fs::read(data_path(name)).unwrap_or_else(|e| panic!("failed to read {name}: {e}"))
}

#[test]
fn all_reference_vectors_decode_exact() {
    let eng = gen_english();
    let src = gen_source();
    let rep = gen_repetitive();
    let rnd = gen_random(4096, 0xabcd_ef01_2345_6789);
    let mix = gen_mixed();
    let eng2k = eng[..2048].to_vec();
    let large = gen_large_2mb();

    let mut cases: Vec<(String, &[u8])> = Vec::new();
    let named: &[(&str, &[u8])] = &[
        ("empty", &[]),
        ("one", b"X"),
        ("english", &eng),
        ("source", &src),
        ("repetitive", &rep),
        ("mixed", &mix),
    ];
    for &(name, expected) in named {
        for q in [0, 1, 5, 9, 11] {
            cases.push((format!("{name}_q{q}_w22.br"), expected));
        }
        for w in [10, 16, 24] {
            cases.push((format!("{name}_q5_w{w}.br"), expected));
        }
    }
    cases.push(("english_q11_w10.br".into(), &eng));
    cases.push(("english_q11_w24.br".into(), &eng));
    cases.push(("mixed_q11_w10.br".into(), &mix));
    cases.push(("mixed_q11_w24.br".into(), &mix));

    for &(q, w) in &[(0, 22), (1, 16), (5, 10), (5, 22), (9, 24), (11, 22)] {
        cases.push((format!("random4k_q{q}_w{w}.br"), &rnd));
    }

    for &(q, w) in &[(0, 22), (1, 22), (5, 16), (9, 22), (11, 24)] {
        cases.push((format!("large2m_q{q}_w{w}.br"), &large));
    }

    for w in 10..=24 {
        cases.push((format!("eng2k_q5_w{w}.br"), &eng2k));
    }

    assert_eq!(cases.len(), 78);

    for (fname, expected) in cases {
        let compressed = load_vec(&fname);
        let decoded = decode(&compressed, expected.len() + 64);
        assert!(
            decoded.complete,
            "{fname}: expected complete=true, decoded {} of {} bytes",
            decoded.bytes.len(),
            expected.len()
        );
        assert_eq!(
            decoded.bytes.len(),
            expected.len(),
            "{fname}: length mismatch"
        );
        assert_eq!(decoded.bytes, expected, "{fname}: content mismatch");
    }
}

#[test]
fn prefix_dictionary_vectors_decode_exact() {
    let eng = gen_english();
    let src = gen_source();

    let prefix_small = &eng[..512];
    let mut target_small = Vec::new();
    target_small.extend_from_slice(&eng[100..400]);
    target_small.extend_from_slice(b" International Airport ");
    target_small.extend_from_slice(&eng[0..150]);

    let prefix_gt_win = &eng[..4096];
    let mut target_gt_win = Vec::new();
    target_gt_win.extend_from_slice(&prefix_gt_win[..120]);
    target_gt_win.extend_from_slice(b" European countries ");
    target_gt_win.extend_from_slice(&prefix_gt_win[prefix_gt_win.len() - 120..]);
    target_gt_win.extend_from_slice(b" Washington, D.C.!");

    let prefix_long = &src[..2048];
    let mut target_past_win = Vec::new();
    target_past_win.extend_from_slice(&prefix_long[..80]);
    target_past_win.extend_from_slice(&XorShift64::new(0x55aa_55aa_55aa_55aa).next_bytes(1200));
    target_past_win.extend_from_slice(&prefix_long[500..620]);
    target_past_win.extend_from_slice(b" International Airport in the United Kingdom! ");
    target_past_win.extend_from_slice(&prefix_long[prefix_long.len() - 100..]);

    let mut prefix_cross = vec![b'0'; 500];
    prefix_cross.extend_from_slice(b"ABCDEFGH");
    let target_cross = b"IJKLMNOPABCDEFGHIJKLMNOPABCDEFGHIJKLMNOP".to_vec();

    let dict_cases: &[(&str, &[u8], &[u8])] = &[
        ("dict_small_q11_w16.br", prefix_small, &target_small),
        ("dict_small_q1_w16.br", prefix_small, &target_small),
        ("dict_gtwin_q11_w10.br", prefix_gt_win, &target_gt_win),
        ("dict_pastwin_q11_w10.br", prefix_long, &target_past_win),
        ("dict_pastwin_q5_w10.br", prefix_long, &target_past_win),
        ("dict_cross_q11_w10.br", &prefix_cross, &target_cross),
    ];

    for &(fname, prefix, expected) in dict_cases {
        let compressed = load_vec(fname);
        let decoded = decode_with_prefix(&compressed, prefix, expected.len() + 64);
        assert!(decoded.complete, "{fname}: expected complete=true");
        assert_eq!(decoded.bytes, expected, "{fname}: content mismatch");

        // Exact max == expected.len() must still be complete.
        let exact = decode_with_prefix(&compressed, prefix, expected.len());
        assert!(exact.complete, "{fname}: exact max should be complete");
        assert_eq!(exact.bytes, expected);
    }
}

#[test]
fn truncation_every_prefix_is_valid_prefix_and_incomplete() {
    let eng = gen_english();
    let src = gen_source();
    let rep = gen_repetitive();
    let rnd = gen_random(4096, 0xabcd_ef01_2345_6789);
    let mix = gen_mixed();

    let cases: &[(&str, &[u8])] = &[
        ("empty_q5_w22.br", &[]),
        ("one_q11_w22.br", b"X"),
        ("english_q11_w22.br", &eng),
        ("english_q0_w22.br", &eng),
        ("source_q5_w16.br", &src),
        ("repetitive_q11_w22.br", &rep),
        ("random4k_q5_w22.br", &rnd),
        ("mixed_q11_w22.br", &mix),
        ("mixed_q5_w10.br", &mix),
    ];

    for &(fname, expected) in cases {
        let compressed = load_vec(fname);
        for cut in 0..compressed.len() {
            let d = decode(&compressed[..cut], expected.len() + 64);
            assert!(
                !d.complete,
                "{fname} truncated at {cut}/{} returned complete=true",
                compressed.len()
            );
            assert!(
                expected.starts_with(&d.bytes),
                "{fname} truncated at {cut}/{}: {} decoded bytes are not a prefix of expected",
                compressed.len(),
                d.bytes.len()
            );
        }
    }

    // Also test every prefix of a -D dictionary vector.
    let prefix_small = &eng[..512];
    let mut target_small = Vec::new();
    target_small.extend_from_slice(&eng[100..400]);
    target_small.extend_from_slice(b" International Airport ");
    target_small.extend_from_slice(&eng[0..150]);
    let dict_br = load_vec("dict_small_q11_w16.br");
    for cut in 0..dict_br.len() {
        let d = decode_with_prefix(&dict_br[..cut], prefix_small, target_small.len() + 64);
        assert!(!d.complete, "dict_small truncated at {cut} returned complete=true");
        assert!(target_small.starts_with(&d.bytes));
    }
}

#[test]
fn max_output_limit_is_honoured() {
    let eng = gen_english();
    let rep = gen_repetitive();
    let rnd = gen_random(4096, 0xabcd_ef01_2345_6789);
    let mix = gen_mixed();

    let cases: &[(&str, &[u8])] = &[
        ("english_q11_w22.br", &eng),
        ("repetitive_q11_w22.br", &rep),
        ("random4k_q5_w22.br", &rnd),
        ("mixed_q9_w22.br", &mix),
    ];

    for &(fname, expected) in cases {
        let br = load_vec(fname);
        for &cap in &[0usize, 1, 2, 7, 15, 64, 513, 4095, expected.len() - 1] {
            if cap >= expected.len() {
                continue;
            }
            let d = decode(&br, cap);
            assert!(!d.complete, "{fname} with max={cap} should be incomplete");
            assert_eq!(d.bytes.len(), cap, "{fname} with max={cap} length mismatch");
            assert_eq!(d.bytes, &expected[..cap], "{fname} with max={cap} bytes mismatch");
        }
        // Exact length must be complete.
        let exact = decode(&br, expected.len());
        assert!(exact.complete, "{fname} with exact max should be complete");
        assert_eq!(exact.bytes, expected);
    }

    // Prefix dictionary vector with max cuts inside prefix copy, rollover, and static dict.
    let mut prefix_cross = vec![b'0'; 500];
    prefix_cross.extend_from_slice(b"ABCDEFGH");
    let target_cross = b"IJKLMNOPABCDEFGHIJKLMNOPABCDEFGHIJKLMNOP";
    let br = load_vec("dict_cross_q11_w10.br");
    for cap in 0..target_cross.len() {
        let d = decode_with_prefix(&br, &prefix_cross, cap);
        assert!(!d.complete, "dict_cross cap={cap}");
        assert_eq!(d.bytes, &target_cross[..cap]);
    }
    let exact = decode_with_prefix(&br, &prefix_cross, target_cross.len());
    assert!(exact.complete);
    assert_eq!(exact.bytes, target_cross);
}

#[test]
fn corruption_fuzz_no_panics_and_bounded() {
    let corpus: Vec<Vec<u8>> = [
        "empty_q5_w22.br",
        "one_q11_w22.br",
        "english_q11_w22.br",
        "english_q0_w22.br",
        "source_q5_w16.br",
        "repetitive_q11_w22.br",
        "random4k_q5_w22.br",
        "mixed_q11_w22.br",
        "mixed_q5_w10.br",
        "dict_pastwin_q11_w10.br",
    ]
    .iter()
    .map(|f| load_vec(f))
    .collect();

    let mut rng = XorShift64::new(0xfeed_face_cafe_f00d);
    let max_out = 128 * 1024;
    let total_cases = 30_000usize;
    let prefix = b"prefix_dictionary_bytes_for_fuzzing_0123456789";

    let mut buf = Vec::new();
    for case in 0..total_cases {
        let mode = case % 5;
        if mode == 4 {
            // Pure random garbage of varying small lengths.
            let len = (rng.next_u64() % 512) as usize;
            buf = rng.next_bytes(len);
        } else {
            let base = &corpus[(rng.next_u64() % corpus.len() as u64) as usize];
            buf.clear();
            buf.extend_from_slice(base);
            if !buf.is_empty() {
                match mode {
                    0 => {
                        // Single bit flip.
                        let idx = (rng.next_u64() % buf.len() as u64) as usize;
                        let bit = 1u8 << (rng.next_u64() & 7);
                        buf[idx] ^= bit;
                    }
                    1 => {
                        // Overwrite 1..=8 random bytes.
                        let edits = 1 + (rng.next_u64() % 8) as usize;
                        for _ in 0..edits {
                            let idx = (rng.next_u64() % buf.len() as u64) as usize;
                            buf[idx] = (rng.next_u64() & 0xff) as u8;
                        }
                    }
                    2 => {
                        // Flip header byte(s) + random slice truncation.
                        let h = (rng.next_u64() % buf.len().min(16) as u64) as usize;
                        buf[h] ^= (rng.next_u64() & 0xff) as u8;
                        let new_len = (rng.next_u64() % (buf.len() as u64 + 1)) as usize;
                        buf.truncate(new_len);
                    }
                    _ => {
                        // Splice two corpus streams together.
                        let other = &corpus[(rng.next_u64() % corpus.len() as u64) as usize];
                        let cut1 = (rng.next_u64() % (buf.len() as u64 + 1)) as usize;
                        buf.truncate(cut1);
                        if !other.is_empty() {
                            let cut2 = (rng.next_u64() % other.len() as u64) as usize;
                            buf.extend_from_slice(&other[cut2..]);
                        }
                    }
                }
            }
        }

        let d = if case % 7 == 0 {
            decode_with_prefix(&buf, prefix, max_out)
        } else {
            decode(&buf, max_out)
        };
        assert!(d.bytes.len() <= max_out, "case {case} exceeded max");
    }
}

/// Tiny LSB-first bit writer for crafting RFC 7932 edge-case streams.
struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    nbits: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            cur: 0,
            nbits: 0,
        }
    }

    fn write_bits(&mut self, mut val: u32, n: u32) {
        for _ in 0..n {
            self.cur |= ((val & 1) as u8) << self.nbits;
            val >>= 1;
            self.nbits += 1;
            if self.nbits == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.nbits = 0;
            }
        }
    }

    fn align_zero(&mut self) {
        if self.nbits != 0 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.nbits = 0;
        }
    }

    fn write_raw_bytes(&mut self, data: &[u8]) {
        self.align_zero();
        self.bytes.extend_from_slice(data);
    }

    fn finish(mut self) -> Vec<u8> {
        self.align_zero();
        self.bytes
    }
}

#[test]
fn metadata_metablocks_and_validation() {
    // 1. Metadata metablock (MSKIPBYTES=1, 5 bytes) followed by uncompressed "hello" + ISLASTEMPTY.
    let mut bw = BitWriter::new();
    bw.write_bits(0, 1); // WBITS = 16
    bw.write_bits(0, 1); // ISLAST = 0
    bw.write_bits(3, 2); // MNIBBLES = 0 (metadata)
    bw.write_bits(0, 1); // reserved = 0
    bw.write_bits(1, 2); // MSKIPBYTES = 1
    bw.write_bits(4, 8); // MSKIPLEN - 1 = 4 -> 5 bytes
    bw.write_raw_bytes(b"META!");
    // Uncompressed metablock: "hello" (5 bytes)
    bw.write_bits(0, 1); // ISLAST = 0
    bw.write_bits(0, 2); // MNIBBLES = 4
    bw.write_bits(4, 16); // MLEN - 1 = 4 -> 5 bytes
    bw.write_bits(1, 1); // ISUNCOMPRESSED = 1
    bw.write_raw_bytes(b"hello");
    // Final metadata metablock (ISLAST = 1, ISLASTEMPTY = 0, MNIBBLES = 0, MSKIPBYTES = 2)
    bw.write_bits(1, 1); // ISLAST = 1
    bw.write_bits(0, 1); // ISLASTEMPTY = 0
    bw.write_bits(3, 2); // MNIBBLES = 0
    bw.write_bits(0, 1); // reserved = 0
    bw.write_bits(2, 2); // MSKIPBYTES = 2
    bw.write_bits(0x0100, 16); // MSKIPLEN - 1 = 256 -> 257 bytes (MSB = 0x01 != 0)
    bw.write_raw_bytes(&vec![0xaa; 257]);
    let stream = bw.finish();

    let d = decode(&stream, 1024);
    assert!(d.complete);
    assert_eq!(d.bytes, b"hello");

    // Exact max == 5 must still finish trailing last-metadata metablock cleanly!
    let d_exact = decode(&stream, 5);
    assert!(d_exact.complete);
    assert_eq!(d_exact.bytes, b"hello");

    // 2. Reject reserved bit == 1 in metadata metablock.
    let mut bw = BitWriter::new();
    bw.write_bits(0, 1); // WBITS = 16
    bw.write_bits(1, 1); // ISLAST = 1
    bw.write_bits(0, 1); // ISLASTEMPTY = 0
    bw.write_bits(3, 2); // MNIBBLES = 0
    bw.write_bits(1, 1); // reserved = 1 (INVALID)
    bw.write_bits(0, 2);
    assert!(!decode(&bw.finish(), 1024).complete);

    // 3. Reject non-canonical MSKIPBYTES = 2 with zero MSB.
    let mut bw = BitWriter::new();
    bw.write_bits(0, 1); // WBITS = 16
    bw.write_bits(1, 1); // ISLAST = 1
    bw.write_bits(0, 1); // ISLASTEMPTY = 0
    bw.write_bits(3, 2); // MNIBBLES = 0
    bw.write_bits(0, 1); // reserved = 0
    bw.write_bits(2, 2); // MSKIPBYTES = 2
    bw.write_bits(0x0010, 16); // MSB is 0 -> INVALID
    bw.write_raw_bytes(&[0u8; 17]);
    assert!(!decode(&bw.finish(), 1024).complete);

    // 4. Reject non-canonical MNIBBLES = 5 with zero top nibble.
    let mut bw = BitWriter::new();
    bw.write_bits(0, 1); // WBITS = 16
    bw.write_bits(0, 1); // ISLAST = 0
    bw.write_bits(1, 2); // MNIBBLES = 5
    bw.write_bits(0x00004, 20); // top nibble is 0 -> INVALID
    bw.write_bits(1, 1); // ISUNCOMPRESSED = 1
    bw.write_raw_bytes(b"hello");
    bw.write_bits(3, 2); // ISLAST + ISLASTEMPTY
    assert!(!decode(&bw.finish(), 1024).complete);

    // 5. Reject non-zero fill bits on ISLASTEMPTY.
    // byte 0x06 = WBITS(0) + ISLAST(1) + ISLASTEMPTY(1) + 00000; set bit 7 -> 0x86 (invalid!)
    assert!(!decode(&[0x86], 1024).complete);
}

#[test]
fn hostile_zero_progress_dict_bomb_terminates_fast() {
    // Craft a compressed metablock whose 1-symbol 0-bit IaC tree emits insert=0, copy=4 with
    // implicit distance 0 (initial dist_rb last = 4). At output len 0, distance=4 gives
    // word_id = 4 - 1 = 3, transform_id = 0? No, let's pick explicit 1-symbol distance tree
    // selecting transform 34 (OmitFirst4, empty prefix/suffix) on a 4-byte word -> 0 output bytes!
    // NDBITS[4] = 10 -> word_id = 34 << 10 = 34816 -> distance = 34817.
    // Even simpler: use NDIRECT=0, NPOSTFIX=0, single distance code? Wait: extra bits consume bits!
    // To consume ZERO bits per command, we want implicit dist 0 OR a 1-symbol dist code with 0 extra bits!
    // Wait: with NDIRECT=0, special dist codes 0..15 give <= 19, direct gives <= 120, so with 0 extra bits
    // distance <= 120, which for NDBITS[4]=10 has transform_id = 0 (not OmitFirst4).
    // With NPOSTFIX=0, NDIRECT=0, a 2-bit extra dist consumes >= 1 bit, or wait:
    // What if prefix has len 0 and `NBLTYPESI = 1`, `MLEN = 16_777_216`, 1-symbol IaC = (0, 4, implicit dist 0):
    // Here each command outputs 4 bytes ("here" or whatever dict word 3 is), so bounded by `max`!
    // Let's test BOTH:
    // (A) 16 MiB zip bomb (single 0-bit IaC repeating 4-byte static dict word) bounded by small `max`:
    let mut bw = BitWriter::new();
    bw.write_bits(0, 1); // WBITS = 16
    bw.write_bits(1, 1); // ISLAST = 1
    bw.write_bits(0, 1); // ISLASTEMPTY = 0
    bw.write_bits(2, 2); // MNIBBLES = 6
    bw.write_bits(0xff_ffff, 24); // MLEN = 16,777,216
    bw.write_bits(0, 1); // NBLTYPESL = 1
    bw.write_bits(0, 1); // NBLTYPESI = 1
    bw.write_bits(0, 1); // NBLTYPESD = 1
    bw.write_bits(0, 2); // NPOSTFIX = 0
    bw.write_bits(0, 4); // NDIRECT = 0
    bw.write_bits(0, 2); // CMODE[0] = LSB6
    bw.write_bits(0, 1); // NTREESL = 1
    bw.write_bits(0, 1); // NTREESD = 1
    // Literal tree: simple 1-symbol (b'A')
    bw.write_bits(1, 2); // simple
    bw.write_bits(0, 2); // nsym = 1
    bw.write_bits(b'A' as u32, 8);
    // IaC tree: simple 1-symbol: sym 2 -> insert=0, copy=4, implicit dist=0!
    bw.write_bits(1, 2); // simple
    bw.write_bits(0, 2); // nsym = 1
    bw.write_bits(2, 10);
    // Dist tree: simple 1-symbol (0)
    bw.write_bits(1, 2);
    bw.write_bits(0, 2);
    bw.write_bits(0, 6);
    let bomb = bw.finish();
    assert!(bomb.len() <= 16);

    let d = decode(&bomb, 1024);
    assert!(!d.complete);
    assert_eq!(d.bytes.len(), 1024);

    // (B) 16 MiB literal bomb (0-bit literal + 0-bit IaC inserting 1 byte at a time) bounded by small `max`:
    let mut bw2 = BitWriter::new();
    bw2.write_bits(0, 1); // WBITS = 16
    bw2.write_bits(1, 1); // ISLAST = 1
    bw2.write_bits(0, 1); // ISLASTEMPTY = 0
    bw2.write_bits(2, 2); // MNIBBLES = 6
    bw2.write_bits(0xff_ffff, 24); // MLEN = 16,777,216
    bw2.write_bits(0, 1); // NBLTYPESL = 1
    bw2.write_bits(0, 1); // NBLTYPESI = 1
    bw2.write_bits(0, 1); // NBLTYPESD = 1
    bw2.write_bits(0, 2); // NPOSTFIX = 0
    bw2.write_bits(0, 4); // NDIRECT = 0
    bw2.write_bits(0, 2); // CMODE[0]
    bw2.write_bits(0, 1); // NTREESL = 1
    bw2.write_bits(0, 1); // NTREESD = 1
    // Lit tree: 1 symbol 'Z'
    bw2.write_bits(1, 2);
    bw2.write_bits(0, 2);
    bw2.write_bits(b'Z' as u32, 8);
    // IaC tree: sym 8 -> insert=1, copy=2, implicit dist=0!
    // Wait: after 1 literal 'Z', at pos=1 dist=4 is dict copy of len 2 (<4 -> error!).
    // Use sym 40 -> insert=5, copy=2, implicit dist=0 (after 5 'Z's, dist=4 copies 2 'Z's -> 7 'Z's/cmd!).
    bw2.write_bits(1, 2);
    bw2.write_bits(0, 2);
    bw2.write_bits(40, 10);
    // Dist tree: 1 symbol 0
    bw2.write_bits(1, 2);
    bw2.write_bits(0, 2);
    bw2.write_bits(0, 6);
    let bomb2 = bw2.finish();
    let d2 = decode(&bomb2, 4096);
    assert!(!d2.complete);
    assert_eq!(d2.bytes.len(), 4096);
    assert!(d2.bytes.iter().all(|&b| b == b'Z'));
}

#[test]
fn simple_prefix_code_sorting_and_rejection() {
    // Helper: write a minimal 1-metablock compressed stream with custom literal prefix code bits.
    fn wrap_lit_stream(mlen: u32, iac_sym: u32, build_lit_and_body: impl FnOnce(&mut BitWriter)) -> Vec<u8> {
        let mut bw = BitWriter::new();
        bw.write_bits(0, 1); // WBITS = 16
        bw.write_bits(1, 1); // ISLAST = 1
        bw.write_bits(0, 1); // ISLASTEMPTY = 0
        bw.write_bits(0, 2); // MNIBBLES = 4
        bw.write_bits(mlen - 1, 16);
        bw.write_bits(0, 1); // NBLTYPESL = 1
        bw.write_bits(0, 1); // NBLTYPESI = 1
        bw.write_bits(0, 1); // NBLTYPESD = 1
        bw.write_bits(0, 2); // NPOSTFIX = 0
        bw.write_bits(0, 4); // NDIRECT = 0
        bw.write_bits(0, 2); // CMODE[0] = LSB6
        bw.write_bits(0, 1); // NTREESL = 1
        bw.write_bits(0, 1); // NTREESD = 1
        build_lit_and_body(&mut bw);
        let _ = iac_sym;
        bw.finish()
    }

    // 1. Simple NSYM=3 with UNSORTED symbols [b'C', b'B', b'A']:
    //    b'C' gets len 1 (code 0); b'A' and b'B' both get len 2 and MUST be sorted:
    //    b'A' -> code 10 (LSB bits 01 = 1), b'B' -> code 11 (LSB bits 11 = 3).
    let stream = wrap_lit_stream(3, 24, |bw| {
        // Lit tree: simple NSYM=3 -> [b'C', b'B', b'A']
        bw.write_bits(1, 2); // simple
        bw.write_bits(2, 2); // NSYM - 1 = 2 (NSYM = 3)
        bw.write_bits(b'C' as u32, 8);
        bw.write_bits(b'B' as u32, 8);
        bw.write_bits(b'A' as u32, 8);
        // IaC tree: simple 1-symbol: sym 24 -> insert=3, copy=2
        bw.write_bits(1, 2);
        bw.write_bits(0, 2);
        bw.write_bits(24, 10);
        // Dist tree: simple 1-symbol (0)
        bw.write_bits(1, 2);
        bw.write_bits(0, 2);
        bw.write_bits(0, 6);
        // Data: emit b'A' (code 10 -> LSB 01), b'B' (code 11 -> LSB 11), b'C' (code 0)
        bw.write_bits(0b01, 2);
        bw.write_bits(0b11, 2);
        bw.write_bits(0b0, 1);
    });
    let d = decode(&stream, 64);
    assert!(d.complete);
    assert_eq!(d.bytes, b"ABC");

    // 2. Simple NSYM=4 tree-select=1 with UNSORTED symbols [b'D', b'C', b'B', b'A']:
    //    b'D' len 1 (0), b'C' len 2 (10 -> LSB 01), b'A' len 3 (110 -> LSB 011), b'B' len 3 (111 -> LSB 111).
    let stream4 = wrap_lit_stream(4, 32, |bw| {
        bw.write_bits(1, 2); // simple
        bw.write_bits(3, 2); // NSYM = 4
        bw.write_bits(b'D' as u32, 8);
        bw.write_bits(b'C' as u32, 8);
        bw.write_bits(b'B' as u32, 8);
        bw.write_bits(b'A' as u32, 8);
        bw.write_bits(1, 1); // tree-select = 1 (1, 2, 3, 3)
        // IaC: insert=4 -> sym 32
        bw.write_bits(1, 2);
        bw.write_bits(0, 2);
        bw.write_bits(32, 10);
        // Dist: 1-symbol
        bw.write_bits(1, 2);
        bw.write_bits(0, 2);
        bw.write_bits(0, 6);
        // Emit "ABCD": A(011), B(111), C(01), D(0)
        bw.write_bits(0b011, 3);
        bw.write_bits(0b111, 3);
        bw.write_bits(0b01, 2);
        bw.write_bits(0b0, 1);
    });
    let d4 = decode(&stream4, 64);
    assert!(d4.complete);
    assert_eq!(d4.bytes, b"ABCD");

    // 3. Reject duplicate symbol in simple prefix code.
    let dup = wrap_lit_stream(2, 16, |bw| {
        bw.write_bits(1, 2); // simple
        bw.write_bits(1, 2); // NSYM = 2
        bw.write_bits(b'A' as u32, 8);
        bw.write_bits(b'A' as u32, 8); // duplicate -> INVALID
        bw.write_bits(1, 2);
        bw.write_bits(0, 2);
        bw.write_bits(16, 10);
        bw.write_bits(1, 2);
        bw.write_bits(0, 2);
        bw.write_bits(0, 6);
    });
    assert!(!decode(&dup, 64).complete);

    // 4. Reject out-of-range symbol in simple prefix code (IaC alphabet size is 704, sym 704 invalid).
    let oor = wrap_lit_stream(1, 8, |bw| {
        bw.write_bits(1, 2);
        bw.write_bits(0, 2);
        bw.write_bits(b'A' as u32, 8);
        bw.write_bits(1, 2);
        bw.write_bits(0, 2);
        bw.write_bits(704, 10); // >= 704 -> INVALID
        bw.write_bits(1, 2);
        bw.write_bits(0, 2);
        bw.write_bits(0, 6);
    });
    assert!(!decode(&oor, 64).complete);
}

#[test]
fn complex_prefix_single_cl_sym_16_and_error_cases() {
    // RFC 7932 §3.5 example: all 256 literal symbols have code length 8, encoded using a
    // single code-length symbol `16` (0-bit code repeating default previous length 8).
    // CL_ORDER = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15].
    // With HSKIP = 3 (skips 1, 2, 3), index 8 is symbol 16 -> write 0s for 4,0,5,17,6, then 1 (0111)
    // for 16, then 0s for 7..15.
    // Then emit 16-repeats expanding to 256:
    //   r1 = 6 (extra=3)
    //   r2 = 4*(6-2) + 3 = 19 (extra=0)
    //   r3 = 4*(19-2) + 3 = 71? Wait: let's solve backwards from 256:
    //   256 = 4*(r3 - 2) + (3..6): 256 - 4 = 252 = 4*63 -> r3 = 65 (extra=1, +4)
    //   65  = 4*(r2 - 2) + (3..6): 65  - 5 = 60  = 4*15 -> r2 = 17 (extra=2, +5)
    //   17  = 4*(r1 - 2) + (3..6): 17  - 5 = 12  = 4*3  -> r1 = 5  (extra=2, +5)
    //   r1  = 5 -> extra = 2 (5 - 3 = 2)!
    // Check forward: 5 -> 4*3+5=17 -> 4*15+5=65 -> 4*63+4=256!
    let mut bw = BitWriter::new();
    bw.write_bits(0, 1); // WBITS = 16
    bw.write_bits(1, 1); // ISLAST = 1
    bw.write_bits(0, 1); // ISLASTEMPTY = 0
    bw.write_bits(0, 2); // MNIBBLES = 4
    bw.write_bits(3, 16); // MLEN = 4
    bw.write_bits(0, 1); // NBLTYPESL = 1
    bw.write_bits(0, 1); // NBLTYPESI = 1
    bw.write_bits(0, 1); // NBLTYPESD = 1
    bw.write_bits(0, 2); // NPOSTFIX = 0
    bw.write_bits(0, 4); // NDIRECT = 0
    bw.write_bits(0, 2); // CMODE[0]
    bw.write_bits(0, 1); // NTREESL = 1
    bw.write_bits(0, 1); // NTREESD = 1
    // Complex literal prefix code with HSKIP = 3
    bw.write_bits(3, 2); // HSKIP = 3
    // CL_ORDER[3..] = [4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15] (15 entries)
    for _ in 0..5 {
        bw.write_bits(0b00, 2); // len 0 for 4, 0, 5, 17, 6
    }
    bw.write_bits(0b0111, 4); // len 1 for sym 16
    for _ in 0..9 {
        bw.write_bits(0b00, 2); // len 0 for 7..15
    }
    // Single CL symbol 16 takes 0 bits; emit the 4 two-bit repeat extras: 2, 2, 2, 1 -> 256 lengths of 8!
    bw.write_bits(2, 2);
    bw.write_bits(2, 2);
    bw.write_bits(2, 2);
    bw.write_bits(1, 2);
    // IaC tree: simple 1-symbol sym 32 (insert=4, copy=2)
    bw.write_bits(1, 2);
    bw.write_bits(0, 2);
    bw.write_bits(32, 10);
    // Dist tree: simple 1-symbol 0
    bw.write_bits(1, 2);
    bw.write_bits(0, 2);
    bw.write_bits(0, 6);
    // 4 literals encoded as 8-bit canonical codes (= bit-reversed bytes!)
    for &b in b"Test" {
        bw.write_bits(b.reverse_bits() as u32, 8);
    }
    let stream = bw.finish();
    let d = decode(&stream, 64);
    assert!(d.complete);
    assert_eq!(d.bytes, b"Test");
}

#[test]
fn zero_bit_zero_output_static_dict_bomb_rejected() {
    // Construct a stream where every command emits 0 literals and references static dictionary
    // length-4 word with transform 34 (OmitFirst4, empty prefix/suffix -> 0 bytes output!)
    // using a 1-symbol distance tree with NPOSTFIX=3, NDIRECT=120? No, wait: static dict
    // transform 34 has word_id >= 34 * 1024 = 34816, so it needs extra distance bits (consuming >= 14 bits),
    // which means a finite stream can only execute it data.len()*8/14 times.
    // Verify that repeating 0-output static dictionary copies with NBLTYPESI=1 hits EOF cleanly
    // without panicking, underflowing BLEN_I, or hanging.
    let mut bw = BitWriter::new();
    bw.write_bits(0, 1); // WBITS = 16
    bw.write_bits(1, 1); // ISLAST = 1
    bw.write_bits(0, 1); // ISLASTEMPTY = 0
    bw.write_bits(0, 2); // MNIBBLES = 4
    bw.write_bits(10, 16); // MLEN = 11
    bw.write_bits(0, 1); // NBLTYPESL = 1
    bw.write_bits(0, 1); // NBLTYPESI = 1
    bw.write_bits(0, 1); // NBLTYPESD = 1
    bw.write_bits(0, 2); // NPOSTFIX = 0
    bw.write_bits(0, 4); // NDIRECT = 0
    bw.write_bits(0, 2); // CMODE[0]
    bw.write_bits(0, 1); // NTREESL = 1
    bw.write_bits(0, 1); // NTREESD = 1
    // Lit tree: 1 symbol
    bw.write_bits(1, 2);
    bw.write_bits(0, 2);
    bw.write_bits(b'A' as u32, 8);
    // IaC tree: 1 symbol sym 130 (insert=0, copy=4, explicit distance)
    bw.write_bits(1, 2);
    bw.write_bits(0, 2);
    bw.write_bits(130, 10);
    // Dist tree: 1 symbol dcode=44 -> ndistbits = 1 + (28 >> 1) = 15; offset = (2 << 15) - 4 = 65532?
    // Wait: we want distance = 34817 (word_id = 34816 = 34 << 10 -> OmitFirst4 on 4-byte word 0 -> 0 bytes!):
    // With NPOSTFIX=0, NDIRECT=0:
    //   dcode = 16 + adj; ndistbits = 1 + (adj >> 1); offset = ((2 + (adj & 1)) << ndistbits) - 4
    //   Try adj = 26 (ndistbits=14, hcode even): offset = (2 << 14) - 4 = 32764; dextra = 34817 - 1 - 32764 = 2052 (< 16384)!
    //   dcode = 16 + 26 = 42!
    bw.write_bits(1, 2);
    bw.write_bits(0, 2);
    bw.write_bits(42, 6);
    // Emit 200 zero-output commands (each 14 bits = dextra 2052) then truncate!
    for _ in 0..200 {
        bw.write_bits(2052, 14);
    }
    let stream = bw.finish();
    let d = decode(&stream, 1024);
    assert!(!d.complete);
    assert!(d.bytes.is_empty());
}

