//! The drawing tape: the paint operations of a page, recorded while its content is interpreted
//! and painted afterwards band by band, on every thread.
//!
//! A band is a few rows of the page, small enough for its pixels to stay in the cache of the
//! core that paints it. Every operation is filed under the bands it can touch; a band replays
//! its operations in order on a canvas of its own and turns the result into 8-bit rows of the
//! output. No full-page canvas exists unless the tape grows so long that it has to be played
//! before the page ends: then the band canvases are kept and the next stretch goes on top.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use h1_core::cov::Cov;
use h1_core::geom::IRect;
use h1_core::later::Later;
use h1_core::raster::{Raster, Scratch, Shape};
use h1_core::sys::{Fresh, SharedMut, limit, pool};

use crate::canvas::{Blend, Canvas, Chain, Clip, Coat, Paint, Rest, Shader, SoftMask, Source, dabs, dabs_in, rgb8};
use crate::clip::{
    ClipNode, ClipWork, Cover, MARK_DEPTH, SampleScan, SpanGrid, clip_samples, collect_step_nodes, commit_span, commit_veil, each_px, intersect_chain_leaf_to_root, intersect_clip_shape,
    intersect_raster_shape, is_descendant,
};
use crate::seam::Seams;
use crate::speck::{Speck, Specks};

/// A run of plain paint this long that would cover its band this many times over is laid from
/// the front (see `canvas::Behind`).
const COATS: usize = 32;
const COATS_OVER: i64 = 8;
/// Operations kept before the tape is played ahead of time.
const MAX_CMDS: usize = 1 << 17;
/// Bytes of coverage and outlines kept before the tape is played ahead of time.
const MAX_BYTES: usize = 384 << 20;
/// Bytes of images, shadings and masks kept before the tape is played ahead of time.
const MAX_HELD: usize = 512 << 20;
/// Outlines of the shapes left for later that a thread makes at a time, or a few more (see
/// [`Tape::ripen`]): what they take is as the outlines they are of, one a line of letters and the
/// next a single one.
const RIPEN: usize = 32;
/// What a line to stroke counts for among them.
const RIPEN_LINE: usize = 8;
/// Values (pixels × 4) of a band canvas: about what fits in a second-level cache.
pub(crate) const BAND_VALUES: i32 = 1 << 17;
/// Parts of that size below which work is not shared out among the threads: waking them costs
/// about what a part or two take.
pub(crate) const PARTS_WORTH: usize = 4;

/// In the list of a band: what follows is not an operation but a run of its dabs, from the index in
/// the other bits to the one in the next entry.
const DABS: u32 = 1 << 31;
/// With `DABS`, and nothing more to it: the runs that follow are of the store of dabs whose number is
/// in the other bits, nought being that of the band.
const STORE: u32 = 1 << 30;
/// With `DABS` and `STORE`: the runs that follow are painted with the blend mode whose number is in
/// the other bits (see [`Blend::ALL`]) instead.
const MODE: u32 = 1 << 29;
/// Dabs of a band from which another tape's are taken over in their own store instead of copied.
const MOVED: usize = 1 << 8;
/// No run of dabs is open in a band.
const SHUT: u32 = u32::MAX;

/// Ink on one pixel: a colour laid over it with opacity `a`. Thousands of shapes far smaller than a
/// pixel are painted as their dabs, with the ink each of them has.
#[derive(Clone, Copy)]
pub struct Dab {
    pub x: i32,
    pub y: i32,
    pub a: f32,
    /// The colour, times the opacity.
    pub ink: [f32; 3],
}

impl Dab {
    #[inline(always)]
    pub fn new(x: i32, y: i32, a: f32, rgb: [f32; 3]) -> Dab {
        Dab { x, y, a, ink: [rgb[0] * a, rgb[1] * a, rgb[2] * a] }
    }

    /// Leaves the part `k` of it.
    #[inline(always)]
    fn scale(&mut self, k: f32) {
        self.a *= k;
        for c in &mut self.ink {
            *c *= k;
        }
    }

    /// Lays `d` over this one: a dab that does what the two of them do, one after the other.
    #[inline(always)]
    fn over(&mut self, d: &Dab) {
        let k = 1.0 - d.a;
        self.a = self.a * k + d.a;
        for (c, n) in self.ink.iter_mut().zip(d.ink) {
            *c = *c * k + n;
        }
    }
}

/// Dabs in a run from which those that fall on the same pixel are looked for, to be made one.
const CROWD: usize = 1 << 10;

pub enum Ink {
    Solid([f32; 3]),
    Shader(Arc<dyn Shader>),
}

/// An owned [`Paint`].
pub struct Pen {
    pub ink: Ink,
    pub alpha: f32,
    pub blend: Blend,
    pub smask: Option<Arc<SoftMask>>,
}

impl Pen {
    pub fn of(p: &Paint<'_>) -> Pen {
        Pen {
            ink: match p.src {
                Source::Solid(c) => Ink::Solid(c),
                Source::Shader(s) => Ink::Shader(s.clone()),
            },
            alpha: p.alpha,
            blend: p.blend,
            smask: p.smask.cloned(),
        }
    }

    #[inline]
    fn paint(&self) -> Paint<'_> {
        Paint {
            src: match &self.ink {
                Ink::Solid(c) => Source::Solid(*c),
                Ink::Shader(s) => Source::Shader(s),
            },
            alpha: self.alpha,
            blend: self.blend,
            smask: self.smask.as_ref(),
        }
    }
}

enum Cmd {
    Fill { cov: Arc<Cov>, clip: Clip, pen: Pen },
    Shape { shape: Shape, clip: Clip, pen: Pen },
    /// A fill and the stroke over it, painted as one object (see [`Canvas::fill_both`]).
    Both { fill: Shape, stroke: Shape, clip: Clip, pens: Box<[Pen; 2]> },
    Area { clip: Clip, pen: Pen },
    /// A shape still to be made (see [`Tape::later`]). None is left when the bands are painted.
    Later { later: Box<Unripe>, clip: Clip, pen: Pen },
    /// What is left of one that came to nothing: no band has it.
    Gone,
    Push { rect: IRect, isolated: bool, knockout: bool, track_alpha: bool },
    Pop { clip: Clip, alpha: f32, blend: Blend, smask: Option<Arc<SoftMask>> },
}

/// A shape left for later, and what was counted for it when it was recorded.
struct Unripe {
    later: Later,
    /// Where the paint of the group it was recorded in can reach.
    rect: IRect,
    work: u64,
    bytes: usize,
    /// Its paint is a plain colour laid the usual way.
    plain: bool,
    /// Which way the shapes that have joined it lie from each other (see [`Later::clear_of`]).
    way: Option<bool>,
    /// The first and the last of the bands it is filed under.
    span: (u32, u32),
}

/// Most outlines of a shape left for later that others have joined (see [`Tape::join_later`]): a
/// shape is swept row by row with all that crosses the row at hand.
const JOINED: usize = 64;

pub struct Tape {
    w: i32,
    h: i32,
    /// Rows per band.
    rows: i32,
    cmds: Vec<Cmd>,
    /// The operations whose shape is still to be made, in order.
    laters: Vec<u32>,
    /// One more than the index of the last operation recorded, when its shape is still to be made
    /// and nothing has been recorded after it: neither an operation nor a dab. Nought otherwise.
    tail: u32,
    /// Indices into `cmds` for every band, in order, and its runs of dabs (see `DABS`).
    bins: Vec<Vec<u32>>,
    /// The dabs of every band.
    dabs: Vec<Vec<Dab>>,
    /// Other stores of dabs, taken over from the tapes appended to this one (see `STORE`).
    stores: Vec<Vec<Dab>>,
    /// Where in the list of each band the end of its open run of dabs is.
    open: Vec<u32>,
    /// The store that the list of each band is left on (see `STORE`): nought is its own.
    using: Vec<u32>,
    /// The blend mode that the list of each band is left on (see `MODE`).
    mode_on: Vec<Blend>,
    /// For the pixels of each band with many dabs, the last one on each, counted from one. One from
    /// before the open run began says nothing.
    last: Vec<Vec<u32>>,
    /// Marks painted after all the rest, not laid as dabs yet since more may join them…
    specks: Specks,
    /// … and, on a tape that is held, those painted before all the rest: they may join the last of
    /// the tape it is appended to.
    ahead_of_all: Option<Box<Specks>>,
    /// The band of every row.
    band_of: Vec<u32>,
    /// The open groups, the page first: where paint can reach, and whether it is a knockout group.
    groups: Vec<(IRect, bool)>,
    bytes: usize,
    /// The band canvases, once the tape has been played ahead of time.
    kept: Vec<Canvas>,
    /// Never played ahead of time: it is to be appended to another (see [`Tape::append`]).
    held: bool,
    /// The clip of the last operation that painted a whole clip, whose size is in `bytes`.
    clip_seen: usize,
    /// Clip nodes already accounted for in `bytes`.
    clips: HashSet<usize>,
    /// Some operation recorded is under a nest of clips (see `clip_run`).
    nested: bool,
    /// The clip that the dabs laid from now on are under (see [`Tape::under`])…
    under: Option<Arc<ClipNode>>,
    /// … what that clip lets through, as far as this tape had to work it out for itself (see
    /// [`ClipNode::cover`])…
    own: Option<Box<Cover>>,
    /// … the soft mask they are under, and the blend mode they are painted with.
    masked: Option<Arc<SoftMask>>,
    mode: Blend,
    /// The buffers behind the paint of the operations recorded, and how many bytes they are.
    buffers: HashSet<usize>,
    holding: usize,
    /// On a tape that is held, the clips and the buffers it has come to keep since it was last asked
    /// (see [`Tape::weight`]), which other tapes may keep as well: what tells each from the others,
    /// and its bytes…
    fresh: Vec<(usize, usize)>,
    /// … and how many of `bytes` are of such clips.
    shared: usize,
    /// The band canvases watch for edges that meet (see `canvas::Probe`).
    watch: bool,
    /// How many met, in the bands painted so far that are not kept.
    met: AtomicU64,
    /// What it takes to paint all that was recorded, by a rough count: about a nanosecond each.
    work: u64,
    /// When to give up painting, and whether that has happened.
    until: Option<Instant>,
    late: AtomicBool,
}

/// What the samples of a run of paint under clips are painted with (see [`Tape::replay_clipped`]).
#[derive(Clone, Copy)]
enum Tint<'a> {
    /// Nothing: what is under the run is seen there.
    None,
    Flat([f32; 3]),
    /// A colour for each pixel, that hides what is under it.
    Shade(&'a dyn Shader),
}

impl Tint<'_> {
    fn of(ink: &Ink) -> Tint<'_> {
        match ink {
            Ink::Solid(c) => Tint::Flat(*c),
            Ink::Shader(s) => Tint::Shade(&**s),
        }
    }
}

/// An operation of a run of paint under clips: its clip, its shape if it is less than all the clip
/// lets through, and what it paints with.
struct RunOp<'a> {
    clip: &'a Clip,
    part: Option<&'a Shape>,
    tint: Tint<'a>,
}

/// Adds to `acc`, the pixels of `rect`, `w` to a row, the 1/8-pixel span `[x0, x1)` of the samples
/// of its row `r` as painted with `tint`. `buf` is room for the colours of a row.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn lay(acc: &mut [[f32; 4]], w: usize, rect: IRect, tint: Tint<'_>, buf: &mut Vec<f32>, r: usize, x0: i32, x1: i32) {
    match tint {
        Tint::None => {}
        Tint::Flat(c) => commit_span(acc, r * w, x0, x1, c[0], c[1], c[2]),
        Tint::Shade(s) => {
            let p0 = (x0 >> 3) as usize;
            let p1 = ((x1 - 1) >> 3) as usize;
            buf.clear();
            buf.resize((p1 + 1 - p0) * 4, 0.0);
            crate::canvas::shade_row(s, rect.y0 + r as i32, rect.x0 + p0 as i32, rect.y1, buf);
            let row = &mut acc[r * w..(r + 1) * w];
            each_px(x0, x1, |p, k| {
                let c = &buf[(p - p0) * 4..][..3];
                let a = &mut row[p];
                a[0] += c[0] * k;
                a[1] += c[1] * k;
                a[2] += c[2] * k;
                a[3] += k;
            });
        }
    }
}

/// Leaves in `grid` what of it is inside `cut`, if given, and inside the clips `steps`, telling
/// `on_dead` of the spans that go.
fn narrow<F: FnMut(usize, i32, i32)>(grid: &mut SpanGrid, cut: Option<IRect>, steps: &[&ClipNode], scan: &mut SampleScan, mut on_dead: F) {
    if grid.is_empty() {
        return;
    }
    if let Some(r) = cut {
        grid.kill_outside_rect(r, &mut on_dead);
    }
    for &node in steps {
        if grid.is_empty() {
            break;
        }
        intersect_clip_shape(grid, &node.shape, scan, &mut on_dead);
    }
}

/// Takes away from `parts` those with no samples left, for `spare`.
fn shed(parts: &mut Vec<(SpanGrid, Tint<'_>)>, spare: &mut Vec<SpanGrid>) {
    let mut k = 0;
    while k < parts.len() {
        if parts[k].0.is_empty() {
            spare.push(parts.remove(k).0);
        } else {
            k += 1;
        }
    }
}

/// Where the bands of a page are painted as 8-bit RGB: what the page is handed over in.
pub trait Paper: Sized {
    /// A page that is already in one piece.
    fn whole(rgb: Vec<u8>) -> Self;

    /// A page of `total` bytes in `n` bands of `band` bytes each, the last one of what is left:
    /// `paint(i, bytes)` writes every byte of band `i`, on whichever thread of the pool takes it.
    fn lay<F: Fn(usize, &mut [u8]) + Sync>(total: usize, band: usize, n: usize, paint: F) -> Self;
}

impl Paper for Vec<u8> {
    fn whole(rgb: Vec<u8>) -> Vec<u8> {
        rgb
    }

    fn lay<F: Fn(usize, &mut [u8]) + Sync>(total: usize, band: usize, n: usize, paint: F) -> Vec<u8> {
        let mut out = vec![0u8; total];
        let shared = SharedMut::new(&mut out[..]);
        pool().run(n, |i| {
            // SAFETY: the bands are disjoint row ranges of the output.
            let all = unsafe { shared.get() };
            let a = i * band;
            let b = (a + band).min(all.len());
            paint(i, &mut all[a..b]);
        });
        out
    }
}

/// A page as 8-bit RGB, rows from the top: in one piece, or in pieces that follow one another.
pub enum Pixels {
    Whole(Vec<u8>),
    Apart(Bands),
}

/// A page in blocks of memory apart, each of its bands whole in one of them.
pub struct Bands {
    blocks: Vec<Fresh>,
    /// For each band, the block it is in and where in the block it starts.
    at: Vec<(u32, usize)>,
    /// Bytes of a band; the last one has what is left.
    band: usize,
    len: usize,
}

impl Bands {
    fn piece(&self, i: usize) -> Option<&[u8]> {
        let &(block, start) = self.at.get(i)?;
        let len = self.band.min(self.len.saturating_sub(i * self.band));
        Some(&self.blocks[block as usize].bytes()[start..start + len])
    }
}

/// The pieces of a page, in order (see [`Pixels::pieces`]).
pub struct Pieces<'a> {
    of: &'a Pixels,
    next: usize,
}

impl<'a> Iterator for Pieces<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let i = self.next;
        self.next += 1;
        match self.of {
            Pixels::Whole(v) => (i == 0).then_some(&v[..]),
            Pixels::Apart(b) => b.piece(i),
        }
    }
}

impl Pixels {
    /// Bytes in all: three for each pixel.
    pub fn len(&self) -> usize {
        match self {
            Pixels::Whole(v) => v.len(),
            Pixels::Apart(b) => b.len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The pieces, which one after another are the page.
    pub fn pieces(&self) -> Pieces<'_> {
        Pieces { of: self, next: 0 }
    }

    /// The page in one piece: copied, if it was not.
    pub fn into_vec(self) -> Vec<u8> {
        match self {
            Pixels::Whole(v) => v,
            apart => {
                let mut v = Vec::with_capacity(apart.len());
                apart.pieces().for_each(|p| v.extend_from_slice(p));
                v
            }
        }
    }

    /// Writes the page out.
    pub fn write_to<W: std::io::Write>(&self, to: &mut W) -> std::io::Result<()> {
        self.pieces().try_for_each(|p| to.write_all(p))
    }
}

/// From this many bytes on a page is laid in blocks apart. A smaller one is in memory that the
/// allocator has at hand from the page before, as often as not, and there is little to wait for.
const APART: usize = 4 << 20;
/// The least that such a block holds.
const APART_BLOCK: usize = 1 << 20;

/// How many pages have been laid apart: what a thread has left of a block is of the page that it
/// took the block for, and of no other.
static LAID: AtomicU64 = AtomicU64::new(0);

/// The block that a thread is filling.
#[derive(Clone, Copy)]
struct Filling {
    /// The page it is of, by its number in `LAID`; 0 is none.
    page: u64,
    block: u32,
    start: *mut u8,
    used: usize,
    len: usize,
}

thread_local! {
    static FILLING: Cell<Filling> = const { Cell::new(Filling { page: 0, block: 0, start: std::ptr::null_mut(), used: 0, len: 0 }) };
}

impl Paper for Pixels {
    fn whole(rgb: Vec<u8>) -> Pixels {
        Pixels::Whole(rgb)
    }

    /// Each thread takes blocks of its own from the system and paints its bands in them one after
    /// another, so that no two threads write first to the same block (see [`Fresh`]). Every byte
    /// is painted before this returns, as in one piece.
    fn lay<F: Fn(usize, &mut [u8]) + Sync>(total: usize, band: usize, n: usize, paint: F) -> Pixels {
        let threads = pool().width();
        if total < APART || threads < 2 || n < 2 || band == 0 {
            return Pixels::Whole(Vec::lay(total, band, n, paint));
        }
        // A whole number of bands: the share of a thread, were they all to paint as much.
        let block = band * (total / threads).max(APART_BLOCK).div_ceil(band);
        let page = LAID.fetch_add(1, Ordering::Relaxed) + 1;
        let blocks: Mutex<Vec<Fresh>> = Mutex::new(Vec::new());
        // The block of each band above where it starts in it, which takes forty bits at most.
        let at: Vec<AtomicU64> = (0..n).map(|_| AtomicU64::new(0)).collect();
        pool().run(n, |i| {
            let len = band.min(total.saturating_sub(i * band));
            let dst = FILLING.with(|f| {
                let mut now = f.get();
                if now.page != page || now.len - now.used < len {
                    let fresh = Fresh::new(block.max(len));
                    let mut all = blocks.lock().unwrap_or_else(|e| e.into_inner());
                    now = Filling { page, block: all.len() as u32, start: fresh.as_ptr(), used: 0, len: fresh.len() };
                    all.push(fresh);
                }
                at[i].store((now.block as u64) << 40 | now.used as u64, Ordering::Relaxed);
                // SAFETY: bytes of a block that lives in `blocks` until the page is dropped, past
                // what this thread, the only one that takes from the block, took of it before.
                let dst = unsafe { std::slice::from_raw_parts_mut(now.start.add(now.used), len) };
                now.used += len;
                f.set(now);
                dst
            });
            paint(i, dst);
        });
        let at = at
            .into_iter()
            .map(|a| {
                let v = a.into_inner();
                ((v >> 40) as u32, (v & ((1 << 40) - 1)) as usize)
            })
            .collect();
        Pixels::Apart(Bands { blocks: blocks.into_inner().unwrap_or_else(|e| e.into_inner()), at, band, len: total })
    }
}

/// What comes of a tape painted to its end.
pub struct Painted<P = Vec<u8>> {
    /// 8-bit RGB.
    pub rgb: P,
    /// How many edges met in a thousand of the watched pixels, if it watched.
    pub met: u32,
    /// How much work it was, by a count that is the same everywhere (see `Tape::effort`).
    pub work: u64,
    /// Time ran out (see [`Tape::until`]) and paint is missing.
    pub late: bool,
}

/// What a thread needs to paint a band.
struct Work {
    canvas: Canvas,
    ws: Scratch,
    raster: Raster,
    clip: ClipWork,
    seams: Seams,
    /// What has been made ready of each row of a light band (see `Tape::replay_light`).
    rest: Rest,
}

thread_local! {
    static WORK: RefCell<Work> = RefCell::new(Work {
        canvas: Canvas::new(0, 0),
        ws: Scratch::default(),
        raster: Raster::new(),
        clip: ClipWork::default(),
        seams: Seams::default(),
        rest: Rest::default(),
    });
}

/// Fills 8-bit RGB pixels with one colour.
#[inline]
fn flat(out: &mut [u8], rgb: [u8; 3]) {
    if rgb[0] == rgb[1] && rgb[1] == rgb[2] {
        out.fill(rgb[0]);
    } else {
        for p in out.chunks_exact_mut(3) {
            p.copy_from_slice(&rgb);
        }
    }
}

/// Whether the coverage `cov` is all of the pixels of `band`, whole.
#[inline]
fn all_of(cov: &Cov, band: IRect) -> bool {
    cov.as_rect().is_some_and(|r| r.x0 <= band.x0 && r.y0 <= band.y0 && r.x1 >= band.x1 && r.y1 >= band.y1)
}

impl Tape {
    pub fn new(w: i32, h: i32) -> Tape {
        let (w, h) = (w.max(0), h.max(0));
        // In eights: a canvas finer than the page gives whole rows of it (see [`Tape::finish_of`]).
        let rows = (BAND_VALUES / (4 * w.max(1))).clamp(8, 64) & !7;
        let n = (h as usize).div_ceil(rows as usize);
        Tape {
            w,
            h,
            rows,
            cmds: Vec::new(),
            laters: Vec::new(),
            tail: 0,
            bins: (0..n).map(|_| Vec::new()).collect(),
            dabs: (0..n).map(|_| Vec::new()).collect(),
            stores: Vec::new(),
            open: vec![SHUT; n],
            using: vec![0; n],
            mode_on: vec![Blend::Normal; n],
            last: vec![Vec::new(); n],
            specks: Specks::default(),
            ahead_of_all: None,
            band_of: (0..h).map(|y| (y / rows) as u32).collect(),
            groups: vec![(IRect { x0: 0, y0: 0, x1: w, y1: h }, false)],
            bytes: 0,
            kept: Vec::new(),
            held: false,
            clip_seen: 0,
            nested: false,
            under: None,
            own: None,
            masked: None,
            mode: Blend::Normal,
            clips: HashSet::new(),
            buffers: HashSet::new(),
            holding: 0,
            fresh: Vec::new(),
            shared: 0,
            watch: false,
            met: AtomicU64::new(0),
            work: 0,
            until: None,
            late: AtomicBool::new(false),
        }
    }

    /// Gives up painting when that time comes.
    pub fn until(&mut self, t: Option<Instant>) {
        self.until = t;
    }

    /// Whether it is time to give up. Asked before each operation of a band, looks at the clock now and then.
    #[inline]
    fn over(&self, asked: &mut u32) -> bool {
        let Some(t) = self.until else { return false };
        *asked += 1;
        if *asked % 16 == 0 && Instant::now() >= t {
            self.late.store(true, Ordering::Relaxed);
        }
        self.late.load(Ordering::Relaxed)
    }

    /// Has the band canvases watch for edges that meet: [`Tape::finish_of`] tells how many did.
    pub fn watch(&mut self) {
        self.watch = true;
    }

    /// A tape of the same page that keeps all it is given, to be appended to this one later: what
    /// is recorded on it is inside the groups that are open here now.
    pub fn side(&self) -> Tape {
        let mut t = Tape::new(self.w, self.h);
        t.held = true;
        t.watch = self.watch;
        t.groups.clone_from(&self.groups);
        t
    }

    /// What a tape that is held weighs: the bytes of coverage, outlines and marks recorded on it,
    /// which are its own, and the clips and buffers it has come to keep alive since this was last
    /// asked, each with something that tells it from the others and its bytes. Those may be kept by
    /// other tapes as well, and are in memory once.
    pub fn weight(&mut self) -> (usize, Vec<(usize, usize)>) {
        (self.bytes.saturating_sub(self.shared) + self.specks.bytes(), std::mem::take(&mut self.fresh))
    }

    /// Whether a tape that is held has grown as long as one that would have been played.
    pub fn long(&self) -> bool {
        // The marks gathered count too on a tape that is held: they are written down one by one.
        let marks = if self.held { self.specks.bytes() } else { 0 };
        self.cmds.len() >= MAX_CMDS || self.bytes + marks >= MAX_BYTES || self.holding >= MAX_HELD
    }

    /// Adds what `other`, a tape made by [`Tape::side`], recorded: as if it had been recorded here.
    /// It began inside the groups that are open here, and the ones it left open are open here after.
    pub fn append(&mut self, mut other: Tape) {
        if !(other.kept.is_empty() && other.bins.len() == self.bins.len() && other.w == self.w) {
            debug_assert!(false, "tapes that cannot be joined");
            return;
        }
        if let Some(first) = other.ahead_of_all.take() {
            self.join(*first);
        }
        if other.blank() {
            // Its marks are of the group it ends in: the same as here, but for groups that hold
            // nothing.
            if self.groups != other.groups {
                self.settle();
                self.groups = std::mem::take(&mut other.groups);
            }
            self.join(std::mem::take(&mut other.specks));
            return;
        }
        self.settle();
        std::mem::swap(&mut self.specks, &mut other.specks);
        let base = self.cmds.len() as u32;
        self.cmds.append(&mut other.cmds);
        self.laters.extend(other.laters.iter().map(|k| k + base));
        let first = self.stores.len() as u32 + 1;
        self.stores.append(&mut other.stores);
        for b in 0..self.bins.len() {
            let src = &other.bins[b];
            if src.is_empty() {
                continue;
            }
            let (bin, store) = (&mut self.bins[b], &mut self.dabs[b]);
            let theirs = &mut other.dabs[b];
            // The store its own dabs end up in, and where in it.
            let (mine, off) = if theirs.len() < MOVED {
                let off = store.len() as u32;
                store.append(theirs);
                (0, off)
            } else {
                self.stores.push(std::mem::take(theirs));
                (self.stores.len() as u32, 0)
            };
            bin.reserve(src.len() + 2);
            // The list says which store a run of dabs is in only where one begins: said anywhere
            // else it would part the operations around it, which are told from their neighbours
            // (see `coats`), and what is painted would depend on where a tape ends.
            let (mut at, mut shift) = (0, off);
            let (mut on, mut theirs) = (self.using[b], mine);
            let (mut mode_on, mut mode) = (self.mode_on[b] as u32, Blend::Normal as u32);
            while at < src.len() {
                let k = src[at];
                at += 1;
                if k & DABS == 0 {
                    bin.push(k + base);
                } else if k & STORE != 0 && k & MODE != 0 {
                    mode = k & !(DABS | STORE | MODE);
                } else if k & STORE != 0 {
                    let s = k & !(DABS | STORE);
                    theirs = if s == 0 { mine } else { s - 1 + first };
                    shift = if s == 0 { off } else { 0 };
                } else {
                    if on != theirs {
                        bin.push(DABS | STORE | theirs);
                        on = theirs;
                    }
                    if mode_on != mode {
                        bin.push(DABS | STORE | MODE | mode);
                        mode_on = mode;
                    }
                    bin.push(DABS | ((k & !DABS) + shift));
                    bin.push(src[at] + shift);
                    at += 1;
                }
            }
            self.using[b] = on;
            self.mode_on[b] = Blend::of(mode_on);
            self.open[b] = SHUT;
        }
        self.bytes += other.bytes;
        self.work += other.work;
        self.holding += other.holding;
        if self.held {
            self.shared += other.shared;
            self.fresh.append(&mut other.fresh);
        }
        self.clips.extend(&other.clips);
        self.nested |= other.nested;
        self.buffers.extend(&other.buffers);
        self.groups = other.groups;
        self.ahead();
    }

    /// Whether nothing but specks has been recorded.
    fn blank(&self) -> bool {
        self.cmds.is_empty() && self.bins.iter().all(|b| b.is_empty())
    }

    /// Paints an opaque mark no larger than a pixel. Only while [`Tape::dabs_ok`].
    #[inline]
    pub fn speck(&mut self, s: &Speck, clip: &Clip, rgb: [f32; 3]) {
        if self.specks.is_empty() || !self.specks.takes(rgb, clip) {
            self.settle();
            self.specks.begin(rgb, clip, self.w, self.h);
        }
        self.specks.add(s);
    }

    /// Paints the marks gathered on another tape after those of this one.
    fn join(&mut self, other: Specks) {
        let Some((rgb, clip)) = other.kind().filter(|_| !other.is_empty()) else { return };
        if self.specks.is_empty() || !self.specks.takes(rgb, clip) {
            self.settle();
            self.specks.begin(rgb, clip, self.w, self.h);
        }
        self.specks.join(other);
    }

    /// Lays the marks gathered so far: something else comes after them.
    #[inline]
    fn settle(&mut self) {
        // Whatever asks for this records something after the last operation.
        self.tail = 0;
        if !self.specks.is_empty() {
            self.lay_specks();
        }
    }

    #[cold]
    fn lay_specks(&mut self) {
        let mut specks = std::mem::take(&mut self.specks);
        if self.held && self.ahead_of_all.is_none() && self.blank() {
            specks.close();
            self.ahead_of_all = Some(Box::new(specks));
            return;
        }
        // They come with what their own clips let through, and are plain paint.
        let under = self.under.take();
        let masked = self.masked.take();
        let mode = std::mem::take(&mut self.mode);
        specks.lay(|d| self.dab(d));
        (self.under, self.masked, self.mode) = (under, masked, mode);
        self.specks = specks;
    }

    /// The device rectangle paint can currently reach.
    #[inline]
    pub fn rect(&self) -> IRect {
        self.groups.last().unwrap().0
    }

    /// Files `cmd` under the bands that rows `y0..y1` of the current group touch. False if there are
    /// none: the tape does not keep it, and nothing of it may be counted as held, by an address that
    /// may be that of something else later.
    fn file(&mut self, y0: i32, y1: i32, cmd: Cmd) -> bool {
        let r = self.rect();
        let (a, b) = (y0.max(r.y0), y1.min(r.y1));
        if a >= b || r.x0 >= r.x1 {
            return false;
        }
        self.settle();
        let i = self.cmds.len() as u32;
        self.cmds.push(cmd);
        for band in (a / self.rows) as usize..=((b - 1) / self.rows) as usize {
            self.bins[band].push(i);
        }
        true
    }

    /// Has the dabs laid from now on be under `clip`, one shape or a nest of them, and under the soft
    /// mask `smask` if there is one: each of them is left with the part of it that they let through
    /// on its pixel, as the coverage of any other paint is. And has them painted with the blend mode
    /// `blend`.
    #[inline]
    pub fn under(&mut self, clip: &Clip, blend: Blend, smask: Option<&Arc<SoftMask>>) {
        match (&self.under, &clip.mask) {
            (None, None) => {}
            (Some(a), Some(b)) if Arc::ptr_eq(a, b) => {}
            (_, mask) => {
                self.under = mask.clone();
                self.own = None;
            }
        }
        match (&self.masked, smask) {
            (None, None) => {}
            (Some(a), Some(b)) if Arc::ptr_eq(a, b) => {}
            (_, mask) => self.masked = mask.cloned(),
        }
        self.mode = blend;
    }

    /// The canvas the dabs are laid on.
    #[inline]
    fn whole(&self) -> IRect {
        IRect { x0: 0, y0: 0, x1: self.w, y1: self.h }
    }

    /// Lays a dab on a pixel of the page, or of the group that is open. Only while [`Tape::dabs_ok`].
    #[inline]
    pub fn dab(&mut self, mut d: Dab) {
        let r = self.groups.last().unwrap().0;
        if d.x < r.x0 || d.x >= r.x1 || d.y < r.y0 || d.y >= r.y1 {
            return;
        }
        if let Some(clip) = &self.under {
            let part = ClipNode::cover(clip, &mut self.own, d.x, d.y, IRect { x0: 0, y0: 0, x1: self.w, y1: self.h });
            if part < 255 {
                if part == 0 {
                    return;
                }
                d.scale(part as f32 * (1.0 / 255.0));
            }
        }
        if let Some(mask) = &self.masked {
            let part = mask.at(d.x, d.y);
            if part < 1.0 {
                if !(part > 0.0) {
                    return;
                }
                d.scale(part);
            }
        }
        self.settle();
        let b = self.band_of[d.y as usize] as usize;
        let (bin, store, last) = (&mut self.bins[b], &mut self.dabs[b], &mut self.last[b]);
        let at = store.len() as u32 & !DABS;
        let pixel = (d.y - b as i32 * self.rows) as usize * self.w as usize + d.x as usize;
        let open = self.open[b] as usize;
        // Two on a pixel are one that does what both do only when they are laid over what is there:
        // blended with it, each is by itself.
        let plain = self.mode == Blend::Normal;
        if open + 1 == bin.len() && self.mode_on[b] == self.mode {
            let from = bin[open - 1] & !DABS;
            if plain {
                if let Some(l) = last.get_mut(pixel) {
                    // What lies between the two is on other pixels.
                    if *l > from {
                        store[*l as usize - 1].over(&d);
                        return;
                    }
                    *l = at + 1;
                } else if (at - from) as usize >= CROWD {
                    last.resize(self.rows as usize * self.w as usize, 0);
                    last[pixel] = at + 1;
                }
            }
            bin[open] += 1;
        } else {
            if plain && let Some(l) = last.get_mut(pixel) {
                *l = at + 1;
            }
            if self.using[b] != 0 {
                bin.push(DABS | STORE);
                self.using[b] = 0;
            }
            if self.mode_on[b] != self.mode {
                bin.push(DABS | STORE | MODE | self.mode as u32);
                self.mode_on[b] = self.mode;
            }
            bin.push(DABS | at);
            bin.push(at + 1);
            self.open[b] = bin.len() as u32 - 1;
        }
        store.push(d);
        self.bytes += std::mem::size_of::<Dab>();
        if self.bytes >= MAX_BYTES && !self.held {
            self.play();
        }
    }

    /// Lays `dabs` one after the other, as [`Tape::dab`] would each of them: those that follow each
    /// other in a band, at once.
    pub fn dabs(&mut self, dabs: &[Dab]) {
        if self.masked.is_some() {
            for &d in dabs {
                self.dab(d);
            }
            return;
        }
        let Some(clip) = self.under.take() else { return self.whole_dabs(dabs) };
        let whole = self.whole();
        // Those that follow each other where the clip lets everything through go as they are.
        let mut at = 0;
        while at < dabs.len() {
            let mut end = at;
            while end < dabs.len() && ClipNode::cover(&clip, &mut self.own, dabs[end].x, dabs[end].y, whole) == 255 {
                end += 1;
            }
            if end > at {
                self.whole_dabs(&dabs[at..end]);
                at = end;
            }
            while at < dabs.len() {
                let mut d = dabs[at];
                let part = ClipNode::cover(&clip, &mut self.own, d.x, d.y, whole);
                if part == 255 {
                    break;
                }
                at += 1;
                if part > 0 {
                    d.scale(part as f32 * (1.0 / 255.0));
                    self.dab(d);
                }
            }
        }
        self.under = Some(clip);
    }

    /// [`Tape::dabs`], for dabs that no clip takes anything from.
    fn whole_dabs(&mut self, dabs: &[Dab]) {
        self.settle();
        let r = self.rect();
        let inside = move |d: &Dab| d.x >= r.x0 && d.x < r.x1 && d.y >= r.y0 && d.y < r.y1;
        let mut at = 0;
        while at < dabs.len() {
            let d = &dabs[at];
            if !inside(d) {
                at += 1;
                continue;
            }
            let b = self.band_of[d.y as usize];
            let mut end = at + 1;
            while end < dabs.len() && inside(&dabs[end]) && self.band_of[dabs[end].y as usize] == b {
                end += 1;
            }
            let run = &dabs[at..end];
            at = end;
            let b = b as usize;
            let (bin, store) = (&mut self.bins[b], &mut self.dabs[b]);
            // The entry that says where a run of dabs ends holds no more than the others.
            if (store.len() + run.len()) as u64 >= STORE as u64 {
                for &d in run {
                    self.dab(d);
                }
                continue;
            }
            if self.open[b] as usize + 1 == bin.len() && self.mode_on[b] == self.mode {
                *bin.last_mut().unwrap() += run.len() as u32;
            } else {
                if self.using[b] != 0 {
                    bin.push(DABS | STORE);
                    self.using[b] = 0;
                }
                if self.mode_on[b] != self.mode {
                    bin.push(DABS | STORE | MODE | self.mode as u32);
                    self.mode_on[b] = self.mode;
                }
                let from = store.len() as u32;
                bin.push(DABS | from);
                bin.push(from + run.len() as u32);
            }
            // `last` knows nothing of these.
            self.open[b] = SHUT;
            store.extend_from_slice(run);
            self.bytes += std::mem::size_of_val(run);
        }
        if self.bytes >= MAX_BYTES && !self.held {
            self.play();
        }
    }

    /// Counts an operation that paints inside `b`: its pixels, the ones that go through more than a
    /// plain colour several times, and `bytes` of outlines or coverage.
    #[inline]
    fn effort(&mut self, b: IRect, p: Option<&Paint<'_>>, bytes: usize) {
        let b = b.intersect(&self.rect());
        let area = if b.is_empty() { 0 } else { b.width() as u64 * b.height() as u64 };
        let plain = p.is_some_and(|p| matches!(p.src, Source::Solid(_)) && p.blend == Blend::Normal && p.smask.is_none());
        self.work += 256 + area * if plain { 1 } else { 8 } + bytes as u64;
    }

    /// Counts `work` that is no operation's pixels, outlines or coverage.
    pub(crate) fn toil(&mut self, work: u64) {
        self.work = self.work.saturating_add(work);
    }

    fn skip(&self, p: &Paint<'_>) -> bool {
        p.alpha <= 0.0 && !self.groups.last().unwrap().1
    }

    /// Counts the shapes of the clip an operation keeps; one after another often share them.
    #[inline]
    fn hold(&mut self, clip: &Clip) {
        let Some(node) = &clip.mask else { return };
        let at = Arc::as_ptr(node) as usize;
        if at == self.clip_seen {
            return;
        }
        self.clip_seen = at;
        self.nested |= node.nested;
        let mut cur = Some(node.as_ref());
        while let Some(n) = cur {
            if !self.clips.insert(n as *const ClipNode as usize) {
                break;
            }
            self.bytes += n.bytes;
            if self.held {
                self.shared += n.bytes;
                self.fresh.push((n as *const ClipNode as usize, n.bytes));
            }
            self.work += 4 * n.bytes as u64;
            cur = n.parent.as_deref();
        }
    }

    /// Counts what the paint of an operation keeps alive.
    fn hold_paint(&mut self, p: &Paint<'_>) {
        if let Source::Shader(s) = p.src {
            s.holds(&mut |id, bytes| self.note(id, bytes));
        }
        self.hold_mask(p.smask);
    }

    fn hold_mask(&mut self, mask: Option<&Arc<SoftMask>>) {
        if let Some(m) = mask {
            self.note(m.data.as_ptr() as usize, std::mem::size_of_val(&m.data[..]));
        }
    }

    /// Counts a buffer the first time it is seen.
    fn note(&mut self, id: usize, bytes: usize) {
        if self.buffers.insert(id) {
            self.holding += bytes;
            if self.held {
                self.fresh.push((id, bytes));
            }
        }
    }

    fn ahead(&mut self) {
        if !self.held && self.long() {
            self.play();
        }
    }

    /// Paints what is recorded now, as when the tape has grown long, so that what it keeps alive
    /// can go. A tape that is held keeps it all the same.
    pub fn press(&mut self) {
        if !self.held && !self.cmds.is_empty() {
            self.play();
        }
    }

    pub fn fill(&mut self, cov: Arc<Cov>, clip: &Clip, p: &Paint<'_>) {
        if cov.is_empty() || self.skip(p) {
            return;
        }
        let (y0, y1) = (cov.y0.max(clip.rect.y0), cov.y1().min(clip.rect.y1));
        self.bytes += cov.bytes();
        self.effort(cov.bounds().intersect(&clip.rect), Some(p), cov.bytes());
        if self.file(y0, y1, Cmd::Fill { cov, clip: clip.clone(), pen: Pen::of(p) }) {
            self.hold(clip);
            self.hold_paint(p);
        }
        self.ahead();
    }

    /// Tells paint that may be asked what it hides when the tape is played (see
    /// [`Tape::clip_run`]) to get ready for it.
    fn warn(p: &Paint<'_>) {
        if let Source::Shader(s) = p.src
            && p.blend == Blend::Normal
            && p.smask.is_none()
            && p.alpha >= 1.0
        {
            s.ready();
        }
    }

    pub fn shape(&mut self, shape: Shape, clip: &Clip, p: &Paint<'_>) {
        if self.skip(p) {
            return;
        }
        if !clip.is_rect() {
            Self::warn(p);
        }
        let b = shape.bounds().intersect(&clip.rect);
        if b.x0 >= b.x1 {
            return;
        }
        self.bytes += shape.bytes();
        self.effort(b, Some(p), shape.bytes());
        if self.file(b.y0, b.y1, Cmd::Shape { shape, clip: clip.clone(), pen: Pen::of(p) }) {
            self.hold(clip);
            self.hold_paint(p);
        }
        self.ahead();
    }

    /// Paints a shape that is still to be worked out and shares no border with anything: letters.
    /// It is made when the tape is played, by every thread (see [`Tape::ripen`]), and all the rest
    /// is as if [`Tape::shape`] had been given the shape here.
    pub fn later(&mut self, later: Later, clip: &Clip, p: &Paint<'_>) {
        if self.skip(p) {
            return;
        }
        let b = later.bounds().intersect(&clip.rect);
        let r = self.rect();
        if b.x0 >= b.x1 || b.y0.max(r.y0) >= b.y1.min(r.y1) || r.x0 >= r.x1 {
            // No band would have it, but what it counts for is told by the shape.
            return self.ripe(later, clip, p);
        }
        let Some(later) = self.join_later(later, b, clip, p) else { return self.ahead() };
        if !clip.is_rect() {
            Self::warn(p);
        }
        let bytes = later.bytes();
        let before = self.work;
        self.bytes += bytes;
        self.effort(b, Some(p), bytes);
        let plain = matches!(p.src, Source::Solid(_)) && p.blend == Blend::Normal && p.smask.is_none();
        let span = ((b.y0.max(r.y0) / self.rows) as u32, ((b.y1.min(r.y1) - 1) / self.rows) as u32);
        let unripe = Unripe { later, rect: r, work: self.work - before, bytes, plain, way: None, span };
        let filed = self.file(b.y0, b.y1, Cmd::Later { later: Box::new(unripe), clip: clip.clone(), pen: Pen::of(p) });
        debug_assert!(filed, "a shape left for later that no band has");
        if filed {
            self.tail = self.cmds.len() as u32;
            self.laters.push(self.cmds.len() as u32 - 1);
            self.hold(clip);
            self.hold_paint(p);
        }
        self.ahead();
    }

    /// Has a shape left for later, which paints within `b`, be part of the one recorded last
    /// instead of an operation of its own, and gives it back if that cannot be. It can when nothing
    /// has been recorded since, both are painted with the same colour the same way under the same
    /// clip, and no pixel is touched by both (see [`Later::clear_of`]): the letters of a line that
    /// are shown one by one. Every pixel is then painted once with what the one shape leaves on it,
    /// which is what the two would have left, and there is one shape to make, to keep and to let go
    /// of in place of many.
    fn join_later(&mut self, later: Later, b: IRect, clip: &Clip, p: &Paint<'_>) -> Option<Later> {
        if self.tail == 0 || !self.specks.is_empty() {
            return Some(later);
        }
        let k = self.tail as usize - 1;
        let r = self.rect();
        let way = match self.cmds.get(k) {
            Some(Cmd::Later { later: last, clip: c, pen }) => {
                let same_clip = c.rect == clip.rect
                    && match (&c.mask, &clip.mask) {
                        (None, None) => true,
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        _ => false,
                    };
                let same_pen = matches!((&pen.ink, &p.src), (Ink::Solid(a), Source::Solid(b)) if a == b)
                    && pen.alpha == p.alpha
                    && pen.blend == p.blend
                    && pen.smask.is_none()
                    && p.smask.is_none();
                if same_clip && same_pen && last.rect == r && last.later.len() < JOINED { last.later.clear_of(&later, last.way) } else { None }
            }
            _ => None,
        };
        let Some(way) = way else { return Some(later) };
        // It counts for what it would have by itself.
        let bytes = later.bytes();
        let before = self.work;
        self.bytes += bytes;
        self.effort(b, Some(p), bytes);
        let work = self.work - before;
        // The rows of the two together are those of one and those of the other: `b` is what the
        // box of the newcomer rounds out to under the same limits as the box of the one it joins,
        // and the box of both is the smallest that holds the two.
        let span = ((b.y0.max(r.y0) / self.rows) as u32, ((b.y1.min(r.y1) - 1) / self.rows) as u32);
        let Some(Cmd::Later { later: last, .. }) = self.cmds.get_mut(k) else { return None };
        let old = last.span;
        let new = (old.0.min(span.0), old.1.max(span.1));
        last.later.absorb(later);
        last.work += work;
        last.bytes += bytes;
        last.way = Some(way);
        last.span = new;
        debug_assert!({
            let all = last.later.bounds().intersect(&clip.rect);
            new == ((all.y0.max(r.y0) / self.rows) as u32, ((all.y1.min(r.y1) - 1) / self.rows) as u32)
        });
        // The bands it has come to touch have nothing after it either.
        for band in (new.0..old.0).chain(old.1 + 1..=new.1) {
            self.bins[band as usize].push(k as u32);
        }
        None
    }

    /// [`Tape::later`] with the shape made here and now.
    fn ripe(&mut self, later: Later, clip: &Clip, p: &Paint<'_>) {
        let made = WORK.with(|w| match w.try_borrow_mut() {
            Ok(mut w) => later.make(&mut w.raster),
            Err(_) => later.make(&mut Raster::new()),
        });
        if let Some(mut shape) = made {
            shape.lone = true;
            self.shape(shape, clip, p);
        }
    }

    /// Whether it is time to give up, by the clock.
    /// Does `f`, whose shapes stop short on whatever thread makes them once the time to paint is
    /// out (see [`Tape::until`]): one shape may take longer alone than there is for the page.
    fn in_time(&self, f: impl FnOnce()) {
        let within = limit(self.until);
        f();
        if within.passed() {
            self.late.store(true, Ordering::Relaxed);
        }
    }

    fn out_of_time(&self) -> bool {
        if self.until.is_some_and(|t| Instant::now() >= t) {
            self.late.store(true, Ordering::Relaxed);
        }
        self.late.load(Ordering::Relaxed)
    }

    /// Makes the shapes left for later (see [`Tape::later`]), on every thread, and leaves the tape
    /// as if each had been recorded made: filed under the bands it does touch and counted for what
    /// it is. One that comes to nothing, or is not made because time is up, is not painted.
    fn ripen(&mut self) {
        if self.laters.is_empty() {
            return;
        }
        let _p = h1_core::prof!("tape.ripen");
        let laters = std::mem::take(&mut self.laters);
        let mut made: Vec<Option<Shape>> = Vec::new();
        made.resize_with(laters.len(), || None);
        {
            // Where each lot begins among them, and where the last ends.
            let mut lots: Vec<u32> = vec![0];
            let mut held = 0;
            for (i, &k) in laters.iter().enumerate() {
                if held >= RIPEN {
                    lots.push(i as u32);
                    held = 0;
                }
                held += match &self.cmds[k as usize] {
                    // A line has no outlines to fill.
                    Cmd::Later { later, .. } => match later.later.len() {
                        0 => RIPEN_LINE,
                        n => n,
                    },
                    _ => 1,
                };
            }
            lots.push(laters.len() as u32);
            let shared = SharedMut::new(&mut made[..]);
            let me = &*self;
            let (laters, lots) = (&laters[..], &lots[..]);
            me.in_time(|| {
                pool().run(lots.len() - 1, |j| {
                    if me.out_of_time() {
                        return;
                    }
                    let make = |raster: &mut Raster| {
                        for i in lots[j] as usize..lots[j + 1] as usize {
                            if let Cmd::Later { later, .. } = &me.cmds[laters[i] as usize] {
                                // SAFETY: every `j` is handed out once, so nobody else writes these.
                                unsafe { shared.get()[i] = later.later.make(raster) };
                            }
                        }
                    };
                    WORK.with(|w| match w.try_borrow_mut() {
                        Ok(mut w) => make(&mut w.raster),
                        Err(_) => make(&mut Raster::new()),
                    });
                })
            });
        }
        let rows = self.rows;
        // The bands each one is taken out of, as (band, operation).
        let mut gone: Vec<(u32, u32)> = Vec::new();
        for (&k, shape) in laters.iter().zip(made) {
            let Cmd::Later { later, clip, pen } = std::mem::replace(&mut self.cmds[k as usize], Cmd::Gone) else { continue };
            let Unripe { later, rect: r, work, bytes, plain, .. } = *later;
            self.work = self.work.saturating_sub(work);
            self.bytes = self.bytes.saturating_sub(bytes);
            let told = later.bounds().intersect(&clip.rect);
            let filed = ((told.y0.max(r.y0) / rows) as u32, ((told.y1.min(r.y1) - 1) / rows) as u32);
            // The bands it stays in: none so far.
            let mut stays = (1, 0);
            if let Some(mut shape) = shape {
                shape.lone = true;
                let b = shape.bounds().intersect(&clip.rect);
                debug_assert!(b.is_empty() || told.x0 <= b.x0 && told.y0 <= b.y0 && told.x1 >= b.x1 && told.y1 >= b.y1, "{b:?} is not within {told:?}");
                if b.x0 < b.x1 {
                    // What `Tape::shape` counts.
                    let seen = b.intersect(&r);
                    let area = if seen.is_empty() { 0 } else { seen.width() as u64 * seen.height() as u64 };
                    self.bytes += shape.bytes();
                    self.work += 256 + area * if plain { 1 } else { 8 } + shape.bytes() as u64;
                    let (y0, y1) = (b.y0.max(r.y0), b.y1.min(r.y1));
                    if y0 < y1 {
                        stays = (((y0 / rows) as u32).max(filed.0), (((y1 - 1) / rows) as u32).min(filed.1));
                        self.cmds[k as usize] = Cmd::Shape { shape, clip, pen };
                    }
                }
            }
            for band in filed.0..=filed.1 {
                if band < stays.0 || band > stays.1 {
                    gone.push((band, k));
                }
            }
        }
        gone.sort_unstable();
        for of_band in gone.chunk_by(|a, b| a.0 == b.0) {
            strike(&mut self.bins[of_band[0].0 as usize], of_band);
        }
    }

    pub fn both(&mut self, fill: Shape, stroke: Shape, clip: &Clip, pf: &Paint<'_>, ps: &Paint<'_>) {
        let (f, s) = (fill.bounds(), stroke.bounds());
        let b = IRect { x0: f.x0.min(s.x0), y0: f.y0.min(s.y0), x1: f.x1.max(s.x1), y1: f.y1.max(s.y1) }.intersect(&clip.rect);
        if b.x0 >= b.x1 {
            return;
        }
        self.bytes += fill.bytes() + stroke.bytes();
        self.effort(b, Some(pf), fill.bytes());
        self.effort(b, Some(ps), stroke.bytes());
        if self.file(b.y0, b.y1, Cmd::Both { fill, stroke, clip: clip.clone(), pens: Box::new([Pen::of(pf), Pen::of(ps)]) }) {
            self.hold(clip);
            self.hold_paint(pf);
            self.hold_paint(ps);
        }
        self.ahead();
    }

    /// Paints the whole clip region.
    pub fn area(&mut self, clip: &Clip, p: &Paint<'_>) {
        if self.skip(p) || clip.rect.x0 >= clip.rect.x1 {
            return;
        }
        Self::warn(p);
        self.effort(clip.rect, Some(p), 0);
        if self.file(clip.rect.y0, clip.rect.y1, Cmd::Area { clip: clip.clone(), pen: Pen::of(p) }) {
            self.hold(clip);
            self.hold_paint(p);
        }
        self.ahead();
    }

    pub fn in_knockout(&self) -> bool {
        self.groups.last().unwrap().1
    }

    pub fn push(&mut self, rect: IRect, isolated: bool, knockout: bool, track_alpha: bool) {
        // The marks gathered so far are of the group that was open.
        self.settle();
        let parent = self.rect();
        let r = rect.intersect(&parent);
        let r = if r.is_empty() { IRect { x0: parent.x0, y0: parent.y0, x1: parent.x0, y1: parent.y0 } } else { r };
        self.effort(r, None, 0);
        self.file(r.y0, r.y1, Cmd::Push { rect: r, isolated, knockout, track_alpha });
        self.groups.push((r, knockout));
    }

    pub fn pop(&mut self, clip: &Clip, alpha: f32, blend: Blend, smask: Option<&Arc<SoftMask>>) {
        if self.groups.len() < 2 {
            return;
        }
        self.settle();
        let (r, _) = self.groups.pop().unwrap();
        if self.file(r.y0, r.y1, Cmd::Pop { clip: clip.clone(), alpha, blend, smask: smask.cloned() }) {
            self.hold(clip);
            self.hold_mask(smask);
        }
        self.ahead();
    }

    fn band_rect(&self, i: usize) -> IRect {
        let y0 = i as i32 * self.rows;
        IRect { x0: 0, y0, x1: self.w, y1: (y0 + self.rows).min(self.h) }
    }

    /// How many of the entries of band `i` from `at` on are one run of plain paint that covers
    /// the band many times over (see `canvas::Behind`): nought if it is not worth laying from the
    /// front. `seen` is how far the entries have been looked at, to look at none twice, and
    /// `odd_seen` how far [`Tape::clip_run`] has found shapes not to be among clips that go deeper:
    /// one deep in a nest of clips beyond that may be for it.
    fn coats(&self, i: usize, at: usize, seen: &mut usize, odd_seen: usize) -> usize {
        if at < *seen {
            return 0;
        }
        let bin = &self.bins[i];
        let band = self.band_rect(i);
        let mut area = 0i64;
        let mut n = 0;
        for &k in &bin[at..] {
            if k & DABS != 0 {
                break;
            }
            let (pen, r) = match &self.cmds[k as usize] {
                Cmd::Fill { cov, clip, pen } => (pen, cov.bounds().intersect(&clip.rect)),
                // All that a nest of clips lets through is for `clip_run`, which goes by samples.
                Cmd::Shape { shape, clip, .. } if clip.is_nested() && shape.as_rect().is_some_and(|r| fills(&r, clip.rect.intersect(&band))) => break,
                Cmd::Shape { clip, pen, .. } if at + n >= odd_seen && pen.alpha >= 1.0 && clip.mask.as_ref().is_some_and(|m| m.depth >= MARK_DEPTH) => break,
                Cmd::Shape { shape, clip, pen } => (pen, shape.bounds().intersect(&clip.rect)),
                Cmd::Area { clip, .. } if clip.is_nested() => break,
                Cmd::Area { clip, pen } => (pen, clip.rect),
                _ => break,
            };
            if !(matches!(pen.ink, Ink::Solid(_)) && pen.blend == Blend::Normal && pen.smask.is_none() && pen.alpha > 0.0) {
                break;
            }
            let r = r.intersect(&band);
            if !r.is_empty() {
                area += r.width() as i64 * r.height() as i64;
            }
            n += 1;
        }
        *seen = at + n.max(1);
        let whole = band.width() as i64 * band.height() as i64;
        if n >= COATS && area >= COATS_OVER * whole { n } else { 0 }
    }

    /// How far [`Tape::clip_run`] looks for a nested clip, and how many operations that are not plain
    /// paint of all a clip lets through it takes between one clip and the next inside it.
    const CLIP_AHEAD: usize = 64;

    /// How many shapes that are less than all their clip lets through are followed at a time along a
    /// chain of clips (see [`Tape::replay_clipped`]).
    const MAX_PARTS: usize = 16;

    /// Whether a run starting at `at` in band `i` is plain opaque solid-colour normal-blended paint
    /// of all that clips let through, involving at least one nested clip (`depth >= 2` or baked 8×8
    /// mask), to be resolved at exact 8×8 subpixel samples instead of scalar coverage: there the
    /// edges that show are those of the clips, which often lie on each other. A shape that is less
    /// than all its clip lets through is not of the run: its own edges show, and they are as smooth
    /// under a nest of clips as under none. Not so where clips go on and on getting deeper with
    /// paint between them: there what is seen of each coat is what the next clip leaves out, the
    /// edges that show are again those of the clips, and paint that hides what is under it is of
    /// the run whatever its shape and its ink, laid from the front instead of all over, coat after
    /// coat. `seen` avoids re-scanning rejected runs, and `odd_seen` is how far such other paint has
    /// been found not to be among clips that go deeper. Until a nested clip turns up it looks only
    /// [`CLIP_AHEAD`] entries ahead: a run of millions under one clip is not read twice.
    fn clip_run(&self, i: usize, at: usize, seen: &mut usize, odd_seen: &mut usize) -> usize {
        if at < *seen {
            return 0;
        }
        let bin = &self.bins[i];
        let band = self.band_rect(i);
        let mut n = 0;
        let mut has_nested = false;
        // The same two when the first that is not plain paint of all its clip lets through came.
        let mut plain = None;
        // How many times in a row the clip got deeper and never less deep, whether those were ever
        // enough for a nest that goes on and on, how many of those others came since the last
        // time, and its depth.
        let (mut steps, mut deepens, mut since, mut depth) = (0u32, false, 0usize, None::<u32>);
        for (j, &k) in bin[at..].iter().enumerate() {
            if k & DABS != 0 || !has_nested && n >= Self::CLIP_AHEAD {
                break;
            }
            let (clip, pen, part) = match &self.cmds[k as usize] {
                Cmd::Area { clip, pen } => (clip, pen, None),
                Cmd::Shape { shape, clip, pen } if !clip.is_rect() => {
                    let all = shape.as_rect().is_some_and(|r| fills(&r, clip.rect.intersect(&band)));
                    (clip, pen, if all { None } else { Some(shape) })
                }
                _ => break,
            };
            if !(pen.blend == Blend::Normal && pen.smask.is_none() && pen.alpha >= 1.0) {
                break;
            }
            let d = clip.mask.as_ref().map_or(0, |m| m.depth);
            match depth {
                Some(was) if d > was => {
                    steps += 1;
                    since = 0;
                    deepens |= steps >= MARK_DEPTH;
                }
                Some(was) if d < was => steps = 0,
                _ => {}
            }
            let shader = match &pen.ink {
                Ink::Solid(_) => None,
                Ink::Shader(s) => Some(s),
            };
            if part.is_some() || shader.is_some() {
                if at + j < *odd_seen || since >= Self::CLIP_AHEAD {
                    break;
                }
                if let Some(s) = shader {
                    let mut r = clip.rect.intersect(&band);
                    if let Some(p) = part {
                        r = r.intersect(&p.bounds());
                    }
                    if !r.is_empty() && !s.hides(r) {
                        break;
                    }
                }
                since += 1;
                plain.get_or_insert((n, has_nested));
            }
            depth = Some(d);
            has_nested |= clip.is_nested();
            n += 1;
        }
        if let Some(before) = plain
            && !deepens
        {
            // Not among clips that go deeper: nor are those that follow under a clip as deep.
            let mut far = at + n;
            if since >= Self::CLIP_AHEAD {
                for &k in &bin[far..] {
                    if k & DABS != 0 {
                        break;
                    }
                    let (Cmd::Area { clip, .. } | Cmd::Shape { clip, .. }) = &self.cmds[k as usize] else { break };
                    if Some(clip.mask.as_ref().map_or(0, |m| m.depth)) != depth {
                        break;
                    }
                    far += 1;
                }
            }
            *odd_seen = (*odd_seen).max(far);
            (n, has_nested) = before;
        }
        *seen = at + n.max(1);
        if has_nested { n } else { 0 }
    }

    /// Resolves a run of opaque clipped operations on the top layer at exact 8×8 samples, walking
    /// front-to-back across chunks and forward along monotonic nested clip chains. Along a chain,
    /// the samples a shape takes from what its clip lets through go on apart from the rest, with
    /// its ink, until something paints over them or a clip leaves them out.
    fn replay_clipped(&self, ops: &[u32], canvas: &mut Canvas, cw: &mut ClipWork, asked: &mut u32) {
        let _p = h1_core::prof!("band.clipped");
        let rect = canvas.top().rect;
        if rect.is_empty() {
            return;
        }
        let w = rect.width() as usize;
        let h = rect.height() as usize;
        let npx = w * h;
        cw.acc.resize(npx, [0.0; 4]);
        cw.acc[..npx].fill([0.0; 4]);

        let run_op = |k: u32| -> Option<RunOp<'_>> {
            match &self.cmds[k as usize] {
                Cmd::Area { clip, pen } => Some(RunOp { clip, part: None, tint: Tint::of(&pen.ink) }),
                Cmd::Shape { shape, clip, pen } => {
                    let all = shape.as_rect().is_some_and(|r| fills(&r, clip.rect.intersect(&rect)));
                    Some(RunOp { clip, part: if all { None } else { Some(shape) }, tint: Tint::of(&pen.ink) })
                }
                _ => None,
            }
        };

        let mut chunks: Vec<(usize, usize)> = Vec::new();
        let mut idx = 0;
        while idx < ops.len() {
            let mut end = idx + 1;
            if let Some(first) = run_op(ops[idx]) {
                let mut prev_clip = first.clip;
                let mut prev_lim = prev_clip.rect.intersect(&rect);
                let mut parts = first.part.is_some() as usize;
                while end < ops.len() {
                    let Some(next) = run_op(ops[end]) else { break };
                    let next_lim = next.clip.rect.intersect(&rect);
                    let rect_ok = next_lim.is_empty()
                        || (next_lim.x0 >= prev_lim.x0
                            && next_lim.y0 >= prev_lim.y0
                            && next_lim.x1 <= prev_lim.x1
                            && next_lim.y1 <= prev_lim.y1);
                    if !rect_ok || !is_descendant(prev_clip.mask.as_ref(), next.clip.mask.as_ref()) {
                        break;
                    }
                    // No more shapes at a time than are followed: the rest begin again.
                    parts = if next.part.is_some() { parts + 1 } else { 0 };
                    if parts > Self::MAX_PARTS {
                        break;
                    }
                    prev_clip = next.clip;
                    prev_lim = next_lim;
                    end += 1;
                }
            }
            chunks.push((idx, end));
            idx = end;
        }

        let mut step_nodes: Vec<&ClipNode> = Vec::new();
        let ClipWork { acc, rem, alive, whole, spare, row, scan, marks, .. } = cw;
        let acc = &mut acc[..npx];
        // The samples that shapes took, and their inks: no two share a sample, nor with `alive`.
        let mut parts: Vec<(SpanGrid, Tint<'_>)> = Vec::new();
        rem.fill_rect(rect);

        for &(c0, c1) in chunks.iter().rev() {
            if rem.is_empty() || self.over(asked) {
                break;
            }
            if c1 - c0 < 2 {
                let Some(op) = run_op(ops[c0]) else { continue };
                let clip = op.clip;
                let mut lim = clip.rect;
                if let Some(s) = op.part {
                    lim = lim.intersect(&s.bounds());
                }
                // What a long chain lets through is known from the levels above it: not gone
                // through again for paint that comes alone at each of them.
                let deep = clip.mask.as_ref().is_some_and(|n| n.depth >= MARK_DEPTH);
                if deep {
                    clip_samples(clip, lim, Some(rem), rect, alive, marks, scan);
                } else {
                    alive.copy_from_masked(rem, lim, &mut scan.tmp_spans);
                }
                if alive.is_empty() {
                    continue;
                }
                if let Some(s) = op.part {
                    intersect_raster_shape(alive, s, scan, |_, _, _| {});
                    if alive.is_empty() {
                        continue;
                    }
                }
                if !deep && let Some(node) = clip.mask.as_deref() {
                    intersect_chain_leaf_to_root(alive, node, scan, |_, _, _| {});
                    if alive.is_empty() {
                        continue;
                    }
                }
                rem.subtract(alive, &mut scan.tmp_spans);
                alive.kill_all(|r, x0, x1| lay(acc, w, rect, op.tint, row, r, x0, x1));
                continue;
            }

            let Some(first) = run_op(ops[c0]) else { continue };
            clip_samples(first.clip, first.clip.rect, Some(rem), rect, alive, marks, scan);
            if alive.is_empty() {
                continue;
            }
            let mut prev_clip = first.clip;
            // What `alive` is painted with; nothing in the chain has painted all its clip lets
            // through yet, and what is left of `alive` is still to be seen through; and `whole`
            // holds `alive` and `parts` together.
            let (mut tint, mut bare, mut both) = (Tint::None, true, false);
            for &k in &ops[c0..c1] {
                if self.over(asked) {
                    break;
                }
                let Some(op) = run_op(k) else { break };
                let same_mask = match (&prev_clip.mask, &op.clip.mask) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                };
                let cut = (op.clip.rect != prev_clip.rect).then_some(op.clip.rect);
                if !same_mask || cut.is_some() {
                    step_nodes.clear();
                    if !same_mask && op.clip.mask.is_some() {
                        collect_step_nodes(prev_clip.mask.as_ref(), op.clip.mask.as_ref(), &mut step_nodes);
                    }
                    if parts.is_empty() {
                        narrow(alive, cut, &step_nodes, scan, |r, x0, x1| lay(acc, w, rect, tint, row, r, x0, x1));
                    } else {
                        // One look at the clips for all of them: the edge of a curve is not found
                        // quite at the same samples for grids that reach over different rows, and
                        // one sample could be left in two of them, or in none.
                        let mut less = false;
                        narrow(whole, cut, &step_nodes, scan, |_, _, _| less = true);
                        if less {
                            alive.keep_common(whole, &mut scan.tmp_spans, |r, x0, x1| lay(acc, w, rect, tint, row, r, x0, x1));
                            for (g, t) in parts.iter_mut() {
                                g.keep_common(whole, &mut scan.tmp_spans, |r, x0, x1| lay(acc, w, rect, *t, row, r, x0, x1));
                            }
                            shed(&mut parts, spare);
                            both = !parts.is_empty();
                        }
                    }
                    prev_clip = op.clip;
                    if alive.is_empty() && parts.is_empty() {
                        break;
                    }
                }
                let mut part = None;
                if let Some(shape) = op.part {
                    if !both {
                        whole.copy_from_masked(alive, rect, &mut scan.tmp_spans);
                    }
                    let mut g = spare.pop().unwrap_or_default();
                    g.copy_from_masked(whole, rect, &mut scan.tmp_spans);
                    let mut less = false;
                    intersect_raster_shape(&mut g, shape, scan, |_, _, _| less = true);
                    if g.is_empty() {
                        spare.push(g);
                        continue;
                    }
                    // One that takes all there is paints all the clip lets through.
                    if less {
                        part = Some(g);
                    } else {
                        spare.push(g);
                    }
                }
                match part {
                    None => {
                        if !parts.is_empty() {
                            std::mem::swap(alive, whole);
                            spare.extend(parts.drain(..).map(|(g, _)| g));
                        }
                        both = false;
                        if bare {
                            rem.subtract(alive, &mut scan.tmp_spans);
                            bare = false;
                        }
                        tint = op.tint;
                    }
                    Some(g) => {
                        if bare {
                            rem.subtract(&g, &mut scan.tmp_spans);
                        }
                        alive.subtract(&g, &mut scan.tmp_spans);
                        for (other, _) in parts.iter_mut() {
                            other.subtract(&g, &mut scan.tmp_spans);
                        }
                        shed(&mut parts, spare);
                        parts.push((g, op.tint));
                        both = true;
                    }
                }
            }
            alive.kill_all(|r, x0, x1| lay(acc, w, rect, tint, row, r, x0, x1));
            for (mut g, t) in parts.drain(..) {
                g.kill_all(|r, x0, x1| lay(acc, w, rect, t, row, r, x0, x1));
                spare.push(g);
            }
        }

        // No sample was painted twice.
        debug_assert!(acc.iter().all(|a| a[3] <= 1.0 + 1e-3));
        canvas.composite_acc(rect, acc);
    }

    /// How many of the entries of band `i` from `at` on are one chain of clips, each inside the one
    /// before, with all that each lets through painted in a solid colour that lets see what is under
    /// it, or blended with it: in one of the ways a [`Veil`] can hold, or with `any` in whatever
    /// way. Nought if they are not two at least, with a nest of clips among them. Each coat painted
    /// in full is the whole band again; by samples, only what each clip takes away is looked at.
    /// `seen` is how far the entries have been looked at.
    fn veil_run(&self, i: usize, at: usize, seen: &mut usize, any: bool) -> usize {
        if at < *seen {
            return 0;
        }
        let bin = &self.bins[i];
        let band = self.band_rect(i);
        let mut n = 0;
        let (mut nested, mut veiled) = (false, false);
        let mut masked = None;
        let mut prev: Option<(&Clip, IRect)> = None;
        for &k in &bin[at..] {
            if k & DABS != 0 {
                break;
            }
            let (clip, pen) = match &self.cmds[k as usize] {
                Cmd::Area { clip, pen } => (clip, pen),
                Cmd::Shape { shape, clip, pen } if !clip.is_rect() && shape.as_rect().is_some_and(|r| fills(&r, clip.rect.intersect(&band))) => (clip, pen),
                _ => break,
            };
            // Under a soft mask too, if it is the one all the others are under.
            let taken = if any { matches!(pen.ink, Ink::Solid(_)) && pen.alpha > 0.0 && pen.alpha <= 1.0 && (n == 0 || masked == pen.smask.as_ref().map(Arc::as_ptr)) } else { Veil::takes(pen) };
            if !taken {
                break;
            }
            masked = pen.smask.as_ref().map(Arc::as_ptr);
            let lim = clip.rect.intersect(&band);
            if let Some((before, held)) = prev {
                let inside = lim.is_empty() || lim.x0 >= held.x0 && lim.y0 >= held.y0 && lim.x1 <= held.x1 && lim.y1 <= held.y1;
                if !inside || !is_descendant(before.mask.as_ref(), clip.mask.as_ref()) {
                    break;
                }
            }
            nested |= clip.is_nested();
            veiled |= pen.alpha < 1.0 || pen.blend != Blend::Normal || pen.smask.is_some();
            prev = Some((clip, lim));
            n += 1;
        }
        *seen = at + n.max(1);
        if n >= 2 && nested && veiled { n } else { 0 }
    }

    /// Resolves at exact 8×8 samples one chain of clips with all that each lets through painted in
    /// a way a [`Veil`] can hold (see [`Tape::veil_run`]), on the top layer, which is not a knockout
    /// group: a sample has over it the coats of the clips it is in, which are the first ones, and it
    /// is told what they come to when a clip leaves it out.
    fn replay_veiled(&self, ops: &[u32], canvas: &mut Canvas, cw: &mut ClipWork, asked: &mut u32) {
        let _p = h1_core::prof!("band.veiled");
        let rect = canvas.top().rect;
        if rect.is_empty() {
            return;
        }
        let w = rect.width() as usize;
        let npx = w * rect.height() as usize;
        let op = |k: u32| -> Option<(&Clip, &Pen)> {
            match &self.cmds[k as usize] {
                Cmd::Area { clip, pen } => Some((clip, pen)),
                Cmd::Shape { shape, clip, pen } if fills(&shape.as_rect()?, clip.rect.intersect(&rect)) => Some((clip, pen)),
                _ => None,
            }
        };
        let coat = |veil: &mut Veil, pen: &Pen| {
            if let Ink::Solid(rgb) = pen.ink {
                veil.coat(rgb, pen.alpha, pen.blend);
            }
        };
        let Some((root, pen)) = op(ops[0]) else { return };
        // All of it is inside the first clip: nothing else is cleared, nor looked at afterwards.
        let lim = root.rect.intersect(&rect);
        if lim.is_empty() {
            return;
        }
        let veils = &mut cw.veils;
        if veils.len() < npx {
            veils.resize(npx, [0.0; 12]);
        }
        let across = (lim.x0 - rect.x0) as usize..(lim.x1 - rect.x0) as usize;
        for r in (lim.y0 - rect.y0) as usize..(lim.y1 - rect.y0) as usize {
            veils[r * w..][across.clone()].fill([0.0; 12]);
        }
        let alive = &mut cw.alive;
        let scan = &mut cw.scan;
        clip_samples(root, root.rect, None, rect, alive, &mut cw.marks, scan);
        if alive.is_empty() {
            return;
        }
        let mut veil = Veil::NONE;
        coat(&mut veil, pen);
        let mut step_nodes: Vec<&ClipNode> = Vec::new();
        let mut before = root;
        for &k in &ops[1..] {
            if alive.is_empty() || self.over(asked) {
                break;
            }
            let Some((clip, pen)) = op(k) else { break };
            let row = veil.row();
            let mut commit = |r: usize, x0: i32, x1: i32| commit_veil(veils, r * w, x0, x1, &row);
            if clip.rect != before.rect {
                alive.kill_outside_rect(clip.rect, &mut commit);
                if alive.is_empty() {
                    break;
                }
            }
            let same = match (&before.mask, &clip.mask) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
            if !same && clip.mask.is_some() {
                collect_step_nodes(before.mask.as_ref(), clip.mask.as_ref(), &mut step_nodes);
                for &node in &step_nodes {
                    intersect_clip_shape(alive, &node.shape, scan, &mut commit);
                    if alive.is_empty() {
                        break;
                    }
                }
            }
            coat(&mut veil, pen);
            before = clip;
        }
        if !alive.is_empty() {
            let row = veil.row();
            alive.kill_all(|r, x0, x1| commit_veil(veils, r * w, x0, x1, &row));
        }
        canvas.composite_veils(rect, lim, &cw.veils[..npx]);
    }

    /// Resolves at exact 8×8 samples one chain of clips with all that each lets through painted in
    /// a solid colour that mixes with what is under it in whatever way (see [`Tape::veil_run`]), on
    /// the top layer, a knockout group or not, under a soft mask or none. What the coats over a
    /// sample come to depends there on what its pixel had: it is worked out once for the pixels
    /// that had the same, as far as the last coat over the samples that a clip leaves out (see
    /// `canvas::Grounds`), and no further once a coat has hidden all that was under it.
    fn replay_mixed(&self, ops: &[u32], canvas: &mut Canvas, cw: &mut ClipWork, asked: &mut u32) {
        let _p = h1_core::prof!("band.mixed");
        let rect = canvas.top().rect;
        if rect.is_empty() {
            return;
        }
        let w = rect.width() as usize;
        let npx = w * rect.height() as usize;
        let pen_of = |k: u32| -> Option<(&Clip, &Pen)> {
            match &self.cmds[k as usize] {
                Cmd::Area { clip, pen } => Some((clip, pen)),
                Cmd::Shape { shape, clip, pen } if fills(&shape.as_rect()?, clip.rect.intersect(&rect)) => Some((clip, pen)),
                _ => None,
            }
        };
        let op = |k: u32| -> Option<(&Clip, Coat)> {
            let (clip, pen) = pen_of(k)?;
            let Ink::Solid(rgb) = pen.ink else { return None };
            Some((clip, Coat { rgb, alpha: pen.alpha, blend: pen.blend }))
        };
        let Some((root, first)) = op(ops[0]) else { return };
        // The soft mask they are all under, if they are under one.
        let mask = pen_of(ops[0]).and_then(|(_, pen)| pen.smask.as_deref());
        let lim = root.rect.intersect(&rect);
        if lim.is_empty() {
            return;
        }
        let ClipWork { alive, scan, coats, grounds, marks, .. } = cw;
        grounds.begin(npx, w, (lim.y0 - rect.y0) as usize..(lim.y1 - rect.y0) as usize, (lim.x0 - rect.x0) as usize..(lim.x1 - rect.x0) as usize);
        clip_samples(root, root.rect, None, rect, alive, marks, scan);
        if alive.is_empty() {
            return;
        }
        let layer = canvas.top();
        let knockout = layer.knockout;
        let under = if knockout { layer.backdrop.as_deref() } else { Some(&layer.px[..]) };
        // What the coats so far come to where that is the same whatever was under them, and what
        // they keep of the alpha of the group and add to it.
        let mut same: Option<[f32; 4]> = None;
        let mut ga = [1.0f32, 0.0];
        let lay = |c: &Coat, same: &mut Option<[f32; 4]>, ga: &mut [f32; 2]| {
            let hidden = [c.rgb[0], c.rgb[1], c.rgb[2], 1.0];
            let hides = c.hides() && mask.is_none();
            if knockout {
                *same = hides.then_some(hidden);
                *ga = [0.0, c.alpha];
            } else {
                if hides {
                    *same = Some(hidden);
                } else if let Some(now) = same.as_mut() {
                    c.over(now);
                }
                *ga = [ga[0] * (1.0 - c.alpha), ga[1] * (1.0 - c.alpha) + c.alpha];
            }
        };
        coats.clear();
        lay(&first, &mut same, &mut ga);
        coats.push(first);
        let mut step_nodes: Vec<&ClipNode> = Vec::new();
        let mut before = root;
        for &k in &ops[1..] {
            if alive.is_empty() || self.over(asked) {
                break;
            }
            let Some((clip, coat)) = op(k) else { break };
            {
                let chain = Chain { coats: &coats[..], under, knockout, mask, origin: (rect.x0, rect.y0), w };
                let mut commit = |r: usize, x0: i32, x1: i32| match same {
                    Some(now) => grounds.tell_all(now, ga, r * w, x0, x1),
                    None => grounds.tell(&chain, chain.coats.len(), r, x0, x1),
                };
                if clip.rect != before.rect {
                    alive.kill_outside_rect(clip.rect, &mut commit);
                }
                let step = match (&before.mask, &clip.mask) {
                    (None, None) => false,
                    (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                    (_, held) => held.is_some(),
                };
                if step && !alive.is_empty() {
                    collect_step_nodes(before.mask.as_ref(), clip.mask.as_ref(), &mut step_nodes);
                    for &node in &step_nodes {
                        intersect_clip_shape(alive, &node.shape, scan, &mut commit);
                        if alive.is_empty() {
                            break;
                        }
                    }
                }
            }
            lay(&coat, &mut same, &mut ga);
            coats.push(coat);
            before = clip;
        }
        if !alive.is_empty() {
            let chain = Chain { coats: &coats[..], under, knockout, mask, origin: (rect.x0, rect.y0), w };
            alive.kill_all(|r, x0, x1| match same {
                Some(now) => grounds.tell_all(now, ga, r * w, x0, x1),
                None => grounds.tell(&chain, chain.coats.len(), r, x0, x1),
            });
        }
        canvas.composite_grounds(rect, lim, &cw.grounds.sums[..npx]);
    }

    /// Paints the operations of band `i` on its canvas.
    fn replay(&self, i: usize, canvas: &mut Canvas, ws: &mut Scratch, raster: &mut Raster, cw: &mut ClipWork, seams: &mut Seams) {
        cw.clear_cache();
        seams.begin(self.band_rect(i));
        let bin = &self.bins[i];
        let mut at = 0;
        let mut seen = 0;
        let mut clip_seen = 0;
        let mut odd_seen = 0;
        let mut veil_seen = 0;
        let mut mix_seen = 0;
        let mut asked = 0;
        let mut store = &self.dabs[i][..];
        let mut mode = Blend::Normal;
        while at < bin.len() {
            if self.over(&mut asked) {
                break;
            }
            // In a knockout group too: paint that hides what is under it is there what it is anywhere.
            if self.nested {
                let n = self.clip_run(i, at, &mut clip_seen, &mut odd_seen);
                if n > 0 {
                    self.replay_clipped(&bin[at..at + n], canvas, cw, &mut asked);
                    seams.renew();
                    at += n;
                    continue;
                }
                if !canvas.top().knockout {
                    let n = self.veil_run(i, at, &mut veil_seen, false);
                    if n > 0 {
                        self.replay_veiled(&bin[at..at + n], canvas, cw, &mut asked);
                        seams.renew();
                        at += n;
                        continue;
                    }
                }
                let n = self.veil_run(i, at, &mut mix_seen, true);
                if n > 0 {
                    self.replay_mixed(&bin[at..at + n], canvas, cw, &mut asked);
                    seams.renew();
                    at += n;
                    continue;
                }
            }
            if canvas.layers.len() == 1 {
                let n = self.coats(i, at, &mut seen, odd_seen);
                if n > 0 {
                    canvas.begin_behind();
                    seams.renew();
                    for &k in bin[at..at + n].iter().rev() {
                        if canvas.behind_done() || self.over(&mut asked) {
                            break;
                        }
                        self.one(k, canvas, ws, raster, cw, seams);
                    }
                    canvas.end_behind();
                    seams.renew();
                    at += n;
                    continue;
                }
            }
            let k = bin[at];
            at += 1;
            if k & DABS != 0 {
                if k & STORE != 0 {
                    if k & MODE != 0 {
                        mode = Blend::of(k & !(DABS | STORE | MODE));
                        continue;
                    }
                    let s = (k & !(DABS | STORE)) as usize;
                    store = if s == 0 { &self.dabs[i] } else { &self.stores[s - 1] };
                    continue;
                }
                let (a, b) = ((k & !DABS) as usize, bin[at] as usize);
                at += 1;
                match &mut canvas.layers[..] {
                    [page] if mode == Blend::Normal => dabs(page, &store[a..b]),
                    [.., top] => dabs_in(top, &store[a..b], mode),
                    [] => {}
                }
                continue;
            }
            self.one(k, canvas, ws, raster, cw, seams);
        }
    }

    /// Whether band `i` is nothing but shapes in plain colour laid the usual way, one after the
    /// other: one that [`Tape::replay_light`] paints.
    fn light(&self, i: usize) -> bool {
        if self.nested {
            return false;
        }
        let bin = &self.bins[i];
        let plain = bin.iter().all(|&k| {
            k & DABS == 0
                && match &self.cmds[k as usize] {
                    Cmd::Fill { pen, .. } | Cmd::Shape { pen, .. } => {
                        matches!(pen.ink, Ink::Solid(_)) && pen.blend == Blend::Normal && pen.smask.is_none() && pen.alpha > 0.0
                    }
                    _ => false,
                }
        });
        // What would be laid from the front (see `coats`) is left to be laid so.
        let mut seen = 0;
        plain && self.coats(i, 0, &mut seen, 0) == 0 && seen >= bin.len()
    }

    /// Paints band `i`, which is [`Tape::light`], and turns it into the 8-bit rows `dst`, without
    /// going over the pixels that nothing falls on. The band begins as what it would hold after
    /// the paper, or after the opaque paint that covers all of it before anything else, and only
    /// the stretches of each row that a shape reaches are made ready, painted on as [`Tape::one`]
    /// would and turned into bytes; the rest is filled with what its beginning comes to. Nor is
    /// what the first opaque paint covers whole painted, when it does not cover all the band: the
    /// white box under a clip that so many pages begin with, whose borders fall inside pixels. Its
    /// borders are painted, and the rest of it is told like the paper. Pixel for pixel it is what
    /// [`Tape::replay`] and [`rgb8`] leave.
    fn replay_light(&self, i: usize, w: &mut Work, dst: &mut [u8]) {
        let band = self.band_rect(i);
        let Work { canvas, ws, raster, clip: cw, seams, rest } = w;
        {
            let _p = h1_core::prof!("band.reset");
            canvas.reset_unready(band);
            if self.watch {
                canvas.watch();
            }
            rest.begin(band.y0, band.y1);
        }
        cw.clear_cache();
        seams.begin(band);
        let mut asked = 0;
        for &k in &self.bins[i] {
            if self.over(&mut asked) {
                break;
            }
            let made;
            let (cov, clip, pen, beside) = match &self.cmds[k as usize] {
                Cmd::Fill { cov, clip, pen } => (&**cov, clip, pen, None),
                Cmd::Shape { shape, clip, pen } => {
                    let b = shape.bounds();
                    let (y0, y1) = (band.y0.max(clip.rect.y0).max(b.y0), band.y1.min(clip.rect.y1).min(b.y1));
                    if y0 >= y1 {
                        continue;
                    }
                    let _p = h1_core::prof!("band.raster");
                    made = shape.rows(ws, y0, y1);
                    (&made, clip, pen, if shape.lone { None } else { Some(b) })
                }
                _ => continue,
            };
            let Ink::Solid(rgb) = pen.ink else { continue };
            let _p = h1_core::prof!("band.fill");
            let lim = band.intersect(&clip.rect);
            let c = clip.cov_in(lim, band, raster, cw);
            // Opaque paint all over a band with nothing on it: the band begins with it.
            if rest.bare() && pen.alpha >= 1.0 && lim == band && all_of(cov, band) && c.is_none_or(|c| all_of(c, band)) {
                rest.ground = [rgb[0], rgb[1], rgb[2], 1.0];
                continue;
            }
            // The first paint to fall on the band, and opaque: what it covers whole holds its
            // colour without being painted, and the canvas makes ready the rest of what it paints.
            let first = rest.bare() && pen.alpha >= 1.0;
            if first {
                rest.over = [rgb[0], rgb[1], rgb[2], 1.0];
                canvas.rest = Some(std::mem::take(rest));
            } else {
                let layer = &mut canvas.layers[0];
                for y in cov.y0.max(lim.y0)..cov.y1().min(lim.y1) {
                    let runs = cov.row(y);
                    let (Some(first), Some(last)) = (runs.first(), runs.last()) else { continue };
                    let (x0, x1) = (first.x0.max(lim.x0), last.x1.min(lim.x1));
                    if x0 < x1 {
                        rest.reach(layer, y, x0, x1);
                    }
                }
            }
            match beside {
                None => canvas.fill_with_cov(cov, clip.rect, c, &pen.paint()),
                Some(b) => canvas.fill_beside(cov, clip.rect, c, &pen.paint(), seams, b),
            }
            if let Some(r) = canvas.rest.take() {
                *rest = r;
            }
        }
        self.met.fetch_add(canvas.met(), Ordering::Relaxed);
        let _p = h1_core::prof!("band.rgb8");
        let (mut paper, mut over) = ([0u8; 3], [0u8; 3]);
        rgb8(&rest.ground, &mut paper);
        rgb8(&rest.over, &mut over);
        let wide = band.width().max(0) as usize;
        let at = |x: i32| (x - band.x0) as usize;
        let rows = dst.chunks_exact_mut(wide * 3).zip(canvas.layers[0].px.chunks_exact(wide * 4));
        for ((row, px), r) in rows.zip(rest.rows()) {
            // The pixels `a..b`, which are not ready: those of the stretch laid over the ground,
            // and the ground before it and after it.
            let (g0, g1) = r.inner;
            let idle = |row: &mut [u8], a: i32, b: i32| {
                let mut part = |a: i32, b: i32, rgb: [u8; 3]| {
                    if a < b {
                        flat(&mut row[at(a) * 3..at(b) * 3], rgb);
                    }
                };
                part(a, b.min(g0), paper);
                part(a.max(g0), b.min(g1), over);
                part(a.max(g1), b, paper);
            };
            let mut x = band.x0;
            for &(x0, x1) in r.ready() {
                idle(row, x, x0);
                rgb8(&px[at(x0) * 4..at(x1) * 4], &mut row[at(x0) * 3..at(x1) * 3]);
                x = x1;
            }
            idle(row, x, band.x1);
        }
    }

    /// Paints operation `k` on the canvas of a band.
    #[inline]
    fn one(&self, k: u32, canvas: &mut Canvas, ws: &mut Scratch, raster: &mut Raster, cw: &mut ClipWork, seams: &mut Seams) {
        {
            let whole = canvas.rect();
            match &self.cmds[k as usize] {
                Cmd::Fill { cov, clip, pen } => {
                    let lim = canvas.top().rect.intersect(&clip.rect);
                    let c = clip.cov_in(lim, whole, raster, cw);
                    canvas.fill_with_cov(cov, clip.rect, c, &pen.paint());
                }
                Cmd::Shape { shape, clip, pen } => {
                    let r = canvas.rect().intersect(&clip.rect);
                    let b = shape.bounds();
                    let (y0, y1) = (r.y0.max(b.y0), r.y1.min(b.y1));
                    if y0 < y1 {
                        let cov = {
                            let _p = h1_core::prof!("band.raster");
                            shape.rows(ws, y0, y1)
                        };
                        let _p = h1_core::prof!("band.fill");
                        let c = clip.cov_in(r, whole, raster, cw);
                        if shape.lone {
                            canvas.fill_with_cov(&cov, clip.rect, c, &pen.paint());
                        } else {
                            canvas.fill_beside(&cov, clip.rect, c, &pen.paint(), seams, b);
                        }
                    }
                }
                Cmd::Both { fill, stroke, clip, pens } => {
                    let r = canvas.rect().intersect(&clip.rect);
                    let mut rows = |s: &Shape| {
                        let b = s.bounds();
                        let (y0, y1) = (r.y0.max(b.y0), r.y1.min(b.y1));
                        let _p = h1_core::prof!("band.raster");
                        if y0 < y1 { Some(s.rows(ws, y0, y1)) } else { None }
                    };
                    let (under, over) = (rows(fill), rows(stroke));
                    let _p = h1_core::prof!("band.fill");
                    let c = clip.cov_in(r, whole, raster, cw);
                    canvas.fill_covs_with_cov(under, over, clip.rect, c, &pens[0].paint(), &pens[1].paint());
                }
                Cmd::Area { clip, pen } => {
                    let r = canvas.rect().intersect(&clip.rect);
                    let c = clip.cov_in(r, whole, raster, cw);
                    canvas.fill_clip_with_cov(clip.rect, c, &pen.paint());
                }
                Cmd::Push { rect, isolated, knockout, track_alpha } => {
                    seams.renew();
                    canvas.push_group(*rect, *isolated, *knockout, *track_alpha)
                }
                Cmd::Pop { clip, alpha, blend, smask } => {
                    seams.renew();
                    let lim = if canvas.layers.len() >= 2 {
                        let n = canvas.layers.len();
                        canvas.layers[n - 1].rect.intersect(&clip.rect).intersect(&canvas.layers[n - 2].rect)
                    } else {
                        IRect::EMPTY
                    };
                    let c = if lim.is_empty() { None } else { clip.cov_in(lim, whole, raster, cw) };
                    canvas.pop_group_with_cov(clip.rect, c, *alpha, *blend, smask.as_ref());
                }
                // No band has them once the shapes left for later are made.
                Cmd::Later { .. } | Cmd::Gone => {}
            }
        }
    }

    /// Plays what has been recorded so far on canvases that stay, and forgets it.
    fn play(&mut self) {
        self.ripen();
        let n = self.bins.len();
        let mut kept = std::mem::take(&mut self.kept);
        if kept.is_empty() {
            kept = (0..n)
                .map(|i| {
                    let r = self.band_rect(i);
                    let mut c = Canvas::new(0, 0);
                    c.reset(r);
                    if self.watch {
                        c.watch();
                    }
                    c
                })
                .collect();
        }
        {
            let shared = SharedMut::new(&mut kept[..]);
            let me = &*self;
            me.in_time(|| {
                pool().run(n, |i| {
                    if me.bins[i].is_empty() {
                        return;
                    }
                    // SAFETY: every band index is handed out once, so the canvases are disjoint.
                    let canvas = unsafe { &mut shared.get()[i] };
                    WORK.with(|w| {
                        let w = &mut *w.borrow_mut();
                        me.replay(i, canvas, &mut w.ws, &mut w.raster, &mut w.clip, &mut w.seams);
                    });
                })
            });
        }
        self.kept = kept;
        self.cmds.clear();
        self.tail = 0;
        for b in &mut self.bins {
            b.clear();
        }
        for d in &mut self.dabs {
            d.clear();
        }
        self.stores.clear();
        self.open.fill(SHUT);
        self.using.fill(0);
        self.mode_on.fill(Blend::Normal);
        for l in &mut self.last {
            l.clear();
        }
        self.bytes = 0;
        self.clip_seen = 0;
        self.clips.clear();
        self.buffers.clear();
        self.holding = 0;
        self.fresh.clear();
        self.shared = 0;
    }

    /// Paints everything and returns the page as 8-bit RGB.
    pub fn finish(self) -> Vec<u8> {
        self.finish_of(1).rgb
    }

    /// Paints everything and returns the page, each pixel the mean of `k × k` of the tape (1, 2, 4
    /// or 8, that divide its sides).
    pub fn finish_of(self, k: usize) -> Painted {
        self.finish_as(k)
    }

    /// [`Tape::finish_of`], with the page on the paper that is asked for.
    pub fn finish_as<P: Paper>(mut self, k: usize) -> Painted<P> {
        let _p = h1_core::prof!("tape.finish");
        debug_assert!(self.ahead_of_all.is_none(), "a tape that is held is for another");
        self.settle();
        self.ripen();
        let n = self.bins.len();
        let k = if matches!(k, 2 | 4 | 8) && self.w as usize % k == 0 && self.h as usize % k == 0 { k } else { 1 };
        let stride = self.w as usize / k * 3;
        let total = stride * (self.h as usize / k);
        if stride == 0 {
            return Painted { rgb: P::whole(Vec::new()), met: 0, work: self.work, late: false };
        }
        if !self.kept.is_empty() {
            self.play();
        }
        let band_bytes = stride * (self.rows as usize / k);
        let wide = self.w as usize;
        let rgb = move |px: &[f32], dst: &mut [u8]| {
            if k == 1 {
                rgb8(px, dst);
            } else {
                reduce(px, wide, k, dst);
            }
        };
        let out = {
            let me = &self;
            let within = limit(me.until);
            let out = P::lay(total, band_bytes, n, |i, dst| {
                if !me.kept.is_empty() {
                    rgb(&me.kept[i].layers[0].px, dst);
                } else if me.bins[i].is_empty() {
                    dst.fill(255);
                } else {
                    WORK.with(|w| {
                        let w = &mut *w.borrow_mut();
                        if k == 1 && w.canvas.plain_bottom() && me.light(i) {
                            return me.replay_light(i, w, dst);
                        }
                        {
                            let _p = h1_core::prof!("band.reset");
                            w.canvas.reset(me.band_rect(i));
                            if me.watch {
                                w.canvas.watch();
                            }
                        }
                        me.replay(i, &mut w.canvas, &mut w.ws, &mut w.raster, &mut w.clip, &mut w.seams);
                        me.met.fetch_add(w.canvas.met(), Ordering::Relaxed);
                        let _p = h1_core::prof!("band.rgb8");
                        rgb(&w.canvas.layers[0].px, dst);
                    });
                }
            });
            if within.passed() {
                me.late.store(true, Ordering::Relaxed);
            }
            out
        };
        let met = self.met.load(Ordering::Relaxed) + self.kept.iter().map(|c| c.met()).sum::<u64>();
        let watched = (self.w as u64 * self.h as u64 / 8).max(1);
        let met = (met.saturating_mul(1000) / watched).min(u32::MAX as u64) as u32;
        Painted { rgb: out, met, work: self.work, late: self.late.into_inner() }
    }
}

/// Takes out of the list of a band the operations `gone`, given as (band, operation) in the order
/// they are in it. The runs of dabs before and after one of them, which it had parted, are one again.
fn strike(bin: &mut Vec<u32>, gone: &[(u32, u32)]) {
    let (mut at, mut to, mut next) = (0, 0, 0);
    // Where the run of dabs written last ends, if nothing has been written after it, and whether
    // an operation has been taken out since.
    let (mut run, mut parted) = (None, false);
    while at < bin.len() {
        let k = bin[at];
        if k & DABS == 0 {
            if gone.get(next).is_some_and(|g| g.1 == k) {
                next += 1;
                parted = run.is_some();
            } else {
                bin[to] = k;
                to += 1;
                run = None;
            }
            at += 1;
        } else if k & STORE != 0 || at + 1 == bin.len() {
            bin[to] = k;
            to += 1;
            at += 1;
            run = None;
        } else {
            let end = bin[at + 1];
            if parted && run == Some(k & !DABS) {
                bin[to - 1] = end;
            } else {
                bin[to] = k;
                bin[to + 1] = end;
                to += 2;
            }
            (run, parted) = (Some(end), false);
            at += 2;
        }
    }
    debug_assert_eq!(next, gone.len(), "operations to take out that the band has not");
    bin.truncate(to);
}

/// What coats that let see what is under them make of it, one over another: each colour comes to
/// `under * keeps + alpha_under * owes + adds`, and the alpha to `alpha_under * keeps[3] + adds[3]`,
/// all premultiplied. Normal, Multiply, Screen and Exclusion are of that form, whatever the alpha
/// of the coat, and so is any run of them.
#[derive(Clone, Copy)]
struct Veil {
    adds: [f32; 4],
    keeps: [f32; 4],
    owes: [f32; 3],
}

impl Veil {
    const NONE: Veil = Veil { adds: [0.0; 4], keeps: [1.0; 4], owes: [0.0; 3] };

    /// Whether a coat of `pen` is one of those.
    fn takes(pen: &Pen) -> bool {
        matches!(pen.ink, Ink::Solid(_))
            && matches!(pen.blend, Blend::Normal | Blend::Multiply | Blend::Screen | Blend::Exclusion)
            && pen.smask.is_none()
            && pen.alpha > 0.0
            && pen.alpha <= 1.0
    }

    /// With one more coat on top.
    fn coat(&mut self, rgb: [f32; 3], alpha: f32, blend: Blend) {
        for j in 0..3 {
            let s = alpha * rgb[j];
            // What the coat keeps of the colour under it, and what it takes for the alpha under it.
            let (m, n) = match blend {
                Blend::Multiply => (1.0 - alpha + s, -s),
                Blend::Screen => (1.0 - s, 0.0),
                Blend::Exclusion => (1.0 - 2.0 * s, 0.0),
                _ => (1.0 - alpha, 0.0),
            };
            self.owes[j] = settled(self.owes[j] * m + self.keeps[3] * n);
            self.adds[j] = self.adds[j] * m + self.adds[3] * n + s;
            self.keeps[j] = settled(self.keeps[j] * m);
        }
        self.keeps[3] = settled(self.keeps[3] * (1.0 - alpha));
        self.adds[3] = self.adds[3] * (1.0 - alpha) + alpha;
    }

    /// As twelve numbers: what it adds, what it keeps and what it owes.
    fn row(&self) -> [f32; 12] {
        let (a, k, o) = (self.adds, self.keeps, self.owes);
        [a[0], a[1], a[2], a[3], k[0], k[1], k[2], k[3], o[0], o[1], o[2], 0.0]
    }
}

/// `v`, or nought if it is too small to show: what a thousand coats keep of what is under them
/// never gets to nought by halves, it stays at the smallest number there is, and sums with those
/// are many times slower than with any other.
#[inline]
fn settled(v: f32) -> f32 {
    if v.abs() < 1e-30 { 0.0 } else { v }
}

/// Whether the rectangle `r`, in device space, takes in all the pixels of `lim`: painted under a
/// clip that reaches no further than `lim`, it paints all that the clip lets through.
#[inline]
fn fills(r: &[f64; 4], lim: IRect) -> bool {
    r[0] <= lim.x0 as f64 + 1e-7 && r[1] <= lim.y0 as f64 + 1e-7 && r[2] >= lim.x1 as f64 - 1e-7 && r[3] >= lim.y1 as f64 - 1e-7
}

/// Premultiplied RGBA rows `wide` pixels across to 8-bit RGB, each pixel the mean of `k × k`.
fn reduce(px: &[f32], wide: usize, k: usize, out: &mut [u8]) {
    let w = wide / k;
    let scale = 1.0 / (k * k) as f32;
    let mut row = vec![0.0f32; w * 4];
    for (lines, dst) in px.chunks_exact(wide * 4 * k).zip(out.chunks_exact_mut(w * 3)) {
        row.fill(0.0);
        for line in lines.chunks_exact(wide * 4) {
            for (o, c) in row.chunks_exact_mut(4).zip(line.chunks_exact(4 * k)) {
                for q in c.chunks_exact(4) {
                    o[0] += q[0];
                    o[1] += q[1];
                    o[2] += q[2];
                    o[3] += q[3];
                }
            }
        }
        for v in &mut row {
            *v *= scale;
        }
        rgb8(&row, dst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use h1_core::geom::{Matrix, Rect};
    use h1_core::path::Path;
    use h1_core::raster::FillRule;

    /// Random numbers (xorshift).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// An outline about the unit square, of lines and curves.
    fn blob(rng: &mut Rng) -> Path {
        let mut p = Path::new();
        let mut at = || (rng.next() * 1.4 - 0.2, rng.next() * 1.4 - 0.2);
        for _ in 0..1 + (at().0.abs() * 2.0) as usize {
            let (x, y) = at();
            p.move_to(x, y);
            for k in 0..3 + (at().1.abs() * 5.0) as usize {
                let ((a, b), (c, d), (e, f)) = (at(), at(), at());
                match k % 3 {
                    0 => p.line_to(a, b),
                    1 => p.quad_to(a, b, c, d),
                    _ => p.cubic_to(a, b, c, d, e, f),
                }
            }
            p.close();
        }
        p
    }

    /// A box that holds the points of `path` once `m` has taken them to the device.
    fn held(path: &Path, m: &Matrix) -> Rect {
        let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
        for p in &path.pts {
            let q = m.apply(p.x, p.y);
            (lo, hi) = ([lo[0].min(q.x), lo[1].min(q.y)], [hi[0].max(q.x), hi[1].max(q.y)]);
        }
        Rect::new(lo[0], lo[1], hi[0], hi[1])
    }

    #[test]
    fn shapes_left_for_later_are_as_if_made_at_once() {
        let (w, h) = (240, 900);
        let page = IRect { x0: 0, y0: 0, x1: w, y1: h };
        // The same things painted twice: the shapes left for later, or made as they come.
        let paint = |at_once: bool| {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
            let mut tape = Tape::new(w, h);
            for k in 0..700 {
                let clip = Clip::rect(if k % 5 == 0 { IRect { x0: 30, y0: 100, x1: 200, y1: 640 } } else { page });
                let (alpha, blend) = match k % 7 {
                    0 => (0.5, Blend::Normal),
                    1 => (1.0, Blend::Multiply),
                    _ => (1.0, Blend::Normal),
                };
                let rgb = [rng.next() as f32, rng.next() as f32, rng.next() as f32];
                let p = Paint { src: Source::Solid(rgb), alpha, blend, smask: None };
                let (x, y) = (rng.next() * 280.0 - 20.0, rng.next() * 960.0 - 30.0);
                // Dabs before it, in rows it may be in or may only be said to be in.
                tape.under(&Clip::rect(page), Blend::Normal, None);
                for i in 0..(rng.next() * 6.0) as i32 {
                    tape.dab(Dab::new(x as i32 + 3 * i, y as i32 + 7 * i, 0.4, rgb));
                }
                let mut later = Later::new(clip.rect, if k % 2 == 0 { FillRule::NonZero } else { FillRule::EvenOdd });
                let size = 2.0 + rng.next() * 40.0;
                for _ in 0..1 + (rng.next() * 4.0) as usize {
                    let path = if k % 11 == 3 {
                        // Comes to nothing: there and back.
                        let mut p = Path::new();
                        p.move_to(0.0, 0.0);
                        p.line_to(1.0, 1.0);
                        p.close();
                        p
                    } else {
                        blob(&mut rng)
                    };
                    let m = Matrix::new(size, rng.next() * 3.0, rng.next() * 3.0, -size, x + rng.next() * 30.0, y + rng.next() * 30.0);
                    let mut b = held(&path, &m);
                    if k % 13 == 5 {
                        // Said to be far taller than it is: it is not in the rows it does not reach.
                        (b.y0, b.y1) = (b.y0 - 200.0, b.y1 + 300.0);
                    }
                    later.add(Arc::new(path), m, &b);
                }
                if at_once {
                    tape.ripe(later, &clip, &p);
                } else {
                    tape.later(later, &clip, &p);
                }
            }
            let left = tape.laters.len();
            (tape.finish_of(1), left)
        };
        let ((made, none), (left, some)) = (paint(true), paint(false));
        assert!(none == 0 && some > 400, "{some} left for later");
        assert!(made.rgb.iter().filter(|&&v| v < 250).count() > 50_000);
        assert!(made.rgb == left.rgb);
        assert_eq!(made.work, left.work);
    }

    /// A tape that is held tells what it has come to keep alive, each mask once and to whoever
    /// asks first, with something that tells it from the others: two tapes under the same mask
    /// tell of the same one, and what a tape appended to another had not told yet, that one tells.
    #[test]
    fn a_held_tape_tells_once_what_it_keeps_alive() {
        let (w, h) = (200, 200);
        let page = IRect { x0: 0, y0: 0, x1: w, y1: h };
        let clip = Clip::rect(page);
        let main = Tape::new(w, h);
        let mask = |v: f32| Arc::new(SoftMask { rect: page, data: vec![v; (w * h) as usize], outside: 0.0 });
        let (a, b) = (mask(0.5), mask(0.25));
        let bytes = (w * h) as usize * size_of::<f32>();
        let under = |tape: &mut Tape, m: &Arc<SoftMask>| {
            tape.area(&clip, &Paint { src: Source::Solid([0.2, 0.4, 0.6]), alpha: 1.0, blend: Blend::Normal, smask: Some(m) });
        };
        let mut side = main.side();
        for m in [&a, &a, &b, &a] {
            under(&mut side, m);
        }
        let (_, fresh) = side.weight();
        assert_eq!(fresh.len(), 2);
        assert!(fresh.iter().all(|&(_, n)| n == bytes));
        assert_ne!(fresh[0].0, fresh[1].0);
        // Told once: nothing new the next time, whatever else is painted under them.
        under(&mut side, &b);
        assert!(side.weight().1.is_empty());
        // Another tape under the first of them tells of the same one.
        let mut other = main.side();
        under(&mut other, &a);
        under(&mut other, &a);
        assert_eq!(other.weight().1, vec![fresh[0]]);
        // What a tape had not told when it was appended is told by the one that holds it now.
        let mut last = main.side();
        under(&mut last, &b);
        let mut whole = main.side();
        whole.append(last);
        assert_eq!(whole.weight().1, vec![fresh[1]]);
        // The tape of the page keeps nothing to tell: it is played when it is long.
        let mut page_tape = Tape::new(w, h);
        under(&mut page_tape, &a);
        assert!(page_tape.weight().1.is_empty());
    }
}
