//! Comparison with the results of other codecs. `gen/generate.py` makes the vectors and describes
//! the manifest.

use h1_jpx::{ColorSpace, Decoded, Limits, decode, info};
use std::collections::HashSet;
use std::path::Path;

fn load(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn decode_file(name: &str, reduce: u8) -> Decoded {
    decode(&load(name), reduce, &Limits::default())
        .unwrap_or_else(|e| panic!("{name}, reduce {reduce}: {e}"))
}

/// The samples with opacity after the colours of each pixel.
fn interleave(image: &Decoded) -> Vec<u8> {
    let Some(alpha) = &image.alpha else {
        return image.data.clone();
    };
    let pixels = image.data.chunks_exact(usize::from(image.components));
    let with_alpha = pixels.zip(alpha).flat_map(|(p, a)| p.iter().chain([a]));
    with_alpha.copied().collect()
}

fn largest_difference(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len(), "number of samples");
    let differences = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b));
    differences.max().unwrap_or(0)
}

fn mean_difference(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len(), "number of samples");
    let total: u64 = a
        .iter()
        .zip(b)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    total as f64 / a.len() as f64
}

#[test]
fn vectors_match_the_reference() {
    let manifest = String::from_utf8(load("manifest.txt")).unwrap();
    let mut failures = Vec::new();
    let mut checked = 0;
    for line in manifest.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let [
            file,
            expected,
            reduce,
            width,
            height,
            colours,
            alpha,
            space,
            tolerance,
        ] = fields[..]
        else {
            panic!("bad line: {line}");
        };
        let space = match space {
            "unknown" => ColorSpace::IccOrUnknown,
            "rgb" => ColorSpace::Rgb,
            "gray" => ColorSpace::Gray,
            "lab" => ColorSpace::Lab,
            "ycc" => ColorSpace::Ycc,
            "cmyk" => ColorSpace::Cmyk,
            _ => panic!("bad line: {line}"),
        };
        let image = decode_file(file, reduce.parse().unwrap());
        assert_eq!(image.width.to_string(), width, "{line}");
        assert_eq!(image.height.to_string(), height, "{line}");
        assert_eq!(image.components.to_string(), colours, "{line}");
        assert_eq!(image.color_space, space, "{line}");
        assert_eq!(image.alpha.is_some(), alpha != "none", "{line}");
        assert_eq!(
            image.premultiplied_alpha,
            alpha == "premultiplied",
            "{line}"
        );

        let headers = info(&load(file)).unwrap();
        assert_eq!(headers.color_space, space, "{line}");
        assert_eq!(headers.has_alpha, alpha != "none", "{line}");
        assert_eq!(
            headers.bits.len(),
            usize::from(headers.components),
            "{line}"
        );
        if reduce == "0" {
            assert_eq!(
                (headers.width, headers.height),
                (image.width, image.height),
                "{line}"
            );
        }

        let difference = largest_difference(&interleave(&image), &load(expected));
        if difference > tolerance.parse().unwrap() {
            failures.push(format!("{file}, reduce {reduce}: differs by {difference}"));
        }
        checked += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(checked >= 130, "only {checked} vectors");
}

/// Images of 1 to 5 samples a side, at even and odd positions, with both wavelets.
#[test]
fn tiny_images_match_the_reference() {
    let records = load("tiny.bin");
    let mut rest = records.as_slice();
    let mut checked = 0;
    while let [width, height, high, low, tail @ ..] = rest {
        let (stream, tail) = tail.split_at(usize::from(u16::from_be_bytes([*high, *low])));
        let (expected, tail) = tail.split_at(usize::from(*width) * usize::from(*height));
        let image = decode(stream, 0, &Limits::default()).unwrap();
        assert_eq!(
            (image.width, image.height),
            (u32::from(*width), u32::from(*height))
        );
        let tolerance = u8::from(checked >= 80);
        let difference = largest_difference(&image.data, expected);
        assert!(
            difference <= tolerance,
            "record {checked}, {width}x{height}: {difference}"
        );
        // Whatever the reduction, there is an image.
        for reduce in 1..5 {
            let image = decode(stream, reduce, &Limits::default()).unwrap();
            assert!(image.width >= 1 && image.height >= 1);
            assert_eq!(image.data.len(), (image.width * image.height) as usize);
        }
        rest = tail;
        checked += 1;
    }
    assert_eq!(checked, 160);
}

#[test]
fn info_describes_the_codestream() {
    let describe = |name: &str| {
        let i = info(&load(name)).unwrap();
        (
            (i.width, i.height, i.components),
            i.bits,
            i.signed,
            i.has_palette,
            i.has_alpha,
        )
    };
    assert_eq!(
        describe("mixed_components.jp2"),
        (
            (101, 77, 3),
            vec![8, 12, 5],
            vec![false, false, true],
            false,
            false
        )
    );
    assert_eq!(
        describe("gray_s16_53.j2k"),
        ((61, 47, 1), vec![16], vec![true], false, false)
    );
    assert_eq!(
        describe("rgba.jp2"),
        ((64, 48, 4), vec![8; 4], vec![false; 4], false, true)
    );
    // The components are those of the codestream, not those of the palette.
    assert_eq!(
        describe("palette_rgb.jp2"),
        ((64, 48, 1), vec![4], vec![false], true, false)
    );
    assert_eq!(
        describe("palette_12_bits_alpha.jp2"),
        ((64, 48, 2), vec![8; 2], vec![false; 2], true, true)
    );
}

#[test]
fn reduction_stops_at_the_levels_that_there_are() {
    let whole = decode_file("levels_0.j2k", 3);
    assert_eq!((whole.width, whole.height), (113, 89));
    assert!(whole.data == load("src_rgb.raw"));

    let five = decode_file("rct_53.jp2", 5);
    assert_eq!((five.width, five.height), (4, 3));
    for reduce in [6, 33, 255] {
        assert!(decode_file("rct_53.jp2", reduce).data == five.data);
    }
    // 9 levels, but an image has at least one pixel.
    let one = decode_file("levels_9.j2k", 9);
    assert_eq!((one.width, one.height), (1, 1));
}

#[test]
fn limits_apply_to_the_reduced_image() {
    let data = load("rct_53.jp2");
    let limits = |max_pixels, max_alloc_bytes| Limits {
        max_pixels,
        max_alloc_bytes,
        until: None,
    };
    assert!(decode(&data, 0, &limits(113 * 89, 1 << 24)).is_ok());
    assert!(decode(&data, 0, &limits(113 * 89 - 1, 1 << 24)).is_err());
    assert!(decode(&data, 1, &limits(57 * 45, 1 << 24)).is_ok());
    assert!(decode(&data, 0, &limits(113 * 89, 20_000)).is_err());
}

/// What is left of a truncated file is worth showing: with half of the file and with 95 % of it, the
/// mean error is not above that of OpenJPEG.
#[test]
fn truncated_files_lose_quality_only() {
    let source = load("src_rgb.raw");
    for (name, half, end) in [("layers_20.j2k", 11.4, 4.6), ("layers_97.j2k", 15.2, 13.0)] {
        let data = load(name);
        let difference = |percent: usize| {
            let part = &data[..data.len() * percent / 100];
            let image = decode(part, 0, &Limits::default()).unwrap();
            assert_eq!((image.width, image.height), (113, 89));
            mean_difference(&image.data, &source)
        };
        let differences: Vec<f64> = [20, 50, 95].into_iter().map(difference).collect();
        assert!(
            differences.is_sorted_by(|a, b| a > b),
            "{name}: {differences:?}"
        );
        assert!(differences[1] < half, "{name}: {differences:?}");
        assert!(differences[2] < end, "{name}: {differences:?}");
    }

    // Tiles are independent: those before the cut are intact.
    let data = load("tiles_53.jp2");
    let image = decode(&data[..data.len() / 2], 0, &Limits::default()).unwrap();
    let first_row_of_tiles = 113 * 29 * 3;
    assert!(image.data[..first_row_of_tiles] == source[..first_row_of_tiles]);
    // Nothing is known of the last one.
    assert_eq!(image.data[image.data.len() - 3..], [128; 3]);

    // The headers alone give an empty image.
    let data = load("levels_0.j2k");
    let headers = data.windows(2).position(|w| w == [0xFF, 0x90]).unwrap();
    for end in [headers, headers + 5, headers + 12, headers + 14] {
        let image = decode(&data[..end], 0, &Limits::default()).unwrap();
        assert!(image.data.iter().all(|&v| v == 128), "{end} bytes");
    }
}

/// A damaged tile-part does not affect the others.
#[test]
fn a_missing_tile_leaves_the_others_intact() {
    let source = load("src_rgb.raw");
    let mut data = load("tiles_53.jp2");
    let starts: Vec<usize> = (0..data.len() - 1)
        .filter(|&i| data[i..].starts_with(&[0xFF, 0x90, 0, 10]))
        .collect();
    assert_eq!(starts.len(), 16);
    // Of the second tile: no packet header makes sense.
    let (from, to) = (starts[1] + 14, starts[2]);
    data[from..to].fill(0xFF);
    let image = decode(&data, 0, &Limits::default()).unwrap();
    let mut damaged = HashSet::new();
    for (i, (a, b)) in image.data.iter().zip(&source).enumerate() {
        if a != b {
            damaged.insert((i / 3 % 113 / 37, i / 3 / 113 / 29));
        }
    }
    assert_eq!(damaged, HashSet::from([(1, 0)]));
}
