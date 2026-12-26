//! The single-scan sequential decoder with what comes after the entropy decoding shared out among
//! threads.
//!
//! The coefficients of a scan can only be read one after another. What is made of them cannot be
//! told from one MCU row to the next but for the two rows of pixels at each seam, so the
//! coefficients of some MCU rows are read and kept, and then every row of them is turned into
//! samples, and the samples into pixels, by whichever thread takes it. The pixels are those of
//! [`crate::entropy::decode_sequential_streaming`], byte for byte, whatever the scan holds.

use std::sync::Mutex;

use crate::Error;
use crate::entropy::{
    ResyncAction, ScanOutcome, check_restart_boundary, decode_sequential_block,
    resolve_sequential_tables, resync_after_error,
};
use crate::huffman::{BitReader, HuffmanTable};
use crate::idct::idct_block;
use crate::marker::{FrameHeader, QuantTable, ScanHeader};
use crate::upsample::{ImageLayout, RowEmitter, Slab};

const MID_GRAY: u8 = 128;

/// Something that calls a function with every number below another, on as many threads as it likes,
/// and returns when all of them are done.
pub type Each<'a> = &'a (dyn Fn(usize, &(dyn Fn(usize) + Sync)) + 'a);

/// Bytes of coefficients kept at a time, when that is more MCU rows than there are threads.
const KEPT: usize = 4 << 20;

/// Blocks below which a scan is not worth sharing out.
const WORTH: usize = 1 << 11;

/// How the scan is cut into MCU rows of units: a unit is an MCU, or a block of a lone component.
pub struct Plan {
    /// Units across a line of them, and lines of them in an MCU row.
    across: usize,
    lines: usize,
    /// Of each block of a unit: its component, and where it lies from the corner of the unit.
    spots: Vec<(usize, usize, usize)>,
    /// For each component, how far apart units lie across and down.
    step: Vec<(usize, usize)>,
    /// Bytes of the strip of each component for one MCU row.
    lens: Vec<usize>,
    /// MCU rows kept at a time.
    room: usize,
}

impl Plan {
    /// The plan for a scan with every component of the frame in it, or `None` when it is too little
    /// to share out among `width` threads. With `forced`, that many MCU rows are kept at a time
    /// whatever there is: the tests ask for it.
    pub fn new(frame: &FrameHeader, scan: &ScanHeader, layout: &ImageLayout, mcu_rows: usize, width: usize, forced: Option<usize>) -> Option<Plan> {
        let lens: Vec<usize> = layout.comps.iter().map(|c| c.strip_stride * c.comp_mcu_h).collect();
        if mcu_rows == 0 || lens.contains(&0) {
            return None;
        }
        let (across, lines, spots, step);
        if scan.components.len() == 1 {
            // A lone component is not interleaved: its blocks come row by row of blocks.
            let (comp, cl) = (frame.components[0], layout.comps[0]);
            across = (frame.width as usize).div_ceil(8);
            lines = usize::from(comp.v_samp);
            spots = vec![(0, 0, 0)];
            step = vec![(cl.block_w, cl.block_h)];
        } else {
            across = layout.mcu_cols;
            lines = 1;
            let mut all = Vec::new();
            for sc in &scan.components {
                let (comp, cl) = (frame.components[sc.comp_idx], layout.comps[sc.comp_idx]);
                for vy in 0..usize::from(comp.v_samp) {
                    for hx in 0..usize::from(comp.h_samp) {
                        all.push((sc.comp_idx, hx * cl.block_w, vy * cl.block_h));
                    }
                }
            }
            spots = all;
            step = layout.comps.iter().map(|c| (c.comp_mcu_w, 0)).collect();
        }
        let row = across.checked_mul(lines)?.checked_mul(spots.len())?;
        if row == 0 {
            return None;
        }
        let room = match forced {
            Some(room) => room.max(1),
            None if width < 2 || row.checked_mul(mcu_rows)? < WORTH => return None,
            None => (KEPT / row.checked_mul(128)?).max(width),
        };
        Some(Plan { across, lines, spots, step, lens, room: room.min(mcu_rows) })
    }

    fn units(&self) -> usize {
        self.across * self.lines
    }

    /// Bytes held while decoding, besides the pixels.
    pub fn bytes(&self) -> Option<usize> {
        let blocks = self.room.checked_mul(self.units())?.checked_mul(self.spots.len())?;
        let strips = self.lens.iter().try_fold(0usize, |a, &l| a.checked_add(l))?.checked_mul(self.room + 2)?;
        blocks.checked_mul(130)?.checked_add(strips)
    }
}

/// What a mutex holds, taken out of it.
fn take<T>(m: &Mutex<Option<T>>) -> Option<T> {
    m.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// The MCU rows whose coefficients are being kept, and what has been made of the ones before.
struct Sheet<'a> {
    plan: &'a Plan,
    layout: &'a ImageLayout,
    each: Each<'a>,
    precision_12: bool,
    /// The coefficients of each block, whether only the first of them is anything, and for each unit
    /// whether it was decoded: one that was not is grey.
    coefs: Vec<[i16; 64]>,
    flat: Vec<bool>,
    done: Vec<bool>,
    /// MCU rows that are whole, of the ones kept.
    rows: usize,
    /// The strips of samples: for each component, the last two MCU rows of the time before and then
    /// those of this time.
    planes: Vec<Vec<u8>>,
    /// MCU rows made into pixels so far, and all there are.
    base: usize,
    all: usize,
    /// The pixels still to be written, the rows there are of them in all, and the bytes of one.
    rest: &'a mut [u8],
    out_h: usize,
    row_bytes: usize,
}

impl<'a> Sheet<'a> {
    fn new(plan: &'a Plan, layout: &'a ImageLayout, each: Each<'a>, precision_12: bool, all: usize, out: &'a mut [u8]) -> Sheet<'a> {
        let units = plan.room * plan.units();
        let row_bytes = layout.out_width * layout.num_components;
        Sheet {
            plan,
            layout,
            each,
            precision_12,
            coefs: vec![[0i16; 64]; units * plan.spots.len()],
            flat: vec![false; units * plan.spots.len()],
            done: vec![false; units],
            rows: 0,
            planes: plan.lens.iter().map(|&l| vec![MID_GRAY; l * (plan.room + 2)]).collect(),
            base: 0,
            all,
            out_h: if row_bytes == 0 { 0 } else { out.len() / row_bytes },
            rest: out,
            row_bytes,
        }
    }

    /// Block `k` of unit `unit` of the MCU row being read.
    #[inline]
    fn block(&mut self, unit: usize, k: usize) -> &mut [i16; 64] {
        &mut self.coefs[(self.rows * self.plan.units() + unit) * self.plan.spots.len() + k]
    }

    #[inline]
    fn set_flat(&mut self, unit: usize, k: usize, flat: bool) {
        self.flat[(self.rows * self.plan.units() + unit) * self.plan.spots.len() + k] = flat;
    }

    /// Units `a..b` of the MCU row being read are decoded, or are grey.
    #[inline]
    fn mark(&mut self, a: usize, b: usize, decoded: bool) {
        let first = self.rows * self.plan.units();
        self.done[first + a..first + b].fill(decoded);
    }

    /// The MCU row being read is whole.
    fn push(&mut self) {
        self.rows += 1;
        if self.rows == self.plan.room {
            self.press();
        }
    }

    /// Makes the MCU rows kept into pixels.
    fn press(&mut self) {
        let n = self.rows;
        if n == 0 {
            return;
        }
        let (plan, layout, each, precision_12) = (self.plan, self.layout, self.each, self.precision_12);
        let (units, per_unit) = (plan.units(), plan.spots.len());
        let (coefs, flat, done) = (&self.coefs, &self.flat, &self.done);

        // Samples: the strips of each MCU row go to whoever takes the row.
        let mut strips: Vec<Vec<&mut [u8]>> = (0..n).map(|_| Vec::with_capacity(plan.lens.len())).collect();
        for (plane, &len) in self.planes.iter_mut().zip(&plan.lens) {
            for (mine, strip) in strips.iter_mut().zip(plane[2 * len..(2 + n) * len].chunks_mut(len)) {
                mine.push(strip);
            }
        }
        let strips: Vec<Mutex<Option<Vec<&mut [u8]>>>> = strips.into_iter().map(|s| Mutex::new(Some(s))).collect();
        each(n, &|r| {
            let Some(mut mine) = take(&strips[r]) else { return };
            for strip in mine.iter_mut() {
                strip.fill(MID_GRAY);
            }
            let first = r * units;
            for u in (0..units).filter(|&u| done[first + u]) {
                let (line, col) = (u / plan.across, u % plan.across);
                for (k, &(ci, x, y)) in plan.spots.iter().enumerate() {
                    let cl = &layout.comps[ci];
                    let at = (line * plan.step[ci].1 + y) * cl.strip_stride + col * plan.step[ci].0 + x;
                    let b = (first + u) * per_unit + k;
                    idct_block(&coefs[b], cl.block_w, cl.block_h, flat[b], precision_12, &mut mine[ci][at..], cl.strip_stride);
                }
            }
        });
        drop(strips);

        // Pixels: an MCU row gives the last two rows of the one before it and all of its own but its
        // last two, which the next one gives; the first gives none of another, and the last all of
        // its own.
        let (base, all, out_h, row_bytes) = (self.base, self.all, self.out_h, self.row_bytes);
        let lag = if layout.needs_v_lookbehind { 2 } else { 0 };
        let rows_by = |seen: usize| {
            if seen == 0 {
                0
            } else if seen >= all {
                out_h
            } else {
                (seen * layout.mcu_out_h).saturating_sub(lag).min(out_h)
            }
        };
        let mut slots = Vec::with_capacity(n);
        let mut rest = std::mem::take(&mut self.rest);
        for r in base..base + n {
            let bytes = ((rows_by(r + 1) - rows_by(r)) * row_bytes).min(rest.len());
            let (mine, after) = std::mem::take(&mut rest).split_at_mut(bytes);
            slots.push(Mutex::new(Some(mine)));
            rest = after;
        }
        self.rest = rest;
        let planes = &self.planes;
        each(n, &|i| {
            let Some(mine) = take(&slots[i]) else { return };
            let row = base + i;
            // The strips of an MCU row that is kept, or of one of the two before them.
            let strips = |r: usize| -> Vec<&[u8]> {
                let slot = r + 2 - base;
                planes.iter().zip(&plan.lens).map(|(p, &len)| &p[slot * len..(slot + 1) * len]).collect()
            };
            let mut sink = Slab { rest: mine };
            let mut emitter = RowEmitter::new(layout.clone());
            if row > 0 {
                let before = (row > 1).then(|| strips(row - 2));
                emitter.prime(row, before.as_deref(), &strips(row - 1));
            }
            emitter.push_mcu_row(&strips(row), &mut sink);
            if row + 1 >= all {
                emitter.finish(&mut sink);
            }
        });
        drop(slots);

        for (plane, &len) in self.planes.iter_mut().zip(&plan.lens) {
            plane.copy_within(n * len..(n + 2) * len, 0);
        }
        self.base += n;
        self.rows = 0;
        self.done[..n * units].fill(false);
    }
}

/// [`crate::entropy::decode_sequential_streaming`] for a frame whose height is known, with the
/// pixels written into `output`, which is as long as they are, by as many threads as `each` has.
#[allow(clippy::too_many_arguments)]
pub fn decode_sequential_abreast(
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
    plan: &Plan,
    each: Each<'_>,
    output: &mut [u8],
) -> Result<ScanOutcome, Error> {
    let tables = resolve_sequential_tables(frame, scan, dc_tables, ac_tables, qtables)?;
    let mcu_cols = layout.mcu_cols;
    let total_mcus = max_mcu_rows.saturating_mul(mcu_cols);

    let mut sheet = Sheet::new(plan, layout, each, frame.precision == 12, max_mcu_rows, output);
    let mut reader = BitReader::new(data, start_pos);
    let mut dc_preds = [0i32; 4];
    let mut eobrun = 0u32;
    let mut cur_row = 0usize;

    if scan.components.len() == 1 {
        let comp = frame.components[0];
        let blocks_x = (frame.width as usize).div_ceil(8);
        let total_blocks = (frame.height as usize).div_ceil(8).saturating_mul(blocks_x);
        let (dc_t, ac_t, qt) = tables[0];
        let v_samp = usize::from(comp.v_samp);
        let mut block_idx = 0usize;
        let mut strip_has_data = false;
        // The blocks passed over, as far as the MCU row goes, are grey.
        let skip = |sheet: &mut Sheet<'_>, from: usize, next: usize, cur_row: usize| {
            for sb in from..next.min((cur_row + 1) * v_samp * blocks_x) {
                let unit = (sb / blocks_x) % v_samp * blocks_x + sb % blocks_x;
                sheet.mark(unit, unit + 1, false);
            }
        };

        'gray_loop: while block_idx < total_blocks {
            let by = block_idx / blocks_x;
            let bx = block_idx % blocks_x;
            while cur_row < by / v_samp {
                sheet.push();
                cur_row += 1;
                strip_has_data = false;
            }
            let unit = by % v_samp * blocks_x + bx;

            match decode_sequential_block(&mut reader, dc_t, ac_t, qt, &mut dc_preds[0], sheet.block(unit, 0)) {
                Ok(dc_only) => {
                    sheet.set_flat(unit, 0, dc_only);
                    sheet.mark(unit, unit + 1, true);
                    strip_has_data = true;
                    match check_restart_boundary(&mut reader, restart_interval, block_idx, total_blocks, &mut dc_preds, &mut eobrun) {
                        ResyncAction::ContinueAt(next) => {
                            skip(&mut sheet, block_idx + 1, next, cur_row);
                            block_idx = next;
                        }
                        ResyncAction::StopScan => break 'gray_loop,
                    }
                }
                Err(_) => {
                    sheet.mark(unit, unit + 1, false);
                    match resync_after_error(&mut reader, restart_interval, block_idx, total_blocks, &mut dc_preds, &mut eobrun) {
                        ResyncAction::ContinueAt(next) => {
                            skip(&mut sheet, block_idx + 1, next, cur_row);
                            block_idx = next;
                        }
                        ResyncAction::StopScan => break 'gray_loop,
                    }
                }
            }
        }

        if strip_has_data {
            sheet.push();
            cur_row += 1;
        }
    } else {
        let mut cur_mcu = 0usize;
        let mut row_started = false;
        let mut row_last_written_col = 0usize;

        'interleaved: while cur_mcu < total_mcus {
            let target_row = cur_mcu / mcu_cols;
            let col = cur_mcu % mcu_cols;

            // The MCU rows that are over, whole or not: what was not decoded of them is grey.
            while cur_row < target_row {
                if row_started && row_last_written_col < mcu_cols {
                    sheet.mark(row_last_written_col, mcu_cols, false);
                } else if !row_started {
                    sheet.mark(0, mcu_cols, false);
                }
                sheet.push();
                cur_row += 1;
                row_started = false;
                row_last_written_col = 0;
            }

            if col > row_last_written_col {
                sheet.mark(row_last_written_col, col, false);
            }

            let mut mcu_err = false;
            let mut k = 0usize;
            'mcu: for (sci, sc) in scan.components.iter().enumerate() {
                let comp = frame.components[sc.comp_idx];
                let (dc_t, ac_t, qt) = tables[sci];
                for _ in 0..usize::from(comp.v_samp) * usize::from(comp.h_samp) {
                    match decode_sequential_block(&mut reader, dc_t, ac_t, qt, &mut dc_preds[sci], sheet.block(col, k)) {
                        Ok(dc_only) => sheet.set_flat(col, k, dc_only),
                        Err(_) => {
                            mcu_err = true;
                            break 'mcu;
                        }
                    }
                    k += 1;
                }
            }

            if mcu_err {
                sheet.mark(col, col + 1, false);
                row_last_written_col = col + 1;
                if col > 0 {
                    row_started = true;
                }
                match resync_after_error(&mut reader, restart_interval, cur_mcu, total_mcus, &mut dc_preds, &mut eobrun) {
                    ResyncAction::ContinueAt(next) => {
                        cur_mcu = next;
                        continue 'interleaved;
                    }
                    ResyncAction::StopScan => break 'interleaved,
                }
            }

            sheet.mark(col, col + 1, true);
            row_started = true;
            row_last_written_col = col + 1;

            match check_restart_boundary(&mut reader, restart_interval, cur_mcu, total_mcus, &mut dc_preds, &mut eobrun) {
                ResyncAction::ContinueAt(next) => cur_mcu = next,
                ResyncAction::StopScan => break 'interleaved,
            }
        }

        if row_started {
            if row_last_written_col < mcu_cols {
                sheet.mark(row_last_written_col, mcu_cols, false);
            }
            sheet.push();
            cur_row += 1;
        } else {
            sheet.mark(0, mcu_cols, false);
        }
    }

    // What the scan did not reach is grey.
    while cur_row < max_mcu_rows {
        sheet.push();
        cur_row += 1;
    }
    sheet.press();

    Ok(ScanOutcome { pos: reader.pos(), latched_marker: reader.marker() })
}
