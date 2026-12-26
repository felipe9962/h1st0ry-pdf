//! Glyphs as the font's programs leave them.
//!
//! A glyph made of others may carry a program that says how they go together. In nearly every
//! font it only tidies the glyph for small sizes, and the parts are already where the record
//! puts them. In a few it is the program that puts them there, and without it the glyph is a
//! heap of strokes.
//!
//! The font itself says which it is. Beside each glyph it gives the box the glyph fills. Where
//! that is the box of the parts as the record lays them, the font was made with the glyph laid
//! that way, and that is how it is drawn, whatever its program would do to it for a size. Where
//! it is some other box, the record is not the glyph, and what the programs make of it is.

use crate::Font;
use crate::glyf::{
    GlyphBuilder, MAX_COMPOSITE_DEPTH, OutlineBudget, Part, Parts, Point, USE_MY_METRICS, WE_HAVE_INSTRUCTIONS,
    decode_simple_glyph, glyph_slice,
};
use crate::hint::{ON, PIXEL, Programs, Zone};
use crate::reader::{read_i16, read_u16};

/// Steps the programs of one glyph may take for each byte of its record.
const STEPS: u64 = 256;
/// Steps they may take for each of its points.
const EACH: u64 = 16;
/// Steps they may take whatever its size.
const SPARE: u64 = 1 << 12;
/// Units a side of a glyph's box may be from where the font says it is and still be that side: the parts
/// are laid at whole units, and one turned or stretched on its way lands up to a unit off.
const ROUNDING: f64 = 1.0;

struct Fitter<'f, 'a> {
    font: &'f Font<'a>,
    programs: &'f Programs<'a>,
    glyf: &'f [u8],
    loca: &'f [u8],
    budget: OutlineBudget,
    left: u64,
}

impl Fitter<'_, '_> {
    /// A glyph's points after its programs, with its four side points after them. `None` if the glyph is not
    /// whole or a program could not be run to its end.
    fn glyph(&mut self, glyph: u16) -> Option<Zone> {
        if self.budget.visited.len() >= MAX_COMPOSITE_DEPTH || self.budget.visited.contains(&glyph) {
            return None;
        }
        let slice = glyph_slice(self.glyf, self.loca, self.font.loca_format, self.font.num_glyphs, glyph);
        let contours = slice.and_then(|slice| read_i16(slice, 0)).unwrap_or(0);
        let mut sides = self.sides(glyph, slice);
        let mut zone = Zone::default();
        let code = match slice {
            Some(slice) if contours > 0 => self.simple(slice, contours as usize, &mut zone)?,
            Some(slice) if contours < 0 => {
                self.budget.visited.push(glyph);
                let code = self.parts(slice, &mut zone, &mut sides);
                self.budget.visited.pop();
                code?
            }
            _ => &[],
        };
        for side in sides {
            zone.push(side, 0);
        }
        (code.is_empty() || self.programs.fit(&mut zone, code, &mut self.left)).then_some(zone)
    }

    /// The points of a glyph that is its own outline, and its program.
    fn simple<'s>(&mut self, slice: &'s [u8], contours: usize, zone: &mut Zone) -> Option<&'s [u8]> {
        let mut plain = GlyphBuilder::default();
        decode_simple_glyph(slice, contours, &mut plain, &mut self.budget);
        let points = read_u16(slice, 10 + (contours - 1) * 2)? as usize + 1;
        if plain.points.len() != points || plain.contour_ends.len() != contours {
            return None;
        }
        for p in &plain.points {
            zone.push([(p.x * PIXEL as f64) as i32, (p.y * PIXEL as f64) as i32], p.on_curve as u8);
        }
        zone.ends = plain.contour_ends;
        let at = 10 + contours * 2;
        slice.get(at + 2..at + 2 + read_u16(slice, at)? as usize)
    }

    /// The points of a glyph made of others, each part laid as the record says, and the glyph's program.
    fn parts<'s>(&mut self, slice: &'s [u8], zone: &mut Zone, sides: &mut [[i32; 2]; 4]) -> Option<&'s [u8]> {
        let mut parts = Parts::new(slice);
        let mut programmed = false;
        while self.budget.components_left > 0 {
            let Some(part) = parts.next() else { break };
            self.budget.components_left -= 1;
            // Whether a program follows is for the last part to say.
            programmed = part.flags & WE_HAVE_INSTRUCTIONS != 0;
            let mut child = self.glyph(part.glyph)?;
            let own = child.now.split_off(child.now.len() - 4);
            lay(&part, zone, &mut child);
            if part.flags & USE_MY_METRICS != 0 {
                sides.copy_from_slice(&own);
            }
        }
        if !parts.whole {
            return None;
        }
        if !programmed {
            return Some(&[]);
        }
        let rest = &slice[slice.len() - parts.rest()..];
        rest.get(2..2 + read_u16(rest, 0)? as usize)
    }

    /// The four points every glyph has beside its outline: where it starts and ends across, and up and down.
    fn sides(&self, glyph: u16, slice: Option<&[u8]>) -> [[i32; 2]; 4] {
        let font = self.font;
        let corner = |at: usize| slice.and_then(|slice| read_i16(slice, at)).map_or(0, i32::from);
        let left = corner(2) - i32::from(font.left_side_bearing(glyph));
        let right = left + i32::from(font.advance_width(glyph));
        let (top, bottom) = font.up_and_down(glyph, corner(8));
        [[left, 0], [right, 0], [0, top], [0, bottom]].map(|[x, y]| [x * PIXEL, y * PIXEL])
    }
}

/// Lays a part's points after those already laid: turned and stretched as its record says, then moved.
/// Where its own program left them is where they start from for the program of the glyph they are part of.
fn lay(part: &Part, zone: &mut Zone, child: &mut Zone) {
    let [a, b, c, d] = part.by;
    if part.by != [1.0, 0.0, 0.0, 1.0] {
        for at in &mut child.now {
            let (x, y) = (at[0] as f64, at[1] as f64);
            *at = [(a * x + c * y).round() as i32, (b * x + d * y).round() as i32];
        }
    }
    let units = |at: &[i32; 2]| (at[0] as f64 / PIXEL as f64, at[1] as f64 / PIXEL as f64);
    let (x, y) = part.offset(zone.now.get(part.points[0]).map(units), child.now.get(part.points[1]).map(units));
    let by = [(x * PIXEL as f64).round() as i32, (y * PIXEL as f64).round() as i32];
    let base = zone.now.len();
    for (at, tag) in child.now.iter().zip(&child.tags) {
        zone.push([at[0].wrapping_add(by[0]), at[1].wrapping_add(by[1])], tag & ON);
    }
    zone.ends.extend(child.ends.iter().map(|end| base + end));
}

/// Whether the box the font gives for a glyph, in its record, is the box of the outline as recorded.
fn as_said(record: &[u8], plain: &GlyphBuilder) -> Option<bool> {
    let mut sides = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
    for point in &plain.points {
        sides = [sides[0].min(point.x), sides[1].min(point.y), sides[2].max(point.x), sides[3].max(point.y)];
    }
    let mut same = !plain.points.is_empty();
    for (side, at) in sides.iter().zip((2..10).step_by(2)) {
        same &= (side - f64::from(read_i16(record, at)?)).abs() <= ROUNDING;
    }
    Some(same)
}

/// The glyph as its programs leave it, where the font does not take the glyph for what its record lays
/// (`plain`). `None` where it does, or has nothing to lay, or its programs cannot be run to their end.
pub(crate) fn fitted(font: &Font<'_>, glyf: &[u8], loca: &[u8], glyph: u16, plain: &GlyphBuilder) -> Option<GlyphBuilder> {
    let record = glyph_slice(glyf, loca, font.loca_format, font.num_glyphs, glyph)?;
    if plain.points.is_empty() || as_said(record, plain)? {
        return None;
    }
    let left = STEPS * record.len() as u64 + EACH * plain.points.len() as u64 + SPARE;
    let mut fitter = Fitter { font, programs: font.programs()?, glyf, loca, budget: OutlineBudget::new(), left };
    let zone = fitter.glyph(glyph)?;
    let points = zone.now.len() - 4;
    if points != plain.points.len() || zone.ends != plain.contour_ends {
        return None;
    }
    // A glyph starts at the first of its side points: if a program moved it, the outline goes with it.
    let back = zone.now[points][0].wrapping_sub(zone.first[points][0]);
    let unit = 1.0 / PIXEL as f64;
    let fitted = zone.now[..points]
        .iter()
        .zip(&zone.tags)
        .map(|(at, tag)| Point {
            x: at[0].wrapping_sub(back) as f64 * unit,
            y: at[1] as f64 * unit,
            on_curve: tag & ON != 0,
        })
        .collect();
    Some(GlyphBuilder { points: fitted, contour_ends: zone.ends, programmed: true })
}
