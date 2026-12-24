//! Core streaming decoder for CCITT Group 4 (T.6), Group 3 1D (T.4), and Group 3 2D (T.4).

use crate::bitstream::{BitReader, EolProbe};
use crate::render::{mask_trailing_bits, render_changes, render_changes_onto_white};
use crate::tables::{
    BLACK_TABLE, BLACK_TABLE_BITS, KIND_EOL, KIND_FILL, KIND_MAKEUP, KIND_TERMINATING,
    MODE_2D_TABLE, MODE_2D_TABLE_BITS, MODE_EOL, MODE_EXT, MODE_FILL, MODE_HORIZ, MODE_PASS,
    MODE_VL1, MODE_VL2, MODE_VL3, MODE_VR1, MODE_VR2, MODE_VR3, WHITE_TABLE, WHITE_TABLE_BITS,
    entry_1d_kind, entry_1d_len, entry_1d_payload, entry_2d_len, entry_2d_mode,
};
use crate::{Error, Params};

/// Result of decoding a single 1D run (zero or more make-up codes plus one terminating code).
enum RunResult {
    /// Complete run length decoded.
    Ok(u64),
    /// Accumulated make-up run already exceeded remaining pixels in the scanline.
    Overflow,
    /// Encountered an EOL (already consumed) before completing the run; carries partial make-up sum.
    Eol(u64),
    /// Reached end of input before completing the run; carries partial make-up sum.
    Eof(u64),
    /// Encountered an invalid codeword; carries partial make-up sum.
    Invalid(u64),
}

/// Classification of how a single scanline decode ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowOutcome {
    /// Decoded cleanly to `columns` pixels in `self.cur_changes`.
    Clean,
    /// Decoded cleanly via pure `V(0)` codes; identical to `self.ref_changes` (no copy needed).
    IdenticalToPrev,
    /// Input ended before any code of this row was decoded (no row to emit).
    CleanEof,
    /// Input ended mid-row after decoding partial content (emit partial row, rest white, then stop).
    MidRowEof,
    /// Hit an EOL before reaching `columns` pixels (EOL already consumed).
    PrematureEol,
    /// Decoded run exceeded `columns` pixels (truncated at `columns`).
    Overshoot,
    /// Row reached `columns`, but extra non-EOL data remained before the next EOL.
    ExtraBitsBeforeEol,
    /// Invalid codeword or invalid 2D vertical offset encountered.
    InvalidCode,
}

/// Result of internal `decode_next_row_changes`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeRowStatus {
    /// Image has ended (EOFB/RTC, `rows` reached, EOF, or damaged-row limit exceeded).
    End,
    /// A new row was decoded into `self.ref_changes`.
    Decoded,
    /// The newly decoded row is bit-identical to the previous row (or all-white on row 0).
    IdenticalToPrev,
}

/// Streaming CCITT Group 3 / Group 4 fax decoder.
///
/// Keeps only the reference scanline and current scanline as compact arrays of
/// changing-element x-coordinates, using `O(min(columns, input_bits))` memory.
pub struct Decoder<'a> {
    bits: BitReader<'a>,
    params: Params,
    row_bytes: usize,
    /// Reference scanline changing-element coordinates: `ref_changes[0..ref_real_len]` are
    /// strictly increasing in `0..columns`, followed by 3 sentinels `[columns, columns, columns]`.
    ref_changes: Vec<u32>,
    ref_real_len: usize,
    /// Scratch buffer for the scanline currently being decoded.
    cur_changes: Vec<u32>,
    rows_decoded: u64,
    consecutive_damaged: u32,
    last_row_was_damaged: bool,
    /// True when the EOL introducing the next G3 row was already consumed during resync
    /// or premature-EOL handling.
    eol_already_consumed: bool,
    finished: bool,
}

impl<'a> Decoder<'a> {
    /// Creates a new streaming fax decoder.
    ///
    /// Fails only if `params.columns == 0` or `params.columns > max_columns`.
    pub fn new(data: &'a [u8], params: Params, max_columns: u32) -> Result<Self, Error> {
        if params.columns == 0 || params.columns > max_columns {
            return Err(Error::InvalidColumns);
        }

        let row_bytes = params.columns.div_ceil(8) as usize;
        // Start with a modest initial capacity so hostile huge `columns` stay cheap in memory.
        let init_cap = (params.columns as usize).min(256).saturating_add(4);
        let mut ref_changes = Vec::with_capacity(init_cap);
        let cols = params.columns;
        // All-white imaginary reference line above row 0: 0 real transitions + 3 sentinels.
        ref_changes.push(cols);
        ref_changes.push(cols);
        ref_changes.push(cols);

        Ok(Self {
            bits: BitReader::new(data),
            params,
            row_bytes,
            ref_changes,
            ref_real_len: 0,
            cur_changes: Vec::with_capacity(init_cap),
            rows_decoded: 0,
            consecutive_damaged: 0,
            last_row_was_damaged: false,
            eol_already_consumed: false,
            finished: false,
        })
    }

    /// Bytes per output row: `(columns + 7) / 8`.
    #[inline]
    pub fn row_bytes(&self) -> usize {
        self.row_bytes
    }

    /// Number of rows successfully produced so far.
    #[inline]
    pub fn rows_decoded(&self) -> u64 {
        self.rows_decoded
    }

    /// Decodes the next row into `out` (`out.len() >= row_bytes()`), 1 bit per pixel,
    /// MSB first, padded with zero bits to a whole byte.
    ///
    /// Returns `Ok(false)` when the image has ended (EOFB/RTC, `rows` reached,
    /// data exhausted, or damaged-row limit exceeded).
    pub fn next_row(&mut self, out: &mut [u8]) -> Result<bool, Error> {
        if out.len() < self.row_bytes {
            return Err(Error::BufferTooSmall);
        }
        match self.decode_next_row_changes()? {
            DecodeRowStatus::End => Ok(false),
            DecodeRowStatus::Decoded | DecodeRowStatus::IdenticalToPrev => {
                render_changes(
                    out,
                    &self.ref_changes[..self.ref_real_len],
                    self.params.columns,
                    self.params.black_is_1,
                );
                Ok(true)
            }
        }
    }

    /// Renders the most recently decoded row onto a buffer already filled with `white_byte`.
    #[inline]
    pub(crate) fn render_current_row_onto_white(&self, out: &mut [u8]) {
        render_changes_onto_white(
            out,
            &self.ref_changes[..self.ref_real_len],
            self.params.columns,
            self.params.black_is_1,
        );
    }

    /// Decodes the next scanline's changing elements into `self.ref_changes[..self.ref_real_len]`.
    pub(crate) fn decode_next_row_changes(&mut self) -> Result<DecodeRowStatus, Error> {
        if self.finished {
            return Ok(DecodeRowStatus::End);
        }
        if self.params.rows > 0 && self.rows_decoded >= self.params.rows as u64 {
            self.finished = true;
            return Ok(DecodeRowStatus::End);
        }

        if self.params.k < 0 {
            self.decode_g4_row()
        } else if self.params.k == 0 {
            self.decode_g3_1d_row()
        } else {
            self.decode_g3_2d_row()
        }
    }

    /// Group 4 (ITU-T T.6, `k < 0`) row decode.
    fn decode_g4_row(&mut self) -> Result<DecodeRowStatus, Error> {
        if self.params.encoded_byte_align && self.rows_decoded > 0 {
            self.bits.align_to_byte();
        }

        self.bits.refill();
        if self.bits.bits == 0 {
            self.finished = true;
            return Ok(DecodeRowStatus::End);
        }

        // Fast check: only run the full EOL/EOFB probe when the next 11 bits are zero
        // (avoids copying `BitReader` on normal non-EOL rows).
        if (self.bits.buf >> 53) == 0 {
            match self.bits.try_consume_eol() {
                EolProbe::AllZerosToEof => {
                    self.finished = true;
                    return Ok(DecodeRowStatus::End);
                }
                EolProbe::Found => {
                    // Consume the second EOL of EOFB if present.
                    let _ = self.bits.try_consume_eol();
                    self.finished = true;
                    return Ok(DecodeRowStatus::End);
                }
                EolProbe::NotEol => {}
            }
        }

        let (outcome, _decoded_any) = self.decode_2d_line(false)?;
        match outcome {
            RowOutcome::IdenticalToPrev => {
                self.consecutive_damaged = 0;
                self.last_row_was_damaged = false;
                self.rows_decoded += 1;
                Ok(DecodeRowStatus::IdenticalToPrev)
            }
            RowOutcome::Clean => {
                self.commit_cur_as_ref();
                self.consecutive_damaged = 0;
                self.last_row_was_damaged = false;
                self.rows_decoded += 1;
                Ok(DecodeRowStatus::Decoded)
            }
            RowOutcome::CleanEof => {
                self.finished = true;
                Ok(DecodeRowStatus::End)
            }
            RowOutcome::MidRowEof => {
                self.commit_cur_as_ref();
                self.rows_decoded += 1;
                self.finished = true;
                Ok(DecodeRowStatus::Decoded)
            }
            RowOutcome::Overshoot => {
                self.consecutive_damaged = self.consecutive_damaged.saturating_add(1);
                if self.consecutive_damaged > self.params.damaged_rows_before_error {
                    self.finished = true;
                    return Ok(DecodeRowStatus::End);
                }
                self.commit_cur_as_ref();
                self.last_row_was_damaged = true;
                self.rows_decoded += 1;
                Ok(DecodeRowStatus::Decoded)
            }
            RowOutcome::PrematureEol => {
                // Premature EOFB mid-row in G4: no further rows can be resynchronized.
                self.consecutive_damaged = self.consecutive_damaged.saturating_add(1);
                self.finished = true;
                if self.consecutive_damaged > self.params.damaged_rows_before_error {
                    return Ok(DecodeRowStatus::End);
                }
                self.commit_cur_as_ref();
                self.last_row_was_damaged = true;
                self.rows_decoded += 1;
                Ok(DecodeRowStatus::Decoded)
            }
            RowOutcome::InvalidCode | RowOutcome::ExtraBitsBeforeEol => {
                // G4 has no EOL markers for resynchronisation; stop and return rows decoded so far.
                self.finished = true;
                Ok(DecodeRowStatus::End)
            }
        }
    }

    /// Group 3 1D (ITU-T T.4 1D, `k == 0`) row decode.
    fn decode_g3_1d_row(&mut self) -> Result<DecodeRowStatus, Error> {
        if self.eol_already_consumed {
            self.eol_already_consumed = false;
            let (more_eols, at_eof) = self.bits.probe_consecutive_eols(5);
            if more_eols >= 5 || at_eof {
                self.finished = true;
                return Ok(DecodeRowStatus::End);
            }
        } else {
            if self.params.encoded_byte_align
                && !self.params.end_of_line
                && self.rows_decoded > 0
            {
                self.bits.align_to_byte();
            }

            self.bits.refill();
            if self.bits.bits == 0 {
                self.finished = true;
                return Ok(DecodeRowStatus::End);
            }

            let (eol_count, at_eof) = self.bits.probe_consecutive_eols(6);
            if eol_count >= 6 || at_eof {
                self.finished = true;
                return Ok(DecodeRowStatus::End);
            }
            if eol_count >= 1 {
                let res = self.bits.try_consume_eol();
                debug_assert_eq!(res, EolProbe::Found);
            } else if self.params.encoded_byte_align
                && self.params.end_of_line
                && self.rows_decoded > 0
            {
                self.bits.align_to_byte();
            }
        }

        let (mut outcome, decoded_any) = self.decode_1d_line();

        let is_last_known_row =
            self.params.rows > 0 && self.rows_decoded + 1 == self.params.rows as u64;
        if outcome == RowOutcome::Clean && self.params.end_of_line && !is_last_known_row {
            let mut probe = self.bits;
            if probe.try_consume_eol() == EolProbe::NotEol {
                outcome = RowOutcome::ExtraBitsBeforeEol;
            }
        }

        self.finalize_g3_row(outcome, decoded_any)
    }

    /// Group 3 2D (ITU-T T.4 mixed 1D/2D, `k > 0`) row decode.
    fn decode_g3_2d_row(&mut self) -> Result<DecodeRowStatus, Error> {
        let line_is_1d: bool;

        if self.eol_already_consumed {
            self.eol_already_consumed = false;
            let (eols_plain, eof_plain) = self.bits.probe_consecutive_eols(5);
            if eols_plain >= 5 || eof_plain {
                self.finished = true;
                return Ok(DecodeRowStatus::End);
            }
            let Some(tag_bit) = self.bits.read_bit() else {
                self.finished = true;
                return Ok(DecodeRowStatus::End);
            };
            let (eols_2d, eof_2d) = self.bits.probe_consecutive_eols_2d(5);
            if eols_2d >= 5 || eof_2d {
                self.finished = true;
                return Ok(DecodeRowStatus::End);
            }
            line_is_1d = tag_bit;
        } else {
            if self.params.encoded_byte_align
                && !self.params.end_of_line
                && self.rows_decoded > 0
            {
                self.bits.align_to_byte();
            }

            self.bits.refill();
            if self.bits.bits == 0 {
                self.finished = true;
                return Ok(DecodeRowStatus::End);
            }

            let (eols_2d, eof_2d) = self.bits.probe_consecutive_eols_2d(6);
            if eols_2d >= 6 || eof_2d {
                self.finished = true;
                return Ok(DecodeRowStatus::End);
            }
            let (eols_plain, eof_plain) = self.bits.probe_consecutive_eols(6);
            if eols_plain >= 6 || eof_plain {
                self.finished = true;
                return Ok(DecodeRowStatus::End);
            }

            if eols_2d >= 1 || eols_plain >= 1 {
                let res = self.bits.try_consume_eol();
                debug_assert_eq!(res, EolProbe::Found);
                let Some(tag_bit) = self.bits.read_bit() else {
                    self.finished = true;
                    return Ok(DecodeRowStatus::End);
                };
                line_is_1d = tag_bit;
            } else {
                if self.params.encoded_byte_align
                    && self.params.end_of_line
                    && self.rows_decoded > 0
                {
                    self.bits.align_to_byte();
                }
                line_is_1d = self.rows_decoded.is_multiple_of(self.params.k as u64);
            }
        }

        let (mut outcome, decoded_any) = if line_is_1d {
            self.decode_1d_line()
        } else {
            self.decode_2d_line(true)?
        };

        let is_last_known_row =
            self.params.rows > 0 && self.rows_decoded + 1 == self.params.rows as u64;
        if matches!(outcome, RowOutcome::Clean | RowOutcome::IdenticalToPrev)
            && self.params.end_of_line
            && !is_last_known_row
        {
            let mut probe = self.bits;
            if probe.try_consume_eol() == EolProbe::NotEol {
                if outcome == RowOutcome::IdenticalToPrev {
                    self.cur_changes.clear();
                    self.cur_changes
                        .extend_from_slice(&self.ref_changes[..self.ref_real_len]);
                }
                outcome = RowOutcome::ExtraBitsBeforeEol;
            }
        }

        self.finalize_g3_row(outcome, decoded_any)
    }

    /// Common post-processing, EOL resynchronisation, and `damaged_rows_before_error`
    /// handling for Group 3 (1D and 2D) rows.
    fn finalize_g3_row(
        &mut self,
        outcome: RowOutcome,
        decoded_any: bool,
    ) -> Result<DecodeRowStatus, Error> {
        match outcome {
            RowOutcome::IdenticalToPrev => {
                self.consecutive_damaged = 0;
                self.last_row_was_damaged = false;
                self.rows_decoded += 1;
                Ok(DecodeRowStatus::IdenticalToPrev)
            }
            RowOutcome::Clean => {
                self.commit_cur_as_ref();
                self.consecutive_damaged = 0;
                self.last_row_was_damaged = false;
                self.rows_decoded += 1;
                Ok(DecodeRowStatus::Decoded)
            }
            RowOutcome::CleanEof => {
                self.finished = true;
                Ok(DecodeRowStatus::End)
            }
            RowOutcome::MidRowEof => {
                self.commit_cur_as_ref();
                self.rows_decoded += 1;
                self.finished = true;
                Ok(DecodeRowStatus::Decoded)
            }
            RowOutcome::PrematureEol
            | RowOutcome::Overshoot
            | RowOutcome::ExtraBitsBeforeEol
            | RowOutcome::InvalidCode => {
                if outcome == RowOutcome::PrematureEol {
                    self.eol_already_consumed = true;
                } else if self.params.end_of_line
                    || outcome == RowOutcome::InvalidCode
                    || outcome == RowOutcome::ExtraBitsBeforeEol
                {
                    if self.bits.resync_to_eol() {
                        self.eol_already_consumed = true;
                    } else {
                        self.finished = true;
                    }
                }

                self.consecutive_damaged = self.consecutive_damaged.saturating_add(1);
                if self.consecutive_damaged > self.params.damaged_rows_before_error {
                    self.finished = true;
                    return Ok(DecodeRowStatus::End);
                }

                let is_wrong_length = matches!(
                    outcome,
                    RowOutcome::PrematureEol
                        | RowOutcome::Overshoot
                        | RowOutcome::ExtraBitsBeforeEol
                );
                if is_wrong_length && decoded_any {
                    self.commit_cur_as_ref();
                } else if self.last_row_was_damaged || self.rows_decoded == 0 {
                    self.set_ref_all_white();
                }

                self.last_row_was_damaged = true;
                self.rows_decoded += 1;
                Ok(DecodeRowStatus::Decoded)
            }
        }
    }

    /// Decodes a single 1D-coded scanline into `self.cur_changes`.
    fn decode_1d_line(&mut self) -> (RowOutcome, bool) {
        let mut bits = self.bits;
        let cur_changes = &mut self.cur_changes;
        cur_changes.clear();
        let cols = self.params.columns as u64;
        let mut a0 = 0u64;
        let mut is_black = false;
        let mut decoded_any = false;

        let result = loop {
            if a0 >= cols {
                break (RowOutcome::Clean, decoded_any);
            }
            match read_run_1d(&mut bits, is_black, cols - a0) {
                RunResult::Ok(run) => {
                    decoded_any = true;
                    let next = a0.saturating_add(run);
                    if next > cols {
                        break (RowOutcome::Overshoot, true);
                    }
                    a0 = next;
                    if a0 < cols {
                        push_change(cur_changes, a0 as u32);
                    }
                    is_black = !is_black;
                }
                RunResult::Overflow => {
                    break (RowOutcome::Overshoot, true);
                }
                RunResult::Eol(partial) => {
                    if partial > 0 {
                        decoded_any = true;
                        a0 = a0.saturating_add(partial).min(cols);
                    }
                    if is_black && a0 < cols {
                        push_change(cur_changes, a0 as u32);
                    }
                    break (RowOutcome::PrematureEol, decoded_any);
                }
                RunResult::Eof(partial) => {
                    if !decoded_any && partial == 0 {
                        break (RowOutcome::CleanEof, false);
                    }
                    if partial > 0 {
                        a0 = a0.saturating_add(partial).min(cols);
                    }
                    if is_black && a0 < cols {
                        push_change(cur_changes, a0 as u32);
                    }
                    break (RowOutcome::MidRowEof, true);
                }
                RunResult::Invalid(partial) => {
                    if partial > 0 {
                        decoded_any = true;
                        a0 = a0.saturating_add(partial).min(cols);
                    }
                    if is_black && a0 < cols {
                        push_change(cur_changes, a0 as u32);
                    }
                    break (RowOutcome::InvalidCode, decoded_any);
                }
            }
        };

        self.bits = bits;
        result
    }

    /// Decodes a single 2D-coded scanline into `self.cur_changes` using `self.ref_changes`.
    fn decode_2d_line(&mut self, allow_eol_mid_row: bool) -> Result<(RowOutcome, bool), Error> {
        // Keep `BitReader`, `ref_changes`, and `cur_changes` in local variables/registers
        // so `cur_changes.push` cannot force reloads of `bits` or `ref_changes`.
        let mut bits = self.bits;
        let ref_changes = self.ref_changes.as_slice();
        let ref_real_len = self.ref_real_len;
        let cur_changes = &mut self.cur_changes;
        let cols_u64 = self.params.columns as u64;
        let cols_i64 = self.params.columns as i64;

        // Fast path: check if the row begins with a run of `V(0)` (`1`) bits.
        // If all `ref_real_len + 1` bits are `1`, the entire row is identical to `ref_changes`
        // and we avoid copying `ref_changes` into `cur_changes` completely.
        bits.refill();
        if bits.bits == 0 {
            self.bits = bits;
            return Ok((RowOutcome::CleanEof, false));
        }

        let mut a0: i64 = -1;
        let mut a0_is_black = false;
        let mut b_idx: usize = 0;
        let mut decoded_any = false;

        if (bits.buf as i64) < 0 {
            let mut copied_v0 = 0usize;
            let mut remaining = ref_real_len + 1;
            loop {
                let ones = (!bits.buf).leading_zeros().min(bits.bits) as usize;
                if ones >= remaining {
                    bits.consume(remaining as u32);
                    self.bits = bits;
                    return Ok((RowOutcome::IdenticalToPrev, true));
                }
                bits.consume(ones as u32);
                copied_v0 += ones;
                remaining -= ones;
                bits.refill();
                if bits.bits == 0 || (bits.buf as i64) >= 0 {
                    break;
                }
            }
            cur_changes.clear();
            cur_changes.extend_from_slice(&ref_changes[..copied_v0]);
            b_idx = copied_v0;
            a0 = ref_changes[copied_v0 - 1] as i64;
            a0_is_black = (copied_v0 & 1) != 0;
            decoded_any = true;
        } else {
            cur_changes.clear();
        }

        while a0 < cols_i64 {
            bits.refill();
            if bits.bits == 0 {
                self.bits = bits;
                if !decoded_any {
                    return Ok((RowOutcome::CleanEof, false));
                }
                if a0_is_black && a0 >= 0 {
                    push_change(cur_changes, a0 as u32);
                }
                return Ok((RowOutcome::MidRowEof, true));
            }

            // Advance `b_idx` to the first changing element on the reference line > `a0`.
            // Sentinel `columns > a0` guarantees termination within `ref_changes`.
            while (ref_changes[b_idx] as i64) <= a0 {
                b_idx += 1;
            }
            // `b1` must have opposite color to `a0`: even index = white->black, odd = black->white.
            let b1_idx = b_idx + usize::from((b_idx & 1) != usize::from(a0_is_black));

            // Fast path: burst of `V(0)` (`1` bits) copies transitions directly from `ref_changes`.
            if (bits.buf as i64) < 0 {
                decoded_any = true;
                let ones = (!bits.buf).leading_zeros().min(bits.bits) as usize;
                let rem = ref_real_len.saturating_sub(b1_idx);
                if ones > rem {
                    if rem > 0 {
                        cur_changes.extend_from_slice(&ref_changes[b1_idx..ref_real_len]);
                    }
                    bits.consume((rem + 1) as u32);
                    self.bits = bits;
                    return Ok((RowOutcome::Clean, true));
                } else {
                    cur_changes.extend_from_slice(&ref_changes[b1_idx..b1_idx + ones]);
                    bits.consume(ones as u32);
                    b_idx = b1_idx + ones;
                    a0 = ref_changes[b_idx - 1] as i64;
                    a0_is_black ^= (ones & 1) != 0;
                    continue;
                }
            }

            let entry = MODE_2D_TABLE[bits.peek(MODE_2D_TABLE_BITS)];
            let len = entry_2d_len(entry);
            if len == 0 {
                self.bits = bits;
                if a0_is_black && a0 >= 0 {
                    push_change(cur_changes, a0 as u32);
                }
                return Ok((RowOutcome::InvalidCode, decoded_any));
            }
            if len > bits.bits {
                self.bits = bits;
                if !decoded_any {
                    return Ok((RowOutcome::CleanEof, false));
                }
                if a0_is_black && a0 >= 0 {
                    push_change(cur_changes, a0 as u32);
                }
                return Ok((RowOutcome::MidRowEof, true));
            }

            match entry_2d_mode(entry) {
                MODE_PASS => {
                    bits.consume(4);
                    decoded_any = true;
                    let b2 = ref_changes[b1_idx + 1];
                    a0 = b2 as i64;
                }
                MODE_HORIZ => {
                    bits.consume(3);
                    decoded_any = true;
                    let start = if a0 < 0 { 0u64 } else { a0 as u64 };
                    let r1 = read_run_1d(&mut bits, a0_is_black, cols_u64 - start);
                    let len1 = match r1 {
                        RunResult::Ok(n) => n,
                        RunResult::Overflow => {
                            self.bits = bits;
                            return Ok((RowOutcome::Overshoot, true));
                        }
                        RunResult::Eol(partial) => {
                            let pos = start.saturating_add(partial).min(cols_u64);
                            if a0_is_black && pos < cols_u64 {
                                push_change(cur_changes, pos as u32);
                            }
                            self.bits = bits;
                            return Ok((RowOutcome::PrematureEol, true));
                        }
                        RunResult::Eof(partial) => {
                            let pos = start.saturating_add(partial).min(cols_u64);
                            if a0_is_black && pos < cols_u64 {
                                push_change(cur_changes, pos as u32);
                            }
                            self.bits = bits;
                            return Ok((RowOutcome::MidRowEof, true));
                        }
                        RunResult::Invalid(partial) => {
                            let pos = start.saturating_add(partial).min(cols_u64);
                            if a0_is_black && pos < cols_u64 {
                                push_change(cur_changes, pos as u32);
                            }
                            self.bits = bits;
                            return Ok((RowOutcome::InvalidCode, true));
                        }
                    };

                    let a1 = start.saturating_add(len1);
                    if a1 > cols_u64 {
                        self.bits = bits;
                        return Ok((RowOutcome::Overshoot, true));
                    }
                    if a1 < cols_u64 {
                        push_change(cur_changes, a1 as u32);
                    }

                    let r2 = read_run_1d(&mut bits, !a0_is_black, cols_u64 - a1);
                    let len2 = match r2 {
                        RunResult::Ok(n) => n,
                        RunResult::Overflow => {
                            self.bits = bits;
                            return Ok((RowOutcome::Overshoot, true));
                        }
                        RunResult::Eol(partial) => {
                            let pos = a1.saturating_add(partial).min(cols_u64);
                            if !a0_is_black && pos < cols_u64 {
                                push_change(cur_changes, pos as u32);
                            }
                            self.bits = bits;
                            return Ok((RowOutcome::PrematureEol, true));
                        }
                        RunResult::Eof(partial) => {
                            let pos = a1.saturating_add(partial).min(cols_u64);
                            if !a0_is_black && pos < cols_u64 {
                                push_change(cur_changes, pos as u32);
                            }
                            self.bits = bits;
                            return Ok((RowOutcome::MidRowEof, true));
                        }
                        RunResult::Invalid(partial) => {
                            let pos = a1.saturating_add(partial).min(cols_u64);
                            if !a0_is_black && pos < cols_u64 {
                                push_change(cur_changes, pos as u32);
                            }
                            self.bits = bits;
                            return Ok((RowOutcome::InvalidCode, true));
                        }
                    };

                    let a2 = a1.saturating_add(len2);
                    if a2 > cols_u64 {
                        self.bits = bits;
                        return Ok((RowOutcome::Overshoot, true));
                    }
                    if a2 < cols_u64 {
                        push_change(cur_changes, a2 as u32);
                    }
                    if len1 == 0 && len2 == 0 {
                        self.bits = bits;
                        return Ok((RowOutcome::InvalidCode, true));
                    }
                    a0 = a2 as i64;
                }
                mode @ (MODE_VR1 | MODE_VR2 | MODE_VR3 | MODE_VL1 | MODE_VL2 | MODE_VL3) => {
                    bits.consume(len);
                    decoded_any = true;
                    let delta: i64 = match mode {
                        MODE_VR1 => 1,
                        MODE_VR2 => 2,
                        MODE_VR3 => 3,
                        MODE_VL1 => -1,
                        MODE_VL2 => -2,
                        MODE_VL3 => -3,
                        _ => unreachable!(),
                    };
                    let b1 = ref_changes[b1_idx] as i64;
                    let a1 = b1 + delta;
                    if a1 <= a0 || a1 > cols_i64 {
                        self.bits = bits;
                        if a0_is_black && a0 >= 0 {
                            push_change(cur_changes, a0 as u32);
                        }
                        return Ok((RowOutcome::InvalidCode, true));
                    }
                    if a1 < cols_i64 {
                        push_change(cur_changes, a1 as u32);
                        a0 = a1;
                        a0_is_black = !a0_is_black;
                    } else {
                        self.bits = bits;
                        return Ok((RowOutcome::Clean, true));
                    }
                }
                MODE_EXT => {
                    let ext_bits = bits.peek(10) & 0x07;
                    bits.consume(10);
                    self.bits = bits;
                    if ext_bits == 0b111 {
                        self.finished = true;
                        return Err(Error::UnsupportedExtension);
                    }
                    if a0_is_black && a0 >= 0 {
                        push_change(cur_changes, a0 as u32);
                    }
                    return Ok((RowOutcome::InvalidCode, decoded_any));
                }
                MODE_EOL => {
                    bits.consume(12);
                    self.bits = bits;
                    if !allow_eol_mid_row && !decoded_any {
                        return Ok((RowOutcome::CleanEof, false));
                    }
                    if a0_is_black && a0 >= 0 {
                        push_change(cur_changes, a0 as u32);
                    }
                    return Ok((RowOutcome::PrematureEol, decoded_any));
                }
                MODE_FILL => {
                    bits.consume(12);
                    let found_eol = bits.skip_fill_to_eol();
                    self.bits = bits;
                    if !found_eol {
                        if !decoded_any {
                            return Ok((RowOutcome::CleanEof, false));
                        }
                        if a0_is_black && a0 >= 0 {
                            push_change(cur_changes, a0 as u32);
                        }
                        return Ok((RowOutcome::MidRowEof, true));
                    }
                    if !allow_eol_mid_row && !decoded_any {
                        return Ok((RowOutcome::CleanEof, false));
                    }
                    if a0_is_black && a0 >= 0 {
                        push_change(cur_changes, a0 as u32);
                    }
                    return Ok((RowOutcome::PrematureEol, decoded_any));
                }
                _ => unreachable!(),
            }
        }

        self.bits = bits;
        Ok((RowOutcome::Clean, decoded_any))
    }

    /// Appends 3 sentinel `columns` values to `self.cur_changes` and swaps it into `self.ref_changes`.
    #[inline]
    fn commit_cur_as_ref(&mut self) {
        let cols = self.params.columns;
        let real_len = self.cur_changes.len();
        self.cur_changes.push(cols);
        self.cur_changes.push(cols);
        self.cur_changes.push(cols);
        std::mem::swap(&mut self.ref_changes, &mut self.cur_changes);
        self.ref_real_len = real_len;
    }

    /// Replaces `self.ref_changes` with an all-white scanline.
    #[inline]
    fn set_ref_all_white(&mut self) {
        let cols = self.params.columns;
        self.ref_changes.clear();
        self.ref_changes.push(cols);
        self.ref_changes.push(cols);
        self.ref_changes.push(cols);
        self.ref_real_len = 0;
    }
}

/// Reads one 1D run length (zero or more make-up codes followed by one terminating code).
#[inline(always)]
fn read_run_1d(bits: &mut BitReader<'_>, is_black: bool, max_remaining: u64) -> RunResult {
    let mut total = 0u64;
    loop {
        bits.refill();
        if bits.bits == 0 {
            return RunResult::Eof(total);
        }
        let entry = if is_black {
            BLACK_TABLE[bits.peek(BLACK_TABLE_BITS)]
        } else {
            WHITE_TABLE[bits.peek(WHITE_TABLE_BITS)]
        };
        let len = entry_1d_len(entry);
        if len == 0 {
            return RunResult::Invalid(total);
        }
        if len > bits.bits {
            return RunResult::Eof(total);
        }
        match entry_1d_kind(entry) {
            KIND_TERMINATING => {
                bits.consume(len);
                total = total.saturating_add(entry_1d_payload(entry) as u64);
                return RunResult::Ok(total);
            }
            KIND_MAKEUP => {
                bits.consume(len);
                let add = (entry_1d_payload(entry) as u64) << 6;
                total = total.saturating_add(add);
                if total > max_remaining {
                    return RunResult::Overflow;
                }
            }
            KIND_EOL => {
                bits.consume(12);
                return RunResult::Eol(total);
            }
            KIND_FILL => {
                bits.consume(12);
                if bits.skip_fill_to_eol() {
                    return RunResult::Eol(total);
                }
                return RunResult::Eof(total);
            }
            _ => unreachable!(),
        }
    }
}

/// Appends a changing element at `pos`, cancelling out a zero-length transition if
/// `changes.last() == Some(&pos)` so `changes` stays strictly increasing.
#[inline(always)]
fn push_change(changes: &mut Vec<u32>, pos: u32) {
    if changes.last() == Some(&pos) {
        changes.pop();
    } else {
        changes.push(pos);
    }
}

/// Decodes the entire fax stream into a newly allocated byte buffer.
///
/// If `params.rows > 0`, the returned vector has exact length `params.rows * row_bytes`
/// (with any missing rows filled as white). Stops with [`Error::TooLarge`] instead of
/// exceeding `max_bytes`.
pub fn decode_all(data: &[u8], params: &Params, max_bytes: usize) -> Result<Vec<u8>, Error> {
    if params.columns == 0 {
        return Err(Error::InvalidColumns);
    }
    let row_bytes = params.columns.div_ceil(8) as usize;
    let white_byte = if params.black_is_1 { 0x00u8 } else { 0xFFu8 };
    let needs_pad_mask = !params.black_is_1 && (params.columns & 7) != 0;

    if params.rows > 0 {
        let total_bytes = (params.rows as usize)
            .checked_mul(row_bytes)
            .ok_or(Error::TooLarge)?;
        if total_bytes > max_bytes {
            return Err(Error::TooLarge);
        }

        let mut decoder = Decoder::new(data, params.clone(), u32::MAX)?;
        // Pre-initialize once to `white_byte` so all-white rows and missing rows require no fill.
        let mut out = vec![white_byte; total_bytes];
        let mut decoded_rows = 0usize;

        while decoded_rows < params.rows as usize {
            match decoder.decode_next_row_changes()? {
                DecodeRowStatus::End => break,
                DecodeRowStatus::Decoded => {
                    let off = decoded_rows * row_bytes;
                    decoder.render_current_row_onto_white(&mut out[off..off + row_bytes]);
                    decoded_rows += 1;
                }
                DecodeRowStatus::IdenticalToPrev => {
                    let off = decoded_rows * row_bytes;
                    if decoded_rows > 0 {
                        let prev = off - row_bytes;
                        if decoder.ref_real_len > 0 {
                            out.copy_within(prev..off, off);
                        } else if needs_pad_mask {
                            mask_trailing_bits(&mut out[off..off + row_bytes], params.columns);
                        }
                    } else if needs_pad_mask {
                        mask_trailing_bits(&mut out[0..row_bytes], params.columns);
                    }
                    decoded_rows += 1;
                }
            }
        }

        if needs_pad_mask && decoded_rows < params.rows as usize {
            let mask = 0xFFu8 << (8 - (params.columns & 7));
            for r in decoded_rows..params.rows as usize {
                out[r * row_bytes + row_bytes - 1] &= mask;
            }
        }
        return Ok(out);
    }

    // Unknown row count (`rows == 0`): grow dynamically while strictly respecting `max_bytes`.
    let mut decoder = Decoder::new(data, params.clone(), u32::MAX)?;
    let mut out = Vec::new();
    loop {
        let status = decoder.decode_next_row_changes()?;
        if status == DecodeRowStatus::End {
            break;
        }
        let new_len = out.len().checked_add(row_bytes).ok_or(Error::TooLarge)?;
        if new_len > max_bytes {
            return Err(Error::TooLarge);
        }
        if out.capacity() < new_len {
            let target_cap = new_len
                .max(out.capacity().saturating_mul(2))
                .min(max_bytes);
            out.reserve_exact(target_cap - out.len());
        }
        let start = out.len();
        out.resize(new_len, white_byte);
        match status {
            DecodeRowStatus::Decoded => {
                decoder.render_current_row_onto_white(&mut out[start..new_len]);
            }
            DecodeRowStatus::IdenticalToPrev => {
                if start > 0 && decoder.ref_real_len > 0 {
                    out.copy_within(start - row_bytes..start, start);
                } else if needs_pad_mask {
                    mask_trailing_bits(&mut out[start..new_len], params.columns);
                }
            }
            DecodeRowStatus::End => unreachable!(),
        }
    }

    Ok(out)
}
