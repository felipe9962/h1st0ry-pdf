//! 64-bit LSB-first bitstream reader for RFC 7932.

/// Bitstream reader backed by a 64-bit accumulator.
///
/// Invariant: the lowest `nbits` bits of `buf` are valid unread bits from `data`, all bits at
/// positions `>= nbits` in `buf` are zero, and `end_byte` is the byte index immediately past the
/// last byte loaded into `buf` (so `(nbits + 7) >> 3 <= end_byte <= data.len()`).
pub struct BitReader<'a> {
    data: &'a [u8],
    end_byte: usize,
    pub(crate) buf: u64,
    pub(crate) nbits: u32,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        let mut r = Self {
            data,
            end_byte: 0,
            buf: 0,
            nbits: 0,
        };
        r.refill();
        r
    }

    /// Refills `buf` to at least 57 bits when 8 bytes remain in `data`, or loads all remaining
    /// bytes near EOF.
    #[inline(always)]
    pub fn refill(&mut self) {
        let cur = self.end_byte - ((self.nbits as usize + 7) >> 3);
        if self.data.len() - cur >= 8 {
            let bit_off = self.nbits.wrapping_neg() & 7;
            let word = u64::from_le_bytes(self.data[cur..cur + 8].try_into().unwrap());
            self.buf = word >> bit_off;
            self.nbits = 64 - bit_off;
            self.end_byte = cur + 8;
        } else {
            self.refill_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn refill_slow(&mut self) {
        while self.nbits <= 56 && self.end_byte < self.data.len() {
            self.buf |= (self.data[self.end_byte] as u64) << self.nbits;
            self.nbits += 8;
            self.end_byte += 1;
        }
    }

    /// Exact number of bits consumed since the start of the stream (for progress checks).
    #[inline(always)]
    pub fn bit_pos(&self) -> usize {
        self.end_byte.wrapping_mul(8).wrapping_sub(self.nbits as usize)
    }

    /// Reads an unsigned integer of `n` bits (`0..=24`), LSB first.
    #[inline(always)]
    pub fn read_bits(&mut self, n: u32) -> Result<u32, ()> {
        debug_assert!(n <= 24);
        if self.nbits < n {
            self.refill();
            if self.nbits < n {
                return Err(());
            }
        }
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.nbits -= n;
        Ok(v)
    }

    /// Reads `n` bits (`0..=24`) when the caller already verified `self.nbits >= n`.
    #[inline(always)]
    pub fn read_bits_avail(&mut self, n: u32) -> u32 {
        debug_assert!(n <= 24 && self.nbits >= n);
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.nbits -= n;
        v
    }

    /// Reads 1 bit.
    #[inline(always)]
    pub fn read_bit(&mut self) -> Result<u32, ()> {
        self.read_bits(1)
    }

    /// Advances to the next byte boundary, rejecting non-zero padding bits (RFC 7932 §9.2–9.3).
    #[inline]
    pub fn align_to_byte(&mut self) -> Result<(), ()> {
        let skip = self.nbits & 7;
        if skip != 0 {
            if (self.buf & ((1u64 << skip) - 1)) != 0 {
                return Err(());
            }
            self.buf >>= skip;
            self.nbits -= skip;
        }
        Ok(())
    }

    /// Current byte index; caller must have just called `align_to_byte`.
    #[inline]
    fn byte_pos_aligned(&self) -> usize {
        debug_assert!(self.nbits & 7 == 0);
        self.end_byte - ((self.nbits as usize) >> 3)
    }

    /// Skips `count` raw bytes after `align_to_byte`, failing if fewer bytes remain.
    pub fn skip_aligned_bytes(&mut self, count: usize) -> Result<(), ()> {
        let cur = self.byte_pos_aligned();
        if count > self.data.len() - cur {
            return Err(());
        }
        self.end_byte = cur + count;
        self.buf = 0;
        self.nbits = 0;
        self.refill();
        Ok(())
    }

    /// Takes up to `count` raw bytes after `align_to_byte`. Returns `(bytes, complete)`.
    pub fn take_aligned_bytes(&mut self, count: usize) -> (&'a [u8], bool) {
        let cur = self.byte_pos_aligned();
        let avail = self.data.len() - cur;
        let take = count.min(avail);
        let slice = &self.data[cur..cur + take];
        self.end_byte = cur + take;
        self.buf = 0;
        self.nbits = 0;
        self.refill();
        (slice, take == count)
    }

    /// Decodes `WBITS` (`10..=24`) from the stream header (RFC 7932 §9.1).
    /// Rejects the reserved bit pattern `0010001` (large-window extension).
    pub fn read_wbits(&mut self) -> Result<u32, ()> {
        if self.read_bit()? == 0 {
            return Ok(16);
        }
        let n = self.read_bits(3)?;
        if n != 0 {
            return Ok(17 + n);
        }
        let m = self.read_bits(3)?;
        match m {
            0 => Ok(17),
            1 => Err(()),
            _ => Ok(8 + m),
        }
    }

    /// Decodes the 1..11-bit variable-length integer `1..=256` used for `NBLTYPESx` and `NTREESx`
    /// (RFC 7932 §9.2).
    pub fn read_var_u8(&mut self) -> Result<usize, ()> {
        if self.read_bit()? == 0 {
            return Ok(1);
        }
        let nbits = self.read_bits(3)?;
        let extra = if nbits == 0 { 0 } else { self.read_bits(nbits)? };
        Ok(1 + (1usize << nbits) + extra as usize)
    }

    /// Decodes `RLEMAX` (`0..=16`) for a context map (RFC 7932 §7.3).
    pub fn read_rlemax(&mut self) -> Result<usize, ()> {
        if self.read_bit()? == 0 {
            return Ok(0);
        }
        Ok(self.read_bits(4)? as usize + 1)
    }
}
