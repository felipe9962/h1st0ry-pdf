//! Fast packed-bit scanline renderer from changing-element coordinates.

/// Renders a scanline defined by strictly increasing changing-element coordinates
/// `changes` (all strictly `< columns`; even indices transition white->black, odd indices
/// transition black->white) into `out` (1 bit per pixel, MSB first, padded with 0 bits).
///
/// Overwrites all `row_bytes` bytes of `out`.
#[inline]
pub(crate) fn render_changes(out: &mut [u8], changes: &[u32], columns: u32, black_is_1: bool) {
    let row_bytes = columns.div_ceil(8) as usize;
    let row = &mut out[..row_bytes];
    if black_is_1 {
        row.fill(0x00);
        paint_changes_onto_white::<true>(row, changes, columns);
    } else {
        row.fill(0xFF);
        paint_changes_onto_white::<false>(row, changes, columns);
    }
}

/// Paints black runs onto a row buffer that is already initialized to `white_byte`
/// (`0x00` if `black_is_1`, `0xFF` otherwise), and clears unused trailing padding bits.
#[inline]
pub(crate) fn render_changes_onto_white(
    out: &mut [u8],
    changes: &[u32],
    columns: u32,
    black_is_1: bool,
) {
    let row_bytes = columns.div_ceil(8) as usize;
    let row = &mut out[..row_bytes];
    if black_is_1 {
        paint_changes_onto_white::<true>(row, changes, columns);
    } else {
        paint_changes_onto_white::<false>(row, changes, columns);
    }
}

#[inline]
fn paint_changes_onto_white<const BLACK_IS_1: bool>(
    row: &mut [u8],
    changes: &[u32],
    columns: u32,
) {
    let black_byte = if BLACK_IS_1 { 0xFFu8 } else { 0x00u8 };
    let mut i = 0;
    let len = changes.len();
    while i < len {
        let start = changes[i];
        let end = if i + 1 < len { changes[i + 1] } else { columns };
        debug_assert!(start < end && end <= columns);
        paint_run::<BLACK_IS_1>(row, start, end, black_byte);
        i += 2;
    }

    if !BLACK_IS_1 {
        mask_trailing_bits(row, columns);
    }
}

#[inline(always)]
fn paint_run<const BLACK_IS_1: bool>(row: &mut [u8], start: u32, end: u32, black_byte: u8) {
    let start_byte = (start >> 3) as usize;
    let start_bit = start & 7;
    let end_last = end - 1;
    let end_byte = (end_last >> 3) as usize;
    let end_bit = (end_last & 7) + 1; // 1..=8 bits covered in `end_byte`

    let start_mask = 0xFFu8 >> start_bit;
    let end_mask = 0xFFu8 << (8 - end_bit);

    if start_byte == end_byte {
        let mask = start_mask & end_mask;
        if BLACK_IS_1 {
            row[start_byte] |= mask;
        } else {
            row[start_byte] &= !mask;
        }
        return;
    }

    let mut cur = start_byte;
    if start_bit != 0 {
        if BLACK_IS_1 {
            row[cur] |= start_mask;
        } else {
            row[cur] &= !start_mask;
        }
        cur += 1;
    }

    let full_end = if end_bit == 8 { end_byte + 1 } else { end_byte };
    if cur < full_end {
        let mid = &mut row[cur..full_end];
        if mid.len() <= 16 {
            for b in mid {
                *b = black_byte;
            }
        } else {
            mid.fill(black_byte);
        }
    }

    if end_bit != 8 {
        if BLACK_IS_1 {
            row[end_byte] |= end_mask;
        } else {
            row[end_byte] &= !end_mask;
        }
    }
}

#[inline(always)]
pub(crate) fn mask_trailing_bits(row: &mut [u8], columns: u32) {
    let rem = columns & 7;
    if rem != 0
        && let Some(last) = row.last_mut()
    {
        *last &= 0xFFu8 << (8 - rem);
    }
}
