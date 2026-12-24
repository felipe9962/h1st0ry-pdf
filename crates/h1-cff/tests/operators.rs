//! Hand-written unit and operator-level tests covering all CFF structures, Type 2 charstring
//! operator families, Type 1 container/dict/charstring features, sloppy PDF subsets, and limits.

use h1_cff::{CffFont, Error, OutlineSink, Type1Font, standard_encoding_name};

#[derive(Debug, Clone, PartialEq)]
enum Op {
    M(f32, f32),
    L(f32, f32),
    C(f32, f32, f32, f32, f32, f32),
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
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.ops.push(Op::C(x1, y1, x2, y2, x, y));
    }
    fn close(&mut self) {
        self.ops.push(Op::Z);
    }
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-3
}

fn assert_ops(got: &[Op], exp: &[Op]) {
    assert_eq!(got.len(), exp.len(), "len mismatch\ngot: {got:?}\nexp: {exp:?}");
    for (i, (g, e)) in got.iter().zip(exp.iter()).enumerate() {
        let ok = match (g, e) {
            (Op::M(a, b), Op::M(c, d)) | (Op::L(a, b), Op::L(c, d)) => approx(*a, *c) && approx(*b, *d),
            (Op::C(a, b, c, d, e1, f1), Op::C(g1, h1, i1, j1, k1, l1)) => {
                approx(*a, *g1)
                    && approx(*b, *h1)
                    && approx(*c, *i1)
                    && approx(*d, *j1)
                    && approx(*e1, *k1)
                    && approx(*f1, *l1)
            }
            (Op::Z, Op::Z) => true,
            _ => false,
        };
        assert!(ok, "op #{i} mismatch:\ngot: {g:?}\nexp: {e:?}");
    }
}

// ============================================================================
// Minimal CFF binary builder helpers for tests
// ============================================================================

fn push_dict_int(out: &mut Vec<u8>, v: i32) {
    if (-107..=107).contains(&v) {
        out.push((v + 139) as u8);
    } else if (108..=1131).contains(&v) {
        let x = v - 108;
        out.push((247 + x / 256) as u8);
        out.push((x % 256) as u8);
    } else if (-1131..=-108).contains(&v) {
        let x = -v - 108;
        out.push((251 + x / 256) as u8);
        out.push((x % 256) as u8);
    } else if (-32768..=32767).contains(&v) {
        out.push(28);
        out.extend_from_slice(&(v as i16).to_be_bytes());
    } else {
        out.push(29);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn push_cs_int(out: &mut Vec<u8>, v: i32) {
    if (-107..=107).contains(&v) {
        out.push((v + 139) as u8);
    } else if (108..=1131).contains(&v) {
        let x = v - 108;
        out.push((247 + x / 256) as u8);
        out.push((x % 256) as u8);
    } else if (-1131..=-108).contains(&v) {
        let x = -v - 108;
        out.push((251 + x / 256) as u8);
        out.push((x % 256) as u8);
    } else {
        out.push(28);
        out.extend_from_slice(&(v as i16).to_be_bytes());
    }
}

fn push_cs_fixed(out: &mut Vec<u8>, fixed_16_16: i32) {
    out.push(255);
    out.extend_from_slice(&fixed_16_16.to_be_bytes());
}

fn encode_index_with_offsize(items: &[&[u8]], off_size: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let count = items.len() as u16;
    out.extend_from_slice(&count.to_be_bytes());
    if count == 0 {
        return out;
    }
    out.push(off_size);
    let mut off = 1u32;
    let push_off = |buf: &mut Vec<u8>, val: u32| {
        let bytes = val.to_be_bytes();
        buf.extend_from_slice(&bytes[4 - off_size as usize..]);
    };
    push_off(&mut out, off);
    for it in items {
        off += it.len() as u32;
        push_off(&mut out, off);
    }
    for it in items {
        out.extend_from_slice(it);
    }
    out
}

fn encode_index(items: &[&[u8]]) -> Vec<u8> {
    let total: usize = items.iter().map(|s| s.len()).sum();
    let off_size = if total < 0xFF {
        1
    } else if total < 0xFFFF {
        2
    } else if total < 0xFF_FFFF {
        3
    } else {
        4
    };
    encode_index_with_offsize(items, off_size)
}

struct SimpleCffSpec<'a> {
    extra_hdr: &'a [u8],
    strings: &'a [&'a [u8]],
    global_subrs: &'a [&'a [u8]],
    local_subrs: &'a [&'a [u8]],
    charstrings: &'a [&'a [u8]],
    charset_predef: Option<usize>,
    charset_bytes: Option<&'a [u8]>,
    encoding_predef: Option<usize>,
    encoding_bytes: Option<&'a [u8]>,
    default_width_x: i32,
    nominal_width_x: i32,
    omit_private: bool,
    extra_top_dict: &'a [u8],
    index_off_size: Option<u8>,
}

impl<'a> Default for SimpleCffSpec<'a> {
    fn default() -> Self {
        Self {
            extra_hdr: &[],
            strings: &[],
            global_subrs: &[],
            local_subrs: &[],
            charstrings: &[],
            charset_predef: Some(0),
            charset_bytes: None,
            encoding_predef: Some(0),
            encoding_bytes: None,
            default_width_x: 0,
            nominal_width_x: 0,
            omit_private: false,
            extra_top_dict: &[],
            index_off_size: None,
        }
    }
}

fn build_simple_cff(spec: &SimpleCffSpec<'_>) -> Vec<u8> {
    let mk_idx = |items: &[&[u8]]| match spec.index_off_size {
        Some(os) => encode_index_with_offsize(items, os),
        None => encode_index(items),
    };

    let hdr_size = 4 + spec.extra_hdr.len();
    let name_idx = mk_idx(&[b"TestFont"]);
    let str_idx = mk_idx(spec.strings);
    let gsubr_idx = mk_idx(spec.global_subrs);
    let cs_idx = mk_idx(spec.charstrings);
    let lsubr_idx = if spec.local_subrs.is_empty() {
        Vec::new()
    } else {
        mk_idx(spec.local_subrs)
    };

    // Build Private DICT (fixed 5-byte ints for Subrs offset so size is constant)
    let mut priv_dict = Vec::new();
    if !spec.omit_private {
        push_dict_int(&mut priv_dict, spec.default_width_x);
        priv_dict.push(20);
        push_dict_int(&mut priv_dict, spec.nominal_width_x);
        priv_dict.push(21);
        if !spec.local_subrs.is_empty() {
            // Subrs starts immediately after priv_dict; reserve 5-byte int + op 19 (6 bytes)
            let subrs_rel = (priv_dict.len() + 6) as i32;
            priv_dict.push(29);
            priv_dict.extend_from_slice(&subrs_rel.to_be_bytes());
            priv_dict.push(19);
        }
    }

    // Build Top DICT with fixed 5-byte ints for offsets so length is invariant
    let make_top_dict = |cs_off: usize, charset_off: usize, enc_off: usize, priv_off: usize| {
        let mut td = Vec::new();
        td.extend_from_slice(spec.extra_top_dict);
        // CharStrings (17)
        td.push(29);
        td.extend_from_slice(&(cs_off as i32).to_be_bytes());
        td.push(17);
        // charset (15)
        td.push(29);
        td.extend_from_slice(&(charset_off as i32).to_be_bytes());
        td.push(15);
        // Encoding (16)
        td.push(29);
        td.extend_from_slice(&(enc_off as i32).to_be_bytes());
        td.push(16);
        // Private (18)
        if !spec.omit_private {
            td.push(29);
            td.extend_from_slice(&(priv_dict.len() as i32).to_be_bytes());
            td.push(29);
            td.extend_from_slice(&(priv_off as i32).to_be_bytes());
            td.push(18);
        }
        td
    };

    let dummy_td = make_top_dict(0, 0, 0, 0);
    let dummy_td_idx = mk_idx(&[&dummy_td]);

    let body_start = hdr_size + name_idx.len() + dummy_td_idx.len() + str_idx.len() + gsubr_idx.len();
    let mut cursor = body_start;

    let cs_off = cursor;
    cursor += cs_idx.len();

    let charset_off = if let Some(cb) = spec.charset_bytes {
        let off = cursor;
        cursor += cb.len();
        off
    } else {
        spec.charset_predef.unwrap_or(0)
    };

    let enc_off = if let Some(eb) = spec.encoding_bytes {
        let off = cursor;
        cursor += eb.len();
        off
    } else {
        spec.encoding_predef.unwrap_or(0)
    };

    let priv_off = cursor;

    let real_td = make_top_dict(cs_off, charset_off, enc_off, priv_off);
    let real_td_idx = mk_idx(&[&real_td]);
    assert_eq!(real_td_idx.len(), dummy_td_idx.len());

    let mut out = Vec::new();
    out.extend_from_slice(&[1, 0, hdr_size as u8, 4]);
    out.extend_from_slice(spec.extra_hdr);
    out.extend_from_slice(&name_idx);
    out.extend_from_slice(&real_td_idx);
    out.extend_from_slice(&str_idx);
    out.extend_from_slice(&gsubr_idx);
    out.extend_from_slice(&cs_idx);
    if let Some(cb) = spec.charset_bytes {
        out.extend_from_slice(cb);
    }
    if let Some(eb) = spec.encoding_bytes {
        out.extend_from_slice(eb);
    }
    out.extend_from_slice(&priv_dict);
    out.extend_from_slice(&lsubr_idx);
    out
}

// ============================================================================
// CFF structural tests: Header, INDEX offSize 1..4, BCD reals, Charsets, Encodings, CID
// ============================================================================

#[test]
fn cff_index_all_offset_sizes_and_bcd_real_matrix() {
    // BCD FontMatrix: [0.002, -0.5e-2, 1.25E1, 0.002, -10.5, 0]
    let mut td_extra = Vec::new();
    // 0.002 -> nibbles: 0 a 0 0 2 f
    td_extra.extend_from_slice(&[30, 0x0a, 0x00, 0x2f]);
    // -0.5E-2 -> nibbles: e 0 a 5 c 2 f -> e0 a5 c2 ff
    td_extra.extend_from_slice(&[30, 0xe0, 0xa5, 0xc2, 0xff]);
    // 1.25E1 -> nibbles: 1 a 2 5 b 1 f -> 1a 25 b1 ff
    td_extra.extend_from_slice(&[30, 0x1a, 0x25, 0xb1, 0xff]);
    // 0.002
    td_extra.extend_from_slice(&[30, 0x0a, 0x00, 0x2f]);
    // -10.5 -> e1 0a 5f
    td_extra.extend_from_slice(&[30, 0xe1, 0x0a, 0x5f]);
    // 0 (int)
    push_dict_int(&mut td_extra, 0);
    td_extra.extend_from_slice(&[12, 7]); // FontMatrix

    let cs0 = [14u8]; // endchar
    let mut cs1 = Vec::new();
    push_cs_int(&mut cs1, 10);
    push_cs_int(&mut cs1, 20);
    cs1.push(21); // rmoveto
    push_cs_int(&mut cs1, 100);
    cs1.push(6); // hlineto
    cs1.push(14); // endchar

    for off_size in 1u8..=4 {
        let data = build_simple_cff(&SimpleCffSpec {
            extra_hdr: &[0xAA, 0xBB], // hdrSize = 6
            strings: &[b"CustomGlyphName"],
            charstrings: &[&cs0, &cs1],
            charset_bytes: Some(&[0, 0x01, 0x87]), // Format 0: GID 1 -> SID 391 ("CustomGlyphName")
            extra_top_dict: &td_extra,
            index_off_size: Some(off_size),
            ..Default::default()
        });
        let font = CffFont::parse(&data).expect("parse cff");
        assert_eq!(font.num_glyphs(), 2);
        let m = font.font_matrix();
        assert!(approx(m[0], 0.002));
        assert!(approx(m[1], -0.005));
        assert!(approx(m[2], 12.5));
        assert!(approx(m[3], 0.002));
        assert!(approx(m[4], -10.5));
        assert!(approx(m[5], 0.0));
        assert_eq!(font.glyph_name(0).as_deref(), Some(".notdef"));
        assert_eq!(font.glyph_name(1).as_deref(), Some("CustomGlyphName"));
        assert_eq!(font.glyph_by_name("CustomGlyphName"), Some(1));
        let mut sink = Sink::default();
        font.outline(1, &mut sink).unwrap();
        assert_ops(&sink.ops, &[Op::M(10.0, 20.0), Op::L(110.0, 20.0), Op::Z]);
    }
}

#[test]
fn cff_predefined_and_custom_charsets_and_encodings() {
    let cs = [14u8];
    let cs_list: Vec<&[u8]> = vec![&cs; 6];

    // 1. Predefined Expert charset (1) + Expert encoding (1)
    let f_exp = CffFont::parse(&build_simple_cff(&SimpleCffSpec {
        charstrings: &cs_list,
        charset_predef: Some(1),
        encoding_predef: Some(1),
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(f_exp.glyph_name(0).as_deref(), Some(".notdef"));
    assert_eq!(f_exp.glyph_name(1).as_deref(), Some("space")); // SID 1
    assert_eq!(f_exp.glyph_name(2).as_deref(), Some("exclamsmall")); // SID 229
    assert_eq!(f_exp.glyph_name(3).as_deref(), Some("Hungarumlautsmall")); // SID 230
    assert_eq!(f_exp.glyph_by_code(0x20), Some(1)); // space
    assert_eq!(f_exp.glyph_by_code(0x21), Some(2)); // exclamsmall
    assert_eq!(f_exp.glyph_by_code(0x22), Some(3)); // Hungarumlautsmall
    assert_eq!(f_exp.glyph_by_code(0x00), None);

    // 2. Predefined ExpertSubset charset (2)
    let f_sub = CffFont::parse(&build_simple_cff(&SimpleCffSpec {
        charstrings: &cs_list,
        charset_predef: Some(2),
        encoding_predef: Some(1),
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(f_sub.glyph_name(1).as_deref(), Some("space")); // SID 1
    assert_eq!(f_sub.glyph_name(2).as_deref(), Some("dollaroldstyle")); // SID 231
    assert_eq!(f_sub.glyph_by_code(0x24), Some(2)); // dollaroldstyle

    // 3. Charset Format 1 + Custom Encoding Format 0 with supplement
    // Charset fmt 1: range starting SID 34 ('A'), nLeft=4 -> GID 1..=5 are A, B, C, D, E
    let charset_fmt1 = [1u8, 0, 34, 4];
    // Encoding fmt 0 | 0x80: nCodes=3 -> GID 1=65, GID 2=66, GID 3=67; nSups=2 -> (97 -> SID 34 'A'), (98 -> SID 38 'E')
    let enc_fmt0_sup = [0x80u8, 3, 65, 66, 67, 2, 97, 0, 34, 98, 0, 38];
    let f_f1 = CffFont::parse(&build_simple_cff(&SimpleCffSpec {
        charstrings: &cs_list,
        charset_bytes: Some(&charset_fmt1),
        encoding_bytes: Some(&enc_fmt0_sup),
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(f_f1.glyph_name(1).as_deref(), Some("A"));
    assert_eq!(f_f1.glyph_name(5).as_deref(), Some("E"));
    assert_eq!(f_f1.glyph_by_name("E"), Some(5));
    assert_eq!(f_f1.glyph_by_code(65), Some(1));
    assert_eq!(f_f1.glyph_by_code(66), Some(2));
    assert_eq!(f_f1.glyph_by_code(67), Some(3));
    assert_eq!(f_f1.glyph_by_code(97), Some(1)); // supplement -> A
    assert_eq!(f_f1.glyph_by_code(98), Some(5)); // supplement -> E
    assert_eq!(f_f1.glyph_by_code(68), None);

    // 4. Charset Format 2 + Custom Encoding Format 1 with supplement
    // Charset fmt 2: SID 388 ("Regular")..390 ("Semibold"), then SID 391 ("Extra1"), 392 ("Extra2")
    let charset_fmt2 = [2u8, 1, 132, 0, 4]; // 388 = 0x0184, nLeft=4 -> 388..=392
    // Encoding fmt 1 | 0x80: 1 range: first=10, nLeft=2 -> codes 10,11,12 -> GID 1,2,3; 1 sup: code 200 -> SID 392 (GID 5)
    let enc_fmt1_sup = [0x81u8, 1, 10, 2, 1, 200, 1, 136]; // 392 = 0x0188
    let f_f2 = CffFont::parse(&build_simple_cff(&SimpleCffSpec {
        strings: &[b"Extra1", b"Extra2"],
        charstrings: &cs_list,
        charset_bytes: Some(&charset_fmt2),
        encoding_bytes: Some(&enc_fmt1_sup),
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(f_f2.glyph_name(1).as_deref(), Some("Regular"));
    assert_eq!(f_f2.glyph_name(3).as_deref(), Some("Semibold"));
    assert_eq!(f_f2.glyph_name(4).as_deref(), Some("Extra1"));
    assert_eq!(f_f2.glyph_name(5).as_deref(), Some("Extra2"));
    assert_eq!(f_f2.glyph_by_code(10), Some(1));
    assert_eq!(f_f2.glyph_by_code(11), Some(2));
    assert_eq!(f_f2.glyph_by_code(12), Some(3));
    assert_eq!(f_f2.glyph_by_code(200), Some(5));
}

#[test]
fn cff_cid_fdselect_format0_and_format3_and_fd_font_matrix() {
    // Build a CID-keyed CFF with 2 FDs:
    // FD 0: FontMatrix [0.5 0 0 0.5 10 20], defaultWidthX=500, nominalWidthX=100, local subr 0 draws line (10,0)
    // FD 1: no FontMatrix (uses top matrix), defaultWidthX=1000, nominalWidthX=0, local subr 0 draws line (0,20)
    let build_cid = |fdselect_bytes: &[u8]| {
        let mut lsubr0 = Vec::new();
        push_cs_int(&mut lsubr0, 10);
        lsubr0.push(6); // hlineto
        lsubr0.push(11); // return
        let lsubr0_idx = encode_index(&[&lsubr0]);

        let mut lsubr1 = Vec::new();
        push_cs_int(&mut lsubr1, 20);
        lsubr1.push(7); // vlineto
        lsubr1.push(11); // return
        let lsubr1_idx = encode_index(&[&lsubr1]);

        let mut priv0 = Vec::new();
        push_dict_int(&mut priv0, 500);
        priv0.push(20);
        push_dict_int(&mut priv0, 100);
        priv0.push(21);
        let s0_rel = (priv0.len() + 6) as i32;
        priv0.push(29);
        priv0.extend_from_slice(&s0_rel.to_be_bytes());
        priv0.push(19);

        let mut priv1 = Vec::new();
        push_dict_int(&mut priv1, 1000);
        priv1.push(20);
        let s1_rel = (priv1.len() + 6) as i32;
        priv1.push(29);
        priv1.extend_from_slice(&s1_rel.to_be_bytes());
        priv1.push(19);

        // Charstrings: GID 0, 1, 2 all do `0 0 rmoveto -107 callsubr endchar`
        let mut cs = Vec::new();
        push_cs_int(&mut cs, 0);
        push_cs_int(&mut cs, 0);
        cs.push(21);
        push_cs_int(&mut cs, -107);
        cs.push(10); // callsubr 0
        cs.push(14);
        let cs_idx = encode_index(&[&cs, &cs, &cs]);

        // Charset format 0: GID 1 -> CID 42, GID 2 -> CID 999
        let charset = [0u8, 0, 42, 0x03, 0xE7];

        let name_idx = encode_index(&[b"CIDTest"]);
        let str_idx = encode_index(&[b"Adobe", b"Identity"]);
        let gsubr_idx = encode_index(&[]);

        let make_fd0 = |p0_off: usize| {
            let mut d = Vec::new();
            // FontMatrix [0.5 0 0 0.5 10 20]
            d.extend_from_slice(&[30, 0x0a, 0x5f]); // 0.5
            push_dict_int(&mut d, 0);
            push_dict_int(&mut d, 0);
            d.extend_from_slice(&[30, 0x0a, 0x5f]); // 0.5
            push_dict_int(&mut d, 10);
            push_dict_int(&mut d, 20);
            d.extend_from_slice(&[12, 7]);
            d.push(29);
            d.extend_from_slice(&(priv0.len() as i32).to_be_bytes());
            d.push(29);
            d.extend_from_slice(&(p0_off as i32).to_be_bytes());
            d.push(18);
            d
        };
        let make_fd1 = |p1_off: usize| {
            let mut d = Vec::new();
            d.push(29);
            d.extend_from_slice(&(priv1.len() as i32).to_be_bytes());
            d.push(29);
            d.extend_from_slice(&(p1_off as i32).to_be_bytes());
            d.push(18);
            d
        };
        let dummy_fda = encode_index(&[&make_fd0(0), &make_fd1(0)]);

        let make_td = |cs_off: usize, ch_off: usize, fda_off: usize, fds_off: usize| {
            let mut td = Vec::new();
            // ROS (12 30): SID 391, SID 392, 0
            push_dict_int(&mut td, 391);
            push_dict_int(&mut td, 392);
            push_dict_int(&mut td, 0);
            td.extend_from_slice(&[12, 30]);
            // Top FontMatrix [0.002 0 0 0.002 0 0]
            td.extend_from_slice(&[30, 0x0a, 0x00, 0x2f]);
            push_dict_int(&mut td, 0);
            push_dict_int(&mut td, 0);
            td.extend_from_slice(&[30, 0x0a, 0x00, 0x2f]);
            push_dict_int(&mut td, 0);
            push_dict_int(&mut td, 0);
            td.extend_from_slice(&[12, 7]);
            for (op, val) in [(17u16, cs_off), (15, ch_off), (0x0C24, fda_off), (0x0C25, fds_off)] {
                td.push(29);
                td.extend_from_slice(&(val as i32).to_be_bytes());
                if op >= 0x0C00 {
                    td.push(12);
                    td.push((op & 0xFF) as u8);
                } else {
                    td.push(op as u8);
                }
            }
            td
        };
        let dummy_td_idx = encode_index(&[&make_td(0, 0, 0, 0)]);

        let mut cur = 4 + name_idx.len() + dummy_td_idx.len() + str_idx.len() + gsubr_idx.len();
        let cs_off = cur;
        cur += cs_idx.len();
        let ch_off = cur;
        cur += charset.len();
        let fds_off = cur;
        cur += fdselect_bytes.len();
        let fda_off = cur;
        cur += dummy_fda.len();
        let p0_off = cur;
        cur += priv0.len() + lsubr0_idx.len();
        let p1_off = cur;

        let real_fda = encode_index(&[&make_fd0(p0_off), &make_fd1(p1_off)]);
        assert_eq!(real_fda.len(), dummy_fda.len());
        let real_td_idx = encode_index(&[&make_td(cs_off, ch_off, fda_off, fds_off)]);
        assert_eq!(real_td_idx.len(), dummy_td_idx.len());

        let mut out = vec![1, 0, 4, 4];
        out.extend_from_slice(&name_idx);
        out.extend_from_slice(&real_td_idx);
        out.extend_from_slice(&str_idx);
        out.extend_from_slice(&gsubr_idx);
        out.extend_from_slice(&cs_idx);
        out.extend_from_slice(&charset);
        out.extend_from_slice(fdselect_bytes);
        out.extend_from_slice(&real_fda);
        out.extend_from_slice(&priv0);
        out.extend_from_slice(&lsubr0_idx);
        out.extend_from_slice(&priv1);
        out.extend_from_slice(&lsubr1_idx);
        out
    };

    // FDSelect Format 0: GID 0 -> FD 0, GID 1 -> FD 0, GID 2 -> FD 1
    let fds0 = [0u8, 0, 0, 1];
    // FDSelect Format 3: 2 ranges: [0..2) -> FD 0, [2..3) -> FD 1, sentinel = 3
    let fds3 = [3u8, 0, 2, 0, 0, 0, 0, 2, 1, 0, 3];

    for fds in [&fds0[..], &fds3[..]] {
        let font = CffFont::parse(&build_cid(fds)).unwrap();
        assert!(font.is_cid_keyed());
        assert_eq!(font.cid_of_glyph(0), Some(0));
        assert_eq!(font.cid_of_glyph(1), Some(42));
        assert_eq!(font.cid_of_glyph(2), Some(999));
        assert_eq!(font.glyph_by_cid(42), Some(1));
        assert_eq!(font.glyph_by_cid(999), Some(2));
        assert_eq!(font.glyph_by_code(65), None);

        // Top matrix = [0.002, 0, 0, 0.002, 0, 0]
        // FD0 matrix = [0.5, 0, 0, 0.5, 10, 20] -> concat = [0.001, 0, 0, 0.001, 0.02, 0.04]
        let m1 = font.font_matrix_for_glyph(1);
        assert!(approx(m1[0], 0.001));
        assert!(approx(m1[3], 0.001));
        assert!(approx(m1[4], 0.02));
        assert!(approx(m1[5], 0.04));

        // FD1 has no matrix -> Top matrix
        let m2 = font.font_matrix_for_glyph(2);
        assert!(approx(m2[0], 0.002));
        assert!(approx(m2[4], 0.0));

        // Per-FD local subr & defaultWidthX
        let mut s1 = Sink::default();
        let met1 = font.outline(1, &mut s1).unwrap();
        assert_eq!(met1.advance_width, Some(500.0));
        assert_ops(&s1.ops, &[Op::M(0.0, 0.0), Op::L(10.0, 0.0), Op::Z]);

        let mut s2 = Sink::default();
        let met2 = font.outline(2, &mut s2).unwrap();
        assert_eq!(met2.advance_width, Some(1000.0));
        assert_ops(&s2.ops, &[Op::M(0.0, 0.0), Op::L(0.0, 20.0), Op::Z]);
    }
}

// ============================================================================
// Type 2 CharString operator families
// ============================================================================

fn run_t2(cs: &[u8], default_w: i32, nominal_w: i32) -> (Vec<Op>, Option<f32>) {
    let data = build_simple_cff(&SimpleCffSpec {
        charstrings: &[cs],
        default_width_x: default_w,
        nominal_width_x: nominal_w,
        ..Default::default()
    });
    let font = CffFont::parse(&data).unwrap();
    let mut sink = Sink::default();
    let met = font.outline(0, &mut sink).unwrap();
    (sink.ops, met.advance_width)
}

#[test]
fn type2_move_line_curve_operators() {
    // 1. rmoveto (with width), rlineto (multi), hlineto (odd & even), vlineto (odd & even), hmoveto, vmoveto
    let mut cs = Vec::new();
    push_cs_int(&mut cs, 50); // width delta -> 500 + 50 = 550
    push_cs_int(&mut cs, 10);
    push_cs_int(&mut cs, 20);
    cs.push(21); // rmoveto -> (10, 20)
    push_cs_int(&mut cs, 30);
    push_cs_int(&mut cs, 40);
    push_cs_int(&mut cs, -10);
    push_cs_int(&mut cs, 5);
    cs.push(5); // rlineto -> (40, 60), (30, 65)
    push_cs_int(&mut cs, 10);
    push_cs_int(&mut cs, 20);
    push_cs_int(&mut cs, 30);
    cs.push(6); // hlineto (odd: H, V, H) -> (40, 65), (40, 85), (70, 85)
    push_cs_int(&mut cs, 5);
    push_cs_int(&mut cs, -10);
    cs.push(7); // vlineto (even: V, H) -> (70, 90), (60, 90)
    push_cs_int(&mut cs, 100);
    cs.push(22); // hmoveto -> close + M(160, 90)
    push_cs_int(&mut cs, -50);
    cs.push(4); // vmoveto -> close + M(160, 40)
    push_cs_int(&mut cs, 10);
    cs.push(6); // hlineto -> (170, 40)
    cs.push(14); // endchar

    let (ops, w) = run_t2(&cs, 400, 500);
    assert_eq!(w, Some(550.0));
    assert_ops(
        &ops,
        &[
            Op::M(10.0, 20.0),
            Op::L(40.0, 60.0),
            Op::L(30.0, 65.0),
            Op::L(40.0, 65.0),
            Op::L(40.0, 85.0),
            Op::L(70.0, 85.0),
            Op::L(70.0, 90.0),
            Op::L(60.0, 90.0),
            Op::Z,
            Op::M(160.0, 90.0),
            Op::Z,
            Op::M(160.0, 40.0),
            Op::L(170.0, 40.0),
            Op::Z,
        ],
    );

    // 2. rrcurveto, hhcurveto (with & without dy1), vvcurveto (with & without dx1)
    let mut cs = Vec::new();
    push_cs_int(&mut cs, 0);
    cs.push(22); // hmoveto (0, 0), default width
    for v in [10, 20, 30, 40, 50, 60] {
        push_cs_int(&mut cs, v);
    }
    cs.push(8); // rrcurveto -> (10,20),(40,60),(90,120)
    // hhcurveto with dy1=5, two curves: (10,20,30,40), (1,2,3,4)
    for v in [5, 10, 20, 30, 40, 1, 2, 3, 4] {
        push_cs_int(&mut cs, v);
    }
    cs.push(27);
    // vvcurveto with dx1=-2, one curve: (10,20,30,40)
    for v in [-2, 10, 20, 30, 40] {
        push_cs_int(&mut cs, v);
    }
    cs.push(26);
    cs.push(14);
    let (ops, w) = run_t2(&cs, 400, 500);
    assert_eq!(w, Some(400.0));
    assert_ops(
        &ops,
        &[
            Op::M(0.0, 0.0),
            Op::C(10.0, 20.0, 40.0, 60.0, 90.0, 120.0),
            Op::C(100.0, 125.0, 120.0, 155.0, 160.0, 155.0),
            Op::C(161.0, 155.0, 163.0, 158.0, 167.0, 158.0),
            Op::C(165.0, 168.0, 185.0, 198.0, 185.0, 238.0),
            Op::Z,
        ],
    );

    // 3. hvcurveto (9 args: H then V+dyf) and vhcurveto (5 args: V+dyf)
    let mut cs = Vec::new();
    push_cs_int(&mut cs, 0);
    cs.push(4); // vmoveto (0,0)
    for v in [10, 20, 30, 40, 5, 6, 7, 8, 9] {
        push_cs_int(&mut cs, v);
    }
    cs.push(31); // hvcurveto
    for v in [1, 2, 3, 4, 5] {
        push_cs_int(&mut cs, v);
    }
    cs.push(30); // vhcurveto
    cs.push(14);
    let (ops, _) = run_t2(&cs, 0, 0);
    assert_ops(
        &ops,
        &[
            Op::M(0.0, 0.0),
            Op::C(10.0, 0.0, 30.0, 30.0, 30.0, 70.0),
            Op::C(30.0, 75.0, 36.0, 82.0, 44.0, 91.0),
            Op::C(44.0, 92.0, 46.0, 95.0, 50.0, 100.0),
            Op::Z,
        ],
    );

    // 4. rcurveline & rlinecurve
    let mut cs = Vec::new();
    push_cs_int(&mut cs, 0);
    push_cs_int(&mut cs, 0);
    cs.push(21);
    for v in [1, 2, 3, 4, 5, 6, 10, 20] {
        push_cs_int(&mut cs, v);
    }
    cs.push(24); // rcurveline
    for v in [5, -5, 1, 2, 3, 4, 5, 6] {
        push_cs_int(&mut cs, v);
    }
    cs.push(25); // rlinecurve
    cs.push(14);
    let (ops, _) = run_t2(&cs, 0, 0);
    assert_ops(
        &ops,
        &[
            Op::M(0.0, 0.0),
            Op::C(1.0, 2.0, 4.0, 6.0, 9.0, 12.0),
            Op::L(19.0, 32.0),
            Op::L(24.0, 27.0),
            Op::C(25.0, 29.0, 28.0, 33.0, 33.0, 39.0),
            Op::Z,
        ],
    );
}

#[test]
fn type2_flex_variants() {
    let mut cs = Vec::new();
    push_cs_int(&mut cs, 0);
    push_cs_int(&mut cs, 0);
    cs.push(21); // M(0, 0)

    // hflex: dx1=10 dx2=20 dy2=5 dx3=30 dx4=40 dx5=50 dx6=60
    for v in [10, 20, 5, 30, 40, 50, 60] {
        push_cs_int(&mut cs, v);
    }
    cs.extend_from_slice(&[12, 34]);

    // flex: 12 deltas + fd=50
    for v in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 50] {
        push_cs_int(&mut cs, v);
    }
    cs.extend_from_slice(&[12, 35]);

    // hflex1: dx1=10 dy1=2 dx2=20 dy2=3 dx3=30 dx4=40 dx5=50 dy5=-1 dx6=60
    // dy6 = -(2 + 3 + -1) = -4
    for v in [10, 2, 20, 3, 30, 40, 50, -1, 60] {
        push_cs_int(&mut cs, v);
    }
    cs.extend_from_slice(&[12, 36]);

    // flex1 horizontal (|dx| > |dy|): dx=50, dy=10, d6=20 -> (dx6=20, dy6=-10)
    for v in [10, 2, 10, 2, 10, 2, 10, 2, 10, 2, 20] {
        push_cs_int(&mut cs, v);
    }
    cs.extend_from_slice(&[12, 37]);

    // flex1 vertical (|dx| <= |dy|): dx=5, dy=50, d6=15 -> (dx6=-5, dy6=15)
    for v in [1, 10, 1, 10, 1, 10, 1, 10, 1, 10, 15] {
        push_cs_int(&mut cs, v);
    }
    cs.extend_from_slice(&[12, 37]);
    cs.push(14);

    let (ops, _) = run_t2(&cs, 0, 0);
    // Check starting M + 10 curves + Z = 12 ops
    assert_eq!(ops.len(), 12);
    // hflex endpoints
    assert_eq!(ops[1], Op::C(10.0, 0.0, 30.0, 5.0, 60.0, 5.0));
    assert_eq!(ops[2], Op::C(100.0, 5.0, 150.0, 0.0, 210.0, 0.0));
    // flex endpoints: starts at (210, 0)
    assert_eq!(ops[3], Op::C(211.0, 2.0, 214.0, 6.0, 219.0, 12.0));
    assert_eq!(ops[4], Op::C(226.0, 20.0, 235.0, 30.0, 246.0, 42.0));
    // hflex1 endpoints: starts at (246, 42), returns to y=42!
    assert_eq!(ops[5], Op::C(256.0, 44.0, 276.0, 47.0, 306.0, 47.0));
    assert_eq!(ops[6], Op::C(346.0, 47.0, 396.0, 46.0, 456.0, 42.0));
    // flex1 horizontal: starts at (456, 42), ends at (456+70, 42) = (526, 42)
    assert_eq!(ops[8], Op::C(496.0, 50.0, 506.0, 52.0, 526.0, 42.0));
    // flex1 vertical: starts at (526, 42), ends at (526, 42+65) = (526, 107)
    assert_eq!(ops[10], Op::C(530.0, 82.0, 531.0, 92.0, 526.0, 107.0));
    assert_eq!(ops[11], Op::Z);
}

#[test]
fn type2_stems_hintmask_cntrmask_byte_counting_and_implicit_vstem() {
    // 5 hstemhm pairs (with leading width delta 25) + 4 implicit vstem pairs before hintmask = 9 stems
    // => 2 mask bytes for hintmask AND 2 mask bytes for cntrmask!
    // If mask byte counting were off by even 1 byte, the mask bytes (chosen as bogus opcodes/numbers)
    // would corrupt the following rmoveto/hlineto!
    let mut cs = Vec::new();
    push_cs_int(&mut cs, 25); // width delta -> 300 + 25 = 325
    for _ in 0..10 {
        push_cs_int(&mut cs, 10);
    }
    cs.push(18); // hstemhm -> 5 stems
    for _ in 0..8 {
        push_cs_int(&mut cs, 10);
    }
    cs.push(19); // hintmask -> implicit vstem adds 4 stems (total 9 -> 2 mask bytes)
    cs.extend_from_slice(&[0xFF, 0x80]); // 2 mask bytes (0xFF would look like fixed-point if not skipped!)
    push_cs_int(&mut cs, 50);
    push_cs_int(&mut cs, 60);
    cs.push(21); // rmoveto (50, 60)
    cs.push(20); // cntrmask -> 0 new stems, still 9 stems -> 2 mask bytes
    cs.extend_from_slice(&[0x0E, 0x0E]); // 2 mask bytes (0x0E is endchar if not skipped!)
    push_cs_int(&mut cs, 40);
    cs.push(6); // hlineto -> (90, 60)
    cs.push(14); // endchar

    let (ops, w) = run_t2(&cs, 100, 300);
    assert_eq!(w, Some(325.0));
    assert_ops(&ops, &[Op::M(50.0, 60.0), Op::L(90.0, 60.0), Op::Z]);
}

#[test]
fn type2_arithmetic_storage_conditionals_fixed_and_subr_biases() {
    // Exercise: fixed (255), add, sub, mul, div (incl /0), neg, abs, sqrt (incl <0),
    // and, or, not, eq, ifelse (both branches), put, get, dup, exch, drop, index, roll, random
    let mut cs = Vec::new();
    // Compute x = 100.5 using fixed 16.16 (100.5 * 65536 = 6586368)
    push_cs_fixed(&mut cs, (100 << 16) + 32768);
    push_cs_int(&mut cs, 0);
    cs.extend_from_slice(&[12, 20]); // put(100.5, 0)

    // Compute y = sqrt(abs(neg((10 + 6) * 4 / 1))) = sqrt(64) = 8, plus ifelse check
    push_cs_int(&mut cs, 10);
    push_cs_int(&mut cs, 6);
    cs.extend_from_slice(&[12, 10]); // add -> 16
    push_cs_int(&mut cs, 4);
    cs.extend_from_slice(&[12, 24]); // mul -> 64
    push_cs_int(&mut cs, 1);
    cs.extend_from_slice(&[12, 12]); // div -> 64
    cs.extend_from_slice(&[12, 14]); // neg -> -64
    cs.extend_from_slice(&[12, 9]); // abs -> 64
    cs.extend_from_slice(&[12, 26]); // sqrt -> 8

    // Check div by zero & sqrt negative don't produce NaN/Inf
    push_cs_int(&mut cs, 5);
    push_cs_int(&mut cs, 0);
    cs.extend_from_slice(&[12, 12]); // 5 / 0 -> 0
    cs.extend_from_slice(&[12, 10]); // add -> 8
    push_cs_int(&mut cs, -9);
    cs.extend_from_slice(&[12, 26]); // sqrt(-9) -> 0
    cs.extend_from_slice(&[12, 10]); // add -> 8

    // Boolean + ifelse: (1 and 1) = 1, (0 or 0) = 0, not(0) = 1, (1 eq 1) = 1
    // ifelse(s1=12, s2=99, v1=1, v2=1) -> v1 <= v2 => 12
    push_cs_int(&mut cs, 12);
    push_cs_int(&mut cs, 99);
    push_cs_int(&mut cs, 1);
    push_cs_int(&mut cs, 1);
    cs.extend_from_slice(&[12, 3]); // and -> 1
    push_cs_int(&mut cs, 0);
    push_cs_int(&mut cs, 0);
    cs.extend_from_slice(&[12, 4]); // or -> 0
    cs.extend_from_slice(&[12, 5]); // not -> 1
    cs.extend_from_slice(&[12, 15]); // eq -> 1
    push_cs_int(&mut cs, 1);
    cs.extend_from_slice(&[12, 22]); // ifelse -> 12
    cs.extend_from_slice(&[12, 10]); // 8 + 12 = 20

    // Second branch of ifelse: v1=5 > v2=2 -> chooses s2=30
    push_cs_int(&mut cs, 10);
    push_cs_int(&mut cs, 30);
    push_cs_int(&mut cs, 5);
    push_cs_int(&mut cs, 2);
    cs.extend_from_slice(&[12, 22]); // ifelse -> 30
    cs.extend_from_slice(&[12, 10]); // 20 + 30 = 50

    // random -> drop (ensure finite & no panic)
    cs.extend_from_slice(&[12, 23]); // random
    cs.extend_from_slice(&[12, 18]); // drop

    // Stack manipulation: push 1, 2, 3 -> roll(3, 1) => [3, 1, 2] -> roll(3, -1) => [1, 2, 3]
    // -> index(2) => pushes 1 -> exch => [1, 2, 1, 3] -> dup -> drop -> sub(1-3 = -2) -> add(2+-2=0) -> add(1+0=1) -> add(50+1=51)
    push_cs_int(&mut cs, 1);
    push_cs_int(&mut cs, 2);
    push_cs_int(&mut cs, 3);
    push_cs_int(&mut cs, 3);
    push_cs_int(&mut cs, 1);
    cs.extend_from_slice(&[12, 30]); // [3, 1, 2]
    push_cs_int(&mut cs, 3);
    push_cs_int(&mut cs, -1);
    cs.extend_from_slice(&[12, 30]); // [1, 2, 3]
    push_cs_int(&mut cs, 2);
    cs.extend_from_slice(&[12, 29]); // index(2) -> [1, 2, 3, 1]
    cs.extend_from_slice(&[12, 28]); // exch -> [1, 2, 1, 3]
    cs.extend_from_slice(&[12, 27]); // dup
    cs.extend_from_slice(&[12, 18]); // drop
    cs.extend_from_slice(&[12, 11]); // sub: 1 - 3 = -2
    cs.extend_from_slice(&[12, 10]); // add: 2 + (-2) = 0
    cs.extend_from_slice(&[12, 10]); // add: 1 + 0 = 1
    cs.extend_from_slice(&[12, 10]); // add: 50 + 1 = 51

    // Get x=100.5 from transient[0], exch so stack is [100.5, 51], rmoveto!
    push_cs_int(&mut cs, 0);
    cs.extend_from_slice(&[12, 21]); // get(0) -> 100.5
    cs.extend_from_slice(&[12, 28]); // exch -> [100.5, 51]
    cs.push(21); // rmoveto (100.5, 51)
    push_cs_int(&mut cs, 10);
    cs.push(6); // hlineto -> (110.5, 51)
    cs.push(14); // endchar

    let (ops, _) = run_t2(&cs, 0, 0);
    assert_ops(&ops, &[Op::M(100.5, 51.0), Op::L(110.5, 51.0), Op::Z]);

    // Test 1131 bias (1240 global subrs: target is subr index 1239 -> biased arg = 1239 - 1131 = 108)
    let mut target_subr = Vec::new();
    push_cs_int(&mut target_subr, 77);
    target_subr.push(6); // hlineto
    target_subr.push(11); // return

    let empty_subr: &[u8] = &[11];
    let mut gsubrs: Vec<&[u8]> = vec![empty_subr; 1240];
    gsubrs[1239] = &target_subr;

    let mut cs_bias = Vec::new();
    push_cs_int(&mut cs_bias, 0);
    cs_bias.push(22); // hmoveto (0, 0)
    push_cs_int(&mut cs_bias, 1239 - 1131); // 108
    cs_bias.push(29); // callgsubr
    cs_bias.push(14);

    let data = build_simple_cff(&SimpleCffSpec {
        global_subrs: &gsubrs,
        charstrings: &[&cs_bias],
        ..Default::default()
    });
    let font = CffFont::parse(&data).unwrap();
    let mut sink = Sink::default();
    font.outline(0, &mut sink).unwrap();
    assert_ops(&sink.ops, &[Op::M(0.0, 0.0), Op::L(77.0, 0.0), Op::Z]);
}

#[test]
fn type2_seac_and_safety_limits_and_sloppy_cff() {
    // 1. Type 2 deprecated 4-arg and 5-arg endchar seac
    // Charset Format 0: GID 1 = 'A' (SID 34), GID 2 = 'acute' (SID 125), GID 3 = 'Aacute' (SID 171)
    let cs_notdef = [14u8];
    let mut cs_a = Vec::new();
    push_cs_int(&mut cs_a, 10);
    push_cs_int(&mut cs_a, 0);
    cs_a.push(21);
    push_cs_int(&mut cs_a, 100);
    cs_a.push(6);
    cs_a.push(14);

    let mut cs_acute = Vec::new();
    push_cs_int(&mut cs_acute, 5);
    push_cs_int(&mut cs_acute, 500);
    cs_acute.push(21);
    push_cs_int(&mut cs_acute, 20);
    cs_acute.push(6);
    cs_acute.push(14);

    // 5-arg seac: w=50, adx=40, ady=100, bchar=65 ('A'), achar=194 ('acute' in StandardEncoding)
    let mut cs_aacute = Vec::new();
    for v in [50, 40, 100, 65, 194] {
        push_cs_int(&mut cs_aacute, v);
    }
    cs_aacute.push(14);

    let data = build_simple_cff(&SimpleCffSpec {
        charstrings: &[&cs_notdef, &cs_a, &cs_acute, &cs_aacute],
        charset_bytes: Some(&[0, 0, 34, 0, 125, 0, 171]),
        default_width_x: 400,
        nominal_width_x: 600,
        ..Default::default()
    });
    let font = CffFont::parse(&data).unwrap();
    let mut sink = Sink::default();
    let met = font.outline(3, &mut sink).unwrap();
    assert_eq!(met.advance_width, Some(650.0));
    assert_ops(
        &sink.ops,
        &[
            Op::M(10.0, 0.0),
            Op::L(110.0, 0.0),
            Op::Z,
            Op::M(45.0, 600.0),
            Op::L(65.0, 600.0),
            Op::Z,
        ],
    );

    // 2. Infinite subr recursion hits LimitExceeded cleanly
    let mut self_call = Vec::new();
    push_cs_int(&mut self_call, -107);
    self_call.push(10);
    self_call.push(11);
    let mut caller = Vec::new();
    push_cs_int(&mut caller, -107);
    caller.push(10);
    caller.push(14);
    let data = build_simple_cff(&SimpleCffSpec {
        local_subrs: &[&self_call],
        charstrings: &[&caller],
        ..Default::default()
    });
    let font = CffFont::parse(&data).unwrap();
    let err = font.outline(0, &mut Sink::default()).unwrap_err();
    assert!(matches!(err, Error::LimitExceeded(_)));

    // 3. Tolerant nesting depth > 10 (depth 20 succeeds)
    let mut chain_subr = Vec::new();
    push_cs_int(&mut chain_subr, 1);
    chain_subr.push(6); // hlineto(1)
    chain_subr.push(11); // return
    // Build 20 nested subrs: subr k calls subr k+1, subr 19 does hlineto(5)
    let mut owned_subrs: Vec<Vec<u8>> = Vec::new();
    for k in 0..19 {
        let mut s = Vec::new();
        push_cs_int(&mut s, (k + 1) - 107);
        s.push(10);
        s.push(11);
        owned_subrs.push(s);
    }
    owned_subrs.push(chain_subr);
    let subr_refs: Vec<&[u8]> = owned_subrs.iter().map(Vec::as_slice).collect();
    let mut cs_deep = Vec::new();
    push_cs_int(&mut cs_deep, 0);
    cs_deep.push(22);
    push_cs_int(&mut cs_deep, -107);
    cs_deep.push(10);
    cs_deep.push(14);
    let data = build_simple_cff(&SimpleCffSpec {
        local_subrs: &subr_refs,
        charstrings: &[&cs_deep],
        ..Default::default()
    });
    let font = CffFont::parse(&data).unwrap();
    let mut sink = Sink::default();
    font.outline(0, &mut sink).unwrap();
    assert_ops(&sink.ops, &[Op::M(0.0, 0.0), Op::L(1.0, 0.0), Op::Z]);

    // 4. Sloppy CFF: missing Private DICT, missing endchar, truncated charset
    let mut cs_no_end = Vec::new();
    push_cs_int(&mut cs_no_end, 15);
    push_cs_int(&mut cs_no_end, 25);
    cs_no_end.push(21);
    push_cs_int(&mut cs_no_end, 30);
    cs_no_end.push(6);
    // No endchar!
    let data = build_simple_cff(&SimpleCffSpec {
        charstrings: &[&cs_no_end, &cs_no_end, &cs_no_end],
        charset_bytes: Some(&[0, 0, 34]), // Only 1 entry for 2 non-notdef glyphs!
        omit_private: true,
        ..Default::default()
    });
    let font = CffFont::parse(&data).unwrap();
    assert_eq!(font.glyph_name(1).as_deref(), Some("A"));
    assert_eq!(font.glyph_name(2), None); // truncated charset handled safely
    let mut sink = Sink::default();
    font.outline(0, &mut sink).unwrap();
    assert_ops(&sink.ops, &[Op::M(15.0, 25.0), Op::L(45.0, 25.0), Op::Z]);
}

// ============================================================================
// Hand-written Type 1 tests (custom RD/NP/ND, lenIV -1/0/4, Flex, HintRepl, seac, MM)
// ============================================================================

fn encrypt_t1(plain: &[u8], initial_key: u16, len_iv: i32) -> Vec<u8> {
    if len_iv < 0 {
        return plain.to_vec();
    }
    let mut out = Vec::with_capacity(len_iv as usize + plain.len());
    let mut r = initial_key;
    for i in 0..(len_iv as usize + plain.len()) {
        let p = if i < len_iv as usize {
            0x42u8.wrapping_add(i as u8)
        } else {
            plain[i - len_iv as usize]
        };
        let c = p ^ ((r >> 8) as u8);
        r = (c as u16)
            .wrapping_add(r)
            .wrapping_mul(52845)
            .wrapping_add(22719);
        out.push(c);
    }
    out
}

fn push_t1_int(out: &mut Vec<u8>, v: i32) {
    if (-107..=107).contains(&v) {
        out.push((v + 139) as u8);
    } else if (108..=1131).contains(&v) {
        let x = v - 108;
        out.push((247 + x / 256) as u8);
        out.push((x % 256) as u8);
    } else if (-1131..=-108).contains(&v) {
        let x = -v - 108;
        out.push((251 + x / 256) as u8);
        out.push((x % 256) as u8);
    } else {
        out.push(255);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn build_type1_font(
    len_iv: i32,
    rd_name: &str,
    np_name: &str,
    nd_name: &str,
    subrs: &[(u32, &[u8])],
    charstrings: &[(&str, &[u8])],
    as_hex_pfa: bool,
) -> Vec<u8> {
    let mut cleartext = String::new();
    cleartext.push_str("%!PS-AdobeFont-1.0: HandTest 001.000\n");
    cleartext.push_str("11 dict begin\n");
    cleartext.push_str("/FontType 1 def\n");
    cleartext.push_str("/FontMatrix [0.002 0 0 0.002 0 0] readonly def\n");
    cleartext.push_str("/Encoding 256 array 0 1 255 {1 index exch /.notdef put} for\n");
    cleartext.push_str("dup 65 /A put\n");
    cleartext.push_str("dup 194 /acute put\n");
    cleartext.push_str("readonly def\n");
    cleartext.push_str("currentdict end\n");
    cleartext.push_str("currentfile eexec\n");

    let mut body = Vec::new();
    body.extend_from_slice(b"dup /Private 10 dict dup begin\n");
    body.extend_from_slice(format!("/lenIV {len_iv} def\n").as_bytes());
    body.extend_from_slice(
        format!("/{rd_name} {{string currentfile exch readstring pop}} executeonly def\n")
            .as_bytes(),
    );
    body.extend_from_slice(format!("/{np_name} {{noaccess put}} executeonly def\n").as_bytes());
    body.extend_from_slice(format!("/{nd_name} {{noaccess def}} executeonly def\n").as_bytes());
    body.extend_from_slice(format!("/Subrs {} array\n", subrs.len()).as_bytes());
    for &(idx, cs) in subrs {
        let enc = encrypt_t1(cs, 4330, len_iv);
        body.extend_from_slice(format!("dup {idx} {} {rd_name} ", enc.len()).as_bytes());
        body.extend_from_slice(&enc);
        body.extend_from_slice(format!(" {np_name}\n").as_bytes());
    }
    body.extend_from_slice(format!("{nd_name}\n").as_bytes());
    body.extend_from_slice(
        format!("2 index /CharStrings {} dict dup begin\n", charstrings.len()).as_bytes(),
    );
    for &(name, cs) in charstrings {
        let enc = encrypt_t1(cs, 4330, len_iv);
        body.extend_from_slice(format!("/{name} {} {rd_name} ", enc.len()).as_bytes());
        body.extend_from_slice(&enc);
        body.extend_from_slice(format!(" {nd_name}\n").as_bytes());
    }
    body.extend_from_slice(b"end\nend\nreadonly put\nnoaccess put\ndup /FontName get exch definefont pop\nmark currentfile closefile\n");

    let enc_eexec = encrypt_t1(&body, 55665, 4);
    let mut out = cleartext.into_bytes();
    if as_hex_pfa {
        for (i, b) in enc_eexec.iter().enumerate() {
            out.extend_from_slice(format!("{b:02x}").as_bytes());
            if i % 32 == 31 {
                out.push(b'\n');
            }
        }
        out.extend_from_slice(b"\n00000000000000000000000000000000\ncleartomark\n");
    } else {
        // PFB
        let mut pfb = Vec::new();
        pfb.extend_from_slice(&[0x80, 0x01]);
        pfb.extend_from_slice(&(out.len() as u32).to_le_bytes());
        pfb.extend_from_slice(&out);
        pfb.extend_from_slice(&[0x80, 0x02]);
        pfb.extend_from_slice(&(enc_eexec.len() as u32).to_le_bytes());
        pfb.extend_from_slice(&enc_eexec);
        let trailer = b"0000000000000000\ncleartomark\n";
        pfb.extend_from_slice(&[0x80, 0x01]);
        pfb.extend_from_slice(&(trailer.len() as u32).to_le_bytes());
        pfb.extend_from_slice(trailer);
        pfb.extend_from_slice(&[0x80, 0x03]);
        return pfb;
    }
    out
}

#[test]
fn type1_flex_hint_replacement_seac_sbw_closepath_and_custom_rd_names() {
    // Standard Subrs 0..4 + hint replacement subr 5
    // Subr 0: 3 0 callothersubr pop pop setcurrentpoint return
    let subr0 = [3 + 139, 139, 12, 16, 12, 17, 12, 17, 12, 33, 11];
    // Subr 1: 0 1 callothersubr return
    let subr1 = [139, 1 + 139, 12, 16, 11];
    // Subr 2: 0 2 callothersubr return
    let subr2 = [139, 2 + 139, 12, 16, 11];
    // Subr 3: return
    let subr3 = [11u8];
    // Subr 4: 1 3 callothersubr pop callsubr return
    let subr4 = [1 + 139, 3 + 139, 12, 16, 12, 17, 10, 11];
    // Subr 5: hint replacement subr (0 20 hstem return)
    let subr5 = [139, 20 + 139, 1, 11];

    // Glyph A: hsbw(20, 600), flex (7 rmoveto reference-point protocol), hint replacement,
    // closepath preserving current point, rmoveto relative to pre-closepath point, div + 32-bit int (255)
    let mut cs_a = Vec::new();
    push_t1_int(&mut cs_a, 20); // sbx
    push_t1_int(&mut cs_a, 600); // wx
    cs_a.push(13); // hsbw -> current point (20, 0)
    // hstem3, vstem3, dotsection (ignored)
    for _ in 0..6 {
        push_t1_int(&mut cs_a, 10);
    }
    cs_a.extend_from_slice(&[12, 2]); // hstem3
    for _ in 0..6 {
        push_t1_int(&mut cs_a, 10);
    }
    cs_a.extend_from_slice(&[12, 1]); // vstem3
    cs_a.extend_from_slice(&[12, 0]); // dotsection

    // Move to P0 = (20+80, 0+100) = (100, 100)
    push_t1_int(&mut cs_a, 80);
    push_t1_int(&mut cs_a, 100);
    cs_a.push(21); // rmoveto

    // Flex: P0 = (100, 100)
    // 1st rmoveto: ref point P_ref = (150, 105) -> delta (50, 5)
    // 2nd rmoveto: P1 = (110, 100) -> delta (-40, -5)
    // 3rd rmoveto: P2 = (130, 110) -> delta (20, 10)
    // 4th rmoveto: P3 = (150, 110) -> delta (20, 0)
    // 5th rmoveto: P4 = (170, 110) -> delta (20, 0)
    // 6th rmoveto: P5 = (190, 100) -> delta (20, -10)
    // 7th rmoveto: P6 = (200, 100) -> delta (10, 0)
    push_t1_int(&mut cs_a, 1);
    cs_a.push(10); // callsubr 1 (begin flex)
    for (dx, dy) in [(50, 5), (-40, -5), (20, 10), (20, 0), (20, 0), (20, -10), (10, 0)] {
        push_t1_int(&mut cs_a, dx);
        push_t1_int(&mut cs_a, dy);
        cs_a.push(21);
        push_t1_int(&mut cs_a, 2);
        cs_a.push(10); // callsubr 2
    }
    push_t1_int(&mut cs_a, 50); // flex_height
    push_t1_int(&mut cs_a, 200); // final x
    push_t1_int(&mut cs_a, 100); // final y
    push_t1_int(&mut cs_a, 0);
    cs_a.push(10); // callsubr 0 (end flex + setcurrentpoint(200, 100))

    // Hint replacement via Subr 4 -> OtherSubr 3 -> calls Subr 5
    push_t1_int(&mut cs_a, 5);
    push_t1_int(&mut cs_a, 4);
    cs_a.push(10);

    // Line using 32-bit int (255) & div: 100000 / 2000 = 50 -> hlineto -> (250, 100)
    push_t1_int(&mut cs_a, 100_000);
    push_t1_int(&mut cs_a, 2000);
    cs_a.extend_from_slice(&[12, 12]); // div -> 50
    cs_a.push(6); // hlineto -> (250, 100)
    cs_a.push(9); // closepath (current point MUST stay (250, 100)!)

    // Next subpath relative to (250, 100): hmoveto(10) -> (260, 100), vlineto(20) -> (260, 120)
    push_t1_int(&mut cs_a, 10);
    cs_a.push(22);
    push_t1_int(&mut cs_a, 20);
    cs_a.push(7);
    cs_a.push(9);
    cs_a.push(14); // endchar

    // Glyph acute: sbw(sbx=40, sby=10, wx=300, wy=0), draws tiny curve with hvcurveto & vhcurveto
    let mut cs_acute = Vec::new();
    for v in [40, 10, 300, 0] {
        push_t1_int(&mut cs_acute, v);
    }
    cs_acute.extend_from_slice(&[12, 7]); // sbw -> (40, 10)
    push_t1_int(&mut cs_acute, 10);
    push_t1_int(&mut cs_acute, 500);
    cs_acute.push(21); // M(50, 510)
    for v in [10, 20, 30, 40] {
        push_t1_int(&mut cs_acute, v);
    }
    cs_acute.push(31); // hvcurveto -> (60,510),(80,540),(80,580)
    cs_acute.push(9);
    cs_acute.push(14);

    // Glyph Aacute: hsbw(20, 600), seac(asb=40, adx=100, ady=200, bchar=65 'A', achar=194 'acute')
    // accent offset x = comp_sbx(20) + adx(100) - asb(40) = 80; offset y = 200
    // so acute M(50, 510) lands at (130, 710)!
    let mut cs_aacute = Vec::new();
    push_t1_int(&mut cs_aacute, 20);
    push_t1_int(&mut cs_aacute, 600);
    cs_aacute.push(13);
    for v in [40, 100, 200, 65, 194] {
        push_t1_int(&mut cs_aacute, v);
    }
    cs_aacute.extend_from_slice(&[12, 6]); // seac
    cs_aacute.push(14);

    let subrs: &[(u32, &[u8])] = &[
        (0, &subr0),
        (1, &subr1),
        (2, &subr2),
        (3, &subr3),
        (4, &subr4),
        (5, &subr5),
    ];
    let chars: &[(&str, &[u8])] = &[("A", &cs_a), ("acute", &cs_acute), ("Aacute", &cs_aacute)];

    // Test across lenIV = -1 (unencrypted), 0, and 4, with custom RD/NP/ND names, both PFA & PFB!
    for &(len_iv, rd, np, nd, pfa) in &[
        (-1, "myRead", "myPut", "myDef", true),
        (0, "-|", "|", "|-", false),
        (4, "RD", "NP", "ND", false),
    ] {
        let bytes = build_type1_font(len_iv, rd, np, nd, subrs, chars, pfa);
        let font = Type1Font::parse(&bytes, None, None).unwrap();
        assert_eq!(font.font_matrix(), [0.002, 0.0, 0.0, 0.002, 0.0, 0.0]);
        assert_eq!(font.encoding_name(65), Some("A"));
        assert_eq!(font.encoding_name(194), Some("acute"));
        assert_eq!(font.encoding_name(0), None);

        // Verify A (flex + hint replacement + closepath current-point retention + div + 32-bit int)
        let mut s_a = Sink::default();
        let m_a = font.outline("A", &mut s_a).unwrap();
        assert_eq!(m_a.advance_width, Some(600.0));
        assert_ops(
            &s_a.ops,
            &[
                Op::M(100.0, 100.0),
                Op::C(110.0, 100.0, 130.0, 110.0, 150.0, 110.0),
                Op::C(170.0, 110.0, 190.0, 100.0, 200.0, 100.0),
                Op::L(250.0, 100.0),
                Op::Z,
                Op::M(260.0, 100.0),
                Op::L(260.0, 120.0),
                Op::Z,
            ],
        );

        // Verify acute (sbw with non-zero sby)
        let mut s_acc = Sink::default();
        let m_acc = font.outline("acute", &mut s_acc).unwrap();
        assert_eq!(m_acc.advance_width, Some(300.0));
        assert_ops(
            &s_acc.ops,
            &[
                Op::M(50.0, 510.0),
                Op::C(60.0, 510.0, 80.0, 540.0, 80.0, 580.0),
                Op::Z,
            ],
        );

        // Verify Aacute (seac with comp_sbx + adx - asb = 20 + 100 - 40 = +80, +200)
        let mut s_comp = Sink::default();
        let m_comp = font.outline("Aacute", &mut s_comp).unwrap();
        assert_eq!(m_comp.advance_width, Some(600.0));
        let mut expected = s_a.ops.clone();
        expected.extend([
            Op::M(130.0, 710.0),
            Op::C(140.0, 710.0, 160.0, 740.0, 160.0, 780.0),
            Op::Z,
        ]);
        assert_ops(&s_comp.ops, &expected);
    }
}

#[test]
fn type1_multiple_master_rejected_gracefully() {
    let mm_font = b"%!PS-AdobeFont-1.0: MyriadMM\n\
        11 dict begin\n\
        /FontType 1 def\n\
        /WeightVector [0.5 0.5] def\n\
        /Encoding StandardEncoding def\n\
        currentdict end\n\
        currentfile eexec\n0000000000000000\n";
    let err = Type1Font::parse(mm_font, None, None).err().expect("MM should err");
    assert!(matches!(err, Error::UnsupportedFeature(_)));

    // Also test MM OtherSubr 14 inside a charstring
    let mut cs_mm = Vec::new();
    push_t1_int(&mut cs_mm, 0);
    push_t1_int(&mut cs_mm, 500);
    cs_mm.push(13); // hsbw
    push_t1_int(&mut cs_mm, 100);
    push_t1_int(&mut cs_mm, 10);
    push_t1_int(&mut cs_mm, 2); // n=2
    push_t1_int(&mut cs_mm, 14); // OtherSubr 14 (MM blend)
    cs_mm.extend_from_slice(&[12, 16]);
    cs_mm.push(14);
    let bytes = build_type1_font(-1, "RD", "NP", "ND", &[], &[("A", &cs_mm)], true);
    let font = Type1Font::parse(&bytes, None, None).unwrap();
    let err = font.outline("A", &mut Sink::default()).unwrap_err();
    assert!(matches!(err, Error::UnsupportedFeature(_)));
}

#[test]
fn standard_encoding_table_checks() {
    assert_eq!(standard_encoding_name(0), None);
    assert_eq!(standard_encoding_name(32), Some("space"));
    assert_eq!(standard_encoding_name(65), Some("A"));
    assert_eq!(standard_encoding_name(126), Some("asciitilde"));
    assert_eq!(standard_encoding_name(127), None);
    assert_eq!(standard_encoding_name(193), Some("grave"));
    assert_eq!(standard_encoding_name(194), Some("acute"));
    assert_eq!(standard_encoding_name(251), Some("germandbls"));
    assert_eq!(standard_encoding_name(255), None);
}

#[test]
fn type2_bias_32768_hintmask_width_and_4arg_seac_and_corrupt_index() {
    // 1. Subr bias 32768 (>= 33900 subrs): 33900 subrs, index 33899 -> biased arg = 33899 - 32768 = 1131
    let mut target_subr = Vec::new();
    push_cs_int(&mut target_subr, 42);
    target_subr.push(6); // hlineto
    target_subr.push(11); // return

    let empty_subr: &[u8] = &[];
    let mut gsubrs: Vec<&[u8]> = vec![empty_subr; 33900];
    gsubrs[33899] = &target_subr;

    let mut cs = Vec::new();
    push_cs_int(&mut cs, 0);
    cs.push(22); // hmoveto(0)
    push_cs_int(&mut cs, 33899 - 32768); // 1131
    cs.push(29); // callgsubr
    cs.push(14);
    let data = build_simple_cff(&SimpleCffSpec {
        global_subrs: &gsubrs,
        charstrings: &[&cs],
        ..Default::default()
    });
    let font = CffFont::parse(&data).unwrap();
    let mut sink = Sink::default();
    font.outline(0, &mut sink).unwrap();
    assert_ops(&sink.ops, &[Op::M(0.0, 0.0), Op::L(42.0, 0.0), Op::Z]);

    // 2. Width directly before hintmask with implicit vstem + width before hmoveto & vmoveto
    let mut cs_hm = Vec::new();
    for v in [17, 10, 20] {
        push_cs_int(&mut cs_hm, v); // width=17, implicit vstem (10, 20) -> 1 stem -> 1 mask byte
    }
    cs_hm.push(19);
    cs_hm.push(0x80); // 1 mask byte
    push_cs_int(&mut cs_hm, 5);
    cs_hm.push(22); // hmoveto(5)
    push_cs_int(&mut cs_hm, 15);
    cs_hm.push(7); // vlineto(15)
    cs_hm.push(14);
    let (ops, w) = run_t2(&cs_hm, 100, 200);
    assert_eq!(w, Some(217.0));
    assert_ops(&ops, &[Op::M(5.0, 0.0), Op::L(5.0, 15.0), Op::Z]);

    // 3. 4-arg Type 2 seac (no width operand -> uses defaultWidthX)
    let cs_nd = [14u8];
    let mut cs_a = Vec::new();
    push_cs_int(&mut cs_a, 10);
    cs_a.push(22);
    push_cs_int(&mut cs_a, 50);
    cs_a.push(6);
    cs_a.push(14);
    let mut cs_acc = Vec::new();
    push_cs_int(&mut cs_acc, 20);
    cs_acc.push(4);
    push_cs_int(&mut cs_acc, 10);
    cs_acc.push(6);
    cs_acc.push(14);
    let mut cs_seac4 = Vec::new();
    for v in [30, 40, 65, 194] {
        push_cs_int(&mut cs_seac4, v);
    }
    cs_seac4.push(14);
    let data = build_simple_cff(&SimpleCffSpec {
        charstrings: &[&cs_nd, &cs_a, &cs_acc, &cs_seac4],
        charset_bytes: Some(&[0, 0, 34, 0, 125, 0, 171]),
        default_width_x: 555,
        nominal_width_x: 700,
        ..Default::default()
    });
    let font = CffFont::parse(&data).unwrap();
    let mut sink = Sink::default();
    let met = font.outline(3, &mut sink).unwrap();
    assert_eq!(met.advance_width, Some(555.0));
    assert_ops(
        &sink.ops,
        &[
            Op::M(10.0, 0.0),
            Op::L(60.0, 0.0),
            Op::Z,
            Op::M(30.0, 60.0),
            Op::L(40.0, 60.0),
            Op::Z,
        ],
    );

    // 4. Sloppy non-monotonic and out-of-range CharStrings INDEX offsets never panic
    let mut bad = build_simple_cff(&SimpleCffSpec {
        charstrings: &[&cs_a, &cs_acc],
        ..Default::default()
    });
    // Locate the CharStrings INDEX (count=2, offSize=1, offsets=[1, 1+len(cs_a), 1+len(cs_a)+len(cs_acc)])
    let needle = [0x00, 0x02, 0x01, 0x01, (1 + cs_a.len()) as u8];
    let pos = bad.windows(needle.len()).position(|w| w == needle).expect("find cs index");
    // Corrupt offset[1] > offset[2] (non-monotonic for gid 1!)
    bad[pos + 4] = 0xFE;
    let font = CffFont::parse(&bad).unwrap();
    assert!(font.outline(0, &mut Sink::default()).is_err());
    assert!(font.outline(1, &mut Sink::default()).is_err());
}

#[test]
fn type1_inline_readstring_and_all_path_ops() {
    let mut cs = Vec::new();
    push_t1_int(&mut cs, 10);
    push_t1_int(&mut cs, 500);
    cs.push(13); // hsbw -> (10, 0)
    push_t1_int(&mut cs, 20);
    cs.push(4); // vmoveto -> (10, 20)
    push_t1_int(&mut cs, 30);
    push_t1_int(&mut cs, 40);
    cs.push(5); // rlineto -> (40, 60)
    for v in [10, 20, 30, 40] {
        push_t1_int(&mut cs, v);
    }
    cs.push(30); // vhcurveto -> (40,70),(60,100),(100,100)
    for v in [1, 2, 3, 4, 5, 6] {
        push_t1_int(&mut cs, v);
    }
    cs.push(8); // rrcurveto -> (101,102),(104,106),(109,112)
    cs.push(9); // closepath
    cs.push(14); // endchar

    // Unencrypted Type 1 font (no eexec, lenIV = -1) using inline `string currentfile exch readstring`
    let mut font_bytes = Vec::new();
    font_bytes.extend_from_slice(b"%!PS-AdobeFont-1.0: InlineTest\n");
    font_bytes.extend_from_slice(b"/FontType 1 def\n/Encoding StandardEncoding def\n");
    font_bytes.extend_from_slice(b"/lenIV -1 def\n/CharStrings 1 dict dup begin\n");
    font_bytes.extend_from_slice(format!("/A {} string currentfile exch readstring ", cs.len()).as_bytes());
    font_bytes.extend_from_slice(&cs);
    font_bytes.extend_from_slice(b" pop def\nend\n");

    let font = Type1Font::parse(&font_bytes, None, None).unwrap();
    let mut sink = Sink::default();
    let met = font.outline("A", &mut sink).unwrap();
    assert_eq!(met.advance_width, Some(500.0));
    assert_ops(
        &sink.ops,
        &[
            Op::M(10.0, 20.0),
            Op::L(40.0, 60.0),
            Op::C(40.0, 70.0, 60.0, 100.0, 100.0, 100.0),
            Op::C(101.0, 102.0, 104.0, 106.0, 109.0, 112.0),
            Op::Z,
        ],
    );
}
