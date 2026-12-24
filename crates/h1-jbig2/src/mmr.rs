//! MMR coding: the two-dimensional scheme of ITU-T T.6 as used by T.88 6.2.6.

use crate::Error;
use crate::bitmap::Plane;
use crate::bits::BitReader;
use crate::budget::Held;

/// T.4 Table 2: white runs of 0 to 63 pixels.
const WHITE_TERMINATING: [&str; 64] = [
    "00110101", "000111", "0111", "1000", "1011", "1100", "1110", "1111", "10011", "10100",
    "00111", "01000", "001000", "000011", "110100", "110101", "101010", "101011", "0100111",
    "0001100", "0001000", "0010111", "0000011", "0000100", "0101000", "0101011", "0010011",
    "0100100", "0011000", "00000010", "00000011", "00011010", "00011011", "00010010", "00010011",
    "00010100", "00010101", "00010110", "00010111", "00101000", "00101001", "00101010", "00101011",
    "00101100", "00101101", "00000100", "00000101", "00001010", "00001011", "01010010", "01010011",
    "01010100", "01010101", "00100100", "00100101", "01011000", "01011001", "01011010", "01011011",
    "01001010", "01001011", "00110010", "00110011", "00110100",
];

/// T.4 Table 3a: white runs of 64, 128 … 1728 pixels, to be followed by another run.
const WHITE_MAKEUP: [&str; 27] = [
    "11011",
    "10010",
    "010111",
    "0110111",
    "00110110",
    "00110111",
    "01100100",
    "01100101",
    "01101000",
    "01100111",
    "011001100",
    "011001101",
    "011010010",
    "011010011",
    "011010100",
    "011010101",
    "011010110",
    "011010111",
    "011011000",
    "011011001",
    "011011010",
    "011011011",
    "010011000",
    "010011001",
    "010011010",
    "011000",
    "010011011",
];

/// T.4 Table 2: black runs of 0 to 63 pixels.
const BLACK_TERMINATING: [&str; 64] = [
    "0000110111",
    "010",
    "11",
    "10",
    "011",
    "0011",
    "0010",
    "00011",
    "000101",
    "000100",
    "0000100",
    "0000101",
    "0000111",
    "00000100",
    "00000111",
    "000011000",
    "0000010111",
    "0000011000",
    "0000001000",
    "00001100111",
    "00001101000",
    "00001101100",
    "00000110111",
    "00000101000",
    "00000010111",
    "00000011000",
    "000011001010",
    "000011001011",
    "000011001100",
    "000011001101",
    "000001101000",
    "000001101001",
    "000001101010",
    "000001101011",
    "000011010010",
    "000011010011",
    "000011010100",
    "000011010101",
    "000011010110",
    "000011010111",
    "000001101100",
    "000001101101",
    "000011011010",
    "000011011011",
    "000001010100",
    "000001010101",
    "000001010110",
    "000001010111",
    "000001100100",
    "000001100101",
    "000001010010",
    "000001010011",
    "000000100100",
    "000000110111",
    "000000111000",
    "000000100111",
    "000000101000",
    "000001011000",
    "000001011001",
    "000000101011",
    "000000101100",
    "000001011010",
    "000001100110",
    "000001100111",
];

/// T.4 Table 3a: black runs of 64, 128 … 1728 pixels, to be followed by another run.
const BLACK_MAKEUP: [&str; 27] = [
    "0000001111",
    "000011001000",
    "000011001001",
    "000001011011",
    "000000110011",
    "000000110100",
    "000000110101",
    "0000001101100",
    "0000001101101",
    "0000001001010",
    "0000001001011",
    "0000001001100",
    "0000001001101",
    "0000001110010",
    "0000001110011",
    "0000001110100",
    "0000001110101",
    "0000001110110",
    "0000001110111",
    "0000001010010",
    "0000001010011",
    "0000001010100",
    "0000001010101",
    "0000001011010",
    "0000001011011",
    "0000001100100",
    "0000001100101",
];

/// T.4 Table 3b: runs of 1792, 1856 … 2560 pixels of either colour.
const LONG_MAKEUP: [&str; 13] = [
    "00000001000",
    "00000001100",
    "00000001101",
    "000000010010",
    "000000010011",
    "000000010100",
    "000000010101",
    "000000010110",
    "000000010111",
    "000000011100",
    "000000011101",
    "000000011110",
    "000000011111",
];

/// Length of the longest run code.
const RUN_BITS: u32 = 13;

/// For the next `RUN_BITS` bits, the length of the run and, from bit 12 on, of its code (0 if invalid).
type RunTable = [u16; 1 << RUN_BITS];

static WHITE_RUNS: RunTable = run_table(&WHITE_TERMINATING, &WHITE_MAKEUP);
static BLACK_RUNS: RunTable = run_table(&BLACK_TERMINATING, &BLACK_MAKEUP);

const fn run_table(terminating: &[&str], makeup: &[&str]) -> RunTable {
    let table = add_codes([0; 1 << RUN_BITS], terminating, 0, 1);
    let table = add_codes(table, makeup, 64, 64);
    add_codes(table, &LONG_MAKEUP, 1792, 64)
}

const fn add_codes(mut table: RunTable, codes: &[&str], first: u16, step: u16) -> RunTable {
    let mut i = 0;
    while i < codes.len() {
        let digits = codes[i].as_bytes();
        let mut code = 0;
        let mut j = 0;
        while j < digits.len() {
            code = code << 1 | (digits[j] - b'0') as usize;
            j += 1;
        }
        let span = 1 << (RUN_BITS as usize - digits.len());
        let mut k = code * span;
        while k < (code + 1) * span {
            table[k] = (digits.len() as u16) << 12 | (first + i as u16 * step);
            k += 1;
        }
        i += 1;
    }
    table
}

/// End of facsimile block: two end-of-line codes.
const EOFB: u32 = 0x00_1001;

/// Decodes an image into `out`, which must be all 0, leaving `bits` at the byte that follows the
/// coded data, end marker included.
///
/// If the data is damaged, `out` is cut down to the rows that were decoded.
pub(crate) fn decode(bits: &mut BitReader<'_>, out: &mut Plane) -> Result<(), Error> {
    let mut row = 0;
    let result = decode_rows(bits, out, &mut row);
    if result.is_err() {
        out.truncate(row);
    }
    result
}

fn decode_rows(bits: &mut BitReader<'_>, out: &mut Plane, row: &mut u32) -> Result<(), Error> {
    let (width, height, stride) = (out.width(), out.height(), out.stride());
    if width == 0 {
        return Ok(());
    }
    let budget = out.budget().clone();
    // Columns where the colour changes, starting from white, in the row above and in this one.
    let mut above = Held::new(&budget);
    let mut current = Held::new(&budget);
    while *row < height {
        if bits.peek(24) == EOFB {
            // The rest of the image is white.
            break;
        }
        current.truncate(0);
        decode_row(bits, width, &above, &mut current)?;
        budget.spend(4 + stride as u64 / 64 + 3 * current.len() as u64)?;
        let start = *row as usize * stride;
        if let Some(bytes) = out.data_mut().get_mut(start..start + stride) {
            for run in current.chunks(2) {
                let end = run.get(1).copied().unwrap_or(width);
                fill_black(bytes, run[0], end);
            }
        }
        std::mem::swap(&mut above, &mut current);
        *row += 1;
    }
    if bits.peek(24) == EOFB {
        bits.skip(24)?;
    }
    bits.align();
    Ok(())
}

/// Decodes the changes of colour of a row that is not empty.
fn decode_row(
    bits: &mut BitReader<'_>,
    width: u32,
    above: &[u32],
    current: &mut Held<u32>,
) -> Result<(), Error> {
    let end = i64::from(width);
    // a0 starts on an imaginary white pixel before the row.
    let mut a0 = -1i64;
    let mut black = false;
    // Index of the first change above that is to the right of a0.
    let mut next = 0;
    while a0 < end {
        while above.get(next).is_some_and(|&x| i64::from(x) <= a0) {
            next += 1;
        }
        // Changes to black have even indices: b1 is the next one to the colour opposite to a0's.
        let b1 = next + usize::from((next % 2 == 1) != black);
        let change = |i: usize| above.get(i).map_or(end, |&x| i64::from(x));

        let code = bits.peek(7);
        let (len, offset) = match code {
            0b1000000.. => (1, 0),
            0b0110000.. => (3, 1),
            0b0100000.. => (3, -1),
            0b0010000.. => {
                bits.skip(3)?;
                for _ in 0..2 {
                    a0 = (a0.max(0) + read_run(bits, black, end)?).min(end);
                    push_change(current, a0, width)?;
                    black = !black;
                }
                continue;
            }
            0b0001000.. => {
                bits.skip(4)?;
                a0 = change(b1 + 1);
                continue;
            }
            0b0000110.. => (6, 2),
            0b0000100.. => (6, -2),
            0b0000011 => (7, 3),
            0b0000010 => (7, -3),
            _ => {
                // Zero bits stand in for missing data, so check that there is some.
                bits.skip(7)?;
                return Err(Error::InvalidData("unknown MMR mode code"));
            }
        };
        bits.skip(len)?;
        let a1 = change(b1) + offset;
        if a1 < a0.max(0) {
            return Err(Error::InvalidData("MMR change of colour out of order"));
        }
        a0 = a1;
        push_change(current, a1, width)?;
        black = !black;
    }
    Ok(())
}

/// Adds a change of colour; two at the same column cancel out.
fn push_change(changes: &mut Held<u32>, x: i64, width: u32) -> Result<(), Error> {
    match u32::try_from(x) {
        Ok(x) if x < width => {
            if changes.last() == Some(&x) {
                changes.truncate(changes.len() - 1);
                Ok(())
            } else {
                changes.push(x)
            }
        }
        _ => Ok(()),
    }
}

/// Reads a run length: any number of makeup codes and a terminating code.
fn read_run(bits: &mut BitReader<'_>, black: bool, limit: i64) -> Result<i64, Error> {
    let table = if black { &BLACK_RUNS } else { &WHITE_RUNS };
    let mut run = 0;
    loop {
        let entry = table[bits.peek(RUN_BITS) as usize];
        if entry == 0 {
            bits.skip(RUN_BITS)?;
            return Err(Error::InvalidData("unknown MMR run code"));
        }
        bits.skip(u32::from(entry >> 12))?;
        let part = i64::from(entry & 0xFFF);
        run = (run + part).min(limit);
        if part < 64 {
            return Ok(run);
        }
    }
}

/// Sets the pixels from `start` to `end - 1`.
fn fill_black(row: &mut [u8], start: u32, end: u32) {
    if start >= end {
        return;
    }
    let (first, last) = ((start / 8) as usize, ((end - 1) / 8) as usize);
    let first_mask = 0xFFu8 >> (start % 8);
    let last_mask = 0xFFu8 << (7 - (end - 1) % 8);
    match row.get_mut(first..=last) {
        Some([byte]) => *byte |= first_mask & last_mask,
        Some([head, middle @ .., tail]) => {
            *head |= first_mask;
            middle.fill(0xFF);
            *tail |= last_mask;
        }
        _ => {}
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::test_support::{BitWriter, Image, XorShift, big_budget};

    fn write_run(out: &mut BitWriter, black: bool, mut run: usize) {
        let (terminating, makeup) = if black {
            (&BLACK_TERMINATING, &BLACK_MAKEUP)
        } else {
            (&WHITE_TERMINATING, &WHITE_MAKEUP)
        };
        while run >= 2560 + 64 {
            out.code(LONG_MAKEUP[12]);
            run -= 2560;
        }
        match run / 64 {
            0 => {}
            n @ 1..28 => out.code(makeup[n - 1]),
            n => out.code(LONG_MAKEUP[n - 28]),
        }
        out.code(terminating[run % 64]);
    }

    /// Codes an image as T.6 prescribes (4.2.1.3.4), without an end marker.
    pub fn encode(image: &Image, out: &mut BitWriter) {
        let width = image.width;
        let color = |x: i64, y: i64| if x < 0 { 0 } else { image.get(x, y) };
        // First column after `x` where the colour of row `y` changes to `to`, or to any colour.
        let change = |y: i64, x: i64, to: Option<u32>| {
            (x + 1..width)
                .find(|&x| color(x, y) != color(x - 1, y) && to.is_none_or(|to| to == color(x, y)))
                .unwrap_or(width)
        };
        for y in 0..image.height {
            let mut a0 = -1;
            let mut ink = 0;
            while a0 < width {
                let a1 = change(y, a0, Some(1 - ink));
                let b1 = change(y - 1, a0, Some(1 - ink));
                let b2 = change(y - 1, b1, None);
                if b2 < a1 {
                    out.code("0001");
                    a0 = b2;
                } else if (a1 - b1).abs() <= 3 {
                    out.code(match a1 - b1 {
                        0 => "1",
                        1 => "011",
                        2 => "000011",
                        3 => "0000011",
                        -1 => "010",
                        -2 => "000010",
                        _ => "0000010",
                    });
                    a0 = a1;
                    ink = 1 - ink;
                } else {
                    let a2 = change(y, a1, None);
                    out.code("001");
                    write_run(out, ink == 1, (a1 - a0.max(0)) as usize);
                    write_run(out, ink == 0, (a2 - a1) as usize);
                    a0 = a2;
                }
            }
        }
    }

    fn check(image: &Image) {
        let budget = big_budget();
        for end_marker in [false, true] {
            let mut coded = BitWriter::default();
            encode(image, &mut coded);
            if end_marker {
                coded.bits(EOFB.into(), 24);
            }
            coded.bytes(&[0x5A]);
            let coded = coded.finish();
            let mut bits = BitReader::new(&coded);
            let (w, h) = (image.width as u32, image.height as u32);
            let mut plane = Plane::new(w, h, false, &budget).unwrap();
            decode(&mut bits, &mut plane).unwrap();
            assert_eq!(Image::from_plane(&plane), *image);
            assert_eq!(bits.read(8), Ok(0x5A));
        }
    }

    #[test]
    fn round_trips() {
        let mut rng = XorShift::new(21);
        for _ in 0..300 {
            let (w, h) = (1 + rng.below(90), 1 + rng.below(20));
            check(&Image::random(w.into(), h.into(), &mut rng));
        }
    }

    /// Every run code: rows with one run of each length, in both colours.
    #[test]
    fn all_run_lengths_round_trip() {
        check(&Image::from_fn(2700, 2 * 2700, |x, y| {
            (x < y / 2) ^ (y % 2 == 1)
        }));
    }

    /// A known vector worked out by hand from the code tables of T.4 and T.6.
    #[test]
    fn known_vector() {
        // Row 1: 3 white, 2 black, 3 white: H(3, 2), V0. Row 2: 4 white, 2 black, 2 white: VR1, VR1, V0.
        // Row 3: white: pass, V0. Row 4: black: H(0, 8).
        let mut coded = BitWriter::default();
        coded.code(
            "001 1000 11 1  011 011 1  0001 1  001 00110101 000101"
                .replace(' ', "")
                .as_str(),
        );
        let coded = coded.finish();
        let mut plane = Plane::new(8, 4, false, &big_budget()).unwrap();
        decode(&mut BitReader::new(&coded), &mut plane).unwrap();
        assert_eq!(plane.data_mut(), [0b0001_1000, 0b0000_1100, 0, 0xFF]);
    }

    /// Runs without pixels do not change the colour, neither in their row nor for the next one.
    #[test]
    fn empty_runs_are_not_changes_of_colour() {
        // Row 1: H(3, 0), H(2, 3). Row 2: V0, V0.
        let mut coded = BitWriter::default();
        coded.code(&"001 1000 0000110111  001 0111 10  1 1".replace(' ', ""));
        let coded = coded.finish();
        let mut plane = Plane::new(8, 2, false, &big_budget()).unwrap();
        decode(&mut BitReader::new(&coded), &mut plane).unwrap();
        assert_eq!(plane.data_mut(), [0b0000_0111, 0b0000_0111]);
    }

    #[test]
    fn end_marker_leaves_the_rest_white() {
        // One black row, then EOFB.
        let mut coded = BitWriter::default();
        coded.code("00100110101000101");
        coded.bits(EOFB.into(), 24);
        let coded = coded.finish();
        let mut plane = Plane::new(8, 3, false, &big_budget()).unwrap();
        decode(&mut BitReader::new(&coded), &mut plane).unwrap();
        assert_eq!(plane.data_mut(), [0xFF, 0, 0]);
    }

    #[test]
    fn damage_keeps_the_rows_before_it() {
        let budget = big_budget();
        // One row: 4 white, 1 black, 3 white. Then a second one, damaged after H(1, 2).
        let rows = "00110110101 00100011111".replace(' ', "");
        for (tail, error) in [
            ("", Error::UnexpectedEof),
            ("0000000100000", Error::InvalidData("unknown MMR mode code")),
            (
                "0010000000000000",
                Error::InvalidData("unknown MMR run code"),
            ),
            // b1 is column 4: VL3 goes back to column 1.
            (
                "000001000000",
                Error::InvalidData("MMR change of colour out of order"),
            ),
        ] {
            let mut coded = BitWriter::default();
            coded.code(&rows);
            coded.code(tail);
            let coded = coded.finish();
            let mut plane = Plane::new(8, 9, false, &budget).unwrap();
            let result = decode(&mut BitReader::new(&coded), &mut plane);
            assert_eq!(result, Err(error));
            assert_eq!(plane.height(), 1);
            assert_eq!(plane.row(0), [0b0000_1000]);
        }
    }
}
