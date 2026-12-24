//! Hand-made shapes for the characters of the Symbol font that the built-in faces lack: set theory,
//! logic, double arrows and the pieces of tall brackets. Used when no Symbol font is installed.

use crate::synth::SYMBOL_WIDTHS;
use crate::{data, names};
use h1_core::geom::Matrix;
use h1_core::path::Path;
use std::f64::consts::PI;

type P = (f64, f64);

/// Parts of a drawing, in thousandths of an em. Every part turns counterclockwise, so with the nonzero
/// rule overlaps are filled.
enum Part {
    Line(&'static [P]),
    /// Cubic Bézier curve.
    Curve(P, P, P, P),
    /// Elliptical arc: centre, radii, start and end in degrees.
    Arc(P, P, f64, f64),
    Disc(P, f64),
    Fill(&'static [P]),
}

/// Stroke thickness.
const PEN: f64 = 50.0;
const STEPS: usize = 24;

use Part::*;

const SUBSET: &[Part] =
    &[Line(&[(290.0, 445.0), (665.0, 445.0)]), Arc((290.0, 235.0), (228.0, 210.0), 90.0, 270.0), Line(&[(290.0, 25.0), (665.0, 25.0)])];
const REFLEX_SUBSET: &[Part] = &[
    Line(&[(290.0, 445.0), (665.0, 445.0)]),
    Arc((290.0, 235.0), (228.0, 210.0), 90.0, 270.0),
    Line(&[(290.0, 25.0), (665.0, 25.0)]),
    Line(&[(62.0, -100.0), (665.0, -100.0)]),
];
const DOUBLE_ARROW: &[Part] = &[
    Line(&[(130.0, 330.0), (914.0, 330.0)]),
    Line(&[(130.0, 156.0), (914.0, 156.0)]),
    Line(&[(275.0, 485.0), (62.0, 243.0), (275.0, 1.0)]),
];
const ANGLE_LEFT: &[Part] = &[Line(&[(285.0, 740.0), (52.0, 302.0), (285.0, -136.0)])];
const PAREN_TOP: &[Part] = &[Curve((66.0, -268.0), (66.0, 350.0), (170.0, 700.0), (420.0, 905.0))];
const BAR: &[Part] = &[Line(&[(66.0, -60.0), (66.0, 901.0)])];
const BRACKET_TOP: &[Part] = &[Line(&[(316.0, 901.0), (27.0, 901.0), (27.0, -55.0)])];
const BRACE_TOP: &[Part] =
    &[Line(&[(228.0, -50.0), (228.0, 600.0)]), Curve((228.0, 600.0), (228.0, 800.0), (290.0, 890.0), (414.0, 901.0))];
const BRACE_MIDDLE: &[Part] = &[
    Line(&[(228.0, 910.0), (228.0, 700.0)]),
    Curve((228.0, 700.0), (228.0, 520.0), (160.0, 437.0), (39.0, 425.0)),
    Curve((39.0, 425.0), (160.0, 413.0), (228.0, 330.0), (228.0, 150.0)),
    Line(&[(228.0, 150.0), (228.0, -60.0)]),
];

/// The parts of a Symbol code and how to place them.
fn parts(code: u8) -> Option<(&'static [Part], Matrix)> {
    let place = |a: f64, b: f64, c: f64, d: f64, e: f64, f: f64| Matrix::new(a, b, c, d, e, f);
    let as_is = place(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
    let mirror = |sum: f64| place(-1.0, 0.0, 0.0, 1.0, sum, 0.0);
    let upside_down = |sum: f64| place(1.0, 0.0, 0.0, -1.0, 0.0, sum);
    let shifted = |x: f64| place(1.0, 0.0, 0.0, 1.0, x, 0.0);
    let plain: &'static [Part] = match code {
        // universal, existential, suchthat
        0x22 => &[Line(&[(56.0, 648.0), (356.0, 27.0), (656.0, 648.0)]), Line(&[(165.0, 420.0), (547.0, 420.0)])],
        0x24 => &[Line(&[(50.0, 648.0), (453.0, 648.0), (453.0, 25.0), (50.0, 25.0)]), Line(&[(80.0, 345.0), (453.0, 345.0)])],
        0x27 => &[
            Line(&[(73.0, 478.0), (180.0, 478.0)]),
            Arc((180.0, 245.0), (209.0, 233.0), -90.0, 90.0),
            Line(&[(73.0, 12.0), (180.0, 12.0)]),
            Line(&[(73.0, 245.0), (389.0, 245.0)]),
        ],
        // asteriskmath, congruent, therefore, perpendicular, similar
        0x2a => &[
            Line(&[(246.0, 152.0), (246.0, 521.0)]),
            Line(&[(86.0, 244.0), (406.0, 429.0)]),
            Line(&[(86.0, 429.0), (406.0, 244.0)]),
        ],
        0x40 => &[
            Line(&[(36.0, 25.0), (512.0, 25.0)]),
            Line(&[(36.0, 175.0), (512.0, 175.0)]),
            Curve((36.0, 335.0), (150.0, 560.0), (398.0, 220.0), (512.0, 445.0)),
        ],
        0x5c => &[Disc((219.0, 43.0), 56.0), Disc((645.0, 43.0), 56.0), Disc((432.0, 377.0), 56.0)],
        0x5e => &[Line(&[(40.0, 25.0), (627.0, 25.0)]), Line(&[(333.0, 25.0), (333.0, 648.0)])],
        0x7e => &[Curve((42.0, 205.0), (156.0, 430.0), (390.0, 90.0), (504.0, 315.0))],
        // proportional, carriagereturn
        0xb5 => &[
            Curve((614.0, 391.0), (470.0, 391.0), (370.0, 139.0), (170.0, 139.0)),
            Arc((170.0, 265.0), (118.0, 126.0), 90.0, 270.0),
            Curve((170.0, 391.0), (370.0, 391.0), (470.0, 139.0), (614.0, 139.0)),
        ],
        0xbf => &[Line(&[(577.0, 604.0), (577.0, 117.0), (160.0, 117.0)]), Fill(&[(15.0, 117.0), (210.0, -16.0), (210.0, 250.0)])],
        // circlemultiply, circleplus, emptyset, union
        0xc4 => &[
            Arc((388.0, 345.0), (320.0, 320.0), 0.0, 360.0),
            Line(&[(180.0, 137.0), (596.0, 553.0)]),
            Line(&[(180.0, 553.0), (596.0, 137.0)]),
        ],
        0xc5 => &[
            Arc((388.0, 345.0), (320.0, 320.0), 0.0, 360.0),
            Line(&[(88.0, 345.0), (688.0, 345.0)]),
            Line(&[(388.0, 45.0), (388.0, 645.0)]),
        ],
        0xc6 => &[Arc((410.0, 347.0), (290.0, 290.0), 0.0, 360.0), Line(&[(85.0, 15.0), (735.0, 680.0)])],
        0xc8 => &[
            Line(&[(66.0, 464.0), (66.0, 275.0)]),
            Arc((386.0, 275.0), (320.0, 268.0), 180.0, 360.0),
            Line(&[(706.0, 275.0), (706.0, 464.0)]),
        ],
        // element, notelement, notsubset
        0xce => &[
            Line(&[(280.0, 445.0), (480.0, 445.0)]),
            Arc((280.0, 235.0), (210.0, 210.0), 90.0, 270.0),
            Line(&[(280.0, 25.0), (480.0, 25.0)]),
            Line(&[(70.0, 235.0), (480.0, 235.0)]),
        ],
        0xcf => &[
            Line(&[(280.0, 445.0), (480.0, 445.0)]),
            Arc((280.0, 235.0), (210.0, 210.0), 90.0, 270.0),
            Line(&[(280.0, 25.0), (480.0, 25.0)]),
            Line(&[(70.0, 235.0), (480.0, 235.0)]),
            Line(&[(185.0, -40.0), (395.0, 530.0)]),
        ],
        0xcb => &[
            Line(&[(290.0, 445.0), (665.0, 445.0)]),
            Arc((290.0, 235.0), (228.0, 210.0), 90.0, 270.0),
            Line(&[(290.0, 25.0), (665.0, 25.0)]),
            Line(&[(255.0, -50.0), (480.0, 520.0)]),
        ],
        // angle, gradient, logicaland, logicalor
        0xd0 => &[Line(&[(713.0, 25.0), (60.0, 25.0), (610.0, 647.0)])],
        0xd1 => &[Line(&[(75.0, 662.0), (641.0, 662.0), (358.0, 40.0), (75.0, 662.0)])],
        0xd9 => &[Line(&[(45.0, 15.0), (303.0, 440.0), (561.0, 15.0)])],
        0xda => &[Line(&[(45.0, 460.0), (303.0, 35.0), (561.0, 460.0)])],
        // integralex
        0xf4 => &[Line(&[(373.0, -63.0), (373.0, 950.0)])],
        _ => {
            return Some(match code {
                0xcc => (SUBSET, as_is),
                0xc9 => (SUBSET, mirror(710.0)),
                0xcd => (REFLEX_SUBSET, as_is),
                0xca => (REFLEX_SUBSET, mirror(710.0)),
                0xdc => (DOUBLE_ARROW, as_is),
                0xde => (DOUBLE_ARROW, mirror(984.0)),
                0xdd => (DOUBLE_ARROW, place(0.0, -1.0, 1.0, 0.0, 60.0, 939.0)),
                0xdf => (DOUBLE_ARROW, place(0.0, 1.0, 1.0, 0.0, 63.0, -30.0)),
                0xe1 => (ANGLE_LEFT, as_is),
                0xf1 => (ANGLE_LEFT, mirror(327.0)),
                0xe6 => (PAREN_TOP, as_is),
                0xe7 => (BAR, as_is),
                0xe8 => (PAREN_TOP, upside_down(633.0)),
                0xf6 => (PAREN_TOP, mirror(490.0)),
                0xf7 => (BAR, mirror(490.0)),
                0xf8 => (PAREN_TOP, place(-1.0, 0.0, 0.0, -1.0, 490.0, 633.0)),
                0xe9 => (BRACKET_TOP, as_is),
                0xea => (BAR, shifted(-39.0)),
                0xeb => (BRACKET_TOP, upside_down(846.0)),
                0xf9 => (BRACKET_TOP, mirror(360.0)),
                0xfa => (BAR, mirror(399.0)),
                0xfb => (BRACKET_TOP, place(-1.0, 0.0, 0.0, -1.0, 360.0, 846.0)),
                0xec => (BRACE_TOP, as_is),
                0xed => (BRACE_MIDDLE, as_is),
                0xee => (BRACE_TOP, upside_down(856.0)),
                0xef => (BAR, shifted(162.0)),
                0xfc => (BRACE_TOP, mirror(456.0)),
                0xfd => (BRACE_MIDDLE, mirror(456.0)),
                0xfe => (BRACE_TOP, place(-1.0, 0.0, 0.0, -1.0, 456.0, 856.0)),
                _ => return None,
            });
        }
    };
    Some((plain, as_is))
}

/// The Symbol code whose drawing shows this character.
pub fn code_of(u: u32) -> Option<u8> {
    (0x20..=0xff).find(|c| {
        parts(*c).is_some()
            && names::to_unicode(data::SYMBOL.get(usize::from(*c)).copied().unwrap_or("")).is_some_and(|v| {
                v == u || names::alternates(v).contains(&u)
            })
    })
}

pub fn advance(code: u8) -> Option<f64> {
    SYMBOL_WIDTHS.get(usize::from(code)).map(|w| f64::from(*w) / 1000.0)
}

/// Outline in ems, filled with the nonzero rule.
pub fn outline(code: u8) -> Option<Path> {
    let (parts, m) = parts(code)?;
    let mut p = Path::new();
    for part in parts {
        match part {
            Line(points) => stroke(&mut p, points),
            Curve(a, b, c, d) => {
                let at = |i: usize| {
                    let t = i as f64 / STEPS as f64;
                    let s = 1.0 - t;
                    let mix = |a: f64, b: f64, c: f64, d: f64| {
                        s * s * s * a + 3.0 * s * s * t * b + 3.0 * s * t * t * c + t * t * t * d
                    };
                    (mix(a.0, b.0, c.0, d.0), mix(a.1, b.1, c.1, d.1))
                };
                stroke(&mut p, &(0..=STEPS).map(at).collect::<Vec<_>>());
            }
            Arc(centre, radii, from, to) => {
                let n = if to - from > 180.0 { 2 * STEPS } else { STEPS };
                let at = |i: usize| {
                    let a = (from + (to - from) * i as f64 / n as f64) * PI / 180.0;
                    (centre.0 + radii.0 * a.cos(), centre.1 + radii.1 * a.sin())
                };
                stroke(&mut p, &(0..=n).map(at).collect::<Vec<_>>());
            }
            Disc(centre, r) => {
                let at = |i: usize| {
                    let a = 2.0 * PI * i as f64 / STEPS as f64;
                    (centre.0 + r * a.cos(), centre.1 + r * a.sin())
                };
                polygon(&mut p, &(0..STEPS).map(at).collect::<Vec<_>>());
            }
            Fill(points) => polygon(&mut p, points),
        }
    }
    let mut out = Path::new();
    out.append(&p, &m.then(&Matrix::new(0.001, 0.0, 0.0, 0.001, 0.0, 0.0)));
    Some(out)
}

fn polygon(p: &mut Path, points: &[P]) {
    if let Some((first, rest)) = points.split_first() {
        p.move_to(first.0, first.1);
        rest.iter().for_each(|q| p.line_to(q.0, q.1));
        p.close();
    }
}

/// A band of constant thickness along the points with square ends and mitred corners. Both sides are
/// one contour, so there are no seams.
fn stroke(p: &mut Path, points: &[P]) {
    let half = PEN / 2.0;
    let direction = |a: P, b: P| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let l = dx.hypot(dy).max(1e-9);
        (dx / l, dy / l)
    };
    let n = points.len();
    let mut right = Vec::with_capacity(2 * n);
    let mut left = Vec::with_capacity(n);
    for (i, q) in points.iter().enumerate() {
        let before = i.checked_sub(1).and_then(|j| points.get(j)).map(|a| direction(*a, *q));
        let after = points.get(i + 1).map(|b| direction(*q, *b));
        let (Some(d), Some(e)) = (before.or(after), after.or(before)) else { return };
        // Along the bisector, long enough to keep the thickness; blunted at sharp turns.
        let (nx, ny) = (-(d.1 + e.1), d.0 + e.0);
        let k = (half * 2.0 / (nx * nx + ny * ny).max(0.35)).min(4.0 * half);
        // Open ends stick out by half the thickness.
        let end = match (before, after) {
            (None, Some(d)) if n <= 3 => (-d.0 * half, -d.1 * half),
            (Some(d), None) if n <= 3 => (d.0 * half, d.1 * half),
            _ => (0.0, 0.0),
        };
        let c = (q.0 + end.0, q.1 + end.1);
        left.push((c.0 + nx * k, c.1 + ny * k));
        right.push((c.0 - nx * k, c.1 - ny * k));
    }
    left.reverse();
    right.append(&mut left);
    polygon(p, &right);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_have_the_size_of_the_original() {
        // Bounding boxes of the metric-compatible URW font.
        let boxes: [(u8, [i32; 4]); 12] = [
            (0x22, [31, 0, 681, 673]),
            (0x24, [25, 0, 478, 673]),
            (0xc4, [43, 0, 733, 691]),
            (0xc8, [40, -18, 732, 489]),
            (0xc9, [20, 0, 673, 470]),
            (0xce, [45, 0, 505, 470]),
            (0xdd, [39, 0, 567, 909]),
            (0xdf, [44, 0, 572, 909]),
            (0xe8, [40, -293, 436, 926]),
            (0xeb, [0, -80, 340, 926]),
            (0xfa, [305, -85, 360, 925]),
            (0xfd, [201, -85, 442, 935]),
        ];
        for (code, want) in boxes {
            let b = outline(code).unwrap().bounds();
            for (got, want) in [b.x0, b.y0, b.x1, b.y1].into_iter().zip(want) {
                assert!((got * 1000.0 - f64::from(want)).abs() < 45.0, "{code:#x} {b:?}");
            }
        }
    }

    #[test]
    fn found_by_character() {
        assert_eq!(code_of(0x2208), Some(0xce));
        assert_eq!(code_of(0x2200), Some(0x22));
        assert_eq!(code_of(0xf8eb), Some(0xe6));
        assert_eq!(code_of(0x239b), Some(0xe6));
        assert_eq!(code_of(0x41), None);
        for c in 0..=255u8 {
            if outline(c).is_some() {
                assert!(advance(c).unwrap() > 0.2, "{c:#x}");
                assert_eq!(code_of(names::to_unicode(data::SYMBOL[usize::from(c)]).unwrap()), Some(c));
            }
        }
    }
}
