//! Test-only encoders and helpers.
//!
//! The encoders are deliberately naive: contexts are gathered pixel by pixel from lists of positions
//! written down from the figures of the standard, so that they share no code with the decoder.

pub mod segments;

use crate::Limits;
use crate::arith::{Context, STATES};
use crate::bitmap::{CombineOp, Plane};
use crate::budget::Budget;

/// Deterministic pseudo-random numbers.
pub struct XorShift(u64);

impl XorShift {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A number from 0 to `bound - 1`.
    pub fn below(&mut self, bound: u32) -> u32 {
        ((self.next() >> 32) % u64::from(bound.max(1))) as u32
    }
}

/// A budget that no reasonable test exhausts.
pub fn big_budget() -> Budget {
    Budget::new(&Limits {
        max_pixels: 1 << 28,
        max_alloc_bytes: 1 << 30,
        until: None,
    })
}

/// A bitmap with one byte per pixel.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Image {
    pub width: i64,
    pub height: i64,
    pixels: Vec<u8>,
}

impl Image {
    pub fn from_fn(width: i64, height: i64, mut pixel: impl FnMut(i64, i64) -> bool) -> Self {
        let mut pixels = Vec::new();
        for y in 0..height {
            for x in 0..width {
                pixels.push(u8::from(pixel(x, y)));
            }
        }
        Self {
            width,
            height,
            pixels,
        }
    }

    /// Blobs, empty rows, repeated rows and some noise.
    pub fn random(width: i64, height: i64, rng: &mut XorShift) -> Self {
        let mut image = Self::from_fn(width, height, |_, _| false);
        for y in 0..height {
            let kind = rng.below(5);
            let mut ink = 0;
            for x in 0..width {
                let value = match kind {
                    0 => 0,
                    1 => image.get(x, y - 1),
                    2 => rng.below(2),
                    _ => {
                        if rng.below(6) == 0 {
                            ink ^= 1;
                        }
                        ink
                    }
                };
                image.pixels[(y * width + x) as usize] = value as u8;
            }
        }
        image
    }

    /// 0 outside the image.
    pub fn get(&self, x: i64, y: i64) -> u32 {
        if (0..self.width).contains(&x) && (0..self.height).contains(&y) {
            u32::from(self.pixels[(y * self.width + x) as usize])
        } else {
            0
        }
    }

    /// Combines `other` into this image with its top left corner at (`x`, `y`).
    pub fn draw(&mut self, other: &Image, x: i64, y: i64, op: CombineOp) {
        for row in 0..other.height {
            for column in 0..other.width {
                let (to_x, to_y) = (x + column, y + row);
                if !(0..self.width).contains(&to_x) || !(0..self.height).contains(&to_y) {
                    continue;
                }
                let old = self.get(to_x, to_y);
                let new = other.get(column, row);
                let value = match op {
                    CombineOp::Or => old | new,
                    CombineOp::And => old & new,
                    CombineOp::Xor => old ^ new,
                    CombineOp::Xnor => 1 ^ old ^ new,
                    CombineOp::Replace => new,
                };
                self.pixels[(to_y * self.width + to_x) as usize] = value as u8;
            }
        }
    }

    pub fn to_plane(&self, budget: &Budget) -> Plane {
        let mut plane = Plane::new(self.width as u32, self.height as u32, false, budget).unwrap();
        let stride = plane.stride();
        for y in 0..self.height {
            for x in 0..self.width {
                if self.get(x, y) == 1 {
                    plane.data_mut()[y as usize * stride + x as usize / 8] |= 0x80 >> (x % 8);
                }
            }
        }
        plane
    }

    /// The rows packed like those of a [`crate::Bitmap`].
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = BitWriter::default();
        for y in 0..self.height {
            for x in 0..self.width {
                out.bits(self.get(x, y).into(), 1);
            }
            out.bytes(&[]);
        }
        out.finish()
    }

    pub fn from_plane(plane: &Plane) -> Self {
        Self::from_fn(plane.width().into(), plane.height().into(), |x, y| {
            plane.get(x, y) == 1
        })
    }
}

/// The MQ encoder (Annex E.2), following the flow charts.
pub struct MqEncoder {
    /// Output, after a first byte that is not part of it.
    out: Vec<u8>,
    a: u32,
    c: u32,
    ct: u32,
}

impl MqEncoder {
    pub fn new() -> Self {
        Self {
            out: vec![0],
            a: 0x8000,
            c: 0,
            ct: 12,
        }
    }

    pub fn encode(&mut self, cx: &mut Context, bit: u32) {
        let state = STATES[usize::from(cx.0)];
        let qe = u32::from(state.qe);
        self.a -= qe;
        if bit == u32::from(cx.0 & 1) {
            if self.a & 0x8000 != 0 {
                self.c += qe;
                return;
            }
            if self.a < qe {
                self.a = qe;
            } else {
                self.c += qe;
            }
            *cx = state.after_mps;
        } else {
            if self.a < qe {
                self.c += qe;
            } else {
                self.a = qe;
            }
            *cx = state.after_lps;
        }
        loop {
            self.a <<= 1;
            self.c <<= 1;
            self.ct -= 1;
            if self.ct == 0 {
                self.byte_out();
            }
            if self.a & 0x8000 != 0 {
                break;
            }
        }
    }

    fn byte_out(&mut self) {
        let last = self.out.last_mut().unwrap();
        if *last != 0xFF && self.c >= 0x800_0000 {
            *last += 1;
            if *last == 0xFF {
                self.c &= 0x7FF_FFFF;
            }
        }
        if *last == 0xFF {
            self.out.push((self.c >> 20) as u8);
            self.c &= 0xF_FFFF;
            self.ct = 7;
        } else {
            self.out.push((self.c >> 19) as u8);
            self.c &= 0x7_FFFF;
            self.ct = 8;
        }
    }

    /// FLUSH: the coded bytes, ending in FF AC.
    pub fn finish(mut self) -> Vec<u8> {
        let limit = self.c + self.a;
        self.c |= 0xFFFF;
        if self.c >= limit {
            self.c -= 0x8000;
        }
        self.c <<= self.ct;
        self.byte_out();
        self.c <<= self.ct;
        self.byte_out();
        if self.out.last() != Some(&0xFF) {
            self.out.push(0xFF);
        }
        self.out.push(0xAC);
        self.out.remove(0);
        self.out
    }
}

/// Encoder for one arithmetic integer coding procedure (Annex A.2).
pub struct IntEncoder {
    contexts: Vec<Context>,
}

impl IntEncoder {
    pub fn new() -> Self {
        Self {
            contexts: vec![Context::default(); 512],
        }
    }

    pub fn encode(&mut self, mq: &mut MqEncoder, value: Option<i64>) {
        let magnitude = value.map_or(0, i64::abs);
        let sign = value.is_none_or(|v| v < 0);
        let (prefix, bits, offset) = match magnitude {
            0..=3 => ("0", 2, 0),
            4..=19 => ("10", 4, 4),
            20..=83 => ("110", 6, 20),
            84..=339 => ("1110", 8, 84),
            340..=4435 => ("11110", 12, 340),
            _ => ("11111", 32, 4436),
        };
        let mut code = String::from(if sign { "1" } else { "0" });
        code += prefix;
        code += &format!("{:0width$b}", magnitude - offset, width = bits);
        let mut prev = 1;
        for bit in code.bytes().map(|b| usize::from(b - b'0')) {
            mq.encode(&mut self.contexts[prev], bit as u32);
            prev = if prev < 256 {
                prev * 2 + bit
            } else {
                (prev * 2 + bit) % 512 + 256 * usize::from((prev * 2 + bit) % 512 < 256)
            };
        }
    }
}

/// Encoder for the symbol ID coding procedure (Annex A.3).
pub struct SymbolIdEncoder {
    bits: u32,
    contexts: Vec<Context>,
}

impl SymbolIdEncoder {
    pub fn new(bits: u32) -> Self {
        Self {
            bits,
            contexts: vec![Context::default(); 1 << bits],
        }
    }

    pub fn encode(&mut self, mq: &mut MqEncoder, id: usize) {
        let mut prev = 1;
        for i in (0..self.bits).rev() {
            let bit = id >> i & 1;
            mq.encode(&mut self.contexts[prev], bit as u32);
            prev = prev * 2 + bit;
        }
    }
}

/// The nominal adaptive pixel positions of each generic region template (Table 5, 7.4.6.3).
pub fn nominal_at(template: u8) -> Vec<(i8, i8)> {
    match template {
        0 => vec![(3, -1), (-3, -1), (2, -2), (-2, -2)],
        1 => vec![(3, -1)],
        _ => vec![(2, -1)],
    }
}

/// Positions of the template pixels, most significant context bit first (Figures 3 to 6, 8 to 11).
fn generic_template(template: u8, at: &[(i8, i8)]) -> Vec<(i64, i64)> {
    let a = |i: usize| (i64::from(at[i].0), i64::from(at[i].1));
    match template {
        0 => vec![
            a(3),
            (-1, -2),
            (0, -2),
            (1, -2),
            a(2),
            a(1),
            (-2, -1),
            (-1, -1),
            (0, -1),
            (1, -1),
            (2, -1),
            a(0),
            (-4, 0),
            (-3, 0),
            (-2, 0),
            (-1, 0),
        ],
        1 => vec![
            (-1, -2),
            (0, -2),
            (1, -2),
            (2, -2),
            (-2, -1),
            (-1, -1),
            (0, -1),
            (1, -1),
            (2, -1),
            a(0),
            (-3, 0),
            (-2, 0),
            (-1, 0),
        ],
        2 => vec![
            (-1, -2),
            (0, -2),
            (1, -2),
            (-2, -1),
            (-1, -1),
            (0, -1),
            (1, -1),
            a(0),
            (-2, 0),
            (-1, 0),
        ],
        _ => vec![
            (-3, -1),
            (-2, -1),
            (-1, -1),
            (0, -1),
            (1, -1),
            a(0),
            (-4, 0),
            (-3, 0),
            (-2, 0),
            (-1, 0),
        ],
    }
}

/// Encodes generic regions; keeps its contexts from one image to the next.
pub struct GenericEncoder {
    template: Vec<(i64, i64)>,
    typical_context: Option<usize>,
    contexts: Vec<Context>,
}

impl GenericEncoder {
    // The digits are grouped by rows of the template.
    #[allow(clippy::unusual_byte_groupings)]
    pub fn new(template: u8, at: &[(i8, i8)], typical: bool) -> Self {
        // Figures 8 to 11, read in the order of `generic_template`.
        let typical_context = match template {
            0 => 0b10011_0110010_0101,
            1 => 0b0011_110010_101,
            2 => 0b001_11001_01,
            _ => 0b011001_0101,
        };
        Self {
            template: generic_template(template, at),
            typical_context: typical.then_some(typical_context),
            contexts: vec![Context::default(); 1 << 16],
        }
    }

    pub fn encode(&mut self, mq: &mut MqEncoder, image: &Image, skip: Option<&Image>) {
        let mut previous_typical = 0;
        for y in 0..image.height {
            if let Some(cx) = self.typical_context {
                let typical =
                    u32::from((0..image.width).all(|x| image.get(x, y) == image.get(x, y - 1)));
                mq.encode(&mut self.contexts[cx], typical ^ previous_typical);
                previous_typical = typical;
                if typical == 1 {
                    continue;
                }
            }
            for x in 0..image.width {
                if skip.is_some_and(|skip| skip.get(x, y) == 1) {
                    continue;
                }
                let cx = self.template.iter().fold(0, |cx, (dx, dy)| {
                    cx << 1 | image.get(x + dx, y + dy) as usize
                });
                mq.encode(&mut self.contexts[cx], image.get(x, y));
            }
        }
    }
}

/// Encodes generic refinement regions; keeps its contexts from one image to the next.
pub struct RefinementEncoder {
    /// Pixels of the image being coded, then pixels of the reference (Figures 12 and 13).
    coded: Vec<(i64, i64)>,
    reference: Vec<(i64, i64)>,
    typical: bool,
    contexts: Vec<Context>,
}

impl RefinementEncoder {
    pub fn new(template: u8, at: &[(i8, i8)], typical: bool) -> Self {
        let a = |i: usize| (i64::from(at[i].0), i64::from(at[i].1));
        let (coded, reference) = if template == 0 {
            (
                vec![a(0), (0, -1), (1, -1), (-1, 0)],
                vec![
                    a(1),
                    (0, -1),
                    (1, -1),
                    (-1, 0),
                    (0, 0),
                    (1, 0),
                    (-1, 1),
                    (0, 1),
                    (1, 1),
                ],
            )
        } else {
            (
                vec![(-1, -1), (0, -1), (1, -1), (-1, 0)],
                vec![(0, -1), (-1, 0), (0, 0), (1, 0), (0, 1), (1, 1)],
            )
        };
        Self {
            coded,
            reference,
            typical,
            contexts: vec![Context::default(); 1 << 13],
        }
    }

    pub fn encode(
        &mut self,
        mq: &mut MqEncoder,
        image: &Image,
        reference: &Image,
        (dx, dy): (i64, i64),
    ) {
        let referred = |x: i64, y: i64| reference.get(x - dx, y - dy);
        // Figures 14 and 15: only the reference pixel under the coded one is set.
        let center = self.reference.iter().position(|&p| p == (0, 0)).unwrap();
        let typical_context = 1 << (self.reference.len() - 1 - center);
        let uniform = |x: i64, y: i64| {
            let sum: u32 = (-1..=1)
                .flat_map(|j| (-1..=1).map(move |i| (i, j)))
                .map(|(i, j)| referred(x + i, y + j))
                .sum();
            sum == 0 || sum == 9
        };
        let mut previous_typical = 0;
        for y in 0..image.height {
            let mut typical = 0;
            if self.typical {
                typical = u32::from(
                    (0..image.width).all(|x| !uniform(x, y) || image.get(x, y) == referred(x, y)),
                );
                mq.encode(
                    &mut self.contexts[typical_context],
                    typical ^ previous_typical,
                );
                previous_typical = typical;
            }
            for x in 0..image.width {
                if typical == 1 && uniform(x, y) {
                    continue;
                }
                let mut cx = 0;
                for (i, j) in &self.coded {
                    cx = cx << 1 | image.get(x + i, y + j) as usize;
                }
                for (i, j) in &self.reference {
                    cx = cx << 1 | referred(x + i, y + j) as usize;
                }
                mq.encode(&mut self.contexts[cx], image.get(x, y));
            }
        }
    }
}

/// Collects bits, most significant first.
#[derive(Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    used: u32,
}

impl BitWriter {
    pub fn bits(&mut self, value: u64, count: u32) {
        for i in (0..count).rev() {
            if self.used == 0 {
                self.bytes.push(0);
            }
            *self.bytes.last_mut().unwrap() |= ((value >> i & 1) as u8) << (7 - self.used);
            self.used = (self.used + 1) % 8;
        }
    }

    /// Appends a code written with the characters `0` and `1`.
    pub fn code(&mut self, code: &str) {
        for digit in code.bytes() {
            self.bits(u64::from(digit - b'0'), 1);
        }
    }

    /// Pads with 0 bits to a byte boundary, then appends whole bytes.
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.used = 0;
        self.bytes.extend_from_slice(bytes);
    }

    pub fn finish(self) -> Vec<u8> {
        self.bytes
    }
}
