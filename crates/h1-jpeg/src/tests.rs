//! The decoder that shares its work out gives what the one that does not gives: the same bytes for
//! what can be read, and the same refusal for what cannot.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{Decoded, Each, Error, Limits, Share, decode, decode_abreast, decode_with};

const NAMES: [&str; 16] = [
    "gray.jpg",
    "rgb_444.jpg",
    "rgb_422.jpg",
    "rgb_420.jpg",
    "rgb_440.jpg",
    "rgb_411.jpg",
    "rgb_3x2.jpg",
    "progressive_420.jpg",
    "progressive_444.jpg",
    "restart_420.jpg",
    "non_interleaved.jpg",
    "optimized_huff.jpg",
    "adobe_rgb.jpg",
    "adobe_ycck.jpg",
    "ext_seq_16bit_dqt.jpg",
    "seq_12bit.jpg",
];

fn load(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("data").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn limits() -> Limits {
    Limits { max_pixels: 1 << 22, max_alloc_bytes: 64 << 20, until: None }
}

/// Calls on three threads, each taking the next number nobody has taken.
fn threads(total: usize, f: &(dyn Fn(usize) + Sync)) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= total {
                        break;
                    }
                    f(i);
                }
            });
        }
    });
}

/// Calls from the last number to the first.
fn backwards(total: usize, f: &(dyn Fn(usize) + Sync)) {
    for i in (0..total).rev() {
        f(i);
    }
}

fn same(a: &Result<Decoded, Error>, b: &Result<Decoded, Error>) -> bool {
    match (a, b) {
        (Ok(a), Ok(b)) => (a.width, a.height, a.components) == (b.width, b.height, b.components) && a.data == b.data,
        (Err(a), Err(b)) => a == b,
        _ => false,
    }
}

/// Whether sharing out `data` with `room` MCU rows kept at a time gives what not sharing it gives.
fn agrees(data: &[u8], transform: Option<bool>, scale: u8, room: usize, each: Each<'_>) -> bool {
    let plain = decode(data, transform, scale, &limits());
    let shared = decode_with(data, transform, scale, &limits(), Some(Share { width: 3, each, room: Some(room) }));
    same(&plain, &shared)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() >> 11) as usize % n }
    }

    fn between(&mut self, a: i32, b: i32) -> i32 {
        a + self.below((b - a + 1) as usize) as i32
    }
}

/// The bits of a scan, with the byte that looks like a marker followed by the zero that says it is
/// not one.
struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, code: u32, len: u32) {
        if len == 0 {
            return;
        }
        self.acc = (self.acc << len) | (code & ((1 << len) - 1));
        self.n += len;
        while self.n >= 8 {
            let b = (self.acc >> (self.n - 8)) as u8;
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0);
            }
            self.n -= 8;
        }
        self.acc &= (1 << self.n) - 1;
    }

    fn flush(&mut self) {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put((1 << pad) - 1, pad);
        }
    }
}

/// How many bits tell a number among those as large as it.
fn bits_of(v: i32) -> u32 {
    32 - v.unsigned_abs().leading_zeros()
}

/// What an image made here is like.
struct Shape {
    width: u16,
    height: u16,
    /// How many blocks across and down each component has in an MCU.
    samp: Vec<(u8, u8)>,
    /// MCUs between restart markers, or zero for none.
    restart: u16,
    /// The colour transform an Adobe segment names, if there is to be one.
    adobe: Option<u8>,
}

/// The code of a symbol of the table for the other coefficients written by `image`: the end of the
/// block, sixteen zeros, and then every run of zeros with every size.
fn ac_code(sym: u8) -> u32 {
    match sym {
        0x00 => 0,
        0xF0 => 1,
        _ => 2 + u32::from(sym >> 4) * 10 + u32::from(sym & 15) - 1,
    }
}

/// One block of coefficients picked at random: the first as its difference from the one before of
/// its component, and the others as runs of zeros and a number.
fn block(rng: &mut Rng, bits: &mut Bits, pred: &mut i32) {
    let dc = (*pred + rng.between(-64, 64)).clamp(-900, 900);
    let diff = dc - *pred;
    *pred = dc;
    let size = bits_of(diff);
    bits.put(size, 4);
    bits.put(if diff >= 0 { diff as u32 } else { (diff + (1 << size) - 1) as u32 }, size);

    // Some blocks are the first coefficient alone, some are nearly full.
    let kind = rng.below(8);
    let reach = match kind {
        0 | 1 => 0,
        2 => 40,
        _ => 6,
    };
    let mut k = 1usize;
    while k < 64 {
        let run = rng.below(reach + 1);
        if reach == 0 || k + run > 63 {
            bits.put(ac_code(0x00), 8);
            return;
        }
        let mut left = run;
        while left >= 16 {
            bits.put(ac_code(0xF0), 8);
            left -= 16;
        }
        let v = match rng.between(-30, 30) {
            0 => 1,
            v => v,
        };
        let size = bits_of(v);
        bits.put(ac_code(((left as u8) << 4) | size as u8), 8);
        bits.put(if v >= 0 { v as u32 } else { (v + (1 << size) - 1) as u32 }, size);
        k += run + 1;
        if rng.below(4) == 0 && k < 64 {
            bits.put(ac_code(0x00), 8);
            return;
        }
    }
}

/// A baseline image of that shape with coefficients picked at random, and where its scan starts.
fn image(rng: &mut Rng, shape: &Shape) -> (Vec<u8>, usize) {
    let nc = shape.samp.len();
    let mut out = vec![0xFF, 0xD8];
    if let Some(transform) = shape.adobe {
        out.extend_from_slice(&[0xFF, 0xEE, 0x00, 0x0E]);
        out.extend_from_slice(b"Adobe");
        out.extend_from_slice(&[0x00, 0x64, 0, 0, 0, 0, transform]);
    }
    out.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, 0x00]);
    out.extend((0..64).map(|k| 1 + (k % 3) as u8));
    out.extend_from_slice(&[0xFF, 0xC0, 0x00, 8 + 3 * nc as u8, 8]);
    out.extend_from_slice(&shape.height.to_be_bytes());
    out.extend_from_slice(&shape.width.to_be_bytes());
    out.push(nc as u8);
    for (i, &(h, v)) in shape.samp.iter().enumerate() {
        out.extend_from_slice(&[i as u8 + 1, (h << 4) | v, 0]);
    }
    // The first coefficients: twelve sizes, each with a code of four bits.
    out.extend_from_slice(&[0xFF, 0xC4, 0x00, 19 + 12, 0x00]);
    out.extend((1..=16).map(|len| if len == 4 { 12u8 } else { 0 }));
    out.extend(0..12u8);
    // The others: the end of the block, sixteen zeros, and every run with every size, each with a
    // code of eight bits.
    out.extend_from_slice(&[0xFF, 0xC4, 0x00, 19 + 162, 0x10]);
    out.extend((1..=16).map(|len| if len == 8 { 162u8 } else { 0 }));
    out.extend_from_slice(&[0x00, 0xF0]);
    out.extend((0..16u8).flat_map(|run| (1..=10u8).map(move |size| (run << 4) | size)));
    if shape.restart > 0 {
        out.extend_from_slice(&[0xFF, 0xDD, 0x00, 0x04]);
        out.extend_from_slice(&shape.restart.to_be_bytes());
    }
    out.extend_from_slice(&[0xFF, 0xDA, 0x00, 6 + 2 * nc as u8, nc as u8]);
    for i in 0..nc {
        out.extend_from_slice(&[i as u8 + 1, 0x00]);
    }
    out.extend_from_slice(&[0, 63, 0]);
    let start = out.len();

    let (hmax, vmax) = shape.samp.iter().fold((1, 1), |(h, v), &(a, b)| (h.max(a), v.max(b)));
    // A lone component is not interleaved: a block is an MCU.
    let (units, per): (usize, Vec<usize>) = if nc == 1 {
        (usize::from(shape.width).div_ceil(8) * usize::from(shape.height).div_ceil(8), vec![1])
    } else {
        let across = usize::from(shape.width).div_ceil(8 * usize::from(hmax));
        let down = usize::from(shape.height).div_ceil(8 * usize::from(vmax));
        (across * down, shape.samp.iter().map(|&(h, v)| usize::from(h) * usize::from(v)).collect())
    };
    let mut bits = Bits { out: Vec::new(), acc: 0, n: 0 };
    let mut preds = vec![0i32; nc];
    for unit in 0..units {
        if shape.restart > 0 && unit > 0 && unit % usize::from(shape.restart) == 0 {
            bits.flush();
            bits.out.extend_from_slice(&[0xFF, 0xD0 + ((unit / usize::from(shape.restart) - 1) % 8) as u8]);
            preds.fill(0);
        }
        for (ci, &blocks) in per.iter().enumerate() {
            for _ in 0..blocks {
                block(rng, &mut bits, &mut preds[ci]);
            }
        }
    }
    bits.flush();
    out.extend_from_slice(&bits.out);
    out.extend_from_slice(&[0xFF, 0xD9]);
    (out, start)
}

/// A shape picked at random, no larger than `width` by `height`.
fn shape(rng: &mut Rng, width: usize, height: usize) -> Shape {
    let samp = match rng.below(12) {
        0 => vec![(1, 1)],
        1 => vec![(2, 2)],
        2 => vec![(1, 2)],
        3 | 4 => vec![(1, 1), (1, 1), (1, 1)],
        5 | 6 => vec![(2, 2), (1, 1), (1, 1)],
        7 => vec![(2, 1), (1, 1), (1, 1)],
        8 => vec![(1, 2), (1, 1), (1, 1)],
        9 => vec![(4, 1), (1, 1), (1, 1)],
        10 => vec![(2, 2), (1, 1), (1, 1), (2, 2)],
        _ => loop {
            // No more than ten blocks to an MCU: a scan is not allowed more.
            let n = [1, 3, 4][rng.below(3)];
            let samp: Vec<(u8, u8)> = (0..n).map(|_| (1 + rng.below(4) as u8, 1 + rng.below(4) as u8)).collect();
            if samp.iter().map(|&(h, v)| u32::from(h) * u32::from(v)).sum::<u32>() <= 10 {
                break samp;
            }
        },
    };
    let restart = match rng.below(4) {
        0 => 1 + rng.below(40) as u16,
        _ => 0,
    };
    let adobe = match rng.below(4) {
        0 => Some(rng.below(3) as u8),
        _ => None,
    };
    Shape { width: 1 + rng.below(width) as u16, height: 1 + rng.below(height) as u16, samp, restart, adobe }
}

/// Spoils the scan of an image as a bad copy would: bytes changed, lost and added, the end cut off,
/// restart markers gone, out of turn or where there was none.
fn spoil(rng: &mut Rng, data: &mut Vec<u8>, start: usize) {
    for _ in 0..1 + rng.below(3) {
        if data.len() <= start + 2 {
            return;
        }
        let at = start + rng.below(data.len() - start);
        match rng.below(8) {
            0 => data[at] ^= 1 << rng.below(8),
            1 => data[at] = rng.next() as u8,
            2 => data.truncate(at),
            3 => {
                let n = (1 + rng.below(12)).min(data.len() - at);
                data.drain(at..at + n);
            }
            4 => {
                data.insert(at, 0xFF);
                data.insert(at + 1, 0xD0 + rng.below(8) as u8);
            }
            5 => {
                data.insert(at, 0xFF);
                data.insert(at + 1, rng.next() as u8);
            }
            _ => {
                // A restart marker, if there is one from here on, goes or changes its number.
                if let Some(i) = (at..data.len() - 1).find(|&i| data[i] == 0xFF && (0xD0..=0xD7).contains(&data[i + 1])) {
                    if rng.below(2) == 0 {
                        data.drain(i..i + 2);
                    } else {
                        data[i + 1] = 0xD0 + rng.below(8) as u8;
                    }
                }
            }
        }
    }
}

#[test]
fn the_files_at_every_size_however_many_rows_are_kept() {
    for name in NAMES {
        let data = load(name);
        for scale in [1u8, 2, 4, 8] {
            for transform in [None, Some(true), Some(false)] {
                for room in [1usize, 2, 3, 5, 1000] {
                    assert!(agrees(&data, transform, scale, room, &backwards), "{name} 1/{scale} {transform:?} room {room}");
                }
                assert!(agrees(&data, transform, scale, 2, &threads), "{name} 1/{scale} {transform:?} on threads");
            }
        }
    }
}

#[test]
fn images_of_every_shape() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for round in 0..600 {
        let shape = shape(&mut rng, 150, 220);
        let (data, _) = image(&mut rng, &shape);
        assert!(decode(&data, None, 1, &limits()).is_ok(), "round {round}: an image made here is not read");
        let scale = [1u8, 2, 4, 8][round % 4];
        let transform = [None, Some(true), Some(false)][round / 4 % 3];
        let room = 1 + rng.below(6);
        let each: Each<'_> = if round % 5 == 0 { &threads } else { &backwards };
        assert!(
            agrees(&data, transform, scale, room, each),
            "round {round}: {}x{} {:?} restart {} 1/{scale} {transform:?} room {room}",
            shape.width,
            shape.height,
            shape.samp,
            shape.restart
        );
    }
}

#[test]
fn spoilt_images_of_every_shape() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut read = 0usize;
    for round in 0..4000 {
        let shape = shape(&mut rng, 120, 160);
        let (mut data, start) = image(&mut rng, &shape);
        spoil(&mut rng, &mut data, start);
        let scale = [1u8, 2, 4, 8][round % 4];
        let room = 1 + rng.below(5);
        let each: Each<'_> = if round % 16 == 0 { &threads } else { &backwards };
        read += usize::from(decode(&data, None, scale, &limits()).is_ok());
        assert!(
            agrees(&data, None, scale, room, each),
            "round {round}: {}x{} {:?} restart {} 1/{scale} room {room}",
            shape.width,
            shape.height,
            shape.samp,
            shape.restart
        );
    }
    assert!(read > 2000, "only {read} of the spoilt images were read at all");
}

#[test]
fn spoilt_files() {
    let files: Vec<Vec<u8>> = NAMES.iter().map(|n| load(n)).collect();
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for round in 0..6000 {
        let mut data = files[rng.below(files.len())].clone();
        // Anywhere in the file, the headers too.
        let start = rng.below(data.len());
        spoil(&mut rng, &mut data, start);
        let scale = [1u8, 2, 4, 8][round % 4];
        let transform = [None, Some(true), Some(false)][round / 4 % 3];
        let room = 1 + rng.below(4);
        assert!(agrees(&data, transform, scale, room, &backwards), "round {round} 1/{scale} {transform:?} room {room}");
    }
}

#[test]
fn a_large_image_as_it_is_shared_out_for_real() {
    let mut rng = Rng(0x6A09_E667_F3BC_C908);
    for (width, height, samp, restart) in [
        (1600u16, 1200u16, vec![(2u8, 2u8), (1, 1), (1, 1)], 0u16),
        (1203, 911, vec![(1, 1), (1, 1), (1, 1)], 37),
        (2500, 700, vec![(1, 1)], 0),
        (901, 1500, vec![(2, 1), (1, 1), (1, 1), (2, 1)], 113),
    ] {
        let shape = Shape { width, height, samp, restart, adobe: None };
        let (mut data, start) = image(&mut rng, &shape);
        for spoilt in [false, true] {
            if spoilt {
                // A hole in the middle of the scan.
                let at = start + (data.len() - start) / 2;
                data.drain(at..at + 5);
            }
            for scale in [1u8, 2, 8] {
                let plain = decode(&data, None, scale, &limits());
                let shared = decode_abreast(&data, None, scale, &limits(), 3, &threads);
                assert!(plain.is_ok());
                assert!(same(&plain, &shared), "{width}x{height} 1/{scale} spoilt {spoilt}");
            }
        }
    }
}

#[test]
fn nobody_to_share_with_is_no_sharing() {
    let mut rng = Rng(0xBB67_AE85_84CA_A73B);
    let shape = Shape { width: 1600, height: 1200, samp: vec![(2, 2), (1, 1), (1, 1)], restart: 0, adobe: None };
    let (data, _) = image(&mut rng, &shape);
    let calls = AtomicUsize::new(0);
    let counting = |total: usize, f: &(dyn Fn(usize) + Sync)| {
        calls.fetch_add(1, Ordering::Relaxed);
        backwards(total, f);
    };
    let plain = decode(&data, None, 1, &limits());
    assert!(same(&plain, &decode_abreast(&data, None, 1, &limits(), 1, &counting)));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(same(&plain, &decode_abreast(&data, None, 1, &limits(), 4, &counting)));
    assert!(calls.load(Ordering::Relaxed) > 0);
}

#[test]
fn a_file_of_many_scans_is_given_up_when_its_time_is_over() {
    use std::time::{Duration, Instant};
    // One scan after another over the whole picture: nothing in the file says how long they take.
    for name in ["progressive_420.jpg", "progressive_444.jpg", "non_interleaved.jpg"] {
        let data = load(name);
        let by = |until| Limits { until, ..limits() };
        let late = by(Some(Instant::now()));
        assert_eq!(decode(&data, None, 1, &late).err(), Some(Error::LimitExceeded("time")), "{name}");
        assert_eq!(decode_abreast(&data, None, 1, &late, 3, &threads).err(), Some(Error::LimitExceeded("time")), "{name}");
        let soon = by(Some(Instant::now() + Duration::from_secs(3600)));
        let plain = decode(&data, None, 1, &limits());
        assert!(plain.is_ok() && same(&plain, &decode(&data, None, 1, &soon)), "{name}");
    }
}
