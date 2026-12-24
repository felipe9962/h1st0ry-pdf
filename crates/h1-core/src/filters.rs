//! Stream filters that work on plain byte buffers: predictors, LZW, ASCII85, ASCIIHex, RunLength.
//! (Flate lives in `inflate`; image codecs live in their own crates.)

/// Upper bound for a single decoded stream held in memory.
pub const MAX_DECODED: usize = 1 << 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredictorParams {
    pub predictor: u32,
    pub colors: u32,
    pub bpc: u32,
    pub columns: u32,
}

impl Default for PredictorParams {
    fn default() -> Self {
        PredictorParams { predictor: 1, colors: 1, bpc: 8, columns: 1 }
    }
}

impl PredictorParams {
    pub fn is_identity(&self) -> bool {
        self.predictor <= 1
    }
    /// Sanitised copy, or `None` when the parameters are unusable.
    pub fn checked(&self) -> Option<PredictorParams> {
        let p = *self;
        if p.colors == 0 || p.colors > 64 || p.columns == 0 || p.columns > (1 << 28) {
            return None;
        }
        if !matches!(p.bpc, 1 | 2 | 4 | 8 | 16) {
            return None;
        }
        Some(p)
    }
    /// Bytes per complete pixel, at least 1.
    pub fn bpp(&self) -> usize {
        ((self.colors * self.bpc + 7) / 8).max(1) as usize
    }
    pub fn row_bytes(&self) -> usize {
        ((self.colors as u64 * self.bpc as u64 * self.columns as u64 + 7) / 8) as usize
    }
}

#[inline(always)]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (ia, ib, ic) = (a as i32, b as i32, c as i32);
    let p = ia + ib - ic;
    let pa = (p - ia).abs();
    let pb = (p - ib).abs();
    let pc = (p - ic).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Undoes one PNG row filter in place. `prev` is the previous decoded row (same length) or empty for
/// the first row.
#[inline]
pub fn png_unfilter_row(filter: u8, bpp: usize, cur: &mut [u8], prev: &[u8]) {
    let n = cur.len();
    match filter {
        1 => {
            for i in bpp..n {
                cur[i] = cur[i].wrapping_add(cur[i - bpp]);
            }
        }
        2 => {
            if prev.len() == n {
                for i in 0..n {
                    cur[i] = cur[i].wrapping_add(prev[i]);
                }
            }
        }
        3 => {
            if prev.len() == n {
                for i in 0..bpp.min(n) {
                    cur[i] = cur[i].wrapping_add(prev[i] >> 1);
                }
                for i in bpp..n {
                    let avg = ((cur[i - bpp] as u32 + prev[i] as u32) >> 1) as u8;
                    cur[i] = cur[i].wrapping_add(avg);
                }
            } else {
                for i in bpp..n {
                    cur[i] = cur[i].wrapping_add(cur[i - bpp] >> 1);
                }
            }
        }
        4 => {
            if prev.len() == n {
                for i in 0..bpp.min(n) {
                    cur[i] = cur[i].wrapping_add(prev[i]);
                }
                if bpp == 3 {
                    paeth_row::<3>(cur, prev);
                } else if bpp == 4 {
                    paeth_row::<4>(cur, prev);
                } else if bpp == 1 {
                    paeth_row::<1>(cur, prev);
                } else {
                    for i in bpp..n {
                        let p = paeth(cur[i - bpp], prev[i], prev[i - bpp]);
                        cur[i] = cur[i].wrapping_add(p);
                    }
                }
            } else {
                for i in bpp..n {
                    cur[i] = cur[i].wrapping_add(cur[i - bpp]);
                }
            }
        }
        _ => {}
    }
}

/// Paeth with the left/upper-left pixels carried in registers (no store-to-load dependency).
#[inline]
fn paeth_row<const B: usize>(cur: &mut [u8], prev: &[u8]) {
    let n = cur.len().min(prev.len());
    if n < B {
        return;
    }
    let mut a = [0u8; B];
    let mut c = [0u8; B];
    a.copy_from_slice(&cur[..B]);
    c.copy_from_slice(&prev[..B]);
    let mut i = B;
    while i + B <= n {
        for k in 0..B {
            let b = prev[i + k];
            let v = cur[i + k].wrapping_add(paeth(a[k], b, c[k]));
            cur[i + k] = v;
            a[k] = v;
            c[k] = b;
        }
        i += B;
    }
    while i < n {
        let p = paeth(cur[i - B], prev[i], prev[i - B]);
        cur[i] = cur[i].wrapping_add(p);
        i += 1;
    }
}

/// Undoes TIFF predictor 2 on one row in place.
pub fn tiff_unpredict_row(p: &PredictorParams, row: &mut [u8]) {
    let colors = p.colors as usize;
    match p.bpc {
        8 => {
            for i in colors..row.len() {
                row[i] = row[i].wrapping_add(row[i - colors]);
            }
        }
        16 => {
            let step = colors * 2;
            let mut i = step;
            while i + 1 < row.len() {
                let a = u16::from_be_bytes([row[i - step], row[i - step + 1]]);
                let b = u16::from_be_bytes([row[i], row[i + 1]]);
                let v = a.wrapping_add(b).to_be_bytes();
                row[i] = v[0];
                row[i + 1] = v[1];
                i += 2;
            }
        }
        bpc => {
            // Sub-byte samples: operate on unpacked sample values.
            let bpc = bpc as usize;
            let mask = (1u32 << bpc) - 1;
            let samples = row.len() * 8 / bpc;
            let get = |row: &[u8], s: usize| -> u32 {
                let bit = s * bpc;
                ((row[bit >> 3] as u32) >> (8 - bpc - (bit & 7))) & mask
            };
            for s in colors..samples {
                let v = (get(row, s) + get(row, s - colors)) & mask;
                let bit = s * bpc;
                let sh = 8 - bpc - (bit & 7);
                row[bit >> 3] = (row[bit >> 3] & !((mask as u8) << sh)) | ((v as u8) << sh);
            }
        }
    }
}

/// Applies the inverse predictor to a whole buffer. A trailing partial row is decoded as far as it goes.
pub fn unpredict(data: Vec<u8>, params: &PredictorParams) -> Vec<u8> {
    let Some(p) = params.checked() else { return data };
    if p.predictor <= 1 {
        return data;
    }
    let row = p.row_bytes();
    if row == 0 {
        return data;
    }
    if p.predictor == 2 {
        let mut data = data;
        for r in data.chunks_mut(row) {
            tiff_unpredict_row(&p, r);
        }
        return data;
    }
    // PNG: every row carries a leading filter byte.
    let bpp = p.bpp();
    let Some(stride) = row.checked_add(1) else { return data };
    let rows = data.len().div_ceil(stride);
    let out_len = (data.len() / stride) * row + (data.len() % stride).saturating_sub(1);
    let mut out = vec![0u8; out_len];
    let mut produced = 0usize;
    for r in 0..rows {
        let src = &data[r * stride..((r + 1) * stride).min(data.len())];
        if src.is_empty() {
            break;
        }
        let filter = src[0];
        let body = &src[1..];
        let (before, cur_all) = out.split_at_mut(r * row);
        let cur = &mut cur_all[..body.len()];
        cur.copy_from_slice(body);
        let prev: &[u8] = if r > 0 { &before[(r - 1) * row..(r - 1) * row + body.len()] } else { &[] };
        png_unfilter_row(filter, bpp, cur, prev);
        produced = r * row + body.len();
    }
    out.truncate(produced);
    out
}

/// LZWDecode. `early` is the /EarlyChange value (1 by default).
pub fn lzw(data: &[u8], early: bool, max: usize) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(data.len().saturating_mul(3).min(max).min(1 << 26));
    // Table entries: prefix code, final byte, string length.
    let mut prefix = [0u16; 4096];
    let mut suffix = [0u8; 4096];
    let mut length = [0u32; 4096];
    for i in 0..256 {
        suffix[i] = i as u8;
        length[i] = 1;
    }
    let mut next = 258usize;
    let mut width = 9u32;
    let mut prev: Option<usize> = None;
    let mut acc = 0u32;
    let mut bits = 0u32;
    let early = early as usize;
    for &byte in data {
        acc = (acc << 8) | byte as u32;
        bits += 8;
        while bits >= width {
            let code = ((acc >> (bits - width)) & ((1 << width) - 1)) as usize;
            bits -= width;
            if code == 256 {
                next = 258;
                width = 9;
                prev = None;
                continue;
            }
            if code == 257 {
                return out;
            }
            let Some(pv) = prev else {
                if code < 256 {
                    out.push(code as u8);
                    prev = Some(code);
                }
                continue;
            };
            let emit_code;
            if code < next {
                emit_code = code;
            } else if code == next {
                // KwKwK: the string is prev + first byte of prev.
                emit_code = usize::MAX;
            } else {
                return out; // corrupt
            }
            let start = out.len();
            if emit_code == usize::MAX {
                let l = length[pv] as usize;
                if start + l + 1 > max {
                    return out;
                }
                out.resize(start + l + 1, 0);
                let mut c = pv;
                let mut k = l;
                while k > 0 {
                    k -= 1;
                    out[start + k] = suffix[c];
                    c = prefix[c] as usize;
                }
                out[start + l] = out[start];
            } else {
                let l = length[emit_code] as usize;
                if start + l > max {
                    return out;
                }
                out.resize(start + l, 0);
                let mut c = emit_code;
                let mut k = l;
                while k > 0 {
                    k -= 1;
                    out[start + k] = suffix[c];
                    c = prefix[c] as usize;
                }
            }
            if next < 4096 {
                prefix[next] = pv as u16;
                suffix[next] = out[start];
                length[next] = length[pv] + 1;
                next += 1;
                if next + early >= (1 << width) && width < 12 {
                    width += 1;
                }
            }
            prev = Some(code.min(4095));
        }
    }
    out
}

/// ASCII85Decode. Stops at `~>` or the end of the data.
pub fn ascii85(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 5 * 4 + 4);
    let mut group = [0u32; 5];
    let mut n = 0;
    let mut i = 0;
    // Optional "<~" prefix.
    while i < data.len() && crate::lexer::is_ws(data[i]) {
        i += 1;
    }
    if data[i..].starts_with(b"<~") {
        i += 2;
    }
    while i < data.len() {
        let c = data[i];
        i += 1;
        match c {
            b'~' => break,
            b'z' if n == 0 => out.extend_from_slice(&[0, 0, 0, 0]),
            b'!'..=b'u' => {
                group[n] = (c - b'!') as u32;
                n += 1;
                if n == 5 {
                    let v = group.iter().fold(0u32, |a, &d| a.wrapping_mul(85).wrapping_add(d));
                    out.extend_from_slice(&v.to_be_bytes());
                    n = 0;
                }
            }
            _ => {}
        }
    }
    if n >= 2 {
        for g in group.iter_mut().skip(n) {
            *g = 84;
        }
        let v = group.iter().fold(0u32, |a, &d| a.wrapping_mul(85).wrapping_add(d));
        out.extend_from_slice(&v.to_be_bytes()[..n - 1]);
    }
    out
}

/// ASCIIHexDecode. Stops at `>` or the end of the data.
pub fn ascii_hex(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2 + 1);
    let mut hi: Option<u8> = None;
    for &c in data {
        let v = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            b'>' => break,
            _ => continue,
        };
        match hi.take() {
            None => hi = Some(v),
            Some(h) => out.push(h << 4 | v),
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    out
}

/// RunLengthDecode.
pub fn run_length(data: &[u8], max: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().min(1 << 26));
    let mut i = 0;
    while i < data.len() {
        let l = data[i] as usize;
        i += 1;
        if l == 128 {
            break;
        }
        if l < 128 {
            let n = (l + 1).min(data.len() - i);
            out.extend_from_slice(&data[i..i + n]);
            i += n;
        } else if i < data.len() {
            let n = 257 - l;
            let b = data[i];
            i += 1;
            out.resize(out.len() + n, b);
        }
        if out.len() > max {
            out.truncate(max);
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a85_hex_rl() {
        assert_eq!(ascii85(b"87cURD]i,\"Ebo80~>"), b"Hello World!");
        assert_eq!(ascii85(b"<~87cURD]i,\"Ebo80~>"), b"Hello World!");
        assert_eq!(ascii85(b"z~>"), [0, 0, 0, 0]);
        assert_eq!(ascii_hex(b"48 65 6c6C 6F7>"), b"Hellop");
        assert_eq!(run_length(&[2, b'a', b'b', b'c', 254, b'x', 128, 9], 100), b"abcxxx");
        let _ = ascii85(b"");
        let _ = ascii85(b"uuuuuuuuuu!");
    }

    #[test]
    fn lzw_basic() {
        // Example from the PDF specification: 45 45 45 45 45 65 45 45 45 66.
        let enc = [0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01];
        assert_eq!(lzw(&enc, true, 1000), [45, 45, 45, 45, 45, 65, 45, 45, 45, 66]);
        let _ = lzw(&[0xff; 100], true, 1000);
        let _ = lzw(&[0x00; 100], false, 10);
    }

    #[test]
    fn png_rows() {
        let p = PredictorParams { predictor: 15, colors: 3, bpc: 8, columns: 2 };
        // Row 1: Sub. Row 2: Up. Row 3: Paeth. Row 4: Average.
        let data = vec![
            1, 10, 20, 30, 1, 2, 3, //
            2, 1, 1, 1, 1, 1, 1, //
            4, 1, 0, 0, 0, 1, 0, //
            3, 0, 0, 0, 2, 2, 2,
        ];
        let out = unpredict(data, &p);
        assert_eq!(&out[0..6], &[10, 20, 30, 11, 22, 33]);
        assert_eq!(&out[6..12], &[11, 21, 31, 12, 23, 34]);
        assert_eq!(&out[12..18], &[12, 21, 31, 12, 24, 34]);
        assert_eq!(&out[18..24], &[6, 10, 15, 11, 19, 26]);
    }
}
