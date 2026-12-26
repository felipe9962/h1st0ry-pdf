//! Letters painted by adding up areas.
//!
//! The polygon of a letter that goes once around everything it holds (see [`crate::flat`]) needs
//! no sweep: each of its edges leaves to its right, in every pixel row it passes, an area that is
//! added to the pixels there, and when all the edges are in, the sums are the coverage. Letters
//! that have nothing in common add up in the same way, so a whole line of them is one shape.
//!
//! Nothing is kept of a letter but its polygon, which all the letters of the same glyph share,
//! and the matrix that takes it to the device: the rows are worked out when they are asked for.
//! The outlines that are not known to be such letters, or to lie clear of the others, are left
//! to the sweep, and what it makes of them is added to the rest.

use std::sync::Arc;

use super::area::{acc_line, acc_piece, cell, greater, lesser, mark, spread_by};
use super::sweep::Scratch;
use crate::cov::{Cov, Span};
use crate::flat::{Flat, apart, level};
use crate::geom::{IRect, Matrix, Rect};
use crate::path::Path;

/// A letter of a shape of letters.
pub(crate) struct Letter {
    pub flat: Arc<Flat>,
    /// Takes the polygon to the device.
    pub m: Matrix,
    /// What makes the areas of its edges add up to 1 inside it: 1 or -1.
    pub sign: f64,
    /// The pixels that hold it.
    pub b: IRect,
}

/// Coordinates beyond this are left to the sweep.
const FAR: f64 = 1.0e9;

/// How many pairs of outlines are looked at to tell whether they have something in common, for
/// each outline there is, before the whole is left to the sweep.
const PAIRS: usize = 64;

/// The outlines that can be painted as letters and are in sight of `lim`, and whether each of the
/// outlines is left for the sweep instead. `None` when none can be, or when it would take too long
/// to tell.
pub(crate) fn sort_out<'a>(outlines: impl Iterator<Item = &'a (Arc<Path>, Matrix)>, lim: IRect) -> Option<(Vec<Letter>, Vec<bool>)> {
    struct Cand<'a> {
        flat: Option<&'a Arc<Flat>>,
        m: &'a Matrix,
        det: f64,
        /// A box that holds it on the device: x0, y0, x1, y1.
        b: [f64; 4],
    }
    let mut cands: Vec<Cand> = Vec::with_capacity(outlines.size_hint().0);
    let mut hull = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    let mut some = false;
    for (path, m) in outlines {
        let det = m.det();
        let flat = if m.is_finite() && det.is_finite() && det != 0.0 { level(m.max_scale()).and_then(|l| path.flat(l)) } else { None };
        let b = match flat {
            Some(f) => m.transform_rect(&Rect::new(f.bounds[0] as f64, f.bounds[1] as f64, f.bounds[2] as f64, f.bounds[3] as f64)),
            None => m.transform_rect(&path.bounds()),
        };
        // No numbers, or too large for a pixel to be told by them: the sweep knows what to do.
        if !(b.x0.abs() < FAR && b.y0.abs() < FAR && b.x1.abs() < FAR && b.y1.abs() < FAR) {
            return None;
        }
        some |= flat.is_some();
        hull = [hull[0].min(b.x0), hull[1].min(b.y0), hull[2].max(b.x1), hull[3].max(b.y1)];
        cands.push(Cand { flat, m, det, b: [b.x0, b.y0, b.x1, b.y1] });
    }
    if !some {
        return None;
    }
    let n = cands.len();
    let mut swept: Vec<bool> = cands.iter().map(|c| c.flat.is_none()).collect();
    // Two whose boxes have nothing in common have nothing in common. Of two whose boxes do, it is
    // known only if they are letters drawn alike, by how far each reaches at every height.
    let known_apart = |a: &Cand, b: &Cand| -> bool {
        let (Some(fa), Some(fb)) = (a.flat, b.flat) else { return false };
        let (ma, mb) = (a.m, b.m);
        if !(ma.a == mb.a && ma.b == mb.b && ma.c == mb.c && ma.d == mb.d) {
            return false;
        }
        // Where the second lies, in the units of the first.
        let (dx, dy) = (mb.e - ma.e, mb.f - ma.f);
        let (tx, ty) = ((ma.d * dx - ma.c * dy) / a.det, (ma.a * dy - ma.b * dx) / a.det);
        tx.is_finite() && ty.is_finite() && apart(fa, fb, tx, ty)
    };
    if n > 1 {
        // Along the way they are spread the most, each one meets the few that have not ended yet.
        let axis = if hull[2] - hull[0] >= hull[3] - hull[1] { 0 } else { 1 };
        let other = 1 - axis;
        let mut order: Vec<u32> = (0..n as u32).collect();
        if !cands.is_sorted_by(|a, b| a.b[axis] <= b.b[axis]) {
            order.sort_unstable_by(|&i, &j| cands[i as usize].b[axis].total_cmp(&cands[j as usize].b[axis]));
        }
        let mut live: Vec<u32> = Vec::new();
        let mut toil = 0;
        for &i in &order {
            let ci = &cands[i as usize];
            live.retain(|&j| cands[j as usize].b[axis + 2] > ci.b[axis]);
            toil += live.len();
            if toil > PAIRS * n + 1024 {
                return None;
            }
            for &j in &live {
                let cj = &cands[j as usize];
                if cj.b[other] < ci.b[other + 2] && ci.b[other] < cj.b[other + 2] && !(swept[i as usize] && swept[j as usize]) && !known_apart(cj, ci) {
                    swept[i as usize] = true;
                    swept[j as usize] = true;
                }
            }
            live.push(i);
        }
    }
    let mut letters = Vec::with_capacity(n);
    for (c, _) in cands.iter().zip(&swept).filter(|(_, s)| !**s) {
        let Some(flat) = c.flat else { continue };
        let b = IRect { x0: c.b[0].floor() as i32, y0: c.b[1].floor() as i32, x1: c.b[2].ceil() as i32, y1: c.b[3].ceil() as i32 };
        // What is out of sight adds nothing: to the left of the pixels it leaves as much as it takes.
        if b.intersect(&lim).is_empty() {
            continue;
        }
        letters.push(Letter { flat: flat.clone(), m: *c.m, sign: flat.turn as f64 * c.det.signum(), b });
    }
    Some((letters, swept))
}

/// Most cells of the sheet the areas are added on: the rows are taken a few at a time when one
/// sheet for them all would be larger.
const SHEET: usize = 1 << 15;

/// Marks cells `a..=b`.
#[inline(always)]
fn mark_few(marks: &mut [u64], a: usize, b: usize) {
    if a >> 6 == b >> 6 {
        marks[a >> 6] |= (!0u64 >> (63 - (b - a))) << (a & 63);
    } else {
        mark(marks, a, b);
    }
}

/// Adds the edges of `l` that pass rows `y0..y0 + rows` to the sheet, whose rows are `stride`
/// cells each (`words` words of marks) and begin at pixel `x0`, `w` pixels wide. The cells an edge
/// passes are marked: the one after the last of them may get something too.
#[inline]
#[allow(clippy::too_many_arguments)]
fn add(l: &Letter, sheet: &mut [f64], marks: &mut [u64], stride: usize, words: usize, x0: i32, y0: i32, rows: usize, w: usize) {
    let m = &l.m;
    let (wf, rf) = (w as f64, rows as f64);
    let (ex, fy) = (m.e - x0 as f64, m.f - y0 as f64);
    // A letter that lies between the sides of the sheet has no edge to cut there; its points are
    // held to the sheet all the same, so that no rounding takes one a hair beyond.
    let inside = l.b.x0 >= x0 && l.b.x1 <= x0 + w as i32;
    let to = |p: [f32; 2]| -> [f64; 2] {
        let (x, y) = (p[0] as f64, p[1] as f64);
        let dx = m.a * x + m.c * y + ex;
        [if inside { lesser(greater(dx, 0.0), wf) } else { dx }, m.b * x + m.d * y + fy]
    };
    // With y of the device depending on y of the polygon alone, the points of a piece are in
    // order of rows too, and those that pass these rows are found without looking at the others.
    let level = m.b == 0.0;
    let (lo, hi) = if level {
        let (a, b) = (-fy / m.d, (rf - fy) / m.d);
        (lesser(a, b), greater(a, b))
    } else {
        (f64::NEG_INFINITY, f64::INFINITY)
    };
    for c in &l.flat.pieces {
        let pts = &l.flat.pts[c.start as usize..c.end as usize];
        let end = pts.len() - 1;
        let (first, last) = (pts[0][1] as f64, pts[end][1] as f64);
        if first >= hi || last <= lo {
            continue;
        }
        // The last point before the rows: about where it would be if they were all as far apart.
        let mut i = 0;
        if first < lo {
            if end > 3 {
                i = (((lo - first) / (last - first) * end as f64) as usize).min(end - 1);
                while i > 0 && pts[i][1] as f64 >= lo {
                    i -= 1;
                }
            }
            while i + 1 < end && (pts[i + 1][1] as f64) < lo {
                i += 1;
            }
        }
        let dir = l.sign * c.dir as f64;
        let mut p = to(pts[i]);
        while i < end && (pts[i][1] as f64) < hi {
            i += 1;
            let q = to(pts[i]);
            edge(p, q, dir, sheet, marks, stride, words, rf, wf, inside);
            p = q;
        }
    }
    // What is level in the polygon goes down the rows too once it is turned.
    if !level {
        for e in &l.flat.level {
            edge(to(e[0]), to(e[1]), l.sign, sheet, marks, stride, words, rf, wf, inside);
        }
    }
}

/// Adds the edge from `p` to `q`, which the outline goes along that way if `dir` is 1 and the
/// other way if it is -1, to the rows of the sheet that it passes.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn edge(p: [f64; 2], q: [f64; 2], dir: f64, sheet: &mut [f64], marks: &mut [u64], stride: usize, words: usize, rf: f64, wf: f64, inside: bool) {
    // The outline goes down the device along it, or up.
    let (top, bot, sgn) = if q[1] > p[1] { (p, q, dir) } else { (q, p, -dir) };
    if !(bot[1] > 0.0 && top[1] < rf) || bot[1] == top[1] {
        return;
    }
    if !inside {
        return cut(top, bot, sgn, sheet, marks, stride, words, rf, wf);
    }
    let (ya, yb) = (greater(top[1], 0.0), lesser(bot[1], rf));
    let mut r = ya as usize;
    // All of it in one row: nothing to find out about it.
    if yb <= (r + 1) as f64 && ya == top[1] && yb == bot[1] {
        let (c0, c1) = (lesser(top[0], bot[0]), greater(top[0], bot[0]));
        acc_piece(&mut sheet[r * stride..(r + 1) * stride], c0, c1, (yb - ya) * sgn);
        mark_few(&mut marks[r * words..(r + 1) * words], cell(c0), cell(c1));
        return;
    }
    let slope = (bot[0] - top[0]) / (bot[1] - top[1]);
    let (left, right) = (lesser(top[0], bot[0]), greater(top[0], bot[0]));
    let x_at = |y: f64| lesser(greater(top[0] + (y - top[1]) * slope, left), right);
    // Its height for every pixel it goes across, if it goes from one to another.
    let across = if cell(left) != cell(right) { sgn / slope.abs() } else { 0.0 };
    let mut y = ya;
    let mut xa = if y == top[1] { top[0] } else { x_at(y) };
    loop {
        let yn = lesser((r + 1) as f64, yb);
        let xb = if yn == bot[1] { bot[0] } else { x_at(yn) };
        let acc = &mut sheet[r * stride..(r + 1) * stride];
        let (c0, c1) = (lesser(xa, xb), greater(xa, xb));
        let (i0, i1) = (cell(c0), cell(c1));
        if i0 == i1 {
            let d = (yn - y) * sgn;
            let t = d * (0.5 * (c0 + c1) - i0 as f64);
            acc[i0] += d - t;
            acc[i0 + 1] += t;
        } else {
            spread_by(acc, c0, c1, i0, i1, across);
        }
        mark_few(&mut marks[r * words..(r + 1) * words], i0, i1);
        if yn >= yb {
            break;
        }
        (xa, y) = (xb, yn);
        r += 1;
    }
}

/// Adds an edge of a letter that the sides of the sheet may cut.
#[cold]
#[allow(clippy::too_many_arguments)]
fn cut(top: [f64; 2], bot: [f64; 2], sgn: f64, sheet: &mut [f64], marks: &mut [u64], stride: usize, words: usize, rf: f64, wf: f64) {
    let slope = (bot[0] - top[0]) / (bot[1] - top[1]);
    let (left, right) = (lesser(top[0], bot[0]), greater(top[0], bot[0]));
    let x_at = |y: f64| lesser(greater(top[0] + (y - top[1]) * slope, left), right);
    let (mut y, yb) = (greater(top[1], 0.0), lesser(bot[1], rf));
    let mut xa = if y == top[1] { top[0] } else { x_at(y) };
    let mut r = y as usize;
    loop {
        let yn = lesser((r + 1) as f64, yb);
        let xb = if yn == bot[1] { bot[0] } else { x_at(yn) };
        if let Some((a, b)) = acc_line(&mut sheet[r * stride..(r + 1) * stride], wf, xa, xb, (yn - y) * sgn) {
            mark(&mut marks[r * words..(r + 1) * words], a, b.max(a + 1) - 1);
        }
        if yn >= yb {
            break;
        }
        (xa, y) = (xb, yn);
        r += 1;
    }
}

/// Adds row `y` of `cov` to `acc`, the row of the sheet that begins at pixel `x0`: what every
/// pixel has more than the one before it.
#[inline]
fn add_cov(cov: &Cov, y: i32, acc: &mut [f64], marks: &mut [u64], x0: i32) -> bool {
    let runs = cov.row(y);
    for run in runs {
        let (a, b) = ((run.x0 - x0) as usize, (run.x1 - x0) as usize);
        match cov.span(run) {
            Span::Solid => {
                acc[a] += 1.0;
                acc[b] -= 1.0;
                mark(marks, a, a);
                mark(marks, b, b);
            }
            Span::Aa(vals) => {
                let mut last = 0.0;
                for (d, &v) in acc[a..b].iter_mut().zip(vals) {
                    *d += v as f64 - last;
                    last = v as f64;
                }
                acc[b] -= last;
                mark(marks, a, b - 1);
            }
        }
    }
    !runs.is_empty()
}

/// Rows `y0..y1` of the letters, and of `rest` with them, into `ws.out` (exactly that many rows
/// come out): the pixels of `clip`, which holds them all.
pub(super) fn rows(letters: &[Letter], rest: Option<&Cov>, clip: IRect, ws: &mut Scratch, y0: i32, y1: i32) {
    let w = clip.width() as usize;
    // Two cells more than pixels: an edge at the right side leaves a change for the pixel after it.
    let stride = w + 2;
    let words = stride.div_ceil(64);
    let high = (SHEET / stride).max(1).min((y1 - y0) as usize);
    if ws.sheet_dirty {
        ws.sheet.clear();
        ws.marks.clear();
    }
    ws.sheet_dirty = true;
    if ws.sheet.len() < stride * high {
        ws.sheet.resize(stride * high, 0.0);
    }
    if ws.marks.len() < words * high {
        ws.marks.resize(words * high, 0);
    }
    ws.out.restart(y0);
    let mut y = y0;
    while y < y1 {
        let n = high.min((y1 - y) as usize);
        let mut any = false;
        for l in letters {
            if l.b.y0 < y + n as i32 && l.b.y1 > y {
                add(l, &mut ws.sheet, &mut ws.marks, stride, words, clip.x0, y, n, w);
                any = true;
            }
        }
        if let Some(cov) = rest {
            for r in 0..n {
                any |= add_cov(cov, y + r as i32, &mut ws.sheet[r * stride..(r + 1) * stride], &mut ws.marks[r * words..(r + 1) * words], clip.x0);
            }
        }
        if !any {
            ws.out.skip_rows(n as i32);
            y += n as i32;
            continue;
        }
        for r in 0..n {
            ws.out.push_marked(clip.x0, w, &mut ws.sheet[r * stride..(r + 1) * stride], &mut ws.marks[r * words..(r + 1) * words]);
            ws.out.end_row();
        }
        y += n as i32;
    }
    ws.sheet_dirty = false;
}
