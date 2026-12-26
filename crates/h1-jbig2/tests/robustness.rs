//! Hostile input: nothing may panic, take long or give a page that breaks the limits.

mod streams;

use std::time::{Duration, Instant};

use h1_jbig2::{Bitmap, Error, Limits, decode};
use streams::{GLOBALS, PAGE_1, PAGE_2, PAGE_3, bytes};

const SMALL: Limits = Limits {
    max_pixels: 1 << 16,
    max_alloc_bytes: 1 << 20,
    until: None,
};

/// Decodes a stream and checks the page, if there is one.
fn decode_checked(data: &[u8], globals: Option<&[u8]>, limits: &Limits) -> Result<Bitmap, Error> {
    let result = decode(data, globals, limits);
    if let Ok(page) = &result {
        let row_bytes = page.width.div_ceil(8) as usize;
        assert!(u64::from(page.width) * u64::from(page.height) <= limits.max_pixels);
        assert!(page.data.len() as u64 <= limits.max_alloc_bytes);
        assert_eq!(page.data.len(), row_bytes * page.height as usize);
    }
    result
}

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() >> 32) as usize % bound
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

#[test]
fn truncated_streams() {
    let globals = bytes(GLOBALS);
    for page in [PAGE_1, PAGE_2, PAGE_3] {
        let page = bytes(page);
        for len in 0..page.len() {
            let result = decode_checked(&page[..len], Some(&globals), &SMALL);
            // The page information comes first. The last 2 of its 11 + 19 bytes are not needed.
            assert_eq!(result.is_ok(), len >= 28, "{len} bytes");
        }
        for len in 0..globals.len() {
            decode_checked(&page, Some(&globals[..len]), &SMALL).unwrap();
        }
    }
}

#[test]
fn flipped_bits() {
    let globals = bytes(GLOBALS);
    let mut rng = XorShift(0x1234_5678_9ABC_DEF1);
    for page in [PAGE_1, PAGE_2, PAGE_3] {
        let page = bytes(page);
        for bit in 0..page.len() * 8 {
            let mut data = page.clone();
            data[bit / 8] ^= 0x80 >> (bit % 8);
            let _ = decode_checked(&data, Some(&globals), &SMALL);
            // And with a few more, anywhere.
            for _ in 0..1 + rng.below(6) {
                let i = rng.below(data.len());
                data[i] ^= 1 << rng.below(8);
            }
            let _ = decode_checked(&data, Some(&globals), &SMALL);
        }
        for bit in 0..globals.len() * 8 {
            let mut globals = globals.clone();
            globals[bit / 8] ^= 0x80 >> (bit % 8);
            let _ = decode_checked(&page, Some(&globals), &SMALL);
        }
    }
}

#[test]
fn random_bytes() {
    let mut rng = XorShift(0xFEDC_BA98_7654_3211);
    for _ in 0..5000 {
        let len = rng.below(300);
        let data = rng.bytes(len);
        let globals = rng.bytes(len / 2);
        let _ = decode_checked(&data, Some(&globals), &SMALL);
    }
}

/// Appends a segment to a stream.
fn segment(stream: &mut Vec<u8>, number: u32, kind: u8, references: &[u8], data: &[u8]) {
    stream.extend(number.to_be_bytes());
    stream.extend([kind, (references.len() as u8) << 5]);
    stream.extend(references);
    stream.push(1);
    stream.extend((data.len() as u32).to_be_bytes());
    stream.extend(data);
}

fn page_information(width: u32, height: u32) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend(width.to_be_bytes());
    data.extend(height.to_be_bytes());
    data.extend([0; 11]);
    data
}

/// Region information that says 100 × 100 pixels at the origin.
const REGION: [u8; 17] = [0, 0, 0, 100, 0, 0, 0, 100, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// Random data in segments with valid headers and region information, so that it gets to the decoding
/// procedures.
#[test]
fn random_segments() {
    let mut rng = XorShift(0x0F1E_2D3C_4B5A_6979);
    let kinds = [
        0, 4, 6, 7, 16, 20, 22, 23, 36, 38, 39, 40, 42, 43, 50, 53, 62,
    ];
    for _ in 0..5000 {
        let mut stream = Vec::new();
        segment(&mut stream, 0, 48, &[], &page_information(100, 100));
        for number in 1..2 + rng.below(8) as u8 {
            let kind = kinds[rng.below(kinds.len())];
            let mut data = Vec::new();
            if matches!(kind, 4..=7 | 20..=43) {
                data.extend(REGION);
            }
            let len = rng.below(80);
            data.extend(rng.bytes(len));
            // Counts are more likely to be believed if they are small.
            for byte in data.iter_mut().skip(17) {
                if rng.below(3) == 0 {
                    *byte = 0;
                }
            }
            let references: Vec<u8> = (0..rng.below(4))
                .map(|_| rng.below(number.into()) as u8)
                .collect();
            segment(&mut stream, number.into(), kind, &references, &data);
        }
        decode_checked(&stream, None, &SMALL).unwrap();
    }
}

/// Decodes with the default limits, which let through more than any other, and little time.
fn decode_quickly(data: &[u8]) -> Result<Bitmap, Error> {
    let start = Instant::now();
    let result = decode_checked(data, None, &Limits::default());
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(500), "took {elapsed:?}");
    result
}

#[test]
fn huge_pages_are_refused() {
    let max = u32::MAX;
    for (width, height) in [
        (max, max),
        (max, 1 << 16),
        (1 << 16, max - 1),
        (max, 1),
        (1 << 14, (1 << 14) + 1),
    ] {
        let mut stream = Vec::new();
        segment(&mut stream, 0, 48, &[], &page_information(width, height));
        let result = decode_quickly(&stream);
        assert!(
            matches!(result, Err(Error::LimitExceeded(_))),
            "{width} × {height}"
        );
    }
}

/// Segments that announce as much as their fields can say. The page is not affected.
#[test]
fn huge_segments_are_refused() {
    let max = [0xFF; 4];
    let huge_region = [&max[..], &max, &[0; 9]].concat();
    let segments: &[(&str, u8, Vec<u8>)] = &[
        // Arithmetic coding, template 0, nominal positions, 2^32 - 1 exported and new symbols.
        (
            "arithmetic symbol dictionary",
            0,
            [&[0, 0, 3, 255, 253, 255, 2, 254, 254, 254], &max[..], &max].concat(),
        ),
        (
            "Huffman symbol dictionary",
            0,
            [&[0, 1], &max[..], &max].concat(),
        ),
        (
            "symbol dictionary that exports too much",
            0,
            [&[0, 1], &max[..], &[0, 0, 0, 1]].concat(),
        ),
        (
            "arithmetic text with many instances",
            6,
            [&REGION[..], &[0, 0], &max].concat(),
        ),
        (
            "Huffman text with many instances",
            6,
            [&REGION[..], &[0, 1, 0, 0], &max].concat(),
        ),
        ("huge text", 6, [&huge_region[..], &[0; 6]].concat()),
        (
            "pattern dictionary",
            16,
            [&[0, 255, 255][..], &max].concat(),
        ),
        (
            "pattern dictionary with MMR",
            16,
            [&[1, 1, 1][..], &max].concat(),
        ),
        (
            "halftone with a huge grid",
            22,
            [&REGION[..], &[0], &max, &max, &[0; 12]].concat(),
        ),
        ("huge halftone", 22, [&huge_region[..], &[0; 21]].concat()),
        ("huge generic region", 38, {
            [&huge_region[..], &[0, 3, 255, 253, 255, 2, 254, 254, 254]].concat()
        }),
        (
            "huge generic region with MMR",
            38,
            [&huge_region[..], &[1]].concat(),
        ),
        (
            "huge refinement region",
            42,
            [&huge_region[..], &[1]].concat(),
        ),
        // From -2^31 to 2^31 - 1 in lines of one value.
        (
            "table",
            53,
            [&[0][..], &[0x80, 0, 0, 0], &[0x7F, 255, 255, 255]].concat(),
        ),
    ];
    for (name, kind, header) in segments {
        for filler in [0, 0x55, 0xFF] {
            let mut stream = Vec::new();
            segment(&mut stream, 0, 48, &[], &page_information(100, 100));
            let mut data = header.clone();
            data.extend([filler; 2000]);
            segment(&mut stream, 1, *kind, &[], &data);
            let page = decode_quickly(&stream).unwrap();
            assert_eq!((page.width, page.height), (100, 100), "{name}");
        }
    }
}

#[test]
fn huge_segment_headers_are_refused() {
    let mut page = Vec::new();
    segment(&mut page, 0, 48, &[], &page_information(100, 100));
    // 2^29 - 1 referred-to segments, and a segment of 4 GiB.
    let headers: [&[u8]; 3] = [
        &[0, 0, 0, 1, 6, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0],
        &[0, 0, 0, 1, 38, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF],
        &[0, 0, 0, 1, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFE],
    ];
    for header in headers {
        let stream = [&page[..], header, &[0; 500]].concat();
        let page = decode_quickly(&stream).unwrap();
        assert!(page.data.iter().all(|&byte| byte == 0));
    }
}
