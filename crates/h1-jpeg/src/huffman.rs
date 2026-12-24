//! Canonical Huffman tables (fast 10-bit LUT + 16-bit fallback) and a wide 64-bit
//! JPEG entropy bit reader with SWAR unstuffed refill and marker/RST handling.

use crate::Error;
use crate::marker::{
    STD_AC_CHROMA_BITS, STD_AC_CHROMA_VALS, STD_AC_LUMA_BITS, STD_AC_LUMA_VALS,
    STD_DC_CHROMA_BITS, STD_DC_CHROMA_VALS, STD_DC_LUMA_BITS, STD_DC_LUMA_VALS,
};

const FAST_BITS: usize = 10;
const FAST_SIZE: usize = 1 << FAST_BITS;

/// A compiled canonical JPEG Huffman decoding table.
#[derive(Clone)]
pub struct HuffmanTable {
    /// Entry format: `(code_len as u16) << 8 | (symbol as u16)`, or `0` for slow path / invalid.
    fast_lut: [u16; FAST_SIZE],
    /// Combined fast-AC table for sequential decoding when `huff_len + cat <= FAST_BITS`.
    /// Layout:
    /// - `0`: slow path (fallback to `fast_lut` / `decode_slow`)
    /// - bits `24..32`: total bits consumed (`1..=FAST_BITS`)
    /// - bits `16..24`: zero run (`0..=15`), or `0xFF` for EOB (`sym == 0x00`), or `0xFE` for ZRL (`sym == 0xF0`)
    /// - bits `0..16`: pre-extended signed AC value as `i16` bit pattern
    fast_ac: [u32; FAST_SIZE],
    /// Left-aligned 16-bit exclusive upper bound for each length `1..=16` (index 0 unused).
    max_code_16: [u32; 17],
    /// `first_symbol_index - first_code` for each length `1..=16`.
    val_offset: [i32; 17],
    /// Symbol values in canonical order.
    symbols: [u8; 256],
}

impl HuffmanTable {
    /// Builds a Huffman table from ITU-T T.81 `BITS[1..=16]` and `HUFFVAL` slice.
    pub fn build(bits: &[u8; 16], vals: &[u8]) -> Result<Self, Error> {
        let total: usize = bits.iter().map(|&b| usize::from(b)).sum();
        if total > 256 || total != vals.len() {
            return Err(Error::InvalidFormat("invalid Huffman symbol count"));
        }

        let mut fast_lut = [0u16; FAST_SIZE];
        let mut fast_ac = [0u32; FAST_SIZE];
        let mut max_code_16 = [0u32; 17];
        let mut val_offset = [0i32; 17];
        let mut symbols = [0u8; 256];
        symbols[..total].copy_from_slice(vals);

        let mut code: u32 = 0;
        let mut sym_idx: usize = 0;

        for len in 1..=16usize {
            let count = usize::from(bits[len - 1]);
            let next_code = code + count as u32;
            if next_code > (1u32 << len) {
                return Err(Error::InvalidFormat("Huffman code space overflow"));
            }

            if count > 0 {
                val_offset[len] = (sym_idx as i32) - (code as i32);
                if len <= FAST_BITS {
                    let shift = FAST_BITS - len;
                    let fill_count = 1usize << shift;
                    for i in 0..count {
                        let sym = symbols[sym_idx + i];
                        let entry = ((len as u16) << 8) | u16::from(sym);
                        let base = ((code as usize) + i) << shift;
                        for entry_slot in &mut fast_lut[base..base + fill_count] {
                            *entry_slot = entry;
                        }

                        // Populate combined fast_ac table when huff_len + cat <= FAST_BITS.
                        let run = sym >> 4;
                        let cat = usize::from(sym & 0x0F);
                        if sym == 0x00 {
                            let packed = ((len as u32) << 24) | (0xFFu32 << 16);
                            fast_ac[base..base + fill_count].fill(packed);
                        } else if sym == 0xF0 {
                            let packed = ((len as u32) << 24) | (0xFEu32 << 16);
                            fast_ac[base..base + fill_count].fill(packed);
                        } else if cat > 0 && len + cat <= FAST_BITS {
                            let total_bits = (len + cat) as u32;
                            let rem_shift = FAST_BITS - (len + cat);
                            let rem_fill = 1usize << rem_shift;
                            let vt = 1u32 << (cat - 1);
                            for v in 0u32..(1u32 << cat) {
                                let ext = if v < vt {
                                    (v as i32) + ((-1i32 << cat) + 1)
                                } else {
                                    v as i32
                                } as i16;
                                let packed = (total_bits << 24)
                                    | (u32::from(run) << 16)
                                    | u32::from(ext as u16);
                                let sub_base = base + ((v as usize) << rem_shift);
                                fast_ac[sub_base..sub_base + rem_fill].fill(packed);
                            }
                        }
                    }
                }
            }

            max_code_16[len] = next_code << (16 - len);
            sym_idx += count;
            code = next_code << 1;
        }

        Ok(Self {
            fast_lut,
            fast_ac,
            max_code_16,
            val_offset,
            symbols,
        })
    }

    /// Parses a DHT segment payload (which may contain multiple tables) into `dc_tables` / `ac_tables`.
    pub fn parse_dht(
        payload: &[u8],
        dc_tables: &mut [Option<HuffmanTable>; 4],
        ac_tables: &mut [Option<HuffmanTable>; 4],
    ) -> Result<(), Error> {
        let mut p = 0;
        while p < payload.len() {
            if p + 17 > payload.len() {
                return Err(Error::InvalidFormat("truncated DHT header"));
            }
            let tc_th = payload[p];
            p += 1;
            let tc = tc_th >> 4;
            let th = (tc_th & 0x0F) as usize;
            if tc > 1 || th > 3 {
                return Err(Error::InvalidFormat("invalid DHT class or table id"));
            }
            let mut bits = [0u8; 16];
            bits.copy_from_slice(&payload[p..p + 16]);
            p += 16;

            let total: usize = bits.iter().map(|&b| usize::from(b)).sum();
            if total > 256 || p + total > payload.len() {
                return Err(Error::InvalidFormat("truncated DHT symbol list"));
            }
            let table = Self::build(&bits, &payload[p..p + total])?;
            p += total;

            if tc == 0 {
                dc_tables[th] = Some(table);
            } else {
                ac_tables[th] = Some(table);
            }
        }
        Ok(())
    }

    /// Populates standard ITU-T T.81 Annex K Huffman tables into slots 0 and 1.
    pub fn install_standard_tables(
        dc_tables: &mut [Option<HuffmanTable>; 4],
        ac_tables: &mut [Option<HuffmanTable>; 4],
    ) {
        if dc_tables[0].is_none() {
            dc_tables[0] = HuffmanTable::build(&STD_DC_LUMA_BITS, &STD_DC_LUMA_VALS).ok();
        }
        if dc_tables[1].is_none() {
            dc_tables[1] = HuffmanTable::build(&STD_DC_CHROMA_BITS, &STD_DC_CHROMA_VALS).ok();
        }
        if ac_tables[0].is_none() {
            ac_tables[0] = HuffmanTable::build(&STD_AC_LUMA_BITS, &STD_AC_LUMA_VALS).ok();
        }
        if ac_tables[1].is_none() {
            ac_tables[1] = HuffmanTable::build(&STD_AC_CHROMA_BITS, &STD_AC_CHROMA_VALS).ok();
        }
    }

    #[inline(always)]
    fn decode_slow(&self, peek16: u32) -> Option<(u8, u8)> {
        if peek16 >= self.max_code_16[16] {
            return None;
        }
        for len in (FAST_BITS + 1)..=16 {
            if peek16 < self.max_code_16[len] {
                let code = peek16 >> (16 - len);
                let idx = (code as i32 + self.val_offset[len]) as usize;
                return Some((self.symbols[idx], len as u8));
            }
        }
        None
    }
}

/// Reason why entropy decoding paused or stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntropyStop {
    /// End of data or unexpected marker encountered before required bits were available.
    TruncatedOrMarker,
    /// Invalid Huffman code or invalid coefficient index/category in entropy data.
    Corrupt,
}

/// Wide 64-bit MSB-first JPEG entropy bit reader.
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
    marker: Option<u8>,
    eof: bool,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8], start_pos: usize) -> Self {
        Self {
            data,
            pos: start_pos.min(data.len()),
            buf: 0,
            bits: 0,
            marker: None,
            eof: start_pos >= data.len(),
        }
    }

    #[inline]
    pub fn pos(&self) -> usize {
        self.pos
    }

    #[inline]
    pub fn marker(&self) -> Option<u8> {
        self.marker
    }

    #[inline]
    pub fn put_back_marker(&mut self, m: u8) {
        self.marker = Some(m);
    }

    #[inline]
    pub fn discard_bits(&mut self) {
        self.buf = 0;
        self.bits = 0;
    }

    /// Ensures `self.bits` is refilled as much as possible (up to 57..=64 bits when data is available).
    #[inline(always)]
    pub fn refill(&mut self) {
        if self.bits > 32 || self.eof || self.marker.is_some() {
            return;
        }
        // Fast path: load 8 bytes at once if none of them is 0xFF.
        if let Some(slice) = self.data.get(self.pos..self.pos + 8) {
            let chunk: [u8; 8] = slice.try_into().unwrap();
            let word = u64::from_be_bytes(chunk);
            let has_ff = (!word).wrapping_sub(0x0101_0101_0101_0101) & word & 0x8080_8080_8080_8080;
            if has_ff == 0 {
                let avail_bytes = ((64 - self.bits) >> 3) as usize;
                let keep_bits = (avail_bytes as u32) * 8;
                let shifted = if avail_bytes == 8 {
                    word
                } else {
                    (word >> (64 - keep_bits)) << (64 - keep_bits - self.bits)
                };
                self.buf |= shifted;
                self.bits += keep_bits;
                self.pos += avail_bytes;
                return;
            }
        }
        self.refill_slow();
    }

    #[cold]
    fn refill_slow(&mut self) {
        while self.bits <= 56 {
            if self.pos >= self.data.len() {
                self.eof = true;
                return;
            }
            let b = self.data[self.pos];
            self.pos += 1;
            if b == 0xFF {
                loop {
                    if self.pos >= self.data.len() {
                        self.eof = true;
                        return;
                    }
                    let next = self.data[self.pos];
                    self.pos += 1;
                    if next == 0x00 {
                        self.buf |= 0xFFu64 << (56 - self.bits);
                        self.bits += 8;
                        break;
                    } else if next != 0xFF {
                        self.marker = Some(next);
                        return;
                    }
                }
            } else {
                self.buf |= u64::from(b) << (56 - self.bits);
                self.bits += 8;
            }
        }
    }

    /// Decodes one Huffman symbol from `table`.
    #[inline(always)]
    pub fn decode_huffman(&mut self, table: &HuffmanTable) -> Result<u8, EntropyStop> {
        if self.bits < 16 {
            self.refill();
        }
        let peek_fast = (self.buf >> (64 - FAST_BITS)) as usize;
        let entry = table.fast_lut[peek_fast];
        if entry != 0 {
            let len = (entry >> 8) as u32;
            if len > self.bits {
                return Err(EntropyStop::TruncatedOrMarker);
            }
            self.buf <<= len;
            self.bits -= len;
            return Ok((entry & 0xFF) as u8);
        }
        let peek16 = (self.buf >> 48) as u32;
        if let Some((sym, len)) = table.decode_slow(peek16) {
            let len32 = u32::from(len);
            if len32 > self.bits {
                return Err(EntropyStop::TruncatedOrMarker);
            }
            self.buf <<= len32;
            self.bits -= len32;
            Ok(sym)
        } else if self.bits < 16 && (self.eof || self.marker.is_some()) {
            Err(EntropyStop::TruncatedOrMarker)
        } else {
            Err(EntropyStop::Corrupt)
        }
    }

    /// Reads `n` bits (`0 <= n <= 16`) as an unsigned integer.
    #[inline(always)]
    pub fn read_bits(&mut self, n: u32) -> Result<u32, EntropyStop> {
        if n == 0 {
            return Ok(0);
        }
        if self.bits < n {
            self.refill();
            if self.bits < n {
                return Err(EntropyStop::TruncatedOrMarker);
            }
        }
        let val = (self.buf >> (64 - n)) as u32;
        self.buf <<= n;
        self.bits -= n;
        Ok(val)
    }

    /// Reads 1 bit (0 or 1).
    #[inline(always)]
    pub fn read_bit(&mut self) -> Result<u32, EntropyStop> {
        if self.bits == 0 {
            self.refill();
            if self.bits == 0 {
                return Err(EntropyStop::TruncatedOrMarker);
            }
        }
        let val = (self.buf >> 63) as u32;
        self.buf <<= 1;
        self.bits -= 1;
        Ok(val)
    }

    /// Reads `n` bits (`1 <= n <= 15`) and sign-extends per ITU-T T.81 Figure F.12.
    #[inline(always)]
    pub fn receive_extend(&mut self, n: u32) -> Result<i32, EntropyStop> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.read_bits(n)?;
        let vt = 1u32 << (n - 1);
        if v < vt {
            Ok((v as i32) + ((-1i32 << n) + 1))
        } else {
            Ok(v as i32)
        }
    }

    /// Fast combined Huffman decode + receive_extend for sequential DC decoding.
    /// Validates the full DC symbol (not just low nibble) against `max_cat`.
    #[inline(always)]
    pub fn decode_dc(
        &mut self,
        table: &HuffmanTable,
        max_cat: u32,
    ) -> Result<i32, EntropyStop> {
        if self.bits < 32 {
            self.refill();
        }
        let peek_fast = (self.buf >> (64 - FAST_BITS)) as usize;
        let entry = table.fast_lut[peek_fast];
        let (sym, len) = if entry != 0 {
            ((entry & 0xFF) as u8, (entry >> 8) as u32)
        } else {
            let peek16 = (self.buf >> 48) as u32;
            match table.decode_slow(peek16) {
                Some((s, l)) => (s, u32::from(l)),
                None => {
                    return if self.bits < 16 && (self.eof || self.marker.is_some()) {
                        Err(EntropyStop::TruncatedOrMarker)
                    } else {
                        Err(EntropyStop::Corrupt)
                    };
                }
            }
        };
        if len > self.bits {
            return Err(EntropyStop::TruncatedOrMarker);
        }
        self.buf <<= len;
        self.bits -= len;

        let cat = u32::from(sym);
        if cat == 0 {
            return Ok(0);
        }
        if cat > max_cat {
            return Err(EntropyStop::Corrupt);
        }
        if self.bits < cat {
            self.refill();
            if self.bits < cat {
                return Err(EntropyStop::TruncatedOrMarker);
            }
        }
        let v = (self.buf >> (64 - cat)) as u32;
        self.buf <<= cat;
        self.bits -= cat;
        let vt = 1u32 << (cat - 1);
        if v < vt {
            Ok((v as i32) + ((-1i32 << cat) + 1))
        } else {
            Ok(v as i32)
        }
    }

    /// Decodes one sequential AC token using the combined fast-AC table (1 lookup for
    /// EOB, ZRL, and all `(run, val)` tokens with `huff_len + cat <= 10`).
    /// Returns:
    /// - `Ok((0xFF, 0))` for EOB
    /// - `Ok((0xFE, 0))` for ZRL (16 zeros)
    /// - `Ok((run, val))` (`run in 0..=15`) for a non-zero coefficient
    #[inline(always)]
    pub fn decode_ac_fast(&mut self, table: &HuffmanTable) -> Result<(u8, i32), EntropyStop> {
        if self.bits < 32 {
            self.refill();
        }
        let peek_fast = (self.buf >> (64 - FAST_BITS)) as usize;
        let packed = table.fast_ac[peek_fast];
        if packed != 0 {
            let total_bits = packed >> 24;
            if total_bits <= self.bits {
                self.buf <<= total_bits;
                self.bits -= total_bits;
                let tag = ((packed >> 16) & 0xFF) as u8;
                let val = i32::from(packed as i16);
                return Ok((tag, val));
            }
            return Err(EntropyStop::TruncatedOrMarker);
        }
        self.decode_ac_slow(table, peek_fast)
    }

    #[cold]
    fn decode_ac_slow(
        &mut self,
        table: &HuffmanTable,
        peek_fast: usize,
    ) -> Result<(u8, i32), EntropyStop> {
        let entry = table.fast_lut[peek_fast];
        let (sym, len) = if entry != 0 {
            ((entry & 0xFF) as u8, (entry >> 8) as u32)
        } else {
            let peek16 = (self.buf >> 48) as u32;
            match table.decode_slow(peek16) {
                Some((s, l)) => (s, u32::from(l)),
                None => {
                    return if self.bits < 16 && (self.eof || self.marker.is_some()) {
                        Err(EntropyStop::TruncatedOrMarker)
                    } else {
                        Err(EntropyStop::Corrupt)
                    };
                }
            }
        };
        if len > self.bits {
            return Err(EntropyStop::TruncatedOrMarker);
        }
        self.buf <<= len;
        self.bits -= len;

        if sym == 0x00 {
            return Ok((0xFF, 0));
        }
        if sym == 0xF0 {
            return Ok((0xFE, 0));
        }
        let cat = u32::from(sym & 0x0F);
        if cat == 0 {
            return Err(EntropyStop::Corrupt);
        }
        if self.bits < cat {
            self.refill();
            if self.bits < cat {
                return Err(EntropyStop::TruncatedOrMarker);
            }
        }
        let v = (self.buf >> (64 - cat)) as u32;
        self.buf <<= cat;
        self.bits -= cat;
        let vt = 1u32 << (cat - 1);
        let val = if v < vt {
            (v as i32) + ((-1i32 << cat) + 1)
        } else {
            v as i32
        };
        Ok((sym >> 4, val))
    }

    /// Synchronizes to the next marker in the stream (returning it without consuming it if
    /// already latched, or scanning forward in `data` after discarding buffered bits).
    pub fn next_marker_in_stream(&mut self) -> Option<u8> {
        self.discard_bits();
        if let Some(m) = self.marker.take() {
            return Some(m);
        }
        let m = crate::marker::next_marker(self.data, &mut self.pos);
        if m.is_none() {
            self.eof = true;
        }
        m
    }
}
