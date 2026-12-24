//! PNG files and the uncompressed bitmaps the tiles travel in.

/// Encodes 8-bit RGB rows as a PNG file.
///
/// # Panics
/// If `rgb` is not `3 * width * height` bytes or a side is zero.
pub fn encode(width: usize, height: usize, rgb: &[u8]) -> Vec<u8> {
    assert!(width > 0 && height > 0 && rgb.len() == 3 * width * height);
    let rows = filter(3 * width, rgb);
    let z = deflate(&rows);
    let mut out = Vec::with_capacity(z.len() + 96);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut head = Vec::with_capacity(13);
    head.extend_from_slice(&(width as u32).to_be_bytes());
    head.extend_from_slice(&(height as u32).to_be_bytes());
    // Eight bits, RGB, the only compression and filter methods, not interlaced.
    head.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &[&head]);
    // zlib header for a window of 32 KB.
    chunk(&mut out, b"IDAT", &[&[0x78, 0x01], &z, &adler32(&rows).to_be_bytes()]);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], parts: &[&[u8]]) {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    out.extend_from_slice(&(len as u32).to_be_bytes());
    let from = out.len();
    out.extend_from_slice(kind);
    for p in parts {
        out.extend_from_slice(p);
    }
    let crc = crc32(&out[from..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// A Windows bitmap with the pixels `x0..x0 + w, y0..y0 + h` of an RGB image `stride` bytes wide.
///
/// Nothing is compressed: between two processes of one machine copying is cheaper than coding and
/// decoding.
pub fn bitmap(rgb: &[u8], stride: usize, [x0, y0, w, h]: [usize; 4]) -> Vec<u8> {
    const HEAD: usize = 54;
    let row = (3 * w).next_multiple_of(4);
    let size = HEAD + row * h;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    for v in [HEAD as u32, 40, w as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    // A negative height puts the first row at the top.
    out.extend_from_slice(&(-(h as i32)).to_le_bytes());
    out.extend_from_slice(&[1, 0, 24, 0]);
    out.resize(HEAD, 0);
    for y in y0..y0 + h {
        let from = y * stride + 3 * x0;
        let line = out.len();
        out.extend_from_slice(&rgb[from..from + 3 * w]);
        for p in out[line..].chunks_exact_mut(3) {
            p.swap(0, 2);
        }
        out.resize(line + row, 0);
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Checksums
// ---------------------------------------------------------------------------------------------

const CRC: [[u32; 256]; 4] = {
    let mut t = [[0u32; 256]; 4];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut k = 1;
        while k < 4 {
            t[k][i] = t[0][(t[k - 1][i] & 255) as usize] ^ (t[k - 1][i] >> 8);
            k += 1;
        }
        i += 1;
    }
    t
};

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    let mut words = data.chunks_exact(4);
    for w in &mut words {
        c ^= u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        c = CRC[3][(c & 255) as usize] ^ CRC[2][(c >> 8 & 255) as usize] ^ CRC[1][(c >> 16 & 255) as usize] ^ CRC[0][(c >> 24) as usize];
    }
    for b in words.remainder() {
        c = CRC[0][((c ^ u32::from(*b)) & 255) as usize] ^ (c >> 8);
    }
    !c
}

pub fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    // The most bytes whose sums fit in 32 bits.
    for part in data.chunks(5552) {
        for v in part {
            a += u32::from(*v);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    b << 16 | a
}

// ---------------------------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------------------------

/// Puts each row through the filter that leaves the smallest differences, its number in front.
fn filter(stride: usize, rgb: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgb.len() + rgb.len() / stride);
    let zero = vec![0u8; stride];
    let mut tries: [Vec<u8>; 3] = [vec![0; stride], vec![0; stride], vec![0; stride]];
    let mut before: &[u8] = &zero;
    for row in rgb.chunks_exact(stride) {
        if row == before {
            // Up, and all of it zero.
            out.push(2);
            out.extend_from_slice(&zero);
            continue;
        }
        let [sub, up, paeth] = &mut tries;
        for (i, v) in row.iter().enumerate() {
            let b = before[i];
            let (a, c) = if i >= 3 { (row[i - 3], before[i - 3]) } else { (0, 0) };
            sub[i] = v.wrapping_sub(a);
            up[i] = v.wrapping_sub(b);
            let (p, q) = (i32::from(b) - i32::from(c), i32::from(a) - i32::from(c));
            let (pa, pb, pc) = (p.abs(), q.abs(), (p + q).abs());
            paeth[i] = v.wrapping_sub(if pa <= pb && pa <= pc {
                a
            } else if pb <= pc {
                b
            } else {
                c
            });
        }
        let cost = |r: &[u8]| r.iter().map(|v| u32::from((*v as i8).unsigned_abs())).sum::<u32>();
        // Plain rows keep drawings of a few flat colours repetitive, which matters more than their size.
        let costs = [(cost(sub), 1u8), (cost(up), 2), (cost(paeth), 4)];
        let (_, best) = costs.into_iter().min().unwrap_or((0, 1));
        out.push(best);
        out.extend_from_slice(match best {
            1 => sub,
            2 => up,
            _ => paeth,
        });
        before = row;
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Deflate
// ---------------------------------------------------------------------------------------------

const WINDOW: usize = 1 << 15;
const HASH_BITS: u32 = 15;
const LONGEST: usize = 258;
/// Symbols in each block, which has its own codes.
const BLOCK: usize = 1 << 16;
/// Order in which the lengths of the code length codes are written.
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

struct Bits {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits {
    /// Appends the low `n` bits of `v`, which has no others; 32 at most.
    fn put(&mut self, v: u32, n: u32) {
        self.acc |= u64::from(v) << self.n;
        self.n += n;
        if self.n >= 32 {
            self.out.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.n -= 32;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        while self.n > 0 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n = self.n.saturating_sub(8);
        }
        self.out
    }
}

/// Symbol, extra bits and their number for a length from 3 to 258.
fn length_code(len: usize) -> (usize, u32, u32) {
    match len {
        258 => (285, 0, 0),
        3..=10 => (254 + len, 0, 0),
        _ => {
            let v = (len - 3) as u32;
            let extra = v.ilog2() - 2;
            (257 + 4 * extra as usize + (v >> extra) as usize, v & ((1 << extra) - 1), extra)
        }
    }
}

/// Symbol, extra bits and their number for a distance from 1 to 32768.
fn distance_code(dist: usize) -> (usize, u32, u32) {
    let v = (dist - 1) as u32;
    if v < 4 {
        return (v as usize, 0, 0);
    }
    let extra = v.ilog2() - 1;
    (2 * extra as usize + (v >> extra) as usize, v & ((1 << extra) - 1), extra)
}

/// Raw deflate data: greedy matches against the last place with the same four bytes.
pub fn deflate(data: &[u8]) -> Vec<u8> {
    let mut bits = Bits { out: Vec::with_capacity(data.len() / 4 + 64), acc: 0, n: 0 };
    let mut heads = vec![u32::MAX; 1 << HASH_BITS];
    // Literals as they are, matches as length << 16 | distance.
    let mut tokens: Vec<u32> = Vec::with_capacity(BLOCK);
    let word = |i: usize| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    let slot = |w: u32| (w.wrapping_mul(0x9e37_79b1) >> (32 - HASH_BITS)) as usize;
    let mut i = 0;
    while i < data.len() {
        let mut token = u32::from(data[i]);
        let mut len = 1;
        if i + 4 <= data.len() {
            let w = word(i);
            let from = std::mem::replace(&mut heads[slot(w)], i as u32) as usize;
            if from < i && i - from <= WINDOW && word(from) == w {
                let most = LONGEST.min(data.len() - i);
                len = 4;
                while len < most && data[from + len] == data[i + len] {
                    len += 1;
                }
                token = (len as u32) << 16 | (i - from) as u32;
                // Enough of the places skipped to find what comes around again.
                let end = (i + len).min(data.len() - 3);
                for k in (i + 1..end).step_by(if len > 32 { 8 } else { 1 }) {
                    heads[slot(word(k))] = k as u32;
                }
            }
        }
        tokens.push(token);
        i += len;
        if tokens.len() == BLOCK {
            block(&mut bits, &tokens, i == data.len());
            tokens.clear();
        }
    }
    if !tokens.is_empty() || data.is_empty() {
        block(&mut bits, &tokens, true);
    }
    bits.finish()
}

/// Writes a block with codes made for it.
fn block(bits: &mut Bits, tokens: &[u32], last: bool) {
    let mut lits = [0u32; 286];
    let mut dists = [0u32; 30];
    lits[256] = 1;
    for t in tokens {
        if *t < 1 << 16 {
            lits[*t as usize] += 1;
        } else {
            lits[length_code((t >> 16) as usize).0] += 1;
            dists[distance_code((t & 0xffff) as usize).0] += 1;
        }
    }
    let lit_len = code_lengths(&lits, 15);
    let dist_len = code_lengths(&dists, 15);
    let used = |v: &[u8], least: usize| v.iter().rposition(|l| *l > 0).map_or(least, |p| (p + 1).max(least));
    let (nl, nd) = (used(&lit_len, 257), used(&dist_len, 1));

    // The lengths of both codes, with runs folded.
    let all: Vec<u8> = lit_len[..nl].iter().chain(&dist_len[..nd]).copied().collect();
    let mut folded: Vec<(usize, u32, u32)> = Vec::new();
    let mut i = 0;
    while i < all.len() {
        let v = all[i];
        let mut run = all[i..].iter().take_while(|x| **x == v).count();
        i += run;
        if v == 0 {
            while run >= 11 {
                let n = run.min(138);
                folded.push((18, n as u32 - 11, 7));
                run -= n;
            }
            if run >= 3 {
                folded.push((17, run as u32 - 3, 3));
                run = 0;
            }
        } else {
            folded.push((usize::from(v), 0, 0));
            run -= 1;
            while run >= 3 {
                let n = run.min(6);
                folded.push((16, n as u32 - 3, 2));
                run -= n;
            }
        }
        folded.extend(std::iter::repeat_n((usize::from(v), 0, 0), run));
    }
    let mut count = [0u32; 19];
    for (s, ..) in &folded {
        count[*s] += 1;
    }
    let len_len = code_lengths(&count, 7);
    let nc = ORDER.iter().rposition(|s| len_len[*s] > 0).map_or(4, |p| (p + 1).max(4));

    bits.put(u32::from(last), 1);
    bits.put(2, 2);
    bits.put(nl as u32 - 257, 5);
    bits.put(nd as u32 - 1, 5);
    bits.put(nc as u32 - 4, 4);
    for s in &ORDER[..nc] {
        bits.put(u32::from(len_len[*s]), 3);
    }
    let len_code = codes(&len_len);
    for (s, extra, n) in folded {
        bits.put(len_code[s], u32::from(len_len[s]));
        bits.put(extra, n);
    }
    let (lit_code, dist_code) = (codes(&lit_len), codes(&dist_len));
    for t in tokens {
        if *t < 1 << 16 {
            bits.put(lit_code[*t as usize], u32::from(lit_len[*t as usize]));
        } else {
            let (s, extra, n) = length_code((t >> 16) as usize);
            bits.put(lit_code[s], u32::from(lit_len[s]));
            bits.put(extra, n);
            let (s, extra, n) = distance_code((t & 0xffff) as usize);
            bits.put(dist_code[s], u32::from(dist_len[s]));
            bits.put(extra, n);
        }
    }
    bits.put(lit_code[256], u32::from(lit_len[256]));
}

/// Huffman code lengths for these counts, none above `most`.
fn code_lengths(count: &[u32], most: usize) -> Vec<u8> {
    let mut out = vec![0u8; count.len()];
    let mut leaves: Vec<(u32, usize)> = count.iter().enumerate().filter(|(_, c)| **c > 0).map(|(s, c)| (*c, s)).collect();
    leaves.sort_unstable();
    if leaves.len() < 2 {
        // A code needs a symbol, even one that never comes up.
        out[leaves.first().map_or(0, |l| l.1)] = 1;
        return out;
    }
    // Leaves first and then the inner nodes, which come out sorted as well.
    let n = leaves.len();
    let mut weight: Vec<u64> = leaves.iter().map(|l| u64::from(l.0)).collect();
    let mut parent = vec![0usize; 2 * n - 1];
    let (mut a, mut b) = (0, n);
    for node in n..2 * n - 1 {
        let mut sum = 0;
        for _ in 0..2 {
            let leaf = a < n && (b >= node || weight[a] <= weight[b]);
            let pick = if leaf { &mut a } else { &mut b };
            sum += weight[*pick];
            parent[*pick] = node;
            *pick += 1;
        }
        weight.push(sum);
    }
    let mut depth = vec![0usize; 2 * n - 1];
    let mut per = vec![0u32; most + 1];
    for k in (0..2 * n - 2).rev() {
        depth[k] = depth[parent[k]] + 1;
        if k < n {
            per[depth[k].min(most)] += 1;
        }
    }
    // Codes cut short take more than there is: give it back by lengthening others.
    let mut taken: u64 = (1..=most).map(|l| u64::from(per[l]) << (most - l)).sum();
    while taken > 1 << most {
        per[most] -= 1;
        for l in (1..most).rev() {
            if per[l] > 0 {
                per[l] -= 1;
                per[l + 1] += 2;
                break;
            }
        }
        taken -= 1;
    }
    let mut at = 0;
    for l in (1..=most).rev() {
        for _ in 0..per[l] {
            out[leaves[at].1] = l as u8;
            at += 1;
        }
    }
    out
}

/// Canonical codes for the lengths, bits reversed as deflate writes them.
fn codes(len: &[u8]) -> Vec<u32> {
    let mut per = [0u32; 16];
    for l in len {
        per[usize::from(*l)] += 1;
    }
    per[0] = 0;
    let mut next = [0u32; 17];
    for l in 1..=15 {
        next[l + 1] = (next[l] + per[l]) << 1;
    }
    len.iter()
        .map(|l| {
            if *l == 0 {
                return 0;
            }
            let c = next[usize::from(*l)];
            next[usize::from(*l)] += 1;
            c.reverse_bits() >> (32 - u32::from(*l))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use h1_core::inflate::inflate;

    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x2545_f491u32;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 24) as u8
            })
            .collect()
    }

    /// Reads a PNG written by `encode` back with the inflater of the workspace.
    fn decode(png: &[u8]) -> (usize, usize, Vec<u8>) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let mut at = 8;
        let (mut w, mut h, mut z, mut names) = (0, 0, Vec::new(), Vec::new());
        while at < png.len() {
            let n = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let body = &png[at + 8..at + 8 + n];
            let crc = u32::from_be_bytes(png[at + 8 + n..at + 12 + n].try_into().unwrap());
            assert_eq!(crc32(&png[at + 4..at + 8 + n]), crc);
            names.push(png[at + 4..at + 8].to_vec());
            match &png[at + 4..at + 8] {
                b"IHDR" => {
                    w = u32::from_be_bytes(body[..4].try_into().unwrap()) as usize;
                    h = u32::from_be_bytes(body[4..8].try_into().unwrap()) as usize;
                    assert_eq!(&body[8..], [8, 2, 0, 0, 0]);
                }
                b"IDAT" => z.extend_from_slice(body),
                _ => {}
            }
            at += 12 + n;
        }
        assert_eq!(names, [b"IHDR", b"IDAT", b"IEND"]);
        assert_eq!(u16::from_be_bytes([z[0], z[1]]) % 31, 0);
        let rows = inflate(&z, true, 0, usize::MAX).0;
        assert_eq!(adler32(&rows).to_be_bytes(), z[z.len() - 4..]);
        assert_eq!(rows.len(), h * (3 * w + 1));
        let mut out = vec![0u8; 3 * w * h];
        for y in 0..h {
            let row = &rows[y * (3 * w + 1)..][..3 * w + 1];
            for x in 0..3 * w {
                let get = |dx: usize, dy: usize| if x < dx || y < dy { 0 } else { out[(y - dy) * 3 * w + x - dx] };
                let (a, b, c) = (get(3, 0), get(0, 1), get(3, 1));
                let p = i32::from(a) + i32::from(b) - i32::from(c);
                let near = |v: u8| (p - i32::from(v)).abs();
                let guess = match row[0] {
                    1 => a,
                    2 => b,
                    4 if near(a) <= near(b) && near(a) <= near(c) => a,
                    4 if near(b) <= near(c) => b,
                    4 => c,
                    f => panic!("filter {f}"),
                };
                out[y * 3 * w + x] = row[1 + x].wrapping_add(guess);
            }
        }
        (w, h, out)
    }

    #[test]
    fn checksums() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        assert_eq!(adler32(&vec![255; 100_000]), adler32(&vec![255; 100_000]));
    }

    #[test]
    fn deflate_goes_through_inflate() {
        let mut runs = Vec::new();
        for i in 0..4000usize {
            runs.extend(std::iter::repeat_n((i * 7) as u8, i % 300));
        }
        // Counts that grow like Fibonacci's make the deepest trees, beyond fifteen bits.
        let mut deep = Vec::new();
        let (mut a, mut b) = (1usize, 1usize);
        for s in 0..24u8 {
            deep.extend(noise(a).into_iter().flat_map(|v| [s, 100 + (v & 1)]));
            (a, b) = (b, a + b);
        }
        for data in [vec![], vec![7], b"abc".to_vec(), vec![0; 1 << 20], noise(300_000), runs, deep] {
            let z = deflate(&data);
            assert!(inflate(&z, false, 0, usize::MAX).0 == data, "{} bytes", data.len());
            assert!(z.len() <= data.len() + data.len() / 50 + 200);
        }
        assert!(deflate(&vec![0; 1 << 20]).len() < 3000);
    }

    #[test]
    fn code_lengths_stay_in_bounds() {
        let fib: Vec<u32> = (0..40).scan((1u32, 1u32), |s, _| { *s = (s.1, s.0 + s.1); Some(s.0) }).collect();
        for most in [7, 15] {
            let l = code_lengths(&fib, most);
            assert!(l.iter().all(|v| (1..=most as u8).contains(v)));
            assert_eq!(l.iter().map(|v| 1u64 << (most - usize::from(*v))).sum::<u64>(), 1 << most);
        }
        assert_eq!(code_lengths(&[0, 0], 15), [1, 0]);
        assert_eq!(code_lengths(&[0, 9], 15), [0, 1]);
    }

    #[test]
    fn png_comes_back() {
        for (w, h) in [(1, 1), (3, 2), (257, 33), (1000, 70)] {
            let photo = noise(3 * w * h);
            assert!(decode(&encode(w, h, &photo)) == (w, h, photo));
            let mut page = vec![255u8; 3 * w * h];
            for (i, p) in page.chunks_exact_mut(3).enumerate() {
                if i % 11 < 3 {
                    p.copy_from_slice(&[(i / 9) as u8, 40, (i % w) as u8]);
                }
            }
            assert!(decode(&encode(w, h, &page)) == (w, h, page));
        }
    }

    #[test]
    fn bitmaps() {
        let rgb: Vec<u8> = (0..3 * 5 * 4).collect();
        let b = bitmap(&rgb, 15, [1, 2, 3, 2]);
        assert_eq!((b.len(), &b[..2]), (54 + 2 * 12, &b"BM"[..]));
        assert_eq!(&b[18..26], [3, 0, 0, 0, 254, 255, 255, 255]);
        assert_eq!(&b[54..66], [35, 34, 33, 38, 37, 36, 41, 40, 39, 0, 0, 0]);
    }
}
