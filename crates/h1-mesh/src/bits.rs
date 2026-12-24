//! MSB-first bit reader.

pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    /// Position in bits. `u64` so that it cannot overflow for any slice length.
    pos: u64,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    /// Reads `n` bits (at most 32), or returns `None`, consuming nothing, if fewer are left.
    #[inline]
    pub fn read(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if n > 32 {
            return None;
        }
        let end = self.pos + u64::from(n);
        if end > self.data.len() as u64 * 8 {
            return None;
        }
        let first = (self.pos / 8) as usize;
        let last = ((end - 1) / 8) as usize;
        // At most 7 + 32 bits: five bytes always fit in the accumulator.
        let acc = self.data.get(first..=last)?.iter().fold(0u64, |acc, &b| acc << 8 | u64::from(b));
        let tail = (8 - end % 8) % 8;
        self.pos = end;
        Some((acc >> tail & ((1u64 << n) - 1)) as u32)
    }

    /// Skips to the next byte boundary.
    #[inline]
    pub fn align(&mut self) {
        self.pos = self.pos.next_multiple_of(8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{BitWriter, Rng};

    #[test]
    fn odd_sizes() {
        let mut r = BitReader::new(&[0xAB, 0xCD, 0xEF, 0x12, 0x34, 0x56]);
        assert_eq!(r.read(12), Some(0xABC));
        assert_eq!(r.read(1), Some(1));
        assert_eq!(r.read(1), Some(1));
        assert_eq!(r.read(2), Some(1));
        assert_eq!(r.read(32), Some(0xEF12_3456));
        assert_eq!(r.read(1), None);
        assert_eq!(r.read(0), Some(0));
    }

    #[test]
    fn align_and_short_reads() {
        let mut r = BitReader::new(&[0x80, 0x01]);
        r.align();
        assert_eq!(r.read(1), Some(1));
        r.align();
        assert_eq!(r.read(9), None);
        assert_eq!(r.read(33), None);
        assert_eq!(r.read(8), Some(1));
        r.align();
        assert_eq!(r.read(1), None);
        assert_eq!(BitReader::new(&[]).read(1), None);
    }

    #[test]
    fn random_round_trip() {
        let mut rng = Rng(7);
        let items: Vec<(u32, u32)> = (0..5000)
            .map(|_| {
                let n = 1 + rng.below(32) as u32;
                (n, rng.next() as u32 & ((1u64 << n) - 1) as u32)
            })
            .collect();
        let mut w = BitWriter::default();
        for &(n, v) in &items {
            w.put(n, v);
        }
        let mut r = BitReader::new(&w.bytes);
        for &(n, v) in &items {
            assert_eq!(r.read(n), Some(v));
        }
    }
}
