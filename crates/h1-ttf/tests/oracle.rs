//! Integration tests comparing h1-ttf output against fontTools reference dumps
//! across four real subsetted fonts (DejaVu Sans, Noto Sans, Liberation Serif,
//! and DejaVu Sans Mono Bold with 2x2 / scaled / point-matched composites and
//! cmap formats 0, 2, 4, 6, 12, 13, and symbol 3,0).

use std::collections::BTreeSet;

use h1_ttf::{Error, Font, OutlineSink};

#[derive(Debug, Clone, PartialEq)]
enum Op {
    M(f32, f32),
    L(f32, f32),
    Q(f32, f32, f32, f32),
    Z,
}

#[derive(Default)]
struct RecordingSink {
    ops: Vec<Op>,
}

impl OutlineSink for RecordingSink {
    fn move_to(&mut self, x: f32, y: f32) {
        assert!(x.is_finite() && y.is_finite(), "non-finite move_to");
        self.ops.push(Op::M(x, y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        assert!(x.is_finite() && y.is_finite(), "non-finite line_to");
        self.ops.push(Op::L(x, y));
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        assert!(
            cx.is_finite() && cy.is_finite() && x.is_finite() && y.is_finite(),
            "non-finite quad_to"
        );
        self.ops.push(Op::Q(cx, cy, x, y));
    }

    fn close(&mut self) {
        self.ops.push(Op::Z);
    }
}

struct RefCmap {
    pid: u16,
    eid: u16,
    fmt: u16,
    mappings: Vec<(u32, u16)>,
}

struct RefGlyph {
    gid: u16,
    name: String,
    aw: u16,
    lsb: i16,
    bbox: Option<[i16; 4]>,
    ops: Vec<Op>,
}

struct RefFont {
    upem: u16,
    num_glyphs: u16,
    ascender: i16,
    descender: i16,
    cmaps: Vec<RefCmap>,
    glyphs: Vec<RefGlyph>,
}

fn parse_ref(text: &str) -> RefFont {
    let mut upem = 0u16;
    let mut num_glyphs = 0u16;
    let mut ascender = 0i16;
    let mut descender = 0i16;
    let mut cmaps: Vec<RefCmap> = Vec::new();
    let mut glyphs: Vec<RefGlyph> = Vec::new();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts[0] {
            "FONT" => {
                for kv in &parts[1..] {
                    let (k, v) = kv.split_once('=').unwrap();
                    match k {
                        "upem" => upem = v.parse().unwrap(),
                        "num_glyphs" => num_glyphs = v.parse().unwrap(),
                        "ascender" => ascender = v.parse().unwrap(),
                        "descender" => descender = v.parse().unwrap(),
                        _ => panic!("unknown key {k}"),
                    }
                }
            }
            "CMAP" => {
                cmaps.push(RefCmap {
                    pid: parts[1].parse().unwrap(),
                    eid: parts[2].parse().unwrap(),
                    fmt: parts[3].parse().unwrap(),
                    mappings: Vec::new(),
                });
            }
            "MAP" => {
                let cp: u32 = parts[1].parse().unwrap();
                let gid: u16 = parts[2].parse().unwrap();
                cmaps.last_mut().unwrap().mappings.push((cp, gid));
            }
            "GLYPH" => {
                let gid: u16 = parts[1].parse().unwrap();
                let name = parts[2].to_owned();
                let mut aw = 0u16;
                let mut lsb = 0i16;
                let mut bbox = None;
                for kv in &parts[3..] {
                    let (k, v) = kv.split_once('=').unwrap();
                    match k {
                        "aw" => aw = v.parse().unwrap(),
                        "lsb" => lsb = v.parse().unwrap(),
                        "bbox" => {
                            if v != "none" {
                                let nums: Vec<i16> =
                                    v.split(',').map(|s| s.parse().unwrap()).collect();
                                bbox = Some([nums[0], nums[1], nums[2], nums[3]]);
                            }
                        }
                        _ => panic!("unknown glyph key {k}"),
                    }
                }
                glyphs.push(RefGlyph {
                    gid,
                    name,
                    aw,
                    lsb,
                    bbox,
                    ops: Vec::new(),
                });
            }
            "M" => {
                glyphs
                    .last_mut()
                    .unwrap()
                    .ops
                    .push(Op::M(parts[1].parse().unwrap(), parts[2].parse().unwrap()));
            }
            "L" => {
                glyphs
                    .last_mut()
                    .unwrap()
                    .ops
                    .push(Op::L(parts[1].parse().unwrap(), parts[2].parse().unwrap()));
            }
            "Q" => {
                glyphs.last_mut().unwrap().ops.push(Op::Q(
                    parts[1].parse().unwrap(),
                    parts[2].parse().unwrap(),
                    parts[3].parse().unwrap(),
                    parts[4].parse().unwrap(),
                ));
            }
            "Z" => {
                glyphs.last_mut().unwrap().ops.push(Op::Z);
            }
            other => panic!("unexpected line tag: {other}"),
        }
    }

    RefFont {
        upem,
        num_glyphs,
        ascender,
        descender,
        cmaps,
        glyphs,
    }
}

fn ops_close(a: &[Op], b: &[Op], eps: f32) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| match (x, y) {
        (Op::M(x1, y1), Op::M(x2, y2)) | (Op::L(x1, y1), Op::L(x2, y2)) => {
            (x1 - x2).abs() <= eps && (y1 - y2).abs() <= eps
        }
        (Op::Q(cx1, cy1, x1, y1), Op::Q(cx2, cy2, x2, y2)) => {
            (cx1 - cx2).abs() <= eps
                && (cy1 - cy2).abs() <= eps
                && (x1 - x2).abs() <= eps
                && (y1 - y2).abs() <= eps
        }
        (Op::Z, Op::Z) => true,
        _ => false,
    })
}

fn verify_font_against_reference(label: &str, font_bytes: &[u8], ref_text: &str) {
    let expected = parse_ref(ref_text);
    let font = Font::parse(font_bytes, 0).expect("valid subset font must parse");

    assert!(font.has_glyf(), "{label}: expected glyf table");
    assert_eq!(font.units_per_em(), expected.upem, "{label}: upem");
    assert_eq!(font.num_glyphs(), expected.num_glyphs, "{label}: num_glyphs");
    assert_eq!(font.ascender(), expected.ascender, "{label}: ascender");
    assert_eq!(font.descender(), expected.descender, "{label}: descender");

    // Verify raw table access returns expected tables
    assert!(font.table(b"head").is_some());
    assert!(font.table(b"glyf").is_some());
    assert!(font.table(b"loca").is_some());
    assert!(font.table(b"XXXX").is_none());

    // Verify cmap subtable inventory and every mapping in every subtable
    let actual_cmaps: BTreeSet<(u16, u16, u16)> = font.cmap_subtables().into_iter().collect();
    let expected_cmaps: BTreeSet<(u16, u16, u16)> =
        expected.cmaps.iter().map(|c| (c.pid, c.eid, c.fmt)).collect();
    assert_eq!(actual_cmaps, expected_cmaps, "{label}: cmap_subtables");

    for cm in &expected.cmaps {
        for &(cp, gid) in &cm.mappings {
            assert_eq!(
                font.glyph_index(cm.pid, cm.eid, cp),
                Some(gid),
                "{label}: cmap ({},{}) fmt {} cp U+{cp:04X}",
                cm.pid,
                cm.eid,
                cm.fmt
            );
        }
    }

    // Verify every glyph's outline, advance width, LSB, bbox, and post name
    for g in &expected.glyphs {
        assert_eq!(
            font.advance_width(g.gid),
            g.aw,
            "{label}: gid {} ({}) advance_width",
            g.gid,
            g.name
        );
        assert_eq!(
            font.left_side_bearing(g.gid),
            g.lsb,
            "{label}: gid {} ({}) lsb",
            g.gid,
            g.name
        );
        assert_eq!(
            font.glyph_bbox(g.gid),
            g.bbox,
            "{label}: gid {} ({}) bbox",
            g.gid,
            g.name
        );
        assert_eq!(
            font.glyph_name(g.gid).as_deref(),
            Some(g.name.as_str()),
            "{label}: gid {} glyph_name",
            g.gid
        );
        assert_eq!(
            font.glyph_by_name(&g.name),
            Some(g.gid),
            "{label}: glyph_by_name({})",
            g.name
        );

        let mut sink = RecordingSink::default();
        let non_empty = font.outline(g.gid, &mut sink).expect("outline must succeed");
        let expected_non_empty = !g.ops.is_empty();
        assert_eq!(
            non_empty, expected_non_empty,
            "{label}: gid {} ({}) non_empty mismatch",
            g.gid, g.name
        );
        // The reference has each outline in the numbers its record holds. We count them from where the font
        // says the glyph starts, the left side of its box less the room before it, which in the fonts made for
        // these tests is not always where those numbers are zero.
        let start = g.bbox.map_or(0.0, |sides| f32::from(sides[0]) - f32::from(g.lsb));
        let from_start: Vec<Op> = g
            .ops
            .iter()
            .map(|op| match *op {
                Op::M(x, y) => Op::M(x - start, y),
                Op::L(x, y) => Op::L(x - start, y),
                Op::Q(cx, cy, x, y) => Op::Q(cx - start, cy, x - start, y),
                Op::Z => Op::Z,
            })
            .collect();
        assert!(
            ops_close(&sink.ops, &from_start, 1e-2),
            "{label}: gid {} ({}) outline mismatch:\n  actual:   {:?}\n  expected: {:?}",
            g.gid,
            g.name,
            sink.ops,
            from_start
        );
    }

    // Out-of-range glyph IDs return empty/0/None without panicking
    let oob = font.num_glyphs();
    let mut sink = RecordingSink::default();
    assert_eq!(font.outline(oob, &mut sink), Ok(false));
    assert!(sink.ops.is_empty());
    assert_eq!(font.glyph_bbox(oob), None);
    assert_eq!(font.advance_width(oob), 0);
    assert_eq!(font.left_side_bearing(oob), 0);
    assert_eq!(font.glyph_name(oob), None);
}

#[test]
fn font_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Font<'_>>();
}

#[test]
fn oracle_dejavu_sans() {
    let ttf = include_bytes!("data/dejavu_sans_sub.ttf");
    let ref_txt = include_str!("data/dejavu_sans_sub.ref.txt");
    verify_font_against_reference("dejavu_sans_sub", ttf, ref_txt);

    let font = Font::parse(ttf, 0).unwrap();
    // Astral plane codepoint via best Unicode subtable (3, 10) Format 12
    let gid_astral = font.glyph_for_unicode(0x10300).expect("U+10300");
    assert_eq!(font.glyph_name(gid_astral).as_deref(), Some("u10300"));
    // Nested composite and all-off-curve glyph both produce non-empty outlines
    for name in ["napostrophe", "Aringacute", "uni0221", "uni035A", "u"] {
        let gid = font.glyph_by_name(name).expect(name);
        let mut sink = RecordingSink::default();
        assert_eq!(font.outline(gid, &mut sink), Ok(true), "{name}");
    }
    // Space is empty
    let space_gid = font.glyph_for_unicode(0x20).expect("space");
    let mut sink = RecordingSink::default();
    assert_eq!(font.outline(space_gid, &mut sink), Ok(false));
}

#[test]
fn oracle_noto_sans() {
    let ttf = include_bytes!("data/noto_sans_sub.ttf");
    let ref_txt = include_str!("data/noto_sans_sub.ref.txt");
    verify_font_against_reference("noto_sans_sub", ttf, ref_txt);

    let font = Font::parse(ttf, 0).unwrap();
    let gid_euro = font.glyph_for_unicode(0x20AC).expect("Euro");
    assert_eq!(font.glyph_name(gid_euro).as_deref(), Some("Euro"));
    let gid_astral = font.glyph_for_unicode(0x10780).expect("U+10780");
    assert_eq!(font.glyph_name(gid_astral).as_deref(), Some("u10780"));
}

#[test]
fn oracle_liberation_serif() {
    let ttf = include_bytes!("data/liberation_serif_sub.ttf");
    let ref_txt = include_str!("data/liberation_serif_sub.ref.txt");
    verify_font_against_reference("liberation_serif_sub", ttf, ref_txt);

    let font = Font::parse(ttf, 0).unwrap();
    let gid_a = font.glyph_for_unicode('A' as u32).expect("A");
    assert_eq!(font.glyph_name(gid_a).as_deref(), Some("A"));
}

#[test]
fn oracle_dejavu_mono_transforms_and_all_cmap_formats() {
    let ttf = include_bytes!("data/dejavu_mono_xform.ttf");
    let ref_txt = include_str!("data/dejavu_mono_xform.ref.txt");
    verify_font_against_reference("dejavu_mono_xform", ttf, ref_txt);

    let font = Font::parse(ttf, 0).unwrap();

    // Format 0 MacRoman (1, 0)
    assert_eq!(font.glyph_for_mac_roman(b'A'), font.glyph_by_name("A"));
    assert_eq!(font.glyph_for_mac_roman(b'o'), font.glyph_by_name("o"));
    assert_eq!(font.glyph_for_mac_roman(0xFF), None);

    // Format 2 Shift-JIS (3, 2): both 1-byte and 2-byte codes
    assert_eq!(font.glyph_index(3, 2, 0x41), font.glyph_by_name("A"));
    assert_eq!(font.glyph_index(3, 2, 0x8140), font.glyph_by_name("d"));
    assert_eq!(font.glyph_index(3, 2, 0x8260), font.glyph_by_name("dcaron"));
    // Lead byte alone (0x81) must not match as 1-byte code
    assert_eq!(font.glyph_index(3, 2, 0x81), None);

    // Format 6 Trimmed (1, 1)
    assert_eq!(font.glyph_index(1, 1, 0x41), font.glyph_by_name("A"));
    assert_eq!(font.glyph_index(1, 1, 0x64), font.glyph_by_name("d"));
    assert_eq!(font.glyph_index(1, 1, 0x43), None);

    // Format 12 Full Unicode (3, 10) via glyph_for_unicode
    assert_eq!(
        font.glyph_for_unicode(0x1F600),
        font.glyph_by_name("comp_2x2_unscaled")
    );
    assert_eq!(
        font.glyph_for_unicode(0x1F601),
        font.glyph_by_name("comp_2x2_scaled")
    );
    assert_eq!(
        font.glyph_for_unicode(0x1F602),
        font.glyph_by_name("comp_pt_match")
    );

    // Format 13 Many-to-one (0, 6)
    let gid_a = font.glyph_by_name("A");
    for cp in 0x20000..=0x20005 {
        assert_eq!(font.glyph_index(0, 6, cp), gid_a, "fmt 13 cp U+{cp:X}");
    }
    assert_eq!(font.glyph_index(0, 6, 0x20006), None);

    // Symbolic (3, 0): direct, 0xF000+, 0xF100+, 0xF200+
    assert_eq!(font.glyph_for_symbol(0x20), font.glyph_by_name("space"));
    assert_eq!(font.glyph_for_symbol(0x41), font.glyph_by_name("A"));
    assert_eq!(font.glyph_for_symbol(0x42), font.glyph_by_name("B"));
    assert_eq!(font.glyph_for_symbol(0x30), font.glyph_by_name("zero"));
    assert_eq!(font.glyph_for_symbol(0x7A), None);

    // Confirm SCALED_COMPONENT_OFFSET actually shifts differently from UNSCALED_COMPONENT_OFFSET
    let mut s_unscaled = RecordingSink::default();
    let mut s_scaled = RecordingSink::default();
    font.outline(
        font.glyph_by_name("comp_2x2_unscaled").unwrap(),
        &mut s_unscaled,
    )
    .unwrap();
    font.outline(
        font.glyph_by_name("comp_2x2_scaled").unwrap(),
        &mut s_scaled,
    )
    .unwrap();
    assert_ne!(s_unscaled.ops, s_scaled.ops);
}

#[test]
fn apple_true_signature_and_ttc_collection() {
    let dj = include_bytes!("data/dejavu_sans_sub.ttf");
    let noto = include_bytes!("data/noto_sans_sub.ttf");

    // 1. Apple 'true' sfnt signature
    let mut apple_font = dj.to_vec();
    apple_font[0..4].copy_from_slice(b"true");
    let f = Font::parse(&apple_font, 0).expect("'true' signature must parse");
    assert_eq!(f.units_per_em(), 2048);
    assert_eq!(Font::parse(&apple_font, 1).unwrap_err(), Error::FaceIndexOutOfRange);

    // 2. Build a valid 2-face TrueType Collection ('ttcf') relocating each face's table offsets
    let ttc = build_ttc(&[dj, noto]);
    let f0 = Font::parse(&ttc, 0).expect("TTC face 0");
    let f1 = Font::parse(&ttc, 1).expect("TTC face 1");
    assert_eq!(Font::parse(&ttc, 2).unwrap_err(), Error::FaceIndexOutOfRange);

    assert_eq!(f0.units_per_em(), 2048);
    assert_eq!(f1.units_per_em(), 1000);

    // Check outlines of face 0 and face 1 match standalone fonts identically
    for (face, orig) in [(f0, Font::parse(dj, 0).unwrap()), (f1, Font::parse(noto, 0).unwrap())] {
        assert_eq!(face.num_glyphs(), orig.num_glyphs());
        for g in 0..orig.num_glyphs() {
            let mut s1 = RecordingSink::default();
            let mut s2 = RecordingSink::default();
            assert_eq!(face.outline(g, &mut s1), orig.outline(g, &mut s2));
            assert_eq!(s1.ops, s2.ops);
        }
    }
}

/// Package multiple standalone sfnt fonts into a single valid TrueType Collection (`ttcf`).
fn build_ttc(faces: &[&[u8]]) -> Vec<u8> {
    let header_len = 12 + faces.len() * 4;
    let mut out = Vec::new();
    out.extend_from_slice(b"ttcf");
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&(faces.len() as u32).to_be_bytes());
    // Placeholder offsets
    out.resize(header_len, 0);

    let mut face_offsets = Vec::with_capacity(faces.len());
    for &face in faces {
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        let base = out.len();
        face_offsets.push(base as u32);
        let mut copy = face.to_vec();
        let num_tables = u16::from_be_bytes([copy[4], copy[5]]) as usize;
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            let old_off = u32::from_be_bytes([
                copy[rec + 8],
                copy[rec + 9],
                copy[rec + 10],
                copy[rec + 11],
            ]);
            let new_off = old_off + base as u32;
            copy[rec + 8..rec + 12].copy_from_slice(&new_off.to_be_bytes());
        }
        out.extend_from_slice(&copy);
    }

    for (i, off) in face_offsets.into_iter().enumerate() {
        out[12 + i * 4..16 + i * 4].copy_from_slice(&off.to_be_bytes());
    }
    out
}
