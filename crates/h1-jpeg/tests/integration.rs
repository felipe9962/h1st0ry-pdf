use std::path::PathBuf;

use h1_jpeg::{Decoded, Error, Limits, decode, info};

fn data_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(name)
}

fn load(name: &str) -> Vec<u8> {
    std::fs::read(data_path(name)).unwrap_or_else(|e| panic!("failed to read {name}: {e}"))
}

/// Minimal PNM (P5/P6) parser for djpeg reference files (supports 8-bit and 12-bit maxval 4095).
fn parse_pnm(bytes: &[u8]) -> (u32, u32, u8, Vec<u8>) {
    let mut i = 0;
    let mut next_token = || -> String {
        while i < bytes.len() {
            if bytes[i] == b'#' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if bytes[i].is_ascii_whitespace() {
                i += 1;
            } else {
                break;
            }
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        String::from_utf8(bytes[start..i].to_vec()).unwrap()
    };

    let magic = next_token();
    let comps: u8 = match magic.as_str() {
        "P5" => 1,
        "P6" => 3,
        other => panic!("unexpected PNM magic: {other}"),
    };
    let w: u32 = next_token().parse().unwrap();
    let h: u32 = next_token().parse().unwrap();
    let maxval: u32 = next_token().parse().unwrap();
    // Single whitespace byte separating header from binary pixel data
    assert!(bytes[i].is_ascii_whitespace());
    i += 1;
    let raw = &bytes[i..];

    let pixels = if maxval <= 255 {
        assert_eq!(raw.len(), (w * h * u32::from(comps)) as usize);
        raw.to_vec()
    } else if maxval == 4095 {
        assert_eq!(raw.len(), (w * h * u32::from(comps) * 2) as usize);
        raw.as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                let v = u16::from_be_bytes(*c);
                ((u32::from(v) + 8) >> 4).min(255) as u8
            })
            .collect()
    } else {
        panic!("unsupported PNM maxval {maxval}");
    };
    (w, h, comps, pixels)
}

fn max_abs_diff(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| x.abs_diff(y))
        .max()
        .unwrap_or(0)
}

fn mean_abs_diff(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let sum: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum();
    sum as f64 / a.len() as f64
}

/// Strips all segments with marker `target_marker` from a JPEG byte stream (before first SOS).
fn strip_marker_before_sos(src: &[u8], target_marker: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    out.extend_from_slice(&src[..2]); // SOI
    let mut i = 2;
    while i < src.len() {
        assert_eq!(src[i], 0xFF);
        let m = src[i + 1];
        if m == 0xDA {
            out.extend_from_slice(&src[i..]);
            break;
        }
        let len = u16::from_be_bytes([src[i + 2], src[i + 3]]) as usize;
        let seg_end = i + 2 + len;
        if m != target_marker {
            out.extend_from_slice(&src[i..seg_end]);
        }
        i = seg_end;
    }
    out
}

/// Converts a JPEG into DNL form: patches SOF height to 0 and inserts a DNL marker right after
/// the first scan's entropy data (or before EOI for single-scan).
fn make_dnl_variant(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() + 6);
    out.extend_from_slice(&src[..2]); // SOI
    let mut i = 2;
    let mut orig_height = [0u8; 2];
    let mut in_first_scan = false;

    while i < src.len() {
        if !in_first_scan {
            assert_eq!(src[i], 0xFF);
            let m = src[i + 1];
            let len = u16::from_be_bytes([src[i + 2], src[i + 3]]) as usize;
            let seg_end = i + 2 + len;
            let mut seg = src[i..seg_end].to_vec();
            if matches!(m, 0xC0..=0xC2) {
                orig_height = [seg[5], seg[6]];
                seg[5] = 0;
                seg[6] = 0;
            }
            out.extend_from_slice(&seg);
            i = seg_end;
            if m == 0xDA {
                in_first_scan = true;
            }
        } else {
            // Copy entropy bytes until the first non-RST marker, then insert DNL right before it.
            let mut p = i;
            while p < src.len() {
                if src[p] == 0xFF && p + 1 < src.len() {
                    let next = src[p + 1];
                    if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                        p += 2;
                        continue;
                    }
                    if next == 0xFF {
                        p += 1;
                        continue;
                    }
                    break;
                }
                p += 1;
            }
            out.extend_from_slice(&src[i..p]);
            // Insert DNL marker segment: FF DC 00 04 <H_hi> <H_lo>
            out.extend_from_slice(&[0xFF, 0xDC, 0x00, 0x04, orig_height[0], orig_height[1]]);
            out.extend_from_slice(&src[p..]);
            break;
        }
    }
    out
}

#[test]
fn test_reference_vectors_against_djpeg() {
    let cases: &[(&str, &str, u8)] = &[
        ("gray.jpg", "gray.pgm", 2),
        ("rgb_444.jpg", "rgb_444.ppm", 2),
        ("rgb_422.jpg", "rgb_422.ppm", 3),
        ("rgb_420.jpg", "rgb_420.ppm", 3),
        ("rgb_440.jpg", "rgb_440.ppm", 6),
        ("rgb_411.jpg", "rgb_411.ppm", 3),
        ("rgb_3x2.jpg", "rgb_3x2.ppm", 4),
        ("progressive_420.jpg", "progressive_420.ppm", 3),
        ("progressive_444.jpg", "progressive_444.ppm", 2),
        ("restart_420.jpg", "restart_420.ppm", 3),
        ("non_interleaved.jpg", "non_interleaved.ppm", 3),
        ("optimized_huff.jpg", "optimized_huff.ppm", 3),
        ("adobe_rgb.jpg", "adobe_rgb.ppm", 2),
        ("ext_seq_16bit_dqt.jpg", "ext_seq_16bit_dqt.ppm", 3),
        ("seq_12bit.jpg", "seq_12bit.ppm", 3),
    ];

    let limits = Limits::default();
    for &(jpg_name, ref_name, max_tol) in cases {
        let jpg = load(jpg_name);
        let ref_bytes = load(ref_name);
        let (rw, rh, rc, ref_pix) = parse_pnm(&ref_bytes);

        let inf = info(&jpg).unwrap_or_else(|e| panic!("info({jpg_name}) failed: {e}"));
        assert_eq!(inf.width, rw, "{jpg_name} info width");
        assert_eq!(inf.height, rh, "{jpg_name} info height");
        assert_eq!(inf.components, rc, "{jpg_name} info components");

        let dec = decode(&jpg, None, 1, &limits)
            .unwrap_or_else(|e| panic!("decode({jpg_name}) failed: {e}"));
        assert_eq!(dec.width, rw, "{jpg_name} width");
        assert_eq!(dec.height, rh, "{jpg_name} height");
        assert_eq!(dec.components, rc, "{jpg_name} components");

        let max_d = max_abs_diff(&dec.data, &ref_pix);
        let mean_d = mean_abs_diff(&dec.data, &ref_pix);
        eprintln!(
            "vector {jpg_name:24}: max_diff={max_d:2} (tol={max_tol}), mean_diff={mean_d:.4}"
        );
        assert!(
            max_d <= max_tol,
            "{jpg_name}: max diff {max_d} exceeded tolerance {max_tol} (mean={mean_d:.4})"
        );
    }
}

#[test]
fn test_adobe_ycck_and_color_transform_rules() {
    let limits = Limits::default();

    // 1. Adobe YCCK (APP14 transform=2): ImageMagick cmyk:- reference is non-inverted CMYK,
    // while our decoder outputs Adobe-stored CMYK without inversion (= 255 - cmyk_ink).
    let ycck_jpg = load("adobe_ycck.jpg");
    let inf = info(&ycck_jpg).unwrap();
    assert_eq!(inf.components, 4);
    assert_eq!(inf.adobe_transform, Some(2));
    assert!(!inf.has_jfif);

    let dec = decode(&ycck_jpg, None, 1, &limits).unwrap();
    assert_eq!(dec.width, 53);
    assert_eq!(dec.height, 41);
    assert_eq!(dec.components, 4);

    let magick_cmyk = load("adobe_ycck.cmyk");
    assert_eq!(magick_cmyk.len(), dec.data.len());
    let expected_adobe_cmyk: Vec<u8> = magick_cmyk.iter().map(|&v| 255 - v).collect();
    let max_d = max_abs_diff(&dec.data, &expected_adobe_cmyk);
    eprintln!("vector adobe_ycck.jpg          : max_diff={max_d:2} vs 255-magick");
    assert!(max_d <= 3, "adobe_ycck max diff {max_d} > 3");

    // Explicitly passing color_transform = Some(true) matches default Adobe transform=2
    let dec_ct_true = decode(&ycck_jpg, Some(true), 1, &limits).unwrap();
    assert_eq!(dec.data, dec_ct_true.data);

    // Passing color_transform = Some(false) skips YCCK->CMYK (output differs significantly)
    let dec_ct_false = decode(&ycck_jpg, Some(false), 1, &limits).unwrap();
    assert_ne!(dec.data, dec_ct_false.data);

    // Patching APP14 transform from 2 -> 0 skips YCCK->CMYK and matches Some(false)
    let mut cmyk0 = ycck_jpg.clone();
    let adobe_pos = cmyk0.windows(5).position(|w| w == b"Adobe").unwrap();
    cmyk0[adobe_pos + 11] = 0;
    let dec_tr0 = decode(&cmyk0, None, 1, &limits).unwrap();
    assert_eq!(dec_tr0.data, dec_ct_false.data);

    // 2. Adobe RGB: stripping APP14 leaves component IDs 'R','G','B', which still skips YCbCr!
    let adobe_rgb = load("adobe_rgb.jpg");
    let inf_rgb = info(&adobe_rgb).unwrap();
    assert_eq!(inf_rgb.adobe_transform, Some(0));
    let dec_adobe_rgb = decode(&adobe_rgb, None, 1, &limits).unwrap();

    let rgb_no_app14 = strip_marker_before_sos(&adobe_rgb, 0xEE);
    let inf_no_app14 = info(&rgb_no_app14).unwrap();
    assert_eq!(inf_no_app14.adobe_transform, None);
    let dec_rgb_ids = decode(&rgb_no_app14, None, 1, &limits).unwrap();
    assert_eq!(dec_adobe_rgb.data, dec_rgb_ids.data);

    // Forcing color_transform = Some(true) on Adobe RGB applies YCbCr->RGB (changes pixels)
    let dec_forced_ycc = decode(&adobe_rgb, Some(true), 1, &limits).unwrap();
    assert_ne!(dec_adobe_rgb.data, dec_forced_ycc.data);

    // Forcing color_transform = Some(false) on JFIF YCbCr skips YCbCr->RGB
    let jfif_444 = load("rgb_444.jpg");
    assert!(info(&jfif_444).unwrap().has_jfif);
    let dec_ycc = decode(&jfif_444, None, 1, &limits).unwrap();
    let dec_raw = decode(&jfif_444, Some(false), 1, &limits).unwrap();
    assert_ne!(dec_ycc.data, dec_raw.data);
}

#[test]
fn test_scale_denom_downscaling() {
    let limits = Limits::default();
    let vectors = [
        "gray.jpg",
        "rgb_444.jpg",
        "rgb_422.jpg",
        "rgb_420.jpg",
        "rgb_440.jpg",
        "rgb_411.jpg",
        "rgb_3x2.jpg",
        "progressive_420.jpg",
        "non_interleaved.jpg",
        "adobe_ycck.jpg",
    ];

    for &name in &vectors {
        let jpg = load(name);
        let full = decode(&jpg, None, 1, &limits).unwrap();
        let nc = usize::from(full.components);

        for &denom in &[2u8, 4, 8] {
            let scaled = decode(&jpg, None, denom, &limits)
                .unwrap_or_else(|e| panic!("{name} scale 1/{denom} failed: {e}"));
            let exp_w = full.width.div_ceil(u32::from(denom));
            let exp_h = full.height.div_ceil(u32::from(denom));
            assert_eq!(scaled.width, exp_w, "{name} scale 1/{denom} width");
            assert_eq!(scaled.height, exp_h, "{name} scale 1/{denom} height");
            assert_eq!(scaled.components, full.components);
            assert_eq!(
                scaled.data.len(),
                (exp_w * exp_h * u32::from(full.components)) as usize
            );

            // Compare interior (complete denom x denom boxes, excluding partial right/bottom edge)
            // against a box filter of the full decode.
            let d = usize::from(denom);
            let full_boxes_w = (full.width as usize) / d;
            let full_boxes_h = (full.height as usize) / d;
            let mut max_diff = 0u8;
            let mut sum_diff = 0u64;
            let mut count = 0u64;

            for by in 0..full_boxes_h {
                for bx in 0..full_boxes_w {
                    for c in 0..nc {
                        let mut acc = 0u32;
                        for dy in 0..d {
                            for dx in 0..d {
                                let fx = bx * d + dx;
                                let fy = by * d + dy;
                                acc += u32::from(
                                    full.data[(fy * full.width as usize + fx) * nc + c],
                                );
                            }
                        }
                        let avg = ((acc + (d * d / 2) as u32) / (d * d) as u32) as u8;
                        let got = scaled.data[(by * scaled.width as usize + bx) * nc + c];
                        let diff = avg.abs_diff(got);
                        max_diff = max_diff.max(diff);
                        sum_diff += u64::from(diff);
                        count += 1;
                    }
                }
            }
            let mean_diff = sum_diff as f64 / count as f64;
            // Non-subsampled images match box-filtered full decode closely (< 2.0 mean);
            // chroma-subsampled images at 1/2 decode native chroma directly (matching djpeg -scale 1/2,
            // which differs from box(fancy-upsampled full) by ~12.6 mean / 99 max on sharp stripes).
            let (max_mean_tol, max_px_tol) = if name == "gray.jpg" || name == "rgb_444.jpg" {
                (2.0, 15u8)
            } else {
                (15.0, 110u8)
            };
            assert!(
                mean_diff < max_mean_tol,
                "{name} scale 1/{denom}: mean diff {mean_diff:.2} >= {max_mean_tol} (max={max_diff})"
            );
            assert!(
                max_diff <= max_px_tol,
                "{name} scale 1/{denom}: max diff {max_diff} > {max_px_tol} (mean={mean_diff:.2})"
            );
        }
    }
}

#[test]
fn test_dnl_marker_support() {
    let limits = Limits::default();
    for &name in &["rgb_420.jpg", "gray.jpg", "progressive_420.jpg", "non_interleaved.jpg"] {
        let orig = load(name);
        let dnl = make_dnl_variant(&orig);

        let inf = info(&dnl).unwrap();
        assert_eq!(inf.height, 0, "{name} DNL header height should be 0");

        let expected = decode(&orig, None, 1, &limits).unwrap();
        let got = decode(&dnl, None, 1, &limits)
            .unwrap_or_else(|e| panic!("DNL decode of {name} failed: {e}"));
        assert_eq!(got.width, expected.width);
        assert_eq!(got.height, expected.height);
        assert_eq!(got.data, expected.data, "{name} DNL pixels must match");
    }
}

#[test]
fn test_missing_dht_annex_k_fallback() {
    let limits = Limits::default();
    for &name in &["rgb_420.jpg", "gray.jpg", "rgb_444.jpg"] {
        let orig = load(name);
        let no_dht = strip_marker_before_sos(&orig, 0xC4);
        let expected = decode(&orig, None, 1, &limits).unwrap();
        let got = decode(&no_dht, None, 1, &limits)
            .unwrap_or_else(|e| panic!("Annex K fallback failed for {name}: {e}"));
        assert_eq!(got.data, expected.data, "{name} Annex K fallback must be exact");
    }

    // Referencing table selector 2 when no DHT is present must return clean Error, not panic.
    let mut bad_tbl = strip_marker_before_sos(&load("gray.jpg"), 0xC4);
    let sos_pos = bad_tbl.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
    // SOS payload: [len_hi, len_lo, Ns=1, Cs, Td_Ta, Ss, Se, AhAl]
    bad_tbl[sos_pos + 6] = 0x22; // Td=2, Ta=2 (undefined)
    assert!(decode(&bad_tbl, None, 1, &limits).is_err());
}

#[test]
fn test_restart_resynchronization_after_corruption() {
    let limits = Limits::default();
    let orig = load("restart_420.jpg");
    let expected = decode(&orig, None, 1, &limits).unwrap();

    // Locate the first RST0 (0xFF 0xD0) and RST1 (0xFF 0xD1) markers in the entropy stream.
    let sos_pos = orig.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
    let rst0 = orig[sos_pos..]
        .windows(2)
        .position(|w| w == [0xFF, 0xD0])
        .unwrap()
        + sos_pos;
    let rst1 = orig[rst0 + 2..]
        .windows(2)
        .position(|w| w == [0xFF, 0xD1])
        .unwrap()
        + rst0
        + 2;

    // Corrupt bytes inside restart interval 1 (between RST0 and RST1) without touching RST1.
    let mut corrupted = orig.clone();
    for b in &mut corrupted[rst0 + 2..rst1.min(rst0 + 10)] {
        *b ^= 0x5A;
    }

    let got = decode(&corrupted, None, 1, &limits).unwrap();
    assert_eq!(got.width, expected.width);
    assert_eq!(got.height, expected.height);

    // Bottom rows (y = 34..41, well inside MCU row 2 / intervals 2 & 3 after RST1) must match!
    let row_bytes = (got.width * 3) as usize;
    let bottom_start = 34 * row_bytes;
    assert_eq!(
        &got.data[bottom_start..],
        &expected.data[bottom_start..],
        "decoder failed to resynchronize after corrupt restart interval"
    );

    // Also test destroying RST1 itself so the decoder must skip interval 2 and align onto RST2!
    let mut skipped_rst = orig.clone();
    skipped_rst[rst0 + 4] ^= 0xFF;
    skipped_rst[rst1 + 1] = 0x00; // destroy RST1 marker
    let got_skip = decode(&skipped_rst, None, 1, &limits).unwrap();
    // Interval 3 covers MCUs 9..12 (row 2, x = 16..53, y = 34..41).
    // Start at x = 17 because x = 16 blends 1/4 chroma from skipped MCU 8 (col 0).
    for y in 34..got.height as usize {
        let off = y * row_bytes + 17 * 3;
        let end = (y + 1) * row_bytes;
        assert_eq!(
            &got_skip.data[off..end],
            &expected.data[off..end],
            "decoder failed to resync to RST2 at row {y}"
        );
    }
}

#[test]
fn test_dqt_redefinition_between_scans() {
    let limits = Limits::default();
    let orig = load("non_interleaved.jpg");
    let orig_dec = decode(&orig, None, 1, &limits).unwrap();

    // Find the second SOS marker in non_interleaved.jpg and insert a DQT segment
    // redefining table 1 (chroma) right before it.
    let first_sos = orig.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
    let second_sos = orig[first_sos + 2..]
        .windows(2)
        .position(|w| w == [0xFF, 0xDA])
        .unwrap()
        + first_sos
        + 2;

    let mut modified = Vec::with_capacity(orig.len() + 69);
    modified.extend_from_slice(&orig[..second_sos]);
    // DQT segment: FF DB, len = 67 (0x0043), pq=0 | tq=1, 64 entries of value 1
    modified.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x01]);
    modified.extend_from_slice(&[1u8; 64]);
    modified.extend_from_slice(&orig[second_sos..]);

    let mod_dec = decode(&modified, None, 1, &limits).unwrap();
    assert_eq!(mod_dec.width, orig_dec.width);
    assert_eq!(mod_dec.height, orig_dec.height);
    // Redefining chroma Q-table to all 1s must visibly change the output vs original.
    assert_ne!(mod_dec.data, orig_dec.data);
}

#[test]
fn test_truncated_and_missing_eoi_returns_partial_image() {
    let limits = Limits::default();

    for &name in &[
        "rgb_420.jpg",
        "gray.jpg",
        "progressive_420.jpg",
        "non_interleaved.jpg",
    ] {
        let orig = load(name);
        let full = decode(&orig, None, 1, &limits).unwrap();

        // Missing EOI (strip trailing 0xFF 0xD9) -> still decodes cleanly!
        let no_eoi = &orig[..orig.len() - 2];
        let dec_no_eoi = decode(no_eoi, None, 1, &limits).unwrap();
        assert_eq!(dec_no_eoi.width, full.width);
        assert_eq!(dec_no_eoi.height, full.height);
        assert_eq!(dec_no_eoi.data, full.data);

        // Truncated at ~60% -> returns partial image with full dimensions
        let cut = (orig.len() * 60) / 100;
        let dec_partial = decode(&orig[..cut], None, 1, &limits)
            .unwrap_or_else(|e| panic!("truncated {name} returned error: {e}"));
        assert_eq!(dec_partial.width, full.width);
        assert_eq!(dec_partial.height, full.height);
        assert_eq!(dec_partial.components, full.components);
        assert_eq!(dec_partial.data.len(), full.data.len());

        // For baseline/gray, the top row should match the full decode!
        if name == "rgb_420.jpg" || name == "gray.jpg" {
            let first_row_len = (full.width * u32::from(full.components)) as usize;
            assert_eq!(
                &dec_partial.data[..first_row_len],
                &full.data[..first_row_len],
                "top row of truncated {name} should match full decode"
            );
        }

        // Truncated right after SOF (before SOS) -> returns valid mid-gray image
        let sof_pos = orig
            .windows(2)
            .position(|w| w[0] == 0xFF && matches!(w[1], 0xC0..=0xC2))
            .unwrap();
        let sof_len = u16::from_be_bytes([orig[sof_pos + 2], orig[sof_pos + 3]]) as usize;
        let after_sof = &orig[..sof_pos + 2 + sof_len];
        let dec_sof_only = decode(after_sof, None, 1, &limits).unwrap();
        assert_eq!(dec_sof_only.width, full.width);
        assert_eq!(dec_sof_only.height, full.height);
        assert!(dec_sof_only.data.iter().all(|&b| b == 128));
    }
}

#[test]
fn test_garbage_between_markers_and_fill_bytes() {
    let limits = Limits::default();
    let orig = load("rgb_420.jpg");
    let expected = decode(&orig, None, 1, &limits).unwrap();

    // Inject non-0xFF garbage + multiple 0xFF fill bytes right before SOF and SOS.
    let mut noisy = Vec::with_capacity(orig.len() + 32);
    noisy.extend_from_slice(&orig[..2]);
    let mut i = 2;
    while i < orig.len() {
        let m = orig[i + 1];
        if m == 0xC0 || m == 0xDA {
            noisy.extend_from_slice(b"GARBAGE\x00\x12\x34\xFF\xFF\xFF");
        }
        if m == 0xDA {
            noisy.extend_from_slice(&orig[i..]);
            break;
        }
        let len = u16::from_be_bytes([orig[i + 2], orig[i + 3]]) as usize;
        noisy.extend_from_slice(&orig[i..i + 2 + len]);
        i += 2 + len;
    }

    let got = decode(&noisy, None, 1, &limits).unwrap();
    assert_eq!(got.data, expected.data);
}

#[test]
fn test_malformed_headers_and_limits() {
    let limits = Limits::default();

    // Empty / non-JPEG
    assert!(matches!(info(&[]), Err(Error::InvalidFormat(_))));
    assert!(matches!(decode(b"PNG!", None, 1, &limits), Err(Error::InvalidFormat(_))));

    // Invalid scale_denom
    let valid = load("gray.jpg");
    for &bad_scale in &[0u8, 3, 5, 7, 16, 255] {
        assert!(matches!(
            decode(&valid, None, bad_scale, &limits),
            Err(Error::InvalidParameter(_))
        ));
    }

    // 65535 x 65535 huge frame -> rejected by Limits::default() immediately without OOM
    let huge_sof: Vec<u8> = vec![
        0xFF, 0xD8, // SOI
        0xFF, 0xC0, 0x00, 0x0B, // SOF0, len=11
        0x08, // precision=8
        0xFF, 0xFF, // height=65535
        0xFF, 0xFF, // width=65535
        0x01, // 1 component
        0x01, 0x11, 0x00, // id=1, 1x1, qt=0
        0xFF, 0xD9,
    ];
    assert!(matches!(
        decode(&huge_sof, None, 1, &limits),
        Err(Error::LimitExceeded(_))
    ));
    // Also rejected with scale_denom=8 because full pixels exceed max_pixels
    assert!(matches!(
        decode(&huge_sof, None, 8, &limits),
        Err(Error::LimitExceeded(_))
    ));

    // Tight max_alloc_bytes
    let tiny_limits = Limits {
        max_pixels: 1 << 28,
        max_alloc_bytes: 100,
        until: None,
    };
    assert!(matches!(
        decode(&valid, None, 1, &tiny_limits),
        Err(Error::LimitExceeded(_))
    ));

    // Tight max_pixels
    let tiny_px = Limits {
        max_pixels: 100,
        max_alloc_bytes: 1 << 20,
        until: None,
    };
    assert!(matches!(
        decode(&valid, None, 1, &tiny_px),
        Err(Error::LimitExceeded(_))
    ));

    // Unsupported SOF3 (lossless) and SOF9 (arithmetic)
    for &sof_marker in &[0xC3u8, 0xC9, 0xCA] {
        let unsupported = vec![
            0xFF, 0xD8, 0xFF, sof_marker, 0x00, 0x0B, 0x08, 0x00, 0x10, 0x00, 0x10, 0x01, 0x01,
            0x11, 0x00, 0xFF, 0xD9,
        ];
        assert!(matches!(
            decode(&unsupported, None, 1, &limits),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(info(&unsupported), Err(Error::Unsupported(_))));
    }

    // 2 components -> Error
    let two_comp = vec![
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0E, 0x08, 0x00, 0x08, 0x00, 0x08, 0x02, 0x01, 0x11, 0x00,
        0x02, 0x11, 0x00, 0xFF, 0xD9,
    ];
    assert!(matches!(
        decode(&two_comp, None, 1, &limits),
        Err(Error::Unsupported(_))
    ));

    // 5 components -> Error
    let five_comp = vec![
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x17, 0x08, 0x00, 0x08, 0x00, 0x08, 0x05,
        1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 4, 0x11, 0, 5, 0x11, 0,
        0xFF, 0xD9,
    ];
    assert!(matches!(
        decode(&five_comp, None, 1, &limits),
        Err(Error::Unsupported(_))
    ));

    // Zero width -> Error
    let zero_w = vec![
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x08, 0x00, 0x00, 0x01, 0x01, 0x11, 0x00,
        0xFF, 0xD9,
    ];
    assert!(matches!(
        decode(&zero_w, None, 1, &limits),
        Err(Error::InvalidFormat(_))
    ));

    // Bad segment length (< 2)
    let bad_len = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x01, 0xFF, 0xD9];
    assert!(matches!(
        decode(&bad_len, None, 1, &limits),
        Err(Error::InvalidFormat(_))
    ));

    // Quantization table id > 3
    let bad_dqt = vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x43, 0x04];
    let mut bad_dqt_full = bad_dqt;
    bad_dqt_full.extend_from_slice(&[1u8; 64]);
    assert!(matches!(
        decode(&bad_dqt_full, None, 1, &limits),
        Err(Error::InvalidFormat(_))
    ));

    // Huffman code lengths overflowing code space (e.g. 3 codes of length 1!)
    let mut bad_dht = vec![0xFF, 0xD8, 0xFF, 0xC4, 0x00, 0x16, 0x00];
    bad_dht.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    bad_dht.extend_from_slice(&[0, 1, 2]);
    assert!(matches!(
        decode(&bad_dht, None, 1, &limits),
        Err(Error::InvalidFormat(_))
    ));

    // SOS component count mismatch (SOF has 1 component, SOS claims 2)
    let mut bad_sos = load("gray.jpg");
    let sos_pos = bad_sos.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
    bad_sos[sos_pos + 4] = 2; // Ns = 2 on 1-comp image
    assert!(matches!(
        decode(&bad_sos, None, 1, &limits),
        Err(Error::InvalidFormat(_))
    ));
}

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next() as usize) % bound
        }
    }
}

#[test]
fn test_deterministic_mutation_fuzz_25000() {
    let corpus_names = [
        "gray.jpg",
        "rgb_444.jpg",
        "rgb_422.jpg",
        "rgb_420.jpg",
        "rgb_440.jpg",
        "rgb_411.jpg",
        "rgb_3x2.jpg",
        "progressive_420.jpg",
        "progressive_444.jpg",
        "restart_420.jpg",
        "non_interleaved.jpg",
        "optimized_huff.jpg",
        "adobe_rgb.jpg",
        "adobe_ycck.jpg",
        "ext_seq_16bit_dqt.jpg",
        "seq_12bit.jpg",
    ];
    let mut corpus: Vec<Vec<u8>> = corpus_names.iter().map(|n| load(n)).collect();
    // Also include DNL and DHT-less variants in the seed corpus
    corpus.push(make_dnl_variant(&corpus[3]));
    corpus.push(strip_marker_before_sos(&corpus[3], 0xC4));

    let limits = Limits {
        max_pixels: 1 << 20,          // 1 MP cap during fuzzing
        max_alloc_bytes: 8 * 1024 * 1024, // 8 MiB cap
        until: None,
    };
    let scales = [1u8, 2, 4, 8];
    let cts = [None, Some(true), Some(false)];

    let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);
    let iterations = 25_000usize;
    let mut ok_count = 0usize;

    for iter in 0..iterations {
        let base = &corpus[rng.usize(corpus.len())];
        let mut buf = base.clone();

        let num_ops = 1 + rng.usize(4);
        for _ in 0..num_ops {
            if buf.is_empty() {
                break;
            }
            match rng.usize(7) {
                0 => {
                    // Single bit flip
                    let idx = rng.usize(buf.len());
                    let bit = 1u8 << rng.usize(8);
                    buf[idx] ^= bit;
                }
                1 => {
                    // Byte overwrite (biased toward interesting boundary values)
                    let idx = rng.usize(buf.len());
                    buf[idx] = match rng.usize(6) {
                        0 => 0x00,
                        1 => 0xFF,
                        2 => 0x7F,
                        3 => 0x80,
                        4 => 0xDA,
                        _ => rng.next() as u8,
                    };
                }
                2 => {
                    // Truncation
                    let cut = rng.usize(buf.len());
                    buf.truncate(cut);
                }
                3 => {
                    // Byte insertion (including marker-like 0xFF XX pairs)
                    let idx = rng.usize(buf.len() + 1);
                    if rng.usize(2) == 0 {
                        let m = rng.next() as u8;
                        buf.insert(idx, 0xFF);
                        buf.insert(idx + 1, m);
                    } else {
                        let b = rng.next() as u8;
                        buf.insert(idx, b);
                    }
                }
                4 => {
                    // Byte range deletion
                    let start = rng.usize(buf.len());
                    let del = 1 + rng.usize((buf.len() - start).min(16));
                    buf.drain(start..start + del);
                }
                5 => {
                    // Extreme 16-bit header field overwrite in first 256 bytes
                    let max_off = buf.len().min(256);
                    if max_off >= 2 {
                        let idx = rng.usize(max_off - 1);
                        let val: [u8; 2] = match rng.usize(4) {
                            0 => [0x00, 0x00],
                            1 => [0xFF, 0xFF],
                            2 => [0x00, 0x01],
                            _ => [0x80, 0x00],
                        };
                        buf[idx] = val[0];
                        buf[idx + 1] = val[1];
                    }
                }
                _ => {
                    // Splice a slice from another seed file
                    let other = &corpus[rng.usize(corpus.len())];
                    let dst = rng.usize(buf.len());
                    let src_start = rng.usize(other.len());
                    let slice_len = rng.usize((other.len() - src_start).min(32));
                    let end = (dst + slice_len).min(buf.len());
                    let copy_len = end - dst;
                    buf[dst..end].copy_from_slice(&other[src_start..src_start + copy_len]);
                }
            }
        }

        let _ = info(&buf);
        let scale = scales[iter % scales.len()];
        let ct = cts[(iter / 4) % cts.len()];
        if let Ok(Decoded {
            width,
            height,
            components,
            data,
        }) = decode(&buf, ct, scale, &limits)
        {
            ok_count += 1;
            assert!(width > 0 && height > 0);
            assert!(matches!(components, 1 | 3 | 4));
            let expected_len = (width as usize) * (height as usize) * usize::from(components);
            assert_eq!(data.len(), expected_len);
            assert!(data.len() <= limits.max_alloc_bytes);
        }
    }

    eprintln!(
        "fuzz complete: {iterations} mutations, {ok_count} decoded Ok, {} returned Err",
        iterations - ok_count
    );
    assert!(ok_count > 1000, "sanity check: expected many mutated files to still decode");
}
