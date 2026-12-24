//! Readers for big-endian fields and for bits packed most significant first.

use crate::Error;

/// Reads the fixed-size fields at the start of headers and segments.
#[derive(Clone)]
pub(crate) struct ByteReader<'a> {
    data: &'a [u8],
}

impl<'a> ByteReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    pub fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let (head, tail) = self
            .data
            .split_at_checked(len)
            .ok_or(Error::UnexpectedEof)?;
        self.data = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let (head, tail) = self.data.split_first_chunk().ok_or(Error::UnexpectedEof)?;
        self.data = tail;
        Ok(*head)
    }

    pub fn u8(&mut self) -> Result<u8, Error> {
        self.array().map(u8::from_be_bytes)
    }

    pub fn i8(&mut self) -> Result<i8, Error> {
        self.array().map(i8::from_be_bytes)
    }

    pub fn u16(&mut self) -> Result<u16, Error> {
        self.array().map(u16::from_be_bytes)
    }

    pub fn u32(&mut self) -> Result<u32, Error> {
        self.array().map(u32::from_be_bytes)
    }

    pub fn i32(&mut self) -> Result<i32, Error> {
        self.array().map(i32::from_be_bytes)
    }

    /// Reads `N` adaptive template pixel positions, (x, y) each.
    pub fn positions<const N: usize>(&mut self) -> Result<[(i8, i8); N], Error> {
        let mut positions = [(0, 0); N];
        for position in &mut positions {
            *position = (self.i8()?, self.i8()?);
        }
        Ok(positions)
    }

    /// Everything not read yet.
    pub fn rest(&self) -> &'a [u8] {
        self.data
    }
}

/// Reads bits, most significant first.
#[derive(Clone)]
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    /// Next byte to use.
    byte: usize,
    /// Bits of that byte already used, 0 to 7.
    bit: u32,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte: 0,
            bit: 0,
        }
    }

    /// The next `count` bits (1 to 24) without consuming them; 0 bits follow the end of the data.
    pub fn peek(&self, count: u32) -> u32 {
        let tail = self.data.get(self.byte..).unwrap_or(&[]);
        let word = match tail.first_chunk() {
            Some(chunk) => u32::from_be_bytes(*chunk),
            None => {
                let mut chunk = [0; 4];
                for (to, from) in chunk.iter_mut().zip(tail) {
                    *to = *from;
                }
                u32::from_be_bytes(chunk)
            }
        };
        (word << self.bit) >> (32 - count)
    }

    /// Consumes `count` bits; fails, consuming nothing, if there are not that many left.
    pub fn skip(&mut self, count: u32) -> Result<(), Error> {
        let bit = self.bit + count;
        let byte = self.byte + (bit >> 3) as usize;
        let bit = bit & 7;
        if byte + usize::from(bit > 0) > self.data.len() {
            return Err(Error::UnexpectedEof);
        }
        self.byte = byte;
        self.bit = bit;
        Ok(())
    }

    /// Reads `count` bits (0 to 32) as an unsigned number.
    pub fn read(&mut self, count: u32) -> Result<u32, Error> {
        if count > 16 {
            let high = self.read(count - 16)?;
            return Ok(high << 16 | self.read(16)?);
        }
        if count == 0 {
            return Ok(0);
        }
        let value = self.peek(count);
        self.skip(count)?;
        Ok(value)
    }

    /// Skips to the next byte boundary.
    pub fn align(&mut self) {
        if self.bit > 0 {
            self.bit = 0;
            self.byte += 1;
        }
    }

    /// Reads whole bytes, after skipping to a byte boundary.
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        self.align();
        let tail = self.data.get(self.byte..).unwrap_or(&[]);
        let bytes = tail.get(..len).ok_or(Error::UnexpectedEof)?;
        self.byte += len;
        Ok(bytes)
    }

    /// Like [`BitReader::take`], but gives the bytes there are, and whether they are fewer than `len`.
    pub fn take_up_to(&mut self, len: usize) -> (&'a [u8], bool) {
        self.align();
        let tail = self.data.get(self.byte..).unwrap_or(&[]);
        let bytes = tail.get(..len).unwrap_or(tail);
        self.byte += bytes.len();
        (bytes, bytes.len() < len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_come_most_significant_first() {
        let mut bits = BitReader::new(&[0b1010_0101, 0xFF, 0x00, 0x12, 0x34, 0x56, 0x78, 0x80]);
        assert_eq!(bits.read(1), Ok(1));
        assert_eq!(bits.read(0), Ok(0));
        assert_eq!(bits.read(3), Ok(0b010));
        assert_eq!(bits.peek(8), 0b0101_1111);
        assert_eq!(bits.read(12), Ok(0b0101_1111_1111));
        bits.align();
        assert_eq!(bits.read(8), Ok(0));
        assert_eq!(bits.read(32), Ok(0x1234_5678));
        assert_eq!(bits.peek(24), 0x80_0000);
        assert_eq!(bits.read(9), Err(Error::UnexpectedEof));
        assert_eq!(bits.read(8), Ok(0x80));
        assert_eq!(bits.read(1), Err(Error::UnexpectedEof));
        assert_eq!(bits.peek(24), 0);
    }

    #[test]
    fn whole_bytes_start_at_a_boundary() {
        let mut bits = BitReader::new(&[0x80, 1, 2, 3]);
        assert_eq!(bits.read(1), Ok(1));
        assert_eq!(bits.take(2), Ok(&[1, 2][..]));
        assert_eq!(bits.take(2), Err(Error::UnexpectedEof));
        assert_eq!(bits.take_up_to(2), (&[3][..], true));
        assert_eq!(bits.take(0), Ok(&[][..]));
    }

    #[test]
    fn byte_fields() {
        let mut fields = ByteReader::new(&[1, 0xFF, 0x12, 0x34, 0xFF, 0xFF, 0xFF, 0xFE, 5]);
        assert_eq!(fields.u8(), Ok(1));
        assert_eq!(fields.i8(), Ok(-1));
        assert_eq!(fields.u16(), Ok(0x1234));
        assert_eq!(fields.i32(), Ok(-2));
        assert_eq!(fields.clone().u32(), Err(Error::UnexpectedEof));
        assert_eq!(fields.rest(), [5]);
    }
}
