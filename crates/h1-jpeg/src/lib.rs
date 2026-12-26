#![forbid(unsafe_code)]

//! From-scratch pure-Rust JPEG (`/DCTDecode`) decoder for H1st0ry PDF.
//!
//! Supports baseline (SOF0), extended sequential Huffman (SOF1, 8-bit and 12-bit),
//! and progressive Huffman (SOF2) JPEG images per ITU-T T.81, JFIF 1.02, Adobe TN 5116,
//! and PDF `/DCTDecode` color transform rules.

mod abreast;
mod entropy;
mod huffman;
mod idct;
mod marker;
mod upsample;

#[cfg(test)]
mod tests;

use std::fmt;
use std::time::Instant;

pub use crate::abreast::Each;
use crate::abreast::{Plan, decode_sequential_abreast};
use crate::entropy::{
    CoeffPlane, decode_progressive_scan, decode_sequential_scan_into_planes,
    decode_sequential_streaming,
};
use crate::huffman::HuffmanTable;
use crate::idct::idct_block;
use crate::marker::{
    FrameHeader, M_APP0, M_APP14, M_DAC, M_DHT, M_DNL, M_DQT, M_DRI, M_EOI, M_RST0, M_RST7, M_SOI,
    M_SOS, QuantTable, ScanHeader, is_standalone_marker, is_supported_sof, is_unsupported_sof,
    next_marker, parse_app0_jfif, parse_app14_adobe, parse_dnl, parse_dqt, parse_dri, parse_sof,
    parse_sos, read_segment,
};
use crate::upsample::{ColorMode, ImageLayout, RowEmitter};

const MAX_SCANS: usize = 512;
const MID_GRAY: u8 = 128;

/// Resource limits enforced before any significant heap allocation.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_pixels: u64,
    pub max_alloc_bytes: usize,
    /// When to give up, however little is left to do: nobody waits for the picture after that.
    /// It is looked at between scans, and a file may have hundreds over the whole picture.
    pub until: Option<Instant>,
}

impl Limits {
    fn late(&self) -> Result<(), Error> {
        match self.until {
            Some(until) if Instant::now() >= until => Err(Error::LimitExceeded("time")),
            _ => Ok(()),
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_pixels: 1u64 << 28,
            max_alloc_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
            until: None,
        }
    }
}

/// Header metadata parsed cheaply by [`info`].
#[derive(Debug, Clone, Copy)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    pub components: u8,
    pub precision: u8,
    pub progressive: bool,
    pub adobe_transform: Option<u8>,
    pub has_jfif: bool,
}

/// Decoded 8-bit interleaved row-major image data.
#[derive(Debug, Clone)]
pub struct Decoded {
    pub width: u32,
    pub height: u32,
    pub components: u8,
    pub data: Vec<u8>,
}

/// Errors returned by [`info`] and [`decode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidFormat(&'static str),
    Unsupported(&'static str),
    LimitExceeded(&'static str),
    InvalidParameter(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidFormat(msg) => write!(f, "invalid JPEG format: {msg}"),
            Error::Unsupported(msg) => write!(f, "unsupported JPEG feature: {msg}"),
            Error::LimitExceeded(msg) => write!(f, "JPEG decoding limit exceeded: {msg}"),
            Error::InvalidParameter(msg) => write!(f, "invalid decode parameter: {msg}"),
        }
    }
}

impl std::error::Error for Error {}

/// Verifies SOI (`0xFF 0xD8`) at the start of the stream and returns the position right after it.
fn expect_soi(data: &[u8]) -> Result<usize, Error> {
    if data.len() < 2 || data[0] != 0xFF || data[1] != M_SOI {
        return Err(Error::InvalidFormat("missing SOI marker"));
    }
    Ok(2)
}

/// Parses JPEG headers only (no entropy decoding, no pixel allocations).
pub fn info(data: &[u8]) -> Result<Info, Error> {
    let mut pos = expect_soi(data)?;
    let mut frame: Option<FrameHeader> = None;
    let mut adobe_transform: Option<u8> = None;
    let mut has_jfif = false;

    while let Some(m) = next_marker(data, &mut pos) {
        if m == M_EOI || m == M_SOS {
            break;
        }
        if is_standalone_marker(m) {
            continue;
        }
        if is_unsupported_sof(m) {
            return Err(Error::Unsupported(
                "lossless, differential, hierarchical, or arithmetic-coded JPEG",
            ));
        }

        let payload = match read_segment(data, &mut pos) {
            Ok(Some(p)) => p,
            Ok(None) => {
                // Truncated segment: if we already have the frame header, return what we have.
                if frame.is_some() {
                    break;
                }
                return Err(Error::InvalidFormat("truncated marker segment before SOF"));
            }
            Err(e) => {
                if frame.is_some() {
                    break;
                }
                return Err(e);
            }
        };

        if is_supported_sof(m) {
            if frame.is_some() {
                return Err(Error::InvalidFormat("multiple SOF markers"));
            }
            frame = Some(parse_sof(m, payload)?);
        } else if m == M_APP0 {
            if parse_app0_jfif(payload) {
                has_jfif = true;
            }
        } else if m == M_APP14 {
            if let Some(tr) = parse_app14_adobe(payload) {
                adobe_transform = Some(tr);
            }
        } else if m == M_DNL
            && let Some(ref mut f) = frame
            && f.height == 0
            && let Ok(nl) = parse_dnl(payload)
        {
            f.height = nl;
        }
    }

    let f = frame.ok_or(Error::InvalidFormat("missing SOF marker"))?;
    Ok(Info {
        width: f.width,
        height: f.height,
        components: f.components.len() as u8,
        precision: f.precision,
        progressive: f.progressive,
        adobe_transform,
        has_jfif,
    })
}

/// Scans forward from the start of scan 1's entropy data to locate a `DNL` marker (`0xFF 0xDC`).
/// Returns `Some(height)` if a valid DNL segment is found before the next SOS or EOI.
fn prescan_dnl(data: &[u8], start_pos: usize) -> Option<u32> {
    let mut pos = start_pos;
    while let Some(m) = next_marker(data, &mut pos) {
        if (M_RST0..=M_RST7).contains(&m) || m == M_SOI || m == marker::M_TEM {
            continue;
        }
        if m == M_DNL {
            if let Ok(Some(payload)) = read_segment(data, &mut pos)
                && let Ok(nl) = parse_dnl(payload)
            {
                return Some(nl);
            }
            return None;
        }
        if m == M_EOI || m == M_SOS {
            return None;
        }
        // Skip any intervening marker segment (e.g., COM/APP/DHT/DQT) cleanly.
        match read_segment(data, &mut pos) {
            Ok(Some(_)) => {}
            _ => return None,
        }
    }
    None
}

/// Validates dimensions and expected byte budget against `limits`.
fn check_frame_limits(width: u32, height: u32, limits: &Limits) -> Result<(), Error> {
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(Error::LimitExceeded("pixel count overflow"))?;
    if pixels > limits.max_pixels {
        return Err(Error::LimitExceeded("image pixel count exceeds max_pixels"));
    }
    Ok(())
}

/// Computes `out_width * out_height * components` checked against `limits.max_alloc_bytes`.
fn check_output_bytes(
    out_width: usize,
    out_height: usize,
    components: usize,
    extra_bytes: usize,
    limits: &Limits,
) -> Result<usize, Error> {
    let out_bytes = out_width
        .checked_mul(out_height)
        .and_then(|n| n.checked_mul(components))
        .ok_or(Error::LimitExceeded("output size overflow"))?;
    let total = out_bytes
        .checked_add(extra_bytes)
        .ok_or(Error::LimitExceeded("allocation size overflow"))?;
    if total > limits.max_alloc_bytes {
        return Err(Error::LimitExceeded(
            "required allocation exceeds max_alloc_bytes",
        ));
    }
    Ok(out_bytes)
}

/// Produces a solid mid-gray image (e.g. when a file is truncated after a valid SOF
/// before any scan data).
fn make_mid_gray_decoded(
    frame: &FrameHeader,
    scale_denom: u8,
    limits: &Limits,
) -> Result<Decoded, Error> {
    if frame.height == 0 {
        return Err(Error::InvalidFormat("zero-height frame with no scan/DNL"));
    }
    check_frame_limits(frame.width, frame.height, limits)?;
    let out_w = frame.width.div_ceil(u32::from(scale_denom)) as usize;
    let out_h = frame.height.div_ceil(u32::from(scale_denom)) as usize;
    let nc = frame.components.len();
    let out_bytes = check_output_bytes(out_w, out_h, nc, 0, limits)?;
    Ok(Decoded {
        width: out_w as u32,
        height: out_h as u32,
        components: nc as u8,
        data: vec![MID_GRAY; out_bytes],
    })
}

/// Decodes a JPEG image into 8-bit interleaved row-major pixels.
///
/// - `color_transform`: the PDF `/ColorTransform` decode parameter if present (`Some(true/false)`),
///   else `None`.
/// - `scale_denom`: `1`, `2`, `4`, or `8` — decode at `1/scale_denom` size (ceil), using
///   reduced-size IDCT; `1` = full size.
pub fn decode(
    data: &[u8],
    color_transform: Option<bool>,
    scale_denom: u8,
    limits: &Limits,
) -> Result<Decoded, Error> {
    decode_with(data, color_transform, scale_denom, limits, None)
}

/// [`decode`], with what does not have to be done in order shared out among `width` threads by
/// `each`, which calls a function with every number below another and returns when all the calls
/// have. The pixels are those of [`decode`], and so is what is refused.
pub fn decode_abreast(
    data: &[u8],
    color_transform: Option<bool>,
    scale_denom: u8,
    limits: &Limits,
    width: usize,
    each: Each<'_>,
) -> Result<Decoded, Error> {
    decode_with(data, color_transform, scale_denom, limits, Some(Share { width, each, room: None }))
}

/// Whom the work is shared out among.
#[derive(Clone, Copy)]
struct Share<'a> {
    width: usize,
    each: Each<'a>,
    /// MCU rows to keep at a time whatever the image is like: the tests ask for it.
    room: Option<usize>,
}

fn decode_with(
    data: &[u8],
    color_transform: Option<bool>,
    scale_denom: u8,
    limits: &Limits,
    share: Option<Share<'_>>,
) -> Result<Decoded, Error> {
    if !matches!(scale_denom, 1 | 2 | 4 | 8) {
        return Err(Error::InvalidParameter(
            "scale_denom must be 1, 2, 4, or 8",
        ));
    }

    let mut pos = expect_soi(data)?;
    let mut frame: Option<FrameHeader> = None;
    let mut adobe_transform: Option<u8> = None;
    let mut qtables: [Option<QuantTable>; 4] = [None, None, None, None];
    let mut dc_tables: [Option<HuffmanTable>; 4] = [None, None, None, None];
    let mut ac_tables: [Option<HuffmanTable>; 4] = [None, None, None, None];
    let mut saw_dht = false;
    let mut restart_interval: u32 = 0;

    // Step 1: Parse header markers up to the first SOS.
    let first_scan = loop {
        let Some(m) = next_marker(data, &mut pos) else {
            // EOF before any SOS: if frame header was readable, return mid-gray partial image.
            return match frame {
                Some(ref f) => make_mid_gray_decoded(f, scale_denom, limits),
                None => Err(Error::InvalidFormat("missing SOF marker")),
            };
        };

        if m == M_EOI {
            return match frame {
                Some(ref f) => make_mid_gray_decoded(f, scale_denom, limits),
                None => Err(Error::InvalidFormat("EOI before SOF")),
            };
        }
        if is_standalone_marker(m) {
            continue;
        }
        if is_unsupported_sof(m) {
            return Err(Error::Unsupported(
                "lossless, differential, hierarchical, or arithmetic-coded JPEG",
            ));
        }
        if m == M_DAC {
            // Skip DAC payload (if an arithmetic SOF follows, it will be rejected as Unsupported).
            match read_segment(data, &mut pos) {
                Ok(Some(_)) => continue,
                Ok(None) => {
                    return match frame {
                        Some(ref f) => make_mid_gray_decoded(f, scale_denom, limits),
                        None => Err(Error::InvalidFormat("truncated DAC segment")),
                    };
                }
                Err(e) => return Err(e),
            }
        }

        let payload = match read_segment(data, &mut pos) {
            Ok(Some(p)) => p,
            Ok(None) => {
                // Truncated segment after valid SOF: return mid-gray partial image.
                return match frame {
                    Some(ref f) => make_mid_gray_decoded(f, scale_denom, limits),
                    None => Err(Error::InvalidFormat("truncated marker segment before SOF")),
                };
            }
            Err(e) => return Err(e),
        };

        if is_supported_sof(m) {
            if frame.is_some() {
                return Err(Error::InvalidFormat("multiple SOF markers"));
            }
            let f = parse_sof(m, payload)?;
            let nc = f.components.len();
            if !matches!(nc, 1 | 3 | 4) {
                return Err(Error::Unsupported(
                    "only 1, 3, or 4 color components are supported",
                ));
            }
            if f.precision != 8 && !(f.precision == 12 && !f.progressive) {
                return Err(Error::Unsupported(
                    "only 8-bit (and 12-bit sequential) sample precision is supported",
                ));
            }
            if f.height > 0 {
                check_frame_limits(f.width, f.height, limits)?;
            } else if u64::from(f.width) > limits.max_pixels {
                return Err(Error::LimitExceeded("image width exceeds max_pixels"));
            }
            frame = Some(f);
        } else if m == M_DQT {
            parse_dqt(payload, &mut qtables)?;
        } else if m == M_DHT {
            HuffmanTable::parse_dht(payload, &mut dc_tables, &mut ac_tables)?;
            saw_dht = true;
        } else if m == M_DRI {
            restart_interval = parse_dri(payload)?;
        } else if m == M_APP14 {
            if let Some(tr) = parse_app14_adobe(payload) {
                adobe_transform = Some(tr);
            }
        } else if m == M_APP0 {
            let _ = parse_app0_jfif(payload);
        } else if m == M_DNL {
            if let Some(ref mut f) = frame
                && f.height == 0
            {
                let nl = parse_dnl(payload)?;
                if nl == 0 {
                    return Err(Error::InvalidFormat("DNL height is zero"));
                }
                check_frame_limits(f.width, nl, limits)?;
                f.height = nl;
            }
        } else if m == M_SOS {
            let f = frame
                .as_ref()
                .ok_or(Error::InvalidFormat("SOS before SOF"))?;
            let scan = parse_sos(payload, f)?;
            break scan;
        }
    };

    let mut frame = frame.ok_or(Error::InvalidFormat("missing SOF marker"))?;

    // If no DHT appeared before the first scan (e.g. MJPEG), install standard Annex K tables.
    if !saw_dht {
        HuffmanTable::install_standard_tables(&mut dc_tables, &mut ac_tables);
    }

    // If frame.height == 0 (DNL mode), try to prescan for the DNL marker right after scan 1.
    let dnl_from_prescan = if frame.height == 0 {
        if let Some(nl) = prescan_dnl(data, pos) {
            if nl == 0 {
                return Err(Error::InvalidFormat("DNL height is zero"));
            }
            check_frame_limits(frame.width, nl, limits)?;
            frame.height = nl;
            true
        } else {
            false
        }
    } else {
        false
    };

    let color_mode = ColorMode::resolve(&frame, adobe_transform, color_transform);
    let nc = frame.components.len();

    // ========================================================================
    // Path A: Single-scan sequential (SOF0/SOF1, Ns == Nf) -> fast streaming!
    // ========================================================================
    if !frame.progressive && first_scan.components.len() == nc {
        let layout = ImageLayout::new(&frame, scale_denom, color_mode);
        let strip_bytes = layout
            .strip_bytes_total()
            .ok_or(Error::LimitExceeded("strip buffer size overflow"))?;
        let mcu_h_full = usize::from(frame.v_max) * 8;

        let (max_mcu_rows, initial_out_bytes, max_out_bytes) = if frame.height > 0 {
            let out_h = frame.height.div_ceil(u32::from(scale_denom)) as usize;
            let out_bytes =
                check_output_bytes(layout.out_width, out_h, nc, strip_bytes, limits)?;
            let mcu_rows = (frame.height as usize).div_ceil(mcu_h_full);
            (mcu_rows, out_bytes, out_bytes)
        } else {
            if strip_bytes > limits.max_alloc_bytes {
                return Err(Error::LimitExceeded("strip allocation exceeds limit"));
            }
            let max_h = (limits.max_pixels / u64::from(frame.width)).min(65535) as usize;
            if max_h == 0 {
                return Err(Error::LimitExceeded("max_pixels too small for frame width"));
            }
            let max_mcu_rows = max_h.div_ceil(mcu_h_full);
            let max_out_bytes = limits.max_alloc_bytes - strip_bytes;
            (max_mcu_rows, 0, max_out_bytes)
        };

        // The same pixels with the work shared out, when there is someone to share it with, enough
        // of it, and room for what is kept meanwhile.
        if let Some(share) = share
            && frame.height > 0
            && let Some(plan) = Plan::new(&frame, &first_scan, &layout, max_mcu_rows, restart_interval as usize, share.width, share.room)
            && let Some(kept) = plan.bytes()
            && initial_out_bytes.checked_add(kept).is_some_and(|all| all <= limits.max_alloc_bytes)
        {
            let mut output = vec![0u8; initial_out_bytes];
            decode_sequential_abreast(
                data,
                pos,
                &frame,
                &first_scan,
                &dc_tables,
                &ac_tables,
                &qtables,
                restart_interval,
                &layout,
                max_mcu_rows,
                &plan,
                share.each,
                &mut output,
            )?;
            return Ok(Decoded {
                width: layout.out_width as u32,
                height: frame.height.div_ceil(u32::from(scale_denom)),
                components: nc as u8,
                data: output,
            });
        }

        let mut output = Vec::with_capacity(initial_out_bytes);

        let mut emitter = RowEmitter::new(layout.clone());
        let outcome = decode_sequential_streaming(
            data,
            pos,
            &frame,
            &first_scan,
            &dc_tables,
            &ac_tables,
            &qtables,
            restart_interval,
            &layout,
            max_mcu_rows,
            max_out_bytes,
            &mut emitter,
            &mut output,
        )?;

        // If frame.height was still 0 (no DNL found by prescan), check if DNL appeared right after
        // the scan, or fall back to the decoded MCU rows.
        if frame.height == 0 {
            let mut dnl_height = None;
            let mut scan_pos = outcome.pos;
            let mut next_m = outcome.latched_marker;
            loop {
                let m = match next_m.take() {
                    Some(m) => m,
                    None => match next_marker(data, &mut scan_pos) {
                        Some(m) => m,
                        None => break,
                    },
                };
                if m == M_DNL {
                    if let Ok(Some(payload)) = read_segment(data, &mut scan_pos)
                        && let Ok(nl) = parse_dnl(payload)
                        && nl > 0
                    {
                        check_frame_limits(frame.width, nl, limits)?;
                        dnl_height = Some(nl);
                    }
                    break;
                }
                if m == M_EOI || m == M_SOS {
                    break;
                }
                if !is_standalone_marker(m) && !matches!(read_segment(data, &mut scan_pos), Ok(Some(_))) {
                    break;
                }
            }

            if let Some(h) = dnl_height {
                frame.height = h;
                let final_out_h = h.div_ceil(u32::from(scale_denom)) as usize;
                emitter.set_out_height(final_out_h);
                emitter.finish(&mut output);
                let final_bytes =
                    check_output_bytes(layout.out_width, final_out_h, nc, 0, limits)?;
                output.resize(final_bytes, MID_GRAY);
            } else {
                emitter.finish(&mut output);
                let rows = emitter.rows_emitted();
                if rows == 0 {
                    return Err(Error::InvalidFormat("zero-height frame with no DNL"));
                }
                let final_bytes = layout.out_width * rows * nc;
                output.truncate(final_bytes);
                let _ = dnl_from_prescan;
                return Ok(Decoded {
                    width: layout.out_width as u32,
                    height: rows as u32,
                    components: nc as u8,
                    data: output,
                });
            }
        } else {
            emitter.finish(&mut output);
        }

        let final_out_h = frame.height.div_ceil(u32::from(scale_denom)) as usize;
        let expected_bytes = layout.out_width * final_out_h * nc;
        output.resize(expected_bytes, MID_GRAY);

        return Ok(Decoded {
            width: layout.out_width as u32,
            height: final_out_h as u32,
            components: nc as u8,
            data: output,
        });
    }

    // For multi-scan sequential (Path B) and progressive (Path C), height must be known
    // (either from SOF or from prescanning the DNL marker after scan 1).
    if frame.height == 0 {
        return Err(Error::InvalidFormat(
            "zero-height multi-scan/progressive frame missing DNL",
        ));
    }

    let layout = ImageLayout::new(&frame, scale_denom, color_mode);
    let mcu_h_full = usize::from(frame.v_max) * 8;
    let mcu_rows = (frame.height as usize).div_ceil(mcu_h_full);
    let out_h = frame.height.div_ceil(u32::from(scale_denom)) as usize;

    // ========================================================================
    // Path B: Multi-scan / non-interleaved sequential (SOF0/SOF1)
    // ========================================================================
    if !frame.progressive {
        let mut plane_bytes_total = 0usize;
        let mut plane_sizes = Vec::with_capacity(nc);
        for cl in &layout.comps {
            let ph = mcu_rows
                .checked_mul(cl.comp_mcu_h)
                .ok_or(Error::LimitExceeded("plane height overflow"))?;
            let sz = cl
                .strip_stride
                .checked_mul(ph)
                .ok_or(Error::LimitExceeded("plane size overflow"))?;
            plane_bytes_total = plane_bytes_total
                .checked_add(sz)
                .ok_or(Error::LimitExceeded("total plane size overflow"))?;
            plane_sizes.push(sz);
        }
        let strip_bytes = layout
            .strip_bytes_total()
            .ok_or(Error::LimitExceeded("strip size overflow"))?;
        let extra = plane_bytes_total
            .checked_add(strip_bytes)
            .ok_or(Error::LimitExceeded("allocation size overflow"))?;
        let out_bytes = check_output_bytes(layout.out_width, out_h, nc, extra, limits)?;

        let mut planes: Vec<Vec<u8>> = plane_sizes.into_iter().map(|sz| vec![MID_GRAY; sz]).collect();

        // Decode first scan and any subsequent scans (handling DHT/DQT/DRI between scans).
        let mut cur_scan = first_scan;
        let mut scan_count = 0usize;

        loop {
            scan_count += 1;
            limits.late()?;
            let outcome = decode_sequential_scan_into_planes(
                data,
                pos,
                &frame,
                &cur_scan,
                &dc_tables,
                &ac_tables,
                &qtables,
                restart_interval,
                &layout,
                mcu_rows,
                &mut planes,
            )?;
            pos = outcome.pos;

            if scan_count >= MAX_SCANS {
                break;
            }

            let next_scan = read_next_scan_header(
                data,
                &mut pos,
                outcome.latched_marker,
                &frame,
                &mut qtables,
                &mut dc_tables,
                &mut ac_tables,
                &mut saw_dht,
                &mut restart_interval,
            )?;
            match next_scan {
                Some(s) => cur_scan = s,
                None => break,
            }
        }

        // Stream component planes MCU-row by MCU-row through RowEmitter.
        let mut strips: Vec<Vec<u8>> = layout
            .comps
            .iter()
            .map(|cl| vec![MID_GRAY; cl.strip_stride * cl.comp_mcu_h])
            .collect();
        let mut output = Vec::with_capacity(out_bytes);
        let mut emitter = RowEmitter::new(layout.clone());

        for my in 0..mcu_rows {
            for (ci, cl) in layout.comps.iter().enumerate() {
                let rows_bytes = cl.strip_stride * cl.comp_mcu_h;
                let off = my * rows_bytes;
                strips[ci].copy_from_slice(&planes[ci][off..off + rows_bytes]);
            }
            emitter.push_mcu_row(&strips, &mut output);
        }
        emitter.finish(&mut output);
        output.resize(out_bytes, MID_GRAY);

        return Ok(Decoded {
            width: layout.out_width as u32,
            height: out_h as u32,
            components: nc as u8,
            data: output,
        });
    }

    // ========================================================================
    // Path C: Progressive DCT (SOF2)
    // ========================================================================
    let mut coeff_bytes_total = 0usize;
    let mut coeff_dims = Vec::with_capacity(nc);
    for c in &frame.components {
        let bx = layout
            .mcu_cols
            .checked_mul(usize::from(c.h_samp))
            .ok_or(Error::LimitExceeded("block grid overflow"))?;
        let by = mcu_rows
            .checked_mul(usize::from(c.v_samp))
            .ok_or(Error::LimitExceeded("block grid overflow"))?;
        let num_coeffs = bx
            .checked_mul(by)
            .and_then(|b| b.checked_mul(64))
            .ok_or(Error::LimitExceeded("coefficient buffer overflow"))?;
        let bytes = num_coeffs
            .checked_mul(2)
            .ok_or(Error::LimitExceeded("coefficient byte size overflow"))?;
        coeff_bytes_total = coeff_bytes_total
            .checked_add(bytes)
            .ok_or(Error::LimitExceeded("total coefficient size overflow"))?;
        coeff_dims.push((bx, by, num_coeffs));
    }
    let strip_bytes = layout
        .strip_bytes_total()
        .ok_or(Error::LimitExceeded("strip size overflow"))?;
    let extra = coeff_bytes_total
        .checked_add(strip_bytes)
        .ok_or(Error::LimitExceeded("allocation size overflow"))?;
    let out_bytes = check_output_bytes(layout.out_width, out_h, nc, extra, limits)?;

    let mut coeff_planes: Vec<CoeffPlane> = coeff_dims
        .into_iter()
        .map(|(blocks_x, blocks_y, num_coeffs)| CoeffPlane {
            blocks_x,
            blocks_y,
            data: vec![0i16; num_coeffs],
        })
        .collect();

    let mut cur_scan = first_scan;
    let mut scan_count = 0usize;

    loop {
        scan_count += 1;
        limits.late()?;
        let outcome = match decode_progressive_scan(
            data,
            pos,
            &frame,
            &cur_scan,
            &dc_tables,
            &ac_tables,
            restart_interval,
            layout.mcu_cols,
            mcu_rows,
            &mut coeff_planes,
        ) {
            Ok(o) => o,
            Err(e) => {
                // If earlier scans already decoded, tolerate a bad later scan and return
                // the progressive image decoded so far.
                if scan_count > 1 {
                    break;
                }
                return Err(e);
            }
        };
        pos = outcome.pos;

        if scan_count >= MAX_SCANS {
            break;
        }

        match read_next_scan_header(
            data,
            &mut pos,
            outcome.latched_marker,
            &frame,
            &mut qtables,
            &mut dc_tables,
            &mut ac_tables,
            &mut saw_dht,
            &mut restart_interval,
        ) {
            Ok(Some(s)) => cur_scan = s,
            Ok(None) => break,
            Err(_) => {
                // Earlier progressive scans already decoded; return image decoded so far.
                break;
            }
        }
    }

    // Verify all referenced quantization tables exist before final IDCT.
    let mut comp_qts = Vec::with_capacity(nc);
    for c in &frame.components {
        let qt = qtables[usize::from(c.qtable_id)]
            .as_ref()
            .ok_or(Error::InvalidFormat("undefined quantization table"))?;
        comp_qts.push(*qt);
    }

    // Dequantize + IDCT MCU-row by MCU-row directly into strip buffers -> RowEmitter -> output.
    let mut strips: Vec<Vec<u8>> = layout
        .comps
        .iter()
        .map(|cl| vec![MID_GRAY; cl.strip_stride * cl.comp_mcu_h])
        .collect();
    let mut output = Vec::with_capacity(out_bytes);
    let mut emitter = RowEmitter::new(layout.clone());
    let mut deq_coeffs = [0i16; 64];

    for my in 0..mcu_rows {
        for ci in 0..nc {
            let comp = frame.components[ci];
            let cl = layout.comps[ci];
            let qt = &comp_qts[ci];
            let plane = &coeff_planes[ci];
            let h_samp = usize::from(comp.h_samp);
            let v_samp = usize::from(comp.v_samp);
            let strip = &mut strips[ci];

            for vy in 0..v_samp {
                let by = my * v_samp + vy;
                for mx in 0..layout.mcu_cols {
                    for hx in 0..h_samp {
                        let bx = mx * h_samp + hx;
                        let qblk = plane.block(bx, by);
                        deq_coeffs[0] = i32::from(qblk[0])
                            .saturating_mul(i32::from(qt.values[0]))
                            .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                            as i16;
                        let mut dc_only = true;
                        for k in 1..64 {
                            let v = qblk[k];
                            if v != 0 {
                                deq_coeffs[k] = i32::from(v)
                                    .saturating_mul(i32::from(qt.values[k]))
                                    .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                                    as i16;
                                dc_only = false;
                            } else {
                                deq_coeffs[k] = 0;
                            }
                        }
                        let dst_x = mx * cl.comp_mcu_w + hx * cl.block_w;
                        let dst_y = vy * cl.block_h;
                        let dst_off = dst_y * cl.strip_stride + dst_x;
                        idct_block(
                            &deq_coeffs,
                            cl.block_w,
                            cl.block_h,
                            dc_only,
                            false,
                            &mut strip[dst_off..],
                            cl.strip_stride,
                        );
                    }
                }
            }
        }
        emitter.push_mcu_row(&strips, &mut output);
    }
    emitter.finish(&mut output);
    output.resize(out_bytes, MID_GRAY);

    Ok(Decoded {
        width: layout.out_width as u32,
        height: out_h as u32,
        components: nc as u8,
        data: output,
    })
}

/// Parses markers between scans (DHT, DQT, DRI, APP, COM, DNL, etc.) until the next SOS or EOI/EOF.
#[allow(clippy::too_many_arguments)]
fn read_next_scan_header(
    data: &[u8],
    pos: &mut usize,
    mut latched_marker: Option<u8>,
    frame: &FrameHeader,
    qtables: &mut [Option<QuantTable>; 4],
    dc_tables: &mut [Option<HuffmanTable>; 4],
    ac_tables: &mut [Option<HuffmanTable>; 4],
    saw_dht: &mut bool,
    restart_interval: &mut u32,
) -> Result<Option<ScanHeader>, Error> {
    loop {
        let m = match latched_marker.take() {
            Some(m) => m,
            None => match next_marker(data, pos) {
                Some(m) => m,
                None => return Ok(None),
            },
        };

        if m == M_EOI {
            return Ok(None);
        }
        if is_standalone_marker(m) {
            continue;
        }
        if is_supported_sof(m) || is_unsupported_sof(m) {
            // Unexpected second SOF -> stop scanning cleanly.
            return Ok(None);
        }

        let payload = match read_segment(data, pos) {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(None), // truncated between scans -> return decoded so far
            Err(e) => return Err(e),
        };

        if m == M_DQT {
            parse_dqt(payload, qtables)?;
        } else if m == M_DHT {
            HuffmanTable::parse_dht(payload, dc_tables, ac_tables)?;
            *saw_dht = true;
        } else if m == M_DRI {
            *restart_interval = parse_dri(payload)?;
        } else if m == M_SOS {
            if !*saw_dht {
                HuffmanTable::install_standard_tables(dc_tables, ac_tables);
            }
            let scan = parse_sos(payload, frame)?;
            return Ok(Some(scan));
        }
    }
}
