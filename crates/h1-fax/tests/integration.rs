//! Comprehensive test suite for `h1-fax`:
//! - Test-only ITU-T T.4 (1D/2D) and T.6 (Group 4) encoder + round-trip matrix
//! - Independent libtiff reference vector verification (bit-exact)
//! - Error tolerance, wrong-length rows, damaged_rows_before_error, mid-row EOF, extensions
//! - Deterministic mutation fuzzer (>= 60,000 iterations)
//! - Hostile shape (columns = rows = 1 << 24 with 16 bytes)
//! - 4960x7016 (A4 600 dpi) Group 4 decode speed measurement

use std::time::Instant;

use h1_fax::{Decoder, Error, Params, decode_all};

// ============================================================================
// Test-only ITU-T T.4 / T.6 BitWriter and Encoder
// ============================================================================

struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bits_in_cur: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            cur: 0,
            bits_in_cur: 0,
        }
    }

    fn write_bits(&mut self, value: u32, len: u8) {
        for i in (0..len).rev() {
            let bit = ((value >> i) & 1) as u8;
            self.cur = (self.cur << 1) | bit;
            self.bits_in_cur += 1;
            if self.bits_in_cur == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.bits_in_cur = 0;
            }
        }
    }

    fn align_byte(&mut self) {
        if self.bits_in_cur != 0 {
            self.cur <<= 8 - self.bits_in_cur;
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits_in_cur = 0;
        }
    }

    /// Writes EOL (`000000000001`), optionally preceded by extra fill zeros so that
    /// the EOL ends on a byte boundary (TIFF `FILLBITS` style).
    fn write_eol(&mut self, fill_to_byte_end: bool) {
        if fill_to_byte_end {
            // Total bits written = (fill_zeros + 12). We need (bits_in_cur + fill + 12) % 8 == 0.
            let rem = (self.bits_in_cur + 12) % 8;
            let fill = if rem == 0 { 0 } else { 8 - rem };
            self.write_bits(0, fill);
        }
        self.write_bits(0b0000_0000_0001, 12);
    }

    fn finish(mut self) -> Vec<u8> {
        self.align_byte();
        self.bytes
    }
}

const WHITE_TERM: [(u16, u8); 64] = [
    (0b00110101, 8),
    (0b000111, 6),
    (0b0111, 4),
    (0b1000, 4),
    (0b1011, 4),
    (0b1100, 4),
    (0b1110, 4),
    (0b1111, 4),
    (0b10011, 5),
    (0b10100, 5),
    (0b00111, 5),
    (0b01000, 5),
    (0b001000, 6),
    (0b000011, 6),
    (0b110100, 6),
    (0b110101, 6),
    (0b101010, 6),
    (0b101011, 6),
    (0b0100111, 7),
    (0b0001100, 7),
    (0b0001000, 7),
    (0b0010111, 7),
    (0b0000011, 7),
    (0b0000100, 7),
    (0b0101000, 7),
    (0b0101011, 7),
    (0b0010011, 7),
    (0b0100100, 7),
    (0b0011000, 7),
    (0b00000010, 8),
    (0b00000011, 8),
    (0b00011010, 8),
    (0b00011011, 8),
    (0b00010010, 8),
    (0b00010011, 8),
    (0b00010100, 8),
    (0b00010101, 8),
    (0b00010110, 8),
    (0b00010111, 8),
    (0b00101000, 8),
    (0b00101001, 8),
    (0b00101010, 8),
    (0b00101011, 8),
    (0b00101100, 8),
    (0b00101101, 8),
    (0b00000100, 8),
    (0b00000101, 8),
    (0b00001010, 8),
    (0b00001011, 8),
    (0b01010010, 8),
    (0b01010011, 8),
    (0b01010100, 8),
    (0b01010101, 8),
    (0b00100100, 8),
    (0b00100101, 8),
    (0b01011000, 8),
    (0b01011001, 8),
    (0b01011010, 8),
    (0b01011011, 8),
    (0b01001010, 8),
    (0b01001011, 8),
    (0b00110010, 8),
    (0b00110011, 8),
    (0b00110100, 8),
];

const WHITE_MAKEUP: [(u16, u8); 27] = [
    (0b11011, 5),
    (0b10010, 5),
    (0b010111, 6),
    (0b0110111, 7),
    (0b00110110, 8),
    (0b00110111, 8),
    (0b01100100, 8),
    (0b01100101, 8),
    (0b01101000, 8),
    (0b01100111, 8),
    (0b011001100, 9),
    (0b011001101, 9),
    (0b011010010, 9),
    (0b011010011, 9),
    (0b011010100, 9),
    (0b011010101, 9),
    (0b011010110, 9),
    (0b011010111, 9),
    (0b011011000, 9),
    (0b011011001, 9),
    (0b011011010, 9),
    (0b011011011, 9),
    (0b010011000, 9),
    (0b010011001, 9),
    (0b010011010, 9),
    (0b011000, 6),
    (0b010011011, 9),
];

const BLACK_TERM: [(u16, u8); 64] = [
    (0b0000110111, 10),
    (0b010, 3),
    (0b11, 2),
    (0b10, 2),
    (0b011, 3),
    (0b0011, 4),
    (0b0010, 4),
    (0b00011, 5),
    (0b000101, 6),
    (0b000100, 6),
    (0b0000100, 7),
    (0b0000101, 7),
    (0b0000111, 7),
    (0b00000100, 8),
    (0b00000111, 8),
    (0b000011000, 9),
    (0b0000010111, 10),
    (0b0000011000, 10),
    (0b0000001000, 10),
    (0b00001100111, 11),
    (0b00001101000, 11),
    (0b00001101100, 11),
    (0b00000110111, 11),
    (0b00000101000, 11),
    (0b00000010111, 11),
    (0b00000011000, 11),
    (0b000011001010, 12),
    (0b000011001011, 12),
    (0b000011001100, 12),
    (0b000011001101, 12),
    (0b000001101000, 12),
    (0b000001101001, 12),
    (0b000001101010, 12),
    (0b000001101011, 12),
    (0b000011010010, 12),
    (0b000011010011, 12),
    (0b000011010100, 12),
    (0b000011010101, 12),
    (0b000011010110, 12),
    (0b000011010111, 12),
    (0b000001101100, 12),
    (0b000001101101, 12),
    (0b000011011010, 12),
    (0b000011011011, 12),
    (0b000001010100, 12),
    (0b000001010101, 12),
    (0b000001010110, 12),
    (0b000001010111, 12),
    (0b000001100100, 12),
    (0b000001100101, 12),
    (0b000001010010, 12),
    (0b000001010011, 12),
    (0b000000100100, 12),
    (0b000000110111, 12),
    (0b000000111000, 12),
    (0b000000100111, 12),
    (0b000000101000, 12),
    (0b000001011000, 12),
    (0b000001011001, 12),
    (0b000000101011, 12),
    (0b000000101100, 12),
    (0b000001011010, 12),
    (0b000001100110, 12),
    (0b000001100111, 12),
];

const BLACK_MAKEUP: [(u16, u8); 27] = [
    (0b0000001111, 10),
    (0b000011001000, 12),
    (0b000011001001, 12),
    (0b000001011011, 12),
    (0b000000110011, 12),
    (0b000000110100, 12),
    (0b000000110101, 12),
    (0b0000001101100, 13),
    (0b0000001101101, 13),
    (0b0000001001010, 13),
    (0b0000001001011, 13),
    (0b0000001001100, 13),
    (0b0000001001101, 13),
    (0b0000001110010, 13),
    (0b0000001110011, 13),
    (0b0000001110100, 13),
    (0b0000001110101, 13),
    (0b0000001110110, 13),
    (0b0000001110111, 13),
    (0b0000001010010, 13),
    (0b0000001010011, 13),
    (0b0000001010100, 13),
    (0b0000001010101, 13),
    (0b0000001011010, 13),
    (0b0000001011011, 13),
    (0b0000001100100, 13),
    (0b0000001100101, 13),
];

const EXT_MAKEUP: [(u16, u8); 13] = [
    (0b00000001000, 11),
    (0b00000001100, 11),
    (0b00000001101, 11),
    (0b000000010010, 12),
    (0b000000010011, 12),
    (0b000000010100, 12),
    (0b000000010101, 12),
    (0b000000010110, 12),
    (0b000000010111, 12),
    (0b000000011100, 12),
    (0b000000011101, 12),
    (0b000000011110, 12),
    (0b000000011111, 12),
];

fn encode_run(bw: &mut BitWriter, mut run: usize, is_black: bool) {
    while run >= 2560 {
        let (code, len) = EXT_MAKEUP[12];
        bw.write_bits(code as u32, len);
        run -= 2560;
    }
    if run >= 64 {
        let idx = run / 64;
        let (code, len) = if idx <= 27 {
            if is_black {
                BLACK_MAKEUP[idx - 1]
            } else {
                WHITE_MAKEUP[idx - 1]
            }
        } else {
            EXT_MAKEUP[idx - 28]
        };
        bw.write_bits(code as u32, len);
        run %= 64;
    }
    let (code, len) = if is_black {
        BLACK_TERM[run]
    } else {
        WHITE_TERM[run]
    };
    bw.write_bits(code as u32, len);
}

#[inline]
fn get_pixel(row: &[u8], x: usize) -> bool {
    // Test image convention: 1 = black, 0 = white (black_is_1 = true).
    ((row[x >> 3] >> (7 - (x & 7))) & 1) != 0
}

fn find_next_change(row: &[u8], width: usize, from: isize, target_color: bool) -> usize {
    let start = if from < 0 { 0 } else { (from as usize) + 1 };
    let mut x = start;
    while x < width {
        if get_pixel(row, x) == target_color {
            return x;
        }
        x += 1;
    }
    width
}

fn encode_1d_row(bw: &mut BitWriter, row: &[u8], width: usize) {
    let mut x = 0usize;
    let mut color = false; // always starts with white
    while x < width {
        let start = x;
        while x < width && get_pixel(row, x) == color {
            x += 1;
        }
        encode_run(bw, x - start, color);
        color = !color;
    }
}

fn encode_2d_row(bw: &mut BitWriter, row: &[u8], ref_row: &[u8], width: usize) {
    let mut a0: isize = -1;
    while a0 < width as isize {
        let a0_color = if a0 < 0 {
            false
        } else {
            get_pixel(row, a0 as usize)
        };
        let a1 = find_next_change(row, width, a0, !a0_color);

        // b1: first changing element on ref_row to the right of a0 with color != a0_color.
        let mut b1 = width;
        let search_start = if a0 < 0 { 0 } else { (a0 as usize) + 1 };
        let mut prev_ref_color = if search_start == 0 {
            false
        } else {
            get_pixel(ref_row, search_start - 1)
        };
        let mut x = search_start;
        while x < width {
            let c = get_pixel(ref_row, x);
            if c != prev_ref_color && c == !a0_color {
                b1 = x;
                break;
            }
            prev_ref_color = c;
            x += 1;
        }
        let b2 = if b1 < width {
            find_next_change(ref_row, width, b1 as isize, a0_color)
        } else {
            width
        };

        if b2 < a1 {
            // Pass mode: 0001
            bw.write_bits(0b0001, 4);
            a0 = b2 as isize;
        } else {
            let diff = (a1 as isize) - (b1 as isize);
            if (-3..=3).contains(&diff) {
                match diff {
                    0 => bw.write_bits(0b1, 1),
                    1 => bw.write_bits(0b011, 3),
                    2 => bw.write_bits(0b000011, 6),
                    3 => bw.write_bits(0b0000011, 7),
                    -1 => bw.write_bits(0b010, 3),
                    -2 => bw.write_bits(0b000010, 6),
                    -3 => bw.write_bits(0b0000010, 7),
                    _ => unreachable!(),
                }
                a0 = a1 as isize;
            } else {
                // Horizontal mode: 001 + run(a0a1) + run(a1a2)
                bw.write_bits(0b001, 3);
                let a0_pos = a0.max(0) as usize;
                let a2 = if a1 < width {
                    find_next_change(row, width, a1 as isize, a0_color)
                } else {
                    width
                };
                encode_run(bw, a1 - a0_pos, a0_color);
                encode_run(bw, a2 - a1, !a0_color);
                a0 = a2 as isize;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct EncodeOpts {
    k: i32,
    end_of_line: bool,
    encoded_byte_align: bool,
    fill_to_byte_end: bool,
    end_of_block: bool,
    leading_eol: bool,
}

fn encode_image(img_black_is_1: &[u8], width: usize, height: usize, opts: EncodeOpts) -> Vec<u8> {
    let row_bytes = width.div_ceil(8);
    let mut bw = BitWriter::new();
    let white_row = vec![0u8; row_bytes];

    for y in 0..height {
        let row = &img_black_is_1[y * row_bytes..(y + 1) * row_bytes];
        let ref_row = if y == 0 {
            &white_row[..]
        } else {
            &img_black_is_1[(y - 1) * row_bytes..y * row_bytes]
        };

        if opts.k < 0 {
            // Group 4
            if opts.encoded_byte_align && y > 0 {
                bw.align_byte();
            }
            encode_2d_row(&mut bw, row, ref_row, width);
        } else if opts.k == 0 {
            // Group 3 1D
            if opts.encoded_byte_align && !opts.fill_to_byte_end && y > 0 {
                bw.align_byte();
            }
            if opts.end_of_line && (opts.leading_eol || y > 0) {
                bw.write_eol(opts.fill_to_byte_end);
            }
            encode_1d_row(&mut bw, row, width);
        } else {
            // Group 3 2D
            let is_1d = (y % (opts.k as usize)) == 0;
            if opts.encoded_byte_align && !opts.fill_to_byte_end && y > 0 {
                bw.align_byte();
            }
            if opts.end_of_line && (opts.leading_eol || y > 0) {
                bw.write_eol(opts.fill_to_byte_end);
                bw.write_bits(u32::from(is_1d), 1);
            }
            if is_1d {
                encode_1d_row(&mut bw, row, width);
            } else {
                encode_2d_row(&mut bw, row, ref_row, width);
            }
        }
    }

    if opts.end_of_block {
        if opts.k < 0 {
            if opts.encoded_byte_align {
                bw.align_byte();
            }
            bw.write_eol(false);
            bw.write_eol(false);
        } else if opts.k == 0 {
            for _ in 0..6 {
                bw.write_eol(opts.fill_to_byte_end);
            }
        } else {
            for _ in 0..6 {
                bw.write_eol(opts.fill_to_byte_end);
                bw.write_bits(1, 1);
            }
        }
    }

    bw.finish()
}

// ============================================================================
// Test-only Bilevel Image Generator & Polarity Helper
// ============================================================================

/// Generates a rich test bitmap (`black_is_1 = true`, trailing padding bits 0) containing:
/// - All-white and all-black rows
/// - Checkerboard rows (both phases)
/// - Text-like strokes (vertical stems, horizontal crossbars, diagonals)
/// - Large runs (including > 2560 when `width > 2560`)
fn generate_test_image(width: usize, height: usize) -> Vec<u8> {
    let row_bytes = width.div_ceil(8);
    let mut img = vec![0u8; row_bytes * height];

    let set_black = |buf: &mut [u8], y: usize, x: usize| {
        if x < width && y < height {
            buf[y * row_bytes + (x >> 3)] |= 0x80u8 >> (x & 7);
        }
    };

    for y in 0..height {
        match y {
            0 => {} // all white
            1 => {
                // all black
                for x in 0..width {
                    set_black(&mut img, y, x);
                }
            }
            2 => {
                // checkerboard starting white
                for x in (1..width).step_by(2) {
                    set_black(&mut img, y, x);
                }
            }
            3 => {
                // checkerboard starting black
                for x in (0..width).step_by(2) {
                    set_black(&mut img, y, x);
                }
            }
            4 => {} // all white again
            5 => {
                // single black pixel at end (large white run, exercises > 2560 if wide)
                if width >= 1 {
                    set_black(&mut img, y, width - 1);
                }
            }
            6 => {
                // large black run up to width - 1
                for x in 0..width.saturating_sub(1) {
                    set_black(&mut img, y, x);
                }
            }
            _ if y < 20 => {
                // Slanted strokes at slopes -3..=+3 and occasional disappearing strokes (Pass mode)
                let dy = (y - 7) as isize;
                for &(base, slope, w) in &[
                    (2isize, 0isize, 3usize),
                    (12, 1, 2),
                    (28, 2, 4),
                    (48, 3, 3),
                    (80, -1, 3),
                    (110, -2, 2),
                    (145, -3, 3),
                ] {
                    let s = base + dy * slope;
                    for dx in 0..w as isize {
                        let px = s + dx;
                        if px >= 0 && (px as usize) < width {
                            set_black(&mut img, y, px as usize);
                        }
                    }
                }
                if y % 3 == 0 && width > 200 {
                    for x in 170..195 {
                        set_black(&mut img, y, x);
                    }
                }
            }
            _ => {
                // Text-like rows: repeating pseudo-glyph cells 10px wide x 12px tall
                let gy = (y - 20) % 14;
                if gy < 10 {
                    let line_idx = (y - 20) / 14;
                    let mut x = 3;
                    let mut glyph = line_idx * 7;
                    while x + 8 < width {
                        let kind = glyph % 5;
                        match kind {
                            0 => {
                                // 'H'-like
                                set_black(&mut img, y, x);
                                set_black(&mut img, y, x + 5);
                                if gy == 5 {
                                    for dx in 0..=5 {
                                        set_black(&mut img, y, x + dx);
                                    }
                                }
                            }
                            1 => {
                                // 'O'-like
                                if gy == 0 || gy == 9 {
                                    for dx in 1..=4 {
                                        set_black(&mut img, y, x + dx);
                                    }
                                } else {
                                    set_black(&mut img, y, x);
                                    set_black(&mut img, y, x + 5);
                                }
                            }
                            2 => {
                                // 'Z'-like diagonal
                                if gy == 0 || gy == 9 {
                                    for dx in 0..=5 {
                                        set_black(&mut img, y, x + dx);
                                    }
                                } else {
                                    let dx = 5usize.saturating_sub(gy / 2);
                                    set_black(&mut img, y, x + dx);
                                }
                            }
                            3 => {
                                // solid thick bar
                                if (2..=7).contains(&gy) {
                                    for dx in 0..=4 {
                                        set_black(&mut img, y, x + dx);
                                    }
                                }
                            }
                            _ => {
                                // word space (long white gap)
                            }
                        }
                        x += 9;
                        glyph += 1;
                    }
                }
            }
        }
    }

    img
}

/// Converts a `black_is_1 = true` bitmap into a `black_is_1 = false` bitmap (keeping
/// unused trailing bits in each row zeroed).
fn invert_bitmap(img_black_is_1: &[u8], width: usize, height: usize) -> Vec<u8> {
    let row_bytes = width.div_ceil(8);
    let rem = width & 7;
    let last_mask = if rem == 0 { 0xFFu8 } else { 0xFFu8 << (8 - rem) };
    let mut out = Vec::with_capacity(img_black_is_1.len());
    for y in 0..height {
        let row = &img_black_is_1[y * row_bytes..(y + 1) * row_bytes];
        for (i, &b) in row.iter().enumerate() {
            let inv = !b;
            if i + 1 == row_bytes {
                out.push(inv & last_mask);
            } else {
                out.push(inv);
            }
        }
    }
    out
}

fn expected_for_polarity(img_black_is_1: &[u8], width: usize, height: usize, black_is_1: bool) -> Vec<u8> {
    if black_is_1 {
        img_black_is_1.to_vec()
    } else {
        invert_bitmap(img_black_is_1, width, height)
    }
}

fn decode_streaming(data: &[u8], params: Params) -> Result<Vec<u8>, Error> {
    let mut dec = Decoder::new(data, params, u32::MAX)?;
    let rb = dec.row_bytes();
    let mut out = Vec::new();
    let mut row = vec![0xAAu8; rb]; // poison buffer to verify full overwrite & padding mask
    while dec.next_row(&mut row)? {
        out.extend_from_slice(&row);
        row.fill(0x55);
    }
    assert_eq!(out.len(), (dec.rows_decoded() as usize) * rb);
    Ok(out)
}

// ============================================================================
// 1. Round-Trip Tests Across All Modes and Flag Combinations
// ============================================================================

#[test]
fn roundtrip_all_modes_and_flags() {
    // Includes width = 1, non-multiples of 8 (7, 173), and width > 2560 (2755)
    let shapes = [(1, 10), (7, 16), (173, 48), (2755, 36)];

    for &(width, height) in &shapes {
        let img = generate_test_image(width, height);
        let row_bytes = width.div_ceil(8);

        // Test G4 (k=-1), G3 1D (k=0), G3 2D (k=4) across all flag combinations.
        let cases = [
            // (k, enc_eol, dec_eol, align, fill_end, eob, leading_eol)
            (-1, false, false, false, false, true, false),
            (-1, false, false, true, false, true, false),
            (-1, false, false, false, false, false, false),
            (-1, false, false, true, false, false, false),
            (0, false, false, false, false, true, false),
            (0, false, false, true, false, true, false),
            (0, false, false, false, false, false, false),
            (0, true, true, false, false, true, true),
            (0, true, true, false, false, true, false),
            (0, true, true, true, false, true, true),
            (0, true, true, true, true, true, true),
            (0, true, false, false, false, true, true), // EOLs present even when end_of_line=false
            (0, true, true, false, false, false, true), // missing RTC
            (4, true, true, false, false, true, true),
            (4, true, true, false, false, true, false),
            (4, true, true, true, false, true, true),
            (4, true, true, true, true, true, true),
            (4, true, false, false, false, true, true), // EOLs present even when end_of_line=false
            (4, true, true, false, false, false, true), // missing RTC
            (4, false, false, false, false, false, false), // G3 2D without EOLs
            (4, false, false, true, false, false, false), // G3 2D without EOLs + byte align
        ];

        for &(k, enc_eol, dec_eol, align, fill_end, eob, leading_eol) in &cases {
            let encoded = encode_image(
                &img,
                width,
                height,
                EncodeOpts {
                    k,
                    end_of_line: enc_eol,
                    encoded_byte_align: align,
                    fill_to_byte_end: fill_end,
                    end_of_block: eob,
                    leading_eol,
                },
            );

            for &black_is_1 in &[false, true] {
                let expected = expected_for_polarity(&img, width, height, black_is_1);

                // (a) rows = 0 (decode until EOFB/RTC or EOF)
                let p_unknown = Params {
                    k,
                    columns: width as u32,
                    rows: 0,
                    black_is_1,
                    encoded_byte_align: align,
                    end_of_line: dec_eol,
                    end_of_block: eob,
                    damaged_rows_before_error: 0,
                };
                let got_all = decode_all(&encoded, &p_unknown, expected.len() + row_bytes)
                    .expect("decode_all rows=0");
                assert_eq!(
                    got_all, expected,
                    "mismatch rows=0 w={width} h={height} k={k} enc_eol={enc_eol} dec_eol={dec_eol} align={align} fill={fill_end} eob={eob} b1={black_is_1}"
                );
                let got_stream = decode_streaming(&encoded, p_unknown).expect("stream rows=0");
                assert_eq!(got_stream, expected);

                // (b) rows = height (known exact rows)
                let p_exact = Params {
                    k,
                    columns: width as u32,
                    rows: height as u32,
                    black_is_1,
                    encoded_byte_align: align,
                    end_of_line: dec_eol,
                    end_of_block: eob,
                    damaged_rows_before_error: 0,
                };
                let got_exact = decode_all(&encoded, &p_exact, expected.len()).expect("rows=H");
                assert_eq!(got_exact, expected);

                // (c) rows = height + 3 (missing rows padded white)
                let p_extra = Params {
                    rows: (height + 3) as u32,
                    ..p_exact.clone()
                };
                let got_extra =
                    decode_all(&encoded, &p_extra, (height + 3) * row_bytes).expect("rows=H+3");
                assert_eq!(&got_extra[..expected.len()], &expected[..]);
                let white_row = expected_for_polarity(&vec![0u8; row_bytes], width, 1, black_is_1);
                for extra_r in 0..3 {
                    let off = (height + extra_r) * row_bytes;
                    assert_eq!(&got_extra[off..off + row_bytes], &white_row[..]);
                }
            }
        }
    }
}

#[test]
fn end_of_block_false_with_trailing_garbage_and_known_rows() {
    let width = 123;
    let height = 16;
    let img = generate_test_image(width, height);
    for &k in &[-1, 0, 4] {
        let mut encoded = encode_image(
            &img,
            width,
            height,
            EncodeOpts {
                k,
                end_of_line: k >= 0,
                encoded_byte_align: false,
                fill_to_byte_end: false,
                end_of_block: false,
                leading_eol: true,
            },
        );
        // Append arbitrary trailing bytes after the encoded rows.
        encoded.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0xFF, 0x55, 0xAA]);

        let params = Params {
            k,
            columns: width as u32,
            rows: height as u32,
            black_is_1: true,
            encoded_byte_align: false,
            end_of_line: k >= 0,
            end_of_block: false,
            damaged_rows_before_error: 0,
        };
        let got = decode_all(&encoded, &params, img.len()).expect("eob=false rows known");
        assert_eq!(got, img);
    }
}

#[test]
fn extended_makeup_runs_above_5120() {
    // Width 5300 exercises multiple 2560 extended make-up codes in a single run (5300 = 2560 + 2560 + 128 + 52).
    let width = 5300usize;
    let height = 4usize;
    let row_bytes = width.div_ceil(8);
    let mut img = vec![0u8; row_bytes * height];
    // Row 0: all white (5300)
    // Row 1: all black (5300)
    for x in 0..width {
        img[row_bytes + (x >> 3)] |= 0x80 >> (x & 7);
    }
    // Row 2: 2600 white + 2700 black
    for x in 2600..width {
        img[2 * row_bytes + (x >> 3)] |= 0x80 >> (x & 7);
    }
    // Row 3: 2700 black + 2600 white
    for x in 0..2700 {
        img[3 * row_bytes + (x >> 3)] |= 0x80 >> (x & 7);
    }

    for &k in &[-1, 0, 2] {
        let encoded = encode_image(
            &img,
            width,
            height,
            EncodeOpts {
                k,
                end_of_line: k >= 0,
                encoded_byte_align: false,
                fill_to_byte_end: false,
                end_of_block: true,
                leading_eol: true,
            },
        );
        let params = Params {
            k,
            columns: width as u32,
            rows: 0,
            black_is_1: true,
            end_of_line: k >= 0,
            ..Params::default()
        };
        let decoded = decode_all(&encoded, &params, img.len()).expect("wide 5300 decode");
        assert_eq!(decoded, img, "mismatch at width=5300 k={k}");
    }
}

// ============================================================================
// 2. Independent libtiff Reference Vectors (Bit-Exact Verification)
// ============================================================================

#[test]
fn independent_libtiff_vectors_bit_exact() {
    struct Vector<'a> {
        name: &'a str,
        width: u32,
        height: u32,
        raw: &'a [u8],
        strips: &'a [(&'a str, &'a [u8], i32, bool, bool)],
        // (label, bytes, k, end_of_line, encoded_byte_align)
    }

    let vectors: &[Vector<'_>] = &[
        Vector {
            name: "mixed_173x64",
            width: 173,
            height: 64,
            raw: include_bytes!("data/mixed_173x64.raw"),
            strips: &[
                ("g3_1d", include_bytes!("data/mixed_173x64.g3_1d.bin"), 0, true, false),
                ("g3_1d_noeol_flag", include_bytes!("data/mixed_173x64.g3_1d.bin"), 0, false, false),
                ("g3_1d_fill", include_bytes!("data/mixed_173x64.g3_1d_fill.bin"), 0, true, true),
                ("g3_2d", include_bytes!("data/mixed_173x64.g3_2d.bin"), 2, true, false),
                ("g3_2d_noeol_flag", include_bytes!("data/mixed_173x64.g3_2d.bin"), 2, false, false),
                ("g3_2d_fill", include_bytes!("data/mixed_173x64.g3_2d_fill.bin"), 2, true, true),
                ("g4", include_bytes!("data/mixed_173x64.g4.bin"), -1, false, false),
            ],
        },
        Vector {
            name: "wide_2755x40",
            width: 2755,
            height: 40,
            raw: include_bytes!("data/wide_2755x40.raw"),
            strips: &[
                ("g3_1d", include_bytes!("data/wide_2755x40.g3_1d.bin"), 0, true, false),
                ("g3_2d", include_bytes!("data/wide_2755x40.g3_2d.bin"), 2, true, false),
                ("g4", include_bytes!("data/wide_2755x40.g4.bin"), -1, false, false),
            ],
        },
        Vector {
            name: "edge_1x12",
            width: 1,
            height: 12,
            raw: include_bytes!("data/edge_1x12.raw"),
            strips: &[
                ("g3_1d", include_bytes!("data/edge_1x12.g3_1d.bin"), 0, true, false),
                ("g3_2d", include_bytes!("data/edge_1x12.g3_2d.bin"), 2, true, false),
                ("g4", include_bytes!("data/edge_1x12.g4.bin"), -1, false, false),
            ],
        },
        Vector {
            name: "narrow_7x16",
            width: 7,
            height: 16,
            raw: include_bytes!("data/narrow_7x16.raw"),
            strips: &[
                ("g3_1d", include_bytes!("data/narrow_7x16.g3_1d.bin"), 0, true, false),
                ("g3_2d", include_bytes!("data/narrow_7x16.g3_2d.bin"), 2, true, false),
                ("g4", include_bytes!("data/narrow_7x16.g4.bin"), -1, false, false),
            ],
        },
    ];

    let mut total_checked = 0usize;
    for v in vectors {
        for &(label, strip, k, end_of_line, encoded_byte_align) in v.strips {
            for &black_is_1 in &[false, true] {
                let expected =
                    expected_for_polarity(v.raw, v.width as usize, v.height as usize, black_is_1);

                for &rows in &[0, v.height] {
                    let params = Params {
                        k,
                        columns: v.width,
                        rows,
                        black_is_1,
                        encoded_byte_align,
                        end_of_line,
                        end_of_block: true,
                        damaged_rows_before_error: 0,
                    };
                    let decoded = decode_all(strip, &params, expected.len() + 64)
                        .unwrap_or_else(|e| panic!("failed {}.{}: {e}", v.name, label));
                    assert_eq!(
                        decoded, expected,
                        "bit mismatch on {}.{} (black_is_1={}, rows={})",
                        v.name, label, black_is_1, rows
                    );
                    let streamed = decode_streaming(strip, params).expect("streaming vector");
                    assert_eq!(streamed, expected);
                    total_checked += 1;
                }
            }
        }
    }
    assert_eq!(total_checked, 16 * 4);
}

// ============================================================================
// 3. Error Tolerance, Wrong-Length Rows, Mid-Row EOF, Extensions, API Contracts
// ============================================================================

#[test]
fn tolerance_missing_eofb_and_mid_row_eof() {
    let width = 64;
    let row_bytes = width / 8;

    // G4 stream with 2 rows, no EOFB, truncated mid-way through row 1 after 16 black pixels.
    let mut bw = BitWriter::new();
    // Row 0: all white -> V(0) = 1
    bw.write_bits(0b1, 1);
    // Row 1: H(0 white, 16 black) -> then EOF before rest of row 1!
    bw.write_bits(0b001, 3);
    encode_run(&mut bw, 0, false);
    encode_run(&mut bw, 16, true);
    let data = bw.finish();

    let params = Params {
        k: -1,
        columns: width as u32,
        rows: 0,
        black_is_1: true,
        end_of_block: true,
        ..Params::default()
    };
    let decoded = decode_all(&data, &params, 1024).expect("mid-row EOF in G4");
    assert_eq!(decoded.len(), 2 * row_bytes);
    // Row 0: all white
    assert_eq!(&decoded[0..row_bytes], &[0x00; 8]);
    // Row 1: first 16 pixels black (0xFF, 0xFF), rest white (0x00 * 6)
    assert_eq!(&decoded[row_bytes..2 * row_bytes], &[0xFF, 0xFF, 0, 0, 0, 0, 0, 0]);

    // G3 1D mid-row EOF: 8 white, 8 black, then EOF mid-row.
    let mut bw1d = BitWriter::new();
    encode_run(&mut bw1d, 8, false);
    encode_run(&mut bw1d, 8, true);
    let data1d = bw1d.finish();
    let params1d = Params {
        k: 0,
        columns: width as u32,
        rows: 0,
        black_is_1: true,
        end_of_block: true,
        ..Params::default()
    };
    let decoded1d = decode_all(&data1d, &params1d, 1024).expect("mid-row EOF in G3 1D");
    assert_eq!(decoded1d, vec![0x00, 0xFF, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn tolerance_wrong_length_rows_and_damaged_rows_before_error() {
    let width = 32;
    let row_bytes = 4;

    // Build a G3 1D stream with EOLs:
    // Row 0 (good): 8W + 8B + 16W -> [0x00, 0xFF, 0x00, 0x00]
    // Row 1 (short, 16px before EOL): 16B -> padded to [0xFF, 0xFF, 0x00, 0x00] (damaged #1)
    // Row 2 (overshoot, 40px before EOL): 8W + 32B -> truncated to [0x00, 0xFF, 0xFF, 0xFF] (damaged #2)
    // Row 3 (good): 32B -> [0xFF, 0xFF, 0xFF, 0xFF] (resets consecutive damaged counter!)
    // Row 4 (extra bits after exact 32px before EOL): 32W + extra 5B -> truncated [0,0,0,0] (damaged #1)
    // Row 5 (good): 32W -> [0,0,0,0]
    // RTC (6 EOLs)
    let mut bw = BitWriter::new();
    // Row 0
    bw.write_eol(false);
    encode_run(&mut bw, 8, false);
    encode_run(&mut bw, 8, true);
    encode_run(&mut bw, 16, false);
    // Row 1 (short)
    bw.write_eol(false);
    encode_run(&mut bw, 0, false);
    encode_run(&mut bw, 16, true);
    // Row 2 (overshoot)
    bw.write_eol(false);
    encode_run(&mut bw, 8, false);
    encode_run(&mut bw, 32, true);
    // Row 3 (good)
    bw.write_eol(false);
    encode_run(&mut bw, 0, false);
    encode_run(&mut bw, 32, true);
    // Row 4 (extra bits after 32px)
    bw.write_eol(false);
    encode_run(&mut bw, 32, false);
    encode_run(&mut bw, 5, true);
    // Row 5 (good)
    bw.write_eol(false);
    encode_run(&mut bw, 32, false);
    // RTC
    for _ in 0..6 {
        bw.write_eol(false);
    }
    let data = bw.finish();

    // With damaged_rows_before_error = 2: all 6 rows decode cleanly!
    let p_tol2 = Params {
        k: 0,
        columns: width as u32,
        rows: 0,
        black_is_1: true,
        end_of_line: true,
        end_of_block: true,
        damaged_rows_before_error: 2,
        ..Params::default()
    };
    let out2 = decode_all(&data, &p_tol2, 1024).expect("tolerate 2 damaged");
    assert_eq!(out2.len(), 6 * row_bytes);
    assert_eq!(&out2[0..4], &[0x00, 0xFF, 0x00, 0x00]); // row 0
    assert_eq!(&out2[4..8], &[0xFF, 0xFF, 0x00, 0x00]); // row 1 padded white
    assert_eq!(&out2[8..12], &[0x00, 0xFF, 0xFF, 0xFF]); // row 2 truncated
    assert_eq!(&out2[12..16], &[0xFF, 0xFF, 0xFF, 0xFF]); // row 3 resynced!
    assert_eq!(&out2[16..20], &[0x00, 0x00, 0x00, 0x00]); // row 4 truncated
    assert_eq!(&out2[20..24], &[0x00, 0x00, 0x00, 0x00]); // row 5 resynced!

    // With damaged_rows_before_error = 1: row 1 tolerated, row 2 exceeds limit -> stops and returns rows 0..2!
    let p_tol1 = Params {
        damaged_rows_before_error: 1,
        ..p_tol2.clone()
    };
    let out1 = decode_all(&data, &p_tol1, 1024).expect("stop on exceeding limit");
    assert_eq!(out1.len(), 2 * row_bytes);
    assert_eq!(&out1[0..4], &[0x00, 0xFF, 0x00, 0x00]);
    assert_eq!(&out1[4..8], &[0xFF, 0xFF, 0x00, 0x00]);

    // With damaged_rows_before_error = 0: stops at row 1 and returns row 0 without failing!
    let p_tol0 = Params {
        damaged_rows_before_error: 0,
        ..p_tol2.clone()
    };
    let out0 = decode_all(&data, &p_tol0, 1024).expect("stop at first damaged");
    assert_eq!(out0.len(), row_bytes);
    assert_eq!(&out0[0..4], &[0x00, 0xFF, 0x00, 0x00]);
}

#[test]
fn damaged_unparseable_row_substitution_per_pdf_spec() {
    // ISO 32000-1 Table 11: substitute previous row if previous wasn't damaged, else white.
    let width = 16;
    let mut bw = BitWriter::new();
    // Row 0 (good): 0W + 8B + 8W -> [0xFF, 0x00]
    bw.write_eol(false);
    encode_run(&mut bw, 0, false);
    encode_run(&mut bw, 8, true);
    encode_run(&mut bw, 8, false);
    // Row 1 (empty/unparseable right before EOL): damaged #1 -> should substitute Row 0 [0xFF, 0x00]
    bw.write_eol(false);
    // Row 2 (invalid code 000000001 immediately): damaged #2 -> prev was damaged, should substitute white [0x00, 0x00]
    bw.write_eol(false);
    bw.write_bits(0b0_0000_0001, 9);
    // Row 3 (good): 16B -> [0xFF, 0xFF]
    bw.write_eol(false);
    encode_run(&mut bw, 0, false);
    encode_run(&mut bw, 16, true);
    for _ in 0..6 {
        bw.write_eol(false);
    }
    let data = bw.finish();

    let params = Params {
        k: 0,
        columns: width,
        rows: 0,
        black_is_1: true,
        end_of_line: true,
        damaged_rows_before_error: 2,
        ..Params::default()
    };
    let out = decode_all(&data, &params, 1024).expect("damaged row substitution");
    assert_eq!(out, vec![0xFF, 0x00, 0xFF, 0x00, 0x00, 0x00, 0xFF, 0xFF]);
}

#[test]
fn uncompressed_mode_extension_rejected_cleanly() {
    // G4 stream containing uncompressed-mode extension `0000001111` (10 bits).
    let mut bw = BitWriter::new();
    bw.write_bits(0b00_0000_1111, 10);
    bw.write_bits(0, 14);
    let data = bw.finish();

    let params = Params {
        k: -1,
        columns: 32,
        rows: 0,
        ..Params::default()
    };
    let err = decode_all(&data, &params, 1024).unwrap_err();
    assert_eq!(err, Error::UnsupportedExtension);
    assert!(!err.to_string().is_empty());
}

#[test]
fn api_contracts_and_error_checks() {
    // columns == 0 rejected
    let p0 = Params {
        columns: 0,
        ..Params::default()
    };
    assert_eq!(Decoder::new(&[], p0.clone(), 1728).err(), Some(Error::InvalidColumns));
    assert_eq!(decode_all(&[], &p0, 1024).err(), Some(Error::InvalidColumns));

    // columns > max_columns rejected
    let p_big = Params {
        columns: 100,
        ..Params::default()
    };
    assert_eq!(Decoder::new(&[], p_big, 99).err(), Some(Error::InvalidColumns));

    // Decoder::new must succeed for any other valid columns <= max_columns (even extreme k/rows)
    let p_extreme = Params {
        k: i32::MIN,
        columns: 100,
        rows: u32::MAX,
        damaged_rows_before_error: u32::MAX,
        ..Params::default()
    };
    let mut dec = Decoder::new(&[], p_extreme, 100).expect("valid new");
    assert_eq!(dec.row_bytes(), 13);
    assert_eq!(dec.rows_decoded(), 0);
    let mut tiny = [0u8; 12];
    assert_eq!(dec.next_row(&mut tiny), Err(Error::BufferTooSmall));
    let mut ok_buf = [0u8; 13];
    assert_eq!(dec.next_row(&mut ok_buf), Ok(false));
    assert_eq!(dec.rows_decoded(), 0);

    // Defaults match ISO 32000-1 Table 11
    let d = Params::default();
    assert_eq!(d.k, 0);
    assert_eq!(d.columns, 1728);
    assert_eq!(d.rows, 0);
    assert!(!d.black_is_1);
    assert!(!d.encoded_byte_align);
    assert!(!d.end_of_line);
    assert!(d.end_of_block);
    assert_eq!(d.damaged_rows_before_error, 0);
}

// ============================================================================
// 4. Hostile Shape Test (columns = rows = 1 << 24 with 16 bytes of data)
// ============================================================================

#[test]
fn hostile_huge_dimensions_16_bytes() {
    let inputs: [&[u8; 16]; 4] = [
        &[0x00; 16],
        &[0xFF; 16],
        &[0xAA; 16],
        &[0x00, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70],
    ];

    let t0 = Instant::now();
    for data in inputs {
        for &k in &[-1, 0, 4] {
            // (a) columns = rows = 1 << 24: decode_all must reject immediately with Error::TooLarge
            let p_both = Params {
                k,
                columns: 1 << 24,
                rows: 1 << 24,
                ..Params::default()
            };
            let res = decode_all(data, &p_both, 4 * 1024 * 1024);
            assert_eq!(res, Err(Error::TooLarge));

            // (b) columns = 1 << 24, rows = 0, max_bytes = 1 MiB (< 2 MiB single row)
            let p_rows0 = Params {
                k,
                columns: 1 << 24,
                rows: 0,
                ..Params::default()
            };
            let res0 = decode_all(data, &p_rows0, 1024 * 1024);
            match res0 {
                Ok(v) => assert!(v.len() <= 1024 * 1024),
                Err(Error::TooLarge | Error::UnsupportedExtension) => {}
                Err(other) => panic!("unexpected error: {other:?}"),
            }

            // (c) Streaming Decoder::new with columns = 1 << 24 must stay cheap and bounded!
            let mut dec = Decoder::new(data, p_both, 1 << 24).expect("hostile Decoder::new");
            assert_eq!(dec.row_bytes(), 1 << 21);
            // Decode up to 2 rows into one reusable 2 MiB buffer to verify cheapness.
            let mut row_buf = vec![0u8; dec.row_bytes()];
            for _ in 0..2 {
                match dec.next_row(&mut row_buf) {
                    Ok(true) => {}
                    Ok(false) | Err(Error::UnsupportedExtension) => break,
                    Err(e) => panic!("unexpected streaming error: {e:?}"),
                }
            }
        }
    }
    let elapsed = t0.elapsed();
    assert!(
        elapsed.as_secs() < 5,
        "hostile shape test took unexpectedly long: {elapsed:?}"
    );
}

// ============================================================================
// 5. Deterministic Mutation Fuzz Test (>= 60,000 Iterations)
// ============================================================================

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }
}

#[test]
fn deterministic_mutation_fuzz_60000() {
    let seeds: [&[u8]; 6] = [
        include_bytes!("data/mixed_173x64.g4.bin"),
        include_bytes!("data/mixed_173x64.g3_1d.bin"),
        include_bytes!("data/mixed_173x64.g3_2d.bin"),
        include_bytes!("data/narrow_7x16.g4.bin"),
        include_bytes!("data/edge_1x12.g3_2d.bin"),
        &[0x00, 0x01, 0xFF, 0x80, 0x00, 0x10, 0x01, 0x3F],
    ];

    let mut rng = XorShift64(0x5EED_FACE_CAFE_BABEu64);
    let mut buf = Vec::with_capacity(256);
    const ITERATIONS: usize = 60_000;
    const MAX_BYTES: usize = 4096;

    for iter in 0..ITERATIONS {
        buf.clear();
        let mode_choice = rng.next_usize(10);
        if mode_choice < 7 {
            // Mutate one of the seed streams (take a small prefix so 60k runs quickly even in debug)
            let seed = seeds[rng.next_usize(seeds.len())];
            let take = if seed.len() <= 64 {
                seed.len()
            } else {
                1 + rng.next_usize(64)
            };
            let start = rng.next_usize(seed.len().saturating_sub(take) + 1);
            buf.extend_from_slice(&seed[start..start + take]);

            // Apply 1..=4 mutations: bit flip, truncation, insertion, byte overwrite
            let num_muts = 1 + rng.next_usize(4);
            for _ in 0..num_muts {
                match rng.next_usize(4) {
                    0 if !buf.is_empty() => {
                        // Bit flip
                        let idx = rng.next_usize(buf.len());
                        let bit = 1u8 << rng.next_usize(8);
                        buf[idx] ^= bit;
                    }
                    1 if !buf.is_empty() => {
                        // Truncate
                        let new_len = rng.next_usize(buf.len());
                        buf.truncate(new_len);
                    }
                    2 if buf.len() < 128 => {
                        // Insert random byte
                        let idx = rng.next_usize(buf.len() + 1);
                        let val = (rng.next_u64() & 0xFF) as u8;
                        buf.insert(idx, val);
                    }
                    _ if !buf.is_empty() => {
                        // Overwrite random byte
                        let idx = rng.next_usize(buf.len());
                        buf[idx] = (rng.next_u64() & 0xFF) as u8;
                    }
                    _ => {}
                }
            }
        } else {
            // Completely random bytes (0..=48 bytes)
            let len = rng.next_usize(49);
            for _ in 0..len {
                buf.push((rng.next_u64() & 0xFF) as u8);
            }
        }

        let k = match rng.next_usize(9) {
            0 => -1,
            1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 => i32::MIN,
            6 => i32::MAX,
            7 => -100_000,
            _ => 100_000,
        };
        let columns = match rng.next_usize(10) {
            0 => 0,
            1 => 1,
            2 => 7,
            3 => 173,
            4 => 1 + (rng.next_u64() as u32 % 512),
            5 => 2560 + (rng.next_u64() as u32 % 512),
            6 => 1 << 24,
            7 => u32::MAX,
            _ => 1 + (rng.next_u64() as u32 % 128),
        };
        let rows = match rng.next_usize(7) {
            0..=3 => 0,
            4 => 1 + (rng.next_u64() as u32 % 32),
            5 => 1 << 24,
            _ => u32::MAX,
        };
        let damaged_rows_before_error = match rng.next_usize(5) {
            0 => 0,
            1 => 1,
            2 => 3,
            3 => 10,
            _ => u32::MAX,
        };

        let params = Params {
            k,
            columns,
            rows,
            black_is_1: rng.next_bool(),
            encoded_byte_align: rng.next_bool(),
            end_of_line: rng.next_bool(),
            end_of_block: rng.next_bool(),
            damaged_rows_before_error,
        };

        match decode_all(&buf, &params, MAX_BYTES) {
            Ok(out) => {
                assert!(
                    out.len() <= MAX_BYTES,
                    "iter {iter}: output {} exceeded MAX_BYTES {MAX_BYTES}",
                    out.len()
                );
                if params.rows > 0 {
                    let expected_len = (params.rows as usize) * (params.columns.div_ceil(8) as usize);
                    assert_eq!(out.len(), expected_len, "iter {iter}: exact rows len");
                }
            }
            Err(Error::InvalidColumns) => assert_eq!(params.columns, 0),
            Err(Error::TooLarge | Error::UnsupportedExtension) => {}
            Err(Error::BufferTooSmall) => panic!("decode_all must never return BufferTooSmall"),
        }
    }
}

// ============================================================================
// 6. A4 600 DPI (4960 x 7016) Group 4 Decode Speed Test
// ============================================================================

#[test]
fn benchmark_a4_600dpi_g4_page() {
    let width = 4960usize;
    let height = 7016usize;
    let row_bytes = width / 8; // 620 bytes/row -> 4,349,920 bytes (~4.15 MiB)

    // Build a realistic 600 dpi A4 document page (margins, borders, 55 lines of text glyphs).
    // Construct 14 template rows for a text line and stamp them quickly so test setup stays fast.
    let mut page = vec![0u8; row_bytes * height];

    // Top/bottom margin rule lines
    for y in [300usize, 301, 302, 303, 6700, 6701, 6702, 6703] {
        let row = &mut page[y * row_bytes..(y + 1) * row_bytes];
        for b in &mut row[50..570] {
            *b = 0xFF;
        }
    }

    // Generate a realistic 60-scanline tall text line band (10pt at 600dpi ≈ 60-80px tall).
    let mut text_band = vec![0u8; row_bytes * 64];
    for gy in 0..64 {
        let row = &mut text_band[gy * row_bytes..(gy + 1) * row_bytes];
        let mut x = 420usize;
        let mut ch = 0usize;
        while x + 48 < 4540 {
            if ch % 7 != 6 {
                // Vertical strokes (stems) + top/middle/bottom horizontal bars + diagonal slant
                let stem_w = 6usize;
                for dx in 0..stem_w {
                    let px = x + dx;
                    row[px >> 3] |= 0x80 >> (px & 7);
                }
                if !ch.is_multiple_of(3) {
                    for dx in 0..stem_w {
                        let px = x + 28 + dx;
                        row[px >> 3] |= 0x80 >> (px & 7);
                    }
                }
                if gy < 8 || (28..36).contains(&gy) || (ch.is_multiple_of(2) && gy >= 56) {
                    for dx in 0..34 {
                        let px = x + dx;
                        row[px >> 3] |= 0x80 >> (px & 7);
                    }
                }
                if ch.is_multiple_of(5) {
                    let diag = x + (gy / 2);
                    for dx in 0..5 {
                        let px = diag + dx;
                        row[px >> 3] |= 0x80 >> (px & 7);
                    }
                }
            }
            x += 44;
            ch += 1;
        }
    }

    // Stamp 55 lines of text across the page (every 112 scanlines).
    for line in 0..55 {
        let y0 = 420 + line * 112;
        let dst = &mut page[y0 * row_bytes..(y0 + 64) * row_bytes];
        dst.copy_from_slice(&text_band);
    }

    // Encode once as G4 using our test encoder.
    let g4 = encode_image(
        &page,
        width,
        height,
        EncodeOpts {
            k: -1,
            end_of_line: false,
            encoded_byte_align: false,
            fill_to_byte_end: false,
            end_of_block: true,
            leading_eol: false,
        },
    );

    let params = Params {
        k: -1,
        columns: width as u32,
        rows: height as u32,
        black_is_1: true,
        ..Params::default()
    };

    // Warm up + verify bit-exact output.
    let decoded = decode_all(&g4, &params, page.len()).expect("A4 G4 decode");
    assert_eq!(decoded, page);

    // Measure median of 5 runs.
    let mut times_us = [0u128; 5];
    for slot in &mut times_us {
        let start = Instant::now();
        let out = decode_all(&g4, &params, page.len()).expect("A4 G4 bench");
        *slot = start.elapsed().as_micros();
        assert_eq!(out.len(), page.len());
    }
    times_us.sort_unstable();
    let median_ms = (times_us[2] as f64) / 1000.0;
    eprintln!(
        "A4 600dpi G4 (4960x7016, encoded {} bytes): median decode = {:.3} ms (min {:.3} ms, max {:.3} ms)",
        g4.len(),
        median_ms,
        (times_us[0] as f64) / 1000.0,
        (times_us[4] as f64) / 1000.0
    );
}
