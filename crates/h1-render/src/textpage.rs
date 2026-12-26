//! The text of a page with the place of every character: glyphs gathered into lines, lines put in
//! reading order.
//!
//! Content streams show glyphs in any order and seldom say where words or lines end, so all of it
//! is worked out from positions.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use h1_core::doc::Document;
use h1_core::error::Result;

use crate::canvas::Canvas;
use crate::interp::{Cache, Interp, Layers, Run, TextSink, WHOLE_MOST};
use crate::region::PageFrame;

/// A gap this wide between two glyphs, in ems, reads as a space.
const SPACE: f32 = 0.14;
/// Glyphs further apart than this, in ems, are not the same stretch of text.
const BREAK: f32 = 1.0;
/// Narrowest gutter between two columns, in ems.
const GUTTER: f32 = 0.8;
/// Lines, and average characters in each, that make a column of prose. With less it is a table, which
/// is read across.
const PROSE_LINES: usize = 3;
const PROSE_CHARS: usize = 14;
/// Columns inside columns.
const MAX_SPLITS: usize = 24;
/// Pages with more pieces of text than this (maps, drawings) are only sorted from top to bottom.
const MAX_PIECES: usize = 60_000;

/// The text of a page, in reading order. Distances are points of the page as it is viewed, from its
/// top left corner with y down (see [`PageFrame::view_matrix`]).
#[derive(Clone, Debug, Default)]
pub struct PageText {
    pub size: [f64; 2],
    pub lines: Vec<TextLine>,
    /// Time or room ran out before the end of the page.
    pub partial: bool,
}

/// A line of text. Positions are along the line (`u`) and across it (`v`): for ordinary horizontal
/// text those are x and y. [`TextLine::point`] gives page positions for any direction.
#[derive(Clone, Debug)]
pub struct TextLine {
    pub text: String,
    /// In the order of `text`. Spaces that had to be inferred have an entry too.
    pub chars: Vec<TextChar>,
    /// Unit vector of the direction of reading.
    pub dir: [f32; 2],
    pub top: f32,
    pub bottom: f32,
    /// Starts a paragraph, a column or some other unit of its own.
    pub apart: bool,
}

/// What one glyph (or an inferred space) stands for.
#[derive(Clone, Copy, Debug)]
pub struct TextChar {
    /// Where its text starts in the text of the line; it ends where the next one starts.
    pub at: u32,
    pub u0: f32,
    pub u1: f32,
    pub top: f32,
    pub bottom: f32,
}

impl TextLine {
    /// Page position of a point of the line.
    pub fn point(&self, u: f32, v: f32) -> [f32; 2] {
        let [x, y] = self.dir;
        [u * x - v * y, u * y + v * x]
    }

    /// Direction of reading in degrees, clockwise from left to right.
    pub fn angle(&self) -> f32 {
        self.dir[1].atan2(self.dir[0]).to_degrees()
    }

    /// Box `[u0, top, u1, bottom]` around the bytes `range` of the text; a part of a ligature gets
    /// its share of the width.
    pub fn span(&self, range: Range<usize>) -> Option<[f32; 4]> {
        if range.is_empty() || range.start >= self.text.len() {
            return None;
        }
        let first = self.chars.partition_point(|c| c.at as usize <= range.start).checked_sub(1)?;
        let mut out: Option<[f32; 4]> = None;
        for (i, c) in self.chars.iter().enumerate().skip(first) {
            if c.at as usize >= range.end {
                break;
            }
            let end = self.chars.get(i + 1).map_or(self.text.len(), |n| n.at as usize);
            let len = end.saturating_sub(c.at as usize).max(1) as f32;
            let part = |at: usize| c.u0 + (c.u1 - c.u0) * (at.saturating_sub(c.at as usize) as f32 / len).min(1.0);
            let b = [part(range.start), c.top, if range.end >= end { c.u1 } else { part(range.end) }, c.bottom];
            out = Some(match out {
                None => b,
                Some(o) => [o[0].min(b[0]), o[1].min(b[1]), o[2].max(b[2]), o[3].max(b[3])],
            });
        }
        out
    }

    /// Byte ranges of the words.
    pub fn words(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let ranges = self.text.split(' ').scan(0usize, |at, w| {
            let r = *at..*at + w.len();
            *at = r.end + 1;
            Some(r)
        });
        ranges.filter(|r| !r.is_empty())
    }
}

impl PageText {
    /// The text alone: a line feed after each line and an empty line between paragraphs.
    pub fn plain(&self) -> String {
        let mut out = String::new();
        for (i, l) in self.lines.iter().enumerate() {
            if l.apart && i > 0 {
                out.push('\n');
            }
            out.push_str(&l.text);
            out.push('\n');
        }
        out
    }
}

/// Reads the text of the pages of a document. Keeps the fonts from one page to the next.
pub struct TextExtractor {
    doc: Arc<Document>,
    cache: Cache,
    layers: Layers,
    sink: Box<TextSink>,
}

impl TextExtractor {
    pub fn new(doc: Arc<Document>) -> TextExtractor {
        let layers = Layers::load(&doc);
        TextExtractor { doc, cache: Cache::default(), layers, sink: Box::default() }
    }

    /// Forgets everything kept between pages (after a failure in the middle of one).
    pub fn reset(&mut self) {
        self.cache = Cache::default();
        self.sink = Box::default();
    }

    /// The text of page `index` (from zero), annotations included, whether it is drawn or, as in
    /// scanned pages with recognised text, invisible.
    pub fn page(&mut self, index: usize, deadline: Option<Instant>) -> Result<PageText> {
        let page = self.doc.page(index)?;
        let frame = PageFrame::of(&page);
        let ctm = frame.view_matrix();
        let mut sink = std::mem::take(&mut self.sink);
        sink.clear();
        let content = self.doc.page_content_within(&page, WHOLE_MOST);
        let mut it = Interp::new(&self.doc, &mut self.cache, &self.layers, Canvas::new(1, 1), ctm, deadline);
        it.sink = Some(sink);
        it.set_resources(page.resources.clone());
        match &content {
            Some(content) => it.run(content),
            // Too much to hold whole: stream by stream, for as long as there is time.
            None => {
                for s in self.doc.page_content_streams(&page) {
                    it.stopped |= deadline.is_some_and(|d| Instant::now() >= d);
                    if it.stopped {
                        break;
                    }
                    it.run(&self.doc.stream_bytes(&s));
                }
            }
        }
        it.annotations(&page.dict, ctm);
        let stopped = it.stopped;
        self.sink = it.sink.take().unwrap_or_default();
        let lines = lines_of(&self.sink, frame.size());
        let partial = stopped || self.sink.full;
        // A page out of the ordinary should not keep its room for the rest of the document.
        if self.sink.shown.capacity() > 1 << 17 {
            self.sink.shown = Vec::new();
            self.sink.text = String::new();
        }
        Ok(PageText { size: frame.size(), lines, partial })
    }
}

// ---------------------------------------------------------------------------------------------
// Pieces: glyphs that follow one another
// ---------------------------------------------------------------------------------------------

/// One character of a piece, in the frame of its direction.
#[derive(Clone, Copy)]
struct Letter {
    from: u32,
    to: u32,
    u0: f32,
    u1: f32,
}

/// Glyphs shown one after the other along one baseline.
struct Piece {
    letters: Vec<Letter>,
    dir: [f32; 2],
    em: f32,
    /// Baseline, and extent across it.
    v: f32,
    top: f32,
    bottom: f32,
    u0: f32,
    u1: f32,
}

/// Mark of a letter that is an inferred space.
const INFERRED: u32 = u32::MAX;

fn lines_of(sink: &TextSink, size: [f64; 2]) -> Vec<TextLine> {
    let mut groups: Vec<(i32, Vec<Piece>)> = Vec::new();
    for p in pieces(sink, size) {
        let angle = p.dir[1].atan2(p.dir[0]).to_degrees();
        // Within a degree and a half it is the same direction, tilted by rounding or by a scanner.
        let key = ((angle / 3.0).round() as i32).rem_euclid(120);
        match groups.iter_mut().find(|g| g.0 == key) {
            Some(g) => g.1.push(p),
            None => groups.push((key, vec![p])),
        }
    }
    // The direction most of the page is written in comes first.
    groups.sort_by_key(|g| std::cmp::Reverse(g.1.iter().map(|p| p.letters.len()).sum::<usize>()));
    let mut out = Vec::new();
    for (_, pieces) in groups {
        let all: Vec<usize> = (0..pieces.len()).collect();
        let mut leaves = Vec::new();
        if pieces.len() <= MAX_PIECES {
            split(&pieces, all, 0, &mut leaves);
        } else {
            leaves.push(all);
        }
        for leaf in leaves {
            read_lines(&pieces, leaf, &sink.text, &mut out);
        }
    }
    out
}

fn pieces(sink: &TextSink, size: [f64; 2]) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    let mut open: Option<(Piece, Run)> = None;
    // Where the pen is expected next, along the open piece.
    let mut pen = 0.0f32;
    let (w, h) = (size[0] as f32, size[1] as f32);
    let text = |l: &Letter| sink.text.get(l.from as usize..l.to as usize).unwrap_or("");
    for g in &sink.shown {
        let Some(run) = sink.runs.get(g.run as usize) else { continue };
        let s = sink.text.get(g.from as usize..g.to as usize).unwrap_or("");
        let blank = s.chars().all(char::is_whitespace);
        let [dx, dy] = open.as_ref().map_or(run.dir, |(p, _)| p.dir);
        let same = open.as_ref().is_some_and(|(p, r)| {
            let turn = dx * run.dir[0] + dy * run.dir[1];
            turn > 0.9995 && (run.em / r.em).max(r.em / run.em) < 1.5 && (g.at[1] * dx - g.at[0] * dy - p.v).abs() < 0.08 * run.em
        });
        let u = g.at[0] * dx + g.at[1] * dy;
        let gap = (u - pen) / run.em;
        let follows = same && gap > -0.35 && gap < BREAK;
        if !follows {
            out.extend(open.take().map(|(p, _)| p));
        }
        let next = |u: f32| u + g.advance + g.pad.clamp(-0.5 * run.em, BREAK * run.em);
        // A space alone starts nothing, and what has no text says nothing.
        if s.is_empty() || blank && open.is_none() {
            if follows {
                pen = next(u);
            }
            continue;
        }
        let (p, _) = open.get_or_insert_with(|| {
            let [dx, dy] = run.dir;
            let v = g.at[1] * dx - g.at[0] * dy;
            let u = g.at[0] * dx + g.at[1] * dy;
            let p = Piece {
                letters: Vec::new(),
                dir: run.dir,
                em: run.em,
                v,
                top: v - run.above,
                bottom: v + run.below,
                u0: u,
                u1: u,
            };
            (p, *run)
        });
        let u = g.at[0] * p.dir[0] + g.at[1] * p.dir[1];
        let after_space = p.letters.last().is_some_and(|l| l.from == INFERRED || text(l).ends_with(' '));
        if blank {
            if !after_space {
                p.letters.push(Letter { from: INFERRED, to: 0, u0: u, u1: u + g.advance });
            }
        } else {
            if follows && gap > SPACE && !after_space {
                p.letters.push(Letter { from: INFERRED, to: 0, u0: pen, u1: u });
            }
            let (u0, u1) = if g.advance < 0.0 { (u + g.advance, u) } else { (u, u + g.advance) };
            p.letters.push(Letter { from: g.from, to: g.to, u0, u1 });
            p.u0 = p.u0.min(u0);
            p.u1 = p.u1.max(u1);
        }
        pen = next(u);
    }
    out.extend(open.map(|(p, _)| p));
    // Bold is often faked by showing the same string again a hair away.
    let mut seen: HashMap<u64, Vec<(f32, f32)>> = HashMap::new();
    out.retain_mut(|p| {
        while p.letters.last().is_some_and(|l| l.from == INFERRED) {
            p.letters.pop();
        }
        // Outside the page there is nothing to see or to select.
        let [dx, dy] = p.dir;
        let (cu, cv) = (0.5 * (p.u0 + p.u1), 0.5 * (p.top + p.bottom));
        let (x, y) = (cu * dx - cv * dy, cu * dy + cv * dx);
        let reach = 0.5 * (p.u1 - p.u0).max(p.bottom - p.top);
        if p.letters.is_empty() || !(x > -reach && y > -reach && x < w + reach && y < h + reach) {
            return false;
        }
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for b in p.letters.iter().filter(|l| l.from != INFERRED).flat_map(|l| text(l).bytes()) {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
        let places = seen.entry(hash).or_default();
        if places.iter().rev().take(64).any(|(u, v)| (u - p.u0).abs() < 0.12 * p.em && (v - p.v).abs() < 0.12 * p.em) {
            return false;
        }
        places.push((p.u0, p.v));
        true
    });
    out
}

// ---------------------------------------------------------------------------------------------
// Columns
// ---------------------------------------------------------------------------------------------

/// Occupied stretches along the lines, sorted and apart from each other by at least a gutter.
fn occupied(pieces: &[Piece], of: &[usize], gutter: f32) -> Vec<(f32, f32)> {
    let mut v: Vec<(f32, f32)> = of.iter().map(|&i| (pieces[i].u0, pieces[i].u1)).collect();
    merge(&mut v, gutter);
    v
}

fn merge(v: &mut Vec<(f32, f32)>, gutter: f32) {
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut n = 0;
    for i in 0..v.len() {
        if n > 0 && v[i].0 - v[n - 1].1 < gutter {
            v[n - 1].1 = v[n - 1].1.max(v[i].1);
        } else {
            v[n] = v[i];
            n += 1;
        }
    }
    v.truncate(n);
}

/// Cuts a set of pieces into units that are read one after the other: first into bands that share
/// their gutters, then those into columns.
fn split(pieces: &[Piece], mut of: Vec<usize>, depth: usize, out: &mut Vec<Vec<usize>>) {
    if of.len() < 2 * PROSE_LINES || depth >= MAX_SPLITS {
        out.push(of);
        return;
    }
    let mut ems: Vec<f32> = of.iter().map(|&i| pieces[i].em).collect();
    let mid = ems.len() / 2;
    let gutter = GUTTER * *ems.select_nth_unstable_by(mid, f32::total_cmp).1;
    of.sort_by(|&a, &b| pieces[a].top.total_cmp(&pieces[b].top));
    // Bands of pieces with nothing across the space between them, joined while a gutter survives.
    let mut zones: Vec<(Vec<usize>, Vec<(f32, f32)>)> = Vec::new();
    let mut start = 0;
    let mut end = f32::MIN;
    for k in 0..=of.len() {
        // The tails of letters reach a little into the next line.
        let cut = k == of.len() || {
            let p = &pieces[of[k]];
            k > start && p.top + 0.1 * p.em > end
        };
        if cut {
            let band = &of[start..k];
            let taken = occupied(pieces, band, gutter);
            let joined = zones.last_mut().is_some_and(|(z, u)| {
                let mut both = u.clone();
                both.extend(&taken);
                merge(&mut both, gutter);
                if (both.len() > 1) == (u.len() > 1) && (both.len() > 1 || taken.len() == 1) {
                    z.extend(band);
                    *u = both;
                    return true;
                }
                false
            });
            if !joined && !band.is_empty() {
                zones.push((band.to_vec(), taken));
            }
            start = k;
            end = f32::MIN;
        }
        if let Some(&i) = of.get(k) {
            end = end.max(pieces[i].bottom);
        }
    }
    // Neighbouring bands read across anyway belong together.
    let mut across: Vec<usize> = Vec::new();
    for (zone, taken) in zones {
        match columns(pieces, &zone, &taken) {
            Some((left, right)) => {
                if !across.is_empty() {
                    out.push(std::mem::take(&mut across));
                }
                split(pieces, left, depth + 1, out);
                split(pieces, right, depth + 1, out);
            }
            None => across.extend(zone),
        }
    }
    if !across.is_empty() {
        out.push(across);
    }
}

/// The two sides of the widest gutter that has prose on both.
fn columns(pieces: &[Piece], zone: &[usize], taken: &[(f32, f32)]) -> Option<(Vec<usize>, Vec<usize>)> {
    let prose = |side: &[usize]| {
        let mut base: Vec<f32> = side.iter().map(|&i| pieces[i].v).collect();
        base.sort_by(f32::total_cmp);
        base.dedup_by(|b, a| (*b - *a).abs() < 2.0);
        let letters: usize = side.iter().map(|&i| pieces[i].letters.len()).sum();
        base.len() >= PROSE_LINES && letters >= PROSE_CHARS * base.len()
    };
    let mut gutters: Vec<(f32, f32)> = taken.windows(2).map(|w| (w[1].0 - w[0].1, 0.5 * (w[0].1 + w[1].0))).collect();
    gutters.sort_by(|a, b| b.0.total_cmp(&a.0));
    gutters.iter().take(4).find_map(|(_, at)| {
        let (left, right): (Vec<usize>, Vec<usize>) = zone.iter().partition(|&&i| pieces[i].u0 < *at);
        (prose(&left) && prose(&right)).then_some((left, right))
    })
}

// ---------------------------------------------------------------------------------------------
// Lines
// ---------------------------------------------------------------------------------------------

/// Turns the pieces `of` into lines from top to bottom.
fn read_lines(pieces: &[Piece], mut of: Vec<usize>, pool: &str, out: &mut Vec<TextLine>) {
    of.sort_by(|&a, &b| pieces[a].v.total_cmp(&pieces[b].v).then(pieces[a].u0.total_cmp(&pieces[b].u0)));
    let mut lines: Vec<(Vec<usize>, usize)> = Vec::new();
    for &i in &of {
        let p = &pieces[i];
        // Raised and lowered pieces sort before or after the line they belong to, so a few lines
        // back are looked at.
        let found = lines.iter_mut().rev().take(3).find(|(_, core)| {
            let c = &pieces[*core];
            let (hp, hc) = (p.bottom - p.top, c.bottom - c.top);
            let shared = p.bottom.min(c.bottom) - p.top.max(c.top);
            // An initial several lines tall belongs to the line it stands on.
            let alike = hp.max(hc) < 1.8 * hp.min(hc);
            if alike { shared > 0.5 * hp.min(hc) } else { (p.v - c.v).abs() < 0.35 * hp.min(hc) }
        });
        match found {
            Some((members, core)) => {
                members.push(i);
                let c = &pieces[*core];
                if p.bottom - p.top > 1.05 * (c.bottom - c.top) {
                    *core = i;
                }
            }
            None => lines.push((vec![i], i)),
        }
    }
    lines.sort_by(|a, b| pieces[a.1].v.total_cmp(&pieces[b.1].v));
    // The usual step between lines tells a paragraph from the next one.
    let mut steps: Vec<f32> = lines.windows(2).map(|w| pieces[w[1].1].v - pieces[w[0].1].v).collect();
    let step = if steps.is_empty() {
        f32::MAX
    } else {
        let mid = steps.len() / 2;
        *steps.select_nth_unstable_by(mid, f32::total_cmp).1
    };
    let mut before: Option<usize> = None;
    for (members, core) in lines {
        let apart = before.is_none_or(|b| {
            let (b, c) = (&pieces[b], &pieces[core]);
            let tall = (b.bottom - b.top).max(c.bottom - c.top);
            c.v - b.v > 1.35 * step.max(tall) || (b.em / c.em).max(c.em / b.em) > 1.25
        });
        before = Some(core);
        out.extend(line(pieces, members, core, apart, pool));
    }
}

fn right_to_left(c: char) -> bool {
    matches!(u32::from(c), 0x590..=0x8ff | 0xfb1d..=0xfdff | 0xfe70..=0xfeff | 0x1_0800..=0x1_0fff | 0x1_e800..=0x1_efff)
}

/// Joins the pieces of a line.
fn line(pieces: &[Piece], mut members: Vec<usize>, core: usize, apart: bool, pool: &str) -> Option<TextLine> {
    members.sort_by(|&a, &b| pieces[a].u0.total_cmp(&pieces[b].u0));
    let text = |l: &Letter| pool.get(l.from as usize..l.to as usize).unwrap_or("");
    // Letters with the piece they come from, in the order they are seen.
    let mut seen: Vec<(Letter, usize)> = Vec::new();
    let mut end = 0.0f32;
    for &i in &members {
        let p = &pieces[i];
        if let Some((_, before)) = seen.last()
            && p.u0 - end > SPACE * p.em.min(pieces[*before].em)
        {
            seen.push((Letter { from: INFERRED, to: 0, u0: end, u1: p.u0 }, i));
        }
        seen.extend(p.letters.iter().map(|l| (*l, i)));
        end = end.max(p.u1);
        if seen.len() == p.letters.len() {
            end = p.u1;
        }
    }
    if seen.iter().any(|(l, _)| l.from != INFERRED && text(l).chars().any(right_to_left)) {
        seen = logical_order(seen, pieces, &text);
    }
    let c = &pieces[core];
    let mut out =
        TextLine { text: String::new(), chars: Vec::with_capacity(seen.len()), dir: c.dir, top: c.top, bottom: c.bottom, apart };
    for (l, i) in &seen {
        let p = &pieces[*i];
        let space = l.from == INFERRED;
        if space && (out.text.is_empty() || out.text.ends_with(' ')) {
            continue;
        }
        out.chars.push(TextChar { at: out.text.len() as u32, u0: l.u0, u1: l.u1.max(l.u0), top: p.top, bottom: p.bottom });
        out.text.push_str(if space { " " } else { text(l) });
        out.top = out.top.min(p.top);
        out.bottom = out.bottom.max(p.bottom);
    }
    if out.text.ends_with(' ') && out.chars.last().is_some_and(|c| c.at as usize + 1 == out.text.len()) {
        out.text.pop();
        out.chars.pop();
    }
    (!out.text.trim().is_empty()).then_some(out)
}

/// Puts a line with Arabic or Hebrew, given as seen from left to right, in the order it is read:
/// what the bidirectional algorithm did, undone for the cases that matter (one base direction, one
/// level of the other inside it).
fn logical_order<'t>(seen: Vec<(Letter, usize)>, pieces: &[Piece], text: &impl Fn(&Letter) -> &'t str) -> Vec<(Letter, usize)> {
    // Such glyphs may have been shown in either order, so only their places count.
    let mut glyphs: Vec<(Letter, usize)> = seen.into_iter().filter(|(l, _)| l.from != INFERRED).collect();
    glyphs.sort_by(|a, b| (a.0.u0 + a.0.u1).total_cmp(&(b.0.u0 + b.0.u1)));
    let mut spaced: Vec<(Letter, usize)> = Vec::with_capacity(glyphs.len() + 16);
    for g in glyphs {
        if let Some((l, _)) = spaced.last()
            && g.0.u0 - l.u1 > SPACE * pieces[g.1].em
        {
            spaced.push((Letter { from: INFERRED, to: 0, u0: l.u1, u1: g.0.u0 }, g.1));
        }
        spaced.push(g);
    }
    /// 1 for right to left, -1 for left to right, 0 for neither.
    fn way(s: &str) -> i32 {
        s.chars().find_map(|c| if right_to_left(c) { Some(1) } else { c.is_alphanumeric().then_some(-1) }).unwrap_or(0)
    }
    let ways: Vec<i32> = spaced.iter().map(|(l, _)| if l.from == INFERRED { 0 } else { way(text(l)) }).collect();
    let base = if ways.iter().sum::<i32>() >= 0 { 1 } else { -1 };
    // Every stretch against the base direction, with what is enclosed in it, turns around.
    let mut i = 0;
    while i < spaced.len() {
        if ways[i] == -base {
            let mut last = i;
            let mut j = i;
            while j < spaced.len() && ways[j] != base {
                if ways[j] == -base {
                    last = j;
                }
                j += 1;
            }
            if let Some(s) = spaced.get_mut(i..=last) {
                s.reverse();
            }
            i = j;
        } else {
            i += 1;
        }
    }
    if base == 1 {
        spaced.reverse();
    }
    spaced
}

#[cfg(test)]
mod tests {
    use super::*;
    use h1_core::geom::IRect;

    /// A document of one page with the given page entries, content and further objects (from 10 up).
    fn doc(page: &str, content: &str, more: &str) -> Arc<Document> {
        let pdf = format!(
            "%PDF-1.7\n1 0 obj\n<</Type/Catalog/Pages 2 0 R>>\nendobj\n2 0 obj\n<</Type/Pages/Kids[3 0 R]/Count 1>>\nendobj\n\
             3 0 obj\n<</Type/Page/Parent 2 0 R/MediaBox[0 0 400 300]/Contents 4 0 R\
             /Resources<</Font<</F 5 0 R/G 10 0 R>>/XObject<</X 11 0 R>>>>{page}>>\nendobj\n\
             4 0 obj\n<</Length {}>>\nstream\n{content}\nendstream\nendobj\n\
             5 0 obj\n<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>\nendobj\n\
             {more}\ntrailer\n<</Root 1 0 R/Size 100>>\n%%EOF\n",
            content.len()
        );
        Arc::new(Document::from_bytes(pdf.into_bytes()).unwrap())
    }

    fn page(page: &str, content: &str, more: &str) -> PageText {
        TextExtractor::new(doc(page, content, more)).page(0, None).unwrap()
    }

    fn lines(content: &str) -> Vec<String> {
        page("", content, "").lines.into_iter().map(|l| l.text).collect()
    }

    fn close(a: [f32; 4], b: [f32; 4]) {
        assert!(a.iter().zip(&b).all(|(a, b)| (a - b).abs() < 0.02), "{a:?} != {b:?}");
    }

    #[test]
    fn words_from_gaps() {
        // Spaces as characters, as TJ jumps, as separate moves, and kerning that is none.
        assert_eq!(lines("BT /F 10 Tf 20 200 Td (one two) Tj ET"), ["one two"]);
        assert_eq!(lines("BT /F 10 Tf 20 200 Td [(o)20(ne)-300(t)-40(wo)] TJ ET"), ["one two"]);
        assert_eq!(lines("BT /F 10 Tf 20 200 Td (one) Tj 20 0 Td (two) Tj ET"), ["one two"]);
        // Letter-spaced text stays whole, and word spacing opens no second space.
        assert_eq!(lines("BT /F 10 Tf 2 Tc 5 Tw 20 200 Td (one two) Tj ET"), ["one two"]);
        // Shown twice for boldness.
        assert_eq!(lines("BT /F 10 Tf 20 200 Td (bold) Tj ET BT /F 10 Tf 20.2 200 Td (bold) Tj ET"), ["bold"]);
        assert_eq!(lines("BT /F 10 Tf 20 200 Td (x) Tj 6 Tf 4 Ts (2) Tj /F 10 Tf 0 Ts ( y) Tj ET").len(), 1);
    }

    #[test]
    fn places_of_characters() {
        let t = page("", "BT /F 10 Tf 20 200 Td (AB \\223C) Tj ET", "");
        let l = &t.lines[0];
        assert_eq!(l.text, "AB \u{201c}C");
        // Helvetica: A and B are 667 wide, the space 278 and the quote 333.
        close(l.span(0..1).unwrap(), [20.0, 92.0, 26.67, 102.0]);
        close(l.span(1..2).unwrap(), [26.67, 92.0, 33.34, 102.0]);
        close(l.span(3..6).unwrap(), [36.12, 92.0, 39.45, 102.0]);
        assert_eq!(l.words().collect::<Vec<_>>(), [0..2, 3..7]);
        assert_eq!(l.span(7..9), None);
        // Turned pages turn the text with them.
        let t = page("/Rotate 90", "BT /F 10 Tf 20 200 Td (A) Tj ET", "");
        assert_eq!((t.size, t.lines[0].angle()), ([300.0, 400.0], 90.0));
        let s = t.lines[0].span(0..1).unwrap();
        assert_eq!(t.lines[0].point(s[0], s[1]).map(f32::round), [208.0, 20.0]);
    }

    #[test]
    fn reading_order() {
        // Bottom line first in the file, and a row in two pieces.
        assert_eq!(lines("BT /F 10 Tf 20 100 Td (last) Tj 0 100 Td (first) Tj 150 0 Td (right) Tj ET"), ["first right", "last"]);
        // A title over two columns whose lines do not meet, shown row by row.
        let mut s = "BT /F 14 Tf 20 280 Td (A title across both of the columns below it) Tj ET ".to_string();
        for i in 0..4 {
            s += &format!("BT /F 10 Tf 20 {} Td (left column line {i} prose) Tj ET ", 250 - 12 * i);
            s += &format!("BT /F 10 Tf 210 {} Td (right column line {i} prose) Tj ET ", 246 - 12 * i);
        }
        let got = lines(&s);
        assert_eq!(got.len(), 9);
        assert_eq!((got[1].as_str(), got[4].as_str(), got[5].as_str()), ("left column line 0 prose", "left column line 3 prose", "right column line 0 prose"));
        // The same shape with short cells is a table.
        let mut s = String::new();
        for i in 0..4 {
            s += &format!("BT /F 10 Tf 20 {} Td (item {i}) Tj 200 0 Td ({i}.50) Tj ET ", 250 - 12 * i);
        }
        assert_eq!(lines(&s)[1], "item 1 1.50");
        let t = page("", "BT /F 10 Tf 20 200 Td 12 TL (a) Tj T* (b) Tj T* (c) Tj 0 -30 Td (d) Tj ET", "");
        assert_eq!(t.plain(), "a\nb\nc\n\nd\n");
    }

    #[test]
    fn fonts_with_two_byte_codes() {
        let cmap = "1 begincodespacerange <0000> <FFFF> endcodespacerange 2 beginbfchar <0003> <0020> <0010> <D835DC00> endbfchar \
                    1 beginbfrange <0021> <0023> <4E2D> endbfrange";
        let font = format!(
            "10 0 obj\n<</Type/Font/Subtype/Type0/BaseFont/X/Encoding/Identity-H/ToUnicode 12 0 R/DescendantFonts[<</Type/Font/Subtype/CIDFontType0\
             /BaseFont/X/DW 1000/W[3[250] 16 16 700]/CIDSystemInfo<</Registry(Adobe)/Ordering(Identity)/Supplement 0>>>>]>>\nendobj\n\
             12 0 obj\n<</Length {}>>\nstream\n{cmap}\nendstream\nendobj",
            cmap.len()
        );
        let t = page("", "BT /G 10 Tf 20 200 Td <00210022000300100023> Tj ET", &font);
        let l = &t.lines[0];
        assert_eq!(l.text, "\u{4e2d}\u{4e2e} \u{1d400}\u{4e2f}");
        let across = |r: std::ops::Range<usize>| l.span(r).map(|s| [s[0], 0.0, s[2], 0.0]).unwrap();
        close(across(3..6), [30.0, 0.0, 40.0, 0.0]);
        close(across(7..11), [42.5, 0.0, 49.5, 0.0]);
        // One of the collections of Adobe, with nothing in the file that says what the codes stand for.
        let font = "10 0 obj\n<</Type/Font/Subtype/Type0/BaseFont/M/Encoding/90ms-RKSJ-H/DescendantFonts[<</Type/Font/Subtype/CIDFontType0/BaseFont/M\
                    /CIDSystemInfo<</Registry(Adobe)/Ordering(Japan1)/Supplement 2>>>>]>>\nendobj";
        let t = page("", "BT /G 10 Tf 20 200 Td <82a08abf> Tj ET", font);
        assert_eq!(t.lines[0].text, "あ漢");
        close(t.lines[0].span(3..6).map(|s| [s[0], 0.0, s[2], 0.0]).unwrap(), [30.0, 0.0, 40.0, 0.0]);
    }

    #[test]
    fn hebrew_reads_from_the_right() {
        let cmap = "beginbfrange <61> <7a> <05D0> endbfrange";
        let font = format!(
            "10 0 obj\n<</Type/Font/Subtype/Type1/BaseFont/Helvetica/ToUnicode 12 0 R>>\nendobj\n\
             12 0 obj\n<</Length {}>>\nstream\n{cmap}\nendstream\nendobj",
            cmap.len()
        );
        // On the page, from the left: gimel bet alef, space, 12, space, he dalet.
        let t = page("", "BT /G 10 Tf 20 200 Td (cba) Tj /F 10 Tf ( 12 ) Tj /G 10 Tf (ed) Tj ET", &font);
        assert_eq!(t.lines[0].text, "\u{5d3}\u{5d4} 12 \u{5d0}\u{5d1}\u{5d2}");
    }

    #[test]
    fn forms_marks_and_invisible_text() {
        let form = |s: &str| {
            format!("11 0 obj\n<</Type/XObject/Subtype/Form/BBox[0 0 9 9]/Matrix[1 0 0 1 100 0]/Resources<</Font<</F 5 0 R>>>>/Length {}>>\nstream\n{s}\nendstream\nendobj", s.len())
        };
        let t = page("", "q 2 0 0 2 0 0 cm /X Do Q", &form("BT /F 10 Tf 3 Tr 5 50 Td (scan) Tj ET"));
        assert_eq!(t.lines[0].text, "scan");
        close(t.lines[0].span(0..1).unwrap(), [210.0, 184.0, 220.0, 204.0]);
        // A form that draws itself ends, and so does an EMC too many.
        assert_eq!(page("", "/X Do", &form("EMC /X Do BT /F 9 Tf (a) Tj ET")).lines.len(), 1);
        let marked = "BT /F 10 Tf 20 200 Td /Span<</ActualText(office)>>BDC (o#ce) Tj EMC ( x) Tj ET";
        assert_eq!(lines(marked), ["office x"]);
        // Images inside the content are stepped over, whatever their bytes look like.
        let inline = "BI /W 2 /H 1 /BPC 8 /CS /G ID (( EI BT /F 10 Tf 20 200 Td (after) Tj ET";
        assert_eq!(lines(inline), ["after"]);
    }

    #[test]
    fn regions_are_cut_from_the_same_image() {
        let content = "0.2 0.4 0.9 rg 30 30 200.5 90.25 re f 3 w 1 0 0 RG 10 10 m 390 290 l S \
                       0 g BT /F 31 Tf 20.3 200.7 Td (Seamless tiles) Tj ET /X Do";
        let form = "11 0 obj\n<</Type/XObject/Subtype/Form/BBox[0 0 99 99]/Group<</S/Transparency/I true>>/Matrix[1 .1 0 1 100 90]/Length 40>>\n\
                    stream\n0 1 0 rg 0 0 60 60 re f 1 0 0 RG 5 5 m 9 90 l S\nendstream\nendobj";
        for rotate in ["", "/Rotate 90", "/Rotate 180/CropBox[10 20 333 222]", "/Rotate 270/UserUnit 2"] {
            let doc = doc(rotate, content, form);
            let mut r = crate::Renderer::shared(doc.clone());
            let side = 997;
            let whole = r.render(0, side, None).unwrap();
            let frame = PageFrame::of(&doc.page(0).unwrap());
            assert_eq!((frame.pixels(side), frame.size()), ((whole.width, whole.height), whole.pt));
            let step = 256;
            for y in (0..whole.height).step_by(step) {
                for x in (0..whole.width).step_by(step) {
                    let rect = IRect::new(x as i32, y as i32, (x + step) as i32, (y + step) as i32);
                    // Groups drawn for a second time go through a texture, tiles or not.
                    r.reset();
                    let t = r.render_region(0, side, rect, None).unwrap();
                    assert_eq!((t.width, t.height), (step.min(whole.width - x), step.min(whole.height - y)));
                    for (row, line) in t.rgb.chunks_exact(3 * t.width).enumerate() {
                        let from = 3 * ((y + row) * whole.width + x);
                        assert!(line == &whole.rgb[from..from + line.len()], "{rotate} {x},{y}+{row}");
                    }
                }
            }
        }
    }

    #[test]
    fn regions_out_of_range() {
        let mut r = crate::Renderer::shared(doc("", "", ""));
        assert!(r.render_region(0, 0, IRect::new(0, 0, 9, 9), None).is_err());
        assert!(r.render_region(0, 400, IRect::new(400, 0, 500, 9), None).is_err());
        assert!(r.render_region(0, 1 << 18, IRect::new(0, 0, i32::MAX, i32::MAX), None).is_err());
        assert!(r.render_region(7, 400, IRect::new(0, 0, 9, 9), None).is_err());
        let far = r.render_region(0, 1 << 18, IRect::new((1 << 18) - 8, 0, i32::MAX, 5), None).unwrap();
        assert_eq!((far.width, far.height), (8, 5));
    }
}
