//! Huffman tables (T.88 Annex B): the standard ones, those coded in table segments and symbol ID codes.

use crate::Error;
use crate::bits::{BitReader, ByteReader};
use crate::budget::{Budget, Charge, Held, boxed_size};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// `low` plus `range_len` more bits. Also serves the upper range lines, with 32 bits.
    Up,
    /// `low` minus 32 more bits: the lower range line.
    Down,
    OutOfBand,
}

/// A table line: a range of values that share a prefix code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line {
    low: i64,
    /// Length of the prefix code; 0 when the line is unused.
    prefix_len: u8,
    range_len: u8,
    kind: Kind,
}

const fn norm(low: i64, prefix_len: u8, range_len: u8) -> Line {
    Line {
        low,
        prefix_len,
        range_len,
        kind: Kind::Up,
    }
}

const fn lower(low: i64, prefix_len: u8) -> Line {
    Line {
        low,
        prefix_len,
        range_len: 32,
        kind: Kind::Down,
    }
}

const fn upper(low: i64, prefix_len: u8) -> Line {
    norm(low, prefix_len, 32)
}

const fn oob(prefix_len: u8) -> Line {
    Line {
        low: 0,
        prefix_len,
        range_len: 0,
        kind: Kind::OutOfBand,
    }
}

/// Longest prefix code accepted. The standard sets no limit; no table that fits in memory needs more.
const MAX_PREFIX_LEN: usize = 32;

/// Prefix codes up to this long are looked up in a single step.
const FAST_BITS: u32 = 9;

/// A Huffman table ready for decoding.
pub(crate) struct HuffmanTable {
    /// The used lines by prefix length, then by position in the table: the order of their codes.
    lines: Held<Line>,
    /// For each prefix length, the first code, the number of codes, and the first index in `lines`.
    lengths: [Codes; MAX_PREFIX_LEN + 1],
    /// Index in `lines` and prefix length for the next `FAST_BITS` bits; length 0 if the code is longer.
    fast: Held<(u32, u8)>,
    _overhead: Charge,
}

#[derive(Clone, Copy, Default)]
struct Codes {
    first: u32,
    count: u32,
    index: u32,
}

impl HuffmanTable {
    /// Assigns the prefix codes (B.3).
    fn new(table: &[Line], budget: &Budget) -> Result<Self, Error> {
        budget.spend(64 + 2 * table.len() as u64)?;
        let overhead = budget.hold(boxed_size::<Self>())?;
        let mut lengths = [Codes::default(); MAX_PREFIX_LEN + 1];
        for line in table {
            match lengths.get_mut(usize::from(line.prefix_len)) {
                Some(codes) => codes.count += 1,
                None => return Err(Error::InvalidData("Huffman code too long")),
            }
        }
        lengths[0].count = 0;

        // `next` is the first code of the current length, and the number of codes used up so far.
        let mut next = 0u64;
        let mut index = 0;
        for (len, codes) in lengths.iter_mut().enumerate().skip(1) {
            next *= 2;
            codes.first = next as u32;
            codes.index = index;
            next += u64::from(codes.count);
            index += codes.count;
            if next > 1 << len {
                return Err(Error::InvalidData("too many Huffman codes"));
            }
        }

        let mut lines = Held::filled(oob(0), index as usize, budget)?;
        let mut fill = lengths.map(|codes| codes.index);
        for line in table.iter().filter(|line| line.prefix_len > 0) {
            let slot = &mut fill[usize::from(line.prefix_len)];
            lines[*slot as usize] = *line;
            *slot += 1;
        }

        let mut fast = Held::filled((0, 0), 1 << FAST_BITS, budget)?;
        for (len, codes) in lengths.iter().enumerate().take(FAST_BITS as usize + 1) {
            let span = 1usize << (FAST_BITS as usize - len);
            for i in 0..codes.count {
                let from = (codes.first + i) as usize * span;
                fast[from..from + span].fill((codes.index + i, len as u8));
            }
        }
        Ok(Self {
            lines,
            lengths,
            fast,
            _overhead: overhead,
        })
    }

    /// Standard table B.`number` (B.5), 1 to 15.
    pub fn standard(number: u8, budget: &Budget) -> Result<Self, Error> {
        let lines = STANDARD_TABLES
            .get(usize::from(number.wrapping_sub(1)))
            .ok_or(Error::InvalidSegment("unknown standard Huffman table"))?;
        Self::new(lines, budget)
    }

    /// Reads a table from the data of a table segment (B.2).
    pub fn parse(data: &[u8], budget: &Budget) -> Result<Self, Error> {
        let mut fields = ByteReader::new(data);
        let flags = fields.u8()?;
        let has_oob = flags & 1 != 0;
        let prefix_bits = u32::from(flags >> 1 & 7) + 1;
        let range_bits = u32::from(flags >> 4 & 7) + 1;
        let low = i64::from(fields.i32()?);
        let high = i64::from(fields.i32()?);

        let mut bits = BitReader::new(fields.rest());
        let mut lines = Held::new(budget);
        let mut current = low;
        loop {
            // Both fields have at most 8 bits.
            let prefix_len = bits.read(prefix_bits)? as u8;
            let range_len = bits.read(range_bits)? as u8;
            if range_len > 32 && prefix_len > 0 {
                return Err(Error::InvalidData("Huffman table range too long"));
            }
            lines.push(norm(current, prefix_len, range_len))?;
            current += 1i64 << range_len.min(33);
            if current >= high {
                break;
            }
        }
        lines.push(lower(low - 1, bits.read(prefix_bits)? as u8))?;
        lines.push(upper(high, bits.read(prefix_bits)? as u8))?;
        if has_oob {
            lines.push(oob(bits.read(prefix_bits)? as u8))?;
        }
        Self::new(&lines, budget)
    }

    /// A table whose line `i` stands for the value `i` and has a prefix code of `prefix_lens[i]` bits.
    pub fn from_prefix_lengths(prefix_lens: &[u8], budget: &Budget) -> Result<Self, Error> {
        let mut lines = Held::filled(oob(0), prefix_lens.len(), budget)?;
        for (i, (line, &len)) in lines.iter_mut().zip(prefix_lens).enumerate() {
            *line = norm(i as i64, len, 0);
        }
        Self::new(&lines, budget)
    }

    /// Decodes a value (B.4); `None` is the out-of-band value.
    #[inline]
    pub fn decode(&self, bits: &mut BitReader<'_>) -> Result<Option<i64>, Error> {
        let line = self.line(bits)?;
        match line.kind {
            Kind::Up => Ok(Some(
                line.low + i64::from(bits.read(line.range_len.into())?),
            )),
            Kind::Down => Ok(Some(
                line.low - i64::from(bits.read(line.range_len.into())?),
            )),
            Kind::OutOfBand => Ok(None),
        }
    }

    /// Decodes a value that cannot be out-of-band.
    pub fn decode_value(&self, bits: &mut BitReader<'_>) -> Result<i64, Error> {
        self.decode(bits)?
            .ok_or(Error::InvalidData("unexpected out-of-band value"))
    }

    /// Reads a prefix code.
    fn line(&self, bits: &mut BitReader<'_>) -> Result<Line, Error> {
        let (index, len) = self.fast[bits.peek(FAST_BITS) as usize];
        if len > 0 {
            bits.skip(len.into())?;
            return Ok(self.lines[index as usize]);
        }
        let mut code = 0u32;
        for codes in &self.lengths[1..] {
            code = code << 1 | bits.read(1)?;
            let offset = code.wrapping_sub(codes.first);
            if offset < codes.count {
                return Ok(self.lines[(codes.index + offset) as usize]);
            }
        }
        Err(Error::InvalidData("unassigned Huffman code"))
    }
}

/// The lines of tables B.1 to B.15, in the order in which their codes are assigned.
static STANDARD_TABLES: [&[Line]; 15] = [
    // Table B.1
    &[
        norm(0, 1, 4),
        norm(16, 2, 8),
        norm(272, 3, 16),
        upper(65808, 3),
    ],
    // Table B.2
    &[
        norm(0, 1, 0),
        norm(1, 2, 0),
        norm(2, 3, 0),
        norm(3, 4, 3),
        norm(11, 5, 6),
        upper(75, 6),
        oob(6),
    ],
    // Table B.3
    &[
        norm(-256, 8, 8),
        norm(0, 1, 0),
        norm(1, 2, 0),
        norm(2, 3, 0),
        norm(3, 4, 3),
        norm(11, 5, 6),
        lower(-257, 8),
        upper(75, 7),
        oob(6),
    ],
    // Table B.4
    &[
        norm(1, 1, 0),
        norm(2, 2, 0),
        norm(3, 3, 0),
        norm(4, 4, 3),
        norm(12, 5, 6),
        upper(76, 5),
    ],
    // Table B.5
    &[
        norm(-255, 7, 8),
        norm(1, 1, 0),
        norm(2, 2, 0),
        norm(3, 3, 0),
        norm(4, 4, 3),
        norm(12, 5, 6),
        lower(-256, 7),
        upper(76, 6),
    ],
    // Table B.6
    &[
        norm(-2048, 5, 10),
        norm(-1024, 4, 9),
        norm(-512, 4, 8),
        norm(-256, 4, 7),
        norm(-128, 5, 6),
        norm(-64, 5, 5),
        norm(-32, 4, 5),
        norm(0, 2, 7),
        norm(128, 3, 7),
        norm(256, 3, 8),
        norm(512, 4, 9),
        norm(1024, 4, 10),
        lower(-2049, 6),
        upper(2048, 6),
    ],
    // Table B.7
    &[
        norm(-1024, 4, 9),
        norm(-512, 3, 8),
        norm(-256, 4, 7),
        norm(-128, 5, 6),
        norm(-64, 5, 5),
        norm(-32, 4, 5),
        norm(0, 4, 5),
        norm(32, 5, 5),
        norm(64, 5, 6),
        norm(128, 4, 7),
        norm(256, 3, 8),
        norm(512, 3, 9),
        norm(1024, 3, 10),
        lower(-1025, 5),
        upper(2048, 5),
    ],
    // Table B.8
    &[
        norm(-15, 8, 3),
        norm(-7, 9, 1),
        norm(-5, 8, 1),
        norm(-3, 9, 0),
        norm(-2, 7, 0),
        norm(-1, 4, 0),
        norm(0, 2, 1),
        norm(2, 5, 0),
        norm(3, 6, 0),
        norm(4, 3, 4),
        norm(20, 6, 1),
        norm(22, 4, 4),
        norm(38, 4, 5),
        norm(70, 5, 6),
        norm(134, 5, 7),
        norm(262, 6, 7),
        norm(390, 7, 8),
        norm(646, 6, 10),
        lower(-16, 9),
        upper(1670, 9),
        oob(2),
    ],
    // Table B.9
    &[
        norm(-31, 8, 4),
        norm(-15, 9, 2),
        norm(-11, 8, 2),
        norm(-7, 9, 1),
        norm(-5, 7, 1),
        norm(-3, 4, 1),
        norm(-1, 3, 1),
        norm(1, 3, 1),
        norm(3, 5, 1),
        norm(5, 6, 1),
        norm(7, 3, 5),
        norm(39, 6, 2),
        norm(43, 4, 5),
        norm(75, 4, 6),
        norm(139, 5, 7),
        norm(267, 5, 8),
        norm(523, 6, 8),
        norm(779, 7, 9),
        norm(1291, 6, 11),
        lower(-32, 9),
        upper(3339, 9),
        oob(2),
    ],
    // Table B.10
    &[
        norm(-21, 7, 4),
        norm(-5, 8, 0),
        norm(-4, 7, 0),
        norm(-3, 5, 0),
        norm(-2, 2, 2),
        norm(2, 5, 0),
        norm(3, 6, 0),
        norm(4, 7, 0),
        norm(5, 8, 0),
        norm(6, 2, 6),
        norm(70, 5, 5),
        norm(102, 6, 5),
        norm(134, 6, 6),
        norm(198, 6, 7),
        norm(326, 6, 8),
        norm(582, 6, 9),
        norm(1094, 6, 10),
        norm(2118, 7, 11),
        lower(-22, 8),
        upper(4166, 8),
        oob(2),
    ],
    // Table B.11
    &[
        norm(1, 1, 0),
        norm(2, 2, 1),
        norm(4, 4, 0),
        norm(5, 4, 1),
        norm(7, 5, 1),
        norm(9, 5, 2),
        norm(13, 6, 2),
        norm(17, 7, 2),
        norm(21, 7, 3),
        norm(29, 7, 4),
        norm(45, 7, 5),
        norm(77, 7, 6),
        upper(141, 7),
    ],
    // Table B.12
    &[
        norm(1, 1, 0),
        norm(2, 2, 0),
        norm(3, 3, 1),
        norm(5, 5, 0),
        norm(6, 5, 1),
        norm(8, 6, 1),
        norm(10, 7, 0),
        norm(11, 7, 1),
        norm(13, 7, 2),
        norm(17, 7, 3),
        norm(25, 7, 4),
        norm(41, 8, 5),
        upper(73, 8),
    ],
    // Table B.13
    &[
        norm(1, 1, 0),
        norm(2, 3, 0),
        norm(3, 4, 0),
        norm(4, 5, 0),
        norm(5, 4, 1),
        norm(7, 3, 3),
        norm(15, 6, 1),
        norm(17, 6, 2),
        norm(21, 6, 3),
        norm(29, 6, 4),
        norm(45, 6, 5),
        norm(77, 7, 6),
        upper(141, 7),
    ],
    // Table B.14
    &[
        norm(-2, 3, 0),
        norm(-1, 3, 0),
        norm(0, 1, 0),
        norm(1, 3, 0),
        norm(2, 3, 0),
    ],
    // Table B.15
    &[
        norm(-24, 7, 4),
        norm(-8, 6, 2),
        norm(-4, 5, 1),
        norm(-2, 4, 0),
        norm(-1, 3, 0),
        norm(0, 1, 0),
        norm(1, 3, 0),
        norm(2, 4, 0),
        norm(3, 5, 1),
        norm(5, 6, 2),
        norm(9, 7, 4),
        lower(-25, 7),
        upper(25, 7),
    ],
];

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::test_support::{BitWriter, XorShift, big_budget};

    /// The code words printed in tables B.1 to B.15.
    const PRINTED_CODES: [&str; 15] = [
        "0 10 110 111",
        "0 10 110 1110 11110 111110 111111",
        "11111110 0 10 110 1110 11110 11111111 1111110 111110",
        "0 10 110 1110 11110 11111",
        "1111110 0 10 110 1110 11110 1111111 111110",
        "11100 1000 1001 1010 11101 11110 1011 00 010 011 1100 1101 111110 111111",
        "1000 000 1001 11010 11011 1010 1011 11100 11101 1100 001 010 011 11110 11111",
        "11111100 111111100 11111101 111111101 1111100 1010 00 11010 111010 100 111011 1011 1100 \
         11011 11100 111100 1111101 111101 111111110 111111111 01",
        "11111100 111111100 11111101 111111101 1111100 1010 010 011 11010 111010 100 111011 1011 \
         1100 11011 11100 111100 1111101 111101 111111110 111111111 00",
        "1111010 11111100 1111011 11000 00 11001 110110 1111100 11111101 01 11010 110111 111000 \
         111001 111010 111011 111100 1111101 11111110 11111111 10",
        "0 10 1100 1101 11100 11101 111100 1111010 1111011 1111100 1111101 1111110 1111111",
        "0 10 110 11100 11101 111100 1111010 1111011 1111100 1111101 1111110 11111110 11111111",
        "0 100 1100 11100 1101 101 111010 111011 111100 111101 111110 1111110 1111111",
        "100 101 0 110 111",
        "1111100 111100 11100 1100 100 0 101 1101 11101 111101 1111101 1111110 1111111",
    ];

    /// The lines of a table with their codes, for encoding.
    pub struct CodeBook(Vec<(Line, String)>);

    impl CodeBook {
        pub fn standard(number: usize) -> Self {
            let lines = STANDARD_TABLES[number - 1].iter().copied();
            let codes = PRINTED_CODES[number - 1].split_whitespace();
            Self(lines.zip(codes.map(String::from)).collect())
        }

        /// Codes for the values 0, 1, 2… with these lengths.
        pub fn from_lengths(lens: &[u8]) -> Self {
            let lines = lens.iter().enumerate();
            Self::assign(lines.map(|(i, &len)| norm(i as i64, len, 0)).collect())
        }

        /// A table that covers `low` onwards in ranges of (prefix length, range length), with a
        /// lower and an upper range and maybe an out-of-band value: the segment data and the codes.
        pub fn custom(
            low: i32,
            ranges: &[(u8, u8)],
            (lower_len, upper_len): (u8, u8),
            oob_len: Option<u8>,
        ) -> (Vec<u8>, Self) {
            let mut lines = Vec::new();
            let mut next = i64::from(low);
            for &(prefix_len, range_len) in ranges {
                lines.push(norm(next, prefix_len, range_len));
                next += 1 << range_len;
            }
            let mut data = BitWriter::default();
            data.bits(4 << 4 | 3 << 1 | u64::from(oob_len.is_some()), 8);
            data.bits(low as u32 as u64, 32);
            data.bits(next as u32 as u64, 32);
            for line in &lines {
                data.bits(line.prefix_len.into(), 4);
                data.bits(line.range_len.into(), 5);
            }
            lines.push(lower(i64::from(low) - 1, lower_len));
            lines.push(upper(next, upper_len));
            lines.extend(oob_len.map(oob));
            for line in &lines[ranges.len()..] {
                data.bits(line.prefix_len.into(), 4);
            }
            (data.finish(), Self::assign(lines))
        }

        /// The procedure of B.3.
        fn assign(lines: Vec<Line>) -> Self {
            let mut book = Vec::new();
            let mut code = 0u64;
            for len in 1..=32 {
                code <<= 1;
                for line in lines.iter().filter(|line| line.prefix_len == len) {
                    book.push((*line, format!("{code:0width$b}", width = len as usize)));
                    code += 1;
                }
            }
            Self(book)
        }

        pub fn encode(&self, out: &mut BitWriter, value: Option<i64>) {
            for (line, code) in &self.0 {
                let extra = match (line.kind, value) {
                    (Kind::OutOfBand, None) => 0,
                    (Kind::Up, Some(v)) => v - line.low,
                    (Kind::Down, Some(v)) => line.low - v,
                    _ => continue,
                };
                if (0..1 << line.range_len).contains(&extra) {
                    out.code(code);
                    out.bits(extra as u64, line.range_len.into());
                    return;
                }
            }
            panic!("no code for {value:?}");
        }
    }

    /// Decodes both ends of the range of every line of every standard table.
    #[test]
    fn standard_tables_decode_their_printed_codes() {
        let budget = big_budget();
        for (number, printed) in (1u8..).zip(PRINTED_CODES) {
            let table = HuffmanTable::standard(number, &budget).unwrap();
            let lines = STANDARD_TABLES[usize::from(number) - 1];
            assert_eq!(printed.split_whitespace().count(), lines.len());
            for (line, code) in lines.iter().zip(printed.split_whitespace()) {
                let len = u32::from(line.range_len);
                for extra in [0, (1u64 << len) - 1] {
                    let mut coded = BitWriter::default();
                    coded.code(code);
                    coded.bits(extra, len);
                    coded.bits(0b101, 3);
                    let coded = coded.finish();
                    let mut bits = BitReader::new(&coded);
                    let expected = match line.kind {
                        Kind::Up => Some(line.low + extra as i64),
                        Kind::Down => Some(line.low - extra as i64),
                        Kind::OutOfBand => None,
                    };
                    assert_eq!(table.decode(&mut bits), Ok(expected), "B.{number} {code}");
                    assert_eq!(bits.read(3), Ok(0b101));
                }
            }
        }
    }

    /// Every table covers the integers without gaps or overlaps, except where the standard leaves some out.
    #[test]
    fn standard_tables_have_contiguous_ranges() {
        for (number, lines) in (1..).zip(STANDARD_TABLES) {
            let mut lines = lines.iter().filter(|line| line.kind == Kind::Up).peekable();
            while let (Some(line), Some(next)) = (lines.next(), lines.peek()) {
                assert_eq!(line.low + (1 << line.range_len), next.low, "B.{number}");
            }
        }
    }

    /// The example of B.2: table B.1 written as a table segment.
    #[test]
    fn coded_table_equal_to_b1() {
        let budget = big_budget();
        let data = [0x42, 0, 0, 0, 0, 0, 1, 1, 0x10, 0x49, 0x23, 0x81, 0x80];
        let table = HuffmanTable::parse(&data, &budget).unwrap();
        assert_eq!(*table.lines, *STANDARD_TABLES[0]);
        let standard = HuffmanTable::standard(1, &budget).unwrap();
        let mut rng = XorShift::new(3);
        let noise: Vec<u8> = (0..4000).map(|_| rng.next() as u8).collect();
        let (mut a, mut b) = (BitReader::new(&noise), BitReader::new(&noise));
        while let Ok(value) = standard.decode(&mut a) {
            assert_eq!(table.decode(&mut b), Ok(value));
        }
    }

    #[test]
    fn coded_table_with_lower_range_and_out_of_band() {
        // HTOOB = 1, HTPS = 4, HTRS = 3, values -5 to 4 in ranges of 2, 8 and then the edges.
        let mut coded = BitWriter::default();
        coded.bits(2 << 4 | 3 << 1 | 1, 8);
        coded.bits(-5i32 as u32 as u64, 32);
        coded.bits(4, 32);
        for (prefix_len, range_len) in [(1, 1), (12, 3)] {
            coded.bits(prefix_len, 4);
            coded.bits(range_len, 3);
        }
        for prefix_len in [3, 4, 2] {
            coded.bits(prefix_len, 4);
        }
        let table = HuffmanTable::parse(&coded.finish(), &big_budget()).unwrap();
        for (code, extra, len, expected) in [
            ("0", 1, 1, Some(-4)),
            ("111100000000", 7, 3, Some(4)),
            ("110", 0, 32, Some(-6)),
            ("110", 0xFFFF_FFFF, 32, Some(-6 - 0xFFFF_FFFF)),
            ("1110", 10, 32, Some(14)),
            ("10", 0, 0, None),
        ] {
            let mut coded = BitWriter::default();
            coded.code(code);
            coded.bits(extra, len);
            let coded = coded.finish();
            assert_eq!(table.decode(&mut BitReader::new(&coded)), Ok(expected));
        }
        // The rest of the codes of 12 bits are not assigned.
        let mut bits = BitReader::new(&[0xFF; 8]);
        assert_eq!(
            table.decode(&mut bits),
            Err(Error::InvalidData("unassigned Huffman code"))
        );
    }

    #[test]
    fn hostile_tables_are_refused() {
        let budget = big_budget();
        // Three codes of one bit.
        assert!(HuffmanTable::from_prefix_lengths(&[1, 1, 1], &budget).is_err());
        assert!(HuffmanTable::from_prefix_lengths(&[33], &budget).is_err());
        {
            // The longest codes possible.
            let table = HuffmanTable::from_prefix_lengths(&[0, 32, 32], &budget).unwrap();
            let mut bits = BitReader::new(&[0, 0, 0, 1]);
            assert_eq!(table.decode(&mut bits), Ok(Some(2)));
        }
        {
            let without_codes = HuffmanTable::from_prefix_lengths(&[0, 0], &budget).unwrap();
            let mut bits = BitReader::new(&[0; 8]);
            assert!(without_codes.decode(&mut bits).is_err());
        }
        // One-value ranges from -2^31 to 2^31 - 1: runs out of data.
        let mut data = vec![0x02, 0x80, 0, 0, 0, 0x7F, 0xFF, 0xFF, 0xFF];
        data.resize(1000, 0);
        assert!(HuffmanTable::parse(&data, &budget).is_err());
        assert_eq!(budget.held(), 0);
    }
}
