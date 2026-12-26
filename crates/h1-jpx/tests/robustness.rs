//! Damaged, random and hostile input: always an answer, soon, within the limits.

use h1_jpx::{Decoded, Error, Limits, decode, info};
use std::path::Path;
use std::time::{Duration, Instant};

const LIMITS: Limits = Limits {
    max_pixels: 1 << 20,
    max_alloc_bytes: 32 << 20,
    until: None,
};

/// xorshift64
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// The encoded vectors, in a fixed order.
fn vectors() -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "jp2" || e == "j2k"))
        .collect();
    files.sort();
    assert!(files.len() > 90);
    files
        .iter()
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(p).unwrap(),
            )
        })
        .collect()
}

fn check(image: &Decoded, limits: &Limits) {
    let pixels = u64::from(image.width) * u64::from(image.height);
    assert!((1..=limits.max_pixels).contains(&pixels));
    assert!(matches!(image.components, 1 | 3 | 4));
    assert_eq!(
        image.data.len() as u64,
        pixels * u64::from(image.components)
    );
    if let Some(alpha) = &image.alpha {
        assert_eq!(alpha.len() as u64, pixels);
    }
    assert!(image.alpha.is_some() || !image.premultiplied_alpha);
}

/// Returns whether there was an image.
fn exercise(data: &[u8], reduce: u8) -> bool {
    let headers = info(data);
    match decode(data, reduce, &LIMITS) {
        Ok(image) => {
            check(&image, &LIMITS);
            let headers = headers.expect("headers of an image that can be decoded");
            assert_eq!(headers.color_space, image.color_space);
            assert_eq!(headers.has_alpha, image.alpha.is_some());
            assert!(image.width <= headers.width && image.height <= headers.height);
            true
        }
        Err(error) => {
            assert!(!error.to_string().is_empty());
            false
        }
    }
}

#[test]
fn truncated_files() {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    for (name, data) in vectors() {
        let tiles = data.windows(2).position(|w| w == [0xFF, 0x90]).unwrap();
        for _ in 0..12 {
            let len = random.below(data.len());
            let decoded = exercise(&data[..len], random.below(4) as u8);
            // From the end of the main header on there is always an image.
            assert!(decoded || len < tiles, "{name} cut to {len} bytes");
        }
        // Every length that cuts a header.
        for len in 0..(tiles + 20).min(data.len()) {
            let decoded = exercise(&data[..len], 0);
            assert!(decoded || len < tiles, "{name} cut to {len} bytes");
        }
    }
}

#[test]
fn damaged_files() {
    let mut random = Random(0xD1B5_4A32_D192_ED03);
    let vectors = vectors();
    let mut decoded = 0;
    for (_, data) in &vectors {
        for round in 0..40 {
            let mut data = data.clone();
            // Most rounds damage the headers, where every bit counts.
            let end = match round % 4 {
                0 => data.len(),
                1 => data.len().min(1000),
                _ => data.len().min(200),
            };
            for _ in 0..1 + random.below(8) {
                let at = random.below(end);
                match random.below(4) {
                    0 | 1 => data[at] ^= 1 << random.below(8),
                    2 => data[at] = random.next() as u8,
                    _ => {
                        let len = random.below(16).min(data.len() - at);
                        data[at..at + len].fill(if random.below(2) == 0 { 0xFF } else { 0 });
                    }
                }
            }
            decoded += usize::from(exercise(&data, random.below(9) as u8));
        }
    }
    // The damage must not be so bad that it tests the header parser only.
    assert!(decoded > vectors.len() * 10, "{decoded} decoded");
}

#[test]
fn rearranged_files() {
    let mut random = Random(0x94D0_49BB_1331_11EB);
    let vectors = vectors();
    for (_, data) in &vectors {
        for _ in 0..12 {
            let (a, b) = (random.below(data.len()), random.below(data.len()));
            let (a, b) = (a.min(b), a.max(b));
            let other = &vectors[random.below(vectors.len())].1;
            let cut = random.below(other.len());
            let mixed = match random.below(3) {
                0 => [&data[..a], &data[b..]].concat(),
                1 => [&data[..b], &data[a..]].concat(),
                _ => [&data[..a], &other[cut..]].concat(),
            };
            exercise(&mixed, 0);
        }
    }
}

#[test]
fn random_data() {
    let mut random = Random(0xBF58_476D_1CE4_E5B9);
    let vector =
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/order_rpcl.j2k"));
    let vector = vector.unwrap();
    let tiles = vector.windows(2).position(|w| w == [0xFF, 0x90]).unwrap();
    for round in 0..3000 {
        let noise: Vec<u8> = (0..random.below(600))
            .map(|_| random.next() as u8)
            .collect();
        // Alone, after a signature, and as the contents of a tile-part.
        let data = match round % 4 {
            0 => noise,
            1 => [&[0xFF, 0x4F, 0xFF, 0x51][..], &noise].concat(),
            2 => [&[0, 0, 0, 12][..], b"jP  \r\n\x87\n", &noise].concat(),
            _ => [&vector[..tiles + 14], &noise].concat(),
        };
        let decoded = exercise(&data, 0);
        assert!(decoded || round % 4 != 3);
    }
}

/// A codestream with components of 8 bits and an empty tile-part for each of `parts`.
fn codestream(
    size: (u32, u32),
    tile: (u32, u32),
    components: u16,
    levels: u8,
    parts: &[u16],
) -> Vec<u8> {
    let mut out = vec![0xFF, 0x4F, 0xFF, 0x51];
    out.extend((38u16.wrapping_add(components.wrapping_mul(3))).to_be_bytes());
    out.extend([0, 0]);
    for v in [size.0, size.1, 0, 0, tile.0, tile.1, 0, 0] {
        out.extend(v.to_be_bytes());
    }
    out.extend(components.to_be_bytes());
    out.extend([7, 1, 1].repeat(usize::from(components)));
    // LRCP, one layer, code-blocks of 64 × 64, 5-3 wavelet.
    out.extend([0xFF, 0x52, 0, 12, 0, 0, 0, 1, 0, levels, 4, 4, 0, 1]);
    out.extend([0xFF, 0x5C, 0, 4 + 3 * levels, 0x40]);
    out.extend([0x40].repeat(1 + 3 * usize::from(levels)));
    for tile in parts {
        out.extend([0xFF, 0x90, 0, 10]);
        out.extend(tile.to_be_bytes());
        out.extend([0, 0, 0, 14, 0, 1, 0xFF, 0x93]);
    }
    out.extend([0xFF, 0xD9]);
    out
}

fn assert_quick<T>(what: &str, action: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = action();
    let elapsed = start.elapsed();
    println!("{what}: {elapsed:?}");
    let limit = if cfg!(debug_assertions) { 30 } else { 3 };
    assert!(
        elapsed < Duration::from_secs(limit),
        "{what} took {elapsed:?}"
    );
    result
}

#[test]
fn oversized_headers_are_refused() {
    const MAX: u32 = u32::MAX;
    // The builder makes valid files.
    let image = decode(&codestream((100, 80), (100, 80), 3, 5, &[0]), 0, &LIMITS).unwrap();
    assert_eq!((image.width, image.height, image.components), (100, 80, 3));
    assert!(image.data.iter().all(|&v| v == 128));

    let limit = |result| matches!(result, Error::LimitExceeded(_));
    let invalid = |result| matches!(result, Error::InvalidMarker(_));
    type Expected = fn(Error) -> bool;
    let cases: [(&str, Vec<u8>, Expected); 11] = [
        (
            "huge image",
            codestream((MAX, MAX), (MAX, MAX), 3, 5, &[0]),
            limit,
        ),
        (
            "huge image, 32 levels",
            codestream((MAX, MAX), (MAX, MAX), 1, 32, &[0]),
            limit,
        ),
        (
            "billions of tiles",
            codestream((MAX, MAX), (1, 1), 1, 0, &[0]),
            limit,
        ),
        (
            "millions of tiles",
            codestream((4000, 4000), (1, 1), 1, 0, &[0, 1, 2]),
            limit,
        ),
        (
            "huge and flat",
            codestream((MAX, 1), (MAX, 1), 1, 5, &[0]),
            limit,
        ),
        (
            "16384 components",
            codestream((16, 16), (16, 16), 16384, 5, &[0]),
            limit,
        ),
        (
            "large with 1000 components",
            codestream((60_000, 60_000), (60_000, 60_000), 1000, 5, &[0]),
            limit,
        ),
        ("no size", codestream((0, 0), (1, 1), 1, 5, &[0]), invalid),
        (
            "no tile size",
            codestream((10, 10), (0, 0), 1, 5, &[0]),
            invalid,
        ),
        (
            "no components",
            codestream((10, 10), (10, 10), 0, 5, &[0]),
            invalid,
        ),
        (
            "33 levels",
            codestream((10, 10), (10, 10), 1, 33, &[0]),
            invalid,
        ),
    ];
    for (what, data, expected) in cases {
        for limits in [LIMITS, Limits::default()] {
            match assert_quick(what, || decode(&data, 0, &limits)) {
                Ok(image) => panic!("{what}: {} × {}", image.width, image.height),
                Err(error) => assert!(expected(error.clone()), "{what}: {error}"),
            }
        }
        let _ = assert_quick(what, || info(&data));
    }
}

/// Files of other parts of the standard get an error that says so, not noise.
#[test]
fn other_parts_of_the_standard_are_unsupported() {
    let part_1 = codestream((10, 10), (10, 10), 3, 5, &[0]);
    let cod = part_1.windows(2).position(|w| w == [0xFF, 0x52]).unwrap();
    // Offsets of the component transform, code-block style and wavelet; and values from Part 2,
    // Part 15 and Part 2.
    for (at, value) in [(8, 2), (12, 0x40), (13, 2)] {
        let mut data = part_1.clone();
        data[cod + at] = value;
        let error = decode(&data, 0, &LIMITS).unwrap_err();
        assert!(matches!(error, Error::Unsupported(_)), "{at}: {error}");
        assert_eq!(info(&data).unwrap_err(), error);
    }
}

/// Valid files that ask for much more work than their size suggests.
#[test]
fn cheap_requests_for_much_work() {
    let limits = Limits {
        max_pixels: 1 << 24,
        max_alloc_bytes: 512 << 20,
        until: None,
    };
    let tiles: Vec<u16> = (0..=u16::MAX - 1).collect();
    let cases = [
        (
            "1024 components",
            codestream((1024, 1024), (1024, 1024), 1024, 5, &[0]),
        ),
        (
            "1024 components in 1024 tiles",
            codestream((32, 32), (1, 1), 1024, 5, &tiles[..1024]),
        ),
        ("65535 tiles", codestream((255, 257), (1, 1), 3, 5, &tiles)),
        (
            "repeated tile-parts",
            codestream((4096, 4096), (4096, 4096), 1, 5, &[0; 60_000]),
        ),
        (
            "nothing but size",
            codestream((4096, 4096), (4096, 4096), 3, 32, &[0]),
        ),
    ];
    for (what, data) in &cases {
        let result = assert_quick(what, || decode(data, 0, &limits));
        if let Ok(image) = result {
            check(&image, &limits);
        }
    }
}

#[test]
fn a_file_is_given_up_when_its_time_is_over() {
    let data = codestream((100, 80), (100, 80), 3, 5, &[0]);
    let by = |until| Limits { until, ..LIMITS };
    let late = decode(&data, 0, &by(Some(Instant::now())));
    assert_eq!(late.err(), Some(Error::LimitExceeded("time")));
    let soon = decode(&data, 0, &by(Some(Instant::now() + Duration::from_secs(3600)))).unwrap();
    assert!(soon.data == decode(&data, 0, &LIMITS).unwrap().data);
}
