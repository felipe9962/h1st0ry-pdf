//! Chroma upsampling (smooth fancy triangle filter for 2x1 / 1x2 / 2x2, general resampler
//! for arbitrary 1..=4 sampling factors), color conversion (YCbCr->RGB, YCCK->CMYK, passthrough),
//! and MCU-row streaming emitter with exact cross-MCU-row fancy vertical filtering.

use crate::marker::FrameHeader;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Gray,
    Rgb,
    YCbCrToRgb,
    Cmyk,
    YcckToCmyk,
}

impl ColorMode {
    /// Determines output color conversion per PDF /DCTDecode, Adobe TN 5116, and JFIF rules.
    pub fn resolve(
        frame: &FrameHeader,
        adobe_transform: Option<u8>,
        color_transform: Option<bool>,
    ) -> Self {
        match frame.components.len() {
            1 => ColorMode::Gray,
            3 => {
                let apply_ycbcr = if let Some(ct) = color_transform {
                    ct
                } else if let Some(tr) = adobe_transform {
                    tr == 1
                } else {
                    let ids = [
                        frame.components[0].id,
                        frame.components[1].id,
                        frame.components[2].id,
                    ];
                    ids != *b"RGB"
                };
                if apply_ycbcr {
                    ColorMode::YCbCrToRgb
                } else {
                    ColorMode::Rgb
                }
            }
            4 => {
                let apply_ycck = if let Some(ct) = color_transform {
                    ct
                } else {
                    adobe_transform == Some(2)
                };
                if apply_ycck {
                    ColorMode::YcckToCmyk
                } else {
                    ColorMode::Cmyk
                }
            }
            _ => unreachable!("component count validated before ColorMode::resolve"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsampleKind {
    /// 1x1 (no upsampling needed)
    Direct,
    /// 2x horizontal, 1x vertical (fancy triangle filter)
    H2V1,
    /// 1x horizontal, 2x vertical (fancy triangle filter)
    H1V2,
    /// 2x horizontal, 2x vertical (fancy 2D triangle filter)
    H2V2,
    /// General horizontal and/or vertical ratio (e.g. 4:1:1, odd sampling factors)
    General,
}

#[derive(Debug, Clone, Copy)]
pub struct ComponentLayout {
    pub block_w: usize,
    pub block_h: usize,
    pub comp_mcu_w: usize,
    pub comp_mcu_h: usize,
    pub strip_stride: usize,
    pub kind: UpsampleKind,
}

#[derive(Debug, Clone)]
pub struct ImageLayout {
    pub out_width: usize,
    pub out_height: Option<usize>,
    pub num_components: usize,
    pub mcu_cols: usize,
    pub mcu_out_w: usize,
    pub mcu_out_h: usize,
    pub comps: Vec<ComponentLayout>,
    pub needs_v_lookbehind: bool,
    pub color_mode: ColorMode,
}

/// Chooses the largest reduced IDCT block dimension in `{1, 2, 4, 8}` such that
/// `comp_samp * block_dim <= max_samp * base_n`, preserving maximum chroma resolution.
pub fn choose_block_dim(max_samp: u8, comp_samp: u8, base_n: usize) -> usize {
    let mcu_out = usize::from(max_samp) * base_n;
    let ideal = mcu_out / usize::from(comp_samp);
    if ideal >= 8 {
        8
    } else if ideal >= 4 {
        4
    } else if ideal >= 2 {
        2
    } else {
        1
    }
}

impl ImageLayout {
    pub fn new(
        frame: &FrameHeader,
        scale_denom: u8,
        color_mode: ColorMode,
    ) -> Self {
        let base_n = 8 / usize::from(scale_denom);
        let out_width = frame.width.div_ceil(u32::from(scale_denom)) as usize;
        let out_height = if frame.height > 0 {
            Some(frame.height.div_ceil(u32::from(scale_denom)) as usize)
        } else {
            None
        };
        let mcu_w_full = usize::from(frame.h_max) * 8;
        let mcu_cols = (frame.width as usize).div_ceil(mcu_w_full);
        let mcu_out_w = usize::from(frame.h_max) * base_n;
        let mcu_out_h = usize::from(frame.v_max) * base_n;

        let mut comps = Vec::with_capacity(frame.components.len());
        let mut needs_v_lookbehind = false;

        for c in &frame.components {
            let block_w = choose_block_dim(frame.h_max, c.h_samp, base_n);
            let block_h = choose_block_dim(frame.v_max, c.v_samp, base_n);
            let comp_mcu_w = usize::from(c.h_samp) * block_w;
            let comp_mcu_h = usize::from(c.v_samp) * block_h;
            let strip_stride = mcu_cols * comp_mcu_w;

            let kind = if comp_mcu_w == mcu_out_w && comp_mcu_h == mcu_out_h {
                UpsampleKind::Direct
            } else if comp_mcu_w * 2 == mcu_out_w && comp_mcu_h == mcu_out_h {
                UpsampleKind::H2V1
            } else if comp_mcu_w == mcu_out_w && comp_mcu_h * 2 == mcu_out_h {
                needs_v_lookbehind = true;
                UpsampleKind::H1V2
            } else if comp_mcu_w * 2 == mcu_out_w && comp_mcu_h * 2 == mcu_out_h {
                needs_v_lookbehind = true;
                UpsampleKind::H2V2
            } else {
                UpsampleKind::General
            };

            comps.push(ComponentLayout {
                block_w,
                block_h,
                comp_mcu_w,
                comp_mcu_h,
                strip_stride,
                kind,
            });
        }

        Self {
            out_width,
            out_height,
            num_components: frame.components.len(),
            mcu_cols,
            mcu_out_w,
            mcu_out_h,
            comps,
            needs_v_lookbehind,
            color_mode,
        }
    }

    pub fn strip_bytes_total(&self) -> Option<usize> {
        let mut total = 0usize;
        for c in &self.comps {
            let sz = c.strip_stride.checked_mul(c.comp_mcu_h)?;
            total = total.checked_add(sz)?;
        }
        Some(total)
    }
}

/// Fancy 2x horizontal upsampling (`[3, 1]` triangle filter with alternating `+1/+2` rounding).
#[inline]
fn upsample_h2v1_row(src: &[u8], dst: &mut [u8]) {
    let out_w = dst.len();
    if out_w == 0 {
        return;
    }
    if out_w == 1 {
        dst[0] = src[0];
        return;
    }
    if out_w == 2 {
        dst[0] = src[0];
        dst[1] = src[0];
        return;
    }

    let cw = out_w.div_ceil(2);
    let s0 = u16::from(src[0]);
    let s1 = u16::from(src[1]);
    dst[0] = src[0];
    dst[1] = ((3 * s0 + s1 + 2) >> 2) as u8;

    let mut i = 1;
    if cw > 2 {
        let prev_s = &src[..cw - 2];
        let cur_s = &src[1..cw - 1];
        let next_s = &src[2..cw];
        let (dst_pairs, _) = dst[2..2 * (cw - 1)].as_chunks_mut::<2>();
        for (((&prev, &cur), &next), pair) in prev_s
            .iter()
            .zip(cur_s.iter())
            .zip(next_s.iter())
            .zip(dst_pairs.iter_mut())
        {
            let cur3 = 3 * u16::from(cur);
            pair[0] = ((cur3 + u16::from(prev) + 1) >> 2) as u8;
            pair[1] = ((cur3 + u16::from(next) + 2) >> 2) as u8;
        }
        i = cw - 1;
    }
    let last = i;
    let prev = u16::from(src[last - 1]);
    let cur = u16::from(src[last]);
    dst[2 * last] = ((3 * cur + prev + 1) >> 2) as u8;
    if 2 * last + 1 < out_w {
        dst[2 * last + 1] = src[last];
    }
}

/// Fancy 2x vertical upsampling for one output row: `(3 * curr + neighbor + bias) >> 2`.
#[inline]
fn upsample_h1v2_row(curr: &[u8], neighbor: &[u8], bias: u16, dst: &mut [u8]) {
    let w = dst.len();
    let curr = &curr[..w];
    let neighbor = &neighbor[..w];
    for i in 0..w {
        dst[i] = ((3 * u16::from(curr[i]) + u16::from(neighbor[i]) + bias) >> 2) as u8;
    }
}

/// Fancy 2x2 upsampling for one output row (3:1 vertical combined with 3:1 horizontal, /16).
#[inline]
fn upsample_h2v2_row(curr: &[u8], neighbor: &[u8], v_buf: &mut [u16], dst: &mut [u8]) {
    let out_w = dst.len();
    if out_w == 0 {
        return;
    }
    let cw = out_w.div_ceil(2);
    let curr = &curr[..cw];
    let neighbor = &neighbor[..cw];
    let v = &mut v_buf[..cw];

    for i in 0..cw {
        v[i] = 3 * u16::from(curr[i]) + u16::from(neighbor[i]);
    }

    if out_w == 1 {
        dst[0] = ((v[0] + 2) >> 2) as u8;
        return;
    }
    if out_w == 2 {
        let p = ((v[0] + 2) >> 2) as u8;
        dst[0] = p;
        dst[1] = p;
        return;
    }

    dst[0] = ((4 * v[0] + 8) >> 4) as u8;
    dst[1] = ((3 * v[0] + v[1] + 7) >> 4) as u8;

    if cw > 2 {
        let prev_s = &v[..cw - 2];
        let cur_s = &v[1..cw - 1];
        let next_s = &v[2..cw];
        let (dst_pairs, _) = dst[2..2 * (cw - 1)].as_chunks_mut::<2>();
        for (((&prev, &cur), &next), pair) in prev_s
            .iter()
            .zip(cur_s.iter())
            .zip(next_s.iter())
            .zip(dst_pairs.iter_mut())
        {
            let cur3 = 3 * cur;
            pair[0] = ((cur3 + prev + 8) >> 4) as u8;
            pair[1] = ((cur3 + next + 7) >> 4) as u8;
        }
    }

    let last = cw - 1;
    let cur3 = 3 * v[last];
    dst[2 * last] = ((cur3 + v[last - 1] + 8) >> 4) as u8;
    if 2 * last + 1 < out_w {
        dst[2 * last + 1] = ((cur3 + v[last] + 7) >> 4) as u8;
    }
}

/// General horizontal upsampling (`src` covers `comp_mcu_w` per `mcu_out_w`).
#[inline]
fn upsample_general_h_row(src: &[u8], comp_mcu_w: usize, mcu_out_w: usize, dst: &mut [u8]) {
    let out_w = dst.len();
    if comp_mcu_w == mcu_out_w {
        dst.copy_from_slice(&src[..out_w]);
        return;
    }
    if mcu_out_w.is_multiple_of(comp_mcu_w) {
        let scale = mcu_out_w / comp_mcu_w;
        if scale == 4 {
            let mut x = 0usize;
            let mut si = 0usize;
            while x + 4 <= out_w {
                let val = src[si];
                dst[x] = val;
                dst[x + 1] = val;
                dst[x + 2] = val;
                dst[x + 3] = val;
                x += 4;
                si += 1;
            }
            if x < out_w {
                let val = src[si];
                dst[x..out_w].fill(val);
            }
            return;
        }
        if scale == 2 {
            upsample_h2v1_row(src, dst);
            return;
        }
        let mut x = 0usize;
        let mut si = 0usize;
        while x < out_w {
            let val = src[si];
            let end = (x + scale).min(out_w);
            dst[x..end].fill(val);
            x = end;
            si += 1;
        }
        return;
    }
    let max_idx = src.len().saturating_sub(1);
    let cw = comp_mcu_w as u64;
    let mw = mcu_out_w as u64;
    let den = 2 * mw;
    for (x, out_px) in dst.iter_mut().enumerate() {
        let num = (2 * (x as u64) + 1) * cw;
        if num <= mw {
            *out_px = src[0];
        } else {
            let shifted = num - mw;
            let i0 = ((shifted / den) as usize).min(max_idx);
            let i1 = (i0 + 1).min(max_idx);
            let rem = shifted % den;
            let val = (u64::from(src[i0]) * (den - rem) + u64::from(src[i1]) * rem + mw) / den;
            *out_px = val as u8;
        }
    }
}

// ============================================================================
// Tight color conversion row kernels (auto-vectorization friendly)
// ============================================================================

// ITU-R BT.601 / JFIF 1.02 fixed-point (scale = 65536)
const CR_R: i32 = 91881; // round(1.40200 * 65536)
const CB_G: i32 = 22554; // round(0.344136286 * 65536)
const CR_G: i32 = 46802; // round(0.714136286 * 65536)
const CB_B: i32 = 116130; // round(1.77200 * 65536)

#[inline]
fn convert_ycbcr_to_rgb_row(y_row: &[u8], cb_row: &[u8], cr_row: &[u8], out: &mut [u8]) {
    let w = y_row.len();
    debug_assert!(cb_row.len() >= w && cr_row.len() >= w && out.len() == w * 3);

    let (y_chunks, y_rem) = y_row.as_chunks::<8>();
    let (cb_chunks, cb_rem) = cb_row[..w].as_chunks::<8>();
    let (cr_chunks, cr_rem) = cr_row[..w].as_chunks::<8>();
    let (out_chunks, out_rem) = out.as_chunks_mut::<24>();

    for (((yc, cbc), crc), oc) in y_chunks
        .iter()
        .zip(cb_chunks.iter())
        .zip(cr_chunks.iter())
        .zip(out_chunks.iter_mut())
    {
        let mut r_arr = [0u8; 8];
        let mut g_arr = [0u8; 8];
        let mut b_arr = [0u8; 8];
        for i in 0..8 {
            let y = i32::from(yc[i]);
            let cb = i32::from(cbc[i]) - 128;
            let cr = i32::from(crc[i]) - 128;
            r_arr[i] = (y + ((CR_R * cr + 32768) >> 16)).clamp(0, 255) as u8;
            g_arr[i] = (y + ((-CB_G * cb - CR_G * cr + 32768) >> 16)).clamp(0, 255) as u8;
            b_arr[i] = (y + ((CB_B * cb + 32768) >> 16)).clamp(0, 255) as u8;
        }
        for i in 0..8 {
            let o = i * 3;
            oc[o] = r_arr[i];
            oc[o + 1] = g_arr[i];
            oc[o + 2] = b_arr[i];
        }
    }

    for i in 0..y_rem.len() {
        let y = i32::from(y_rem[i]);
        let cb = i32::from(cb_rem[i]) - 128;
        let cr = i32::from(cr_rem[i]) - 128;
        let r = (y + ((CR_R * cr + 32768) >> 16)).clamp(0, 255) as u8;
        let g = (y + ((-CB_G * cb - CR_G * cr + 32768) >> 16)).clamp(0, 255) as u8;
        let b = (y + ((CB_B * cb + 32768) >> 16)).clamp(0, 255) as u8;
        let o = i * 3;
        out_rem[o] = r;
        out_rem[o + 1] = g;
        out_rem[o + 2] = b;
    }
}

#[inline]
fn interleave_rgb_row(r_row: &[u8], g_row: &[u8], b_row: &[u8], out: &mut [u8]) {
    let w = r_row.len();
    for i in 0..w {
        let o = i * 3;
        out[o] = r_row[i];
        out[o + 1] = g_row[i];
        out[o + 2] = b_row[i];
    }
}

#[inline]
fn convert_ycck_to_cmyk_row(
    y_row: &[u8],
    cb_row: &[u8],
    cr_row: &[u8],
    k_row: &[u8],
    out: &mut [u8],
) {
    let w = y_row.len();
    for i in 0..w {
        let y = i32::from(y_row[i]);
        let cb = i32::from(cb_row[i]) - 128;
        let cr = i32::from(cr_row[i]) - 128;
        let r = (y + ((CR_R * cr + 32768) >> 16)).clamp(0, 255) as u8;
        let g = (y + ((-CB_G * cb - CR_G * cr + 32768) >> 16)).clamp(0, 255) as u8;
        let b = (y + ((CB_B * cb + 32768) >> 16)).clamp(0, 255) as u8;
        let o = i * 4;
        out[o] = 255 - r;
        out[o + 1] = 255 - g;
        out[o + 2] = 255 - b;
        out[o + 3] = k_row[i];
    }
}

#[inline]
fn interleave_cmyk_row(c_row: &[u8], m_row: &[u8], y_row: &[u8], k_row: &[u8], out: &mut [u8]) {
    let w = c_row.len();
    for i in 0..w {
        let o = i * 4;
        out[o] = c_row[i];
        out[o + 1] = m_row[i];
        out[o + 2] = y_row[i];
        out[o + 3] = k_row[i];
    }
}

fn emit_color_row(color_mode: ColorMode, planes: &[&[u8]], out: &mut [u8]) {
    match color_mode {
        ColorMode::Gray => out.copy_from_slice(planes[0]),
        ColorMode::Rgb => interleave_rgb_row(planes[0], planes[1], planes[2], out),
        ColorMode::YCbCrToRgb => convert_ycbcr_to_rgb_row(planes[0], planes[1], planes[2], out),
        ColorMode::Cmyk => interleave_cmyk_row(planes[0], planes[1], planes[2], planes[3], out),
        ColorMode::YcckToCmyk => {
            convert_ycck_to_cmyk_row(planes[0], planes[1], planes[2], planes[3], out)
        }
    }
}

/// Where the rows of pixels go, one after another.
pub trait RowSink {
    fn put(&mut self, row: &[u8]);
}

impl RowSink for Vec<u8> {
    fn put(&mut self, row: &[u8]) {
        self.extend_from_slice(row);
    }
}

/// Rows written one after another into room that is already there; one that does not fit is cut.
pub struct Slab<'a> {
    pub rest: &'a mut [u8],
}

impl RowSink for Slab<'_> {
    fn put(&mut self, row: &[u8]) {
        let n = row.len().min(self.rest.len());
        let (head, tail) = std::mem::take(&mut self.rest).split_at_mut(n);
        head.copy_from_slice(&row[..n]);
        self.rest = tail;
    }
}

/// Stateful MCU-row emitter that performs upsampling (with 1-row lookbehind for fancy
/// vertical 2x filtering) and color conversion into the destination RGB/Gray/CMYK buffer.
pub struct RowEmitter {
    layout: ImageLayout,
    rows_emitted: usize,
    mcu_rows_seen: usize,
    up_rows: Vec<Vec<u8>>,
    v_buf: Vec<u16>,
    row_out: Vec<u8>,
    // Lookbehind state (only allocated when `layout.needs_v_lookbehind`)
    has_pending: bool,
    saved_above: Vec<Vec<u8>>,
    saved_curr: Vec<Vec<u8>>,
    saved_non_v2: Vec<[Vec<u8>; 2]>,
}

impl RowEmitter {
    pub fn new(layout: ImageLayout) -> Self {
        let nc = layout.num_components;
        let out_w = layout.out_width;
        let mut up_rows = Vec::with_capacity(nc);
        for c in &layout.comps {
            if c.kind == UpsampleKind::Direct {
                up_rows.push(Vec::new());
            } else {
                up_rows.push(vec![0u8; out_w]);
            }
        }
        let v_buf = if layout.comps.iter().any(|c| c.kind == UpsampleKind::H2V2) {
            vec![0u16; out_w.div_ceil(2)]
        } else {
            Vec::new()
        };

        let mut saved_above = Vec::new();
        let mut saved_curr = Vec::new();
        let mut saved_non_v2 = Vec::new();
        if layout.needs_v_lookbehind {
            saved_above.reserve(nc);
            saved_curr.reserve(nc);
            saved_non_v2.reserve(nc);
            for c in &layout.comps {
                if matches!(c.kind, UpsampleKind::H1V2 | UpsampleKind::H2V2) {
                    let row_w = if c.kind == UpsampleKind::H2V2 {
                        out_w.div_ceil(2)
                    } else {
                        out_w
                    };
                    saved_above.push(vec![128u8; row_w]);
                    saved_curr.push(vec![128u8; row_w]);
                    saved_non_v2.push([Vec::new(), Vec::new()]);
                } else {
                    saved_above.push(Vec::new());
                    saved_curr.push(Vec::new());
                    saved_non_v2.push([vec![128u8; out_w], vec![128u8; out_w]]);
                }
            }
        }

        let row_out = vec![0u8; out_w * nc];

        Self {
            layout,
            rows_emitted: 0,
            mcu_rows_seen: 0,
            up_rows,
            v_buf,
            row_out,
            has_pending: false,
            saved_above,
            saved_curr,
            saved_non_v2,
        }
    }

    pub fn rows_emitted(&self) -> usize {
        self.rows_emitted
    }

    pub fn set_out_height(&mut self, out_height: usize) {
        self.layout.out_height = Some(out_height);
    }

    fn max_rows(&self) -> usize {
        self.layout.out_height.unwrap_or(usize::MAX)
    }

    /// Sets the emitter as it stands after `seen` MCU rows (one at least) have been fed to a new
    /// one: `last` is the last of them and `before` the one before it, when there is one. The rows
    /// it gives from then on are the ones that one would give.
    pub fn prime<S: AsRef<[u8]>>(&mut self, seen: usize, before: Option<&[S]>, last: &[S]) {
        self.mcu_rows_seen = seen;
        self.has_pending = false;
        if !self.layout.needs_v_lookbehind {
            self.rows_emitted = (seen * self.layout.mcu_out_h).min(self.max_rows());
            return;
        }
        // The last two rows of pixels of each MCU row wait for the next one.
        self.rows_emitted = (seen * self.layout.mcu_out_h).saturating_sub(2).min(self.max_rows());
        if self.rows_emitted >= self.max_rows() {
            return;
        }
        // With one row of samples to an MCU row, the row above the last is the one before.
        if self.layout.mcu_out_h / 2 < 2
            && let Some(before) = before
        {
            self.save_tail(before);
            self.has_pending = true;
        }
        self.save_tail(last);
        self.has_pending = true;
    }

    /// Feeds one decoded MCU row (component strips) and emits ready output rows.
    pub fn push_mcu_row<S: AsRef<[u8]>, O: RowSink>(&mut self, strips: &[S], output: &mut O) {
        if self.rows_emitted >= self.max_rows() {
            return;
        }

        if !self.layout.needs_v_lookbehind {
            self.push_no_lookbehind(strips, output);
            self.mcu_rows_seen += 1;
            return;
        }

        // First flush the 2 pending rows from the bottom of the previous MCU row,
        // using row 0 of `strips` as their `below` neighbor.
        if self.has_pending {
            self.emit_pending_pair(Some(strips), output);
            if self.rows_emitted >= self.max_rows() {
                self.has_pending = false;
                self.mcu_rows_seen += 1;
                return;
            }
        }

        let mcu_out_h = self.layout.mcu_out_h;
        let ch = mcu_out_h / 2; // vertical samples per MCU for every H1V2/H2V2 component
        let valid_ch = self
            .layout
            .out_height
            .map(|h| h.div_ceil(2))
            .unwrap_or(usize::MAX);
        let global_ch_base = self.mcu_rows_seen * ch;

        // Emit chroma rows 0 .. ch - 1 (each produces 2 output rows: 2*cr and 2*cr + 1).
        for cr in 0..ch.saturating_sub(1) {
            if self.rows_emitted >= self.max_rows() {
                break;
            }
            let global_cr = global_ch_base + cr;
            // Upper half (2*cr): uses `above`
            self.emit_v2_half_row(strips, cr, true, global_cr, valid_ch, output);
            if self.rows_emitted >= self.max_rows() {
                break;
            }
            // Lower half (2*cr + 1): uses `below`
            self.emit_v2_half_row(strips, cr, false, global_cr, valid_ch, output);
        }

        // Save the last chroma row `ch - 1` (output rows `mcu_out_h - 2` and `mcu_out_h - 1`)
        // as pending until the next MCU row (or `finish()`) arrives.
        if self.rows_emitted < self.max_rows() {
            self.save_tail(strips);
            self.has_pending = true;
        } else {
            self.has_pending = false;
        }

        self.mcu_rows_seen += 1;
    }

    /// Keeps of an MCU row what its last two rows of pixels are made of: they are given when the
    /// next one comes, or at the end.
    fn save_tail<S: AsRef<[u8]>>(&mut self, strips: &[S]) {
        let mcu_out_h = self.layout.mcu_out_h;
        let ch = mcu_out_h / 2;
        {
            let out_w = self.layout.out_width;
            for (ci, cl) in self.layout.comps.iter().enumerate() {
                let strip = strips[ci].as_ref();
                if matches!(cl.kind, UpsampleKind::H1V2 | UpsampleKind::H2V2) {
                    let row_w = self.saved_curr[ci].len();
                    let last_off = (ch - 1) * cl.strip_stride;
                    if ch >= 2 {
                        let prev_off = (ch - 2) * cl.strip_stride;
                        self.saved_above[ci].copy_from_slice(&strip[prev_off..prev_off + row_w]);
                        self.saved_curr[ci].copy_from_slice(&strip[last_off..last_off + row_w]);
                    } else if self.has_pending {
                        std::mem::swap(&mut self.saved_above[ci], &mut self.saved_curr[ci]);
                        self.saved_curr[ci].copy_from_slice(&strip[last_off..last_off + row_w]);
                    } else {
                        self.saved_above[ci].copy_from_slice(&strip[last_off..last_off + row_w]);
                        self.saved_curr[ci].copy_from_slice(&strip[last_off..last_off + row_w]);
                    }
                } else {
                    for pair_idx in 0..2 {
                        let ly = mcu_out_h - 2 + pair_idx;
                        let dst = &mut self.saved_non_v2[ci][pair_idx];
                        match cl.kind {
                            UpsampleKind::Direct => {
                                let off = ly * cl.strip_stride;
                                dst.copy_from_slice(&strip[off..off + out_w]);
                            }
                            UpsampleKind::H2V1 => {
                                let off = ly * cl.strip_stride;
                                upsample_h2v1_row(&strip[off..off + cl.strip_stride], dst);
                            }
                            UpsampleKind::General => {
                                let sy = (ly * cl.comp_mcu_h) / mcu_out_h;
                                let off = sy * cl.strip_stride;
                                upsample_general_h_row(
                                    &strip[off..off + cl.strip_stride],
                                    cl.comp_mcu_w,
                                    self.layout.mcu_out_w,
                                    dst,
                                );
                            }
                            UpsampleKind::H1V2 | UpsampleKind::H2V2 => unreachable!(),
                        }
                    }
                }
            }
        }
    }

    fn push_no_lookbehind<S: AsRef<[u8]>, O: RowSink>(&mut self, strips: &[S], output: &mut O) {
        let mcu_out_h = self.layout.mcu_out_h;
        let mcu_out_w = self.layout.mcu_out_w;
        let out_w = self.layout.out_width;
        let nc = self.layout.num_components;

        for ly in 0..mcu_out_h {
            if self.rows_emitted >= self.max_rows() {
                break;
            }
            for ci in 0..nc {
                let cl = self.layout.comps[ci];
                let strip = strips[ci].as_ref();
                match cl.kind {
                    UpsampleKind::Direct => {}
                    UpsampleKind::H2V1 => {
                        let off = ly * cl.strip_stride;
                        upsample_h2v1_row(&strip[off..off + cl.strip_stride], &mut self.up_rows[ci]);
                    }
                    UpsampleKind::General => {
                        let sy = (ly * cl.comp_mcu_h) / mcu_out_h;
                        let off = sy * cl.strip_stride;
                        upsample_general_h_row(
                            &strip[off..off + cl.strip_stride],
                            cl.comp_mcu_w,
                            mcu_out_w,
                            &mut self.up_rows[ci],
                        );
                    }
                    UpsampleKind::H1V2 | UpsampleKind::H2V2 => unreachable!(),
                }
            }
            let mut slices: [&[u8]; 4] = [&[]; 4];
            for ci in 0..nc {
                let cl = self.layout.comps[ci];
                slices[ci] = if cl.kind == UpsampleKind::Direct {
                    let off = ly * cl.strip_stride;
                    &strips[ci].as_ref()[off..off + out_w]
                } else {
                    &self.up_rows[ci]
                };
            }
            emit_color_row(self.layout.color_mode, &slices[..nc], &mut self.row_out);
            output.put(&self.row_out);
            self.rows_emitted += 1;
        }
    }

    fn emit_v2_half_row<S: AsRef<[u8]>, O: RowSink>(
        &mut self,
        strips: &[S],
        cr: usize,
        is_upper: bool,
        global_cr: usize,
        valid_ch: usize,
        output: &mut O,
    ) {
        let ly = 2 * cr + usize::from(!is_upper);
        let out_w = self.layout.out_width;
        let mcu_out_w = self.layout.mcu_out_w;
        let mcu_out_h = self.layout.mcu_out_h;
        let nc = self.layout.num_components;

        for ci in 0..nc {
            let cl = self.layout.comps[ci];
            let strip = strips[ci].as_ref();
            match cl.kind {
                UpsampleKind::Direct => {}
                UpsampleKind::H2V1 => {
                    let off = ly * cl.strip_stride;
                    upsample_h2v1_row(&strip[off..off + cl.strip_stride], &mut self.up_rows[ci]);
                }
                UpsampleKind::H1V2 => {
                    let cur_off = cr * cl.strip_stride;
                    let curr = &strip[cur_off..cur_off + cl.strip_stride];
                    let neighbor: &[u8] = if is_upper {
                        if cr > 0 {
                            let off = (cr - 1) * cl.strip_stride;
                            &strip[off..off + cl.strip_stride]
                        } else if self.has_pending {
                            &self.saved_curr[ci]
                        } else {
                            curr
                        }
                    } else if global_cr + 1 >= valid_ch {
                        curr
                    } else {
                        let off = (cr + 1) * cl.strip_stride;
                        &strip[off..off + cl.strip_stride]
                    };
                    let bias = if is_upper { 1 } else { 2 };
                    upsample_h1v2_row(curr, neighbor, bias, &mut self.up_rows[ci]);
                }
                UpsampleKind::H2V2 => {
                    let cur_off = cr * cl.strip_stride;
                    let curr = &strip[cur_off..cur_off + cl.strip_stride];
                    let neighbor: &[u8] = if is_upper {
                        if cr > 0 {
                            let off = (cr - 1) * cl.strip_stride;
                            &strip[off..off + cl.strip_stride]
                        } else if self.has_pending {
                            &self.saved_curr[ci]
                        } else {
                            curr
                        }
                    } else if global_cr + 1 >= valid_ch {
                        curr
                    } else {
                        let off = (cr + 1) * cl.strip_stride;
                        &strip[off..off + cl.strip_stride]
                    };
                    upsample_h2v2_row(curr, neighbor, &mut self.v_buf, &mut self.up_rows[ci]);
                }
                UpsampleKind::General => {
                    let sy = (ly * cl.comp_mcu_h) / mcu_out_h;
                    let off = sy * cl.strip_stride;
                    upsample_general_h_row(
                        &strip[off..off + cl.strip_stride],
                        cl.comp_mcu_w,
                        mcu_out_w,
                        &mut self.up_rows[ci],
                    );
                }
            }
        }

        let mut slices: [&[u8]; 4] = [&[]; 4];
        for ci in 0..nc {
            let cl = self.layout.comps[ci];
            slices[ci] = if cl.kind == UpsampleKind::Direct {
                let off = ly * cl.strip_stride;
                &strips[ci].as_ref()[off..off + out_w]
            } else {
                &self.up_rows[ci]
            };
        }
        emit_color_row(self.layout.color_mode, &slices[..nc], &mut self.row_out);
        output.put(&self.row_out);
        self.rows_emitted += 1;
    }

    fn emit_pending_pair<S: AsRef<[u8]>, O: RowSink>(&mut self, next_strips: Option<&[S]>, output: &mut O) {
        let nc = self.layout.num_components;
        let valid_ch = self
            .layout
            .out_height
            .map(|h| h.div_ceil(2))
            .unwrap_or(usize::MAX);
        // The pending chroma row is the last chroma row of `mcu_rows_seen - 1`.
        let ch = self.layout.mcu_out_h / 2;
        let pending_global_cr = self.mcu_rows_seen * ch - 1;

        for pair_idx in 0..2 {
            if self.rows_emitted >= self.max_rows() {
                break;
            }
            let is_upper = pair_idx == 0;
            for ci in 0..nc {
                let cl = self.layout.comps[ci];
                match cl.kind {
                    UpsampleKind::H1V2 => {
                        let curr = &self.saved_curr[ci];
                        let neighbor: &[u8] = if is_upper {
                            &self.saved_above[ci]
                        } else if pending_global_cr + 1 >= valid_ch {
                            curr
                        } else if let Some(ns) = next_strips {
                            &ns[ci].as_ref()[..curr.len()]
                        } else {
                            curr
                        };
                        let bias = if is_upper { 1 } else { 2 };
                        upsample_h1v2_row(curr, neighbor, bias, &mut self.up_rows[ci]);
                    }
                    UpsampleKind::H2V2 => {
                        let curr = &self.saved_curr[ci];
                        let neighbor: &[u8] = if is_upper {
                            &self.saved_above[ci]
                        } else if pending_global_cr + 1 >= valid_ch {
                            curr
                        } else if let Some(ns) = next_strips {
                            &ns[ci].as_ref()[..curr.len()]
                        } else {
                            curr
                        };
                        upsample_h2v2_row(curr, neighbor, &mut self.v_buf, &mut self.up_rows[ci]);
                    }
                    _ => {}
                }
            }

            let mut slices: [&[u8]; 4] = [&[]; 4];
            for ci in 0..nc {
                let cl = self.layout.comps[ci];
                slices[ci] = if matches!(cl.kind, UpsampleKind::H1V2 | UpsampleKind::H2V2) {
                    &self.up_rows[ci]
                } else {
                    &self.saved_non_v2[ci][pair_idx]
                };
            }
            emit_color_row(self.layout.color_mode, &slices[..nc], &mut self.row_out);
            output.put(&self.row_out);
            self.rows_emitted += 1;
        }
    }

    /// Flushes any pending bottom lookbehind rows (clamping `below` to `curr`).
    pub fn finish<O: RowSink>(&mut self, output: &mut O) {
        if self.has_pending && self.rows_emitted < self.max_rows() {
            self.emit_pending_pair::<Vec<u8>, O>(None, output);
        }
        self.has_pending = false;
    }
}
