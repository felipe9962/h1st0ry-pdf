//! Predictors undone fast: the PNG filters with the pixel to the left kept in registers.

use h1_core::filters::{PredictorParams, png_unfilter_row, tiff_unpredict_row};

/// Whether the rows come with a filter byte each.
pub fn is_png(p: &PredictorParams) -> bool {
    p.predictor > 2 && p.checked().is_some()
}

/// Undoes one PNG filter in place. `prev` is the row above, which is as long as `cur`: zeros above the
/// first one. Filters 0 and 1 do not look at it.
pub fn unfilter(filter: u8, bpp: usize, cur: &mut [u8], prev: &[u8]) {
    match (filter, bpp) {
        (0 | 5.., _) => {}
        (2, _) => {
            for (x, b) in cur.iter_mut().zip(prev) {
                *x = x.wrapping_add(*b);
            }
        }
        (_, 1) => with_left::<1>(filter, cur, prev),
        (_, 2) => with_left::<2>(filter, cur, prev),
        (_, 3) => with_left::<3>(filter, cur, prev),
        (_, 4) => with_left::<4>(filter, cur, prev),
        (_, 6) => with_left::<6>(filter, cur, prev),
        (_, 8) => with_left::<8>(filter, cur, prev),
        _ => png_unfilter_row(filter, bpp, cur, prev),
    }
}

fn with_left<const B: usize>(filter: u8, cur: &mut [u8], prev: &[u8]) {
    match filter {
        1 => {
            let mut a = [0u8; B];
            each::<B>(cur, |x| {
                for i in 0..B {
                    a[i] = a[i].wrapping_add(x[i]);
                }
                *x = a;
            });
        }
        3 => {
            let mut a = [0u8; B];
            each_with::<B>(cur, prev, |x, b| {
                for i in 0..B {
                    a[i] = x[i].wrapping_add(((a[i] as u16 + b[i] as u16) >> 1) as u8);
                }
                *x = a;
            });
        }
        _ => {
            let mut a = [0i16; B];
            let mut c = [0i16; B];
            each_with::<B>(cur, prev, |x, b| {
                for i in 0..B {
                    let b = b[i] as i16;
                    let v = x[i].wrapping_add(paeth(a[i], b, c[i]) as u8);
                    x[i] = v;
                    a[i] = v as i16;
                    c[i] = b;
                }
            });
        }
    }
}

/// Runs `f` on every pixel, the last of which may be cut.
#[inline(always)]
fn each<const B: usize>(cur: &mut [u8], mut f: impl FnMut(&mut [u8; B])) {
    let (px, rest) = cur.as_chunks_mut::<B>();
    px.iter_mut().for_each(&mut f);
    let mut end = [0u8; B];
    end[..rest.len()].copy_from_slice(rest);
    f(&mut end);
    rest.copy_from_slice(&end[..rest.len()]);
}

/// The same, with the pixel above.
#[inline(always)]
fn each_with<const B: usize>(cur: &mut [u8], prev: &[u8], mut f: impl FnMut(&mut [u8; B], &[u8; B])) {
    let (up, up_rest) = prev[..cur.len()].as_chunks::<B>();
    let (px, rest) = cur.as_chunks_mut::<B>();
    px.iter_mut().zip(up).for_each(|(x, b)| f(x, b));
    let (mut end, mut end_up) = ([0u8; B], [0u8; B]);
    end[..rest.len()].copy_from_slice(rest);
    end_up[..rest.len()].copy_from_slice(up_rest);
    f(&mut end, &end_up);
    rest.copy_from_slice(&end[..rest.len()]);
}

/// The one of `a`, `b` and `c` that is nearest to `a + b - c`, without the three distances: it is the
/// larger of `a` and `b` when `c` is low enough, the smaller when it is high enough, or else `c`.
#[inline(always)]
fn paeth(a: i16, b: i16, c: i16) -> i16 {
    let t = c * 3 - (a + b);
    let (lo, hi) = (a.min(b), a.max(b));
    let v = if hi <= t { lo } else { c };
    if t <= lo { hi } else { v }
}

/// Undoes a predictor of data already in memory, in place. Data that ends inside a row gives the part
/// of it that is there.
pub fn unpredict(mut data: Vec<u8>, p: &PredictorParams) -> Vec<u8> {
    let Some(p) = p.checked().filter(|p| p.predictor > 1) else { return data };
    let n = p.row_bytes();
    if p.predictor == 2 {
        data.chunks_mut(n).for_each(|r| tiff_unpredict_row(&p, r));
        return data;
    }
    // Decoded rows go to the front, over what has been read already.
    let bpp = p.bpp();
    let zeros = vec![0u8; n];
    let (mut from, mut to) = (0, 0);
    while from + 1 < data.len() {
        let filter = data[from];
        let len = n.min(data.len() - from - 1);
        data.copy_within(from + 1..from + 1 + len, to);
        let (done, cur) = data.split_at_mut(to);
        let prev = if to == 0 { &zeros[..] } else { &done[to - n..] };
        unfilter(filter, bpp, &mut cur[..len], &prev[..len]);
        from += 1 + len;
        to += len;
    }
    data.truncate(to);
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use h1_core::filters;

    #[test]
    fn paeth_is_the_nearest() {
        for a in 0..256i16 {
            for b in 0..256i16 {
                for c in 0..256i16 {
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    let want = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    };
                    assert_eq!(paeth(a, b, c), want, "{a} {b} {c}");
                }
            }
        }
    }

    #[test]
    fn like_the_reference() {
        let mut rng = crate::tests::Rng(7);
        for (colors, bpc) in [(1, 1), (1, 8), (2, 8), (3, 8), (4, 8), (1, 16), (3, 16), (4, 16), (5, 8), (3, 4)] {
            for columns in [1, 2, 5, 33] {
                for predictor in [1, 2, 3, 10, 15] {
                    let p = PredictorParams { predictor, colors, bpc, columns };
                    let row = p.row_bytes() + 1;
                    for len in [0, 1, row - 1, row, 3 * row + 1, 12 * row, 12 * row + row / 2] {
                        let mut data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
                        data.iter_mut().step_by(row).for_each(|b| *b %= 6);
                        let want = filters::unpredict(data.clone(), &p);
                        assert_eq!(unpredict(data, &p), want, "{p:?} {len}");
                    }
                }
            }
        }
    }
}
