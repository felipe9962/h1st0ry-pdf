//! Entropy decoding engines for:
//! - Streaming single-scan interleaved sequential (SOF0/SOF1)
//! - Multi-scan / non-interleaved sequential (SOF0/SOF1)
//! - Progressive DCT (SOF2: DC first/refine, AC first/refine)
//!
//! All paths share DRI/RSTn tracking, resynchronization after corrupt segments,
//! and graceful partial decoding on truncation.

use crate::Error;
use crate::huffman::{BitReader, EntropyStop, HuffmanTable};
use crate::idct::idct_block;
use crate::marker::{FrameHeader, M_RST0, M_RST7, QuantTable, ScanHeader, ZIGZAG_TO_NATURAL};
use crate::upsample::{ImageLayout, RowEmitter};

const MID_GRAY: u8 = 128;

/// Outcome of resynchronizing at a restart marker.
pub(crate) enum ResyncAction {
    /// Resume decoding at MCU index `next_mcu` with predictors and `eobrun` reset.
    ContinueAt(usize),
    /// Stop decoding the current scan (EOI, next scan, DNL, or EOF).
    StopScan,
}

/// Checks for the expected restart marker immediately after finishing MCU `cur_mcu`.
/// Returns `ResyncAction::ContinueAt(next_mcu)` (normally `cur_mcu + 1`, or further if
/// an interval was skipped) or `ResyncAction::StopScan`.
pub(crate) fn check_restart_boundary(
    reader: &mut BitReader<'_>,
    restart_interval: u32,
    cur_mcu: usize,
    total_mcus: usize,
    dc_preds: &mut [i32; 4],
    eobrun: &mut u32,
) -> ResyncAction {
    let next_expected = cur_mcu + 1;
    if restart_interval == 0 || next_expected >= total_mcus {
        return ResyncAction::ContinueAt(next_expected);
    }
    let ri = restart_interval as usize;
    if !next_expected.is_multiple_of(ri) {
        return ResyncAction::ContinueAt(next_expected);
    }

    match reader.next_marker_in_stream() {
        Some(m) if (M_RST0..=M_RST7).contains(&m) => {
            dc_preds.fill(0);
            *eobrun = 0;
            let r = usize::from(m - M_RST0);
            let cur_interval = cur_mcu / ri;
            let base_next = cur_interval + 1;
            let target_mod = (r + 1) & 7;
            let delta = (target_mod + 8 - (base_next & 7)) & 7;
            let next_interval = base_next + delta;
            match next_interval.checked_mul(ri) {
                Some(next_mcu) if next_mcu < total_mcus => ResyncAction::ContinueAt(next_mcu),
                _ => ResyncAction::StopScan,
            }
        }
        Some(other) => {
            reader.put_back_marker(other);
            ResyncAction::StopScan
        }
        None => ResyncAction::StopScan,
    }
}

/// Attempts to resynchronize to the next RSTn marker after a corrupt or truncated block.
pub(crate) fn resync_after_error(
    reader: &mut BitReader<'_>,
    restart_interval: u32,
    cur_mcu: usize,
    total_mcus: usize,
    dc_preds: &mut [i32; 4],
    eobrun: &mut u32,
) -> ResyncAction {
    if restart_interval == 0 {
        return ResyncAction::StopScan;
    }
    let ri = restart_interval as usize;
    let cur_interval = cur_mcu / ri;

    match reader.next_marker_in_stream() {
        Some(m) if (M_RST0..=M_RST7).contains(&m) => {
            dc_preds.fill(0);
            *eobrun = 0;
            let r = usize::from(m - M_RST0);
            let base_next = cur_interval + 1;
            let target_mod = (r + 1) & 7;
            let delta = (target_mod + 8 - (base_next & 7)) & 7;
            let next_interval = base_next + delta;
            match next_interval.checked_mul(ri) {
                Some(next_mcu) if next_mcu < total_mcus => ResyncAction::ContinueAt(next_mcu),
                _ => ResyncAction::StopScan,
            }
        }
        Some(other) => {
            reader.put_back_marker(other);
            ResyncAction::StopScan
        }
        None => ResyncAction::StopScan,
    }
}

/// Decodes one sequential 8x8 block (DC + AC) and dequantizes into `coeffs` in natural order.
/// Returns `Ok(dc_only)`.
#[inline]
pub(crate) fn decode_sequential_block(
    reader: &mut BitReader<'_>,
    dc_table: &HuffmanTable,
    ac_table: &HuffmanTable,
    qtable: &QuantTable,
    dc_pred: &mut i32,
    coeffs: &mut [i16; 64],
) -> Result<bool, EntropyStop> {
    coeffs.fill(0);

    let diff = reader.decode_dc(dc_table, 15)?;
    *dc_pred = dc_pred.wrapping_add(diff);
    coeffs[0] = dc_pred
        .saturating_mul(i32::from(qtable.values[0]))
        .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;

    let mut k = 1usize;
    let mut dc_only = true;
    while k < 64 {
        let (tag, val) = reader.decode_ac_fast(ac_table)?;
        if tag == 0xFF {
            break;
        }
        if tag == 0xFE {
            k += 16;
            if k > 64 {
                return Err(EntropyStop::Corrupt);
            }
            continue;
        }
        k += usize::from(tag);
        if k >= 64 {
            return Err(EntropyStop::Corrupt);
        }
        let nat = usize::from(ZIGZAG_TO_NATURAL[k]);
        coeffs[nat] = val
            .saturating_mul(i32::from(qtable.zigzag[k]))
            .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        dc_only = false;
        k += 1;
    }

    Ok(dc_only)
}

/// Fills MCUs `[start_col..end_col)` of the strip buffers with mid-gray (`128`).
fn fill_strip_mcu_range(strips: &mut [Vec<u8>], layout: &ImageLayout, start_col: usize, end_col: usize) {
    if start_col >= end_col {
        return;
    }
    for (ci, cl) in layout.comps.iter().enumerate() {
        let x0 = start_col * cl.comp_mcu_w;
        let x1 = end_col * cl.comp_mcu_w;
        let strip = &mut strips[ci];
        for r in 0..cl.comp_mcu_h {
            let off = r * cl.strip_stride;
            strip[off + x0..off + x1].fill(MID_GRAY);
        }
    }
}

/// Result of a single-scan entropy pass: returns the stream position and any latched marker.
pub struct ScanOutcome {
    pub pos: usize,
    pub latched_marker: Option<u8>,
}

/// Validates and extracts per-scan-component tables for sequential decoding.
pub(crate) fn resolve_sequential_tables<'a>(
    frame: &FrameHeader,
    scan: &ScanHeader,
    dc_tables: &'a [Option<HuffmanTable>; 4],
    ac_tables: &'a [Option<HuffmanTable>; 4],
    qtables: &'a [Option<QuantTable>; 4],
) -> Result<Vec<(&'a HuffmanTable, &'a HuffmanTable, &'a QuantTable)>, Error> {
    let mut resolved = Vec::with_capacity(scan.components.len());
    for sc in &scan.components {
        let dc = dc_tables[usize::from(sc.dc_table)]
            .as_ref()
            .ok_or(Error::InvalidFormat("undefined DC Huffman table"))?;
        let ac = ac_tables[usize::from(sc.ac_table)]
            .as_ref()
            .ok_or(Error::InvalidFormat("undefined AC Huffman table"))?;
        let qt = qtables[usize::from(frame.components[sc.comp_idx].qtable_id)]
            .as_ref()
            .ok_or(Error::InvalidFormat("undefined quantization table"))?;
        resolved.push((dc, ac, qt));
    }
    Ok(resolved)
}

/// Path A: Streaming single-scan interleaved sequential decoder (SOF0/SOF1, Ns == Nf).
/// Decodes one MCU row at a time into compact strip buffers, runs IDCT, and streams
/// directly through `RowEmitter` into `output`.
#[allow(clippy::too_many_arguments)]
pub fn decode_sequential_streaming(
    data: &[u8],
    start_pos: usize,
    frame: &FrameHeader,
    scan: &ScanHeader,
    dc_tables: &[Option<HuffmanTable>; 4],
    ac_tables: &[Option<HuffmanTable>; 4],
    qtables: &[Option<QuantTable>; 4],
    restart_interval: u32,
    layout: &ImageLayout,
    max_mcu_rows: usize,
    max_output_bytes: usize,
    emitter: &mut RowEmitter,
    output: &mut Vec<u8>,
) -> Result<ScanOutcome, Error> {
    let tables = resolve_sequential_tables(frame, scan, dc_tables, ac_tables, qtables)?;
    let precision_12 = frame.precision == 12;
    let is_dnl = frame.height == 0;
    let mcu_cols = layout.mcu_cols;
    let total_mcus = max_mcu_rows.saturating_mul(mcu_cols);
    let non_interleaved_single = scan.components.len() == 1;

    // Allocate compact per-component MCU-row strips.
    let mut strips: Vec<Vec<u8>> = layout
        .comps
        .iter()
        .map(|cl| vec![MID_GRAY; cl.strip_stride * cl.comp_mcu_h])
        .collect();

    let mut reader = BitReader::new(data, start_pos);
    let mut dc_preds = [0i32; 4];
    let mut eobrun = 0u32;
    let mut coeffs = [0i16; 64];

    let mut cur_mcu = 0usize;
    let mut cur_row = 0usize;

    // For single-component grayscale with h_samp > 1 or v_samp > 1, remember T.81 A.1.1:
    // Ns == 1 is non-interleaved (1 block per MCU), so we handle that specially below.
    if non_interleaved_single {
        let comp = frame.components[0];
        let cl = layout.comps[0];
        let blocks_x = (frame.width as usize).div_ceil(8);
        let max_blocks_y = if is_dnl {
            max_mcu_rows.saturating_mul(usize::from(comp.v_samp))
        } else {
            (frame.height as usize).div_ceil(8)
        };
        let total_blocks = max_blocks_y.saturating_mul(blocks_x);
        let (dc_t, ac_t, qt) = tables[0];

        // One block row is `cl.block_h` pixels high (usually 8, or reduced by scale_denom).
        // We group `comp.v_samp` block rows into each MCU row strip so `RowEmitter` works identically.
        let v_samp = usize::from(comp.v_samp);
        let mut block_idx = 0usize;
        let mut strip_has_data = false;

        'gray_loop: while block_idx < total_blocks {
            let by = block_idx / blocks_x;
            let bx = block_idx % blocks_x;

            if is_dnl && bx == 0 && reader.marker().is_some() {
                break;
            }

            // Ensure strip starts clean for a new MCU row when jumping across rows
            let target_mcu_row = by / v_samp;
            while cur_row < target_mcu_row {
                if is_dnl {
                    let row_bytes = layout.out_width * layout.num_components;
                    let needed = (emitter.rows_emitted() + layout.mcu_out_h)
                        .saturating_mul(row_bytes);
                    if needed > max_output_bytes {
                        return Err(Error::LimitExceeded("output allocation exceeds limit"));
                    }
                }
                emitter.push_mcu_row(&strips, output);
                cur_row += 1;
                strips[0].fill(MID_GRAY);
                strip_has_data = false;
            }
            let strip_row_blocks = by % v_samp;

            match decode_sequential_block(&mut reader, dc_t, ac_t, qt, &mut dc_preds[0], &mut coeffs)
            {
                Ok(dc_only) => {
                    let dst_x = bx * cl.block_w;
                    let dst_y = strip_row_blocks * cl.block_h;
                    let dst_off = dst_y * cl.strip_stride + dst_x;
                    idct_block(
                        &coeffs,
                        cl.block_w,
                        cl.block_h,
                        dc_only,
                        precision_12,
                        &mut strips[0][dst_off..],
                        cl.strip_stride,
                    );
                    strip_has_data = true;

                    match check_restart_boundary(
                        &mut reader,
                        restart_interval,
                        block_idx,
                        total_blocks,
                        &mut dc_preds,
                        &mut eobrun,
                    ) {
                        ResyncAction::ContinueAt(next) => {
                            if next > block_idx + 1 {
                                // Fill skipped blocks in current MCU row
                                let skip_end = next.min((cur_row + 1) * v_samp * blocks_x);
                                for sb in (block_idx + 1)..skip_end {
                                    let sby = (sb / blocks_x) % v_samp;
                                    let sbx = sb % blocks_x;
                                    for r in 0..cl.block_h {
                                        let off = (sby * cl.block_h + r) * cl.strip_stride
                                            + sbx * cl.block_w;
                                        strips[0][off..off + cl.block_w].fill(MID_GRAY);
                                    }
                                }
                            }
                            block_idx = next;
                        }
                        ResyncAction::StopScan => {
                            break 'gray_loop;
                        }
                    }
                }
                Err(_) => {
                    // Fill current failed block with mid-gray
                    for r in 0..cl.block_h {
                        let off = (strip_row_blocks * cl.block_h + r) * cl.strip_stride
                            + bx * cl.block_w;
                        strips[0][off..off + cl.block_w].fill(MID_GRAY);
                    }
                    match resync_after_error(
                        &mut reader,
                        restart_interval,
                        block_idx,
                        total_blocks,
                        &mut dc_preds,
                        &mut eobrun,
                    ) {
                        ResyncAction::ContinueAt(next) => {
                            let skip_end = next.min((cur_row + 1) * v_samp * blocks_x);
                            for sb in (block_idx + 1)..skip_end {
                                let sby = (sb / blocks_x) % v_samp;
                                let sbx = sb % blocks_x;
                                for r in 0..cl.block_h {
                                    let off = (sby * cl.block_h + r) * cl.strip_stride
                                        + sbx * cl.block_w;
                                    strips[0][off..off + cl.block_w].fill(MID_GRAY);
                                }
                            }
                            block_idx = next;
                        }
                        ResyncAction::StopScan => break 'gray_loop,
                    }
                }
            }
        }

        // Flush final active strip if it had data (or fill remaining rows if height known).
        if strip_has_data {
            if is_dnl {
                let row_bytes = layout.out_width * layout.num_components;
                let needed = (emitter.rows_emitted() + layout.mcu_out_h).saturating_mul(row_bytes);
                if needed <= max_output_bytes {
                    emitter.push_mcu_row(&strips, output);
                    cur_row += 1;
                }
            } else {
                emitter.push_mcu_row(&strips, output);
                cur_row += 1;
            }
        }
        if !is_dnl {
            strips[0].fill(MID_GRAY);
            while cur_row < max_mcu_rows {
                emitter.push_mcu_row(&strips, output);
                cur_row += 1;
            }
        }

        return Ok(ScanOutcome {
            pos: reader.pos(),
            latched_marker: reader.marker(),
        });
    }

    // Interleaved multi-component streaming (Ns == Nf > 1).
    let mut row_started = false;
    let mut row_last_written_col = 0usize;

    'interleaved: while cur_mcu < total_mcus {
        let target_row = cur_mcu / mcu_cols;
        let col = cur_mcu % mcu_cols;

        if is_dnl && col == 0 && reader.marker().is_some() {
            break;
        }

        // Flush previous completed or partially-decoded MCU rows if we advanced rows.
        while cur_row < target_row {
            if row_started && row_last_written_col < mcu_cols {
                fill_strip_mcu_range(&mut strips, layout, row_last_written_col, mcu_cols);
            } else if !row_started {
                fill_strip_mcu_range(&mut strips, layout, 0, mcu_cols);
            }
            if is_dnl {
                let row_bytes = layout.out_width * layout.num_components;
                let needed = (emitter.rows_emitted() + layout.mcu_out_h).saturating_mul(row_bytes);
                if needed > max_output_bytes {
                    return Err(Error::LimitExceeded("output allocation exceeds limit"));
                }
            }
            emitter.push_mcu_row(&strips, output);
            cur_row += 1;
            row_started = false;
            row_last_written_col = 0;
        }

        if col > row_last_written_col {
            fill_strip_mcu_range(&mut strips, layout, row_last_written_col, col);
        }

        // Decode all blocks of this MCU across all scan components.
        let mut mcu_err = false;
        for (sci, sc) in scan.components.iter().enumerate() {
            let ci = sc.comp_idx;
            let comp = frame.components[ci];
            let cl = layout.comps[ci];
            let (dc_t, ac_t, qt) = tables[sci];
            let h_samp = usize::from(comp.h_samp);
            let v_samp = usize::from(comp.v_samp);
            let mcu_x_base = col * cl.comp_mcu_w;

            for vy in 0..v_samp {
                for hx in 0..h_samp {
                    match decode_sequential_block(
                        &mut reader,
                        dc_t,
                        ac_t,
                        qt,
                        &mut dc_preds[sci],
                        &mut coeffs,
                    ) {
                        Ok(dc_only) => {
                            let dst_x = mcu_x_base + hx * cl.block_w;
                            let dst_y = vy * cl.block_h;
                            let dst_off = dst_y * cl.strip_stride + dst_x;
                            idct_block(
                                &coeffs,
                                cl.block_w,
                                cl.block_h,
                                dc_only,
                                precision_12,
                                &mut strips[ci][dst_off..],
                                cl.strip_stride,
                            );
                        }
                        Err(_) => {
                            mcu_err = true;
                            break;
                        }
                    }
                }
                if mcu_err {
                    break;
                }
            }
            if mcu_err {
                break;
            }
        }

        if mcu_err {
            fill_strip_mcu_range(&mut strips, layout, col, col + 1);
            row_last_written_col = col + 1;
            if col > 0 {
                row_started = true;
            }
            match resync_after_error(
                &mut reader,
                restart_interval,
                cur_mcu,
                total_mcus,
                &mut dc_preds,
                &mut eobrun,
            ) {
                ResyncAction::ContinueAt(next) => {
                    cur_mcu = next;
                    continue 'interleaved;
                }
                ResyncAction::StopScan => break 'interleaved,
            }
        }

        row_started = true;
        row_last_written_col = col + 1;

        match check_restart_boundary(
            &mut reader,
            restart_interval,
            cur_mcu,
            total_mcus,
            &mut dc_preds,
            &mut eobrun,
        ) {
            ResyncAction::ContinueAt(next) => {
                cur_mcu = next;
            }
            ResyncAction::StopScan => {
                break 'interleaved;
            }
        }
    }

    // Flush the active row if any MCUs were decoded in it.
    if row_started {
        if row_last_written_col < mcu_cols {
            fill_strip_mcu_range(&mut strips, layout, row_last_written_col, mcu_cols);
        }
        if is_dnl {
            let row_bytes = layout.out_width * layout.num_components;
            let needed = (emitter.rows_emitted() + layout.mcu_out_h).saturating_mul(row_bytes);
            if needed <= max_output_bytes {
                emitter.push_mcu_row(&strips, output);
                cur_row += 1;
            }
        } else {
            emitter.push_mcu_row(&strips, output);
            cur_row += 1;
        }
    }

    // For known-height images that truncated early, fill remaining MCU rows with mid-gray.
    if !is_dnl && cur_row < max_mcu_rows {
        fill_strip_mcu_range(&mut strips, layout, 0, mcu_cols);
        while cur_row < max_mcu_rows {
            emitter.push_mcu_row(&strips, output);
            cur_row += 1;
        }
    }

    Ok(ScanOutcome {
        pos: reader.pos(),
        latched_marker: reader.marker(),
    })
}

/// Path B: Decodes one sequential scan (interleaved or non-interleaved) into per-component
/// full spatial planes `planes[ci]` (each sized `strip_stride * (mcu_rows * comp_mcu_h)`).
#[allow(clippy::too_many_arguments)]
pub fn decode_sequential_scan_into_planes(
    data: &[u8],
    start_pos: usize,
    frame: &FrameHeader,
    scan: &ScanHeader,
    dc_tables: &[Option<HuffmanTable>; 4],
    ac_tables: &[Option<HuffmanTable>; 4],
    qtables: &[Option<QuantTable>; 4],
    restart_interval: u32,
    layout: &ImageLayout,
    mcu_rows: usize,
    planes: &mut [Vec<u8>],
) -> Result<ScanOutcome, Error> {
    let tables = resolve_sequential_tables(frame, scan, dc_tables, ac_tables, qtables)?;
    let precision_12 = frame.precision == 12;
    let mut reader = BitReader::new(data, start_pos);
    let mut dc_preds = [0i32; 4];
    let mut eobrun = 0u32;
    let mut coeffs = [0i16; 64];

    if scan.components.len() == 1 {
        // Non-interleaved scan (ITU-T T.81 A.1.1): 1 block per MCU,
        // dimensions = ceil(ceil(X * H_i / H_max) / 8) x ceil(ceil(Y * V_i / V_max) / 8).
        let sc = scan.components[0];
        let ci = sc.comp_idx;
        let comp = frame.components[ci];
        let cl = layout.comps[ci];
        let (dc_t, ac_t, qt) = tables[0];

        let comp_px_w = (u64::from(frame.width) * u64::from(comp.h_samp))
            .div_ceil(u64::from(frame.h_max)) as usize;
        let comp_px_h = (u64::from(frame.height) * u64::from(comp.v_samp))
            .div_ceil(u64::from(frame.v_max)) as usize;
        let scan_bx = comp_px_w.div_ceil(8).max(1);
        let scan_by = comp_px_h.div_ceil(8).max(1);
        let total_blocks = scan_bx.saturating_mul(scan_by);

        let plane = &mut planes[ci];
        let mut block_idx = 0usize;

        while block_idx < total_blocks {
            let by = block_idx / scan_bx;
            let bx = block_idx % scan_bx;

            match decode_sequential_block(&mut reader, dc_t, ac_t, qt, &mut dc_preds[0], &mut coeffs)
            {
                Ok(dc_only) => {
                    let dst_x = bx * cl.block_w;
                    let dst_y = by * cl.block_h;
                    let dst_off = dst_y * cl.strip_stride + dst_x;
                    if dst_off + (cl.block_h - 1) * cl.strip_stride + cl.block_w <= plane.len() {
                        idct_block(
                            &coeffs,
                            cl.block_w,
                            cl.block_h,
                            dc_only,
                            precision_12,
                            &mut plane[dst_off..],
                            cl.strip_stride,
                        );
                    }
                    match check_restart_boundary(
                        &mut reader,
                        restart_interval,
                        block_idx,
                        total_blocks,
                        &mut dc_preds,
                        &mut eobrun,
                    ) {
                        ResyncAction::ContinueAt(next) => block_idx = next,
                        ResyncAction::StopScan => break,
                    }
                }
                Err(_) => {
                    match resync_after_error(
                        &mut reader,
                        restart_interval,
                        block_idx,
                        total_blocks,
                        &mut dc_preds,
                        &mut eobrun,
                    ) {
                        ResyncAction::ContinueAt(next) => block_idx = next,
                        ResyncAction::StopScan => break,
                    }
                }
            }
        }

        return Ok(ScanOutcome {
            pos: reader.pos(),
            latched_marker: reader.marker(),
        });
    }

    // Interleaved scan (Ns > 1)
    let mcu_cols = layout.mcu_cols;
    let total_mcus = mcu_rows.saturating_mul(mcu_cols);
    let mut cur_mcu = 0usize;

    while cur_mcu < total_mcus {
        let mcu_y = cur_mcu / mcu_cols;
        let mcu_x = cur_mcu % mcu_cols;
        let mut mcu_err = false;

        for (sci, sc) in scan.components.iter().enumerate() {
            let ci = sc.comp_idx;
            let comp = frame.components[ci];
            let cl = layout.comps[ci];
            let (dc_t, ac_t, qt) = tables[sci];
            let h_samp = usize::from(comp.h_samp);
            let v_samp = usize::from(comp.v_samp);
            let plane = &mut planes[ci];

            for vy in 0..v_samp {
                for hx in 0..h_samp {
                    match decode_sequential_block(
                        &mut reader,
                        dc_t,
                        ac_t,
                        qt,
                        &mut dc_preds[sci],
                        &mut coeffs,
                    ) {
                        Ok(dc_only) => {
                            let dst_x = mcu_x * cl.comp_mcu_w + hx * cl.block_w;
                            let dst_y = mcu_y * cl.comp_mcu_h + vy * cl.block_h;
                            let dst_off = dst_y * cl.strip_stride + dst_x;
                            if dst_off + (cl.block_h - 1) * cl.strip_stride + cl.block_w
                                <= plane.len()
                            {
                                idct_block(
                                    &coeffs,
                                    cl.block_w,
                                    cl.block_h,
                                    dc_only,
                                    precision_12,
                                    &mut plane[dst_off..],
                                    cl.strip_stride,
                                );
                            }
                        }
                        Err(_) => {
                            mcu_err = true;
                            break;
                        }
                    }
                }
                if mcu_err {
                    break;
                }
            }
            if mcu_err {
                break;
            }
        }

        if mcu_err {
            match resync_after_error(
                &mut reader,
                restart_interval,
                cur_mcu,
                total_mcus,
                &mut dc_preds,
                &mut eobrun,
            ) {
                ResyncAction::ContinueAt(next) => cur_mcu = next,
                ResyncAction::StopScan => break,
            }
        } else {
            match check_restart_boundary(
                &mut reader,
                restart_interval,
                cur_mcu,
                total_mcus,
                &mut dc_preds,
                &mut eobrun,
            ) {
                ResyncAction::ContinueAt(next) => cur_mcu = next,
                ResyncAction::StopScan => break,
            }
        }
    }

    Ok(ScanOutcome {
        pos: reader.pos(),
        latched_marker: reader.marker(),
    })
}

// ============================================================================
// Path C: Progressive DCT (SOF2) scan decoding into quantized coefficient planes
// ============================================================================

/// Quantized DCT coefficient buffer for one component across the entire frame.
pub struct CoeffPlane {
    /// Block grid width (`mcu_cols * h_samp`).
    pub blocks_x: usize,
    /// Block grid height (`mcu_rows * v_samp`).
    pub blocks_y: usize,
    /// Natural-order quantized DCT coefficients (`blocks_x * blocks_y * 64`).
    pub data: Vec<i16>,
}

impl CoeffPlane {
    #[inline]
    pub fn block_mut(&mut self, bx: usize, by: usize) -> Option<&mut [i16]> {
        if bx >= self.blocks_x || by >= self.blocks_y {
            return None;
        }
        let off = (by * self.blocks_x + bx) * 64;
        Some(&mut self.data[off..off + 64])
    }

    #[inline]
    pub fn block(&self, bx: usize, by: usize) -> &[i16] {
        let off = (by * self.blocks_x + bx) * 64;
        &self.data[off..off + 64]
    }
}

#[inline]
fn decode_prog_ac_first_block(
    reader: &mut BitReader<'_>,
    ac_table: &HuffmanTable,
    ss: usize,
    se: usize,
    al: u8,
    eobrun: &mut u32,
    block: &mut [i16],
) -> Result<(), EntropyStop> {
    if *eobrun > 0 {
        *eobrun -= 1;
        return Ok(());
    }
    let scale = 1i32 << al;
    let mut k = ss;
    while k <= se {
        let sym = reader.decode_huffman(ac_table)?;
        let r = usize::from(sym >> 4);
        let s = u32::from(sym & 0x0F);
        if s == 0 {
            if r == 15 {
                k += 16;
                if k > se + 1 {
                    return Err(EntropyStop::Corrupt);
                }
            } else {
                let extra = reader.read_bits(r as u32)?;
                *eobrun = (1u32 << r) + extra - 1;
                break;
            }
        } else {
            k += r;
            if k > se {
                return Err(EntropyStop::Corrupt);
            }
            let val = reader.receive_extend(s)?;
            let nat = usize::from(ZIGZAG_TO_NATURAL[k]);
            block[nat] = val
                .saturating_mul(scale)
                .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            k += 1;
        }
    }
    Ok(())
}

#[inline]
fn decode_prog_ac_refine_block(
    reader: &mut BitReader<'_>,
    ac_table: &HuffmanTable,
    ss: usize,
    se: usize,
    al: u8,
    eobrun: &mut u32,
    block: &mut [i16],
) -> Result<(), EntropyStop> {
    let p1 = 1i16 << al;
    let m1 = -p1;
    let p1_mask = p1 as u16;
    let mut k = ss;

    if *eobrun == 0 {
        while k <= se {
            let sym = reader.decode_huffman(ac_table)?;
            let mut r = usize::from(sym >> 4);
            let s = sym & 0x0F;

            let new_val: i16 = if s == 1 {
                if reader.read_bit()? != 0 { p1 } else { m1 }
            } else if s == 0 {
                if r != 15 {
                    let extra = reader.read_bits(r as u32)?;
                    *eobrun = (1u32 << r) + extra;
                    break;
                } else {
                    0
                }
            } else {
                return Err(EntropyStop::Corrupt);
            };

            let mut placed = false;
            while k <= se {
                let c = &mut block[usize::from(ZIGZAG_TO_NATURAL[k])];
                if *c != 0 {
                    if reader.read_bit()? != 0 && (c.unsigned_abs() & p1_mask) == 0 {
                        *c = if *c > 0 {
                            c.saturating_add(p1)
                        } else {
                            c.saturating_add(m1)
                        };
                    }
                } else {
                    if r == 0 {
                        *c = new_val;
                        placed = true;
                        k += 1;
                        break;
                    }
                    r -= 1;
                }
                k += 1;
            }
            if !placed {
                return Err(EntropyStop::Corrupt);
            }
        }
    }

    if *eobrun > 0 {
        while k <= se {
            let c = &mut block[usize::from(ZIGZAG_TO_NATURAL[k])];
            if *c != 0 && reader.read_bit()? != 0 && (c.unsigned_abs() & p1_mask) == 0 {
                *c = if *c > 0 {
                    c.saturating_add(p1)
                } else {
                    c.saturating_add(m1)
                };
            }
            k += 1;
        }
        *eobrun -= 1;
    }

    Ok(())
}

/// Decodes one progressive scan (DC first, DC refine, AC first, or AC refine) into `planes`.
#[allow(clippy::too_many_arguments)]
pub fn decode_progressive_scan(
    data: &[u8],
    start_pos: usize,
    frame: &FrameHeader,
    scan: &ScanHeader,
    dc_tables: &[Option<HuffmanTable>; 4],
    ac_tables: &[Option<HuffmanTable>; 4],
    restart_interval: u32,
    mcu_cols: usize,
    mcu_rows: usize,
    planes: &mut [CoeffPlane],
) -> Result<ScanOutcome, Error> {
    let mut reader = BitReader::new(data, start_pos);
    let mut dc_preds = [0i32; 4];
    let mut eobrun = 0u32;

    if scan.ss == 0 {
        // DC scan (first or refine; interleaved or non-interleaved)
        let is_first = scan.ah == 0;
        let al = scan.al;

        let mut dc_t_refs: Vec<Option<&HuffmanTable>> = Vec::with_capacity(scan.components.len());
        if is_first {
            for sc in &scan.components {
                let t = dc_tables[usize::from(sc.dc_table)]
                    .as_ref()
                    .ok_or(Error::InvalidFormat("undefined DC Huffman table"))?;
                dc_t_refs.push(Some(t));
            }
        }

        if scan.components.len() == 1 {
            let sc = scan.components[0];
            let ci = sc.comp_idx;
            let comp = frame.components[ci];
            let comp_px_w = (u64::from(frame.width) * u64::from(comp.h_samp))
                .div_ceil(u64::from(frame.h_max)) as usize;
            let comp_px_h = (u64::from(frame.height) * u64::from(comp.v_samp))
                .div_ceil(u64::from(frame.v_max)) as usize;
            let scan_bx = comp_px_w.div_ceil(8).max(1);
            let scan_by = comp_px_h.div_ceil(8).max(1);
            let total_blocks = scan_bx.saturating_mul(scan_by);
            let scale = 1i32 << al;
            let p1 = 1i16 << al;

            let plane = &mut planes[ci];
            let mut block_idx = 0usize;

            while block_idx < total_blocks {
                let by = block_idx / scan_bx;
                let bx = block_idx % scan_bx;
                let res = if is_first {
                    let t = dc_t_refs[0].unwrap();
                    reader.decode_dc(t, 15).map(|diff| {
                        dc_preds[0] = dc_preds[0].wrapping_add(diff);
                        if let Some(blk) = plane.block_mut(bx, by) {
                            blk[0] = dc_preds[0]
                                .saturating_mul(scale)
                                .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                                as i16;
                        }
                    })
                } else {
                    reader.read_bit().map(|bit| {
                        if bit != 0
                            && let Some(blk) = plane.block_mut(bx, by)
                        {
                            blk[0] |= p1;
                        }
                    })
                };

                match res {
                    Ok(()) => {
                        match check_restart_boundary(
                            &mut reader,
                            restart_interval,
                            block_idx,
                            total_blocks,
                            &mut dc_preds,
                            &mut eobrun,
                        ) {
                            ResyncAction::ContinueAt(next) => block_idx = next,
                            ResyncAction::StopScan => break,
                        }
                    }
                    Err(_) => {
                        match resync_after_error(
                            &mut reader,
                            restart_interval,
                            block_idx,
                            total_blocks,
                            &mut dc_preds,
                            &mut eobrun,
                        ) {
                            ResyncAction::ContinueAt(next) => block_idx = next,
                            ResyncAction::StopScan => break,
                        }
                    }
                }
            }
        } else {
            // Interleaved DC scan
            let total_mcus = mcu_rows.saturating_mul(mcu_cols);
            let scale = 1i32 << al;
            let p1 = 1i16 << al;
            let mut cur_mcu = 0usize;

            while cur_mcu < total_mcus {
                let mcu_y = cur_mcu / mcu_cols;
                let mcu_x = cur_mcu % mcu_cols;
                let mut mcu_err = false;

                for (sci, sc) in scan.components.iter().enumerate() {
                    let ci = sc.comp_idx;
                    let comp = frame.components[ci];
                    let h_samp = usize::from(comp.h_samp);
                    let v_samp = usize::from(comp.v_samp);
                    let plane = &mut planes[ci];

                    for vy in 0..v_samp {
                        for hx in 0..h_samp {
                            let bx = mcu_x * h_samp + hx;
                            let by = mcu_y * v_samp + vy;
                            let res = if is_first {
                                let t = dc_t_refs[sci].unwrap();
                                reader.decode_dc(t, 15).map(|diff| {
                                    dc_preds[sci] = dc_preds[sci].wrapping_add(diff);
                                    if let Some(blk) = plane.block_mut(bx, by) {
                                        blk[0] = dc_preds[sci]
                                            .saturating_mul(scale)
                                            .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                                            as i16;
                                    }
                                })
                            } else {
                                reader.read_bit().map(|bit| {
                                    if bit != 0
                                        && let Some(blk) = plane.block_mut(bx, by)
                                    {
                                        blk[0] |= p1;
                                    }
                                })
                            };
                            if res.is_err() {
                                mcu_err = true;
                                break;
                            }
                        }
                        if mcu_err {
                            break;
                        }
                    }
                    if mcu_err {
                        break;
                    }
                }

                if mcu_err {
                    match resync_after_error(
                        &mut reader,
                        restart_interval,
                        cur_mcu,
                        total_mcus,
                        &mut dc_preds,
                        &mut eobrun,
                    ) {
                        ResyncAction::ContinueAt(next) => cur_mcu = next,
                        ResyncAction::StopScan => break,
                    }
                } else {
                    match check_restart_boundary(
                        &mut reader,
                        restart_interval,
                        cur_mcu,
                        total_mcus,
                        &mut dc_preds,
                        &mut eobrun,
                    ) {
                        ResyncAction::ContinueAt(next) => cur_mcu = next,
                        ResyncAction::StopScan => break,
                    }
                }
            }
        }
    } else {
        // AC scan (always non-interleaved, Ns == 1)
        let sc = scan.components[0];
        let ci = sc.comp_idx;
        let comp = frame.components[ci];
        let ac_t = ac_tables[usize::from(sc.ac_table)]
            .as_ref()
            .ok_or(Error::InvalidFormat("undefined AC Huffman table"))?;

        let comp_px_w = (u64::from(frame.width) * u64::from(comp.h_samp))
            .div_ceil(u64::from(frame.h_max)) as usize;
        let comp_px_h = (u64::from(frame.height) * u64::from(comp.v_samp))
            .div_ceil(u64::from(frame.v_max)) as usize;
        let scan_bx = comp_px_w.div_ceil(8).max(1);
        let scan_by = comp_px_h.div_ceil(8).max(1);
        let total_blocks = scan_bx.saturating_mul(scan_by);

        let ss = usize::from(scan.ss);
        let se = usize::from(scan.se);
        let al = scan.al;
        let is_first = scan.ah == 0;
        let plane = &mut planes[ci];
        let mut block_idx = 0usize;

        while block_idx < total_blocks {
            let by = block_idx / scan_bx;
            let bx = block_idx % scan_bx;
            let res = if let Some(blk) = plane.block_mut(bx, by) {
                if is_first {
                    decode_prog_ac_first_block(&mut reader, ac_t, ss, se, al, &mut eobrun, blk)
                } else {
                    decode_prog_ac_refine_block(&mut reader, ac_t, ss, se, al, &mut eobrun, blk)
                }
            } else {
                break;
            };

            match res {
                Ok(()) => {
                    match check_restart_boundary(
                        &mut reader,
                        restart_interval,
                        block_idx,
                        total_blocks,
                        &mut dc_preds,
                        &mut eobrun,
                    ) {
                        ResyncAction::ContinueAt(next) => block_idx = next,
                        ResyncAction::StopScan => break,
                    }
                }
                Err(_) => {
                    match resync_after_error(
                        &mut reader,
                        restart_interval,
                        block_idx,
                        total_blocks,
                        &mut dc_preds,
                        &mut eobrun,
                    ) {
                        ResyncAction::ContinueAt(next) => block_idx = next,
                        ResyncAction::StopScan => break,
                    }
                }
            }
        }
    }

    Ok(ScanOutcome {
        pos: reader.pos(),
        latched_marker: reader.marker(),
    })
}
