//! Hand-made shapes for the ZapfDingbats glyphs that matter when no such font is installed: the marks
//! of check boxes and radio buttons, bullets, stars, circled digits and arrows. Each shape is designed
//! in a unit square and stretched to the bounding box the real glyph has.

use crate::faces;
use h1_core::geom::Matrix;
use h1_core::path::Path;
use std::f64::consts::{PI, TAU};

/// Advance widths of ZapfDingbats by code, thousandths of an em (0 = undefined code).
pub static DINGBATS_WIDTHS: [u16; 256] = {
    let mut t = [0u16; 256];
    let low: [u16; 95] = [
        278, 974, 961, 974, 980, 719, 789, 790, 791, 690, 960, 939, 549, 855, 911, 933, 911, 945, 974, 755, 846, 762,
        761, 571, 677, 763, 760, 759, 754, 494, 552, 537, 577, 692, 786, 788, 788, 790, 793, 794, 816, 823, 789, 841,
        823, 833, 816, 831, 923, 744, 723, 749, 790, 792, 695, 776, 768, 792, 759, 707, 708, 682, 701, 826, 815, 789,
        789, 707, 687, 696, 689, 786, 787, 713, 791, 785, 791, 873, 761, 762, 762, 759, 759, 892, 892, 788, 784, 438,
        138, 277, 415, 392, 392, 668, 668,
    ];
    let high: [u16; 94] = [
        732, 544, 544, 910, 667, 760, 760, 776, 595, 694, 626, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788,
        788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788,
        788, 788, 788, 788, 788, 788, 788, 894, 838, 1016, 458, 748, 924, 748, 918, 927, 928, 928, 834, 873, 828, 924,
        924, 917, 930, 931, 463, 883, 836, 836, 867, 867, 696, 696, 874, 0, 874, 760, 946, 771, 865, 771, 888, 967,
        888, 831, 873, 927, 970, 918,
    ];
    let mut i = 0;
    while i < low.len() {
        t[32 + i] = low[i];
        i += 1;
    }
    i = 0;
    while i < high.len() {
        t[0xa1 + i] = high[i];
        i += 1;
    }
    t
};

/// Advance widths of Symbol by code, thousandths of an em (0 = undefined code).
pub static SYMBOL_WIDTHS: [u16; 256] = {
    let mut t = [0u16; 256];
    let low: [u16; 95] = [
        250, 333, 713, 500, 549, 833, 778, 439, 333, 333, 500, 549, 250, 549, 250, 278, 500, 500, 500, 500, 500, 500,
        500, 500, 500, 500, 278, 278, 549, 549, 549, 444, 549, 722, 667, 722, 612, 611, 763, 603, 722, 333, 631, 722,
        686, 889, 722, 722, 768, 741, 556, 592, 611, 690, 439, 768, 645, 795, 611, 333, 863, 333, 658, 500, 500, 631,
        549, 549, 494, 439, 521, 411, 603, 329, 603, 549, 549, 576, 521, 549, 549, 521, 549, 603, 439, 576, 713, 686,
        493, 686, 494, 480, 200, 480, 549,
    ];
    let high: [u16; 95] = [
        750, 620, 247, 549, 167, 713, 500, 753, 753, 753, 753, 1042, 987, 603, 987, 603, 400, 549, 411, 549, 549, 713,
        494, 460, 549, 549, 549, 549, 1000, 603, 1000, 658, 823, 686, 795, 987, 768, 768, 823, 768, 768, 713, 713, 713,
        713, 713, 713, 713, 768, 713, 790, 790, 890, 823, 549, 250, 713, 603, 603, 1042, 987, 603, 987, 603, 494, 329,
        790, 790, 786, 713, 384, 384, 384, 384, 384, 384, 494, 494, 494, 494, 790, 329, 274, 686, 686, 686, 384, 384,
        384, 384, 384, 384, 494, 494, 494,
    ];
    let mut i = 0;
    while i < 95 {
        t[32 + i] = low[i];
        t[0xa0 + i] = high[i];
        i += 1;
    }
    t
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Check { heavy: bool },
    Cross { heavy: bool },
    Plus,
    LatinCross,
    /// Star polygon: points and inner radius as a percentage of the outer one.
    Star(u8, u8),
    HollowStar(u8, u8),
    StarInDisc,
    /// Strokes through the centre.
    Asterisk(u8),
    Disc,
    Ring,
    Square,
    HollowSquare,
    TriangleUp,
    TriangleDown,
    Diamond,
    FourDiamonds,
    HalfDisc,
    /// Number inside a ring or knocked out of a disc.
    Digit { value: u8, negative: bool },
    /// Arrow turned by this many eighths of a turn, counterclockwise.
    Arrow(i8),
}

fn shape(code: u8) -> Option<(Shape, [i16; 4])> {
    use Shape::*;
    let round = [35, -14, 754, 706];
    Some(match code {
        0x33 => (Check { heavy: false }, [34, -14, 721, 706]),
        0x34 => (Check { heavy: true }, [36, -14, 811, 706]),
        0x35 => (Cross { heavy: false }, [35, 0, 727, 692]),
        0x36 => (Cross { heavy: true }, [35, 0, 727, 692]),
        0x37 => (Cross { heavy: false }, [0, -69, 572, 660]),
        0x38 => (Cross { heavy: true }, [36, -14, 642, 705]),
        0x39..=0x3c => (Plus, [35, 0, 726, 691]),
        0x3d..=0x3f => (LatinCross, [35, 0, 480, 691]),
        0x40 => (Plus, [35, 96, 542, 595]),
        0x41 => (Star(6, 58), [35, -14, 657, 702]),
        0x42..=0x45 => (Plus, [35, -14, 753, 705]),
        0x46 => (Star(4, 35), [35, -13, 759, 705]),
        0x47 => (HollowStar(4, 35), [35, -14, 759, 705]),
        0x48 => (Star(5, 38), [35, -13, 782, 707]),
        0x49 => (HollowStar(5, 38), [35, 2, 787, 719]),
        0x4a => (StarInDisc, [35, -13, 754, 706]),
        0x4b..=0x50 => (Star(5, 38), [35, -13, 800, 706]),
        0x51 | 0x52 => (Asterisk(6), [35, 0, 700, 691]),
        0x53 => (Asterisk(8), [35, 0, 714, 691]),
        0x54 | 0x55 => (Star(8, 45), [35, -14, 757, 706]),
        0x56 => (Star(6, 50), [35, -16, 661, 706]),
        0x57 | 0x58 => (Star(8, 55), [35, -7, 738, 698]),
        0x59 => (Star(12, 60), [35, -1, 757, 720]),
        0x5a => (Asterisk(16), [35, 0, 725, 693]),
        0x5b..=0x63 => (Asterisk(6), [35, -14, 680, 706]),
        0x64..=0x66 => (Asterisk(6), [35, 0, 655, 688]),
        0x67..=0x6b => (Asterisk(8), [35, -14, 752, 704]),
        0x6c => (Disc, [35, -14, 757, 708]),
        0x6d => (Ring, [35, -13, 838, 705]),
        0x6e => (Square, [35, 0, 726, 691]),
        0x6f..=0x72 => (HollowSquare, [35, 0, 727, 691]),
        0x73 => (TriangleUp, [35, 0, 858, 706]),
        0x74 => (TriangleDown, [35, -14, 858, 691]),
        0x75 => (Diamond, [35, -14, 754, 705]),
        0x76 => (FourDiamonds, [35, -14, 749, 705]),
        0x77 => (HalfDisc, [35, -14, 403, 705]),
        0x78 => (Square, [35, 0, 104, 691]),
        0x79 => (Square, [35, 0, 242, 691]),
        0x7a => (Square, [35, 0, 380, 691]),
        0xac..=0xd3 => {
            let i = code - 0xac;
            (Digit { value: i % 10 + 1, negative: i / 10 % 2 == 1 }, round)
        }
        0xd8 => (Arrow(-1), [35, 94, 698, 597]),
        0xda => (Arrow(1), [35, 94, 698, 597]),
        0xd4 | 0xd9 | 0xdb..=0xef | 0xf1..=0xfe => {
            let w = DINGBATS_WIDTHS.get(usize::from(code)).copied().unwrap_or(0) as i16;
            (Arrow(0), [35, 120, w - 35, 570])
        }
        _ => return None,
    })
}

/// True when there is a drawing for this ZapfDingbats code.
pub fn has(code: u8) -> bool {
    shape(code).is_some()
}

/// Outline in ems, filled with the nonzero rule.
pub fn outline(code: u8) -> Option<Path> {
    let (shape, b) = shape(code)?;
    let unit = draw(shape);
    let [x0, y0, x1, y1] = b.map(|v| f64::from(v) / 1000.0);
    let mut p = Path::new();
    p.append(&unit, &Matrix::new(x1 - x0, 0.0, 0.0, y1 - y0, x0, y0));
    Some(p)
}

fn polygon(p: &mut Path, points: impl IntoIterator<Item = (f64, f64)>) {
    let mut it = points.into_iter();
    if let Some((x, y)) = it.next() {
        p.move_to(x, y);
        it.for_each(|(x, y)| p.line_to(x, y));
        p.close();
    }
}

/// Circle around the centre of the unit square, counterclockwise unless `reversed`.
fn circle(p: &mut Path, r: f64, reversed: bool) {
    let k = 0.552_284_75 * r;
    let s = if reversed { -1.0 } else { 1.0 };
    let c = 0.5;
    p.move_to(c + r, c);
    p.cubic_to(c + r, c + s * k, c + k, c + s * r, c, c + s * r);
    p.cubic_to(c - k, c + s * r, c - r, c + s * k, c - r, c);
    p.cubic_to(c - r, c - s * k, c - k, c - s * r, c, c - s * r);
    p.cubic_to(c + k, c - s * r, c + r, c - s * k, c + r, c);
    p.close();
}

fn star(p: &mut Path, points: u8, inner: f64, r: f64, reversed: bool) {
    let n = 2 * usize::from(points.max(2));
    polygon(
        p,
        (0..n).map(|i| {
            let i = if reversed { n - i } else { i };
            let a = PI / 2.0 + TAU * i as f64 / n as f64;
            let r = if i % 2 == 0 { r } else { r * inner };
            (0.5 + r * a.cos(), 0.5 + r * a.sin())
        }),
    );
}

fn bar(p: &mut Path, angle: f64, length: f64, thickness: f64) {
    let (s, c) = angle.sin_cos();
    let (l, t) = (length / 2.0, thickness / 2.0);
    polygon(p, [(-l, -t), (l, -t), (l, t), (-l, t)].map(|(x, y)| (0.5 + x * c - y * s, 0.5 + x * s + y * c)));
}

fn draw(shape: Shape) -> Path {
    let mut p = Path::new();
    match shape {
        Shape::Check { heavy: true } => {
            p.move_to(0.0, 0.36);
            p.cubic_to(0.05, 0.45, 0.15, 0.5, 0.21, 0.44);
            p.cubic_to(0.26, 0.39, 0.29, 0.31, 0.32, 0.25);
            p.cubic_to(0.47, 0.55, 0.67, 0.8, 0.98, 1.0);
            p.line_to(1.0, 0.97);
            p.cubic_to(0.74, 0.72, 0.54, 0.42, 0.4, 0.07);
            p.cubic_to(0.35, -0.02, 0.25, -0.02, 0.21, 0.07);
            p.cubic_to(0.16, 0.2, 0.1, 0.3, 0.0, 0.36);
            p.close();
        }
        Shape::Check { heavy: false } => {
            p.move_to(0.0, 0.33);
            p.cubic_to(0.06, 0.4, 0.13, 0.42, 0.18, 0.36);
            p.cubic_to(0.22, 0.31, 0.25, 0.24, 0.28, 0.17);
            p.cubic_to(0.45, 0.5, 0.68, 0.79, 0.99, 1.0);
            p.line_to(1.0, 0.98);
            p.cubic_to(0.72, 0.72, 0.5, 0.4, 0.34, 0.02);
            p.cubic_to(0.31, 0.0, 0.26, 0.0, 0.23, 0.02);
            p.cubic_to(0.18, 0.15, 0.1, 0.27, 0.0, 0.33);
            p.close();
        }
        Shape::Cross { heavy } => {
            let t = if heavy { 0.2 } else { 0.09 };
            polygon(
                &mut p,
                [
                    (0.0, t),
                    (t, 0.0),
                    (0.5, 0.5 - t),
                    (1.0 - t, 0.0),
                    (1.0, t),
                    (0.5 + t, 0.5),
                    (1.0, 1.0 - t),
                    (1.0 - t, 1.0),
                    (0.5, 0.5 + t),
                    (t, 1.0),
                    (0.0, 1.0 - t),
                    (0.5 - t, 0.5),
                ],
            );
        }
        Shape::Plus => {
            bar(&mut p, 0.0, 1.0, 0.3);
            bar(&mut p, PI / 2.0, 1.0, 0.3);
        }
        Shape::LatinCross => {
            polygon(&mut p, [(0.38, 0.0), (0.62, 0.0), (0.62, 1.0), (0.38, 1.0)]);
            polygon(&mut p, [(0.0, 0.62), (1.0, 0.62), (1.0, 0.78), (0.0, 0.78)]);
        }
        Shape::Star(n, inner) => star(&mut p, n, f64::from(inner) / 100.0, 0.5, false),
        Shape::HollowStar(n, inner) => {
            star(&mut p, n, f64::from(inner) / 100.0, 0.5, false);
            star(&mut p, n, f64::from(inner) / 100.0, 0.36, true);
        }
        Shape::StarInDisc => {
            circle(&mut p, 0.5, false);
            star(&mut p, 5, 0.38, 0.42, true);
        }
        Shape::Asterisk(arms) => {
            let half = arms.max(2) / 2;
            for i in 0..half {
                bar(&mut p, PI / 2.0 + PI * f64::from(i) / f64::from(half), 1.0, 0.7 / f64::from(arms.max(2)));
            }
        }
        Shape::Disc => circle(&mut p, 0.5, false),
        Shape::Ring => {
            circle(&mut p, 0.5, false);
            circle(&mut p, 0.41, true);
        }
        Shape::Square => p.rect(0.0, 0.0, 1.0, 1.0),
        Shape::HollowSquare => {
            polygon(&mut p, [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]);
            polygon(&mut p, [(0.08, 0.08), (0.08, 0.92), (0.92, 0.92), (0.92, 0.08)]);
        }
        Shape::TriangleUp => polygon(&mut p, [(0.0, 0.0), (1.0, 0.0), (0.5, 1.0)]),
        Shape::TriangleDown => polygon(&mut p, [(0.0, 1.0), (0.5, 0.0), (1.0, 1.0)]),
        Shape::Diamond => polygon(&mut p, [(0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.0, 0.5)]),
        Shape::FourDiamonds => {
            for (x, y) in [(0.5, 0.0), (0.75, 0.25), (0.5, 0.5), (0.25, 0.25)] {
                polygon(&mut p, [(x, y + 0.02), (x + 0.23, y + 0.25), (x, y + 0.48), (x - 0.23, y + 0.25)]);
            }
        }
        Shape::HalfDisc => {
            p.move_to(0.0, 0.0);
            p.cubic_to(0.55, 0.0, 1.0, 0.224, 1.0, 0.5);
            p.cubic_to(1.0, 0.776, 0.55, 1.0, 0.0, 1.0);
            p.close();
        }
        Shape::Digit { value, negative } => {
            // TrueType outlines run clockwise: against the disc they cut a hole, inside the ring they fill.
            circle(&mut p, 0.5, false);
            if !negative {
                circle(&mut p, 0.45, true);
            }
            let text: &[u32] = if value >= 10 { &[0x31, 0x30] } else { &[0x30 + value as u32] };
            let scale = if value >= 10 { 0.62 } else { 0.8 };
            let mut pen = 0.5 - scale * 0.556 * text.len() as f64 / 2.0;
            for u in text {
                if let Some(o) = faces::sans_outline(*u) {
                    p.append(&o, &Matrix::new(scale, 0.0, 0.0, scale, pen, 0.5 - scale * 0.345));
                }
                pen += scale * 0.556;
            }
        }
        Shape::Arrow(eighths) => {
            let (s, c) = (f64::from(eighths) * PI / 4.0).sin_cos();
            let body = [(0.0, 0.36), (0.55, 0.36), (0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.55, 0.64), (0.0, 0.64)];
            polygon(
                &mut p,
                body.map(|(x, y)| {
                    let (x, y) = (x - 0.5, y - 0.5);
                    (0.5 + x * c - y * s, 0.5 + x * s + y * c)
                }),
            );
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_fill_their_boxes() {
        let mut drawn = 0;
        for code in 0..=255u8 {
            let Some((_, b)) = shape(code) else { continue };
            drawn += 1;
            let r = outline(code).unwrap().bounds();
            let em = b.map(|v| f64::from(v) / 1000.0);
            // Curve control points and turned arrows may stick out a little.
            assert!(r.x0 > em[0] - 0.1 && r.x1 < em[2] + 0.1 && r.y0 > em[1] - 0.12 && r.y1 < em[3] + 0.12, "{code:#x} {r:?}");
            assert!(r.width() > 0.05 && r.height() > 0.2, "{code:#x} {r:?}");
        }
        assert!(drawn > 130);
        for code in b"348lnuH" {
            assert!(has(*code));
        }
        assert!(!has(b' ') && !has(0));
    }

    #[test]
    fn widths() {
        assert_eq!((DINGBATS_WIDTHS[0x34], DINGBATS_WIDTHS[0x6e], DINGBATS_WIDTHS[0xfe]), (846, 761, 918));
        assert_eq!((SYMBOL_WIDTHS[0x61], SYMBOL_WIDTHS[0x57], SYMBOL_WIDTHS[0xb7], SYMBOL_WIDTHS[0xfe]), (631, 768, 460, 494));
        let defined = |t: &[u16; 256], names: &[&str; 256]| {
            (0..256).all(|i| (t[i] != 0) == !names[i].is_empty())
        };
        assert!(defined(&DINGBATS_WIDTHS, &crate::data::ZAPF_DINGBATS));
        // The apple has a width but no code.
        assert_eq!((SYMBOL_WIDTHS[0xf0], crate::data::SYMBOL[0xf0]), (790, ""));
        assert!((0..256).all(|i| i == 0xf0 || (SYMBOL_WIDTHS[i] != 0) == !crate::data::SYMBOL[i].is_empty()));
    }
}
