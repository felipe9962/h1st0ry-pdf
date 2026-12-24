//! Reference oracle tests comparing h1-cff output against fontTools RecordingPen
//! for real-world CFF (name-keyed + CID-keyed) and Type 1 (PFB + PFA + raw PDF stream) fonts.

use std::collections::HashMap;
use std::path::Path;

use h1_cff::{CffFont, OutlineSink, Type1Font};

#[derive(Debug, Clone, PartialEq)]
enum PathOp {
    MoveTo(f32, f32),
    LineTo(f32, f32),
    CurveTo(f32, f32, f32, f32, f32, f32),
    Close,
}

#[derive(Default)]
struct RecordingSink {
    ops: Vec<PathOp>,
}

impl OutlineSink for RecordingSink {
    fn move_to(&mut self, x: f32, y: f32) {
        self.ops.push(PathOp::MoveTo(x, y));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.ops.push(PathOp::LineTo(x, y));
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.ops.push(PathOp::CurveTo(x1, y1, x2, y2, x, y));
    }
    fn close(&mut self) {
        self.ops.push(PathOp::Close);
    }
}

fn approx_eq(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

fn assert_ops_match(ctx: &str, got: &[PathOp], expected: &[PathOp]) {
    assert_eq!(
        got.len(),
        expected.len(),
        "{ctx}: op count mismatch\n  got:      {got:?}\n  expected: {expected:?}"
    );
    for (i, (g, e)) in got.iter().zip(expected.iter()).enumerate() {
        let ok = match (g, e) {
            (PathOp::MoveTo(gx, gy), PathOp::MoveTo(ex, ey))
            | (PathOp::LineTo(gx, gy), PathOp::LineTo(ex, ey)) => {
                approx_eq(*gx, *ex, 1e-3) && approx_eq(*gy, *ey, 1e-3)
            }
            (
                PathOp::CurveTo(gx1, gy1, gx2, gy2, gx3, gy3),
                PathOp::CurveTo(ex1, ey1, ex2, ey2, ex3, ey3),
            ) => {
                approx_eq(*gx1, *ex1, 1e-3)
                    && approx_eq(*gy1, *ey1, 1e-3)
                    && approx_eq(*gx2, *ex2, 1e-3)
                    && approx_eq(*gy2, *ey2, 1e-3)
                    && approx_eq(*gx3, *ex3, 1e-3)
                    && approx_eq(*gy3, *ey3, 1e-3)
            }
            (PathOp::Close, PathOp::Close) => true,
            _ => false,
        };
        assert!(ok, "{ctx}: op #{i} mismatch:\n  got:      {g:?}\n  expected: {e:?}");
    }
    // Verify every contour is explicitly closed
    let mut open = false;
    for op in got {
        match op {
            PathOp::MoveTo(_, _) => {
                assert!(!open, "{ctx}: unclosed contour before MoveTo");
                open = true;
            }
            PathOp::Close => {
                assert!(open, "{ctx}: Close without open contour");
                open = false;
            }
            _ => assert!(open, "{ctx}: drawing op outside contour"),
        }
    }
    assert!(!open, "{ctx}: contour left open at end of glyph");
}

fn parse_path_op(line: &str) -> PathOp {
    let parts: Vec<&str> = line.split_whitespace().collect();
    match parts[0] {
        "M" => PathOp::MoveTo(parts[1].parse().unwrap(), parts[2].parse().unwrap()),
        "L" => PathOp::LineTo(parts[1].parse().unwrap(), parts[2].parse().unwrap()),
        "C" => PathOp::CurveTo(
            parts[1].parse().unwrap(),
            parts[2].parse().unwrap(),
            parts[3].parse().unwrap(),
            parts[4].parse().unwrap(),
            parts[5].parse().unwrap(),
            parts[6].parse().unwrap(),
        ),
        "Z" => PathOp::Close,
        other => panic!("unexpected oracle op: {other}"),
    }
}

fn data_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(name)
}

fn verify_cff_oracle(cff_file: &str, oracle_file: &str) -> usize {
    let cff_bytes = std::fs::read(data_path(cff_file)).expect("read cff fixture");
    let oracle_text = std::fs::read_to_string(data_path(oracle_file)).expect("read cff oracle");

    let font = CffFont::parse(&cff_bytes).expect("parse CffFont");

    let mut expected_matrix = [0.0f32; 6];
    let mut expected_cid = false;
    let mut expected_num_glyphs = 0u32;
    let mut expected_encoding: HashMap<u8, u32> = HashMap::new();
    let mut glyphs_checked = 0usize;

    let mut lines = oracle_text.lines();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts[0] {
            "MATRIX" => {
                for i in 0..6 {
                    expected_matrix[i] = parts[i + 1].parse().unwrap();
                }
                let got_mat = font.font_matrix();
                for i in 0..6 {
                    assert!(
                        approx_eq(got_mat[i], expected_matrix[i], 1e-6),
                        "{cff_file}: font_matrix[{i}] got {} expected {}",
                        got_mat[i],
                        expected_matrix[i]
                    );
                }
            }
            "CID" => {
                expected_cid = parts[1] == "1";
                assert_eq!(font.is_cid_keyed(), expected_cid, "{cff_file}: is_cid_keyed");
            }
            "NUM_GLYPHS" => {
                expected_num_glyphs = parts[1].parse().unwrap();
                assert_eq!(
                    font.num_glyphs(),
                    expected_num_glyphs,
                    "{cff_file}: num_glyphs"
                );
            }
            "ENCODING" => {
                let code: u8 = parts[1].parse().unwrap();
                let gid: u32 = parts[2].parse().unwrap();
                expected_encoding.insert(code, gid);
            }
            "GLYPH" => {
                let gid: u32 = parts[1].parse().unwrap();
                let name_field = parts[2];
                let cid_field = parts[3];
                let width_field = parts[4];
                let mut exp_glyph_mat = [0.0f32; 6];
                for i in 0..6 {
                    exp_glyph_mat[i] = parts[5 + i].parse().unwrap();
                }

                let mut exp_ops = Vec::new();
                for op_line in lines.by_ref() {
                    let op_line = op_line.trim();
                    if op_line == "ENDGLYPH" {
                        break;
                    }
                    exp_ops.push(parse_path_op(op_line));
                }

                let got_gmat = font.font_matrix_for_glyph(gid);
                for i in 0..6 {
                    assert!(
                        approx_eq(got_gmat[i], exp_glyph_mat[i], 1e-6),
                        "{cff_file} gid {gid}: font_matrix_for_glyph[{i}]"
                    );
                }

                if expected_cid {
                    let exp_cid: u32 = cid_field.parse().unwrap();
                    assert_eq!(
                        font.cid_of_glyph(gid),
                        Some(exp_cid),
                        "{cff_file} gid {gid}: cid_of_glyph"
                    );
                    assert_eq!(
                        font.glyph_by_cid(exp_cid),
                        Some(gid),
                        "{cff_file} cid {exp_cid}: glyph_by_cid"
                    );
                    assert_eq!(font.glyph_name(gid), None);
                } else {
                    assert_eq!(
                        font.glyph_name(gid).as_deref(),
                        Some(name_field),
                        "{cff_file} gid {gid}: glyph_name"
                    );
                    assert_eq!(
                        font.glyph_by_name(name_field),
                        Some(gid),
                        "{cff_file} name {name_field}: glyph_by_name"
                    );
                    assert_eq!(font.cid_of_glyph(gid), None);
                    assert_eq!(font.glyph_by_cid(gid), None);
                }

                let mut sink = RecordingSink::default();
                let metrics = font
                    .outline(gid, &mut sink)
                    .unwrap_or_else(|e| panic!("{cff_file} gid {gid}: outline error {e}"));

                let exp_w: Option<f32> = if width_field == "-" {
                    None
                } else {
                    Some(width_field.parse().unwrap())
                };
                match (metrics.advance_width, exp_w) {
                    (Some(gw), Some(ew)) => assert!(
                        approx_eq(gw, ew, 1e-3),
                        "{cff_file} gid {gid}: advance_width got {gw} expected {ew}"
                    ),
                    (None, None) => {}
                    (g, e) => panic!("{cff_file} gid {gid}: advance_width got {g:?} expected {e:?}"),
                }

                let ctx = format!("{cff_file} gid={gid} ({name_field}/{cid_field})");
                assert_ops_match(&ctx, &sink.ops, &exp_ops);
                glyphs_checked += 1;
            }
            other => panic!("unexpected oracle header: {other}"),
        }
    }

    assert_eq!(glyphs_checked as u32, expected_num_glyphs);

    // Check built-in encoding for every code 0..=255
    for code in 0u8..=255 {
        let exp = expected_encoding.get(&code).copied();
        assert_eq!(
            font.glyph_by_code(code),
            exp,
            "{cff_file}: glyph_by_code({code})"
        );
    }

    // Out-of-range glyph ID returns InvalidGlyphId
    assert!(font.outline(expected_num_glyphs, &mut RecordingSink::default()).is_err());

    glyphs_checked
}

fn verify_type1_oracle_with_font(label: &str, font: &Type1Font, oracle_file: &str) -> usize {
    let oracle_text = std::fs::read_to_string(data_path(oracle_file)).expect("read type1 oracle");

    let mut expected_encoding: HashMap<u8, String> = HashMap::new();
    let mut expected_names = Vec::new();
    let mut glyphs_checked = 0usize;

    let mut lines = oracle_text.lines();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts[0] {
            "MATRIX" => {
                let got_mat = font.font_matrix();
                for i in 0..6 {
                    let exp: f32 = parts[i + 1].parse().unwrap();
                    assert!(
                        approx_eq(got_mat[i], exp, 1e-6),
                        "{label}: font_matrix[{i}] got {} expected {exp}",
                        got_mat[i]
                    );
                }
            }
            "ENCODING" => {
                let code: u8 = parts[1].parse().unwrap();
                expected_encoding.insert(code, parts[2].to_string());
            }
            "GLYPH" => {
                let gname = parts[1];
                let width_field = parts[2];
                expected_names.push(gname.to_string());

                let mut exp_ops = Vec::new();
                for op_line in lines.by_ref() {
                    let op_line = op_line.trim();
                    if op_line == "ENDGLYPH" {
                        break;
                    }
                    exp_ops.push(parse_path_op(op_line));
                }

                assert!(font.has_glyph(gname), "{label}: missing glyph {gname}");

                let mut sink = RecordingSink::default();
                let metrics = font
                    .outline(gname, &mut sink)
                    .unwrap_or_else(|e| panic!("{label} glyph {gname}: outline error {e}"));

                let exp_w: Option<f32> = if width_field == "-" {
                    None
                } else {
                    Some(width_field.parse().unwrap())
                };
                match (metrics.advance_width, exp_w) {
                    (Some(gw), Some(ew)) => assert!(
                        approx_eq(gw, ew, 1e-3),
                        "{label} glyph {gname}: advance_width got {gw} expected {ew}"
                    ),
                    (None, None) => {}
                    (g, e) => panic!("{label} glyph {gname}: advance_width got {g:?} expected {e:?}"),
                }

                let ctx = format!("{label} glyph={gname}");
                assert_ops_match(&ctx, &sink.ops, &exp_ops);
                glyphs_checked += 1;
            }
            other => panic!("unexpected oracle directive: {other}"),
        }
    }

    // Check glyph_names() matches exact set
    let mut got_names = font.glyph_names();
    got_names.sort();
    expected_names.sort();
    assert_eq!(got_names, expected_names, "{label}: glyph_names set");

    // Check encoding_name(code) for all 256 codes
    for code in 0u8..=255 {
        let exp = expected_encoding.get(&code).map(String::as_str);
        assert_eq!(
            font.encoding_name(code),
            exp,
            "{label}: encoding_name({code})"
        );
    }

    assert!(!font.has_glyph("__nonexistent_glyph__"));
    assert!(
        font.outline("__nonexistent_glyph__", &mut RecordingSink::default())
            .is_err()
    );

    glyphs_checked
}

#[test]
fn cff_name_keyed_source_sans_oracle() {
    let n = verify_cff_oracle("source_sans_subset.cff", "source_sans_subset.oracle.txt");
    assert_eq!(n, 124);
}

#[test]
fn cff_cid_keyed_source_han_sans_oracle() {
    let n = verify_cff_oracle(
        "source_han_sans_cid_subset.cff",
        "source_han_sans_cid_subset.oracle.txt",
    );
    assert_eq!(n, 76);
}

#[test]
fn type1_pfb_urw_gothic_oracle() {
    let bytes = std::fs::read(data_path("urw_gothic_subset.pfb")).expect("read pfb");
    let font = Type1Font::parse(&bytes, None, None).expect("parse PFB");
    let n = verify_type1_oracle_with_font("urw_gothic_subset.pfb", &font, "urw_gothic_subset.oracle.txt");
    assert_eq!(n, 43);
}

#[test]
fn type1_raw_pdf_stream_urw_gothic_oracle() {
    // Unpack PFB segments into a raw PDF /FontFile concatenation: cleartext + binary eexec + trailer
    let pfb = std::fs::read(data_path("urw_gothic_subset.pfb")).expect("read pfb");
    let mut pos = 0usize;
    let mut seg1 = Vec::new();
    let mut seg2 = Vec::new();
    let mut seg3 = Vec::new();
    let mut seen_bin = false;
    while pos + 2 <= pfb.len() && pfb[pos] == 0x80 {
        let stype = pfb[pos + 1];
        if stype == 3 {
            break;
        }
        let len = u32::from_le_bytes(pfb[pos + 2..pos + 6].try_into().unwrap()) as usize;
        let chunk = &pfb[pos + 6..pos + 6 + len];
        if stype == 1 && !seen_bin {
            seg1.extend_from_slice(chunk);
        } else if stype == 2 {
            seen_bin = true;
            seg2.extend_from_slice(chunk);
        } else {
            seg3.extend_from_slice(chunk);
        }
        pos += 6 + len;
    }

    let mut raw = Vec::new();
    raw.extend_from_slice(&seg1);
    raw.extend_from_slice(&seg2);
    raw.extend_from_slice(&seg3);
    // Append trailing garbage after trailer to verify tolerance
    raw.extend_from_slice(b"\n% garbage trailing bytes \xff\xfe\x00\x01");

    // 1. With exact PDF length1 / length2 hints
    let f_hints = Type1Font::parse(&raw, Some(seg1.len()), Some(seg2.len())).expect("raw with hints");
    assert_eq!(
        verify_type1_oracle_with_font("raw_pdf(hints)", &f_hints, "urw_gothic_subset.oracle.txt"),
        43
    );

    // 2. With missing length1 / length2 hints (None, None)
    let f_no_hints = Type1Font::parse(&raw, None, None).expect("raw without hints");
    assert_eq!(
        verify_type1_oracle_with_font("raw_pdf(no_hints)", &f_no_hints, "urw_gothic_subset.oracle.txt"),
        43
    );

    // 3. With sloppy/wrong length1 & length2 hints
    let f_bad_hints = Type1Font::parse(&raw, Some(seg1.len() + 50), Some(10)).expect("raw with bad hints");
    assert_eq!(
        verify_type1_oracle_with_font("raw_pdf(bad_hints)", &f_bad_hints, "urw_gothic_subset.oracle.txt"),
        43
    );
}

#[test]
fn type1_pfa_urw_symbol_oracle() {
    let bytes = std::fs::read(data_path("urw_symbol_subset.pfa")).expect("read pfa");
    let font = Type1Font::parse(&bytes, None, None).expect("parse PFA");
    let n = verify_type1_oracle_with_font("urw_symbol_subset.pfa", &font, "urw_symbol_subset.oracle.txt");
    assert_eq!(n, 42);
}
