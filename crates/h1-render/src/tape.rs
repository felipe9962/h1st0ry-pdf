//! The drawing tape: the paint operations of a page, recorded while its content is interpreted
//! and painted afterwards band by band, on every thread.
//!
//! A band is a few rows of the page, small enough for its pixels to stay in the cache of the
//! core that paints it. Every operation is filed under the bands it can touch; a band replays
//! its operations in order on a canvas of its own and turns the result into 8-bit rows of the
//! output. No full-page canvas exists unless the tape grows so long that it has to be played
//! before the page ends: then the band canvases are kept and the next stretch goes on top.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use h1_core::cov::Cov;
use h1_core::geom::IRect;
use h1_core::raster::{Raster, Scratch, Shape};
use h1_core::sys::{SharedMut, pool};

use crate::canvas::{Blend, Canvas, Clip, Paint, Shader, SoftMask, Source, dabs, rgb8};
use crate::clip::{ClipNode, ClipWork, collect_step_nodes, commit_span, intersect_chain_leaf_to_root, intersect_clip_shape, intersect_raster_shape, is_descendant};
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
/// Values (pixels × 4) of a band canvas: about what fits in a second-level cache.
const BAND_VALUES: i32 = 1 << 17;

/// In the list of a band: what follows is not an operation but a run of its dabs, from the index in
/// the other bits to the one in the next entry.
const DABS: u32 = 1 << 31;
/// With `DABS`, and nothing more to it: the runs that follow are of the store of dabs whose number is
/// in the other bits, nought being that of the band.
const STORE: u32 = 1 << 30;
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
    Push { rect: IRect, isolated: bool, knockout: bool, track_alpha: bool },
    Pop { clip: Clip, alpha: f32, blend: Blend, smask: Option<Arc<SoftMask>> },
}

pub struct Tape {
    w: i32,
    h: i32,
    /// Rows per band.
    rows: i32,
    cmds: Vec<Cmd>,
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
    /// The clip of one shape that the dabs laid from now on are under (see [`Tape::under`]).
    under: Option<Arc<ClipNode>>,
    /// The buffers behind the paint of the operations recorded, and how many bytes they are.
    buffers: HashSet<usize>,
    holding: usize,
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

/// What comes of a tape painted to its end.
pub struct Painted {
    /// 8-bit RGB.
    pub rgb: Vec<u8>,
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
}

thread_local! {
    static WORK: RefCell<Work> = RefCell::new(Work {
        canvas: Canvas::new(0, 0),
        ws: Scratch::default(),
        raster: Raster::new(),
        clip: ClipWork::default(),
        seams: Seams::default(),
    });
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
            bins: (0..n).map(|_| Vec::new()).collect(),
            dabs: (0..n).map(|_| Vec::new()).collect(),
            stores: Vec::new(),
            open: vec![SHUT; n],
            using: vec![0; n],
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
            clips: HashSet::new(),
            buffers: HashSet::new(),
            holding: 0,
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

    /// A tape of the same page that keeps all it is given, to be appended to this one later.
    pub fn side(&self) -> Tape {
        let mut t = Tape::new(self.w, self.h);
        t.held = true;
        t.watch = self.watch;
        t
    }

    /// Whether a tape that is held has grown as long as one that would have been played.
    pub fn long(&self) -> bool {
        self.cmds.len() >= MAX_CMDS || self.bytes >= MAX_BYTES || self.holding >= MAX_HELD
    }

    /// Adds what `other`, a tape made by [`Tape::side`], recorded: as if it had been recorded here.
    /// Both have to be outside any group.
    pub fn append(&mut self, mut other: Tape) {
        if !(self.plain() && other.plain() && other.kept.is_empty() && other.bins.len() == self.bins.len() && other.w == self.w) {
            debug_assert!(false, "tapes that cannot be joined");
            return;
        }
        if let Some(first) = other.ahead_of_all.take() {
            self.join(*first);
        }
        if other.blank() {
            self.join(other.specks);
            return;
        }
        self.settle();
        std::mem::swap(&mut self.specks, &mut other.specks);
        let base = self.cmds.len() as u32;
        self.cmds.append(&mut other.cmds);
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
            while at < src.len() {
                let k = src[at];
                at += 1;
                if k & DABS == 0 {
                    bin.push(k + base);
                } else if k & STORE != 0 {
                    let s = k & !(DABS | STORE);
                    theirs = if s == 0 { mine } else { s - 1 + first };
                    shift = if s == 0 { off } else { 0 };
                } else {
                    if on != theirs {
                        bin.push(DABS | STORE | theirs);
                        on = theirs;
                    }
                    bin.push(DABS | ((k & !DABS) + shift));
                    bin.push(src[at] + shift);
                    at += 1;
                }
            }
            self.using[b] = on;
            self.open[b] = SHUT;
        }
        self.bytes += other.bytes;
        self.work += other.work;
        self.holding += other.holding;
        self.clips.extend(&other.clips);
        self.nested |= other.nested;
        self.buffers.extend(&other.buffers);
        self.ahead();
    }

    /// Whether nothing but specks has been recorded.
    fn blank(&self) -> bool {
        self.cmds.is_empty() && self.bins.iter().all(|b| b.is_empty())
    }

    /// Paints an opaque mark no larger than a pixel. Only while [`Tape::plain`].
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
        self.specks.join(&other);
    }

    /// Lays the marks gathered so far: something else comes after them.
    #[inline]
    fn settle(&mut self) {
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
        // They come with what their own clips let through.
        let under = self.under.take();
        specks.lay(|d| self.dab(d));
        self.under = under;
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

    /// True outside any group: there dabs can stand for paint.
    #[inline]
    pub fn plain(&self) -> bool {
        self.groups.len() == 1
    }

    /// Has the dabs laid from now on be under `clip`, one shape or a nest of them: each of them is
    /// left with the part of it that the clip lets through on its pixel, as the coverage of any
    /// other paint is. Says whether it can be done, which is always.
    #[inline]
    pub fn under(&mut self, clip: &Clip) -> bool {
        match (&self.under, &clip.mask) {
            (None, None) => {}
            (Some(a), Some(b)) if Arc::ptr_eq(a, b) => {}
            (_, mask) => self.under = mask.clone(),
        }
        true
    }

    /// The canvas the dabs are laid on.
    #[inline]
    fn whole(&self) -> IRect {
        IRect { x0: 0, y0: 0, x1: self.w, y1: self.h }
    }

    /// Lays a dab on a pixel of the page. Only while [`Tape::plain`].
    #[inline]
    pub fn dab(&mut self, mut d: Dab) {
        if d.x < 0 || d.x >= self.w || d.y < 0 || d.y >= self.h {
            return;
        }
        if let Some(clip) = &self.under {
            let part = ClipNode::cover(clip, d.x, d.y, IRect { x0: 0, y0: 0, x1: self.w, y1: self.h });
            if part < 255 {
                if part == 0 {
                    return;
                }
                d.scale(part as f32 * (1.0 / 255.0));
            }
        }
        self.settle();
        let b = self.band_of[d.y as usize] as usize;
        let (bin, store, last) = (&mut self.bins[b], &mut self.dabs[b], &mut self.last[b]);
        let at = store.len() as u32 & !DABS;
        let pixel = (d.y - b as i32 * self.rows) as usize * self.w as usize + d.x as usize;
        let open = self.open[b] as usize;
        if open + 1 == bin.len() {
            let from = bin[open - 1] & !DABS;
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
            bin[open] += 1;
        } else {
            if let Some(l) = last.get_mut(pixel) {
                *l = at + 1;
            }
            if self.using[b] != 0 {
                bin.push(DABS | STORE);
                self.using[b] = 0;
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
        let Some(clip) = self.under.take() else { return self.whole_dabs(dabs) };
        let whole = self.whole();
        // Those that follow each other where the clip lets everything through go as they are.
        let mut at = 0;
        while at < dabs.len() {
            let mut end = at;
            while end < dabs.len() && ClipNode::cover(&clip, dabs[end].x, dabs[end].y, whole) == 255 {
                end += 1;
            }
            if end > at {
                self.whole_dabs(&dabs[at..end]);
                at = end;
            }
            while at < dabs.len() {
                let mut d = dabs[at];
                let part = ClipNode::cover(&clip, d.x, d.y, whole);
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
        let (w, h) = (self.w, self.h);
        let inside = move |d: &Dab| d.x >= 0 && d.x < w && d.y >= 0 && d.y < h;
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
            if self.open[b] as usize + 1 == bin.len() {
                *bin.last_mut().unwrap() += run.len() as u32;
            } else {
                if self.using[b] != 0 {
                    bin.push(DABS | STORE);
                    self.using[b] = 0;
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
        }
    }

    fn ahead(&mut self) {
        if !self.held && self.long() {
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

    pub fn shape(&mut self, shape: Shape, clip: &Clip, p: &Paint<'_>) {
        if self.skip(p) {
            return;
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
    /// front. `seen` is how far the entries have been looked at, to look at none twice.
    fn coats(&self, i: usize, at: usize, seen: &mut usize) -> usize {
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

    /// How far [`Tape::clip_run`] looks for a nested clip.
    const CLIP_AHEAD: usize = 64;

    /// Whether a run starting at `at` in band `i` is plain opaque solid-colour normal-blended paint
    /// of all that clips let through, involving at least one nested clip (`depth >= 2` or baked 8×8
    /// mask), to be resolved at exact 8×8 subpixel samples instead of scalar coverage: there the
    /// edges that show are those of the clips, which often lie on each other. A shape that is less
    /// than all its clip lets through is not of the run: its own edges show, and they are as smooth
    /// under a nest of clips as under none. `seen` avoids re-scanning rejected runs. Until a nested
    /// clip turns up it looks only [`CLIP_AHEAD`] entries ahead: a run of millions under one clip
    /// is not read twice.
    fn clip_run(&self, i: usize, at: usize, seen: &mut usize) -> usize {
        if at < *seen {
            return 0;
        }
        let bin = &self.bins[i];
        let band = self.band_rect(i);
        let mut n = 0;
        let mut has_nested = false;
        for &k in &bin[at..] {
            if k & DABS != 0 || !has_nested && n >= Self::CLIP_AHEAD {
                break;
            }
            let (clip, pen) = match &self.cmds[k as usize] {
                Cmd::Area { clip, pen } => (clip, pen),
                Cmd::Shape { shape, clip, pen } if !clip.is_rect() && shape.as_rect().is_some_and(|r| fills(&r, clip.rect.intersect(&band))) => (clip, pen),
                _ => break,
            };
            if !(matches!(pen.ink, Ink::Solid(_)) && pen.blend == Blend::Normal && pen.smask.is_none() && pen.alpha >= 1.0) {
                break;
            }
            has_nested |= clip.is_nested();
            n += 1;
        }
        *seen = at + n.max(1);
        if has_nested { n } else { 0 }
    }

    /// Resolves a run of opaque solid-colour clipped operations on the top layer at exact 8×8 samples,
    /// walking front-to-back across chunks and forward along monotonic nested clip chains.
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

        let full_clip_op = |k: u32| -> Option<(&Clip, [f32; 3])> {
            match &self.cmds[k as usize] {
                Cmd::Area { clip, pen } => {
                    let Ink::Solid(rgb) = pen.ink else { return None };
                    Some((clip, rgb))
                }
                Cmd::Shape { shape, clip, pen } => {
                    let Ink::Solid(rgb) = pen.ink else { return None };
                    let r = shape.as_rect()?;
                    fills(&r, clip.rect.intersect(&rect)).then_some((clip, rgb))
                }
                _ => None,
            }
        };

        let mut chunks: Vec<(usize, usize, bool)> = Vec::new();
        let mut idx = 0;
        while idx < ops.len() {
            if let Some((mut prev_clip, _)) = full_clip_op(ops[idx]) {
                let mut end = idx + 1;
                let mut prev_lim = prev_clip.rect.intersect(&rect);
                while end < ops.len() {
                    let Some((next_clip, _)) = full_clip_op(ops[end]) else { break };
                    let next_lim = next_clip.rect.intersect(&rect);
                    let rect_ok = next_lim.is_empty()
                        || (next_lim.x0 >= prev_lim.x0
                            && next_lim.y0 >= prev_lim.y0
                            && next_lim.x1 <= prev_lim.x1
                            && next_lim.y1 <= prev_lim.y1);
                    if !rect_ok || !is_descendant(prev_clip.mask.as_ref(), next_clip.mask.as_ref()) {
                        break;
                    }
                    prev_clip = next_clip;
                    prev_lim = next_lim;
                    end += 1;
                }
                chunks.push((idx, end, end - idx >= 2));
                idx = end;
            } else {
                chunks.push((idx, idx + 1, false));
                idx += 1;
            }
        }

        let mut step_nodes: Vec<&ClipNode> = Vec::new();
        let acc = &mut cw.acc[..npx];
        let rem = &mut cw.rem;
        let alive = &mut cw.alive;
        let scan = &mut cw.scan;
        rem.fill_rect(rect);

        for &(c0, c1, is_chain) in chunks.iter().rev() {
            if rem.is_empty() || self.over(asked) {
                break;
            }
            if !is_chain {
                let cmd = &self.cmds[ops[c0] as usize];
                let (clip, shape_opt, rgb) = match cmd {
                    Cmd::Area { clip, pen } => {
                        let Ink::Solid(rgb) = pen.ink else { continue };
                        (clip, None, rgb)
                    }
                    Cmd::Shape { shape, clip, pen } => {
                        let Ink::Solid(rgb) = pen.ink else { continue };
                        (clip, Some(shape), rgb)
                    }
                    _ => continue,
                };
                let mut lim = clip.rect;
                if let Some(s) = shape_opt {
                    lim = lim.intersect(&s.bounds());
                }
                alive.copy_from_masked(rem, lim, &mut scan.tmp_spans);
                if alive.is_empty() {
                    continue;
                }
                if let Some(s) = shape_opt {
                    intersect_raster_shape(alive, s, scan, |_, _, _| {});
                    if alive.is_empty() {
                        continue;
                    }
                }
                if let Some(node) = clip.mask.as_deref() {
                    intersect_chain_leaf_to_root(alive, node, scan, |_, _, _| {});
                    if alive.is_empty() {
                        continue;
                    }
                }
                rem.subtract(alive, &mut scan.tmp_spans);
                let (r0, g0, b0) = (rgb[0], rgb[1], rgb[2]);
                alive.kill_all(|r, x0, x1| commit_span(acc, r * w, x0, x1, r0, g0, b0));
                continue;
            }

            let Some((root_clip, mut cur_rgb)) = full_clip_op(ops[c0]) else { continue };
            alive.copy_from_masked(rem, root_clip.rect, &mut scan.tmp_spans);
            if alive.is_empty() {
                continue;
            }
            if let Some(node) = root_clip.mask.as_deref() {
                intersect_chain_leaf_to_root(alive, node, scan, |_, _, _| {});
                if alive.is_empty() {
                    continue;
                }
            }
            rem.subtract(alive, &mut scan.tmp_spans);

            let mut prev_clip = root_clip;
            for &k in &ops[c0 + 1..c1] {
                if alive.is_empty() || self.over(asked) {
                    break;
                }
                let Some((next_clip, next_rgb)) = full_clip_op(k) else { break };
                let (cr, cg, cb) = (cur_rgb[0], cur_rgb[1], cur_rgb[2]);
                let mut commit = |r: usize, x0: i32, x1: i32| commit_span(acc, r * w, x0, x1, cr, cg, cb);
                if next_clip.rect != prev_clip.rect {
                    alive.kill_outside_rect(next_clip.rect, &mut commit);
                    if alive.is_empty() {
                        break;
                    }
                }
                let same_mask = match (&prev_clip.mask, &next_clip.mask) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                };
                if !same_mask
                    && let Some(next_node) = next_clip.mask.as_deref()
                {
                    let direct_child = match (&prev_clip.mask, &next_node.parent) {
                        (None, None) => true,
                        (Some(p), Some(np)) => Arc::ptr_eq(p, np),
                        _ => false,
                    };
                    if direct_child {
                        intersect_clip_shape(alive, &next_node.shape, scan, &mut commit);
                    } else {
                        collect_step_nodes(prev_clip.mask.as_ref(), next_clip.mask.as_ref(), &mut step_nodes);
                        for &node in &step_nodes {
                            intersect_clip_shape(alive, &node.shape, scan, &mut commit);
                            if alive.is_empty() {
                                break;
                            }
                        }
                    }
                }
                cur_rgb = next_rgb;
                prev_clip = next_clip;
            }
            if !alive.is_empty() {
                let (cr, cg, cb) = (cur_rgb[0], cur_rgb[1], cur_rgb[2]);
                alive.kill_all(|r, x0, x1| commit_span(acc, r * w, x0, x1, cr, cg, cb));
            }
        }

        canvas.composite_acc(rect, &cw.acc[..npx]);
    }

    /// Paints the operations of band `i` on its canvas.
    fn replay(&self, i: usize, canvas: &mut Canvas, ws: &mut Scratch, raster: &mut Raster, cw: &mut ClipWork, seams: &mut Seams) {
        cw.clear_cache();
        seams.begin(self.band_rect(i));
        let bin = &self.bins[i];
        let mut at = 0;
        let mut seen = 0;
        let mut clip_seen = 0;
        let mut asked = 0;
        let mut store = &self.dabs[i][..];
        while at < bin.len() {
            if self.over(&mut asked) {
                break;
            }
            if self.nested && !canvas.top().knockout {
                let n = self.clip_run(i, at, &mut clip_seen);
                if n > 0 {
                    self.replay_clipped(&bin[at..at + n], canvas, cw, &mut asked);
                    seams.renew();
                    at += n;
                    continue;
                }
            }
            if canvas.layers.len() == 1 {
                let n = self.coats(i, at, &mut seen);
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
                    let s = (k & !(DABS | STORE)) as usize;
                    store = if s == 0 { &self.dabs[i] } else { &self.stores[s - 1] };
                    continue;
                }
                let (a, b) = ((k & !DABS) as usize, bin[at] as usize);
                at += 1;
                dabs(&mut canvas.layers[0], &store[a..b]);
                continue;
            }
            self.one(k, canvas, ws, raster, cw, seams);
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
            }
        }
    }

    /// Plays what has been recorded so far on canvases that stay, and forgets it.
    fn play(&mut self) {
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
            });
        }
        self.kept = kept;
        self.cmds.clear();
        for b in &mut self.bins {
            b.clear();
        }
        for d in &mut self.dabs {
            d.clear();
        }
        self.stores.clear();
        self.open.fill(SHUT);
        self.using.fill(0);
        for l in &mut self.last {
            l.clear();
        }
        self.bytes = 0;
        self.clip_seen = 0;
        self.clips.clear();
        self.buffers.clear();
        self.holding = 0;
    }

    /// Paints everything and returns the page as 8-bit RGB.
    pub fn finish(self) -> Vec<u8> {
        self.finish_of(1).rgb
    }

    /// Paints everything and returns the page, each pixel the mean of `k × k` of the tape (1, 2, 4
    /// or 8, that divide its sides).
    pub fn finish_of(mut self, k: usize) -> Painted {
        let _p = h1_core::prof!("tape.finish");
        debug_assert!(self.ahead_of_all.is_none(), "a tape that is held is for another");
        self.settle();
        let n = self.bins.len();
        let k = if matches!(k, 2 | 4 | 8) && self.w as usize % k == 0 && self.h as usize % k == 0 { k } else { 1 };
        let stride = self.w as usize / k * 3;
        let mut out = vec![0u8; stride * (self.h as usize / k)];
        if stride == 0 {
            return Painted { rgb: out, met: 0, work: self.work, late: false };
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
        {
            let shared = SharedMut::new(&mut out[..]);
            let me = &self;
            pool().run(n, |i| {
                // SAFETY: the bands are disjoint row ranges of the output.
                let all = unsafe { shared.get() };
                let a = i * band_bytes;
                let b = (a + band_bytes).min(all.len());
                let dst = &mut all[a..b];
                if !me.kept.is_empty() {
                    rgb(&me.kept[i].layers[0].px, dst);
                } else if me.bins[i].is_empty() {
                    dst.fill(255);
                } else {
                    WORK.with(|w| {
                        let w = &mut *w.borrow_mut();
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
        }
        let met = self.met.load(Ordering::Relaxed) + self.kept.iter().map(|c| c.met()).sum::<u64>();
        let watched = (self.w as u64 * self.h as u64 / 8).max(1);
        let met = (met.saturating_mul(1000) / watched).min(u32::MAX as u64) as u32;
        Painted { rgb: out, met, work: self.work, late: self.late.into_inner() }
    }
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
