//! DEFLATE (RFC 1951) / zlib (RFC 1950) decoder.
//!
//! Resumable: `Inflater::run` writes into a caller-provided buffer and stops precisely when it is
//! full, so huge streams can be decoded through a sliding window. Matches read their history from
//! the same buffer, so the caller must keep the last 32 KiB of output in front of the write position
//! when it recycles the buffer.
//!
//! Lenient by design: corrupt or truncated data ends decoding with `Status::Error`, and everything
//! produced until then stays valid.
//!
//! A stream can also be entered in the middle, to decode it on several threads: `find_block` looks for
//! something that reads like a block header, `Inflater::at_bit` starts there, and `run_marked` decodes
//! without knowing the 32 KiB of output that came before: it writes 16-bit symbols, where a value of
//! `MARK + i` stands for byte `i` of that unknown window. The result is right if, and only if, a decoder
//! coming from the true start of the stream passes through the same bit position between two blocks.

const LIT_TB: u32 = 11;
const DIST_TB: u32 = 10;
const LIT_SIZE: usize = (1 << LIT_TB) + 4608;
const DIST_SIZE: usize = (1 << DIST_TB) + 3840;

/// Bytes of history a match can reach back.
pub const WINDOW: usize = 32768;
/// First symbol of `Inflater::run_marked` that is not a byte.
pub const MARK: u16 = 256;

// Literal/length table entries.
const L_LIT: u32 = 0x8000_0000;
const L_EXC: u32 = 0x4000_0000;
const L_SUB: u32 = 0x2000_0000;
const L_INVALID: u32 = 0x1000_0000;
// Distance table entries: symbol << 16 | code bits << 8 | code and extra bits.
const D_EXC: u32 = 0x8000_0000;
const D_INVALID: u32 = 0x4000_0000;

// Combined table entries, indexed like the first level of the literal/length table. They hold what the
// next `LIT_TB` bits say when that is two literals, or a whole match but for the extra bits of its
// distance. Zero means "decode a symbol at a time".
//   bits 0..5    bits to consume
//   C_LITS       two literals: bits 8..16 and 16..24
//   C_MATCH      match: bits 8..12 where the extra bits of the distance start, 12..17 distance symbol,
//                17..26 length
const C_LITS: u32 = 0x40;
const C_MATCH: u32 = 0x80;
/// Symbols decoded one at a time in a block before the combined table pays for itself.
const COMBINE_AFTER: u32 = 400;
/// Share of matches among the symbols, in 1/32768, from which it does: streams that mix literals and
/// matches mispredict their kinds, and are better off without it.
const MATCH_SHARE: u32 = 24576;

static LEN_BASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
static LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
static DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
static DIST_EXTRA: [u8; 30] =
    [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
/// `DIST_BASE` and the mask of the extra bits, padded to 32 entries so that no index needs a check.
static DIST_BASE_MASK: [[u32; 2]; 32] = {
    let mut t = [[0u32; 2]; 32];
    let mut i = 0;
    while i < 30 {
        t[i] = [DIST_BASE[i] as u32, (1 << DIST_EXTRA[i]) - 1];
        i += 1;
    }
    t
};
static PRECODE_ORDER: [u8; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// End of the deflate stream reached.
    Done,
    /// The output buffer is full; call again with more room.
    OutputFull,
    /// Corrupt or truncated input. Output produced so far is valid.
    Error,
}

/// What `Inflater::run_until` and `Inflater::run_marked` stopped at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// End of the deflate stream reached.
    Done,
    /// The output buffer is full; call again with more room.
    OutputFull,
    /// Corrupt or truncated input. Output produced so far is valid.
    Error,
    /// In front of a block, at or after the requested position.
    Boundary,
}

/// An output symbol: a byte, or a byte that may still be unknown.
trait Sym: Copy {
    fn lit(v: u8) -> Self;
}
impl Sym for u8 {
    #[inline(always)]
    fn lit(v: u8) -> u8 {
        v
    }
}
impl Sym for u16 {
    #[inline(always)]
    fn lit(v: u8) -> u16 {
        v as u16
    }
}

/// Carries out a match of the combined table. False when it reaches back before the start of the output.
///
/// # Safety
/// `outp[op .. op + 258 + 16]` must be writable, and `outp[..op]` readable.
#[inline(always)]
unsafe fn combined_match<S: Sym>(outp: *mut S, op: &mut usize, c: u32, bb: &mut u64, bc: &mut u32) -> bool {
    let [base, mask] = DIST_BASE_MASK[((c >> 12) & 31) as usize];
    let dist = (base + ((*bb >> ((c >> 8) & 15)) as u32 & mask)) as usize;
    let len = (c >> 17) as usize;
    *bb >>= c & 31;
    *bc -= c & 31;
    if dist > *op {
        return false;
    }
    // SAFETY: `dist` stays inside the output, the rest is up to the caller.
    unsafe { copy_match(outp.add(*op), dist, len) };
    *op += len;
    true
}

/// Copies a match forward, eight symbols at a time.
///
/// # Safety
/// `dst - dist` must be readable and `dst .. dst + len + 16` writable.
#[inline(always)]
unsafe fn copy_match<S: Sym>(dst: *mut S, dist: usize, len: usize) {
    unsafe {
        let src = dst.sub(dist) as *const S;
        let next = if dist >= 8 {
            std::ptr::write_unaligned(dst as *mut [S; 8], std::ptr::read_unaligned(src as *const [S; 8]));
            src.add(8)
        } else {
            // Spelled out: short overlapping matches of any length then cost no misprediction.
            for i in 0..8 {
                *dst.add(i) = *src.add(i);
            }
            dst.add(8).sub(SPREAD[dist] as usize) as *const S
        };
        // Most matches end here, and which ones go beyond eight symbols is hard to foresee.
        std::ptr::write_unaligned(dst.add(8) as *mut [S; 8], std::ptr::read_unaligned(next as *const [S; 8]));
        if len > 16 {
            copy_rest(dst, dist, len);
        }
    }
}

/// The part of a match after its first sixteen symbols.
///
/// # Safety
/// As for `copy_match`.
#[inline(always)]
unsafe fn copy_rest<S: Sym>(dst: *mut S, dist: usize, len: usize) {
    unsafe {
        let end = dst.add(len);
        let mut dst = dst.add(16);
        if dist == 1 {
            std::slice::from_raw_parts_mut(dst, len - 16).fill(*dst.sub(1));
            return;
        }
        // Eight symbols on, a short pattern also repeats at a distance of 8 or more.
        let mut src = dst.sub(if dist < 8 { SPREAD[dist] as usize } else { dist }) as *const S;
        loop {
            std::ptr::write_unaligned(dst as *mut [S; 8], std::ptr::read_unaligned(src as *const [S; 8]));
            src = src.add(8);
            dst = dst.add(8);
            if dst >= end {
                break;
            }
        }
    }
}

/// The least multiple of a distance below 8 that is not below 8.
static SPREAD: [u8; 8] = [0, 8, 8, 9, 8, 10, 12, 14];

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    Header,
    Stored(usize),
    Block,
    Done,
    Failed,
}

enum BlockRes {
    EndOfBlock,
    OutputFull,
    Error,
}

struct Bits<'a> {
    input: &'a [u8],
    ip: usize,
    bitbuf: u64,
    bitcnt: u32,
    /// Zero bits fed past the end of the input.
    phantom: u32,
}

impl<'a> Bits<'a> {
    #[inline]
    fn refill_slow(&mut self) {
        while self.bitcnt < 56 {
            if self.ip < self.input.len() {
                self.bitbuf |= (self.input[self.ip] as u64) << self.bitcnt;
                self.ip += 1;
            } else {
                self.phantom += 8;
            }
            self.bitcnt += 8;
        }
    }

    #[inline]
    fn take(&mut self, n: u32) -> u32 {
        if self.bitcnt < n {
            self.refill_slow();
        }
        let v = (self.bitbuf & ((1u64 << n) - 1)) as u32;
        self.bitbuf >>= n;
        self.bitcnt -= n;
        v
    }

    #[inline]
    fn truncated(&self) -> bool {
        self.bitcnt < self.phantom
    }
}

pub struct Inflater<'a> {
    b: Bits<'a>,
    st: St,
    last: bool,
    lit: Box<[u32; LIT_SIZE]>,
    dist: Box<[u32; DIST_SIZE]>,
    /// Combined entries of the current block; built only when it pays.
    comb: Option<Box<[u32; 1 << LIT_TB]>>,
    comb_built: bool,
    /// How many steps of the plain loop go before the combined table is built; `u32::MAX` for never.
    plain_for: u32,
    /// Code length and bit-reversed code of each literal/length symbol of the current block.
    codes: Box<[(u8, u16); 288]>,
    /// Whether the codes of the last dynamic block header use all of their code space.
    complete: bool,
}

#[inline(always)]
fn lit_entry(sym: usize, len: u32) -> u32 {
    if sym < 256 {
        L_LIT | (sym as u32) << 16 | len
    } else if sym == 256 {
        L_EXC | len
    } else if sym < 286 {
        let i = sym - 257;
        (LEN_BASE[i] as u32) << 16 | len << 8 | (len + LEN_EXTRA[i] as u32)
    } else {
        L_EXC | L_INVALID
    }
}

#[inline(always)]
fn dist_entry(sym: usize, len: u32) -> u32 {
    if sym < 30 { (sym as u32) << 16 | len << 8 | (len + DIST_EXTRA[sym] as u32) } else { D_EXC | D_INVALID }
}

/// Builds a two-level decoding table from code lengths. Returns false for over-subscribed codes.
fn build_table(lens: &[u8], table: &mut [u32], tb: u32, is_lit: bool, codes: &mut [(u8, u16)]) -> bool {
    let mut count = [0u32; 16];
    for &l in lens {
        count[(l & 15) as usize] += 1;
    }
    count[0] = 0;
    let mut max_len = 15usize;
    while max_len > 0 && count[max_len] == 0 {
        max_len -= 1;
    }
    let invalid = if is_lit { L_EXC | L_INVALID } else { D_EXC | D_INVALID };
    table[..1 << tb].fill(invalid);
    if max_len == 0 {
        return true;
    }
    let mut used = 0u32;
    for l in 1..=15 {
        used += count[l] << (15 - l);
    }
    if used > 1 << 15 {
        return false;
    }
    let mut offs = [0u16; 17];
    for l in 1..=15 {
        offs[l + 1] = offs[l] + count[l] as u16;
    }
    let mut sorted = [0u16; 288];
    for (s, &l) in lens.iter().enumerate() {
        let l = (l & 15) as usize;
        if l != 0 {
            sorted[offs[l] as usize] = s as u16;
            offs[l] += 1;
        }
    }
    let tbu = tb as usize;
    let mut code = 0u32;
    let mut idx = 0usize;
    let mut next_sub = 1usize << tb;
    let mut cur_prefix = usize::MAX;
    let mut sub_start = 0usize;
    let mut sub_bits = 0usize;
    for len in 1..=max_len {
        let n = count[len];
        for k in 0..n {
            let sym = sorted[idx] as usize;
            idx += 1;
            let rev = ((code as u16).reverse_bits() >> (16 - len)) as usize;
            if let Some(c) = codes.get_mut(sym) {
                *c = (len as u8, rev as u16);
            }
            if len <= tbu {
                let e = if is_lit { lit_entry(sym, len as u32) } else { dist_entry(sym, len as u32) };
                let mut i = rev;
                while i < 1 << tb {
                    table[i] = e;
                    i += 1 << len;
                }
            } else {
                let prefix = rev & ((1 << tb) - 1);
                if prefix != cur_prefix {
                    cur_prefix = prefix;
                    let mut sb = len - tbu;
                    let mut cs = n - k;
                    while cs < (1 << sb) && tbu + sb < max_len {
                        sb += 1;
                        cs = (cs << 1) + count[tbu + sb];
                    }
                    sub_bits = sb;
                    sub_start = next_sub;
                    next_sub += 1 << sb;
                    if next_sub > table.len() {
                        return false;
                    }
                    table[sub_start..next_sub].fill(invalid);
                    table[prefix] = if is_lit {
                        L_EXC | L_SUB | (sub_start as u32) << 16 | (sb as u32) << 8 | tb
                    } else {
                        D_EXC | (sub_start as u32) << 16 | (sb as u32) << 8 | tb
                    };
                }
                let l2 = (len - tbu) as u32;
                let e = if is_lit { lit_entry(sym, l2) } else { dist_entry(sym, l2) };
                let mut i = rev >> tb;
                while i < 1 << sub_bits {
                    table[sub_start + i] = e;
                    i += 1 << l2;
                }
            }
            code += 1;
        }
        code <<= 1;
    }
    true
}

/// Fills the combined table from the tables of a block.
fn build_combined(
    comb: &mut [u32; 1 << LIT_TB],
    codes: &[(u8, u16); 288],
    lit: &[u32; LIT_SIZE],
    dist: &[u32; DIST_SIZE],
) {
    comb.fill(0);
    // What follows a length, as far as the bits after it show: the entry without the length.
    let mut after = [0xf00u32; 1 << LIT_TB];
    for (i, a) in after.iter_mut().enumerate() {
        let d = dist[i & ((1 << DIST_TB) - 1)];
        if d & D_EXC == 0 {
            *a = C_MATCH | (d >> 16) << 12 | (d & 0xf00) | (d & 0xff);
        }
    }
    for (sym, &(len, rev)) in codes.iter().enumerate() {
        let len = len as u32;
        if len == 0 || len >= LIT_TB {
            continue;
        }
        let rev = rev as usize;
        if sym < 256 {
            let room = LIT_TB - len;
            for (k, &e) in lit[..1 << room].iter().enumerate() {
                let fits = e & L_LIT != 0 && e & 0xff <= room;
                let v = C_LITS | (len + (e & 0xff)) | (sym as u32) << 8 | (e & 0xff_0000);
                comb[rev | k << len] = if fits { v } else { 0 };
            }
        } else if sym > 256 && sym < 286 {
            let eb = LEN_EXTRA[sym - 257] as u32;
            let used = len + eb;
            if used >= LIT_TB {
                continue;
            }
            let room = LIT_TB - used;
            for x in 0..1usize << eb {
                let first = rev | x << len;
                let add = used << 8 | used | (LEN_BASE[sym - 257] as u32 + x as u32) << 17;
                for (k, &a) in after[..1 << room].iter().enumerate() {
                    comb[first | k << used] = if (a >> 8) & 15 <= room { a + add } else { 0 };
                }
            }
        }
    }
}

/// The deflate data inside a zlib stream; the whole input when it has no valid zlib header.
pub fn zlib_body(input: &[u8]) -> &[u8] {
    let mut skip = 0;
    if input.len() >= 2 {
        let cmf = input[0] as u32;
        let flg = input[1] as u32;
        if cmf & 0x0f == 8 && (cmf >> 4) <= 7 && (cmf * 256 + flg) % 31 == 0 {
            skip = 2;
            if flg & 0x20 != 0 {
                skip = 6;
            }
        }
    }
    &input[skip.min(input.len())..]
}

/// Position of the first bit in `from..to` of raw deflate data where a block with dynamic Huffman codes
/// may start: its header is well formed and its codes are complete. Other kinds of block, and the last
/// one, are not looked for. The bits may still mean something else.
pub fn find_block(input: &[u8], from: u64, to: u64) -> Option<u64> {
    let mut inf: Option<Inflater<'_>> = None;
    let end = to.min((input.len() as u64).saturating_sub(32) * 8);
    let mut bit = from;
    while bit < end {
        let at = (bit >> 3) as usize;
        let word = |i: usize| u64::from_le_bytes(input[i..i + 8].try_into().unwrap());
        // 57 bits or more from `bit` on.
        let sh = (bit & 7) as u32;
        let w = word(at) >> sh;
        let far = AHEAD[(w & (AHEAD.len() as u64 - 1)) as usize];
        if far != 0 {
            bit += far as u64;
            continue;
        }
        let pos = bit;
        bit += 1;
        // The code of the code lengths must be complete.
        let n = ((w >> 13) & 15) as u32 + 4;
        let mut l = (word(at + 2) >> (sh + 1)) & ((1u64 << (3 * n.min(18))) - 1);
        if n == 19 {
            l |= ((word(at + 8) >> (sh + 7)) & 7) << 54;
        }
        let mut sum = 0u32;
        for i in 0..7 {
            sum += SPACE[(l >> (9 * i)) as usize & 511] as u32;
        }
        if sum != 128 {
            continue;
        }
        let inf = inf.get_or_insert_with(|| Inflater::new(input));
        inf.seek(pos);
        if inf.read_header() && inf.codes[256].0 != 0 && inf.complete {
            return Some(pos);
        }
    }
    None
}

/// By the next 13 bits, how many of them to skip to get to the first one where such a block may start:
/// one that is not the last, of type 2, with at most 286 literal/length codes and 30 distance codes.
static AHEAD: [u8; 1 << 13] = {
    let mut t = [0u8; 1 << 13];
    let mut w = 0;
    while w < t.len() {
        let mut k = 0;
        while k < 13 {
            // The bits past the end may be anything, so they count as zeros where that helps.
            let v = w >> k;
            let known = 13 - k;
            let kind = v & 7 == 4 || known == 2 && v == 0 || known == 1 && v == 0;
            if kind && (v >> 3) & 31 <= 29 && (v >> 8) & 31 <= 29 {
                break;
            }
            k += 1;
        }
        t[w] = k as u8;
        w += 1;
    }
    t
};

/// The room that three code lengths of code lengths take, in parts of 128.
static SPACE: [u8; 512] = {
    let mut t = [0u8; 512];
    let mut i = 0;
    while i < 512 {
        let mut l = i;
        while l != 0 {
            if l & 7 != 0 {
                t[i] += 128 >> (l & 7);
            }
            l >>= 3;
        }
        i += 1;
    }
    t
};

/// Where the decoding of a block is: input and output positions, and the bits read ahead.
struct Cur {
    ip: usize,
    op: usize,
    bb: u64,
    bc: u32,
}

const LMASK: u64 = (1 << LIT_TB) - 1;
const DMASK: u64 = (1 << DIST_TB) - 1;

/// Decodes symbol by symbol while input and output are far from their ends, for `steps` rounds at most.
/// `None` when it stops for one of those reasons.
fn plain_loop<S: Sym>(
    inp: &[u8],
    out: &mut [S],
    lit: &[u32; LIT_SIZE],
    dist: &[u32; DIST_SIZE],
    cur: &mut Cur,
    steps: u32,
) -> Option<BlockRes> {
    /// The same code with the shifts of later processors, which are most of the work.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "bmi1,bmi2")]
    fn fast<S: Sym>(
        inp: &[u8],
        out: &mut [S],
        lit: &[u32; LIT_SIZE],
        dist: &[u32; DIST_SIZE],
        cur: &mut Cur,
        steps: u32,
    ) -> Option<BlockRes> {
        plain_steps(inp, out, lit, dist, cur, steps)
    }
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("bmi1") && std::is_x86_feature_detected!("bmi2") {
        // SAFETY: the processor has them.
        return unsafe { fast(inp, out, lit, dist, cur, steps) };
    }
    plain_steps(inp, out, lit, dist, cur, steps)
}

#[inline(always)]
fn plain_steps<S: Sym>(
    inp: &[u8],
    out: &mut [S],
    lit: &[u32; LIT_SIZE],
    dist: &[u32; DIST_SIZE],
    cur: &mut Cur,
    mut steps: u32,
) -> Option<BlockRes> {
    let (in_len, out_len) = (inp.len(), out.len());
    let outp = out.as_mut_ptr();
    let Cur { mut ip, mut op, mut bb, mut bc } = *cur;
    macro_rules! refill {
        () => {
            // SAFETY: `ip + 24 <= in_len` at the top of the loop, and each refill takes 8 bytes at most.
            let w = unsafe { u64::from_le(std::ptr::read_unaligned(inp.as_ptr().add(ip) as *const u64)) };
            bb |= w << bc;
            ip += ((63 - bc) >> 3) as usize;
            bc |= 56;
        };
    }
    let res = loop {
        if ip + 24 > in_len || op + 320 > out_len || steps == 0 {
            break None;
        }
        steps -= 1;
        refill!();
        let mut e = lit[(bb & LMASK) as usize];
        if e & L_LIT != 0 {
            bb >>= e & 0xff;
            bc -= e & 0xff;
            // SAFETY: op + 320 <= out_len.
            unsafe { *outp.add(op) = S::lit((e >> 16) as u8) };
            op += 1;
            e = lit[(bb & LMASK) as usize];
            if e & L_LIT != 0 {
                bb >>= e & 0xff;
                bc -= e & 0xff;
                unsafe { *outp.add(op) = S::lit((e >> 16) as u8) };
                op += 1;
                e = lit[(bb & LMASK) as usize];
                if e & L_LIT != 0 {
                    bb >>= e & 0xff;
                    bc -= e & 0xff;
                    unsafe { *outp.add(op) = S::lit((e >> 16) as u8) };
                    op += 1;
                    continue;
                }
            }
        }
        if e & L_EXC != 0 {
            if e & L_SUB != 0 {
                bb >>= LIT_TB;
                bc -= LIT_TB;
                let sb = (e >> 8) & 0xff;
                let off = ((e >> 16) & 0x1fff) as usize;
                e = lit[off + (bb & ((1u64 << sb) - 1)) as usize];
                if e & L_LIT != 0 {
                    bb >>= e & 0xff;
                    bc -= e & 0xff;
                    unsafe { *outp.add(op) = S::lit((e >> 16) as u8) };
                    op += 1;
                    continue;
                }
                if e & L_EXC != 0 {
                    if e & L_INVALID != 0 {
                        break Some(BlockRes::Error);
                    } else {
                        bb >>= e & 0xff;
                        bc -= e & 0xff;
                        break Some(BlockRes::EndOfBlock);
                    }
                }
            } else if e & L_INVALID != 0 {
                break Some(BlockRes::Error);
            } else {
                bb >>= e & 0xff;
                bc -= e & 0xff;
                break Some(BlockRes::EndOfBlock);
            }
        }
        // Length.
        let total = e & 0xff;
        let cl = (e >> 8) & 0xff;
        let len = ((e >> 16) + (((bb & ((1u64 << total) - 1)) >> cl) as u32)) as usize;
        bb >>= total;
        bc -= total;
        // A distance takes 28 bits at most, and they are nearly always there.
        if bc < 28 {
            refill!();
        }
        let mut d = dist[(bb & DMASK) as usize];
        if d & D_EXC != 0 {
            if d & D_INVALID != 0 {
                break Some(BlockRes::Error);
            }
            bb >>= DIST_TB;
            bc -= DIST_TB;
            let sb = (d >> 8) & 0xff;
            let off = ((d >> 16) & 0x7fff) as usize;
            d = dist[off + (bb & ((1u64 << sb) - 1)) as usize];
            if d & D_EXC != 0 {
                break Some(BlockRes::Error);
            }
        }
        let total = d & 0xff;
        let cl = (d >> 8) & 0xff;
        let [base, mask] = DIST_BASE_MASK[((d >> 16) & 31) as usize];
        let dd = (base + ((bb >> cl) as u32 & mask)) as usize;
        bb >>= total;
        bc -= total;
        if dd > op {
            break Some(BlockRes::Error);
        }
        // SAFETY: dd <= op, and op + len + 16 <= out_len (len <= 258, three literals before).
        unsafe { copy_match(outp.add(op), dd, len) };
        op += len;
    };
    *cur = Cur { ip, op, bb, bc };
    res
}

/// The same with the combined table, while input and output are far from their ends.
#[inline(never)]
fn combined_loop<S: Sym>(
    inp: &[u8],
    out: &mut [S],
    lit: &[u32; LIT_SIZE],
    dist: &[u32; DIST_SIZE],
    comb: &[u32; 1 << LIT_TB],
    cur: &mut Cur,
) -> Option<BlockRes> {
    let (in_len, out_len) = (inp.len(), out.len());
    let outp = out.as_mut_ptr();
    let Cur { mut ip, mut op, mut bb, mut bc } = *cur;
    macro_rules! refill {
        () => {
            // SAFETY: `ip + 24 <= in_len` at the top of the loop, and each refill takes 8 bytes at most.
            let w = unsafe { u64::from_le(std::ptr::read_unaligned(inp.as_ptr().add(ip) as *const u64)) };
            bb |= w << bc;
            ip += ((63 - bc) >> 3) as usize;
            bc |= 56;
        };
    }
    let res = loop {
        if ip + 24 > in_len || op + 2 * 258 + 16 > out_len {
            break None;
        }
        refill!();
        // Each match of the combined table takes 24 bits at most, each pair of literals 11.
        let mut c = comb[(bb & LMASK) as usize];
        if c & C_MATCH != 0 {
            // SAFETY: room for two matches and a copy past the end was checked above.
            if !unsafe { combined_match(outp, &mut op, c, &mut bb, &mut bc) } {
                break Some(BlockRes::Error);
            }
            c = comb[(bb & LMASK) as usize];
            if c & C_MATCH != 0 {
                // SAFETY: as above.
                if !unsafe { combined_match(outp, &mut op, c, &mut bb, &mut bc) } {
                    break Some(BlockRes::Error);
                }
                continue;
            }
            if c == 0 {
                refill!();
            }
        }
        if c & C_LITS != 0 {
            // 24 bits are gone at most: 32 are left, enough for two pairs.
            for _ in 0..2 {
                bb >>= c & 31;
                bc -= c & 31;
                // SAFETY: op + 532 <= out_len at the top, less one match.
                unsafe {
                    *outp.add(op) = S::lit((c >> 8) as u8);
                    *outp.add(op + 1) = S::lit((c >> 16) as u8);
                }
                op += 2;
                c = comb[(bb & LMASK) as usize];
                if c & C_LITS == 0 {
                    break;
                }
            }
            continue;
        }
        // One symbol, 48 bits at most.
        let mut e = lit[(bb & LMASK) as usize];
        if e & L_EXC != 0 && e & L_LIT == 0 {
            if e & L_SUB != 0 {
                bb >>= LIT_TB;
                bc -= LIT_TB;
                let sb = (e >> 8) & 0xff;
                let off = ((e >> 16) & 0x1fff) as usize;
                e = lit[off + (bb & ((1u64 << sb) - 1)) as usize];
            }
            if e & (L_EXC | L_LIT) == L_EXC {
                if e & L_INVALID != 0 {
                    break Some(BlockRes::Error);
                } else {
                    bb >>= e & 0xff;
                    bc -= e & 0xff;
                    break Some(BlockRes::EndOfBlock);
                }
            }
        }
        if e & L_LIT != 0 {
            bb >>= e & 0xff;
            bc -= e & 0xff;
            // SAFETY: there is room for a match, and more.
            unsafe { *outp.add(op) = S::lit((e >> 16) as u8) };
            op += 1;
            continue;
        }
        let total = e & 0xff;
        let cl = (e >> 8) & 0xff;
        let len = ((e >> 16) + (((bb & ((1u64 << total) - 1)) >> cl) as u32)) as usize;
        bb >>= total;
        bc -= total;
        let mut d = dist[(bb & DMASK) as usize];
        if d & D_EXC != 0 {
            if d & D_INVALID != 0 {
                break Some(BlockRes::Error);
            }
            bb >>= DIST_TB;
            bc -= DIST_TB;
            let sb = (d >> 8) & 0xff;
            let off = ((d >> 16) & 0x7fff) as usize;
            d = dist[off + (bb & ((1u64 << sb) - 1)) as usize];
            if d & D_EXC != 0 {
                break Some(BlockRes::Error);
            }
        }
        let total = d & 0xff;
        let cl = (d >> 8) & 0xff;
        let [base, mask] = DIST_BASE_MASK[((d >> 16) & 31) as usize];
        let dd = (base + ((bb >> cl) as u32 & mask)) as usize;
        bb >>= total;
        bc -= total;
        if dd > op {
            break Some(BlockRes::Error);
        }
        // SAFETY: dd <= op, and op + len + 16 <= out_len since at most one match went before.
        unsafe { copy_match(outp.add(op), dd, len) };
        op += len;
    };
    *cur = Cur { ip, op, bb, bc };
    res
}

impl<'a> Inflater<'a> {
    /// Raw deflate stream.
    pub fn new(input: &'a [u8]) -> Inflater<'a> {
        Inflater {
            b: Bits { input, ip: 0, bitbuf: 0, bitcnt: 0, phantom: 0 },
            st: St::Header,
            last: false,
            lit: vec![0u32; LIT_SIZE].into_boxed_slice().try_into().unwrap(),
            dist: vec![0u32; DIST_SIZE].into_boxed_slice().try_into().unwrap(),
            comb: None,
            comb_built: false,
            plain_for: u32::MAX,
            codes: vec![(0u8, 0u16); 288].into_boxed_slice().try_into().unwrap(),
            complete: false,
        }
    }

    /// Raw deflate stream, entered at the header of a block that starts at bit `bit`.
    pub fn at_bit(input: &'a [u8], bit: u64) -> Inflater<'a> {
        let mut inf = Inflater::new(input);
        inf.seek(bit);
        inf
    }

    /// Moves to the header of a block that starts at bit `bit`.
    pub fn seek(&mut self, bit: u64) {
        let ip = usize::try_from(bit >> 3).unwrap_or(usize::MAX).min(self.b.input.len());
        self.b = Bits { input: self.b.input, ip, bitbuf: 0, bitcnt: 0, phantom: 0 };
        self.b.take((bit & 7) as u32);
        self.st = St::Header;
        self.last = false;
    }

    /// Bits consumed so far (relative to the deflate data).
    pub fn bit_pos(&self) -> u64 {
        (self.b.ip as u64 * 8).saturating_sub(self.b.bitcnt.saturating_sub(self.b.phantom) as u64)
    }

    /// zlib-wrapped stream; falls back to raw deflate when the header is not a valid zlib header.
    pub fn new_zlib(input: &'a [u8]) -> Inflater<'a> {
        Inflater::new(zlib_body(input))
    }

    /// Input bytes consumed so far (relative to the deflate data).
    pub fn consumed(&self) -> usize {
        let real = self.b.bitcnt.saturating_sub(self.b.phantom);
        self.b.ip - (real / 8) as usize
    }

    pub fn finished(&self) -> bool {
        matches!(self.st, St::Done | St::Failed)
    }

    fn read_header(&mut self) -> bool {
        self.last = self.b.take(1) != 0;
        let kind = self.b.take(2);
        match kind {
            0 => {
                // Stored: drop to a byte boundary and hand unread whole bytes back.
                let drop = self.b.bitcnt & 7;
                self.b.bitbuf >>= drop;
                self.b.bitcnt -= drop;
                if self.b.truncated() {
                    return false;
                }
                let len = self.b.take(16);
                let nlen = self.b.take(16);
                if self.b.truncated() {
                    return false;
                }
                // Be lenient about a wrong complement only when the rest looks sane.
                let _ = nlen;
                // Return buffered bytes to the input.
                let real = self.b.bitcnt - self.b.phantom.min(self.b.bitcnt);
                self.b.ip -= (real / 8) as usize;
                self.b.bitbuf = 0;
                self.b.bitcnt = 0;
                self.b.phantom = 0;
                self.st = St::Stored(len as usize);
                true
            }
            1 => {
                let mut lens = [0u8; 288];
                lens[..144].fill(8);
                lens[144..256].fill(9);
                lens[256..280].fill(7);
                lens[280..].fill(8);
                self.codes.fill((0, 0));
                build_table(&lens, &mut self.lit[..], LIT_TB, true, &mut self.codes[..]);
                build_table(&[5u8; 32], &mut self.dist[..], DIST_TB, false, &mut []);
                self.reset_combined();
                self.st = St::Block;
                !self.b.truncated()
            }
            2 => {
                let hlit = self.b.take(5) as usize + 257;
                let hdist = self.b.take(5) as usize + 1;
                let hclen = self.b.take(4) as usize + 4;
                let mut pre = [0u8; 19];
                for i in 0..hclen {
                    pre[PRECODE_ORDER[i] as usize] = self.b.take(3) as u8;
                }
                // Precode table: 7 bits, entries sym << 8 | len (0 = invalid).
                let mut ptab = [0u16; 128];
                {
                    let mut count = [0u32; 8];
                    for &l in &pre {
                        count[l as usize] += 1;
                    }
                    count[0] = 0;
                    let mut used = 0;
                    for l in 1..8 {
                        used += count[l] << (7 - l);
                    }
                    if used > 128 {
                        return false;
                    }
                    let mut code = 0u32;
                    for len in 1..8u32 {
                        for (sym, &l) in pre.iter().enumerate() {
                            if l as u32 == len {
                                let rev = ((code as u8).reverse_bits() >> (8 - len)) as usize;
                                let mut i = rev;
                                while i < 128 {
                                    ptab[i] = (sym as u16) << 8 | len as u16;
                                    i += 1 << len;
                                }
                                code += 1;
                            }
                        }
                        code <<= 1;
                    }
                }
                let mut lens = [0u8; 288 + 32];
                let total = hlit + hdist;
                let mut i = 0;
                while i < total {
                    if self.b.bitcnt < 14 {
                        self.b.refill_slow();
                    }
                    let e = ptab[(self.b.bitbuf & 127) as usize];
                    let l = (e & 0xff) as u32;
                    if l == 0 {
                        return false;
                    }
                    self.b.bitbuf >>= l;
                    self.b.bitcnt -= l;
                    let sym = (e >> 8) as u32;
                    match sym {
                        0..=15 => {
                            lens[i] = sym as u8;
                            i += 1;
                        }
                        16 => {
                            if i == 0 {
                                return false;
                            }
                            let rep = 3 + self.b.take(2) as usize;
                            let v = lens[i - 1];
                            if i + rep > total {
                                return false;
                            }
                            lens[i..i + rep].fill(v);
                            i += rep;
                        }
                        17 => {
                            let rep = 3 + self.b.take(3) as usize;
                            if i + rep > total {
                                return false;
                            }
                            i += rep;
                        }
                        _ => {
                            let rep = 11 + self.b.take(7) as usize;
                            if i + rep > total {
                                return false;
                            }
                            i += rep;
                        }
                    }
                    if self.b.truncated() {
                        return false;
                    }
                }
                self.codes.fill((0, 0));
                if !build_table(&lens[..hlit], &mut self.lit[..], LIT_TB, true, &mut self.codes[..]) {
                    return false;
                }
                if !build_table(&lens[hlit..total], &mut self.dist[..], DIST_TB, false, &mut []) {
                    return false;
                }
                let space = |l: &[u8]| l.iter().map(|&l| if l == 0 { 0 } else { 1u32 << (15 - l) }).sum::<u32>();
                // Encoders write one distance code of one bit when a block has one distance, or none.
                self.complete =
                    space(&lens[..hlit]) == 1 << 15 && matches!(space(&lens[hlit..total]), 0x8000 | 0x4000 | 0);
                self.reset_combined();
                self.st = St::Block;
                true
            }
            _ => false,
        }
    }

    fn reset_combined(&mut self) {
        // Kraft sums: the share of symbols that are matches, going by the code lengths.
        let matches: u32 = self.codes[257..].iter().map(|&(l, _)| (1u32 << 15 >> l) & !(((l == 0) as u32) << 15)).sum();
        self.plain_for = if matches >= MATCH_SHARE { COMBINE_AFTER } else { u32::MAX };
        self.comb_built = false;
    }

    /// Decodes into `out[*op..]`. History for matches is `out[..*op]`.
    pub fn run(&mut self, out: &mut [u8], op: &mut usize) -> Status {
        match self.run_any(out, op, u64::MAX) {
            Step::Done => Status::Done,
            Step::OutputFull => Status::OutputFull,
            Step::Error | Step::Boundary => Status::Error,
        }
    }

    /// Like `run`, but also stops in front of the first block that starts at bit `stop` or later.
    pub fn run_until(&mut self, out: &mut [u8], op: &mut usize, stop: u64) -> Step {
        self.run_any(out, op, stop)
    }

    /// Like `run_until`, writing symbols: bytes, or `MARK + i` for byte `i` of the `WINDOW` bytes in front
    /// of the place where decoding began. The caller seeds that history: `out[..WINDOW]` holds
    /// `MARK .. MARK + WINDOW` and the first call has `*op == WINDOW`.
    pub fn run_marked(&mut self, out: &mut [u16], op: &mut usize, stop: u64) -> Step {
        self.run_any(out, op, stop)
    }

    fn run_any<S: Sym>(&mut self, out: &mut [S], op: &mut usize, stop: u64) -> Step {
        loop {
            match self.st {
                St::Done => return Step::Done,
                St::Failed => return Step::Error,
                St::Header => {
                    if stop != u64::MAX && self.bit_pos() >= stop {
                        return Step::Boundary;
                    }
                    if !self.read_header() {
                        self.st = St::Failed;
                    }
                }
                St::Stored(rem) => {
                    let avail_in = self.b.input.len() - self.b.ip;
                    let room = out.len() - *op;
                    let n = rem.min(avail_in).min(room);
                    for (o, &v) in out[*op..*op + n].iter_mut().zip(&self.b.input[self.b.ip..self.b.ip + n]) {
                        *o = S::lit(v);
                    }
                    *op += n;
                    self.b.ip += n;
                    let rem = rem - n;
                    if rem == 0 {
                        self.st = if self.last { St::Done } else { St::Header };
                    } else if self.b.ip >= self.b.input.len() {
                        self.st = St::Failed; // truncated
                    } else {
                        self.st = St::Stored(rem);
                        return Step::OutputFull;
                    }
                }
                St::Block => match self.decode_block(out, op) {
                    BlockRes::EndOfBlock => self.st = if self.last { St::Done } else { St::Header },
                    BlockRes::OutputFull => return Step::OutputFull,
                    BlockRes::Error => self.st = St::Failed,
                },
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn decode_block<S: Sym>(&mut self, out: &mut [S], op_io: &mut usize) -> BlockRes {
        let inp = self.b.input;
        let out_len = out.len();
        let mut op = *op_io;
        let mut ip = self.b.ip;
        let mut bb = self.b.bitbuf;
        let mut bc = self.b.bitcnt;
        let lit = &*self.lit;
        let dist = &*self.dist;
        if self.b.phantom == 0 {
            let mut cur = Cur { ip, op, bb, bc };
            let mut res = None;
            if !self.comb_built {
                res = plain_loop(inp, out, lit, dist, &mut cur, self.plain_for);
            }
            if res.is_none() && self.plain_for != u32::MAX {
                let comb =
                    self.comb.get_or_insert_with(|| vec![0u32; 1 << LIT_TB].into_boxed_slice().try_into().unwrap());
                if !self.comb_built {
                    build_combined(comb, &self.codes, lit, dist);
                    self.comb_built = true;
                }
                res = combined_loop(inp, out, lit, dist, comb, &mut cur);
            }
            Cur { ip, op, bb, bc } = cur;
            if let Some(r) = res {
                self.b.ip = ip;
                self.b.bitbuf = bb;
                self.b.bitcnt = bc;
                *op_io = op;
                return r;
            }
        }
        self.b.ip = ip;
        self.b.bitbuf = bb;
        self.b.bitcnt = bc;

        // Careful path: one symbol at a time with exact bounds.
        loop {
            let save = (self.b.ip, self.b.bitbuf, self.b.bitcnt, self.b.phantom);
            self.b.refill_slow();
            let mut e = lit[(self.b.bitbuf & LMASK) as usize];
            if e & L_EXC != 0 && e & L_SUB != 0 {
                self.b.bitbuf >>= LIT_TB;
                self.b.bitcnt -= LIT_TB;
                let sb = (e >> 8) & 0xff;
                let off = ((e >> 16) & 0x1fff) as usize;
                e = lit[off + (self.b.bitbuf & ((1u64 << sb) - 1)) as usize];
                if e & L_EXC != 0 && e & L_SUB != 0 {
                    *op_io = op;
                    return BlockRes::Error;
                }
            }
            if e & L_LIT != 0 {
                self.b.bitbuf >>= e & 0xff;
                self.b.bitcnt -= e & 0xff;
                if self.b.truncated() {
                    *op_io = op;
                    return BlockRes::Error;
                }
                if op >= out_len {
                    (self.b.ip, self.b.bitbuf, self.b.bitcnt, self.b.phantom) = save;
                    *op_io = op;
                    return BlockRes::OutputFull;
                }
                out[op] = S::lit((e >> 16) as u8);
                op += 1;
                continue;
            }
            if e & L_EXC != 0 {
                *op_io = op;
                if e & L_INVALID != 0 {
                    return BlockRes::Error;
                }
                self.b.bitbuf >>= e & 0xff;
                self.b.bitcnt -= e & 0xff;
                if self.b.truncated() {
                    return BlockRes::Error;
                }
                return BlockRes::EndOfBlock;
            }
            let total = e & 0xff;
            let cl = (e >> 8) & 0xff;
            let len = ((e >> 16) + (((self.b.bitbuf & ((1u64 << total) - 1)) >> cl) as u32)) as usize;
            self.b.bitbuf >>= total;
            self.b.bitcnt -= total;
            self.b.refill_slow();
            let mut d = dist[(self.b.bitbuf & DMASK) as usize];
            if d & D_EXC != 0 {
                if d & D_INVALID != 0 {
                    *op_io = op;
                    return BlockRes::Error;
                }
                self.b.bitbuf >>= DIST_TB;
                self.b.bitcnt -= DIST_TB;
                let sb = (d >> 8) & 0xff;
                let off = ((d >> 16) & 0x7fff) as usize;
                d = dist[off + (self.b.bitbuf & ((1u64 << sb) - 1)) as usize];
                if d & D_EXC != 0 {
                    *op_io = op;
                    return BlockRes::Error;
                }
            }
            let total = d & 0xff;
            let cl = (d >> 8) & 0xff;
            let [base, mask] = DIST_BASE_MASK[((d >> 16) & 31) as usize];
            let dd = (base + ((self.b.bitbuf >> cl) as u32 & mask)) as usize;
            self.b.bitbuf >>= total;
            self.b.bitcnt -= total;
            if self.b.truncated() || dd > op {
                *op_io = op;
                return BlockRes::Error;
            }
            if op + len > out_len {
                (self.b.ip, self.b.bitbuf, self.b.bitcnt, self.b.phantom) = save;
                *op_io = op;
                return BlockRes::OutputFull;
            }
            if dd >= len {
                out.copy_within(op - dd..op - dd + len, op);
            } else {
                for i in 0..len {
                    out[op + i] = out[op + i - dd];
                }
            }
            op += len;
        }
    }
}

/// Decodes a whole stream into a vector. `hint` is the expected size (0 if unknown); output is capped
/// at `max` bytes. Returns the data and whether the stream was complete and valid.
pub fn inflate(data: &[u8], zlib: bool, hint: usize, max: usize) -> (Vec<u8>, bool) {
    let mut inf = if zlib { Inflater::new_zlib(data) } else { Inflater::new(data) };
    let guess = if hint > 0 { hint } else { data.len().saturating_mul(4).max(4096) };
    let mut out: Vec<u8> = vec![0u8; guess.min(max).max(1024) + 640];
    let mut op = 0usize;
    let ok = loop {
        match inf.run(&mut out, &mut op) {
            Status::Done => break true,
            Status::Error => break false,
            Status::OutputFull => {
                if op >= max {
                    break false;
                }
                // How far it is through the data says how much there is to come better than doubling
                // does, and within bounds it is believed: at least half as much again, so that it
                // gets there in few steps, and no more than four times, so that data that begin like
                // nothing else in them do not ask for the earth.
                let read = (inf.bit_pos() / 8) as usize;
                let whole = (op as u128 * data.len() as u128 / read.max(1) as u128).min(usize::MAX as u128 / 2) as usize;
                let new_len = (whole + whole / 16).clamp(out.len() + out.len() / 2, out.len().saturating_mul(4));
                let new_len = new_len.min(max.saturating_add(640)).max(out.len() + 1024);
                // Fresh room is not written until it is used; room that grows where it is, is.
                let mut more = vec![0u8; new_len];
                more[..op].copy_from_slice(&out[..op]);
                out = more;
            }
        }
    };
    out.truncate(op.min(max));
    (out, ok)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn stored_and_fixed() {
        // zlib.compress(b"hello hello hello hello", 9)
        let z: [u8; 16] =
            [0x78, 0xda, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0x68, 0x03, 0x08, 0xb1];
        let (out, ok) = inflate(&z, true, 0, 1 << 20);
        assert!(ok);
        assert_eq!(out, b"hello hello hello hello");
        // Stored block.
        let s = [0x01u8, 0x03, 0x00, 0xfc, 0xff, b'a', b'b', b'c'];
        let (out, ok) = inflate(&s, false, 0, 1 << 20);
        assert!(ok);
        assert_eq!(out, b"abc");
    }

    #[test]
    fn truncated_and_garbage() {
        let z: [u8; 8] = [0x78, 0xda, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57];
        let (out, ok) = inflate(&z, true, 0, 1 << 20);
        assert!(!ok);
        assert!(out.starts_with(b"hello"));
        for seed in 0..2000u32 {
            let mut v = Vec::new();
            let mut x = seed.wrapping_mul(2654435761).wrapping_add(12345);
            for _ in 0..(seed % 300) {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                v.push(x as u8);
            }
            let _ = inflate(&v, false, 0, 1 << 16);
            let _ = inflate(&v, true, 0, 1 << 16);
        }
    }

    #[test]
    fn output_cap() {
        // A long run: "a" * 100000 compressed would exceed a tiny cap; emulate with stored blocks.
        let mut s = Vec::new();
        for _ in 0..10 {
            s.extend_from_slice(&[0x00, 0x10, 0x00, 0xef, 0xff]);
            s.extend_from_slice(&[7u8; 16]);
        }
        let (out, ok) = inflate(&s, false, 0, 50);
        assert!(!ok);
        assert_eq!(out.len(), 50);
    }

    /// Code lengths of a Huffman code for `freq`, none over `max`.
    fn code_lengths(freq: &[u32], max: u8) -> Vec<u8> {
        let mut freq = freq.to_vec();
        loop {
            let mut lens = vec![0u8; freq.len()];
            let mut nodes: Vec<(u32, Vec<usize>)> =
                freq.iter().enumerate().filter(|f| *f.1 > 0).map(|(i, &f)| (f, vec![i])).collect();
            if nodes.len() == 1 {
                lens[nodes[0].1[0]] = 1;
            }
            while nodes.len() > 1 {
                nodes.sort_by(|a, b| b.0.cmp(&a.0));
                let (a, b) = (nodes.pop().unwrap(), nodes.pop().unwrap());
                let all = [a.1, b.1].concat();
                for &i in &all {
                    lens[i] += 1;
                }
                nodes.push((a.0 + b.0, all));
            }
            if lens.iter().all(|&l| l <= max) {
                return lens;
            }
            for f in freq.iter_mut().filter(|f| **f > 0) {
                *f = *f / 2 + 1;
            }
        }
    }

    fn codes(lens: &[u8]) -> Vec<(u32, u32)> {
        let mut out = vec![(0, 0); lens.len()];
        let mut code = 0u32;
        for l in 1..=15u8 {
            for (s, _) in lens.iter().enumerate().filter(|x| *x.1 == l) {
                out[s] = (code.reverse_bits() >> (32 - l as u32), l as u32);
                code += 1;
            }
            code <<= 1;
        }
        out
    }

    #[derive(Default)]
    struct Enc {
        out: Vec<u8>,
        buf: u64,
        n: u32,
        /// Where each block starts, in bits.
        blocks: Vec<u64>,
    }

    impl Enc {
        fn put(&mut self, v: u32, n: u32) {
            self.buf |= (v as u64) << self.n;
            self.n += n;
            while self.n >= 8 {
                self.out.push(self.buf as u8);
                self.buf >>= 8;
                self.n -= 8;
            }
        }

        /// A dynamic block of `(literal, 0)` and `(length, distance)` tokens.
        fn block(&mut self, tokens: &[(u16, u16)], last: bool) {
            self.blocks.push(self.out.len() as u64 * 8 + self.n as u64);
            let sym = |v: u16, base: &[u16]| base.iter().rposition(|&b| b <= v).unwrap();
            let (mut lf, mut df) = (vec![0u32; 286], vec![0u32; 30]);
            lf[256] = 1;
            for &(a, d) in tokens {
                if d == 0 {
                    lf[a as usize] += 1;
                } else {
                    lf[257 + sym(a, &LEN_BASE)] += 1;
                    df[sym(d, &DIST_BASE)] += 1;
                }
            }
            let (ll, dl) = (code_lengths(&lf, 15), code_lengths(&df, 15));
            let all = [&ll[..], &dl[..]].concat();
            let mut pf = vec![0u32; 19];
            all.iter().for_each(|&l| pf[l as usize] += 1);
            let pl = code_lengths(&pf, 7);
            self.put(last as u32 | 2 << 1, 3);
            self.put(286 - 257, 5);
            self.put(30 - 1, 5);
            self.put(19 - 4, 4);
            for &o in &PRECODE_ORDER {
                self.put(pl[o as usize] as u32, 3);
            }
            let pc = codes(&pl);
            for &l in &all {
                self.put(pc[l as usize].0, pc[l as usize].1);
            }
            let (lc, dc) = (codes(&ll), codes(&dl));
            for &(a, d) in tokens {
                if d == 0 {
                    self.put(lc[a as usize].0, lc[a as usize].1);
                } else {
                    let s = sym(a, &LEN_BASE);
                    self.put(lc[257 + s].0, lc[257 + s].1);
                    self.put((a - LEN_BASE[s]) as u32, LEN_EXTRA[s] as u32);
                    let s = sym(d, &DIST_BASE);
                    self.put(dc[s].0, dc[s].1);
                    self.put((d - DIST_BASE[s]) as u32, DIST_EXTRA[s] as u32);
                }
            }
            self.put(lc[256].0, lc[256].1);
        }
    }

    fn next(x: &mut u32) -> u32 {
        *x ^= *x << 13;
        *x ^= *x >> 17;
        *x ^= *x << 5;
        *x
    }

    /// Random tokens in blocks, and what they decode to. `matches` of 256 tokens are matches.
    pub(crate) fn sample(seed: u32, blocks: usize, per_block: usize, matches: u32) -> (Vec<u8>, Vec<u8>, Vec<u64>) {
        let mut x = seed;
        let mut enc = Enc::default();
        let mut plain: Vec<u8> = Vec::new();
        for b in 0..blocks {
            let mut toks = Vec::new();
            for _ in 0..per_block {
                let r = next(&mut x);
                if r & 255 < matches && !plain.is_empty() {
                    let len = if r >> 8 & 31 == 0 {
                        3 + (next(&mut x) % 256) as usize
                    } else {
                        3 + (next(&mut x) % 9) as usize
                    };
                    let far = [4, 20, 300, 32768][(r >> 16 & 3) as usize].min(plain.len());
                    let dist = 1 + next(&mut x) as usize % far;
                    toks.push((len as u16, dist as u16));
                    for _ in 0..len {
                        plain.push(plain[plain.len() - dist]);
                    }
                } else {
                    let v = (next(&mut x) & next(&mut x)) as u8;
                    toks.push((v as u16, 0));
                    plain.push(v);
                }
            }
            enc.block(&toks, b + 1 == blocks);
        }
        enc.put(0, 7);
        (enc.out, plain, enc.blocks)
    }

    #[test]
    fn dynamic_blocks() {
        for (i, matches) in [0, 20, 128, 200, 250, 256].into_iter().enumerate() {
            let (z, plain, _) = sample(77 + i as u32, 4, 3000, matches);
            let (out, ok) = inflate(&z, false, 0, 1 << 30);
            assert!(ok && out == plain, "{matches}");
            // In pieces, keeping only the window.
            let mut inf = Inflater::new(&z);
            let mut buf = vec![0u8; WINDOW + 5000];
            let (mut op, mut got) = (0, Vec::new());
            loop {
                let from = op;
                let st = inf.run(&mut buf, &mut op);
                got.extend_from_slice(&buf[from..op]);
                if st != Status::OutputFull {
                    assert!(st == Status::Done);
                    break;
                }
                let cut = op.saturating_sub(WINDOW);
                buf.copy_within(cut..op, 0);
                op -= cut;
            }
            assert!(got == plain);
        }
    }

    #[test]
    fn entered_in_the_middle() {
        for matches in [30, 180, 254] {
            let (z, plain, starts) = sample(5 + matches, 12, 4000, matches);
            // The blocks are found where they are, but for the last one, which is not looked for.
            let mut at = 0;
            for &s in &starts[..starts.len() - 1] {
                assert_eq!(find_block(&z, at, u64::MAX), Some(s));
                at = s + 1;
            }
            assert_eq!(find_block(&z, at, u64::MAX), None);
            let mut seq = Inflater::new(&z);
            let mut head = vec![0u8; plain.len() + 640];
            let mut op = 0;
            assert!(seq.run_until(&mut head, &mut op, starts[4]) == Step::Boundary);
            assert_eq!(seq.bit_pos(), starts[4]);
            assert!(head[..op] == plain[..op]);
            let window = &plain[op - WINDOW..op];
            let mut out: Vec<u16> = (0..WINDOW as u32).map(|i| (MARK as u32 + i) as u16).collect();
            out.resize(WINDOW + plain.len() + 640, 0);
            let mut inf = Inflater::at_bit(&z, starts[4]);
            let mut o = WINDOW;
            // Any position up to the header of block 7 stops there.
            assert!(inf.run_marked(&mut out, &mut o, starts[6] + 1) == Step::Boundary);
            assert_eq!(inf.bit_pos(), starts[7]);
            assert!(inf.run_marked(&mut out, &mut o, u64::MAX) == Step::Done);
            let got: Vec<u8> =
                out[WINDOW..o].iter().map(|&v| if v < MARK { v as u8 } else { window[(v - MARK) as usize] }).collect();
            assert!(got == plain[op..]);
        }
    }

    #[test]
    fn hostile_positions() {
        let (z, _, _) = sample(9, 3, 2000, 200);
        let mut out = vec![0u16; WINDOW + 4000];
        for bit in (0..z.len() as u64 * 8 + 200).step_by(37) {
            let mut op = WINDOW;
            let _ = Inflater::at_bit(&z, bit).run_marked(&mut out, &mut op, bit + 5000);
            assert!(op <= out.len());
            let _ = find_block(&z[..z.len().min(bit as usize / 8)], bit / 3, u64::MAX);
        }
        assert_eq!(find_block(&[], 0, u64::MAX), None);
        assert_eq!(find_block(&z, u64::MAX - 5, u64::MAX), None);
    }
}
