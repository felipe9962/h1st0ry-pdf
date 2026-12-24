//! Wide MSB-first bit reader with fast 32-bit refill and EOL/RTC scanning.

/// Result of probing for an EOL (`>= 11` zero bits followed by a `1` bit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EolProbe {
    /// Consumed `>= 11` zero bits followed by a `1` bit.
    Found,
    /// Encountered a `1` bit before seeing 11 zeros (cursor left untouched).
    NotEol,
    /// Reached end of stream while seeing only `0` bits (0 or more zeros).
    AllZerosToEof,
}

/// MSB-first bit reader over an input byte slice.
///
/// Invariant: the `bits` valid bits reside in the top (most-significant) `bits` positions
/// of `buf`, and all lower `64 - bits` bits of `buf` are zero.
#[derive(Clone, Copy)]
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    pub(crate) buf: u64,
    pub(crate) bits: u32,
}

impl<'a> BitReader<'a> {
    #[inline]
    pub(crate) fn new(data: &'a [u8]) -> Self {
        let mut reader = Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        };
        reader.refill();
        reader
    }

    /// Ensures `self.bits >= 32` whenever at least 4 bytes remain in `data`.
    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        if self.bits <= 32 {
            if let Some(chunk) = self.data.get(self.pos..self.pos + 4) {
                let word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                self.buf |= (word as u64) << (32 - self.bits);
                self.pos += 4;
                self.bits += 32;
            } else {
                self.refill_slow();
            }
        }
    }

    #[cold]
    fn refill_slow(&mut self) {
        while self.bits <= 56 && self.pos < self.data.len() {
            let b = self.data[self.pos];
            self.buf |= (b as u64) << (56 - self.bits);
            self.pos += 1;
            self.bits += 8;
        }
    }

    /// Peeks the top `n` bits (`1 <= n <= 32`), zero-padded on the right if near EOF.
    #[inline(always)]
    pub(crate) fn peek(&self, n: u32) -> usize {
        debug_assert!((1..=32).contains(&n));
        (self.buf >> (64 - n)) as usize
    }

    /// Consumes `n` bits (`0 <= n <= self.bits`).
    #[inline(always)]
    pub(crate) fn consume(&mut self, n: u32) {
        debug_assert!(n <= self.bits);
        if n == 64 {
            self.buf = 0;
        } else {
            self.buf <<= n;
        }
        self.bits -= n;
    }

    /// Reads and consumes a single bit, returning `None` at EOF.
    #[inline(always)]
    pub(crate) fn read_bit(&mut self) -> Option<bool> {
        if self.bits == 0 {
            self.refill();
            if self.bits == 0 {
                return None;
            }
        }
        let bit = (self.buf as i64) < 0;
        self.buf <<= 1;
        self.bits -= 1;
        Some(bit)
    }

    /// Advances to the next byte boundary (skips 0..=7 bits).
    #[inline(always)]
    pub(crate) fn align_to_byte(&mut self) {
        // Because `pos * 8` is a multiple of 8, `bit_pos % 8 == (-bits) % 8`,
        // so `bits & 7` is the exact distance to the next byte boundary.
        let rem = self.bits & 7;
        if rem != 0 {
            self.consume(rem);
        }
    }

    /// Consumes all consecutive leading zero bits until a `1` bit or EOF is reached.
    /// Returns `(zeros_consumed, found_one)`. If `found_one` is `true`, the terminating
    /// `1` bit is NOT yet consumed.
    #[inline]
    fn count_and_consume_zeros(&mut self) -> (u64, bool) {
        let mut total_zeros = 0u64;
        loop {
            if self.bits == 0 {
                self.refill();
                if self.bits == 0 {
                    return (total_zeros, false);
                }
            }
            let z = self.buf.leading_zeros().min(self.bits);
            total_zeros += z as u64;
            if z < self.bits {
                // Next bit after `z` zeros is guaranteed to be `1`.
                self.consume(z);
                return (total_zeros, true);
            }
            self.consume(z);
        }
    }

    /// After seeing a 12-zero `Fill` prefix (not yet consumed or partially consumed),
    /// skips remaining zeros and consumes the terminating `1` bit of the EOL.
    /// Returns `true` if a `1` bit was found (complete EOL), or `false` if EOF was reached.
    pub(crate) fn skip_fill_to_eol(&mut self) -> bool {
        let (_zeros, found_one) = self.count_and_consume_zeros();
        if found_one {
            self.consume(1);
            true
        } else {
            false
        }
    }

    /// Checks whether the stream currently starts with an EOL (`>= 11` zeros + `1`).
    /// Consumes the EOL iff `EolProbe::Found` is returned; leaves `self` unchanged otherwise.
    pub(crate) fn try_consume_eol(&mut self) -> EolProbe {
        let mut probe = *self;
        let (zeros, found_one) = probe.count_and_consume_zeros();
        if !found_one {
            return EolProbe::AllZerosToEof;
        }
        if zeros >= 11 {
            probe.consume(1);
            *self = probe;
            EolProbe::Found
        } else {
            EolProbe::NotEol
        }
    }

    /// Scans forward from the current position until the next EOL (`>= 11` zeros + `1`)
    /// is found and consumed. Returns `true` if an EOL was found, or `false` if EOF was reached.
    pub(crate) fn resync_to_eol(&mut self) -> bool {
        let mut consecutive_zeros = 0u32;
        loop {
            if self.bits == 0 {
                self.refill();
                if self.bits == 0 {
                    return false;
                }
            }
            let z = self.buf.leading_zeros().min(self.bits);
            if z > 0 {
                consecutive_zeros = consecutive_zeros.saturating_add(z);
                self.consume(z);
                if self.bits == 0 {
                    continue;
                }
            }
            // Now the top bit of `self.buf` is guaranteed to be `1`.
            self.consume(1);
            if consecutive_zeros >= 11 {
                return true;
            }
            consecutive_zeros = 0;
        }
    }

    /// Counts consecutive EOLs (without tag bits) starting at the current cursor without
    /// advancing `self`. Returns `(eol_count, ended_at_eof)` where `eol_count` is capped at `limit`.
    pub(crate) fn probe_consecutive_eols(&self, limit: u32) -> (u32, bool) {
        let mut probe = *self;
        let mut count = 0u32;
        while count < limit {
            match probe.try_consume_eol() {
                EolProbe::Found => count += 1,
                EolProbe::AllZerosToEof => return (count, true),
                EolProbe::NotEol => return (count, false),
            }
        }
        (count, false)
    }

    /// Counts consecutive `(EOL + 1-bit tag)` sequences (used for G3 2D RTC) without advancing `self`.
    /// Returns `(count, ended_at_eof)` where `count` is capped at `limit`.
    pub(crate) fn probe_consecutive_eols_2d(&self, limit: u32) -> (u32, bool) {
        let mut probe = *self;
        let mut count = 0u32;
        while count < limit {
            match probe.try_consume_eol() {
                EolProbe::Found => {
                    if probe.read_bit().is_none() {
                        return (count + 1, true);
                    }
                    count += 1;
                }
                EolProbe::AllZerosToEof => return (count, true),
                EolProbe::NotEol => return (count, false),
            }
        }
        (count, false)
    }
}
