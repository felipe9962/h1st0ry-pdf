//! The MQ arithmetic decoder (ITU-T T.800 Annex C) and the raw bit reader of the bypass mode.

/// Table C.2: `(Qe, NMPS, NLPS, SWITCH)`.
const STATES: [(u32, u32, u32, u32); 47] = [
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

/// Adaptive state of one context, with all that a decision needs packed in one word:
/// Qe in bits 0..16, the state after an MPS in 16..23, the MPS in 23, the state after an LPS in
/// 24..31. The two successors index `PACKED`.
pub(crate) type Context = u32;

/// `PACKED[2 * state + mps]`; the size makes any 7-bit index valid.
const PACKED: [Context; 128] = {
    let mut table = [0; 128];
    let mut i = 0;
    while i < 94 {
        let (qe, nmps, nlps, switch) = STATES[i / 2];
        let mps = (i % 2) as u32;
        table[i] = qe | (2 * nmps + mps) << 16 | mps << 23 | (2 * nlps + (mps ^ switch)) << 24;
        i += 1;
    }
    table
};

/// Context in state `index` with MPS 0.
pub(crate) const fn context(index: usize) -> Context {
    PACKED[2 * index]
}

/// Bytes that must follow the data given to an [`Mq`] decoder: they read as a marker, on which the
/// decoder stays and feeds 1 bits.
pub(crate) const SENTINEL: [u8; 2] = [0xFF, 0xFF];

/// Registers of the decoder. The data is passed to each call so that a copy of the registers can
/// live in local variables.
#[derive(Clone, Copy)]
pub(crate) struct Mq {
    a: u32,
    c: u32,
    ct: u32,
    /// Bytes of 1 bits supplied after the end of the data.
    fill: u32,
    pos: usize,
}

impl Mq {
    /// `data` ends with [`SENTINEL`].
    pub fn new(data: &[u8]) -> Self {
        let mut mq = Self {
            a: 0x8000,
            c: u32::from(byte(data, 0)) << 16,
            ct: 0,
            fill: 0,
            pos: 0,
        };
        mq.byte_in(data);
        mq.c <<= 7;
        mq.ct -= 7;
        mq
    }

    /// Bytes read beyond the end of the data.
    pub fn overrun(&self) -> usize {
        self.fill as usize
    }

    #[inline(always)]
    fn byte_in(&mut self, data: &[u8]) {
        let next = u32::from(byte(data, self.pos + 1));
        if byte(data, self.pos) == 0xFF {
            if next > 0x8F {
                self.c += 0xFF00;
                self.ct = 8;
                self.fill = self.fill.saturating_add(1);
            } else {
                self.pos += 1;
                self.c += next << 9;
                self.ct = 7;
            }
        } else {
            self.pos += 1;
            self.c += next << 8;
            self.ct = 8;
        }
    }

    #[inline(always)]
    fn renormalise(&mut self, data: &[u8]) {
        let mut shift = self.a.leading_zeros().saturating_sub(16);
        loop {
            if self.ct == 0 {
                self.byte_in(data);
            }
            let step = shift.min(self.ct);
            self.a <<= step;
            self.c <<= step;
            self.ct -= step;
            shift -= step;
            if shift == 0 {
                break;
            }
        }
    }

    /// Decode one decision (Figures C.15 to C.18).
    #[inline(always)]
    pub fn decode(&mut self, data: &[u8], cx: &mut Context) -> u32 {
        let state = *cx;
        let qe = state & 0xFFFF;
        let mps = (state >> 23) & 1;
        self.a -= qe;
        let lps = if (self.c >> 16) < qe {
            let lps = self.a >= qe;
            self.a = qe;
            lps
        } else {
            self.c -= qe << 16;
            if self.a & 0x8000 != 0 {
                return mps;
            }
            self.a < qe
        };
        let next = if lps { state >> 24 } else { state >> 16 };
        *cx = PACKED[(next & 0x7F) as usize];
        self.renormalise(data);
        mps ^ u32::from(lps)
    }
}

#[inline(always)]
fn byte(data: &[u8], pos: usize) -> u8 {
    match data.get(pos) {
        Some(&b) => b,
        None => 0xFF,
    }
}

/// Bits of a segment that bypasses the arithmetic coder (Annex D.6), read with un-stuffing.
#[derive(Clone, Copy)]
pub(crate) struct RawBits {
    pos: usize,
    current: u8,
    left: u8,
}

impl RawBits {
    pub fn new() -> Self {
        Self {
            pos: 0,
            current: 0,
            left: 0,
        }
    }

    /// Bytes read beyond the end of `data`.
    pub fn overrun(&self, data: &[u8]) -> usize {
        self.pos.saturating_sub(data.len())
    }

    /// Reads as 1 past the end of `data`.
    #[inline(always)]
    pub fn bit(&mut self, data: &[u8]) -> u32 {
        if self.left == 0 {
            self.left = if self.current == 0xFF { 7 } else { 8 };
            self.current = byte(data, self.pos);
            self.pos = self.pos.saturating_add(1);
        }
        self.left -= 1;
        u32::from(self.current >> self.left) & 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test sequence of Annex H.2 of ITU-T T.88, which defines the same coder.
    #[test]
    fn decodes_the_standard_test_sequence() {
        const ENCODED: [u8; 30] = [
            0x84, 0xC7, 0x3B, 0xFC, 0xE1, 0xA1, 0x43, 0x04, 0x02, 0x20, 0x00, 0x00, 0x41, 0x0D,
            0xBB, 0x86, 0xF4, 0x31, 0x7F, 0xFF, 0x88, 0xFF, 0x37, 0x47, 0x1A, 0xDB, 0x6A, 0xDF,
            0xFF, 0xAC,
        ];
        const DECODED: [u8; 32] = [
            0x00, 0x02, 0x00, 0x51, 0x00, 0x00, 0x00, 0xC0, 0x03, 0x52, 0x87, 0x2A, 0xAA, 0xAA,
            0xAA, 0xAA, 0x82, 0xC0, 0x20, 0x00, 0xFC, 0xD7, 0x9E, 0xF6, 0xBF, 0x7F, 0xED, 0x90,
            0x4F, 0x46, 0xA3, 0xBF,
        ];
        let mut data = ENCODED.to_vec();
        data.extend(SENTINEL);
        let mut mq = Mq::new(&data);
        let mut cx = context(0);
        for expected in DECODED {
            let got = (0..8).fold(0, |v, _| (v << 1) | mq.decode(&data, &mut cx));
            assert_eq!(got, u32::from(expected));
        }
    }

    #[test]
    fn empty_segment_does_not_run_away() {
        let mut mq = Mq::new(&SENTINEL);
        let mut cx = context(46);
        for _ in 0..10_000 {
            mq.decode(&SENTINEL, &mut cx);
        }
        assert_eq!(mq.pos, 0);
        assert!(mq.overrun() > 0);
    }
}
