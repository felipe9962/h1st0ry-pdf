//! Arithmetic coding: the MQ decoder (T.88 Annex E) and the integer and symbol ID decoding
//! procedures built on it (Annex A).

use crate::Error;
use crate::budget::{Budget, Held};

/// One adaptive context: the index of its state in Table E.1 times two, plus the more probable symbol.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Context(pub u8);

#[derive(Clone, Copy)]
pub(crate) struct State {
    pub qe: u16,
    /// The context after decoding the more probable symbol.
    pub after_mps: Context,
    /// The context after decoding the less probable symbol.
    pub after_lps: Context,
}

/// Table E.1: Qe, NMPS, NLPS and SWITCH of each state.
const TABLE_E1: [(u16, u8, u8, u8); 47] = [
    (0x5601, 1, 1, 1),
    (0x3401, 2, 6, 0),
    (0x1801, 3, 9, 0),
    (0x0AC1, 4, 12, 0),
    (0x0521, 5, 29, 0),
    (0x0221, 38, 33, 0),
    (0x5601, 7, 6, 1),
    (0x5401, 8, 14, 0),
    (0x4801, 9, 14, 0),
    (0x3801, 10, 14, 0),
    (0x3001, 11, 17, 0),
    (0x2401, 12, 18, 0),
    (0x1C01, 13, 20, 0),
    (0x1601, 29, 21, 0),
    (0x5601, 15, 14, 1),
    (0x5401, 16, 14, 0),
    (0x5101, 17, 15, 0),
    (0x4801, 18, 16, 0),
    (0x3801, 19, 17, 0),
    (0x3401, 20, 18, 0),
    (0x3001, 21, 19, 0),
    (0x2801, 22, 19, 0),
    (0x2401, 23, 20, 0),
    (0x2201, 24, 21, 0),
    (0x1C01, 25, 22, 0),
    (0x1801, 26, 23, 0),
    (0x1601, 27, 24, 0),
    (0x1401, 28, 25, 0),
    (0x1201, 29, 26, 0),
    (0x1101, 30, 27, 0),
    (0x0AC1, 31, 28, 0),
    (0x09C1, 32, 29, 0),
    (0x08A1, 33, 30, 0),
    (0x0521, 34, 31, 0),
    (0x0441, 35, 32, 0),
    (0x02A1, 36, 33, 0),
    (0x0221, 37, 34, 0),
    (0x0141, 38, 35, 0),
    (0x0111, 39, 36, 0),
    (0x0085, 40, 37, 0),
    (0x0049, 41, 38, 0),
    (0x0025, 42, 39, 0),
    (0x0015, 43, 40, 0),
    (0x0009, 44, 41, 0),
    (0x0005, 45, 42, 0),
    (0x0001, 45, 43, 0),
    (0x5601, 46, 46, 0),
];

/// Table E.1 indexed by context. The size is a power of two so that masking the index is enough to
/// stay inside; no context ever holds a value past the 94 real entries.
pub(crate) static STATES: [State; 128] = {
    let unused = State {
        qe: 0x5601,
        after_mps: Context(0),
        after_lps: Context(0),
    };
    let mut states = [unused; 128];
    let mut i = 0;
    while i < TABLE_E1.len() {
        let (qe, nmps, nlps, switch) = TABLE_E1[i];
        let mut mps = 0;
        while mps < 2 {
            states[i * 2 + mps as usize] = State {
                qe,
                after_mps: Context(nmps * 2 + mps),
                after_lps: Context(nlps * 2 + (mps ^ switch)),
            };
            mps += 1;
        }
        i += 1;
    }
    states
};

/// How many bytes past the end of truncated data the decoder may consume before the output counts
/// as made up: the code register looks that far ahead.
const LOOK_AHEAD: u32 = 3;

/// The MQ arithmetic decoder (Annex E.3).
pub(crate) struct MqDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    c: u32,
    a: u32,
    ct: u32,
    truncated: bool,
    overrun: u32,
}

impl<'a> MqDecoder<'a> {
    /// INITDEC (Figure E.20).
    ///
    /// Past the end of `data` the decoder reads 1 bits. That is legitimate, encoders may drop such
    /// bytes, unless the data is known to be `truncated`: see [`MqDecoder::exhausted`].
    pub fn new(data: &'a [u8], truncated: bool) -> Self {
        let mut decoder = Self {
            data,
            pos: 0,
            c: 0,
            a: 0x8000,
            ct: 0,
            truncated,
            overrun: 0,
        };
        decoder.c = decoder.byte(0) << 16;
        decoder.byte_in();
        decoder.c <<= 7;
        decoder.ct -= 7;
        decoder
    }

    /// True once the decoder is producing symbols from data that was cut off.
    pub fn exhausted(&self) -> bool {
        self.truncated && self.overrun > LOOK_AHEAD
    }

    fn byte(&self, pos: usize) -> u32 {
        self.data.get(pos).map_or(0xFF, |&b| u32::from(b))
    }

    /// BYTEIN (Figure E.19). The additions can only wrap on corrupt data.
    fn byte_in(&mut self) {
        let next = self.byte(self.pos + 1);
        if self.pos + 1 >= self.data.len() {
            self.overrun = self.overrun.saturating_add(1);
        }
        if self.byte(self.pos) == 0xFF {
            if next > 0x8F {
                // A marker, or the end of the data: stay here and feed 1 bits.
                self.c = self.c.wrapping_add(0xFF00);
                self.ct = 8;
            } else {
                self.pos += 1;
                self.c = self.c.wrapping_add(next << 9);
                self.ct = 7;
            }
        } else {
            self.pos += 1;
            self.c = self.c.wrapping_add(next << 8);
            self.ct = 8;
        }
    }

    /// DECODE (Figures E.14 to E.18): decodes one bit in context `cx`.
    #[inline]
    pub fn decode(&mut self, cx: &mut Context) -> u32 {
        let state = &STATES[usize::from(cx.0 & 127)];
        let mps = u32::from(cx.0 & 1);
        let qe = u32::from(state.qe);
        self.a -= qe;
        let bit;
        if self.c >> 16 < qe {
            // LPS_EXCHANGE
            if self.a < qe {
                bit = mps;
                *cx = state.after_mps;
            } else {
                bit = mps ^ 1;
                *cx = state.after_lps;
            }
            self.a = qe;
        } else {
            self.c -= qe << 16;
            if self.a & 0x8000 != 0 {
                return mps;
            }
            // MPS_EXCHANGE
            if self.a < qe {
                bit = mps ^ 1;
                *cx = state.after_lps;
            } else {
                bit = mps;
                *cx = state.after_mps;
            }
        }
        self.renormalize();
        bit
    }

    /// RENORMD (Figure E.18), several shifts at a time.
    fn renormalize(&mut self) {
        // `a` is never 0: it is at least the Qe of some state.
        let mut shift = (self.a << 16).leading_zeros();
        self.a <<= shift;
        while shift > 0 {
            if self.ct == 0 {
                self.byte_in();
            }
            let step = shift.min(self.ct);
            self.c <<= step;
            self.ct -= step;
            shift -= step;
        }
    }
}

/// The contexts of one arithmetic integer decoding procedure (Annex A.2).
pub(crate) struct IntDecoder {
    contexts: [Context; 512],
}

impl IntDecoder {
    pub fn new() -> Self {
        Self {
            contexts: [Context::default(); 512],
        }
    }

    /// Decodes an integer; `None` is the out-of-band value.
    pub fn decode(&mut self, mq: &mut MqDecoder<'_>) -> Option<i64> {
        // Table A.1: number of value bits and offset after 0, 1, 2… prefix bits equal to 1.
        const RANGES: [(u32, i64); 5] = [(2, 0), (4, 4), (6, 20), (8, 84), (12, 340)];
        let mut prev = 1;
        let negative = self.bit(mq, &mut prev) == 1;
        let mut range = (32, 4436);
        for candidate in RANGES {
            if self.bit(mq, &mut prev) == 0 {
                range = candidate;
                break;
            }
        }
        let (bits, offset) = range;
        let mut value = 0i64;
        for _ in 0..bits {
            value = value << 1 | i64::from(self.bit(mq, &mut prev));
        }
        value += offset;
        match (negative, value) {
            (true, 0) => None,
            (true, _) => Some(-value),
            (false, _) => Some(value),
        }
    }

    /// Decodes an integer that cannot be out-of-band.
    pub fn decode_value(&mut self, mq: &mut MqDecoder<'_>) -> Result<i64, Error> {
        self.decode(mq)
            .ok_or(Error::InvalidData("unexpected out-of-band value"))
    }

    fn bit(&mut self, mq: &mut MqDecoder<'_>, prev: &mut usize) -> u32 {
        // Below 256 PREV holds all the bits so far, then the last eight under a leading 1.
        let bit = mq.decode(&mut self.contexts[*prev & 511]);
        let next = *prev << 1 | bit as usize;
        *prev = if *prev < 256 { next } else { next & 511 | 256 };
        bit
    }
}

/// The IAID decoding procedure (Annex A.3).
pub(crate) struct SymbolIdDecoder {
    bits: u32,
    contexts: Held<Context>,
}

impl SymbolIdDecoder {
    pub fn new(bits: u32, budget: &Budget) -> Result<Self, Error> {
        let size = 1usize
            .checked_shl(bits)
            .ok_or(Error::LimitExceeded("symbol ID length"))?;
        Ok(Self {
            bits,
            contexts: Held::filled(Context::default(), size, budget)?,
        })
    }

    pub fn decode(&mut self, mq: &mut MqDecoder<'_>) -> usize {
        let mut prev = 1;
        for _ in 0..self.bits {
            // `prev` has at most `bits` significant bits here, so it is below the array size.
            let bit = mq.decode(&mut self.contexts[prev]);
            prev = prev << 1 | bit as usize;
        }
        prev - (1 << self.bits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{IntEncoder, MqEncoder, SymbolIdEncoder, XorShift, big_budget};

    /// The test sequence of T.88 H.2: 256 bits coded with a single context.
    const H2_CODED: [u8; 30] = [
        0x84, 0xC7, 0x3B, 0xFC, 0xE1, 0xA1, 0x43, 0x04, 0x02, 0x20, 0x00, 0x00, 0x41, 0x0D, 0xBB,
        0x86, 0xF4, 0x31, 0x7F, 0xFF, 0x88, 0xFF, 0x37, 0x47, 0x1A, 0xDB, 0x6A, 0xDF, 0xFF, 0xAC,
    ];
    const H2_BITS: [u8; 32] = [
        0x00, 0x02, 0x00, 0x51, 0x00, 0x00, 0x00, 0xC0, 0x03, 0x52, 0x87, 0x2A, 0xAA, 0xAA, 0xAA,
        0xAA, 0x82, 0xC0, 0x20, 0x00, 0xFC, 0xD7, 0x9E, 0xF6, 0xBF, 0x7F, 0xED, 0x90, 0x4F, 0x46,
        0xA3, 0xBF,
    ];

    #[test]
    fn annex_h2_sequence_decodes() {
        let mut mq = MqDecoder::new(&H2_CODED, false);
        let mut cx = Context::default();
        for expected in H2_BITS {
            let byte = (0..8).fold(0, |byte, _| byte << 1 | mq.decode(&mut cx));
            assert_eq!(byte, u32::from(expected));
        }
    }

    /// Checks the encoder the other tests rely on against the standard's own data.
    #[test]
    fn annex_h2_sequence_encodes() {
        let mut encoder = MqEncoder::new();
        let mut cx = Context::default();
        for byte in H2_BITS {
            for i in (0..8).rev() {
                encoder.encode(&mut cx, u32::from(byte >> i) & 1);
            }
        }
        assert_eq!(encoder.finish(), H2_CODED);
    }

    #[test]
    fn many_contexts_round_trip() {
        let mut rng = XorShift::new(11);
        let bits: Vec<(usize, u32)> = (0..20_000)
            .map(|_| {
                let cx = rng.below(16) as usize;
                (cx, u32::from(rng.below(16) as usize > cx))
            })
            .collect();
        let mut encoder = MqEncoder::new();
        let mut contexts = [Context::default(); 16];
        for &(cx, bit) in &bits {
            encoder.encode(&mut contexts[cx], bit);
        }
        let coded = encoder.finish();
        let mut mq = MqDecoder::new(&coded, false);
        let mut contexts = [Context::default(); 16];
        for &(cx, bit) in &bits {
            assert_eq!(mq.decode(&mut contexts[cx]), bit);
        }
    }

    #[test]
    fn integers_round_trip() {
        // Both ends of every range of Table A.1, with both signs, and out-of-band.
        let mut values = vec![None, Some(0)];
        for edge in [
            1,
            3,
            4,
            19,
            20,
            83,
            84,
            339,
            340,
            4435,
            4436,
            2_000_000_000,
            0xFFFF_FFFF + 4436,
        ] {
            values.extend([Some(edge), Some(-edge), None]);
        }
        let mut encoder = MqEncoder::new();
        let mut int = IntEncoder::new();
        for &value in &values {
            int.encode(&mut encoder, value);
        }
        let coded = encoder.finish();
        let mut mq = MqDecoder::new(&coded, false);
        let mut int = IntDecoder::new();
        for &value in &values {
            assert_eq!(int.decode(&mut mq), value);
        }
    }

    #[test]
    fn symbol_ids_round_trip() {
        for bits in [0u32, 1, 5, 11] {
            let ids: Vec<usize> = (0..300).map(|i| (i * 7919) % (1 << bits)).collect();
            let mut encoder = MqEncoder::new();
            let mut id_encoder = SymbolIdEncoder::new(bits);
            for &id in &ids {
                id_encoder.encode(&mut encoder, id);
            }
            let coded = encoder.finish();
            let mut mq = MqDecoder::new(&coded, false);
            let mut decoder = SymbolIdDecoder::new(bits, &big_budget()).unwrap();
            for &id in &ids {
                assert_eq!(decoder.decode(&mut mq), id);
            }
        }
    }

    #[test]
    fn nothing_is_read_after_a_marker() {
        // FF 90 is the first marker, FF 8F the last pair that is data.
        for (second, is_marker) in [(0x8F, false), (0x90, true), (0xAC, true)] {
            let decisions = |rest: u8| {
                let mut data = H2_CODED[..10].to_vec();
                data.extend([0xFF, second, rest, !rest, rest]);
                let mut mq = MqDecoder::new(&data, false);
                let mut cx = Context::default();
                (0..1000).map(|_| mq.decode(&mut cx)).collect::<Vec<_>>()
            };
            assert_eq!(decisions(0x12) == decisions(0x55), is_marker, "{second:X}");
        }
    }

    #[test]
    fn only_truncated_data_runs_out() {
        for truncated in [false, true] {
            let mut mq = MqDecoder::new(&H2_CODED[..10], truncated);
            let mut cx = Context::default();
            assert!(!mq.exhausted());
            for _ in 0..1000 {
                mq.decode(&mut cx);
            }
            assert_eq!(mq.exhausted(), truncated);
        }
    }
}
