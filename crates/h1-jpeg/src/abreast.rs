//! The single-scan sequential decoder shared out among threads.
//!
//! The coefficients of a scan can only be read one after another, but for where a restart marker
//! says that what follows it owes nothing to what came before: a scan is as many stretches as it
//! has such markers and one more, and each stretch is read from a place of its own. What is made
//! of the coefficients cannot be told from one MCU row to the next but for the two rows of pixels
//! at each seam. So the scan is taken a batch of MCU rows at a time, and each batch goes three
//! steps: its coefficients are read, by as many threads as it has stretches for; every row of them
//! is turned into samples; and the samples into pixels. While one batch is read, the one before
//! it is turned into samples and the one before that into pixels, by whichever thread takes each
//! row: a scan that is one stretch is read by one thread while the others make pixels of what it
//! has read. The pixels are those of [`crate::entropy::decode_sequential_streaming`], byte for
//! byte, whatever the scan holds.

use std::sync::Mutex;

use crate::Error;
use crate::entropy::{decode_sequential_block, resolve_sequential_tables};
use crate::huffman::{BitReader, HuffmanTable};
use crate::idct::idct_block;
use crate::marker::{FrameHeader, M_RST0, M_RST7, QuantTable, ScanHeader, next_marker};
use crate::upsample::{ImageLayout, RowEmitter, Slab};

const MID_GRAY: u8 = 128;

/// Something that calls a function with every number below another, on as many threads as it likes,
/// and returns when all of them are done.
pub type Each<'a> = &'a (dyn Fn(usize, &(dyn Fn(usize) + Sync)) + 'a);

/// Bytes of coefficients in a batch at the most, when that is more MCU rows than there are threads.
const KEPT: usize = 4 << 20;

/// Blocks below which a scan is not worth sharing out.
const WORTH: usize = 1 << 11;

/// Blocks in a batch at the least: fewer are not worth waking the threads for.
const BATCH: usize = 1 << 12;

/// Batches into which a scan with rows enough is cut: only the reading of the first and the
/// making of the last have nothing going on beside them.
const STEPS: usize = 12;

/// Lots that the stretches of a batch are read in, for each thread: the stretches are not all as
/// long as each other.
const LOTS: usize = 4;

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
    /// MCU rows in a batch.
    room: usize,
    /// Threads that the work is shared out among.
    width: usize,
}

impl Plan {
    /// The plan for a scan with every component of the frame in it, or `None` when it is too little
    /// to share out among `width` threads. `restart` is the units between restart markers, zero
    /// when the scan has none. With `forced`, a batch is that many MCU rows whatever there is: the
    /// tests ask for it.
    pub fn new(
        frame: &FrameHeader,
        scan: &ScanHeader,
        layout: &ImageLayout,
        mcu_rows: usize,
        restart: usize,
        width: usize,
        forced: Option<usize>,
    ) -> Option<Plan> {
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
        let units = across.checked_mul(lines)?;
        let row = units.checked_mul(spots.len())?;
        if row == 0 {
            return None;
        }
        let room = match forced {
            Some(room) => room.max(1),
            None if width < 2 || row.checked_mul(mcu_rows)? < WORTH => return None,
            None => {
                let most = (KEPT / row.checked_mul(128)?).max(width);
                // A row for each thread, and where there are restart markers a stretch for each.
                let stretch = if restart == 0 { 1 } else { restart.div_ceil(units) };
                let least = width.saturating_mul(stretch).max(BATCH.div_ceil(row));
                mcu_rows.div_ceil(STEPS).max(least).min(most)
            }
        };
        Some(Plan { across, lines, spots, step, lens, room: room.min(mcu_rows), width: width.max(1) })
    }

    fn units(&self) -> usize {
        self.across * self.lines
    }

    /// Bytes held while decoding, besides the pixels: two batches of coefficients and of samples.
    pub fn bytes(&self) -> Option<usize> {
        let blocks = self.room.checked_mul(self.units())?.checked_mul(self.spots.len())?;
        let strips = self.lens.iter().try_fold(0usize, |a, &l| a.checked_add(l))?.checked_mul(self.room + 2)?;
        blocks.checked_mul(130)?.checked_add(strips)?.checked_mul(2)
    }
}

/// What a mutex holds, taken out of it.
fn take<T>(m: &Mutex<Option<T>>) -> Option<T> {
    m.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// The tables of a block of a unit, and which predictor it moves.
type Tables<'a> = (&'a HuffmanTable, &'a HuffmanTable, &'a QuantTable, usize);

/// A stretch of the scan being read: all of it, or what lies between two restart markers.
struct Reading<'d> {
    reader: BitReader<'d>,
    preds: [i32; 4],
    /// The unit it reads next, and the one after its last.
    next: usize,
    end: usize,
}

/// Where the stretches of a scan start, found as they are asked for.
///
/// A stretch ends where its units do, or where one of them cannot be read: either way what
/// follows is taken up at the next marker, and at the stretch that the number of that marker
/// says, as [`crate::entropy::check_restart_boundary`] and
/// [`crate::entropy::resync_after_error`] take it up. A reader never goes past a marker, so the
/// next one is the same wherever the stretch before it stopped, and the stretches can be told
/// apart before any of them is read.
struct Starts<'d> {
    data: &'d [u8],
    /// Where the search for the next marker goes on, and the restart interval of the last stretch
    /// found.
    pos: usize,
    interval: usize,
    /// Units in a restart interval, none at zero, and in the scan.
    every: usize,
    total: usize,
    /// The stretch found and not yet given: its first unit and where its bits start.
    found: Option<(usize, usize)>,
    over: bool,
}

impl<'d> Starts<'d> {
    fn new(data: &'d [u8], pos: usize, every: usize, total: usize) -> Starts<'d> {
        Starts { data, pos, interval: 0, every, total, found: (total > 0).then_some((0, pos)), over: every == 0 || total == 0 }
    }

    /// The next stretch, if it starts before unit `before`.
    fn next(&mut self, before: usize) -> Option<Reading<'d>> {
        if self.found.is_none() && !self.over {
            self.found = self.find();
            self.over = self.found.is_none();
        }
        let (unit, pos) = self.found.filter(|&(unit, _)| unit < before)?;
        self.found = None;
        let end = if self.every == 0 { self.total } else { unit.saturating_add(self.every).min(self.total) };
        Some(Reading { reader: BitReader::new(self.data, pos), preds: [0; 4], next: unit, end })
    }

    /// The stretch after the next marker, when that is a restart marker and there are units left.
    fn find(&mut self) -> Option<(usize, usize)> {
        let m = next_marker(self.data, &mut self.pos).filter(|m| (M_RST0..=M_RST7).contains(m))?;
        // The marker tells which interval follows it, eight apart at the least.
        let after = self.interval + 1;
        let told = (usize::from(m - M_RST0) + 1) & 7;
        let interval = after + ((told + 8 - (after & 7)) & 7);
        let unit = interval.checked_mul(self.every).filter(|&u| u < self.total)?;
        self.interval = interval;
        Some((unit, self.pos))
    }
}

/// The coefficients of a batch: those of each block, whether only the first of them is anything,
/// and for each unit whether it was read: one that was not is grey.
struct Batch {
    coefs: Vec<[i16; 64]>,
    flat: Vec<bool>,
    done: Vec<bool>,
}

impl Batch {
    fn new(units: usize, per: usize) -> Batch {
        Batch { coefs: vec![[0i16; 64]; units * per], flat: vec![false; units * per], done: vec![false; units] }
    }
}

/// Some stretches of a batch, one after another, for one thread to read: the units from `from`
/// as far as `upto`, and what is kept of them.
struct Lot<'a, 'd> {
    from: usize,
    upto: usize,
    coefs: &'a mut [[i16; 64]],
    flat: &'a mut [bool],
    done: &'a mut [bool],
    list: Vec<Reading<'d>>,
}

impl Lot<'_, '_> {
    /// Reads the units of stretch `r` that are in the lot. Says whether it is still good: a unit
    /// that cannot be read is the end of its stretch, and the rest of it stays grey.
    fn read(&mut self, r: &mut Reading<'_>, blocks: &[Tables<'_>]) -> bool {
        let per = blocks.len();
        while r.next < r.end.min(self.upto) {
            let unit = r.next - self.from;
            for (k, &(dc, ac, qt, pred)) in blocks.iter().enumerate() {
                match decode_sequential_block(&mut r.reader, dc, ac, qt, &mut r.preds[pred], &mut self.coefs[unit * per + k]) {
                    Ok(dc_only) => self.flat[unit * per + k] = dc_only,
                    Err(_) => return false,
                }
            }
            self.done[unit] = true;
            r.next += 1;
        }
        true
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
) -> Result<(), Error> {
    let tables = resolve_sequential_tables(frame, scan, dc_tables, ac_tables, qtables)?;
    // The blocks of a unit in the order they are read, and the units there are to read.
    let (blocks, total): (Vec<Tables<'_>>, usize) = if scan.components.len() == 1 {
        let (dc, ac, qt) = tables[0];
        (vec![(dc, ac, qt, 0)], (frame.height as usize).div_ceil(8).saturating_mul((frame.width as usize).div_ceil(8)))
    } else {
        let mut all = Vec::with_capacity(plan.spots.len());
        for (sci, sc) in scan.components.iter().enumerate() {
            let comp = frame.components[sc.comp_idx];
            let (dc, ac, qt) = tables[sci];
            all.extend(std::iter::repeat_n((dc, ac, qt, sci), usize::from(comp.v_samp) * usize::from(comp.h_samp)));
        }
        (all, max_mcu_rows.saturating_mul(layout.mcu_cols))
    };
    let (room, units, per, all) = (plan.room, plan.units(), plan.spots.len(), max_mcu_rows);
    if blocks.len() != per || room == 0 {
        return Err(Error::InvalidParameter("a plan for another scan"));
    }
    let precision_12 = frame.precision == 12;
    let batches = all.div_ceil(room);
    // The MCU rows of a batch.
    let rows_of = |b: usize| (b * room).min(all)..((b + 1) * room).min(all);

    // Two batches of coefficients, and of the strips of samples made of them: for each component
    // the last two MCU rows of the batch before and then those of the batch. A scan of one batch
    // has no use for the second of either.
    let second = if batches > 1 { room } else { 0 };
    let mut kept = [Batch::new(room * units, per), Batch::new(second * units, per)];
    let strips_of = |rows: usize| -> Vec<Vec<u8>> {
        plan.lens.iter().map(|&l| vec![MID_GRAY; if rows == 0 { 0 } else { l * (rows + 2) }]).collect()
    };
    let mut planes = [strips_of(room), strips_of(second)];

    let mut starts = Starts::new(data, start_pos, restart_interval as usize, total);
    // The stretch that the batch before left half read.
    let carry: Mutex<Option<Reading<'_>>> = Mutex::new(None);

    // Pixels: an MCU row gives the last two rows of the one before it and all of its own but its
    // last two, which the next one gives; the first gives none of another, and the last all of its
    // own.
    let row_bytes = layout.out_width * layout.num_components;
    let out_h = if row_bytes == 0 { 0 } else { output.len() / row_bytes };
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
    let mut rest = output;

    // At step `s` batch `s` is read, batch `s - 1` is made into samples and batch `s - 2` into
    // pixels: nothing that is done at one step waits for anything else done at it.
    for s in 0..batches + 2 {
        let (first, other) = kept.split_at_mut(1);
        let (into, from) = if s % 2 == 0 { (&mut first[0], &other[0]) } else { (&mut other[0], &first[0]) };
        let (first, other) = planes.split_at_mut(1);
        let (shown, drawn) = if s % 2 == 0 { (&first[0], &mut other[0]) } else { (&other[0], &mut first[0]) };

        // Reading: the stretches of the batch, a few to a lot.
        let mut lots: Vec<Mutex<Option<Lot<'_, '_>>>> = Vec::new();
        if s < batches {
            let rows = rows_of(s);
            let (u0, u1) = (rows.start * units, rows.end * units);
            into.done[..u1 - u0].fill(false);
            let mut list: Vec<Reading<'_>> = take(&carry).into_iter().collect();
            while let Some(r) = starts.next(u1) {
                list.push(r);
            }
            let each_lot = list.len().div_ceil(LOTS * plan.width).max(1);
            let (mut coefs, mut flat, mut done) = (&mut into.coefs[..(u1 - u0) * per], &mut into.flat[..(u1 - u0) * per], &mut into.done[..u1 - u0]);
            let mut at = u0;
            let mut list = list.into_iter().peekable();
            while list.peek().is_some() {
                let mine: Vec<Reading<'_>> = list.by_ref().take(each_lot).collect();
                // As far as where the next lot starts: no stretch of this one goes further.
                let upto = list.peek().map_or(u1, |r| r.next.clamp(at, u1));
                let (c, after) = std::mem::take(&mut coefs).split_at_mut((upto - at) * per);
                coefs = after;
                let (f, after) = std::mem::take(&mut flat).split_at_mut((upto - at) * per);
                flat = after;
                let (d, after) = std::mem::take(&mut done).split_at_mut(upto - at);
                done = after;
                lots.push(Mutex::new(Some(Lot { from: at, upto, coefs: c, flat: f, done: d, list: mine })));
                at = upto;
            }
        }
        let read = |i: usize| {
            let Some(mut lot) = take(&lots[i]) else { return };
            let last = i + 1 == lots.len();
            let list = std::mem::take(&mut lot.list);
            let n = list.len();
            for (j, mut r) in list.into_iter().enumerate() {
                // The last stretch of the batch may go on in the next.
                if lot.read(&mut r, &blocks) && last && j + 1 == n && r.next < r.end {
                    *carry.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                }
            }
        };

        // Samples: the strips of each MCU row of the batch before go to whoever takes the row.
        let made = if s >= 1 && s - 1 < batches { rows_of(s - 1).len() } else { 0 };
        let mut strips: Vec<Vec<&mut [u8]>> = (0..made).map(|_| Vec::with_capacity(plan.lens.len())).collect();
        if made > 0 {
            for (plane, &len) in drawn.iter_mut().zip(&plan.lens) {
                for (mine, strip) in strips.iter_mut().zip(plane[2 * len..(2 + made) * len].chunks_mut(len)) {
                    mine.push(strip);
                }
            }
        }
        let strips: Vec<Mutex<Option<Vec<&mut [u8]>>>> = strips.into_iter().map(|s| Mutex::new(Some(s))).collect();
        let (coefs, flat, done) = (&from.coefs, &from.flat, &from.done);
        let sample = |r: usize| {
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
                    let b = (first + u) * per + k;
                    idct_block(&coefs[b], cl.block_w, cl.block_h, flat[b], precision_12, &mut mine[ci][at..], cl.strip_stride);
                }
            }
        };

        // Pixels: those of each MCU row of the batch before that one.
        let shown: &[Vec<u8>] = shown;
        let painted = if s >= 2 { rows_of(s - 2) } else { 0..0 };
        let base = painted.start;
        let mut slots = Vec::with_capacity(painted.len());
        for r in painted {
            let bytes = ((rows_by(r + 1) - rows_by(r)) * row_bytes).min(rest.len());
            let (mine, after) = std::mem::take(&mut rest).split_at_mut(bytes);
            slots.push(Mutex::new(Some(mine)));
            rest = after;
        }
        let paint = |i: usize| {
            let Some(mine) = take(&slots[i]) else { return };
            let row = base + i;
            // The strips of an MCU row of the batch, or of one of the two before them.
            let strips = |r: usize| -> Vec<&[u8]> {
                let slot = r + 2 - base;
                shown.iter().zip(&plan.lens).map(|(p, &len)| &p[slot * len..(slot + 1) * len]).collect()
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
        };

        // The reading first: whoever calls takes the first there is, and a scan of one stretch is
        // read by it while the others do the rest.
        let (nl, ns, np) = (lots.len(), strips.len(), slots.len());
        if nl + ns + np > 0 {
            each(nl + ns + np, &|i| {
                if i < nl {
                    read(i)
                } else if i < nl + ns {
                    sample(i - nl)
                } else {
                    paint(i - nl - ns)
                }
            });
        }
        drop((lots, strips, slots));

        // The last two MCU rows of the batch made into samples go before those of the next one.
        if made > 0 && s < batches {
            let (first, other) = planes.split_at_mut(1);
            let (to, of) = if s % 2 == 0 { (&mut first[0], &other[0]) } else { (&mut other[0], &first[0]) };
            for ((to, of), &len) in to.iter_mut().zip(of).zip(&plan.lens) {
                to[..2 * len].copy_from_slice(&of[made * len..(made + 2) * len]);
            }
        }
    }
    Ok(())
}
