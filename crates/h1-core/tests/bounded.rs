//! Small files that ask for a lot of memory. They are opened one after another in a process of their
//! own, whose peak tells how much they got.

use h1_core::doc::Document;

/// The most memory this process has had, in kilobytes, where the system tells.
fn peak() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"));
    line.and_then(|v| v.trim().strip_suffix(" kB")?.parse().ok()).unwrap_or(0)
}

/// A zlib stream of `1 + 258 * matches` zeros, in 13 bits for each match.
fn zeros(matches: usize) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let (mut bits, mut n) = (0u64, 0);
    // The last block, with fixed codes: a zero, the matches at distance one, and the end.
    let codes = [(0b011, 3), (0x0c, 8)].into_iter().chain(std::iter::repeat_n((0xa3, 13), matches)).chain([(0, 14)]);
    for (code, len) in codes {
        bits |= code << n;
        n += len;
        while n >= 8 {
            out.push(bits as u8);
            bits >>= 8;
            n -= 8;
        }
    }
    out
}

const HEAD: &str = "%PDF-1.7\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 7 9]>>endobj\n";
const PAGES: &str = "2 0 obj<</Type/Pages/Count 1/Kids[3 0 R]>>endobj\n";

fn opens(bytes: Vec<u8>, most: u64, what: &str) {
    let doc = Document::from_bytes(bytes).unwrap();
    assert_eq!(doc.page_count(), 1, "{what}");
    assert_eq!(doc.page(0).unwrap().media_box.x1, 7.0, "{what}");
    assert!(peak() < most, "{what}: {} kB", peak());
}

#[test]
fn small_files_take_little_memory() {
    // A table with hundreds of thousands of subsections that have none of the entries they announce.
    let mut f = format!("{HEAD}{PAGES}");
    let at = f.len();
    f.push_str("xref\n");
    f.push_str(&"0 250000 ".repeat(300_000));
    f.push_str(&format!("\ntrailer<</Root 1 0 R/Size 4>>\nstartxref\n{at}\n%%EOF\n"));
    opens(f.into_bytes(), 200_000, "empty subsections");

    // A page tree without a count, whose nodes all share one list of kids with all of them in it.
    let kids: String = (10..15_010).map(|i| format!("{i} 0 R ")).collect();
    let mut f = format!("{HEAD}2 0 obj<</Type/Pages/Kids 5 0 R>>endobj\n5 0 obj[{kids}3 0 R]endobj\n");
    for i in 10..15_010 {
        f.push_str(&format!("{i} 0 obj<</Type/Pages/Kids 5 0 R>>endobj\n"));
    }
    f.push_str("trailer<</Root 1 0 R>>\n");
    opens(f.into_bytes(), 200_000, "shared kids");

    // Cross-reference streams that inflate to 160 MB each.
    let zeros = zeros(620_000);
    let mut f = format!("{HEAD}{PAGES}").into_bytes();
    let mut prev = 0;
    for i in 10..18 {
        let at = f.len();
        let size = zeros.len();
        let dict = format!("/Type/XRef/Root 1 0 R/Size 4/W[1 1 1]/Filter/FlateDecode/Length {size}/Prev {prev}");
        f.extend_from_slice(format!("{i} 0 obj<<{dict}>>stream\n").as_bytes());
        f.extend_from_slice(&zeros);
        f.extend_from_slice(b"\nendstream endobj\n");
        prev = at;
    }
    f.extend_from_slice(format!("startxref\n{prev}\n%%EOF\n").as_bytes());
    opens(f, 700_000, "cross-reference streams");
}
