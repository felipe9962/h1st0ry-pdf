//! Type 2 CharString interpreter (Adobe Technical Note #5177).

use crate::cff::{CffFont, IndexRef, PrivateDict};
use crate::tables::standard_encoding_name;
use crate::{Error, GlyphMetrics, OutlineSink};

const MAX_STACK: usize = 513;
const MAX_SUBR_DEPTH: usize = 64;
const MAX_OPS: usize = 100_000;
const MAX_SEAC_DEPTH: u8 = 2;
const TRANSIENT_SIZE: usize = 32;

#[inline]
fn sanitize(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

#[inline]
fn finite_f32(v: f64) -> f32 {
    let f = v as f32;
    if f.is_finite() { f } else { 0.0 }
}

#[inline]
fn subr_bias(count: u16) -> i64 {
    if count < 1240 {
        107
    } else if count < 33900 {
        1131
    } else {
        32768
    }
}

struct Frame<'a> {
    bytes: &'a [u8],
    pos: usize,
}

struct State {
    stack: Vec<f64>,
    transient: [f64; TRANSIENT_SIZE],
    cx: f64,
    cy: f64,
    origin_x: f64,
    origin_y: f64,
    in_path: bool,
    width_parsed: bool,
    advance_width: Option<f32>,
    n_stems: usize,
    ops_count: usize,
    rng_state: u64,
}

impl State {
    fn new(origin_x: f64, origin_y: f64) -> Self {
        Self {
            stack: Vec::with_capacity(48),
            transient: [0.0; TRANSIENT_SIZE],
            cx: 0.0,
            cy: 0.0,
            origin_x,
            origin_y,
            in_path: false,
            width_parsed: false,
            advance_width: None,
            n_stems: 0,
            ops_count: 0,
            rng_state: 0x9E37_79B9_7F4A_7C15,
        }
    }

    #[inline]
    fn push(&mut self, v: f64) -> Result<(), Error> {
        if self.stack.len() >= MAX_STACK {
            return Err(Error::LimitExceeded("Type 2 stack overflow"));
        }
        self.stack.push(sanitize(v));
        Ok(())
    }

    #[inline]
    fn pop(&mut self) -> Option<f64> {
        self.stack.pop()
    }

    #[inline]
    fn next_random(&mut self) -> f64 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        // Map into (0.0, 1.0] per TN #5177.
        let frac = ((x >> 11) as f64 + 1.0) / ((1u64 << 53) as f64);
        frac.clamp(f64::MIN_POSITIVE, 1.0)
    }

    fn close_if_open(&mut self, sink: &mut dyn OutlineSink) {
        if self.in_path {
            sink.close();
            self.in_path = false;
        }
    }

    fn move_to(&mut self, dx: f64, dy: f64, sink: &mut dyn OutlineSink) {
        self.close_if_open(sink);
        self.cx = sanitize(self.cx + dx);
        self.cy = sanitize(self.cy + dy);
        sink.move_to(
            finite_f32(self.cx + self.origin_x),
            finite_f32(self.cy + self.origin_y),
        );
        self.in_path = true;
    }

    fn ensure_started(&mut self, sink: &mut dyn OutlineSink) {
        if !self.in_path {
            sink.move_to(
                finite_f32(self.cx + self.origin_x),
                finite_f32(self.cy + self.origin_y),
            );
            self.in_path = true;
        }
    }

    fn line_to(&mut self, dx: f64, dy: f64, sink: &mut dyn OutlineSink) {
        self.ensure_started(sink);
        self.cx = sanitize(self.cx + dx);
        self.cy = sanitize(self.cy + dy);
        sink.line_to(
            finite_f32(self.cx + self.origin_x),
            finite_f32(self.cy + self.origin_y),
        );
    }

    fn curve_to(&mut self, d: [f64; 6], sink: &mut dyn OutlineSink) {
        self.ensure_started(sink);
        let x1 = sanitize(self.cx + d[0]);
        let y1 = sanitize(self.cy + d[1]);
        let x2 = sanitize(x1 + d[2]);
        let y2 = sanitize(y1 + d[3]);
        let x3 = sanitize(x2 + d[4]);
        let y3 = sanitize(y2 + d[5]);
        self.cx = x3;
        self.cy = y3;
        sink.curve_to(
            finite_f32(x1 + self.origin_x),
            finite_f32(y1 + self.origin_y),
            finite_f32(x2 + self.origin_x),
            finite_f32(y2 + self.origin_y),
            finite_f32(x3 + self.origin_x),
            finite_f32(y3 + self.origin_y),
        );
    }

    fn parse_width_if_needed(&mut self, has_extra_arg: bool, priv_dict: &PrivateDict) {
        if !self.width_parsed {
            self.width_parsed = true;
            if has_extra_arg && !self.stack.is_empty() {
                let delta = self.stack.remove(0);
                self.advance_width = Some(finite_f32(priv_dict.nominal_width_x + delta));
            } else {
                self.advance_width = Some(finite_f32(priv_dict.default_width_x));
            }
        }
    }

    fn call_subr<'a>(
        &mut self,
        subrs: IndexRef,
        data: &'a [u8],
        frames: &mut Vec<Frame<'a>>,
    ) -> Result<(), Error> {
        if frames.len() >= MAX_SUBR_DEPTH {
            return Err(Error::LimitExceeded("Type 2 subroutine recursion limit"));
        }
        let Some(raw) = self.pop() else {
            return Err(Error::InvalidCharString);
        };
        let biased = (raw.trunc() as i64).saturating_add(subr_bias(subrs.count));
        let Ok(idx) = usize::try_from(biased) else {
            return Err(Error::InvalidCharString);
        };
        let Some(subr_bytes) = subrs.get(data, idx) else {
            return Err(Error::InvalidCharString);
        };
        frames.push(Frame {
            bytes: subr_bytes,
            pos: 0,
        });
        Ok(())
    }
}

pub(crate) fn eval_glyph(
    font: &CffFont,
    glyph: u32,
    sink: &mut dyn OutlineSink,
) -> Result<GlyphMetrics, Error> {
    eval_glyph_inner(font, glyph, 0.0, 0.0, 0, sink)
}

fn eval_glyph_inner(
    font: &CffFont,
    glyph: u32,
    origin_x: f64,
    origin_y: f64,
    seac_depth: u8,
    sink: &mut dyn OutlineSink,
) -> Result<GlyphMetrics, Error> {
    let Some(cs_bytes) = font.charstrings.get(&font.data, glyph as usize) else {
        return Err(Error::InvalidIndex);
    };
    let priv_dict = font.private_for_glyph(glyph);

    let mut st = State::new(origin_x, origin_y);
    let mut frames = Vec::with_capacity(8);
    frames.push(Frame {
        bytes: cs_bytes,
        pos: 0,
    });

    let mut seac_request: Option<(f64, f64, u8, u8)> = None;

    'exec: while let Some(frame) = frames.last_mut() {
        if frame.pos >= frame.bytes.len() {
            frames.pop();
            continue;
        }
        st.ops_count += 1;
        if st.ops_count > MAX_OPS {
            st.close_if_open(sink);
            return Err(Error::LimitExceeded("Type 2 operator limit"));
        }

        let b0 = frame.bytes[frame.pos];
        frame.pos += 1;

        match b0 {
            // Numbers
            32..=246 => {
                st.push(f64::from((b0 as i32) - 139))?;
            }
            247..=250 => {
                let Some(&b1) = frame.bytes.get(frame.pos) else {
                    break 'exec;
                };
                frame.pos += 1;
                let v = ((b0 as i32) - 247) * 256 + (b1 as i32) + 108;
                st.push(f64::from(v))?;
            }
            251..=254 => {
                let Some(&b1) = frame.bytes.get(frame.pos) else {
                    break 'exec;
                };
                frame.pos += 1;
                let v = -((b0 as i32) - 251) * 256 - (b1 as i32) - 108;
                st.push(f64::from(v))?;
            }
            28 => {
                let Some(b) = frame.bytes.get(frame.pos..frame.pos + 2) else {
                    break 'exec;
                };
                frame.pos += 2;
                let v = i16::from_be_bytes([b[0], b[1]]);
                st.push(f64::from(v))?;
            }
            255 => {
                let Some(b) = frame.bytes.get(frame.pos..frame.pos + 4) else {
                    break 'exec;
                };
                frame.pos += 4;
                let fixed = i32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                st.push(f64::from(fixed) / 65536.0)?;
            }

            // Stem hints: hstem (1), vstem (3), hstemhm (18), vstemhm (23)
            1 | 3 | 18 | 23 => {
                st.parse_width_if_needed(st.stack.len() % 2 == 1, priv_dict);
                st.n_stems = st.n_stems.saturating_add(st.stack.len() / 2);
                st.stack.clear();
            }

            // hintmask (19), cntrmask (20)
            19 | 20 => {
                st.parse_width_if_needed(st.stack.len() % 2 == 1, priv_dict);
                if !st.stack.is_empty() {
                    st.n_stems = st.n_stems.saturating_add(st.stack.len() / 2);
                    st.stack.clear();
                }
                let mask_bytes = st.n_stems.div_ceil(8);
                frame.pos = frame.pos.saturating_add(mask_bytes).min(frame.bytes.len());
            }

            // rmoveto (21)
            21 => {
                st.parse_width_if_needed(st.stack.len() > 2, priv_dict);
                // Some producers repeat the width in front of every moveto, not only the first: the
                // operands are the ones on top of the stack.
                if let [.., dx, dy] = st.stack[..] {
                    st.move_to(dx, dy, sink);
                }
                st.stack.clear();
            }

            // hmoveto (22)
            22 => {
                st.parse_width_if_needed(st.stack.len() > 1, priv_dict);
                if let Some(&dx) = st.stack.last() {
                    st.move_to(dx, 0.0, sink);
                }
                st.stack.clear();
            }

            // vmoveto (4)
            4 => {
                st.parse_width_if_needed(st.stack.len() > 1, priv_dict);
                if let Some(&dy) = st.stack.last() {
                    st.move_to(0.0, dy, sink);
                }
                st.stack.clear();
            }

            // rlineto (5)
            5 => {
                let mut i = 0;
                while i + 1 < st.stack.len() {
                    let dx = st.stack[i];
                    let dy = st.stack[i + 1];
                    st.line_to(dx, dy, sink);
                    i += 2;
                }
                st.stack.clear();
            }

            // hlineto (6) / vlineto (7)
            6 | 7 => {
                let mut horiz = b0 == 6;
                for i in 0..st.stack.len() {
                    let d = st.stack[i];
                    if horiz {
                        st.line_to(d, 0.0, sink);
                    } else {
                        st.line_to(0.0, d, sink);
                    }
                    horiz = !horiz;
                }
                st.stack.clear();
            }

            // rrcurveto (8)
            8 => {
                let mut i = 0;
                while i + 5 < st.stack.len() {
                    let d = [
                        st.stack[i],
                        st.stack[i + 1],
                        st.stack[i + 2],
                        st.stack[i + 3],
                        st.stack[i + 4],
                        st.stack[i + 5],
                    ];
                    st.curve_to(d, sink);
                    i += 6;
                }
                st.stack.clear();
            }

            // rcurveline (24): {dxa dya dxb dyb dxc dyc}+ dxd dyd
            24 => {
                let n = st.stack.len();
                let mut i = 0;
                while i + 8 <= n {
                    let d = [
                        st.stack[i],
                        st.stack[i + 1],
                        st.stack[i + 2],
                        st.stack[i + 3],
                        st.stack[i + 4],
                        st.stack[i + 5],
                    ];
                    st.curve_to(d, sink);
                    i += 6;
                }
                if i + 2 <= n {
                    let dx = st.stack[i];
                    let dy = st.stack[i + 1];
                    st.line_to(dx, dy, sink);
                }
                st.stack.clear();
            }

            // rlinecurve (25): {dxa dya}+ dxb dyb dxc dyc dxd dyd
            25 => {
                let n = st.stack.len();
                let mut i = 0;
                while i + 8 <= n {
                    let dx = st.stack[i];
                    let dy = st.stack[i + 1];
                    st.line_to(dx, dy, sink);
                    i += 2;
                }
                if i + 6 <= n {
                    let d = [
                        st.stack[i],
                        st.stack[i + 1],
                        st.stack[i + 2],
                        st.stack[i + 3],
                        st.stack[i + 4],
                        st.stack[i + 5],
                    ];
                    st.curve_to(d, sink);
                }
                st.stack.clear();
            }

            // vvcurveto (26): dx1? {dya dxb dyb dyc}+
            26 => {
                let n = st.stack.len();
                let mut i = 0;
                let mut dx1_first = 0.0;
                if n % 4 == 1 {
                    dx1_first = st.stack[0];
                    i = 1;
                }
                let mut first = true;
                while i + 3 < n {
                    let dx1 = if first { dx1_first } else { 0.0 };
                    first = false;
                    let dy1 = st.stack[i];
                    let dx2 = st.stack[i + 1];
                    let dy2 = st.stack[i + 2];
                    let dy3 = st.stack[i + 3];
                    st.curve_to([dx1, dy1, dx2, dy2, 0.0, dy3], sink);
                    i += 4;
                }
                st.stack.clear();
            }

            // hhcurveto (27): dy1? {dxa dxb dyb dxc}+
            27 => {
                let n = st.stack.len();
                let mut i = 0;
                let mut dy1_first = 0.0;
                if n % 4 == 1 {
                    dy1_first = st.stack[0];
                    i = 1;
                }
                let mut first = true;
                while i + 3 < n {
                    let dy1 = if first { dy1_first } else { 0.0 };
                    first = false;
                    let dx1 = st.stack[i];
                    let dx2 = st.stack[i + 1];
                    let dy2 = st.stack[i + 2];
                    let dx3 = st.stack[i + 3];
                    st.curve_to([dx1, dy1, dx2, dy2, dx3, 0.0], sink);
                    i += 4;
                }
                st.stack.clear();
            }

            // vhcurveto (30) / hvcurveto (31)
            30 | 31 => {
                let n = st.stack.len();
                let mut horiz = b0 == 31;
                let mut i = 0;
                while i + 4 <= n {
                    let rem_after = n - (i + 4);
                    if horiz {
                        let dx1 = st.stack[i];
                        let dx2 = st.stack[i + 1];
                        let dy2 = st.stack[i + 2];
                        let dy3 = st.stack[i + 3];
                        let dx3 = if rem_after == 1 {
                            i += 1;
                            st.stack[i + 3]
                        } else {
                            0.0
                        };
                        st.curve_to([dx1, 0.0, dx2, dy2, dx3, dy3], sink);
                    } else {
                        let dy1 = st.stack[i];
                        let dx2 = st.stack[i + 1];
                        let dy2 = st.stack[i + 2];
                        let dx3 = st.stack[i + 3];
                        let dy3 = if rem_after == 1 {
                            i += 1;
                            st.stack[i + 3]
                        } else {
                            0.0
                        };
                        st.curve_to([0.0, dy1, dx2, dy2, dx3, dy3], sink);
                    }
                    i += 4;
                    horiz = !horiz;
                }
                st.stack.clear();
            }

            // callsubr (10)
            10 => match st.call_subr(priv_dict.local_subrs, &font.data, &mut frames) {
                Ok(()) => {}
                Err(e @ Error::LimitExceeded(_)) => {
                    st.close_if_open(sink);
                    return Err(e);
                }
                Err(_) => break 'exec,
            },

            // callgsubr (29)
            29 => match st.call_subr(font.global_subrs, &font.data, &mut frames) {
                Ok(()) => {}
                Err(e @ Error::LimitExceeded(_)) => {
                    st.close_if_open(sink);
                    return Err(e);
                }
                Err(_) => break 'exec,
            },

            // return (11)
            11 => {
                frames.pop();
            }

            // endchar (14)
            14 => {
                st.parse_width_if_needed(st.stack.len() == 1 || st.stack.len() >= 5, priv_dict);
                if st.stack.len() >= 4 {
                    let adx = st.stack[0];
                    let ady = st.stack[1];
                    let bchar = st.stack[2].trunc();
                    let achar = st.stack[3].trunc();
                    if (0.0..=255.0).contains(&bchar) && (0.0..=255.0).contains(&achar) {
                        seac_request = Some((adx, ady, bchar as u8, achar as u8));
                    }
                }
                st.stack.clear();
                break 'exec;
            }

            // Two-byte escape (12)
            12 => {
                let Some(&b1) = frame.bytes.get(frame.pos) else {
                    break 'exec;
                };
                frame.pos += 1;
                match b1 {
                    // dotsection (deprecated)
                    0 => {}

                    // and (12 3)
                    3 => {
                        if let (Some(b), Some(a)) = (st.pop(), st.pop()) {
                            st.push(if a != 0.0 && b != 0.0 { 1.0 } else { 0.0 })?;
                        }
                    }

                    // or (12 4)
                    4 => {
                        if let (Some(b), Some(a)) = (st.pop(), st.pop()) {
                            st.push(if a != 0.0 || b != 0.0 { 1.0 } else { 0.0 })?;
                        }
                    }

                    // not (12 5)
                    5 => {
                        if let Some(a) = st.pop() {
                            st.push(if a == 0.0 { 1.0 } else { 0.0 })?;
                        }
                    }

                    // abs (12 9)
                    9 => {
                        if let Some(a) = st.pop() {
                            st.push(a.abs())?;
                        }
                    }

                    // add (12 10)
                    10 => {
                        if let (Some(b), Some(a)) = (st.pop(), st.pop()) {
                            st.push(a + b)?;
                        }
                    }

                    // sub (12 11)
                    11 => {
                        if let (Some(b), Some(a)) = (st.pop(), st.pop()) {
                            st.push(a - b)?;
                        }
                    }

                    // div (12 12)
                    12 => {
                        if let (Some(b), Some(a)) = (st.pop(), st.pop()) {
                            st.push(if b != 0.0 { a / b } else { 0.0 })?;
                        }
                    }

                    // neg (12 14)
                    14 => {
                        if let Some(a) = st.pop() {
                            st.push(-a)?;
                        }
                    }

                    // eq (12 15)
                    15 => {
                        if let (Some(b), Some(a)) = (st.pop(), st.pop()) {
                            st.push(if a == b { 1.0 } else { 0.0 })?;
                        }
                    }

                    // drop (12 18)
                    18 => {
                        st.pop();
                    }

                    // put (12 20): val i put
                    20 => {
                        if let (Some(idx_f), Some(val)) = (st.pop(), st.pop()) {
                            let idx = idx_f.trunc() as i64;
                            if (0..TRANSIENT_SIZE as i64).contains(&idx) {
                                st.transient[idx as usize] = sanitize(val);
                            }
                        }
                    }

                    // get (12 21): i get -> val
                    21 => {
                        if let Some(idx_f) = st.pop() {
                            let idx = idx_f.trunc() as i64;
                            let val = if (0..TRANSIENT_SIZE as i64).contains(&idx) {
                                st.transient[idx as usize]
                            } else {
                                0.0
                            };
                            st.push(val)?;
                        }
                    }

                    // ifelse (12 22): s1 s2 v1 v2 ifelse -> (v1 <= v2 ? s1 : s2)
                    22 => {
                        if let (Some(v2), Some(v1), Some(s2), Some(s1)) =
                            (st.pop(), st.pop(), st.pop(), st.pop())
                        {
                            st.push(if v1 <= v2 { s1 } else { s2 })?;
                        }
                    }

                    // random (12 23)
                    23 => {
                        let r = st.next_random();
                        st.push(r)?;
                    }

                    // mul (12 24)
                    24 => {
                        if let (Some(b), Some(a)) = (st.pop(), st.pop()) {
                            st.push(a * b)?;
                        }
                    }

                    // sqrt (12 26)
                    26 => {
                        if let Some(a) = st.pop() {
                            st.push(if a > 0.0 { a.sqrt() } else { 0.0 })?;
                        }
                    }

                    // dup (12 27)
                    27 => {
                        if let Some(&top) = st.stack.last() {
                            st.push(top)?;
                        }
                    }

                    // exch (12 28)
                    28 => {
                        let len = st.stack.len();
                        if len >= 2 {
                            st.stack.swap(len - 1, len - 2);
                        }
                    }

                    // index (12 29): ... num_i ... num_0 i -> ... num_i
                    29 => {
                        if let Some(i_f) = st.pop() {
                            let len = st.stack.len();
                            if len > 0 {
                                let i = i_f.trunc() as i64;
                                let val = if i <= 0 {
                                    st.stack[len - 1]
                                } else if let Ok(idx) = usize::try_from(i)
                                    && idx < len
                                {
                                    st.stack[len - 1 - idx]
                                } else {
                                    st.stack[0]
                                };
                                st.push(val)?;
                            }
                        }
                    }

                    // roll (12 30): num_{N-1}..num_0 N J -> rotated
                    30 => {
                        if let (Some(j_f), Some(n_f)) = (st.pop(), st.pop()) {
                            let n = n_f.trunc() as i64;
                            let j = j_f.trunc() as i64;
                            if n > 1
                                && let Ok(n_usize) = usize::try_from(n)
                                && n_usize <= st.stack.len()
                            {
                                let start = st.stack.len() - n_usize;
                                let shift = j.rem_euclid(n) as usize;
                                st.stack[start..].rotate_right(shift);
                            }
                        }
                    }

                    // hflex (12 34): dx1 dx2 dy2 dx3 dx4 dx5 dx6
                    34 => {
                        if st.stack.len() >= 7 {
                            let (dx1, dx2, dy2, dx3, dx4, dx5, dx6) = (
                                st.stack[0],
                                st.stack[1],
                                st.stack[2],
                                st.stack[3],
                                st.stack[4],
                                st.stack[5],
                                st.stack[6],
                            );
                            st.curve_to([dx1, 0.0, dx2, dy2, dx3, 0.0], sink);
                            st.curve_to([dx4, 0.0, dx5, -dy2, dx6, 0.0], sink);
                        }
                        st.stack.clear();
                    }

                    // flex (12 35): dx1 dy1 dx2 dy2 dx3 dy3 dx4 dy4 dx5 dy5 dx6 dy6 fd
                    35 => {
                        if st.stack.len() >= 13 {
                            let c1 = [
                                st.stack[0],
                                st.stack[1],
                                st.stack[2],
                                st.stack[3],
                                st.stack[4],
                                st.stack[5],
                            ];
                            let c2 = [
                                st.stack[6],
                                st.stack[7],
                                st.stack[8],
                                st.stack[9],
                                st.stack[10],
                                st.stack[11],
                            ];
                            st.curve_to(c1, sink);
                            st.curve_to(c2, sink);
                        }
                        st.stack.clear();
                    }

                    // hflex1 (12 36): dx1 dy1 dx2 dy2 dx3 dx4 dx5 dy5 dx6
                    36 => {
                        if st.stack.len() >= 9 {
                            let (dx1, dy1, dx2, dy2, dx3, dx4, dx5, dy5, dx6) = (
                                st.stack[0],
                                st.stack[1],
                                st.stack[2],
                                st.stack[3],
                                st.stack[4],
                                st.stack[5],
                                st.stack[6],
                                st.stack[7],
                                st.stack[8],
                            );
                            st.curve_to([dx1, dy1, dx2, dy2, dx3, 0.0], sink);
                            st.curve_to([dx4, 0.0, dx5, dy5, dx6, -(dy1 + dy2 + dy5)], sink);
                        }
                        st.stack.clear();
                    }

                    // flex1 (12 37): dx1 dy1 dx2 dy2 dx3 dy3 dx4 dy4 dx5 dy5 d6
                    37 => {
                        if st.stack.len() >= 11 {
                            let (dx1, dy1, dx2, dy2, dx3, dy3, dx4, dy4, dx5, dy5, d6) = (
                                st.stack[0],
                                st.stack[1],
                                st.stack[2],
                                st.stack[3],
                                st.stack[4],
                                st.stack[5],
                                st.stack[6],
                                st.stack[7],
                                st.stack[8],
                                st.stack[9],
                                st.stack[10],
                            );
                            let sum_dx = dx1 + dx2 + dx3 + dx4 + dx5;
                            let sum_dy = dy1 + dy2 + dy3 + dy4 + dy5;
                            let (dx6, dy6) = if sum_dx.abs() > sum_dy.abs() {
                                (d6, -sum_dy)
                            } else {
                                (-sum_dx, d6)
                            };
                            st.curve_to([dx1, dy1, dx2, dy2, dx3, dy3], sink);
                            st.curve_to([dx4, dy4, dx5, dy5, dx6, dy6], sink);
                        }
                        st.stack.clear();
                    }

                    // Unknown 2-byte operator: tolerate gracefully by stopping further ops
                    _ => break 'exec,
                }
            }

            // Unknown / reserved 1-byte operator: tolerate gracefully (keep outline drawn so far)
            _ => break 'exec,
        }
    }

    st.close_if_open(sink);

    if let Some((adx, ady, bchar, achar)) = seac_request
        && seac_depth < MAX_SEAC_DEPTH
        && !font.is_cid_keyed
    {
        if let Some(bname) = standard_encoding_name(bchar)
            && let Some(bgid) = font.glyph_by_name(bname)
        {
            let _ = eval_glyph_inner(font, bgid, origin_x, origin_y, seac_depth + 1, sink);
        }
        if let Some(aname) = standard_encoding_name(achar)
            && let Some(agid) = font.glyph_by_name(aname)
        {
            let _ = eval_glyph_inner(
                font,
                agid,
                sanitize(origin_x + adx),
                sanitize(origin_y + ady),
                seac_depth + 1,
                sink,
            );
        }
    }

    Ok(GlyphMetrics {
        advance_width: st.advance_width,
    })
}
