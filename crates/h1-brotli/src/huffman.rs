//! Canonical prefix code decoding and two-level lookup tables (RFC 7932 §3).

use crate::bitreader::BitReader;

/// Descriptor of one prefix tree stored inside a [`SymArena`].
#[derive(Clone, Copy, Default)]
pub struct TreeMeta {
    pub offset: u32,
    pub mask: u32,
}

/// Code-length alphabet order (RFC 7932 §3.5).
const CL_ORDER: [usize; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// 4-bit VLC table for code-length symbol bit lengths (`0..=5`) (RFC 7932 §3.5).
/// Each entry is `(value, bit_length)`.
const CL_LEN_VLC: [(u8, u8); 16] = [
    (0, 2), // 0000
    (4, 2), // 0001
    (3, 2), // 0010
    (2, 3), // 0011
    (0, 2), // 0100
    (4, 2), // 0101
    (3, 2), // 0110
    (1, 4), // 0111
    (0, 2), // 1000
    (4, 2), // 1001
    (3, 2), // 1010
    (2, 3), // 1011
    (0, 2), // 1100
    (4, 2), // 1101
    (3, 2), // 1110
    (5, 4), // 1111
];

/// Smallest bit width that can represent all symbols `0..alphabet_size` (`alphabet_size >= 2`).
#[inline]
fn alphabet_bits(alphabet_size: usize) -> u32 {
    debug_assert!(alphabet_size >= 2);
    usize::BITS - (alphabet_size - 1).leading_zeros()
}

/// Bit-reverses the low `len` (`1..=15`) bits of `code`.
#[inline(always)]
fn rev_bits(code: u32, len: u32) -> usize {
    (code.reverse_bits() >> (32 - len)) as usize
}

/// Decoded code lengths for a prefix code read from the bitstream.
enum ParsedCode {
    /// Single symbol with 0-bit code.
    Single(u16),
    /// Multiple symbols with non-zero code lengths in `lens[0..alphabet_size]` (Kraft sum == 32768).
    Lengths { max_len: usize },
}

/// Reads a simple or complex prefix code from `br` into `lens[0..alphabet_size]`.
fn parse_prefix_code(
    br: &mut BitReader<'_>,
    alphabet_size: usize,
    lens: &mut [u8],
) -> Result<ParsedCode, ()> {
    let hskip = br.read_bits(2)?;
    if hskip == 1 {
        parse_simple(br, alphabet_size, lens)
    } else {
        parse_complex(br, hskip as usize, alphabet_size, lens)
    }
}

/// Reads a simple prefix code (RFC 7932 §3.4).
fn parse_simple(
    br: &mut BitReader<'_>,
    alphabet_size: usize,
    lens: &mut [u8],
) -> Result<ParsedCode, ()> {
    let nsym = br.read_bits(2)? as usize + 1;
    let abits = alphabet_bits(alphabet_size);
    let mut syms = [0u16; 4];
    for i in 0..nsym {
        let s = br.read_bits(abits)? as usize;
        if s >= alphabet_size {
            return Err(());
        }
        for prev in &syms[..i] {
            if *prev as usize == s {
                return Err(());
            }
        }
        syms[i] = s as u16;
    }

    if nsym == 1 {
        return Ok(ParsedCode::Single(syms[0]));
    }

    lens[..alphabet_size].fill(0);
    let max_len = match nsym {
        2 => {
            lens[syms[0] as usize] = 1;
            lens[syms[1] as usize] = 1;
            1
        }
        3 => {
            lens[syms[0] as usize] = 1;
            lens[syms[1] as usize] = 2;
            lens[syms[2] as usize] = 2;
            2
        }
        4 => {
            let tree_select = br.read_bit()?;
            if tree_select == 0 {
                lens[syms[0] as usize] = 2;
                lens[syms[1] as usize] = 2;
                lens[syms[2] as usize] = 2;
                lens[syms[3] as usize] = 2;
                2
            } else {
                lens[syms[0] as usize] = 1;
                lens[syms[1] as usize] = 2;
                lens[syms[2] as usize] = 3;
                lens[syms[3] as usize] = 3;
                3
            }
        }
        _ => unreachable!(),
    };
    Ok(ParsedCode::Lengths { max_len })
}

/// Reads a complex prefix code (RFC 7932 §3.5).
fn parse_complex(
    br: &mut BitReader<'_>,
    hskip: usize,
    alphabet_size: usize,
    lens: &mut [u8],
) -> Result<ParsedCode, ()> {
    let mut cl_lens = [0u8; 18];
    let mut space = 32i32;
    let mut num_nonzero = 0usize;
    let mut single_cl_sym = 0u8;

    for &sym in &CL_ORDER[hskip..] {
        if br.nbits < 4 {
            br.refill();
        }
        let (val, bits) = CL_LEN_VLC[(br.buf as usize) & 0xf];
        if bits as u32 > br.nbits {
            return Err(());
        }
        br.buf >>= bits;
        br.nbits -= bits as u32;
        cl_lens[sym] = val;
        if val != 0 {
            num_nonzero += 1;
            single_cl_sym = sym as u8;
            space -= 32 >> val;
            if space <= 0 {
                break;
            }
        }
    }

    if num_nonzero == 0 || (num_nonzero >= 2 && space != 0) {
        return Err(());
    }

    // Build 5-bit flat lookup table for the code-length alphabet (max length is 5).
    let mut cl_table = [0u16; 32];
    if num_nonzero == 1 {
        cl_table.fill((single_cl_sym as u16) << 4);
    } else {
        let mut bl_count = [0u32; 6];
        for &l in &cl_lens {
            if l != 0 {
                bl_count[l as usize] += 1;
            }
        }
        let mut next_code = [0u32; 6];
        let mut code = 0u32;
        for bits in 1..=5 {
            code = (code + bl_count[bits - 1]) << 1;
            next_code[bits] = code;
        }
        for (sym, &l) in cl_lens.iter().enumerate() {
            if l == 0 {
                continue;
            }
            let lu = l as usize;
            let c = next_code[lu];
            next_code[lu] += 1;
            let rev = rev_bits(c, l as u32);
            let step = 1usize << lu;
            let entry = ((sym as u16) << 4) | (l as u16);
            let mut idx = rev;
            while idx < 32 {
                cl_table[idx] = entry;
                idx += step;
            }
        }
    }

    lens[..alphabet_size].fill(0);
    let mut symbol = 0usize;
    let mut prev_code_len = 8u8;
    let mut repeat = 0usize;
    let mut last_repeat_sym = 0u8;
    let mut sym_space = 32768i32;
    let mut max_len = 0usize;

    while symbol < alphabet_size && sym_space > 0 {
        if br.nbits < 8 {
            br.refill();
        }
        let entry = cl_table[(br.buf as usize) & 31];
        let bits = (entry & 0xf) as u32;
        if bits > br.nbits {
            return Err(());
        }
        br.buf >>= bits;
        br.nbits -= bits;
        let code_len = (entry >> 4) as u8;

        if code_len < 16 {
            lens[symbol] = code_len;
            symbol += 1;
            repeat = 0;
            last_repeat_sym = 0;
            if code_len != 0 {
                prev_code_len = code_len;
                sym_space -= 32768 >> code_len;
                if code_len as usize > max_len {
                    max_len = code_len as usize;
                }
            }
        } else if code_len == 16 {
            let extra = br.read_bits(2)? as usize;
            let (old_repeat, new_repeat) = if last_repeat_sym == 16 {
                (repeat, ((repeat - 2) << 2) + extra + 3)
            } else {
                (0, extra + 3)
            };
            let delta = new_repeat - old_repeat;
            if symbol + delta > alphabet_size {
                return Err(());
            }
            lens[symbol..symbol + delta].fill(prev_code_len);
            symbol += delta;
            sym_space -= (delta as i32) * (32768 >> prev_code_len);
            if prev_code_len as usize > max_len {
                max_len = prev_code_len as usize;
            }
            repeat = new_repeat;
            last_repeat_sym = 16;
        } else {
            let extra = br.read_bits(3)? as usize;
            let (old_repeat, new_repeat) = if last_repeat_sym == 17 {
                (repeat, ((repeat - 2) << 3) + extra + 3)
            } else {
                (0, extra + 3)
            };
            let delta = new_repeat - old_repeat;
            if symbol + delta > alphabet_size {
                return Err(());
            }
            symbol += delta;
            repeat = new_repeat;
            last_repeat_sym = 17;
        }
    }

    if sym_space != 0 {
        return Err(());
    }
    Ok(ParsedCode::Lengths { max_len })
}

/// Compact `u16`-entry arena for literal prefix trees (alphabet size 256, fixed 8-bit root table).
///
/// Every tree's root table occupies 256 entries, so lookups need only a `u32` base offset and the
/// constant mask `0xff`.
///
/// Entry encoding:
/// - Leaf (primary `0..=8`, subtable `9..=15`): `(sym << 4) | total_bits`
/// - Subtable link (`9..=15` in primary): `((rel_offset >> 1) << 4) | (8 + sub_bits)`
///   where `rel_offset` is always even and `<= 4224`, so `rel_offset >> 1 < 4096`.
pub struct LitArena {
    table: Vec<u16>,
}

impl LitArena {
    const ROOT_BITS: usize = 8;
    const ROOT_SIZE: usize = 1 << Self::ROOT_BITS;

    pub fn new() -> Self {
        Self { table: Vec::new() }
    }

    pub fn clear(&mut self) {
        self.table.clear();
    }

    pub fn read_tree(&mut self, br: &mut BitReader<'_>) -> Result<u32, ()> {
        let mut lens = [0u8; 256];
        match parse_prefix_code(br, 256, &mut lens)? {
            ParsedCode::Single(sym) => {
                let offset = self.table.len() as u32;
                self.table.resize(self.table.len() + Self::ROOT_SIZE, sym << 4);
                Ok(offset)
            }
            ParsedCode::Lengths { max_len } => Ok(self.build(&lens, max_len)),
        }
    }

    fn build(&mut self, lens: &[u8; 256], max_len: usize) -> u32 {
        let mut bl_count = [0u32; 16];
        for &l in lens {
            if l != 0 {
                bl_count[l as usize] += 1;
            }
        }
        let mut offs = [0usize; 16];
        let mut total = 0usize;
        for bits in 1..=max_len {
            offs[bits] = total;
            total += bl_count[bits] as usize;
        }
        let mut sorted = [0u16; 256];
        for (sym, &l) in lens.iter().enumerate() {
            if l != 0 {
                let lu = l as usize;
                sorted[offs[lu]] = sym as u16;
                offs[lu] += 1;
            }
        }

        let offset = self.table.len();
        self.table.resize(offset + Self::ROOT_SIZE, 0);

        let direct_max = max_len.min(Self::ROOT_BITS);
        let mut code = 0u32;
        let mut pos = 0usize;
        for len in 1..=direct_max {
            let cnt = bl_count[len] as usize;
            let step = 1usize << len;
            for _ in 0..cnt {
                let sym = sorted[pos];
                pos += 1;
                let entry = (sym << 4) | (len as u16);
                let mut idx = rev_bits(code, len as u32);
                while idx < Self::ROOT_SIZE {
                    self.table[offset + idx] = entry;
                    idx += step;
                }
                code += 1;
            }
            code <<= 1;
        }

        if max_len <= Self::ROOT_BITS {
            return offset as u32;
        }

        let long_code_start = code;
        let long_pos_start = pos;
        let mut sub_max = [0u8; 256];
        for len in (Self::ROOT_BITS + 1)..=max_len {
            let cnt = bl_count[len] as usize;
            let shift = len - Self::ROOT_BITS;
            for _ in 0..cnt {
                let p = rev_bits(code >> shift, Self::ROOT_BITS as u32);
                sub_max[p] = len as u8;
                code += 1;
            }
            code <<= 1;
        }

        let mut sub_off = [0usize; 256];
        for p in 0..Self::ROOT_SIZE {
            let m = sub_max[p] as usize;
            if m > Self::ROOT_BITS {
                let sub_bits = m - Self::ROOT_BITS;
                let so = self.table.len();
                let rel = so - offset;
                debug_assert!(rel & 1 == 0 && (rel >> 1) < 4096);
                sub_off[p] = so;
                self.table.resize(so + (1usize << sub_bits), 0);
                self.table[offset + p] =
                    (((rel >> 1) as u16) << 4) | ((Self::ROOT_BITS + sub_bits) as u16);
            }
        }

        code = long_code_start;
        pos = long_pos_start;
        for len in (Self::ROOT_BITS + 1)..=max_len {
            let cnt = bl_count[len] as usize;
            let shift = len - Self::ROOT_BITS;
            let rem_mask = (1u32 << shift) - 1;
            let step = 1usize << shift;
            for _ in 0..cnt {
                let sym = sorted[pos];
                pos += 1;
                let p = rev_bits(code >> shift, Self::ROOT_BITS as u32);
                let sub_size = 1usize << (sub_max[p] as usize - Self::ROOT_BITS);
                let entry = (sym << 4) | (len as u16);
                let mut idx = rev_bits(code & rem_mask, shift as u32);
                let base = sub_off[p];
                while idx < sub_size {
                    self.table[base + idx] = entry;
                    idx += step;
                }
                code += 1;
            }
            code <<= 1;
        }

        offset as u32
    }

    /// Decodes a literal when the caller already guaranteed `br.nbits >= 15`.
    #[inline(always)]
    pub fn decode_fast(&self, br: &mut BitReader<'_>, offset: u32) -> u8 {
        debug_assert!(br.nbits >= 15);
        let entry = self.table[offset as usize + ((br.buf as usize) & 0xff)];
        let bits = (entry & 0xf) as u32;
        if bits <= 8 {
            br.buf >>= bits;
            br.nbits -= bits;
            return (entry >> 4) as u8;
        }
        self.decode_sub_fast(br, offset as usize, entry)
    }

    #[cold]
    #[inline(never)]
    fn decode_sub_fast(&self, br: &mut BitReader<'_>, tree_offset: usize, entry: u16) -> u8 {
        let sub_bits = (entry & 0xf) - 8;
        let sub_off = tree_offset + (((entry >> 4) as usize) << 1);
        let sub_idx = ((br.buf >> 8) as usize) & ((1usize << sub_bits) - 1);
        let sub_entry = self.table[sub_off + sub_idx];
        let total_bits = (sub_entry & 0xf) as u32;
        br.buf >>= total_bits;
        br.nbits -= total_bits;
        (sub_entry >> 4) as u8
    }

    #[inline(always)]
    pub fn decode(&self, br: &mut BitReader<'_>, offset: u32) -> Result<u8, ()> {
        if br.nbits < 15 {
            br.refill();
        }
        let entry = self.table[offset as usize + ((br.buf as usize) & 0xff)];
        let bits = (entry & 0xf) as u32;
        if bits <= 8 {
            if bits > br.nbits {
                return Err(());
            }
            br.buf >>= bits;
            br.nbits -= bits;
            return Ok((entry >> 4) as u8);
        }
        self.decode_sub(br, offset as usize, entry)
    }

    #[cold]
    #[inline(never)]
    fn decode_sub(&self, br: &mut BitReader<'_>, tree_offset: usize, entry: u16) -> Result<u8, ()> {
        if br.nbits <= 8 {
            return Err(());
        }
        let sub_bits = (entry & 0xf) - 8;
        let sub_off = tree_offset + (((entry >> 4) as usize) << 1);
        let sub_idx = ((br.buf >> 8) as usize) & ((1usize << sub_bits) - 1);
        let sub_entry = self.table[sub_off + sub_idx];
        let total_bits = (sub_entry & 0xf) as u32;
        if total_bits > br.nbits {
            return Err(());
        }
        br.buf >>= total_bits;
        br.nbits -= total_bits;
        Ok((sub_entry >> 4) as u8)
    }
}

/// General `u32`-entry arena for prefix trees with alphabet size up to 704.
///
/// Entry encoding:
/// - Leaf (primary `0..=ROOT_BITS`, subtable `ROOT_BITS+1..=15`): `(sym << 8) | total_bits`
/// - Subtable link (`ROOT_BITS+1..=15` in primary): `(abs_sub_offset << 8) | (ROOT_BITS + sub_bits)`
pub struct SymArena<const ROOT_BITS: usize> {
    table: Vec<u32>,
}

impl<const ROOT_BITS: usize> SymArena<ROOT_BITS> {
    pub fn new() -> Self {
        const { assert!(ROOT_BITS <= 9) };
        Self { table: Vec::new() }
    }

    pub fn clear(&mut self) {
        self.table.clear();
    }

    pub fn read_tree(
        &mut self,
        br: &mut BitReader<'_>,
        alphabet_size: usize,
    ) -> Result<TreeMeta, ()> {
        debug_assert!(alphabet_size >= 2 && alphabet_size <= 704);
        let mut lens = [0u8; 704];
        match parse_prefix_code(br, alphabet_size, &mut lens)? {
            ParsedCode::Single(sym) => {
                let offset = self.table.len() as u32;
                self.table.push((sym as u32) << 8);
                Ok(TreeMeta { offset, mask: 0 })
            }
            ParsedCode::Lengths { max_len } => Ok(self.build(&lens[..alphabet_size], max_len)),
        }
    }

    fn build(&mut self, lens: &[u8], max_len: usize) -> TreeMeta {
        let mut bl_count = [0u32; 16];
        for &l in lens {
            if l != 0 {
                bl_count[l as usize] += 1;
            }
        }
        let mut offs = [0usize; 16];
        let mut total = 0usize;
        for bits in 1..=max_len {
            offs[bits] = total;
            total += bl_count[bits] as usize;
        }
        let mut sorted = [0u16; 704];
        for (sym, &l) in lens.iter().enumerate() {
            if l != 0 {
                let lu = l as usize;
                sorted[offs[lu]] = sym as u16;
                offs[lu] += 1;
            }
        }

        let offset = self.table.len();
        if max_len <= ROOT_BITS {
            let size = 1usize << max_len;
            self.table.resize(offset + size, 0);
            let mut code = 0u32;
            let mut pos = 0usize;
            for len in 1..=max_len {
                let cnt = bl_count[len] as usize;
                let step = 1usize << len;
                for _ in 0..cnt {
                    let sym = sorted[pos];
                    pos += 1;
                    let entry = ((sym as u32) << 8) | (len as u32);
                    let mut idx = rev_bits(code, len as u32);
                    while idx < size {
                        self.table[offset + idx] = entry;
                        idx += step;
                    }
                    code += 1;
                }
                code <<= 1;
            }
            return TreeMeta {
                offset: offset as u32,
                mask: (size - 1) as u32,
            };
        }

        let root_size = 1usize << ROOT_BITS;
        self.table.resize(offset + root_size, 0);

        let mut code = 0u32;
        let mut pos = 0usize;
        for len in 1..=ROOT_BITS {
            let cnt = bl_count[len] as usize;
            let step = 1usize << len;
            for _ in 0..cnt {
                let sym = sorted[pos];
                pos += 1;
                let entry = ((sym as u32) << 8) | (len as u32);
                let mut idx = rev_bits(code, len as u32);
                while idx < root_size {
                    self.table[offset + idx] = entry;
                    idx += step;
                }
                code += 1;
            }
            code <<= 1;
        }

        let long_code_start = code;
        let long_pos_start = pos;
        let mut sub_max = [0u8; 512];
        for len in (ROOT_BITS + 1)..=max_len {
            let cnt = bl_count[len] as usize;
            let shift = len - ROOT_BITS;
            for _ in 0..cnt {
                let p = rev_bits(code >> shift, ROOT_BITS as u32);
                sub_max[p] = len as u8;
                code += 1;
            }
            code <<= 1;
        }

        let mut sub_off = [0usize; 512];
        for p in 0..root_size {
            let m = sub_max[p] as usize;
            if m > ROOT_BITS {
                let sub_bits = m - ROOT_BITS;
                let so = self.table.len();
                debug_assert!(so < (1 << 24));
                sub_off[p] = so;
                self.table.resize(so + (1usize << sub_bits), 0);
                self.table[offset + p] = ((so as u32) << 8) | ((ROOT_BITS + sub_bits) as u32);
            }
        }

        code = long_code_start;
        pos = long_pos_start;
        for len in (ROOT_BITS + 1)..=max_len {
            let cnt = bl_count[len] as usize;
            let shift = len - ROOT_BITS;
            let rem_mask = (1u32 << shift) - 1;
            let step = 1usize << shift;
            for _ in 0..cnt {
                let sym = sorted[pos];
                pos += 1;
                let p = rev_bits(code >> shift, ROOT_BITS as u32);
                let sub_size = 1usize << (sub_max[p] as usize - ROOT_BITS);
                let entry = ((sym as u32) << 8) | (len as u32);
                let mut idx = rev_bits(code & rem_mask, shift as u32);
                let base = sub_off[p];
                while idx < sub_size {
                    self.table[base + idx] = entry;
                    idx += step;
                }
                code += 1;
            }
            code <<= 1;
        }

        TreeMeta {
            offset: offset as u32,
            mask: (root_size - 1) as u32,
        }
    }

    /// Decodes a symbol when the caller already guaranteed `br.nbits >= 15`.
    #[inline(always)]
    pub fn decode_fast(&self, br: &mut BitReader<'_>, tree: TreeMeta) -> u16 {
        debug_assert!(br.nbits >= 15);
        let entry = self.table[tree.offset as usize + ((br.buf as usize) & (tree.mask as usize))];
        let bits = entry & 0xff;
        if bits <= ROOT_BITS as u32 {
            br.buf >>= bits;
            br.nbits -= bits;
            return (entry >> 8) as u16;
        }
        self.decode_sub_fast(br, entry)
    }

    #[cold]
    #[inline(never)]
    fn decode_sub_fast(&self, br: &mut BitReader<'_>, entry: u32) -> u16 {
        let sub_bits = (entry & 0xff) - ROOT_BITS as u32;
        let sub_off = (entry >> 8) as usize;
        let sub_idx = ((br.buf >> ROOT_BITS) as usize) & ((1usize << sub_bits) - 1);
        let sub_entry = self.table[sub_off + sub_idx];
        let total_bits = sub_entry & 0xff;
        br.buf >>= total_bits;
        br.nbits -= total_bits;
        (sub_entry >> 8) as u16
    }

    #[inline(always)]
    pub fn decode(&self, br: &mut BitReader<'_>, tree: TreeMeta) -> Result<u16, ()> {
        if br.nbits < 15 {
            br.refill();
        }
        let entry = self.table[tree.offset as usize + ((br.buf as usize) & (tree.mask as usize))];
        let bits = entry & 0xff;
        if bits <= ROOT_BITS as u32 {
            if bits > br.nbits {
                return Err(());
            }
            br.buf >>= bits;
            br.nbits -= bits;
            return Ok((entry >> 8) as u16);
        }
        self.decode_sub(br, entry)
    }

    #[cold]
    #[inline(never)]
    fn decode_sub(&self, br: &mut BitReader<'_>, entry: u32) -> Result<u16, ()> {
        if br.nbits <= ROOT_BITS as u32 {
            return Err(());
        }
        let sub_bits = (entry & 0xff) - ROOT_BITS as u32;
        let sub_off = (entry >> 8) as usize;
        let sub_idx = ((br.buf >> ROOT_BITS) as usize) & ((1usize << sub_bits) - 1);
        let sub_entry = self.table[sub_off + sub_idx];
        let total_bits = sub_entry & 0xff;
        if total_bits > br.nbits {
            return Err(());
        }
        br.buf >>= total_bits;
        br.nbits -= total_bits;
        Ok((sub_entry >> 8) as u16)
    }
}
