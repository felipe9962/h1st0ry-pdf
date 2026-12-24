//! Separable fixed-point integer IDCT (8x8 and reduced WxH for W, H in {1, 2, 4, 8}).
//!
//! Uses 12-bit fractional fixed-point constants (SHIFT = 12) with 2 intermediate fractional
//! bits in the 8-bit path (PASS1_BITS = 2). All intermediates are clamped to `i16` between
//! passes, guaranteeing zero `i32` overflow even on worst-case hostile coefficients.

const SHIFT: u32 = 12;

// 8-point 1D IDCT constants (scaled by 2^12):
// Even rotation: sqrt(2) * cos(6*pi/16), sqrt(2) * (cos(2*pi/16) - cos(6*pi/16)),
//                sqrt(2) * (cos(2*pi/16) + cos(6*pi/16))
const C_E_Z: i32 = 2217;
const C_E_2: i32 = 3135;
const C_E_6: i32 = 7568;

// Odd direct constants: sqrt(2) * cos(m * pi / 16) * 2^12
const K1: i32 = 5681;
const K3: i32 = 4816;
const K5: i32 = 3218;
const K7: i32 = 1130;

// 4-point box-averaged 1D IDCT constants (exact 2-pixel average of 8-point IDCT, * 2^12)
const M4_E2: i32 = 3784;
const M4_E6: i32 = 1567;
const M4_O0_1: i32 = 5249;
const M4_O0_3: i32 = 1843;
const M4_O0_5: i32 = -1232;
const M4_O0_7: i32 = -1044;
const M4_O1_1: i32 = 2174;
const M4_O1_3: i32 = -4450;
const M4_O1_5: i32 = 2973;
const M4_O1_7: i32 = -432;

// 2-point box-averaged 1D IDCT constants (exact 4-pixel average of 8-point IDCT, * 2^12)
const A2_1: i32 = 3711;
const A2_3: i32 = -1303;
const A2_5: i32 = 871;
const A2_7: i32 = -738;

#[inline(always)]
fn clamp_i16(v: i32) -> i16 {
    v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

#[inline(always)]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline(always)]
fn dc_to_u8(dc: i16, precision_12: bool) -> u8 {
    let val = if precision_12 {
        ((i32::from(dc) + 64) >> 7) + 128
    } else {
        ((i32::from(dc) + 4) >> 3) + 128
    };
    clamp_u8(val)
}

/// Runs a `block_w x block_h` IDCT (`block_w`, `block_h` in `{1, 2, 4, 8}`) on dequantized
/// natural-order `coeffs` and writes the pixels to `out` with row stride `stride`.
#[inline]
pub fn idct_block(
    coeffs: &[i16; 64],
    block_w: usize,
    block_h: usize,
    dc_only: bool,
    precision_12: bool,
    out: &mut [u8],
    stride: usize,
) {
    if dc_only || (block_w == 1 && block_h == 1) {
        let v = dc_to_u8(coeffs[0], precision_12);
        for r in 0..block_h {
            let row = &mut out[r * stride..r * stride + block_w];
            row.fill(v);
        }
        return;
    }

    if block_w == 8 && block_h == 8 && !precision_12 {
        idct_8x8_8bit(coeffs, out, stride);
        return;
    }

    idct_general(coeffs, block_w, block_h, precision_12, out, stride);
}

/// Fast-path 8x8 8-bit integer IDCT with zero-row skipping and SIMD-friendly column pass.
#[inline]
fn idct_8x8_8bit(coeffs: &[i16; 64], out: &mut [u8], stride: usize) {
    let mut tmp = [0i16; 64];

    // Pass 1: 1D IDCT on rows (keeping PASS1_BITS = 2 fractional bits -> shift by SHIFT - 2 = 10).
    const ROW_SHIFT: u32 = SHIFT - 2;
    const ROW_RND: i32 = 1 << (ROW_SHIFT - 1);

    for r in 0..8 {
        let base = r * 8;
        let x0 = i32::from(coeffs[base]);
        let x1 = i32::from(coeffs[base + 1]);
        let x2 = i32::from(coeffs[base + 2]);
        let x3 = i32::from(coeffs[base + 3]);
        let x4 = i32::from(coeffs[base + 4]);
        let x5 = i32::from(coeffs[base + 5]);
        let x6 = i32::from(coeffs[base + 6]);
        let x7 = i32::from(coeffs[base + 7]);

        if (x1 | x2 | x3 | x4 | x5 | x6 | x7) == 0 {
            if x0 != 0 {
                let dc = clamp_i16(x0 << 2);
                tmp[base..base + 8].fill(dc);
            }
            continue;
        }

        let t10 = (x0 + x4) << SHIFT;
        let t11 = (x0 - x4) << SHIFT;
        let ze = (x2 + x6) * C_E_Z;
        let t12 = ze + x2 * C_E_2;
        let t13 = ze - x6 * C_E_6;
        let e0 = t10 + t12;
        let e3 = t10 - t12;
        let e1 = t11 + t13;
        let e2 = t11 - t13;

        let o0 = K1 * x1 + K3 * x3 + K5 * x5 + K7 * x7;
        let o1 = K3 * x1 - K7 * x3 - K1 * x5 - K5 * x7;
        let o2 = K5 * x1 - K1 * x3 + K7 * x5 + K3 * x7;
        let o3 = K7 * x1 - K5 * x3 + K3 * x5 - K1 * x7;

        tmp[base] = clamp_i16((e0 + o0 + ROW_RND) >> ROW_SHIFT);
        tmp[base + 1] = clamp_i16((e1 + o1 + ROW_RND) >> ROW_SHIFT);
        tmp[base + 2] = clamp_i16((e2 + o2 + ROW_RND) >> ROW_SHIFT);
        tmp[base + 3] = clamp_i16((e3 + o3 + ROW_RND) >> ROW_SHIFT);
        tmp[base + 4] = clamp_i16((e3 - o3 + ROW_RND) >> ROW_SHIFT);
        tmp[base + 5] = clamp_i16((e2 - o2 + ROW_RND) >> ROW_SHIFT);
        tmp[base + 6] = clamp_i16((e1 - o1 + ROW_RND) >> ROW_SHIFT);
        tmp[base + 7] = clamp_i16((e0 - o0 + ROW_RND) >> ROW_SHIFT);
    }

    // Pass 2: 1D IDCT on all 8 columns simultaneously (contiguous loads & stores for SIMD).
    const COL_SHIFT: u32 = SHIFT + 5;
    const COL_RND: i32 = 1 << (COL_SHIFT - 1);

    let r0 = &tmp[0..8];
    let r1 = &tmp[8..16];
    let r2 = &tmp[16..24];
    let r3 = &tmp[24..32];
    let r4 = &tmp[32..40];
    let r5 = &tmp[40..48];
    let r6 = &tmp[48..56];
    let r7 = &tmp[56..64];

    let mut out_rows = [[0u8; 8]; 8];
    for c in 0..8 {
        let x0 = i32::from(r0[c]);
        let x1 = i32::from(r1[c]);
        let x2 = i32::from(r2[c]);
        let x3 = i32::from(r3[c]);
        let x4 = i32::from(r4[c]);
        let x5 = i32::from(r5[c]);
        let x6 = i32::from(r6[c]);
        let x7 = i32::from(r7[c]);

        let t10 = (x0 + x4) << SHIFT;
        let t11 = (x0 - x4) << SHIFT;
        let ze = (x2 + x6) * C_E_Z;
        let t12 = ze + x2 * C_E_2;
        let t13 = ze - x6 * C_E_6;
        let e0 = t10 + t12;
        let e3 = t10 - t12;
        let e1 = t11 + t13;
        let e2 = t11 - t13;

        let o0 = K1 * x1 + K3 * x3 + K5 * x5 + K7 * x7;
        let o1 = K3 * x1 - K7 * x3 - K1 * x5 - K5 * x7;
        let o2 = K5 * x1 - K1 * x3 + K7 * x5 + K3 * x7;
        let o3 = K7 * x1 - K5 * x3 + K3 * x5 - K1 * x7;

        out_rows[0][c] = clamp_u8(((e0 + o0 + COL_RND) >> COL_SHIFT) + 128);
        out_rows[1][c] = clamp_u8(((e1 + o1 + COL_RND) >> COL_SHIFT) + 128);
        out_rows[2][c] = clamp_u8(((e2 + o2 + COL_RND) >> COL_SHIFT) + 128);
        out_rows[3][c] = clamp_u8(((e3 + o3 + COL_RND) >> COL_SHIFT) + 128);
        out_rows[4][c] = clamp_u8(((e3 - o3 + COL_RND) >> COL_SHIFT) + 128);
        out_rows[5][c] = clamp_u8(((e2 - o2 + COL_RND) >> COL_SHIFT) + 128);
        out_rows[6][c] = clamp_u8(((e1 - o1 + COL_RND) >> COL_SHIFT) + 128);
        out_rows[7][c] = clamp_u8(((e0 - o0 + COL_RND) >> COL_SHIFT) + 128);
    }

    for (r, src_row) in out_rows.iter().enumerate() {
        out[r * stride..r * stride + 8].copy_from_slice(src_row);
    }
}

#[inline(always)]
fn idct_1d_into(x: [i32; 8], n: usize, shift: u32, dst: &mut [i32; 8]) {
    let rnd = 1i32 << (shift - 1);
    match n {
        1 => {
            dst[0] = ((x[0] << SHIFT) + rnd) >> shift;
        }
        2 => {
            let e0 = x[0] << SHIFT;
            let o0 = A2_1 * x[1] + A2_3 * x[3] + A2_5 * x[5] + A2_7 * x[7];
            dst[0] = (e0 + o0 + rnd) >> shift;
            dst[1] = (e0 - o0 + rnd) >> shift;
        }
        4 => {
            let z2 = M4_E2 * x[2] - M4_E6 * x[6];
            let e0 = (x[0] << SHIFT) + z2;
            let e1 = (x[0] << SHIFT) - z2;
            let o0 = M4_O0_1 * x[1] + M4_O0_3 * x[3] + M4_O0_5 * x[5] + M4_O0_7 * x[7];
            let o1 = M4_O1_1 * x[1] + M4_O1_3 * x[3] + M4_O1_5 * x[5] + M4_O1_7 * x[7];
            dst[0] = (e0 + o0 + rnd) >> shift;
            dst[1] = (e1 + o1 + rnd) >> shift;
            dst[2] = (e1 - o1 + rnd) >> shift;
            dst[3] = (e0 - o0 + rnd) >> shift;
        }
        _ => {
            let t10 = (x[0] + x[4]) << SHIFT;
            let t11 = (x[0] - x[4]) << SHIFT;
            let ze = (x[2] + x[6]) * C_E_Z;
            let t12 = ze + x[2] * C_E_2;
            let t13 = ze - x[6] * C_E_6;
            let e0 = t10 + t12;
            let e3 = t10 - t12;
            let e1 = t11 + t13;
            let e2 = t11 - t13;

            let o0 = K1 * x[1] + K3 * x[3] + K5 * x[5] + K7 * x[7];
            let o1 = K3 * x[1] - K7 * x[3] - K1 * x[5] - K5 * x[7];
            let o2 = K5 * x[1] - K1 * x[3] + K7 * x[5] + K3 * x[7];
            let o3 = K7 * x[1] - K5 * x[3] + K3 * x[5] - K1 * x[7];

            dst[0] = (e0 + o0 + rnd) >> shift;
            dst[1] = (e1 + o1 + rnd) >> shift;
            dst[2] = (e2 + o2 + rnd) >> shift;
            dst[3] = (e3 + o3 + rnd) >> shift;
            dst[4] = (e3 - o3 + rnd) >> shift;
            dst[5] = (e2 - o2 + rnd) >> shift;
            dst[6] = (e1 - o1 + rnd) >> shift;
            dst[7] = (e0 - o0 + rnd) >> shift;
        }
    }
}

/// General separable `block_w x block_h` IDCT (for reduced scale_denom and/or 12-bit precision).
fn idct_general(
    coeffs: &[i16; 64],
    block_w: usize,
    block_h: usize,
    precision_12: bool,
    out: &mut [u8],
    stride: usize,
) {
    let row_shift = if precision_12 { SHIFT } else { SHIFT - 2 };
    let col_shift = if precision_12 { SHIFT + 7 } else { SHIFT + 5 };

    let mut tmp = [[0i16; 8]; 8];
    let mut row_out = [0i32; 8];

    // Skip rows that have zero contribution to the column pass for reduced block_h.
    for (r, tmp_row) in tmp.iter_mut().enumerate() {
        if (block_h == 1 && r != 0)
            || (block_h == 2 && matches!(r, 2 | 4 | 6))
            || (block_h == 4 && r == 4)
        {
            continue;
        }
        let base = r * 8;
        let row = [
            i32::from(coeffs[base]),
            i32::from(coeffs[base + 1]),
            i32::from(coeffs[base + 2]),
            i32::from(coeffs[base + 3]),
            i32::from(coeffs[base + 4]),
            i32::from(coeffs[base + 5]),
            i32::from(coeffs[base + 6]),
            i32::from(coeffs[base + 7]),
        ];
        if (row[0] | row[1] | row[2] | row[3] | row[4] | row[5] | row[6] | row[7]) == 0 {
            continue;
        }
        idct_1d_into(row, block_w, row_shift, &mut row_out);
        for (dst, &val) in tmp_row[..block_w].iter_mut().zip(&row_out[..block_w]) {
            *dst = clamp_i16(val);
        }
    }

    let mut col_out = [0i32; 8];
    for c in 0..block_w {
        let col = [
            i32::from(tmp[0][c]),
            i32::from(tmp[1][c]),
            i32::from(tmp[2][c]),
            i32::from(tmp[3][c]),
            i32::from(tmp[4][c]),
            i32::from(tmp[5][c]),
            i32::from(tmp[6][c]),
            i32::from(tmp[7][c]),
        ];
        idct_1d_into(col, block_h, col_shift, &mut col_out);
        for r in 0..block_h {
            out[r * stride + c] = clamp_u8(col_out[r] + 128);
        }
    }
}
