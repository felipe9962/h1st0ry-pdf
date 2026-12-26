//! Unit/integration tests for hand-built minimal fonts covering OpenType edge cases
//! and broken PDF-embedded subset quirks.

use h1_ttf::{Error, Font, OutlineSink};

#[derive(Debug, Clone, PartialEq)]
enum Op {
    M(f32, f32),
    L(f32, f32),
    Q(f32, f32, f32, f32),
    Z,
}

#[derive(Default)]
struct Sink {
    ops: Vec<Op>,
}

impl OutlineSink for Sink {
    fn move_to(&mut self, x: f32, y: f32) {
        self.ops.push(Op::M(x, y));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.ops.push(Op::L(x, y));
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.ops.push(Op::Q(cx, cy, x, y));
    }
    fn close(&mut self) {
        self.ops.push(Op::Z);
    }
}

/// Minimal sfnt builder for tests.
fn build_sfnt(sig: [u8; 4], tables: &[([u8; 4], &[u8])]) -> Vec<u8> {
    let num = tables.len() as u16;
    let mut out = Vec::new();
    out.extend_from_slice(&sig);
    out.extend_from_slice(&num.to_be_bytes());
    // Intentionally bogus searchRange/entrySelector/rangeShift to test tolerance
    out.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE]);

    let dir_end = 12 + tables.len() * 16;
    let mut data_offset = dir_end;
    let mut offsets = Vec::with_capacity(tables.len());
    for (_, bytes) in tables {
        offsets.push(data_offset);
        data_offset += bytes.len();
        while !data_offset.is_multiple_of(4) {
            data_offset += 1;
        }
    }

    for (i, (tag, bytes)) in tables.iter().enumerate() {
        out.extend_from_slice(tag);
        // Deliberately wrong checksum
        out.extend_from_slice(&0x1234_5678u32.to_be_bytes());
        out.extend_from_slice(&(offsets[i] as u32).to_be_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    }

    for (_, bytes) in tables {
        out.extend_from_slice(bytes);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    }
    out
}

fn make_head(upem: u16, loca_fmt: i16) -> Vec<u8> {
    let mut h = vec![0u8; 54];
    h[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    h[18..20].copy_from_slice(&upem.to_be_bytes());
    h[50..52].copy_from_slice(&loca_fmt.to_be_bytes());
    h
}

fn make_maxp(num_glyphs: u16) -> Vec<u8> {
    let mut m = vec![0u8; 6];
    m[0..4].copy_from_slice(&0x0000_5000u32.to_be_bytes());
    m[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
    m
}

fn make_hhea(asc: i16, desc: i16, num_hmetrics: u16) -> Vec<u8> {
    let mut h = vec![0u8; 36];
    h[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    h[4..6].copy_from_slice(&asc.to_be_bytes());
    h[6..8].copy_from_slice(&desc.to_be_bytes());
    h[34..36].copy_from_slice(&num_hmetrics.to_be_bytes());
    h
}

fn make_os2(typo_asc: i16, typo_desc: i16) -> Vec<u8> {
    let mut o = vec![0u8; 78];
    o[68..70].copy_from_slice(&typo_asc.to_be_bytes());
    o[70..72].copy_from_slice(&typo_desc.to_be_bytes());
    o
}

/// Build a simple triangle glyph: (0,0) -> (100,0) -> (50,100), all on-curve.
fn make_triangle_glyph() -> Vec<u8> {
    let mut g = Vec::new();
    g.extend_from_slice(&1i16.to_be_bytes()); // 1 contour
    g.extend_from_slice(&0i16.to_be_bytes()); // xMin
    g.extend_from_slice(&0i16.to_be_bytes()); // yMin
    g.extend_from_slice(&100i16.to_be_bytes()); // xMax
    g.extend_from_slice(&100i16.to_be_bytes()); // yMax
    g.extend_from_slice(&2u16.to_be_bytes()); // endPtsOfContours[0] = 2 (3 points)
    g.extend_from_slice(&0u16.to_be_bytes()); // instructionLength = 0
    // Flags:
    // pt0: (0,0) on-curve, x_same, y_same -> 0x01 | 0x10 | 0x20 = 0x31
    // pt1: (+100, 0) on-curve, x_short+, y_same -> 0x01 | 0x02 | 0x10 | 0x20 = 0x33
    // pt2: (-50, +100) on-curve, x_short-, y_short+ -> 0x01 | 0x02 | 0x04 | 0x20 = 0x27
    g.extend_from_slice(&[0x31, 0x33, 0x27]);
    // x coords: pt1 (+100), pt2 (-50)
    g.extend_from_slice(&[100, 50]);
    // y coords: pt2 (+100)
    g.extend_from_slice(&[100]);
    if g.len() % 2 != 0 {
        g.push(0); // even alignment for short loca
    }
    g
}

fn make_short_loca(offsets: &[usize]) -> Vec<u8> {
    let mut out = Vec::with_capacity(offsets.len() * 2);
    for &o in offsets {
        out.extend_from_slice(&((o / 2) as u16).to_be_bytes());
    }
    out
}

fn make_long_loca(offsets: &[usize]) -> Vec<u8> {
    let mut out = Vec::with_capacity(offsets.len() * 4);
    for &o in offsets {
        out.extend_from_slice(&(o as u32).to_be_bytes());
    }
    out
}

#[test]
fn otto_cff_font_table_access_and_no_glyf() {
    let head = make_head(1000, 0);
    let maxp = make_maxp(3);
    let hhea = make_hhea(800, -200, 2);
    let hmtx: Vec<u8> = [
        500u16.to_be_bytes(),
        10i16.to_be_bytes(),
        600u16.to_be_bytes(),
        20i16.to_be_bytes(),
        30i16.to_be_bytes(),
    ]
    .concat();
    let cff = b"FAKE_CFF_DATA_12345";

    let data = build_sfnt(
        *b"OTTO",
        &[
            (*b"CFF ", cff),
            (*b"head", &head),
            (*b"hhea", &hhea),
            (*b"hmtx", &hmtx),
            (*b"maxp", &maxp),
        ],
    );
    let font = Font::parse(&data, 0).expect("OTTO font must parse");
    assert!(!font.has_glyf());
    assert_eq!(font.units_per_em(), 1000);
    assert_eq!(font.num_glyphs(), 3);
    assert_eq!(font.table(b"CFF "), Some(&cff[..]));
    assert_eq!(font.advance_width(0), 500);
    assert_eq!(font.advance_width(1), 600);
    assert_eq!(font.advance_width(2), 600); // last advance repeats
    assert_eq!(font.left_side_bearing(2), 30);
    assert_eq!(font.ascender(), 800);
    assert_eq!(font.descender(), -200);
    assert_eq!(font.glyph_bbox(0), None);
    let mut sink = Sink::default();
    assert_eq!(font.outline(0, &mut sink), Err(Error::NoGlyfTable));
}

#[test]
fn missing_tables_and_fallbacks() {
    // Missing head + loca + glyf together -> parse fails
    let only_maxp = build_sfnt([0, 1, 0, 0], &[(*b"maxp", &make_maxp(4))]);
    assert_eq!(
        Font::parse(&only_maxp, 0).unwrap_err(),
        Error::MissingRequiredTables
    );

    // Missing head alone (still has loca + glyf): parses, upem defaults to 1000
    let tri = make_triangle_glyph();
    let loca = make_short_loca(&[0, tri.len()]);
    let no_head = build_sfnt([0, 1, 0, 0], &[(*b"glyf", &tri), (*b"loca", &loca)]);
    let f = Font::parse(&no_head, 0).expect("missing head with glyf+loca should parse");
    assert_eq!(f.units_per_em(), 1000);
    assert_eq!(f.num_glyphs(), 1);
    assert_eq!(f.ascender(), 0);
    assert_eq!(f.descender(), 0);
    assert!(f.cmap_subtables().is_empty());
    assert_eq!(f.glyph_for_unicode('A' as u32), None);
    assert_eq!(f.glyph_name(0), None);
    assert_eq!(f.glyph_by_name("A"), None);
    let mut sink = Sink::default();
    assert_eq!(f.outline(0, &mut sink), Ok(true));
    assert_eq!(
        sink.ops,
        vec![
            Op::M(0.0, 0.0),
            Op::L(100.0, 0.0),
            Op::L(50.0, 100.0),
            Op::L(0.0, 0.0),
            Op::Z,
        ]
    );

    // head.unitsPerEm == 0 -> falls back to 1000; OS/2 ascender/descender fallback when hhea missing
    let head0 = make_head(0, 0);
    let os2 = make_os2(750, -250);
    let f2_bytes = build_sfnt([0, 1, 0, 0], &[(*b"OS/2", &os2), (*b"head", &head0)]);
    let f2 = Font::parse(&f2_bytes, 0).unwrap();
    assert_eq!(f2.units_per_em(), 1000);
    assert_eq!(f2.ascender(), 750);
    assert_eq!(f2.descender(), -250);
}

#[test]
fn wrong_index_to_loc_format_and_maxp_disagreement() {
    let tri = make_triangle_glyph();
    let glyf = [tri.as_slice(), tri.as_slice()].concat();

    // 1. Short loca, but head wrongly claims Long (1)
    let short_loca = make_short_loca(&[0, tri.len(), glyf.len()]);
    let data = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &glyf),
            (*b"head", &make_head(2048, 1)), // wrong: says Long!
            (*b"loca", &short_loca),
            (*b"maxp", &make_maxp(2)),
        ],
    );
    let f = Font::parse(&data, 0).unwrap();
    assert_eq!(f.num_glyphs(), 2);
    let mut s = Sink::default();
    assert_eq!(f.outline(1, &mut s), Ok(true));
    assert_eq!(s.ops.len(), 5);

    // 2. Long loca, but head wrongly claims Short (0)
    let long_loca = make_long_loca(&[0, tri.len(), glyf.len()]);
    let data2 = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &glyf),
            (*b"head", &make_head(2048, 0)), // wrong: says Short!
            (*b"loca", &long_loca),
            (*b"maxp", &make_maxp(2)),
        ],
    );
    let f2 = Font::parse(&data2, 0).unwrap();
    assert_eq!(f2.num_glyphs(), 2);
    let mut s2 = Sink::default();
    assert_eq!(f2.outline(1, &mut s2), Ok(true));
    assert_eq!(s2.ops.len(), 5);

    // 3. maxp claims 10 glyphs, but loca only has 2 -> num_glyphs uses the smaller (2)
    let data3 = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &glyf),
            (*b"head", &make_head(2048, 0)),
            (*b"loca", &short_loca),
            (*b"maxp", &make_maxp(10)),
        ],
    );
    let f3 = Font::parse(&data3, 0).unwrap();
    assert_eq!(f3.num_glyphs(), 2);

    // 4. Truncated Long loca whose length happens to equal (maxp + 1) * 2
    // maxp = 5 -> short_len = 12, long_len = 24; provide 12 bytes of Long offsets [0, tri.len(), glyf.len()]
    let trunc_long = make_long_loca(&[0, tri.len(), glyf.len()]);
    assert_eq!(trunc_long.len(), (5 + 1) * 2);
    let data4 = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &glyf),
            (*b"head", &make_head(2048, 1)),
            (*b"loca", &trunc_long),
            (*b"maxp", &make_maxp(5)),
        ],
    );
    let f4 = Font::parse(&data4, 0).unwrap();
    assert_eq!(f4.num_glyphs(), 2);
    let mut s4 = Sink::default();
    assert_eq!(f4.outline(1, &mut s4), Ok(true));
    assert_eq!(s4.ops.len(), 5);
}

#[test]
fn broken_loca_and_truncated_glyf() {
    let tri = make_triangle_glyph();

    // Non-monotonic loca: glyph 0 = [0..tri.len()], glyph 1 = [tri.len()..4] (backwards!),
    // glyph 2 = [4..9999] (past glyf!)
    let loca = make_long_loca(&[0, tri.len(), 4, 9999]);
    let data = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &tri),
            (*b"head", &make_head(1000, 1)),
            (*b"loca", &loca),
            (*b"maxp", &make_maxp(3)),
        ],
    );
    let f = Font::parse(&data, 0).unwrap();
    let mut s = Sink::default();
    assert_eq!(f.outline(0, &mut s), Ok(true));
    s.ops.clear();
    assert_eq!(f.outline(1, &mut s), Ok(false));
    assert_eq!(f.outline(2, &mut s), Ok(false));

    // Truncated glyf mid-contour: 2 contours (3 pts + 3 pts = 6 pts), truncated during contour 2's Y coords
    let mut two_contour = Vec::new();
    two_contour.extend_from_slice(&2i16.to_be_bytes());
    two_contour.extend_from_slice(&[0u8; 8]); // bbox
    two_contour.extend_from_slice(&2u16.to_be_bytes()); // endPt 0 = 2
    two_contour.extend_from_slice(&5u16.to_be_bytes()); // endPt 1 = 5
    two_contour.extend_from_slice(&0u16.to_be_bytes()); // instructions = 0
    // 6 flags: all on-curve, x_short+, y_short+ (0x01|0x02|0x04|0x10|0x20 = 0x37)
    two_contour.extend_from_slice(&[0x37; 6]);
    // 6 x bytes
    two_contour.extend_from_slice(&[10, 20, 30, 10, 20, 30]);
    // Only 4 y bytes (contour 0 is complete [pts 0..=2], contour 1 is truncated!)
    two_contour.extend_from_slice(&[5, 15, 25, 5]);
    let loca2 = make_long_loca(&[0, two_contour.len()]);
    let data2 = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &two_contour),
            (*b"head", &make_head(1000, 1)),
            (*b"loca", &loca2),
            (*b"maxp", &make_maxp(1)),
        ],
    );
    let f2 = Font::parse(&data2, 0).unwrap();
    let mut s2 = Sink::default();
    // Emits the complete first contour cleanly without panicking
    assert_eq!(f2.outline(0, &mut s2), Ok(true));
    assert_eq!(s2.ops.iter().filter(|op| **op == Op::Z).count(), 1);

    // Hostile glyph claiming 32767 contours with only 10 bytes
    let mut hostile = Vec::new();
    hostile.extend_from_slice(&32767i16.to_be_bytes());
    hostile.extend_from_slice(&[0u8; 8]);
    let loca3 = make_long_loca(&[0, hostile.len()]);
    let data3 = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &hostile),
            (*b"head", &make_head(1000, 1)),
            (*b"loca", &loca3),
            (*b"maxp", &make_maxp(1)),
        ],
    );
    let f3 = Font::parse(&data3, 0).unwrap();
    let mut s3 = Sink::default();
    assert_eq!(f3.outline(0, &mut s3), Ok(false));
}

#[test]
fn self_referencing_cyclic_and_exponential_dag_composites() {
    // Glyph 0: simple triangle
    // Glyph 1: self-referencing composite (1 -> 1)
    // Glyph 2: mutual cycle (2 -> 3)
    // Glyph 3: mutual cycle (3 -> 2)
    // Glyphs 4..28: exponential DAG (each references next glyph twice -> 2^24 leaves without budget!)
    let tri = make_triangle_glyph();

    let make_comp = |children: &[u16]| -> Vec<u8> {
        let mut g = Vec::new();
        g.extend_from_slice(&(-1i16).to_be_bytes());
        g.extend_from_slice(&[0u8; 8]);
        for (i, &cid) in children.iter().enumerate() {
            let mut flags = 0x0002u16; // ARGS_ARE_XY_VALUES (byte)
            if i + 1 < children.len() {
                flags |= 0x0020; // MORE_COMPONENTS
            }
            g.extend_from_slice(&flags.to_be_bytes());
            g.extend_from_slice(&cid.to_be_bytes());
            g.extend_from_slice(&[0u8, 0u8]);
        }
        g
    };

    let mut glyphs: Vec<Vec<u8>> = vec![
        tri,
        make_comp(&[1]),    // gid 1 -> 1
        make_comp(&[3]),    // gid 2 -> 3
        make_comp(&[2]),    // gid 3 -> 2
    ];
    for gid in 4u16..28 {
        let target = if gid == 27 { 0 } else { gid + 1 };
        glyphs.push(make_comp(&[target, target]));
    }

    let mut glyf = Vec::new();
    let mut offsets = vec![0usize];
    for g in &glyphs {
        glyf.extend_from_slice(g);
        offsets.push(glyf.len());
    }
    let loca = make_long_loca(&offsets);
    let data = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &glyf),
            (*b"head", &make_head(1000, 1)),
            (*b"loca", &loca),
            (*b"maxp", &make_maxp(glyphs.len() as u16)),
        ],
    );
    let f = Font::parse(&data, 0).unwrap();

    // Self-cycle and mutual cycle terminate cleanly with empty outline
    let mut s = Sink::default();
    assert_eq!(f.outline(1, &mut s), Ok(false));
    assert_eq!(f.outline(2, &mut s), Ok(false));
    assert_eq!(f.outline(3, &mut s), Ok(false));

    // Exponential DAG terminates rapidly thanks to component/point budget
    s.ops.clear();
    let _ = f.outline(4, &mut s).unwrap();
    assert!(s.ops.len() < 10_000);
}

#[test]
fn simple_glyph_off_curve_starts_and_all_off_curve() {
    // Contour 0: [off(0,100), on(100,100), on(100,0)] -> starts at last on-curve (100,0)
    // Contour 1: [off(0,0), off(100,0), off(50,100)] -> all off-curve, starts at mid((50,100),(0,0))=(25,50)
    let mut g = Vec::new();
    g.extend_from_slice(&2i16.to_be_bytes());
    g.extend_from_slice(&[0u8; 8]);
    g.extend_from_slice(&2u16.to_be_bytes()); // c0: pts 0..=2
    g.extend_from_slice(&5u16.to_be_bytes()); // c1: pts 3..=5
    g.extend_from_slice(&0u16.to_be_bytes()); // instr = 0
    // Use 16-bit deltas (short=0, same=0) for clarity; on_curve bit = 0x01
    let flags: [u8; 6] = [0x00, 0x01, 0x01, 0x00, 0x00, 0x00];
    g.extend_from_slice(&flags);
    // x deltas: 0, +100, 0, -100, +100, -50
    for dx in [0i16, 100, 0, -100, 100, -50] {
        g.extend_from_slice(&dx.to_be_bytes());
    }
    // y deltas: +100, 0, -100, 0, 0, +100
    for dy in [100i16, 0, -100, 0, 0, 100] {
        g.extend_from_slice(&dy.to_be_bytes());
    }

    let loca = make_long_loca(&[0, g.len()]);
    let data = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &g),
            (*b"head", &make_head(1000, 1)),
            (*b"loca", &loca),
            (*b"maxp", &make_maxp(1)),
        ],
    );
    let f = Font::parse(&data, 0).unwrap();
    let mut s = Sink::default();
    assert_eq!(f.outline(0, &mut s), Ok(true));
    assert_eq!(
        s.ops,
        vec![
            // Contour 0
            Op::M(100.0, 0.0),
            Op::Q(0.0, 100.0, 100.0, 100.0),
            Op::L(100.0, 0.0),
            Op::Z,
            // Contour 1 (all off-curve)
            Op::M(25.0, 50.0),
            Op::Q(0.0, 0.0, 50.0, 0.0),
            Op::Q(100.0, 0.0, 75.0, 50.0),
            Op::Q(50.0, 100.0, 25.0, 50.0),
            Op::Z,
        ]
    );
}

#[test]
fn cmap_format4_quirks_format10_and_hostile_format12() {
    // Subtable 0: (3, 1) Format 4 with:
    //   seg 0: 0x0041..=0x0042, idDelta=0, idRangeOffset=9999 (runs past table -> None!)
    //   seg 1: 0x0050..=0x0050, idDelta=10, idRangeOffset=0 (maps 'P' -> 0x5A = 90)
    //   seg 2: 0xFFFF..=0xFFFF, idDelta=1, idRangeOffset=0 (0xFFFF + 1 wraps to 0 -> None!)
    let mut fmt4 = Vec::new();
    fmt4.extend_from_slice(&4u16.to_be_bytes()); // format
    fmt4.extend_from_slice(&40u16.to_be_bytes()); // length
    fmt4.extend_from_slice(&0u16.to_be_bytes()); // language
    fmt4.extend_from_slice(&6u16.to_be_bytes()); // segCountX2 (3 segments)
    fmt4.extend_from_slice(&[0u8; 6]); // searchRange/entrySelector/rangeShift
    for v in [0x0042u16, 0x0050, 0xFFFF] {
        fmt4.extend_from_slice(&v.to_be_bytes());
    }
    fmt4.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
    for v in [0x0041u16, 0x0050, 0xFFFF] {
        fmt4.extend_from_slice(&v.to_be_bytes());
    }
    for v in [0i16, 10, 1] {
        fmt4.extend_from_slice(&v.to_be_bytes());
    }
    for v in [9999u16, 0, 0] {
        fmt4.extend_from_slice(&v.to_be_bytes());
    }

    // Subtable 1: (0, 3) Format 10 trimmed 32-bit array starting at U+1F300 with 3 entries [0, 7, 8]
    let mut fmt10 = Vec::new();
    fmt10.extend_from_slice(&10u16.to_be_bytes());
    fmt10.extend_from_slice(&0u16.to_be_bytes());
    fmt10.extend_from_slice(&26u32.to_be_bytes());
    fmt10.extend_from_slice(&0u32.to_be_bytes());
    fmt10.extend_from_slice(&0x1F300u32.to_be_bytes());
    fmt10.extend_from_slice(&3u32.to_be_bytes());
    for g in [0u16, 7, 8] {
        fmt10.extend_from_slice(&g.to_be_bytes());
    }

    // Subtable 2: (3, 10) Format 12 claiming 0xFFFF_FFFF (4 billion) groups with only 1 group present!
    let mut fmt12 = Vec::new();
    fmt12.extend_from_slice(&12u16.to_be_bytes());
    fmt12.extend_from_slice(&0u16.to_be_bytes());
    fmt12.extend_from_slice(&28u32.to_be_bytes());
    fmt12.extend_from_slice(&0u32.to_be_bytes());
    fmt12.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes()); // attacker-controlled huge count!
    fmt12.extend_from_slice(&0x10000u32.to_be_bytes());
    fmt12.extend_from_slice(&0x10005u32.to_be_bytes());
    fmt12.extend_from_slice(&42u32.to_be_bytes());

    // Subtable 3: (0, 5) Format 14 (should be ignored cleanly)
    let mut fmt14 = Vec::new();
    fmt14.extend_from_slice(&14u16.to_be_bytes());
    fmt14.extend_from_slice(&10u32.to_be_bytes());
    fmt14.extend_from_slice(&0u32.to_be_bytes());

    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&4u16.to_be_bytes()); // numTables
    let off0 = 4 + 4 * 8;
    let off1 = off0 + fmt4.len();
    let off2 = off1 + fmt10.len();
    let off3 = off2 + fmt12.len();
    for (pid, eid, off) in [
        (3u16, 1u16, off0),
        (0, 3, off1),
        (3, 10, off2),
        (0, 5, off3),
    ] {
        cmap.extend_from_slice(&pid.to_be_bytes());
        cmap.extend_from_slice(&eid.to_be_bytes());
        cmap.extend_from_slice(&(off as u32).to_be_bytes());
    }
    cmap.extend_from_slice(&fmt4);
    cmap.extend_from_slice(&fmt10);
    cmap.extend_from_slice(&fmt12);
    cmap.extend_from_slice(&fmt14);

    let data = build_sfnt(
        [0, 1, 0, 0],
        &[(*b"cmap", &cmap), (*b"head", &make_head(1000, 0))],
    );
    let f = Font::parse(&data, 0).unwrap();

    // Format 4 quirks
    assert_eq!(f.glyph_index(3, 1, 0x0041), None); // idRangeOffset past table
    assert_eq!(f.glyph_index(3, 1, 0x0050), Some(90));
    assert_eq!(f.glyph_index(3, 1, 0xFFFF), None); // wraps to 0 without debug overflow

    // Format 10
    assert_eq!(f.glyph_index(0, 3, 0x1F300), None); // gid 0 -> None
    assert_eq!(f.glyph_index(0, 3, 0x1F301), Some(7));
    assert_eq!(f.glyph_index(0, 3, 0x1F302), Some(8));
    assert_eq!(f.glyph_index(0, 3, 0x1F303), None);

    // Hostile Format 12 clamped safely and still works for its present group
    assert_eq!(f.glyph_for_unicode(0x10000), Some(42));
    assert_eq!(f.glyph_for_unicode(0x10005), Some(47));
    assert_eq!(f.glyph_for_unicode(0x10006), None);

    // Format 14 ignored
    assert_eq!(f.glyph_index(0, 5, 0x0041), None);
}

#[test]
fn post_formats_1_2_25_3_and_truncated_hmtx() {
    // post format 1.0
    let mut post1 = vec![0u8; 32];
    post1[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    let f1_bytes = build_sfnt(
        [0, 1, 0, 0],
        &[(*b"head", &make_head(1000, 0)), (*b"post", &post1)],
    );
    let f1 = Font::parse(&f1_bytes, 0).unwrap();
    assert_eq!(f1.glyph_name(0).as_deref(), Some(".notdef"));
    assert_eq!(f1.glyph_name(3).as_deref(), Some("space"));
    assert_eq!(f1.glyph_name(36).as_deref(), Some("A"));
    assert_eq!(f1.glyph_name(257).as_deref(), Some("dcroat"));
    assert_eq!(f1.glyph_name(258), None);
    assert_eq!(f1.glyph_by_name("A"), Some(36));
    assert_eq!(f1.glyph_by_name("dcroat"), Some(257));
    assert_eq!(f1.glyph_by_name("nonexistent"), None);

    // post format 2.5: gid 0 -> offset 0 (.notdef), gid 1 -> offset +35 (idx 36 = "A"), gid 2 -> offset -2 (idx 0 = ".notdef")
    let mut post25 = vec![0u8; 34 + 3];
    post25[0..4].copy_from_slice(&0x0002_5000u32.to_be_bytes());
    post25[32..34].copy_from_slice(&3u16.to_be_bytes());
    post25[34] = 0u8;
    post25[35] = 35i8 as u8;
    post25[36] = (-2i8) as u8;
    let f25_bytes = build_sfnt(
        [0, 1, 0, 0],
        &[(*b"head", &make_head(1000, 0)), (*b"post", &post25)],
    );
    let f25 = Font::parse(&f25_bytes, 0).unwrap();
    assert_eq!(f25.glyph_name(0).as_deref(), Some(".notdef"));
    assert_eq!(f25.glyph_name(1).as_deref(), Some("A"));
    assert_eq!(f25.glyph_name(2).as_deref(), Some(".notdef"));
    assert_eq!(f25.glyph_by_name("A"), Some(1));
    assert_eq!(f25.glyph_by_name(".notdef"), Some(0)); // lowest gid wins

    // post format 3.0 -> None; truncated hmtx (declares 10 hmetrics, only 2 present)
    let mut post3 = vec![0u8; 32];
    post3[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
    let hmtx_short: Vec<u8> = [
        400u16.to_be_bytes(),
        5i16.to_be_bytes(),
        550u16.to_be_bytes(),
        (-12i16).to_be_bytes(),
    ]
    .concat();
    let f3_bytes = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"head", &make_head(1000, 0)),
            (*b"hhea", &make_hhea(800, -200, 10)),
            (*b"hmtx", &hmtx_short),
            (*b"maxp", &make_maxp(10)),
            (*b"post", &post3),
        ],
    );
    let f3 = Font::parse(&f3_bytes, 0).unwrap();
    assert_eq!(f3.glyph_name(0), None);
    assert_eq!(f3.glyph_by_name("A"), None);
    assert_eq!(f3.advance_width(0), 400);
    assert_eq!(f3.advance_width(1), 550);
    assert_eq!(f3.advance_width(5), 550); // repeats last available advance
    assert_eq!(f3.left_side_bearing(1), -12);
    assert_eq!(f3.left_side_bearing(5), 0); // missing -> 0, no panic
}

#[test]
fn unsorted_overlapping_and_clamped_tables() {
    let head = make_head(2048, 0);
    // Unsorted table order ("maxp" before "head"), plus a table whose declared length runs past EOF
    let mut data = build_sfnt(
        [0, 1, 0, 0],
        &[(*b"maxp", &make_maxp(5)), (*b"head", &head), (*b"CFF ", b"ABCDE")],
    );
    // Inflate CFF table's declared length way past EOF (record 2 is at offset 12 + 32 = 44)
    data[44 + 12..44 + 16].copy_from_slice(&999_999u32.to_be_bytes());

    let f = Font::parse(&data, 0).expect("unsorted and clamped tables must parse");
    assert_eq!(f.units_per_em(), 2048);
    assert_eq!(f.num_glyphs(), 5);
    let cff = f.table(b"CFF ").expect("clamped CFF table accessible");
    assert!(cff.starts_with(b"ABCDE"));
    assert!(cff.len() < 100);

    // Explicitly overlapping tables: point two records at the exact same offset range
    let mut overlap = build_sfnt(
        [0, 1, 0, 0],
        &[(*b"head", &head), (*b"XXXX", &[0u8; 4])],
    );
    // Copy head's offset+length into XXXX record so both tables overlap completely
    let head_off_len = overlap[12 + 8..12 + 16].to_vec();
    overlap[12 + 16 + 8..12 + 16 + 16].copy_from_slice(&head_off_len);
    let fo = Font::parse(&overlap, 0).expect("overlapping tables must parse");
    assert_eq!(fo.table(b"head"), fo.table(b"XXXX"));
}

#[test]
fn format4_id_range_offset_nonzero_and_real_ffff_segment() {
    // Segment 0: 0x0041..=0x0042, idDelta=+5, idRangeOffset points into glyphIdArray [0, 10]
    //   0x0041 -> raw_gid = 0 -> must return None (NOT 0 + 5 = 5!)
    //   0x0042 -> raw_gid = 10 -> 10 + 5 = 15 -> Some(15)
    // Segment 1: 0xFFFE..=0xFFFF, idDelta=+100, idRangeOffset=0
    //   0xFFFE -> 0xFFFE.wrapping_add(100) = 98
    //   0xFFFF -> 0xFFFF.wrapping_add(100) = 99
    let mut fmt4 = Vec::new();
    fmt4.extend_from_slice(&4u16.to_be_bytes());
    fmt4.extend_from_slice(&36u16.to_be_bytes());
    fmt4.extend_from_slice(&0u16.to_be_bytes());
    fmt4.extend_from_slice(&4u16.to_be_bytes()); // segCountX2 = 4 (2 segments)
    fmt4.extend_from_slice(&[0u8; 6]);
    for v in [0x0042u16, 0xFFFF] {
        fmt4.extend_from_slice(&v.to_be_bytes());
    }
    fmt4.extend_from_slice(&0u16.to_be_bytes());
    for v in [0x0041u16, 0xFFFE] {
        fmt4.extend_from_slice(&v.to_be_bytes());
    }
    for v in [5i16, 100] {
        fmt4.extend_from_slice(&v.to_be_bytes());
    }
    // idRangeOffset[0] is at byte 28; glyphIdArray starts at byte 32 -> iro = 4
    for v in [4u16, 0] {
        fmt4.extend_from_slice(&v.to_be_bytes());
    }
    for v in [0u16, 10] {
        fmt4.extend_from_slice(&v.to_be_bytes());
    }

    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&12u32.to_be_bytes());
    cmap.extend_from_slice(&fmt4);

    let data = build_sfnt(
        [0, 1, 0, 0],
        &[(*b"cmap", &cmap), (*b"head", &make_head(1000, 0))],
    );
    let f = Font::parse(&data, 0).unwrap();
    assert_eq!(f.glyph_for_unicode(0x0041), None);
    assert_eq!(f.glyph_for_unicode(0x0042), Some(15));
    assert_eq!(f.glyph_for_unicode(0xFFFE), Some(98));
    assert_eq!(f.glyph_for_unicode(0xFFFF), Some(99));
}

#[test]
fn nested_composite_local_point_matching_and_repeat_i16_min() {
    // Glyph 0: simple glyph with REPEAT_FLAG + i16::MIN delta (verify no debug overflow)
    //   2 contours: contour 0 = triangle [(0,0),(100,0),(50,100)], contour 1 = 1-point anchor (50, 150)
    let mut g0 = Vec::new();
    g0.extend_from_slice(&2i16.to_be_bytes());
    g0.extend_from_slice(&[0u8; 8]);
    g0.extend_from_slice(&2u16.to_be_bytes()); // contour 0 ends at pt 2
    g0.extend_from_slice(&3u16.to_be_bytes()); // contour 1 is single anchor pt 3
    g0.extend_from_slice(&0u16.to_be_bytes()); // instr = 0
    // Repeat flag: 4 on-curve points with 16-bit deltas (0x01 | 0x08 = 0x09, repeat 3 -> 4 flags)
    g0.extend_from_slice(&[0x09, 3]);
    for dx in [0i16, 100, -50, 0] {
        g0.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [0i16, 0, 100, 50] {
        g0.extend_from_slice(&dy.to_be_bytes());
    }

    // Glyph 1: small triangle [(0,0),(20,0),(10,20)] with an i16::MIN then +32768 roundtrip via two i16s?
    // Just test i16::MIN directly in glyph 4 separately; keep glyph 1 clean for exact coordinate check:
    let mut g1 = Vec::new();
    g1.extend_from_slice(&1i16.to_be_bytes());
    g1.extend_from_slice(&[0u8; 8]);
    g1.extend_from_slice(&2u16.to_be_bytes());
    g1.extend_from_slice(&0u16.to_be_bytes());
    g1.extend_from_slice(&[0x09, 2]); // 3 on-curve 16-bit delta pts
    for dx in [0i16, 20, -10] {
        g1.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [0i16, 0, 20] {
        g1.extend_from_slice(&dy.to_be_bytes());
    }

    // Glyph 2 (inner composite): g0 at (0,0) + g1 point-matched parent pt 3 (50,150) to child pt 0 (0,0)
    // So g1 lands at [(50,150), (70,150), (60,170)].
    let mut g2 = Vec::new();
    g2.extend_from_slice(&(-1i16).to_be_bytes());
    g2.extend_from_slice(&[0u8; 8]);
    g2.extend_from_slice(&(0x0002u16 | 0x0020).to_be_bytes()); // byte XY, MORE
    g2.extend_from_slice(&0u16.to_be_bytes());
    g2.extend_from_slice(&[0u8, 0u8]);
    g2.extend_from_slice(&0x0000u16.to_be_bytes()); // byte point match: parent=3, child=0
    g2.extend_from_slice(&1u16.to_be_bytes());
    g2.extend_from_slice(&[3u8, 0u8]);

    // Glyph 3 (outer composite): g1 at (0,0) [3 pts] + g2 shifted by (+10, +20)
    // Verifies g2's internal parent_pt=3 resolves against g2's OWN g0 (not outer's g1)!
    let mut g3 = Vec::new();
    g3.extend_from_slice(&(-1i16).to_be_bytes());
    g3.extend_from_slice(&[0u8; 8]);
    g3.extend_from_slice(&(0x0002u16 | 0x0020).to_be_bytes());
    g3.extend_from_slice(&1u16.to_be_bytes());
    g3.extend_from_slice(&[0u8, 0u8]);
    g3.extend_from_slice(&0x0002u16.to_be_bytes());
    g3.extend_from_slice(&2u16.to_be_bytes());
    g3.extend_from_slice(&[10u8, 20u8]);

    // Glyph 4: i16::MIN (-32768) deltas to test zero overflow in debug mode
    let mut g4 = Vec::new();
    g4.extend_from_slice(&1i16.to_be_bytes());
    g4.extend_from_slice(&[0u8; 8]);
    g4.extend_from_slice(&2u16.to_be_bytes());
    g4.extend_from_slice(&0u16.to_be_bytes());
    g4.extend_from_slice(&[0x09, 2]);
    for dx in [i16::MIN, i16::MIN, i16::MAX] {
        g4.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [i16::MIN, i16::MIN, i16::MAX] {
        g4.extend_from_slice(&dy.to_be_bytes());
    }

    let mut glyf = Vec::new();
    let mut offsets = vec![0usize];
    for g in [&g0, &g1, &g2, &g3, &g4] {
        glyf.extend_from_slice(g);
        offsets.push(glyf.len());
    }
    let loca = make_long_loca(&offsets);
    let data = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &glyf),
            (*b"head", &make_head(1000, 1)),
            (*b"loca", &loca),
            (*b"maxp", &make_maxp(5)),
        ],
    );
    let f = Font::parse(&data, 0).unwrap();

    // Verify g3 contains 3 contours (g1 + g0's triangle + g1-matched-at-(50+10,150+20)),
    // skipping g0's 1-point anchor contour during emission.
    let mut s = Sink::default();
    assert_eq!(f.outline(3, &mut s), Ok(true));
    assert_eq!(s.ops.iter().filter(|op| **op == Op::Z).count(), 3);
    assert!(s.ops.contains(&Op::M(60.0, 170.0)));
    assert!(s.ops.contains(&Op::L(80.0, 170.0)));
    assert!(s.ops.contains(&Op::L(70.0, 190.0)));

    // Verify i16::MIN glyph emits finite coordinates without overflow
    let mut s4 = Sink::default();
    assert_eq!(f.outline(4, &mut s4), Ok(true));
    assert_eq!(s4.ops[0], Op::M(-32768.0, -32768.0));
    assert_eq!(s4.ops[1], Op::L(-65536.0, -65536.0));
}

/// A glyph's numbers are counted from where the font says the glyph starts: the left side of its box less the
/// room before it. A font that leaves an outline at other numbers has it moved there, and a glyph made of
/// others takes its start from the one it names for that.
#[test]
fn a_glyph_is_drawn_from_where_the_font_says_it_starts() {
    let tri = make_triangle_glyph();
    // A glyph made of one other, moved ten units across, with the given flags beside those that say so.
    let made_of = |part: u16, more: u16, left: i16| -> Vec<u8> {
        let mut g = Vec::new();
        g.extend_from_slice(&(-1i16).to_be_bytes());
        for side in [left, 0, left + 100, 100] {
            g.extend_from_slice(&side.to_be_bytes());
        }
        g.extend_from_slice(&(0x0002u16 | more).to_be_bytes());
        g.extend_from_slice(&part.to_be_bytes());
        g.extend_from_slice(&[10u8, 0u8]);
        g
    };
    // 0: as most fonts have it. 1: thirty units of room the outline does not have. 2: made of 1 and taking
    // its measures. 3: made of 1 with its own. 4: no room given at all. 5: made of itself and taking its own.
    let glyphs = [tri.clone(), tri.clone(), made_of(1, 0x0200, 10), made_of(1, 0, 10), tri.clone(), made_of(5, 0x0200, 10)];
    let mut glyf = Vec::new();
    let mut offsets = vec![0];
    for g in &glyphs {
        glyf.extend_from_slice(g);
        offsets.push(glyf.len());
    }
    let hmtx: Vec<u8> = [(500u16, 0i16), (500, 30), (500, 0), (500, 10)].iter().flat_map(|(w, room)| [w.to_be_bytes(), room.to_be_bytes()].concat()).collect();
    let bytes = build_sfnt(
        [0, 1, 0, 0],
        &[
            (*b"glyf", &glyf),
            (*b"head", &make_head(1000, 0)),
            (*b"hhea", &make_hhea(800, -200, 6)),
            (*b"hmtx", &hmtx),
            (*b"loca", &make_short_loca(&offsets)),
            (*b"maxp", &make_maxp(6)),
        ],
    );
    let f = Font::parse(&bytes, 0).unwrap();
    let starts_at = |glyph: u16| {
        let mut sink = Sink::default();
        assert_eq!(f.outline(glyph, &mut sink), Ok(true), "glyph {glyph}");
        assert_eq!(sink.ops.len(), 5, "glyph {glyph}");
        match sink.ops[0] {
            Op::M(x, y) => {
                assert_eq!(sink.ops[1], Op::L(x + 100.0, y), "glyph {glyph}");
                assert_eq!(sink.ops[2], Op::L(x + 50.0, y + 100.0), "glyph {glyph}");
                (x, y)
            }
            _ => panic!("glyph {glyph} does not start with a move"),
        }
    };
    assert_eq!(starts_at(0), (0.0, 0.0));
    assert_eq!(starts_at(1), (30.0, 0.0));
    // The part's own start, and not the part's start again on top of where the part was laid.
    assert_eq!(starts_at(2), (40.0, 0.0));
    assert_eq!(starts_at(3), (10.0, 0.0));
    assert_eq!(starts_at(4), (0.0, 0.0));
    // Nothing to draw, and no end to look for either.
    let mut sink = Sink::default();
    assert_eq!(f.outline(5, &mut sink), Ok(false));
    assert_eq!(f.left_side_bearing(1), 30);
    assert_eq!(f.left_side_bearing(4), 0);
}
