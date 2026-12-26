//! Files made to exhaust a reader: they have to be opened, or refused, at once.

use h1_core::doc::Document;
use h1_core::object::{ObjRef, Object};
use std::time::{Duration, Instant};

/// A file built object by object.
#[derive(Default)]
struct Pdf {
    bytes: Vec<u8>,
}

impl Pdf {
    fn new() -> Pdf {
        Pdf { bytes: b"%PDF-1.7\n".to_vec() }
    }

    fn put(&mut self, s: &str) -> usize {
        let at = self.bytes.len();
        self.bytes.extend_from_slice(s.as_bytes());
        at
    }

    /// Adds `num 0 obj body endobj` and gives its place.
    fn obj(&mut self, num: u32, body: &str) -> usize {
        self.put(&format!("{num} 0 obj\n{body}\nendobj\n"))
    }

    /// Adds a section with an entry for each object and gives its place.
    fn xref(&mut self, entries: &[(u32, usize)], trailer: &str) -> usize {
        let at = self.put("xref\n");
        for (n, p) in entries {
            self.put(&format!("{n} 1\n{p:010} 00000 n \n"));
        }
        self.put(&format!("trailer\n<<{trailer}>>\n"));
        at
    }

    fn end(mut self, xref: usize) -> Vec<u8> {
        self.put(&format!("startxref\n{xref}\n%%EOF\n"));
        self.bytes
    }
}

fn quick<T>(f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let r = f();
    assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
    r
}

/// Many sections, whose entries leave no room for a table with a place for each number.
#[test]
fn numbers_that_go_very_high() {
    let mut f = Pdf::new();
    let entries = [
        (1, f.obj(1, "<</Type/Catalog/Pages 2 0 R>>")),
        (2, f.obj(2, "<</Type/Pages/Count 1/Kids[4000000000 0 R]>>")),
        (4_000_000_000, f.obj(4_000_000_000, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>")),
    ];
    let mut at = f.xref(&entries, "/Root 1 0 R/Size 4294967295");
    for i in 0..40u32 {
        let new = f.obj(10 + i % 7 * 500_000_000, &format!("({i})"));
        at = f.xref(&[(10 + i % 7 * 500_000_000, new)], &format!("/Root 1 0 R/Size 4294967295/Prev {at}"));
    }
    let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
    assert_eq!(doc.page_count(), 1);
    assert_eq!(doc.page(0).unwrap().media_box.x1, 7.0);
    // The newest one of each.
    let get = |num| match doc.get(ObjRef { num, generation: 0 }) {
        Object::Str(s) => String::from_utf8_lossy(&s).into_owned(),
        o => panic!("{o:?}"),
    };
    assert_eq!((get(10), get(3_000_000_010)), ("35".into(), "34".into()));
}

/// Hundreds of thousands of sections, and more entries than are put in one table.
#[test]
fn sections_and_entries_without_end() {
    let mut f = Pdf::new();
    let missing: String = (10..100_000).map(|i| format!("{i} 0 R ")).collect();
    let places = [
        0,
        f.obj(1, "<</Type/Catalog/Pages 2 0 R>>"),
        f.put("3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>endobj\n"),
        f.obj(2, &format!("<</Type/Pages/Count 1/Kids[{missing}3 0 R]>>")),
    ];
    let (many, big) = (300_000, 34_000_000);
    let index = "0 1 ".repeat(many);
    let at = f.put(&format!(
        "9 0 obj<</Type/XRef/Root 1 0 R/Size 9/W[0 1 0]/Index[{index}0 4 200000 {big}]/Length {}>>stream\n",
        many + 4 + big
    ));
    f.bytes.resize(f.bytes.len() + many, 0);
    f.bytes.extend([places[0], places[1], places[3], places[2]].map(|p| p as u8));
    f.bytes.resize(f.bytes.len() + big, 0);
    f.put("\nendstream endobj\n");
    let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
    assert_eq!(quick(|| doc.page(0)).unwrap().media_box.x1, 7.0);
}

/// Many sections of a file like any other.
#[test]
fn many_sections() {
    let mut f = Pdf::new();
    let entries = [
        (1, f.obj(1, "<</Type/Catalog/Pages 2 0 R>>")),
        (2, f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>")),
        (3, f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>")),
    ];
    let mut at = f.xref(&entries, "/Root 1 0 R/Size 9");
    for i in 0..60u32 {
        let new = f.obj(3, &format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 {} 9]>>", 10 + i));
        at = f.xref(&[(3, new)], &format!("/Root 1 0 R/Size 9/Prev {at}"));
    }
    let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
    assert_eq!(doc.page(0).unwrap().media_box.x1, 69.0);
}

/// A page tree that goes through itself, in a file that says it has thousands of millions of objects.
#[test]
fn page_tree_in_a_circle() {
    for (kids, count) in [("[2 0 R]", 4_000_000_000u64), ("[3 0 R]", 5), ("[4 0 R 2 0 R]", 4_000_000_000), ("[4 0 R 3 0 R]", 90)] {
        let mut f = Pdf::new();
        let entries = [
            (1, f.obj(1, "<</Type/Catalog/Pages 2 0 R>>")),
            (2, f.obj(2, &format!("<</Type/Pages/Count {count}/Kids{kids}>>"))),
            (3, f.obj(3, "<</Type/Pages/Count 88/Kids[2 0 R]>>")),
            (4, f.obj(4, "<</Type/Page/MediaBox[0 0 7 9]>>")),
            (4_294_967_290, f.obj(4_294_967_290, "null")),
        ];
        let at = f.xref(&entries, "/Root 1 0 R/Size 4294967291");
        quick(|| {
            let doc = Document::from_bytes(f.end(at)).unwrap();
            assert!(doc.page_count() < 100, "{}", doc.page_count());
            for i in 0..doc.page_count() {
                assert_eq!(doc.page(i).is_ok(), i == 0 && kids.starts_with("[4"), "{kids} {i}");
            }
            doc.each_page(|_| true);
        });
    }
}

/// A page that names the same content a hundred times: together it is not held whole by whoever
/// says how much it is ready to hold, and stream by stream it is all there.
#[test]
fn content_named_again_and_again() {
    let piece = format!("{}0 0 1 1 re f", " ".repeat(1 << 16));
    for (times, whole) in [(100usize, false), (3, true), (1, true)] {
        let mut f = Pdf::new();
        let contents = if times == 1 { "5 0 R".to_string() } else { format!("[{}]", "5 0 R ".repeat(times)) };
        let entries = [
            (1, f.obj(1, "<</Type/Catalog/Pages 2 0 R>>")),
            (2, f.obj(2, "<</Type/Pages/Count 1/Kids[4 0 R]>>")),
            (4, f.obj(4, &format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]/Contents {contents}>>"))),
            (5, f.obj(5, &format!("<</Length {}>>\nstream\n{piece}\nendstream", piece.len()))),
        ];
        let at = f.xref(&entries, "/Root 1 0 R/Size 6");
        let doc = Document::from_bytes(f.end(at)).unwrap();
        let page = doc.page(0).unwrap();
        let all = doc.page_content(&page);
        let lines = if times == 1 { 0 } else { times };
        assert_eq!(all.len(), times * piece.len() + lines);
        assert_eq!(doc.page_content_streams(&page).len(), times);
        // As much as two of the pieces: the streams before the last come to more only in the first.
        let within = doc.page_content_within(&page, 2 * piece.len() + 2);
        assert_eq!(within.is_some(), whole, "{times} times");
        assert!(within.is_none_or(|w| w == all), "{times} times");
        assert!(doc.page_content_within(&page, usize::MAX).is_some_and(|w| w == all));
    }
}

/// Trailers, objects and pages with a string that is never closed: each one goes on to the end.
#[test]
fn strings_without_end() {
    let mut f = Pdf::new();
    f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
    f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>");
    f.bytes.extend_from_slice("trailer(".repeat(300_000).as_bytes());
    let doc = quick(|| Document::from_bytes(f.bytes).unwrap());
    assert_eq!(doc.page(0).unwrap().media_box.x1, 7.0);

    let n = 100_000u32;
    let mut f = Pdf::new();
    f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    let kids: String = (0..n).map(|i| format!("{} 0 R ", 10 + i)).collect();
    f.obj(2, &format!("<</Type/Pages/Count {}/Kids[{kids}3 0 R]>>", n + 1));
    f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>");
    for i in 0..n {
        f.put(&format!("{} 0 obj<</Type/ObjStm/Kids 5/A(", 10 + i));
    }
    quick(|| {
        if let Ok(doc) = Document::from_bytes(f.bytes) {
            let _ = doc.page(doc.page_count() - 1);
        }
    });

    // Streams without end, whose length is wrong.
    let mut f = Pdf::new();
    f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
    f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>");
    for i in 0..n {
        f.put(&format!("{} 0 obj<</Type/ObjStm/N 1/First 4/Length 9>>stream\n", 10 + i));
    }
    let doc = quick(|| Document::from_bytes(f.bytes).unwrap());
    assert_eq!(doc.page_count(), 1);
}

/// Object streams that all end where the last one does.
#[test]
fn streams_with_one_end() {
    let mut f = Pdf::new();
    f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
    f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>");
    for i in 0..100_000 {
        f.put(&format!("{} 0 obj<</Type/ObjStm/N 1/First 4>>stream\n", 10 + i));
    }
    f.put("\nendstream endobj\n");
    let doc = quick(|| Document::from_bytes(f.bytes).unwrap());
    assert_eq!(doc.page(0).unwrap().media_box.x1, 7.0);
}

/// Non-cyclic huge and negative /Count values, deep page tree cycles, and indirect /Kids cycles.
#[test]
fn huge_counts_and_deeper_page_tree_cycles() {
    for count in ["999999999999", "-5", "0"] {
        let mut f = Pdf::new();
        let entries = [
            (1, f.obj(1, "<</Type/Catalog/Pages 2 0 R>>")),
            (2, f.obj(2, &format!("<</Type/Pages/Count {count}/Kids[3 0 R]>>"))),
            (3, f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>")),
        ];
        let at = f.xref(&entries, "/Root 1 0 R/Size 4");
        let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
        assert_eq!(doc.page_count(), 1, "count={count}");
        assert_eq!(doc.page(0).unwrap().media_box.x1, 7.0);
    }

    // 3-node cycle 2 -> 3 -> 4 -> 3 plus indirect /Kids referencing itself.
    let mut f = Pdf::new();
    let entries = [
        (1, f.obj(1, "<</Type/Catalog/Pages 2 0 R>>")),
        (2, f.obj(2, "<</Type/Pages/Count 50/Kids[5 0 R 3 0 R]>>")),
        (3, f.obj(3, "<</Type/Pages/Count 49/Kids[4 0 R]>>")),
        (4, f.obj(4, "<</Type/Pages/Count 49/Kids[3 0 R]>>")),
        (5, f.obj(5, "<</Type/Page/MediaBox[0 0 7 9]>>")),
    ];
    let at = f.xref(&entries, "/Root 1 0 R/Size 6");
    quick(|| {
        let doc = Document::from_bytes(f.end(at)).unwrap();
        assert_eq!(doc.page(0).unwrap().media_box.x1, 7.0);
        for i in 1..doc.page_count().min(10) {
            assert!(doc.page(i).is_err());
        }
        doc.each_page(|_| true);
    });
}

/// Cross-reference tables and streams with absurd /Size, /Index and /W entries.
#[test]
fn xref_with_absurd_sizes() {
    // Classic xref declaring two billion entries falls back to repair at once.
    let mut f = Pdf::new();
    f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
    f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 11 13]>>");
    let at = f.put("xref\n0 2000000000\ntrailer\n<</Root 1 0 R/Size 2000000000>>\n");
    let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
    assert_eq!(doc.page(0).unwrap().media_box.x1, 11.0);

    // XRef streams with absurd /Size, /Index and degenerate /W.
    for extra in [
        "/Size 4294967295/Index[0 4294967295]/W[1 8 8]",
        "/Size 4294967295/Index[4000000000 1000000000]/W[1 4 4]",
        "/Size 10/Index[-5 10 0 1000000]/W[0 0 0]",
        "/Size 10/W[100 100 100]",
    ] {
        let mut f = Pdf::new();
        f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
        f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
        f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 11 13]>>");
        let at = f.obj(4, &format!("<</Type/XRef/Root 1 0 R{extra}/Length 17>>stream\n0123456789abcdef0\nendstream"));
        let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
        assert_eq!(doc.page(0).unwrap().media_box.x1, 11.0, "{extra}");
    }
}

/// Object streams that contain themselves, mutually reference each other, or hide their own
/// /Length, /N or /First inside themselves.
#[test]
fn object_streams_that_contain_themselves() {
    // Helper: 1-byte type, 4-byte field2, 2-byte field3 (7 bytes per xref stream entry).
    let entry = |ty: u8, f2: u32, f3: u16| -> [u8; 7] {
        let b2 = f2.to_be_bytes();
        let b3 = f3.to_be_bytes();
        [ty, b2[0], b2[1], b2[2], b2[3], b3[0], b3[1]]
    };

    // 1) XRef stream puts ObjStm 10 inside ObjStm 10, and mutual cycle 11 <-> 12;
    //    ObjStm 13 is at a real offset but its /Length, /N and /First point to object 14 inside 13,
    //    and its /Extends points to 13 itself.
    let mut f = Pdf::new();
    let o1 = f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    let o2 = f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
    let o3 = f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>");
    let stm_body = "13 0 14 15 <</Self true>> 10";
    let o13 = f.obj(
        13,
        &format!("<</Type/ObjStm/Length 14 0 R/N 14 0 R/First 14 0 R/Extends 13 0 R>>stream\n{stm_body}\nendstream"),
    );
    let mut xdata = Vec::new();
    xdata.extend_from_slice(&entry(0, 0, 0)); // 0
    xdata.extend_from_slice(&entry(1, o1 as u32, 0)); // 1
    xdata.extend_from_slice(&entry(1, o2 as u32, 0)); // 2
    xdata.extend_from_slice(&entry(1, o3 as u32, 0)); // 3
    for _ in 4..10 {
        xdata.extend_from_slice(&entry(0, 0, 0));
    }
    xdata.extend_from_slice(&entry(2, 10, 0)); // 10 -> inside 10
    xdata.extend_from_slice(&entry(2, 12, 0)); // 11 -> inside 12
    xdata.extend_from_slice(&entry(2, 11, 0)); // 12 -> inside 11
    xdata.extend_from_slice(&entry(1, o13 as u32, 0)); // 13 -> at file offset
    xdata.extend_from_slice(&entry(2, 13, 1)); // 14 -> inside 13 (which needs 14 for /Length /N /First!)
    let at = f.put(&format!(
        "15 0 obj\n<</Type/XRef/Root 1 0 R/Size 15/W[1 4 2]/Length {}>>\nstream\n",
        xdata.len(),
    ));
    f.bytes.extend_from_slice(&xdata);
    f.put("\nendstream\nendobj\n");
    let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
    assert_eq!(doc.page_count(), 1);
    quick(|| {
        for num in [10, 11, 12, 14] {
            let _ = doc.get(ObjRef { num, generation: 0 });
        }
    });

    // 2) Repair-mode file where an ObjStm declares its own object number inside its index.
    let mut f = Pdf::new();
    f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
    f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>");
    let self_body = "10 0 <</Type/ObjStm>>";
    f.obj(10, &format!("<</Type/ObjStm/N 1/First 5/Length {}>>stream\n{self_body}\nendstream", self_body.len()));
    f.put("trailer<</Root 1 0 R>>\n%%EOF\n");
    let doc = quick(|| Document::from_bytes(f.bytes).unwrap());
    assert_eq!(doc.page_count(), 1);
    quick(|| {
        let _ = doc.get(ObjRef { num: 10, generation: 0 });
    });
}

/// Builds a valid fixed-Huffman zlib stream expanding `0x00` followed by `reps` copies of
/// `(length=258, distance=1)` (`1 + 258 * reps` zero bytes at ~158:1 compression).
fn flate_zero_bomb(reps: usize) -> Vec<u8> {
    let mut out = vec![0x78u8, 0x01]; // zlib header (no preset dict)
    let mut buf = 0u64;
    let mut n = 0u32;
    let mut put = |bits: u32, len: u32, dst: &mut Vec<u8>| {
        buf |= (bits as u64) << n;
        n += len;
        while n >= 8 {
            dst.push(buf as u8);
            buf >>= 8;
            n -= 8;
        }
    };
    put(0b011, 3, &mut out); // BFINAL=1, BTYPE=01 (fixed Huffman)
    // Literal 0: 8-bit code 00110000 reversed -> 00001100 = 0x0C.
    put(0x0C, 8, &mut out);
    // Symbol 285 (len=258, 0 extra): 8-bit code 11000101 reversed -> 10100011 = 0xA3;
    // distance 0 (dist=1, 0 extra): 5-bit code 00000. Together: 13 bits = 0x00A3.
    for _ in 0..reps {
        put(0x00A3, 13, &mut out);
    }
    put(0, 7, &mut out); // EOB symbol 256 (7 zero bits)
    if n > 0 {
        out.push(buf as u8);
    }
    // Adler-32 of all zeros is (n_bytes % 65521) << 16 | 1.
    let len = (1 + 258 * reps) as u64;
    let s2 = (len % 65521) as u32;
    out.extend_from_slice(&((s2 << 16) | 1).to_be_bytes());
    out
}

/// Builds a valid fixed-Huffman zlib stream expanding to `pairs` copies of `[129, 0]` (each pair
/// expands to 128 zeros under RunLengthDecode -> `128 * pairs` bytes total).
fn flate_rl_bomb(pairs: usize) -> Vec<u8> {
    let mut out = vec![0x78u8, 0x01];
    let mut buf = 0u64;
    let mut n = 0u32;
    let mut put = |bits: u32, len: u32, dst: &mut Vec<u8>| {
        buf |= (bits as u64) << n;
        n += len;
        while n >= 8 {
            dst.push(buf as u8);
            buf >>= 8;
            n -= 8;
        }
    };
    // Fixed Huffman literal encoding helper.
    let lit = |b: u8| -> (u32, u32) {
        if b <= 143 {
            let c = (0x30u32 + b as u32).reverse_bits() >> 24;
            (c, 8)
        } else {
            let c = (0x190u32 + (b as u32 - 144)).reverse_bits() >> 23;
            (c, 9)
        }
    };
    put(0b011, 3, &mut out);
    let (c0, l0) = lit(129);
    let (c1, l1) = lit(0);
    put(c0, l0, &mut out);
    put(c1, l1, &mut out);
    // Symbol 285 (len=258, 0xA3 in 8 bits) + distance 1 (dist=2, 5-bit code 00001 reversed = 10000 = 0x10).
    let match_bits = 0xA3u32 | (0x10u32 << 8);
    let reps = pairs.saturating_sub(1) / 129;
    for _ in 0..reps {
        put(match_bits, 13, &mut out);
    }
    put(0, 7, &mut out);
    if n > 0 {
        out.push(buf as u8);
    }
    out.extend_from_slice(&[0, 0, 0, 0]);
    out
}

/// Builds a valid LZW stream expanding to tens of megabytes of zeros from a few kilobytes.
fn lzw_zero_bomb(repeats: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0u32;
    let mut put = |code: u32, width: u32, dst: &mut Vec<u8>| {
        buf = (buf << width) | (code & ((1 << width) - 1));
        bits += width;
        while bits >= 8 {
            bits -= 8;
            dst.push((buf >> bits) as u8);
        }
    };
    // EarlyChange=1: width bumps when next + 1 == 1 << width.
    put(256, 9, &mut out); // clear
    put(0, 9, &mut out); // first literal 0
    let mut width = 9u32;
    let mut next = 258usize;
    let mut prev_code = 0u32;
    // Grow table entries of all zeros up to code 4095 (length 3838 bytes of zeros!).
    while next < 4096 {
        put(prev_code, width, &mut out);
        prev_code = next as u32;
        next += 1;
        if next + 1 >= (1 << width) && width < 12 {
            width += 1;
        }
    }
    for _ in 0..repeats {
        put(4095, 12, &mut out);
    }
    put(257, 12, &mut out); // EOD
    if bits > 0 {
        out.push((buf << (8 - bits)) as u8);
    }
    out
}

/// Decompression bombs across Flate, LZW, RunLength, PNG predictors, XRef streams and ObjStms must
/// finish quickly and keep memory bounded.
#[test]
fn decompression_bombs_stay_bounded() {
    let cap = 1 << 20; // 1 MiB

    // 1) Direct filter caps: ~160 MB Flate bomb, ~38 MB LZW bomb, ~16 MB RunLength bomb.
    let flate_big = flate_zero_bomb(650_000); // ~1.05 MB -> ~167 MB uncompressed
    assert!(flate_big.len() < 1_200_000);
    let (v, ok) = quick(|| h1_core::inflate::inflate(&flate_big, true, 0, cap));
    assert!(!ok && v.len() == cap, "flate cap: ok={ok} len={}", v.len());

    let lzw_big = lzw_zero_bomb(10_000); // ~20 KB -> ~38 MB uncompressed
    let v = quick(|| h1_core::filters::lzw(&lzw_big, true, cap));
    assert!(v.len() <= cap && v.len() > cap / 2, "lzw cap: len={}", v.len());

    let rl_big: Vec<u8> = [129u8, 0].repeat(130_000); // ~260 KB -> ~16.6 MB
    let v = quick(|| h1_core::filters::run_length(&rl_big, cap));
    assert_eq!(v.len(), cap, "run_length cap");

    // 2) 32 GiB PNG predictor bomb from a 10-byte stream: must allocate ~10 bytes, not 32 GiB.
    let tiny = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9];
    let p = h1_core::filters::PredictorParams { predictor: 12, colors: 64, bpc: 16, columns: 1 << 28 };
    let v = quick(|| h1_core::filters::unpredict(tiny.to_vec(), &p));
    assert_eq!(v, &tiny[1..]);

    // 3) PDF stream with chained Flate -> RunLength expanding to ~200 MB, bounded via decode_stream_max,
    //    and a PDF stream with the 32 GiB PNG predictor parameters.
    let chain_raw = flate_rl_bomb(1_600_000); // ~20 KB -> ~3.2 MB -> ~200 MB under RunLengthDecode
    let mut f = Pdf::new();
    let o1 = f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    let o2 = f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
    let o3 = f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>");
    let o4 = f.put(&format!(
        "4 0 obj\n<</Filter[/FlateDecode/RunLengthDecode]/Length {}>>\nstream\n",
        chain_raw.len(),
    ));
    f.bytes.extend_from_slice(&chain_raw);
    f.put("\nendstream\nendobj\n");
    let o5 = f.put("5 0 obj\n<</Filter/FlateDecode/DecodeParms<</Predictor 12/Colors 64/BitsPerComponent 16/Columns 268435456>>/Length 18>>\nstream\n");
    // zlib.compress(bytes(range(10)))
    f.bytes.extend_from_slice(&[0x78, 0x9c, 0x63, 0x60, 0x64, 0x62, 0x66, 0x61, 0x65, 0x63, 0xe7, 0xe0, 0x04, 0x00, 0x00, 0xaf, 0x00, 0x2e]);
    f.put("\nendstream\nendobj\n");
    let at = f.xref(&[(1, o1), (2, o2), (3, o3), (4, o4), (5, o5)], "/Root 1 0 R/Size 6");
    let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
    let Object::Stream(s4) = doc.get(ObjRef { num: 4, generation: 0 }) else { panic!("not a stream") };
    let dec = quick(|| doc.decode_stream_max(&s4, cap));
    assert!(!dec.ok && dec.data.len() == cap, "chained bomb: ok={} len={}", dec.ok, dec.data.len());
    let Object::Stream(s5) = doc.get(ObjRef { num: 5, generation: 0 }) else { panic!("not a stream") };
    let pred_out = quick(|| doc.stream_bytes(&s5));
    assert_eq!(pred_out, &[1, 2, 3, 4, 5, 6, 7, 8, 9]);

    // 4) Hostile XRef stream carrying the ~167 MB Flate bomb (exceeds 128 MiB meta-stream cap).
    let mut f = Pdf::new();
    f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
    f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>");
    let at = f.put(&format!(
        "4 0 obj\n<</Type/XRef/Root 1 0 R/Size 5/W[1 4 1]/Filter/FlateDecode/Length {}>>\nstream\n",
        flate_big.len(),
    ));
    f.bytes.extend_from_slice(&flate_big);
    f.put("\nendstream\nendobj\n");
    let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
    assert_eq!(doc.page_count(), 1);

    // 5) Hostile ObjStm carrying the ~167 MB Flate bomb (exceeds 128 MiB meta-stream cap).
    let mut f = Pdf::new();
    let o1 = f.obj(1, "<</Type/Catalog/Pages 2 0 R>>");
    let o2 = f.obj(2, "<</Type/Pages/Count 1/Kids[3 0 R]>>");
    let o3 = f.obj(3, "<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>");
    let o4 = f.put(&format!(
        "4 0 obj\n<</Type/ObjStm/N 1/First 4/Filter/FlateDecode/Length {}>>\nstream\n",
        flate_big.len(),
    ));
    f.bytes.extend_from_slice(&flate_big);
    f.put("\nendstream\nendobj\n");
    let entry = |ty: u8, f2: u32, f3: u16| -> [u8; 7] {
        let b2 = f2.to_be_bytes();
        let b3 = f3.to_be_bytes();
        [ty, b2[0], b2[1], b2[2], b2[3], b3[0], b3[1]]
    };
    let mut xdata = Vec::new();
    xdata.extend_from_slice(&entry(0, 0, 0));
    xdata.extend_from_slice(&entry(1, o1 as u32, 0));
    xdata.extend_from_slice(&entry(1, o2 as u32, 0));
    xdata.extend_from_slice(&entry(1, o3 as u32, 0));
    xdata.extend_from_slice(&entry(1, o4 as u32, 0));
    xdata.extend_from_slice(&entry(2, 4, 0)); // object 5 inside ObjStm 4
    let at = f.put(&format!("6 0 obj\n<</Type/XRef/Root 1 0 R/Size 6/W[1 4 2]/Length {}>>\nstream\n", xdata.len()));
    f.bytes.extend_from_slice(&xdata);
    f.put("\nendstream\nendobj\n");
    let doc = quick(|| Document::from_bytes(f.end(at)).unwrap());
    quick(|| {
        let _ = doc.get(ObjRef { num: 5, generation: 0 });
    });

    // Peak RSS stays well bounded throughout all bomb tests.
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        let peak = status
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .and_then(|v| v.trim().strip_suffix(" kB")?.parse::<u64>().ok());
        assert!(peak.is_none_or(|kb| kb < 700_000), "VmHWM too high: {peak:?} kB");
    }
}
