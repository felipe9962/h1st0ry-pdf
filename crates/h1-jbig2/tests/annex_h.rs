//! Conformance with T.88 Annex H.1.
//!
//! The standard gives the pages as pictures only, and says that the first two are identical. The
//! expected pixels are those that four other decoders agree on.

mod streams;

use h1_jbig2::{Bitmap, Limits, decode};
use streams::{GLOBALS, PAGE_1, PAGE_2, PAGE_3, bytes};

/// The rows of pages 1 and 2.
const PICTURE: [u64; 56] = [
    0x0000_0000_0000_0000,
    0x0787_8f0f_0f00_0000,
    0x0840_4880_9080_0000,
    0x0807_c88f_9000_0000,
    0x0808_4890_9000_0000,
    0x0848_4f10_9080_0000,
    0x0787_c80f_8f00_0000,
    0x0000_0800_0000_0000,
    0x0000_0800_0000_0000,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
    0x0fff_ffff_ffff_ffc0,
    0x0fff_ffff_ffff_ffc0,
    0x0c00_0000_0000_00c0,
    0x0c00_0000_0000_00c0,
    0x0c00_0000_0222_00c0,
    0x0c00_0266_66ee_00c0,
    0x0c00_0002_6666_00c0,
    0x0c00_0000_0004_00c0,
    0x0c00_0000_2222_00c0,
    0x0c00_2666_6eee_00c0,
    0x0c00_0026_6667_00c0,
    0x0c00_0000_0044_00c0,
    0x0c00_0002_2226_00c0,
    0x0c00_6666_eeee_00c0,
    0x0c00_0266_667f_00c0,
    0x0c00_0000_0444_00c0,
    0x0c00_0022_2266_00c0,
    0x0c00_666e_eeee_00c0,
    0x0c00_2666_67ff_00c0,
    0x0c00_0000_4446_00c0,
    0x0c00_0222_2666_00c0,
    0x0c00_66ee_eeef_00c0,
    0x0c00_6666_7fff_00c0,
    0x0c00_0004_4466_00c0,
    0x0c00_2222_666e_00c0,
    0x0c00_6eee_eeff_00c0,
    0x0c00_6667_ffff_00c0,
    0x0c00_0044_4666_00c0,
    0x0c00_2226_66ef_00c0,
    0x0c00_eeee_efff_00c0,
    0x0c00_667f_ffff_00c0,
    0x0c00_0444_6666_00c0,
    0x0c00_2266_6eff_00c0,
    0x0c00_eeee_ffff_00c0,
    0x0c00_67ff_ffff_00c0,
    0x0c00_4446_6667_00c0,
    0x0c00_2666_efff_00c0,
    0x0c00_eeef_ffff_00c0,
    0x0c00_7fff_ffff_00c0,
    0x0c00_4466_667f_00c0,
    0x0c00_0000_0000_00c0,
    0x0c00_0000_0000_00c0,
    0x0fff_ffff_ffff_ffc0,
    0x0fff_ffff_ffff_ffc0,
    0x0000_0000_0000_0000,
];

const TEXT: [&str; 8] = [
    ".####....####...####....####....####.",
    "#....#.......#..#...#.......#..#....#",
    "#........#####..#...#...#####..#.....",
    "#.......#....#..#...#..#....#..#.....",
    "#....#..#....#..####...#....#..#....#",
    ".####....#####..#.......#####...####.",
    "................#....................",
    "................#....................",
];

fn page(data: &str) -> Bitmap {
    decode(&bytes(data), Some(&bytes(GLOBALS)), &Limits::default()).unwrap()
}

#[test]
fn page_1() {
    let page = page(PAGE_1);
    assert_eq!((page.width, page.height), (64, 56));
    assert_eq!(page.data, PICTURE.map(u64::to_be_bytes).concat());
}

#[test]
fn page_2() {
    let page = page(PAGE_2);
    assert_eq!((page.width, page.height), (64, 56));
    assert_eq!(page.data, PICTURE.map(u64::to_be_bytes).concat());
}

#[test]
fn page_3() {
    let page = page(PAGE_3);
    assert_eq!((page.width, page.height), (37, 8));
    let rows: Vec<String> = page
        .data
        .chunks(5)
        .map(|row| {
            let pixel = |x: usize| row[x / 8] >> (7 - x % 8) & 1;
            (0..37).map(|x| ['.', '#'][usize::from(pixel(x))]).collect()
        })
        .collect();
    assert_eq!(rows, TEXT);
}
