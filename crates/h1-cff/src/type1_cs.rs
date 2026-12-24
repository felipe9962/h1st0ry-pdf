//! Type 1 CharString interpreter (Adobe Type 1 Font Format, Chapters 6–8).

use std::collections::HashMap;

use crate::tables::standard_encoding_name;
use crate::type1::{Type1Font, decrypt_t1};
use crate::{Error, GlyphMetrics, OutlineSink};

const CHARSTRING_KEY: u16 = 4330;
const MAX_STACK: usize = 513;
const MAX_SUBR_DEPTH: usize = 64;
const MAX_OPS: usize = 100_000;
const MAX_SEAC_DEPTH: u8 = 2;
const MAX_FLEX_POINTS: usize = 16;

#[inline]
fn sanitize(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

#[inline]
fn finite_f32(v: f64) -> f32 {
    let f = v as f32;
    if f.is_finite() { f } else { 0.0 }
}

#[derive(Clone, Copy)]
enum FrameSource {
    Root,
    Subr(u32),
}

struct Frame {
    source: FrameSource,
    pos: usize,
}

struct State {
    stack: Vec<f64>,
    ps_stack: Vec<f64>,
    cx: f64,
    cy: f64,
    sbx: f64,
    sby: f64,
    origin_x: f64,
    origin_y: f64,
    in_path: bool,
    in_flex: bool,
    flex_points: Vec<(f64, f64)>,
    advance_width: Option<f32>,
    ops_count: usize,
}

impl State {
    fn new(origin_x: f64, origin_y: f64) -> Self {
        Self {
            stack: Vec::with_capacity(24),
            ps_stack: Vec::with_capacity(8),
            cx: 0.0,
            cy: 0.0,
            sbx: 0.0,
            sby: 0.0,
            origin_x,
            origin_y,
            in_path: false,
            in_flex: false,
            flex_points: Vec::with_capacity(8),
            advance_width: None,
            ops_count: 0,
        }
    }

    #[inline]
    fn push(&mut self, v: f64) -> Result<(), Error> {
        if self.stack.len() >= MAX_STACK {
            return Err(Error::LimitExceeded("Type 1 stack overflow"));
        }
        self.stack.push(sanitize(v));
        Ok(())
    }

    #[inline]
    fn push_ps(&mut self, v: f64) -> Result<(), Error> {
        if self.ps_stack.len() >= MAX_STACK {
            return Err(Error::LimitExceeded("Type 1 PostScript stack overflow"));
        }
        self.ps_stack.push(sanitize(v));
        Ok(())
    }

    #[inline]
    fn pop(&mut self) -> Option<f64> {
        self.stack.pop()
    }

    fn close_if_open(&mut self, sink: &mut dyn OutlineSink) {
        if self.in_path {
            sink.close();
            self.in_path = false;
        }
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

    fn move_to(&mut self, dx: f64, dy: f64, sink: &mut dyn OutlineSink) {
        if self.in_flex {
            self.cx = sanitize(self.cx + dx);
            self.cy = sanitize(self.cy + dy);
            return;
        }
        self.close_if_open(sink);
        self.cx = sanitize(self.cx + dx);
        self.cy = sanitize(self.cy + dy);
        sink.move_to(
            finite_f32(self.cx + self.origin_x),
            finite_f32(self.cy + self.origin_y),
        );
        self.in_path = true;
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

    fn curve_to_abs(
        &mut self,
        p1: (f64, f64),
        p2: (f64, f64),
        p3: (f64, f64),
        sink: &mut dyn OutlineSink,
    ) {
        self.ensure_started(sink);
        self.cx = sanitize(p3.0);
        self.cy = sanitize(p3.1);
        sink.curve_to(
            finite_f32(p1.0 + self.origin_x),
            finite_f32(p1.1 + self.origin_y),
            finite_f32(p2.0 + self.origin_x),
            finite_f32(p2.1 + self.origin_y),
            finite_f32(p3.0 + self.origin_x),
            finite_f32(p3.1 + self.origin_y),
        );
    }
}

fn decrypt_slice(font: &Type1Font, range: (usize, usize)) -> Option<Vec<u8>> {
    let raw = font.eexec_data.get(range.0..range.1)?;
    if font.len_iv < 0 {
        Some(raw.to_vec())
    } else {
        Some(decrypt_t1(raw, CHARSTRING_KEY, font.len_iv as usize))
    }
}

pub(crate) fn eval_glyph(
    font: &Type1Font,
    name: &str,
    sink: &mut dyn OutlineSink,
) -> Result<GlyphMetrics, Error> {
    eval_glyph_inner(font, name, 0.0, 0.0, 0, sink)
}

fn eval_glyph_inner(
    font: &Type1Font,
    name: &str,
    origin_x: f64,
    origin_y: f64,
    seac_depth: u8,
    sink: &mut dyn OutlineSink,
) -> Result<GlyphMetrics, Error> {
    let &range = font.charstrings.get(name).ok_or(Error::GlyphNotFound)?;
    let root_bytes = decrypt_slice(font, range).ok_or(Error::InvalidCharString)?;
    let mut subr_cache: HashMap<u32, Vec<u8>> = HashMap::new();

    let mut st = State::new(origin_x, origin_y);
    let mut frames = Vec::with_capacity(8);
    frames.push(Frame {
        source: FrameSource::Root,
        pos: 0,
    });

    let mut seac_request: Option<(f64, f64, f64, u8, u8)> = None;

    'exec: while let Some(frame) = frames.last_mut() {
        let bytes: &[u8] = match frame.source {
            FrameSource::Root => &root_bytes,
            FrameSource::Subr(id) => match subr_cache.get(&id) {
                Some(v) => v.as_slice(),
                None => {
                    frames.pop();
                    continue;
                }
            },
        };
        if frame.pos >= bytes.len() {
            frames.pop();
            continue;
        }
        st.ops_count += 1;
        if st.ops_count > MAX_OPS {
            st.close_if_open(sink);
            return Err(Error::LimitExceeded("Type 1 operator limit"));
        }

        let b0 = bytes[frame.pos];
        frame.pos += 1;

        match b0 {
            // Numbers
            32..=246 => {
                st.push(f64::from((b0 as i32) - 139))?;
            }
            247..=250 => {
                let Some(&b1) = bytes.get(frame.pos) else {
                    break 'exec;
                };
                frame.pos += 1;
                let v = ((b0 as i32) - 247) * 256 + (b1 as i32) + 108;
                st.push(f64::from(v))?;
            }
            251..=254 => {
                let Some(&b1) = bytes.get(frame.pos) else {
                    break 'exec;
                };
                frame.pos += 1;
                let v = -((b0 as i32) - 251) * 256 - (b1 as i32) - 108;
                st.push(f64::from(v))?;
            }
            255 => {
                let Some(b) = bytes.get(frame.pos..frame.pos + 4) else {
                    break 'exec;
                };
                frame.pos += 4;
                let v = i32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                st.push(f64::from(v))?;
            }

            // hstem (1), vstem (3)
            1 | 3 => {
                st.stack.clear();
            }

            // vmoveto (4)
            4 => {
                if let Some(&dy) = st.stack.first() {
                    st.move_to(0.0, dy, sink);
                }
                st.stack.clear();
            }

            // rlineto (5)
            5 => {
                if st.stack.len() >= 2 {
                    let dx = st.stack[0];
                    let dy = st.stack[1];
                    st.line_to(dx, dy, sink);
                }
                st.stack.clear();
            }

            // hlineto (6)
            6 => {
                if let Some(&dx) = st.stack.first() {
                    st.line_to(dx, 0.0, sink);
                }
                st.stack.clear();
            }

            // vlineto (7)
            7 => {
                if let Some(&dy) = st.stack.first() {
                    st.line_to(0.0, dy, sink);
                }
                st.stack.clear();
            }

            // rrcurveto (8)
            8 => {
                if st.stack.len() >= 6 {
                    let d = [
                        st.stack[0],
                        st.stack[1],
                        st.stack[2],
                        st.stack[3],
                        st.stack[4],
                        st.stack[5],
                    ];
                    st.curve_to(d, sink);
                }
                st.stack.clear();
            }

            // closepath (9): closes current subpath without changing current point
            9 => {
                st.close_if_open(sink);
                st.stack.clear();
            }

            // callsubr (10)
            10 => {
                if frames.len() >= MAX_SUBR_DEPTH {
                    st.close_if_open(sink);
                    return Err(Error::LimitExceeded("Type 1 subroutine recursion limit"));
                }
                let Some(subr_f) = st.pop() else {
                    break 'exec;
                };
                let Ok(subr_idx) = u32::try_from(subr_f.trunc() as i64) else {
                    break 'exec;
                };
                if let std::collections::hash_map::Entry::Vacant(e) = subr_cache.entry(subr_idx) {
                    let Some(&subr_range) = font.subrs.get(&subr_idx) else {
                        break 'exec;
                    };
                    let Some(subr_bytes) = decrypt_slice(font, subr_range) else {
                        break 'exec;
                    };
                    e.insert(subr_bytes);
                }
                frames.push(Frame {
                    source: FrameSource::Subr(subr_idx),
                    pos: 0,
                });
            }

            // return (11)
            11 => {
                frames.pop();
            }

            // hsbw (13): sbx wx hsbw
            13 => {
                if st.stack.len() >= 2 {
                    let sbx = st.stack[0];
                    let wx = st.stack[1];
                    st.sbx = sbx;
                    st.sby = 0.0;
                    st.cx = sbx;
                    st.cy = 0.0;
                    st.advance_width = Some(finite_f32(wx));
                }
                st.stack.clear();
            }

            // endchar (14)
            14 => {
                st.stack.clear();
                break 'exec;
            }

            // rmoveto (21)
            21 => {
                if st.stack.len() >= 2 {
                    let dx = st.stack[0];
                    let dy = st.stack[1];
                    st.move_to(dx, dy, sink);
                }
                st.stack.clear();
            }

            // hmoveto (22)
            22 => {
                if let Some(&dx) = st.stack.first() {
                    st.move_to(dx, 0.0, sink);
                }
                st.stack.clear();
            }

            // vhcurveto (30): dy1 dx2 dy2 dx3
            30 => {
                if st.stack.len() >= 4 {
                    let (dy1, dx2, dy2, dx3) =
                        (st.stack[0], st.stack[1], st.stack[2], st.stack[3]);
                    st.curve_to([0.0, dy1, dx2, dy2, dx3, 0.0], sink);
                }
                st.stack.clear();
            }

            // hvcurveto (31): dx1 dx2 dy2 dy3
            31 => {
                if st.stack.len() >= 4 {
                    let (dx1, dx2, dy2, dy3) =
                        (st.stack[0], st.stack[1], st.stack[2], st.stack[3]);
                    st.curve_to([dx1, 0.0, dx2, dy2, 0.0, dy3], sink);
                }
                st.stack.clear();
            }

            // Two-byte escape (12)
            12 => {
                let Some(&b1) = bytes.get(frame.pos) else {
                    break 'exec;
                };
                frame.pos += 1;
                match b1 {
                    // dotsection (12 0), vstem3 (12 1), hstem3 (12 2)
                    0..=2 => {
                        st.stack.clear();
                    }

                    // seac (12 6): asb adx ady bchar achar seac
                    6 => {
                        if st.stack.len() >= 5 {
                            let asb = st.stack[0];
                            let adx = st.stack[1];
                            let ady = st.stack[2];
                            let bchar = st.stack[3].trunc();
                            let achar = st.stack[4].trunc();
                            if (0.0..=255.0).contains(&bchar) && (0.0..=255.0).contains(&achar) {
                                seac_request = Some((asb, adx, ady, bchar as u8, achar as u8));
                            }
                        }
                        st.stack.clear();
                        break 'exec;
                    }

                    // sbw (12 7): sbx sby wx wy sbw
                    7 => {
                        if st.stack.len() >= 4 {
                            let sbx = st.stack[0];
                            let sby = st.stack[1];
                            let wx = st.stack[2];
                            st.sbx = sbx;
                            st.sby = sby;
                            st.cx = sbx;
                            st.cy = sby;
                            st.advance_width = Some(finite_f32(wx));
                        }
                        st.stack.clear();
                    }

                    // div (12 12): num1 num2 -> num1 / num2
                    12 => {
                        if let (Some(b), Some(a)) = (st.pop(), st.pop()) {
                            st.push(if b != 0.0 { a / b } else { 0.0 })?;
                        }
                    }

                    // callothersubr (12 16): arg1..argn n othersubr#
                    16 => {
                        let Some(other_f) = st.pop() else {
                            break 'exec;
                        };
                        let Some(n_f) = st.pop() else {
                            break 'exec;
                        };
                        let other_num = other_f.trunc() as i64;
                        let n_raw = n_f.trunc() as i64;
                        let n = if n_raw > 0 {
                            (n_raw as usize).min(st.stack.len())
                        } else {
                            0
                        };

                        // Pop `n` arguments from Type 1 stack (in reverse order: arg_n .. arg_1).
                        let mut popped = Vec::with_capacity(n);
                        for _ in 0..n {
                            if let Some(v) = st.pop() {
                                popped.push(v);
                            }
                        }

                        match other_num {
                            // End flex: args on T1 stack were [flex_height, x_end, y_end],
                            // so popped = [y_end, x_end, flex_height].
                            0 => {
                                st.in_flex = false;
                                if st.flex_points.len() >= 7 {
                                    let p1 = st.flex_points[1];
                                    let p2 = st.flex_points[2];
                                    let p3 = st.flex_points[3];
                                    let p4 = st.flex_points[4];
                                    let p5 = st.flex_points[5];
                                    let p6 = st.flex_points[6];
                                    st.curve_to_abs(p1, p2, p3, sink);
                                    st.curve_to_abs(p4, p5, p6, sink);
                                }
                                st.flex_points.clear();
                                // Leave y_end below x_end on PS stack so `pop pop setcurrentpoint`
                                // yields `x_end y_end setcurrentpoint`.
                                let y_end = popped.first().copied().unwrap_or(st.cy);
                                let x_end = popped.get(1).copied().unwrap_or(st.cx);
                                st.push_ps(y_end)?;
                                st.push_ps(x_end)?;
                            }

                            // Begin flex
                            1 => {
                                st.in_flex = true;
                                st.flex_points.clear();
                            }

                            // Record flex point
                            2 => {
                                if st.in_flex && st.flex_points.len() < MAX_FLEX_POINTS {
                                    st.flex_points.push((st.cx, st.cy));
                                }
                            }

                            // Hint replacement: 1 arg = subr#
                            3 => {
                                let subr_num = popped.first().copied().unwrap_or(3.0);
                                let chosen = match u32::try_from(subr_num.trunc() as i64) {
                                    Ok(id) if font.subrs.contains_key(&id) => subr_num,
                                    _ if font.subrs.contains_key(&3) => 3.0,
                                    _ => subr_num,
                                };
                                st.push_ps(chosen)?;
                            }

                            // Multiple Master blend OtherSubrs (14..=18)
                            14..=18 => {
                                st.close_if_open(sink);
                                return Err(Error::UnsupportedFeature(
                                    "Multiple Master Type 1 charstring",
                                ));
                            }

                            // Generic fallback: push popped args onto PS stack (arg_n bottom .. arg_1 top)
                            _ => {
                                for v in popped {
                                    st.push_ps(v)?;
                                }
                            }
                        }
                    }

                    // pop (12 17): pop from PS stack onto Type 1 stack
                    17 => {
                        let v = st.ps_stack.pop().unwrap_or(0.0);
                        st.push(v)?;
                    }

                    // setcurrentpoint (12 33): x y setcurrentpoint
                    33 => {
                        if st.stack.len() >= 2 {
                            st.cx = st.stack[0];
                            st.cy = st.stack[1];
                        }
                        st.stack.clear();
                    }

                    // Unknown 2-byte op: stop gracefully, keeping outline drawn so far
                    _ => break 'exec,
                }
            }

            // Unknown 1-byte op: stop gracefully, keeping outline drawn so far
            _ => break 'exec,
        }
    }

    st.close_if_open(sink);

    if let Some((asb, adx, ady, bchar, achar)) = seac_request
        && seac_depth < MAX_SEAC_DEPTH
    {
        if let Some(bname) = standard_encoding_name(bchar)
            && font.charstrings.contains_key(bname)
        {
            let _ = eval_glyph_inner(font, bname, origin_x, origin_y, seac_depth + 1, sink);
        }
        if let Some(aname) = standard_encoding_name(achar)
            && font.charstrings.contains_key(aname)
        {
            let acc_x = sanitize(origin_x + st.sbx + adx - asb);
            let acc_y = sanitize(origin_y + st.sby + ady);
            let _ = eval_glyph_inner(font, aname, acc_x, acc_y, seac_depth + 1, sink);
        }
    }

    Ok(GlyphMetrics {
        advance_width: st.advance_width,
    })
}
