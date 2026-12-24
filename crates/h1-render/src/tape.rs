//! The drawing tape: the paint operations of a page, recorded while its content is interpreted
//! and painted afterwards band by band, on every thread.
//!
//! A band is a few rows of the page, small enough for its pixels to stay in the cache of the
//! core that paints it. Every operation is filed under the bands it can touch; a band replays
//! its operations in order on a canvas of its own and turns the result into 8-bit rows of the
//! output. No full-page canvas exists unless the tape grows so long that it has to be played
//! before the page ends: then the band canvases are kept and the next stretch goes on top.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use h1_core::cov::Cov;
use h1_core::geom::IRect;
use h1_core::raster::{Scratch, Shape};
use h1_core::sys::{SharedMut, pool};

use crate::canvas::{Blend, Canvas, Clip, Paint, Shader, SoftMask, Source, dabs, rgb8};

/// A run of plain paint this long that would cover its band this many times over is laid from
/// the front (see `canvas::Behind`).
const COATS: usize = 32;
const COATS_OVER: i64 = 8;
/// Operations kept before the tape is played ahead of time.
const MAX_CMDS: usize = 1 << 17;
/// Bytes of coverage and outlines kept before the tape is played ahead of time.
const MAX_BYTES: usize = 96 << 20;
/// Values (pixels × 4) of a band canvas: about what fits in a second-level cache.
const BAND_VALUES: i32 = 1 << 17;

/// In the list of a band: what follows is not an operation but a run of its dabs, from the index in
/// the other bits to the one in the next entry.
const DABS: u32 = 1 << 31;
/// No run of dabs is open in a band.
const SHUT: u32 = u32::MAX;

/// Ink on one pixel: a colour laid over it with opacity `a`. Thousands of shapes far smaller than a
/// pixel are painted as their dabs, with the ink each of them has.
#[derive(Clone, Copy)]
pub struct Dab {
    pub x: i32,
    pub y: i32,
    pub a: f32,
    pub rgb: [f32; 3],
}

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
    /// Where in the list of each band the end of its open run of dabs is.
    open: Vec<u32>,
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
    /// The band canvases watch for edges that meet (see `canvas::Probe`).
    watch: bool,
    /// How many met, in the bands painted so far that are not kept.
    met: AtomicU64,
}

/// What a thread needs to paint a band.
struct Work {
    canvas: Canvas,
    ws: Scratch,
}

thread_local! {
    static WORK: RefCell<Work> = RefCell::new(Work { canvas: Canvas::new(0, 0), ws: Scratch::default() });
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
            open: vec![SHUT; n],
            band_of: (0..h).map(|y| (y / rows) as u32).collect(),
            groups: vec![(IRect { x0: 0, y0: 0, x1: w, y1: h }, false)],
            bytes: 0,
            kept: Vec::new(),
            held: false,
            clip_seen: 0,
            watch: false,
            met: AtomicU64::new(0),
        }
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
        self.cmds.len() >= MAX_CMDS || self.bytes >= MAX_BYTES
    }

    /// Adds what `other`, a tape made by [`Tape::side`], recorded: as if it had been recorded here.
    /// Both have to be outside any group.
    pub fn append(&mut self, mut other: Tape) {
        if !(self.plain() && other.plain() && other.kept.is_empty() && other.bins.len() == self.bins.len() && other.w == self.w) {
            debug_assert!(false, "tapes that cannot be joined");
            return;
        }
        let base = self.cmds.len() as u32;
        self.cmds.append(&mut other.cmds);
        for b in 0..self.bins.len() {
            let src = &other.bins[b];
            if src.is_empty() {
                continue;
            }
            let (bin, store) = (&mut self.bins[b], &mut self.dabs[b]);
            let off = store.len() as u32;
            bin.reserve(src.len());
            let mut at = 0;
            while at < src.len() {
                let k = src[at];
                at += 1;
                if k & DABS != 0 {
                    bin.push(DABS | ((k & !DABS) + off));
                    bin.push(src[at] + off);
                    at += 1;
                } else {
                    bin.push(k + base);
                }
            }
            store.append(&mut other.dabs[b]);
            self.open[b] = SHUT;
        }
        self.bytes += other.bytes;
        self.ahead();
    }

    /// The device rectangle paint can currently reach.
    #[inline]
    pub fn rect(&self) -> IRect {
        self.groups.last().unwrap().0
    }

    /// Files `cmd` under the bands that rows `y0..y1` of the current group touch.
    fn file(&mut self, y0: i32, y1: i32, cmd: Cmd) {
        let r = self.rect();
        let (a, b) = (y0.max(r.y0), y1.min(r.y1));
        if a >= b || r.x0 >= r.x1 {
            return;
        }
        let i = self.cmds.len() as u32;
        self.cmds.push(cmd);
        for band in (a / self.rows) as usize..=((b - 1) / self.rows) as usize {
            self.bins[band].push(i);
        }
    }

    /// True outside any group: there dabs can stand for paint.
    #[inline]
    pub fn plain(&self) -> bool {
        self.groups.len() == 1
    }

    /// Lays a dab on a pixel of the page. Only while [`Tape::plain`].
    #[inline]
    pub fn dab(&mut self, d: Dab) {
        if d.x < 0 || d.x >= self.w || d.y < 0 || d.y >= self.h {
            return;
        }
        let b = self.band_of[d.y as usize] as usize;
        let (bin, store) = (&mut self.bins[b], &mut self.dabs[b]);
        if self.open[b] as usize + 1 == bin.len() {
            *bin.last_mut().unwrap() += 1;
        } else {
            let at = store.len() as u32 & !DABS;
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
            if (store.len() + run.len()) as u64 >= DABS as u64 {
                for &d in run {
                    self.dab(d);
                }
                continue;
            }
            if self.open[b] as usize + 1 == bin.len() {
                *bin.last_mut().unwrap() += run.len() as u32;
            } else {
                let from = store.len() as u32;
                bin.push(DABS | from);
                bin.push(from + run.len() as u32);
                self.open[b] = bin.len() as u32 - 1;
            }
            store.extend_from_slice(run);
            self.bytes += std::mem::size_of_val(run);
        }
        if self.bytes >= MAX_BYTES && !self.held {
            self.play();
        }
    }

    fn skip(&self, p: &Paint<'_>) -> bool {
        p.alpha <= 0.0 && !self.groups.last().unwrap().1
    }

    /// Counts the coverage of a clip an operation keeps; one after another often share it.
    #[inline]
    fn hold(&mut self, clip: &Clip) {
        if let Some(c) = &clip.cov {
            let at = Arc::as_ptr(c) as usize;
            if at != self.clip_seen {
                self.clip_seen = at;
                self.bytes += c.bytes();
            }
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
        self.hold(clip);
        self.file(y0, y1, Cmd::Fill { cov, clip: clip.clone(), pen: Pen::of(p) });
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
        self.hold(clip);
        self.file(b.y0, b.y1, Cmd::Shape { shape, clip: clip.clone(), pen: Pen::of(p) });
        self.ahead();
    }

    pub fn both(&mut self, fill: Shape, stroke: Shape, clip: &Clip, pf: &Paint<'_>, ps: &Paint<'_>) {
        let (f, s) = (fill.bounds(), stroke.bounds());
        let b = IRect { x0: f.x0.min(s.x0), y0: f.y0.min(s.y0), x1: f.x1.max(s.x1), y1: f.y1.max(s.y1) }.intersect(&clip.rect);
        if b.x0 >= b.x1 {
            return;
        }
        self.bytes += fill.bytes() + stroke.bytes();
        self.hold(clip);
        self.file(b.y0, b.y1, Cmd::Both { fill, stroke, clip: clip.clone(), pens: Box::new([Pen::of(pf), Pen::of(ps)]) });
        self.ahead();
    }

    /// Paints the whole clip region.
    pub fn area(&mut self, clip: &Clip, p: &Paint<'_>) {
        if self.skip(p) || clip.rect.x0 >= clip.rect.x1 {
            return;
        }
        self.hold(clip);
        self.file(clip.rect.y0, clip.rect.y1, Cmd::Area { clip: clip.clone(), pen: Pen::of(p) });
        self.ahead();
    }

    pub fn in_knockout(&self) -> bool {
        self.groups.last().unwrap().1
    }

    pub fn push(&mut self, rect: IRect, isolated: bool, knockout: bool, track_alpha: bool) {
        let parent = self.rect();
        let r = rect.intersect(&parent);
        let r = if r.is_empty() { IRect { x0: parent.x0, y0: parent.y0, x1: parent.x0, y1: parent.y0 } } else { r };
        self.file(r.y0, r.y1, Cmd::Push { rect: r, isolated, knockout, track_alpha });
        self.groups.push((r, knockout));
    }

    pub fn pop(&mut self, clip: &Clip, alpha: f32, blend: Blend, smask: Option<&Arc<SoftMask>>) {
        if self.groups.len() < 2 {
            return;
        }
        let (r, _) = self.groups.pop().unwrap();
        self.file(r.y0, r.y1, Cmd::Pop { clip: clip.clone(), alpha, blend, smask: smask.cloned() });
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
                Cmd::Shape { shape, clip, pen } => (pen, shape.bounds().intersect(&clip.rect)),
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

    /// Paints the operations of band `i` on its canvas.
    fn replay(&self, i: usize, canvas: &mut Canvas, ws: &mut Scratch) {
        let bin = &self.bins[i];
        let mut at = 0;
        let mut seen = 0;
        while at < bin.len() {
            if canvas.layers.len() == 1 {
                let n = self.coats(i, at, &mut seen);
                if n > 0 {
                    canvas.begin_behind();
                    for &k in bin[at..at + n].iter().rev() {
                        if canvas.behind_done() {
                            break;
                        }
                        self.one(k, canvas, ws);
                    }
                    canvas.end_behind();
                    at += n;
                    continue;
                }
            }
            let k = bin[at];
            at += 1;
            if k & DABS != 0 {
                let (a, b) = ((k & !DABS) as usize, bin[at] as usize);
                at += 1;
                dabs(&mut canvas.layers[0], &self.dabs[i][a..b]);
                continue;
            }
            self.one(k, canvas, ws);
        }
    }

    /// Paints operation `k` on the canvas of a band.
    #[inline]
    fn one(&self, k: u32, canvas: &mut Canvas, ws: &mut Scratch) {
        {
            match &self.cmds[k as usize] {
                Cmd::Fill { cov, clip, pen } => canvas.fill(cov, clip, &pen.paint()),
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
                        canvas.fill(&cov, clip, &pen.paint());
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
                    canvas.fill_covs(under, over, clip, &pens[0].paint(), &pens[1].paint());
                }
                Cmd::Area { clip, pen } => canvas.fill_clip(clip, &pen.paint()),
                Cmd::Push { rect, isolated, knockout, track_alpha } => canvas.push_group(*rect, *isolated, *knockout, *track_alpha),
                Cmd::Pop { clip, alpha, blend, smask } => canvas.pop_group(clip, *alpha, *blend, smask.as_ref()),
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
                WORK.with(|w| me.replay(i, canvas, &mut w.borrow_mut().ws));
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
        self.open.fill(SHUT);
        self.bytes = 0;
        self.clip_seen = 0;
    }

    /// Paints everything and returns the page as 8-bit RGB.
    pub fn finish(self) -> Vec<u8> {
        self.finish_of(1).0
    }

    /// Paints everything and returns the page as 8-bit RGB, each pixel the mean of `k × k` of
    /// the tape (1, 2, 4 or 8, that divide its sides), and how many edges met in a thousand of
    /// the watched pixels, if it watched.
    pub fn finish_of(mut self, k: usize) -> (Vec<u8>, u32) {
        let _p = h1_core::prof!("tape.finish");
        let n = self.bins.len();
        let k = if matches!(k, 2 | 4 | 8) && self.w as usize % k == 0 && self.h as usize % k == 0 { k } else { 1 };
        let stride = self.w as usize / k * 3;
        let mut out = vec![0u8; stride * (self.h as usize / k)];
        if stride == 0 {
            return (out, 0);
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
                        me.replay(i, &mut w.canvas, &mut w.ws);
                        me.met.fetch_add(w.canvas.met(), Ordering::Relaxed);
                        let _p = h1_core::prof!("band.rgb8");
                        rgb(&w.canvas.layers[0].px, dst);
                    });
                }
            });
        }
        let met = self.met.load(Ordering::Relaxed) + self.kept.iter().map(|c| c.met()).sum::<u64>();
        let watched = (self.w as u64 * self.h as u64 / 8).max(1);
        (out, (met.saturating_mul(1000) / watched).min(u32::MAX as u64) as u32)
    }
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
