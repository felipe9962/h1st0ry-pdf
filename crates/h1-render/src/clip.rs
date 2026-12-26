//! Clipping regions: lazy chains of device-space shapes and exact 8×8 sample-mask resolution.
//!
//! A single clip shape stays lazy until a band paints through it, where it is rasterised with the
//! exact analytical sweep (preserving smooth 256-level antialiasing). A rectangle inside a rectangle
//! is one more rectangle, and a shape inside a rectangle is a shape cut by it, so both are still
//! single. Other nested clips are evaluated on an 8×8 subpixel grid using per-sub-row sorted span lists so shared and nearly
//! coincident edges intersect cleanly without coverage conflation. Very deep chains collapse into a
//! run-encoded 8×8 mask (`BitCov`) to keep memory bounded on hostile inputs.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use h1_core::cov::{Cov, Span};
use h1_core::geom::{IRect, Matrix, Point, Rect};
use h1_core::path::{Path, TOLERANCE, Verb, flatten_cubic, flatten_quad};
use h1_core::raster::{FillRule, Raster, Scratch, Shape};
use h1_core::sys::pool;

/// Maximum rows handled in one chunk by the 8×8 scanner (`Tape::rows <= 64`).
pub(crate) const SCAN_ROWS: usize = 64;
const MAX_SUB: usize = SCAN_ROWS * 8;

/// Crossings past the first few of a sub-row are listed one by one, and a shape with millions of
/// edges over the same rows would make that list as long as edges times sub-rows. Once it is this
/// long, the crossings are summed on a grid of samples instead, whose size is that of the window.
const SPILL: usize = 1 << 21;

/// Chain depth or byte size above which a clip chain is baked into a compact [`BitCov`].
const MAX_CLIP_DEPTH: u32 = 1 << 17;
const MAX_CLIP_BYTES: usize = 96 << 20;

/// Depth from which a chain is resolved from what was found for its ancestors (see [`Marks`]).
pub(crate) const MARK_DEPTH: u32 = 16;
/// Grids kept for that: how many for each strip of rows, of how many strips, and with how many spans
/// beyond two to a row in all.
const MAX_MARKS: usize = 20;
const MAX_MARK_STRIPS: usize = 128;
const MAX_MARK_SPANS: usize = 1 << 22;

/// Maximum segments for the O(segments) whole-box containment/exclusion test.
const MAX_CONTAIN_SEGS: usize = 128;

/// Cubic flatness tolerance in device pixels for 8×8 sampling: `max(||3p1-2p0-p3||, ||3p2-p0-2p3||) / 4 <= 0.015`.
const FLAT_LIMIT_SQ: f64 = (4.0 * 0.015) * (4.0 * 0.015);

/// Sub-rows per hierarchical culling strip (8 pixel rows = 64 sub-rows).
const Q_SUB: usize = 64;
const MAX_Q: usize = SCAN_ROWS / 8;

/// Maximum de Casteljau subdivision depth for a cubic inside one band.
const MAX_CUBIC_DEPTH: u8 = 12;

/// Marker in [`BitRun::off`] for a solid run of fully covered pixels (`!0u64`).
const BIT_SOLID: u32 = u32::MAX;

/// Marker in [`SpanGrid::len`] indicating that the sub-row spilled into `extra`.
const EXTRA_TAG: u8 = u8::MAX;

#[derive(Clone, Copy, Debug)]
struct BitRun {
    x0: i32,
    x1: i32,
    off: u32,
}

/// Sparse 8×8 subpixel sample mask across contiguous rows `y0..y0 + height`.
#[derive(Clone, Debug)]
pub struct BitCov {
    pub y0: i32,
    pub x0: i32,
    pub x1: i32,
    rows: Vec<u32>,
    runs: Vec<BitRun>,
    masks: Vec<u64>,
}

impl BitCov {
    fn new(y0: i32) -> BitCov {
        BitCov { y0, x0: i32::MAX, x1: i32::MIN, rows: vec![0], runs: Vec::new(), masks: Vec::new() }
    }

    #[inline]
    pub fn height(&self) -> i32 {
        self.rows.len() as i32 - 1
    }

    #[inline]
    pub fn y1(&self) -> i32 {
        self.y0 + self.height()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    pub fn bounds(&self) -> IRect {
        if self.is_empty() {
            IRect::EMPTY
        } else {
            IRect { x0: self.x0, y0: self.y0, x1: self.x1, y1: self.y1() }
        }
    }

    pub fn bytes(&self) -> usize {
        size_of::<BitCov>() + self.rows.len() * 4 + self.runs.len() * size_of::<BitRun>() + self.masks.len() * 8
    }

    #[inline]
    fn row(&self, y: i32) -> &[BitRun] {
        let i = y.wrapping_sub(self.y0);
        if i < 0 || i + 1 >= self.rows.len() as i32 {
            return &[];
        }
        let i = i as usize;
        &self.runs[self.rows[i] as usize..self.rows[i + 1] as usize]
    }

    fn from_spans(grid: &SpanGrid, row_masks: &mut Vec<u64>) -> BitCov {
        let mut out = BitCov::new(grid.rect.y0);
        let x0 = grid.rect.x0;
        for r in 0..grid.h {
            let (p_min, p_max) = grid.build_row_masks(r, row_masks);
            if p_min < p_max {
                let mut c = 0usize;
                let end = p_max - p_min;
                while c < end {
                    let m = row_masks[c];
                    if m == 0 {
                        c += 1;
                    } else if m == !0u64 {
                        let s = c;
                        c += 1;
                        while c < end && row_masks[c] == !0u64 {
                            c += 1;
                        }
                        let (rx0, rx1) = (x0 + (p_min + s) as i32, x0 + (p_min + c) as i32);
                        out.runs.push(BitRun { x0: rx0, x1: rx1, off: BIT_SOLID });
                        out.x0 = out.x0.min(rx0);
                        out.x1 = out.x1.max(rx1);
                    } else {
                        let s = c;
                        let off = out.masks.len() as u32;
                        out.masks.push(m);
                        c += 1;
                        while c < end && row_masks[c] != 0 && row_masks[c] != !0u64 {
                            out.masks.push(row_masks[c]);
                            c += 1;
                        }
                        let (rx0, rx1) = (x0 + (p_min + s) as i32, x0 + (p_min + c) as i32);
                        out.runs.push(BitRun { x0: rx0, x1: rx1, off });
                        out.x0 = out.x0.min(rx0);
                        out.x1 = out.x1.max(rx1);
                    }
                }
            }
            out.rows.push(out.runs.len() as u32);
        }
        out
    }

    fn append(&mut self, o: &BitCov) {
        debug_assert_eq!(o.y0, self.y1());
        if o.height() <= 0 {
            return;
        }
        let r0 = self.runs.len() as u32;
        let m0 = self.masks.len() as u32;
        self.rows.extend(o.rows[1..].iter().map(|&r| r + r0));
        self.runs.extend(o.runs.iter().map(|r| BitRun { x0: r.x0, x1: r.x1, off: if r.off == BIT_SOLID { BIT_SOLID } else { r.off + m0 } }));
        self.masks.extend_from_slice(&o.masks);
        self.x0 = self.x0.min(o.x0);
        self.x1 = self.x1.max(o.x1);
    }

    fn trim(&mut self) {
        let end = self.runs.len() as u32;
        while self.rows.len() > 1 && self.rows[self.rows.len() - 2] == end {
            self.rows.pop();
        }
        let lead = self.rows.iter().take_while(|&&r| r == 0).count();
        if lead > 1 {
            let k = (lead - 1).min(self.rows.len() - 1);
            self.rows.drain(0..k);
            self.y0 += k as i32;
        }
    }

    /// True when the mask is exactly one solid rectangle.
    fn as_rect(&self) -> Option<IRect> {
        if self.is_empty() || !self.masks.is_empty() {
            return None;
        }
        let h = self.height() as usize;
        if self.runs.len() != h {
            return None;
        }
        let (x0, x1) = (self.runs[0].x0, self.runs[0].x1);
        for i in 0..h {
            if self.rows[i + 1] - self.rows[i] != 1 {
                return None;
            }
            let r = &self.runs[i];
            if r.x0 != x0 || r.x1 != x1 {
                return None;
            }
        }
        Some(IRect { x0, y0: self.y0, x1, y1: self.y1() })
    }
}

/// Points from which a lone path is made into a [`Shape`], whose bands need not go through all of it.
const MANY_POINTS: usize = 4096;

/// A path in device space.
#[derive(Debug)]
pub(crate) struct DevPath {
    verbs: Box<[Verb]>,
    pts: Box<[Point]>,
    bbox: [f64; 4],
}

impl DevPath {
    fn bytes(&self) -> usize {
        size_of::<DevPath>() + size_of_val(&self.verbs[..]) + size_of_val(&self.pts[..])
    }
}

/// One shape in a clip chain, already in device space.
#[derive(Debug)]
pub(crate) enum ClipShape {
    /// Device-space path (kept at depth 1 so analytical rasterisation stays smooth), cut by a
    /// rectangle `[x0, y0, x1, y1]` when there is one.
    Path { path: Arc<DevPath>, frame: Option<[f64; 4]>, rule: FillRule },
    /// A long path at depth 1, already in chains.
    Shape(Arc<Shape>),
    /// Pre-decoded lines `[x0, y0, x1, y1]` and cubics `[x0, y0, x1, y1, x2, y2, x3, y3]`. Horizontal
    /// lines cross no row of samples, but `test_outline_box` must know of them.
    Outline { lines: Box<[[f64; 4]]>, cubics: Box<[[f64; 8]]>, bbox: [f64; 4], rule: FillRule },
    /// Axis-aligned rectangle in device space `[x0, y0, x1, y1]`.
    Rect([f64; 4]),
    /// Already rasterised analytical coverage mask.
    Cov(Arc<Cov>),
    /// Baked 8×8 sample mask (collapses long chains to bound memory).
    Bit(Arc<BitCov>),
}

impl ClipShape {
    fn bbox(&self) -> [f64; 4] {
        match self {
            ClipShape::Path { path, frame, .. } => frame.map_or(path.bbox, |f| meet(&path.bbox, &f)),
            ClipShape::Shape(s) => {
                let b = s.bounds();
                [b.x0 as f64, b.y0 as f64, b.x1 as f64, b.y1 as f64]
            }
            ClipShape::Outline { bbox, .. } => *bbox,
            ClipShape::Rect(r) => *r,
            ClipShape::Cov(c) => {
                let b = c.bounds();
                [b.x0 as f64, b.y0 as f64, b.x1 as f64, b.y1 as f64]
            }
            ClipShape::Bit(b) => {
                let r = b.bounds();
                [r.x0 as f64, r.y0 as f64, r.x1 as f64, r.y1 as f64]
            }
        }
    }
}

/// What two rectangles share, `x0 >= x1` or `y0 >= y1` when that is nothing.
fn meet(a: &[f64; 4], b: &[f64; 4]) -> [f64; 4] {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]
}

/// One node in an immutable persistent clip chain.
#[derive(Debug)]
pub(crate) struct ClipNode {
    pub(crate) parent: Option<Arc<ClipNode>>,
    /// Number of nodes from the root to this node (1 for a single shape).
    pub(crate) depth: u32,
    /// True once at least two shapes that do not make a single one have been intersected (or baked
    /// into `Bit`).
    pub(crate) nested: bool,
    /// Accumulated pixel bounding box of this node and all ancestors.
    pub(crate) rect: IRect,
    /// Memory bytes of this node alone.
    pub(crate) bytes: usize,
    /// Cumulative bytes of this node and its unbaked ancestors.
    pub(crate) chain_bytes: usize,
    pub(crate) shape: ClipShape,
    /// What [`ClipNode::cover`] has worked out.
    cover: OnceLock<Cover>,
}

/// What a clip lets through of each pixel, as far as it has been asked for.
#[derive(Debug)]
pub(crate) struct Cover {
    /// The squares of [`TILE`] pixels of the rectangle of the clip, a row of them in each: a row
    /// is made when one of its squares is first asked for.
    tiles: Box<[OnceLock<Box<[OnceLock<Tile>]>>]>,
    /// The rows of squares that are done, of a clip that is worked out a row of them at a time.
    rows: Box<[OnceLock<()>]>,
    /// The bytes it holds, if it is one that a clip keeps: they are among [`KEPT`].
    kept: Option<AtomicUsize>,
}

/// The bytes of the covers that clips keep, and how many they may come to. Past that, what a clip
/// lets through is worked out for whoever asks and kept by them, for as long as they paint under
/// it: a page may have any number of clips with a mark under each, and all of them live.
static KEPT: AtomicUsize = AtomicUsize::new(0);
const MAX_KEPT: usize = 256 << 20;

impl Cover {
    /// The square `i` of the row of squares `j`, if it is worked out.
    #[inline(always)]
    fn tile(&self, i: u32, j: u32) -> Option<&Tile> {
        self.tiles.get(j as usize)?.get()?.get(i as usize)?.get()
    }

    /// Counts bytes it has come to hold.
    #[inline]
    fn note(&self, bytes: usize) {
        if let Some(kept) = &self.kept {
            kept.fetch_add(bytes, Ordering::Relaxed);
            KEPT.fetch_add(bytes, Ordering::Relaxed);
        }
    }
}

impl Drop for Cover {
    fn drop(&mut self) {
        if let Some(kept) = &self.kept {
            KEPT.fetch_sub(kept.load(Ordering::Relaxed), Ordering::Relaxed);
        }
    }
}

/// The side of the squares of pixels in which the cover of a clip is worked out.
const TILE: u32 = 32;

/// The bytes of a chain of clips from which its cover is worked out a row of squares at a time: going
/// through shapes this long once for each square would cost more than the squares are worth. The
/// cover is the same either way.
const ROW_BYTES: usize = 1 << 16;

/// What a clip lets through in a square of pixels.
#[derive(Debug)]
enum Tile {
    Nothing,
    All,
    /// The part of each pixel, in 255ths, row by row.
    Part(Box<[u8]>),
}

/// What a thread works out the covers of clips with.
#[derive(Default)]
struct CoverWork {
    raster: Raster,
    work: ClipWork,
    /// The page whose clips `work` knows of.
    page: u64,
}

thread_local! {
    static COVER: std::cell::RefCell<CoverWork> = std::cell::RefCell::default();
}

/// The pages begun: what a thread keeps of the clips of one is of no use for the next.
static PAGE: AtomicU64 = AtomicU64::new(0);

/// To be called when a page is begun.
pub(crate) fn new_page() {
    PAGE.fetch_add(1, Ordering::Relaxed);
}

/// The coverage over `lim` of the clip that ends at `node`, as [`Clip::eval_cov`] gives it: smooth
/// for one shape, on 8×8 samples for a nest. `whole` is the canvas painted on.
fn chain_cov(node: &Arc<ClipNode>, lim: IRect, whole: IRect, w: &mut CoverWork) -> Cov {
    if !node.nested {
        return eval_single_cov(&node.shape, lim, &mut w.raster);
    }
    if node.depth < MARK_DEPTH {
        return eval_nested_cov(node, lim, &mut w.work.alive, &mut w.work.scan);
    }
    let page = PAGE.load(Ordering::Relaxed);
    if w.page != page {
        w.page = page;
        w.work.clear_cache();
    }
    eval_deep_cov(node, lim, whole, &mut w.work)
}

impl ClipNode {
    /// The part of the pixel that the clip which ends at this node lets through, in 255ths: for the
    /// paint that is laid pixel by pixel. `whole` is the canvas painted on. It is worked out a square
    /// of pixels at a time, the first time one of them is asked for, and once for all the threads: a
    /// clip under which one small mark is made costs what the pixels around the mark do, and one under
    /// which millions are made, what the page does once. A nest of clips is as good as one shape
    /// here, however deep: what it lets through of a pixel is the samples of it inside them all.
    ///
    /// What is worked out is kept by the clip while there is room for what clips keep, and in
    /// `own` when there is not: `own` is of whoever asks, for this clip and no other.
    #[inline]
    pub(crate) fn cover(this: &Arc<ClipNode>, own: &mut Option<Box<Cover>>, x: i32, y: i32, whole: IRect) -> u8 {
        let r = &this.rect;
        if x < r.x0 || x >= r.x1 || y < r.y0 || y >= r.y1 {
            return 0;
        }
        let (x, y) = ((x - r.x0) as u32, (y - r.y0) as u32);
        let (i, j) = (x / TILE, y / TILE);
        let tile = 'found: {
            if let Some(t) = this.cover.get().and_then(|c| c.tile(i, j)) {
                break 'found t;
            }
            if own.is_some() {
                if let Some(t) = own.as_deref().and_then(|c| c.tile(i, j)) {
                    break 'found t;
                }
            }
            Self::cover_miss(this, own, i, j, whole)
        };
        match tile {
            Tile::Nothing => 0,
            Tile::All => 255,
            Tile::Part(t) => t[(y % TILE * TILE + x % TILE) as usize],
        }
    }

    #[cold]
    fn cover_new(&self, kept: bool) -> Cover {
        let down = (self.rect.height() as u32).div_ceil(TILE) as usize;
        // A shape of many points gives whole rows at once, and a long chain goes through all of it
        // for each window: neither is asked for one square at a time. A deep chain goes on from
        // what the thread knows of the rows of the canvas, which is as good for a square.
        let by_rows = match &self.shape {
            ClipShape::Shape(_) if !self.nested => true,
            _ => self.nested && self.depth < MARK_DEPTH && self.chain_bytes >= ROW_BYTES,
        };
        let cover = Cover {
            tiles: (0..down).map(|_| OnceLock::new()).collect(),
            rows: (0..if by_rows { down } else { 0 }).map(|_| OnceLock::new()).collect(),
            kept: kept.then(|| AtomicUsize::new(0)),
        };
        cover.note(std::mem::size_of::<Cover>() + std::mem::size_of_val(&cover.tiles[..]) + std::mem::size_of_val(&cover.rows[..]));
        cover
    }

    #[cold]
    fn cover_miss<'a>(this: &'a Arc<ClipNode>, own: &'a mut Option<Box<Cover>>, i: u32, j: u32, whole: IRect) -> &'a Tile {
        static NOTHING: Tile = Tile::Nothing;
        let cover: &'a Cover = if KEPT.load(Ordering::Relaxed) < MAX_KEPT {
            this.cover.get_or_init(|| this.cover_new(true))
        } else {
            own.get_or_insert_with(|| Box::new(this.cover_new(false)))
        };
        let r = &this.rect;
        let across = (r.width() as u32).div_ceil(TILE) as usize;
        let y0 = r.y0 + (j * TILE) as i32;
        let y1 = (y0 + TILE as i32).min(r.y1);
        let line = cover.tiles[j as usize].get_or_init(|| {
            cover.note(across * std::mem::size_of::<OnceLock<Tile>>());
            (0..across).map(|_| OnceLock::new()).collect()
        });
        let held = |t: &Tile| if let Tile::Part(p) = t { cover.note(p.len()) };
        let Some(row) = cover.rows.get(j as usize) else {
            return line[i as usize].get_or_init(|| {
                let x0 = r.x0 + (i * TILE) as i32;
                let lim = IRect { x0, y0, x1: (x0 + TILE as i32).min(r.x1), y1 };
                let cov = COVER.with(|w| chain_cov(this, lim, whole, &mut w.borrow_mut()));
                let mut tile = Tile::Nothing;
                tiles_of(&cov, lim, |_, t| tile = t);
                held(&tile);
                tile
            });
        };
        row.get_or_init(|| {
            let lim = IRect { x0: r.x0, y0, x1: r.x1, y1 };
            let cov = COVER.with(|w| chain_cov(this, lim, whole, &mut w.borrow_mut()));
            tiles_of(&cov, lim, |k, t| {
                held(&t);
                let _ = line[k].set(t);
            });
        });
        line[i as usize].get().unwrap_or(&NOTHING)
    }
}

/// The squares of [`TILE`] pixels of `lim`, which is one of them high, from left to right, as `cov`
/// covers them.
fn tiles_of(cov: &Cov, lim: IRect, mut put: impl FnMut(usize, Tile)) {
    let side = TILE as usize;
    let n = (lim.width() as usize).div_ceil(side);
    let wide = n * side;
    let mut all = vec![0u8; wide * side];
    cov.for_each(&mut |y, x0, x1, span| {
        if y < lim.y0 || y >= lim.y1 {
            return;
        }
        let (a, b) = (x0.max(lim.x0), x1.min(lim.x1));
        if a >= b {
            return;
        }
        let row = &mut all[(y - lim.y0) as usize * wide..][(a - lim.x0) as usize..(b - lim.x0) as usize];
        match span {
            Span::Solid => row.fill(255),
            Span::Aa(v) => {
                for (o, c) in row.iter_mut().zip(&v[(a - x0) as usize..]) {
                    *o = (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                }
            }
        }
    });
    let rows = lim.height() as usize;
    for k in 0..n {
        let w = (lim.width() as usize - k * side).min(side);
        let mut out = vec![0u8; side * side].into_boxed_slice();
        // How many of its pixels are let through whole, and whether any is at all.
        let (mut whole, mut any) = (0, false);
        for y in 0..rows {
            let from = &all[y * wide + k * side..][..w];
            out[y * side..][..w].copy_from_slice(from);
            for &v in from {
                whole += (v == 255) as usize;
                any |= v != 0;
            }
        }
        put(
            k,
            if !any {
                Tile::Nothing
            } else if whole == w * rows {
                Tile::All
            } else {
                Tile::Part(out)
            },
        );
    }
}

impl Drop for ClipNode {
    fn drop(&mut self) {
        // Iterative drop so million-deep clip chains never overflow the stack.
        let mut cur = self.parent.take();
        while let Some(arc) = cur {
            match Arc::try_unwrap(arc) {
                Ok(mut node) => cur = node.parent.take(),
                Err(_) => break,
            }
        }
    }
}

/// The side of a clipping rectangle this close to the edge of a pixel, in pixels, is taken to be on
/// it: nothing that shows depends on it.
const SNAP: f64 = 1.0 / 65536.0;

/// A clip region: a device rectangle, optionally refined by a lazy chain of shapes inside it.
#[derive(Clone, Debug)]
pub struct Clip {
    pub rect: IRect,
    pub(crate) mask: Option<Arc<ClipNode>>,
}

impl Clip {
    pub fn rect(r: IRect) -> Clip {
        Clip { rect: r, mask: None }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.rect.is_empty()
    }

    /// True when the clip is purely an integer pixel rectangle (no mask or shape chain).
    #[inline]
    pub fn is_rect(&self) -> bool {
        self.mask.is_none()
    }

    /// Whether the other is this clip: its rectangle and its very mask.
    #[inline]
    pub fn same(&self, other: &Clip) -> bool {
        self.rect == other.rect
            && match (&self.mask, &other.mask) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }

    /// The coverage over `lim` of the clip, as [`Clip::eval_cov`] gives it, for who keeps it: `None`
    /// for a rectangle of whole pixels. `whole` is the canvas painted on.
    pub(crate) fn own_cov(&self, lim: IRect, whole: IRect, raster: &mut Raster) -> Option<Cov> {
        let node = self.mask.as_ref()?;
        let lim = lim.intersect(&self.rect);
        Some(if lim.is_empty() {
            Cov::new(lim.y0)
        } else if node.nested {
            COVER.with(|w| chain_cov(node, lim, whole, &mut w.borrow_mut()))
        } else {
            eval_single_cov(&node.shape, lim, raster)
        })
    }

    /// True when this clip represents an intersection of two or more non-rect shapes (or a baked 8×8 mask).
    #[inline]
    pub(crate) fn is_nested(&self) -> bool {
        self.mask.as_deref().is_some_and(|n| n.nested)
    }

    /// Intersects with an integer pixel rectangle.
    pub fn intersect_rect(&self, r: IRect) -> Clip {
        let rect = self.rect.intersect(&r);
        if rect.is_empty() {
            return Clip::rect(IRect::EMPTY);
        }
        Clip { rect, mask: self.mask.clone() }
    }

    /// Intersects with an already rasterised coverage mask.
    pub fn intersect(&self, mask: Cov) -> Clip {
        if mask.is_empty() || self.rect.is_empty() {
            return Clip::rect(IRect::EMPTY);
        }
        if let Some(r) = mask.as_rect() {
            return self.intersect_rect(r);
        }
        let rect = self.rect.intersect(&mask.bounds());
        if rect.is_empty() {
            return Clip::rect(IRect::EMPTY);
        }
        let bytes = size_of::<ClipNode>() + mask.bytes();
        self.push_node(rect, bytes, ClipShape::Cov(Arc::new(mask)))
    }

    /// Intersects with an axis-aligned rectangle in device space.
    pub fn intersect_dev_rect(&self, d: Rect, lim: IRect) -> Clip {
        let lim = self.rect.intersect(&lim);
        if lim.is_empty() || d.is_empty() || !d.x0.is_finite() || !d.y0.is_finite() || !d.x1.is_finite() || !d.y1.is_finite() {
            return Clip::rect(IRect::EMPTY);
        }
        let own = [d.x0.max(lim.x0 as f64), d.y0.max(lim.y0 as f64), d.x1.min(lim.x1 as f64), d.y1.min(lim.y1 as f64)];
        // A rectangle over a rectangle or over a lone path makes one shape of both.
        let (parent, r, path) = match self.mask.as_deref() {
            Some(ClipNode { nested: false, shape: ClipShape::Rect(r), .. }) => (None, meet(r, &own), None),
            Some(ClipNode { nested: false, shape: ClipShape::Path { path, frame, rule }, .. }) => {
                (None, frame.map_or(own, |f| meet(&f, &own)), Some((path, *rule)))
            }
            m => (m, own, None),
        };
        // A side that misses the edge of a pixel by what is lost in the sums is on it: a box that is
        // the page, or a cell of whole pixels, placed with numbers a million times larger.
        let r = r.map(|v| if (v - v.round()).abs() < SNAP { v.round() } else { v });
        let [cx0, cy0, cx1, cy1] = r;
        if !(cx0 < cx1 && cy0 < cy1) {
            return Clip::rect(IRect::EMPTY);
        }
        if r.iter().all(|v| v.fract() == 0.0) {
            let r = IRect { x0: cx0 as i32, y0: cy0 as i32, x1: cx1 as i32, y1: cy1 as i32 };
            // What the integer rectangle does not say, the mask still does.
            let mask = if parent.is_some() || path.is_some() { self.mask.clone() } else { None };
            return Clip { rect: self.rect.intersect(&r), mask };
        }
        let rect = lim.intersect(&IRect::covering(&Rect::new(cx0, cy0, cx1, cy1)));
        if rect.is_empty() {
            return Clip::rect(IRect::EMPTY);
        }
        let (bytes, shape) = match path {
            None => (size_of::<ClipNode>(), ClipShape::Rect(r)),
            Some((path, rule)) => (size_of::<ClipNode>() + path.bytes(), ClipShape::Path { path: path.clone(), frame: Some(r), rule }),
        };
        if parent.is_none() { Clip::rect(rect).push_node(rect, bytes, shape) } else { self.push_node(rect, bytes, shape) }
    }

    /// Intersects with a user-space path transformed by `ctm`. Returns `None` if coordinates are
    /// non-finite and the caller should fall back to rasterising directly.
    pub fn intersect_path(&self, path: &Path, ctm: &Matrix, rule: FillRule, lim: IRect) -> Option<Clip> {
        let lim = self.rect.intersect(&lim);
        if lim.is_empty() || path.is_empty() {
            return Some(Clip::rect(IRect::EMPTY));
        }
        if ctm.is_rectilinear()
            && let Some(r) = path.as_rect()
        {
            let d = ctm.transform_rect(&r);
            if !(d.x0.is_finite() && d.y0.is_finite() && d.x1.is_finite() && d.y1.is_finite()) {
                return None;
            }
            return Some(self.intersect_dev_rect(d, lim));
        }
        let frame = match self.mask.as_deref() {
            None => Some(None),
            Some(ClipNode { nested: false, shape: ClipShape::Rect(r), .. }) => Some(Some(*r)),
            _ => None,
        };
        if let Some(frame) = frame {
            // Depth 1: keep device-space path for smooth analytical rasterisation.
            let mut pts = Vec::with_capacity(path.pts.len());
            let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
            for p in &path.pts {
                let q = ctm.apply(p.x, p.y);
                if !(q.x.is_finite() && q.y.is_finite()) {
                    return None;
                }
                x0 = x0.min(q.x);
                y0 = y0.min(q.y);
                x1 = x1.max(q.x);
                y1 = y1.max(q.y);
                pts.push(q);
            }
            if !(x0 < x1 && y0 < y1) {
                return Some(Clip::rect(IRect::EMPTY));
            }
            let dev = DevPath { verbs: path.verbs.as_slice().into(), pts: pts.into_boxed_slice(), bbox: [x0, y0, x1, y1] };
            let b = frame.map_or(dev.bbox, |f| meet(&dev.bbox, &f));
            let rect = lim.intersect(&IRect::covering(&Rect::new(b[0], b[1], b[2], b[3])));
            if rect.is_empty() {
                return Some(Clip::rect(IRect::EMPTY));
            }
            let alone = Clip::rect(rect);
            if dev.pts.len() > MANY_POINTS {
                let mut raster = Raster::new();
                raster.begin(rect);
                feed_framed(&dev, frame, rect, &mut raster);
                return Some(match raster.finish_outline(rule) {
                    None => Clip::rect(IRect::EMPTY),
                    Some(s) => alone.push_node(rect, size_of::<ClipNode>() + s.bytes(), ClipShape::Shape(Arc::new(s))),
                });
            }
            let bytes = size_of::<ClipNode>() + dev.bytes();
            return Some(alone.push_node(rect, bytes, ClipShape::Path { path: Arc::new(dev), frame, rule }));
        }
        // Depth >= 2: pre-decode into lines + cubics once so every band scans them directly.
        let (lines, cubics, bbox) = decode_outline(path, ctm)?;
        if lines.iter().all(|l| l[1] == l[3]) && cubics.is_empty() {
            return Some(Clip::rect(IRect::EMPTY));
        }
        let rect = lim.intersect(&IRect::covering(&Rect::new(bbox[0], bbox[1], bbox[2], bbox[3])));
        if rect.is_empty() {
            return Some(Clip::rect(IRect::EMPTY));
        }
        let bytes = size_of::<ClipNode>() + lines.len() * size_of::<[f64; 4]>() + cubics.len() * size_of::<[f64; 8]>();
        Some(self.push_node(rect, bytes, ClipShape::Outline { lines, cubics, bbox, rule }))
    }

    fn push_node(&self, rect: IRect, bytes: usize, shape: ClipShape) -> Clip {
        let (depth, nested, chain_bytes) = match &self.mask {
            None => (1, matches!(shape, ClipShape::Bit(_)), bytes),
            Some(p) => (p.depth + 1, true, p.chain_bytes.saturating_add(bytes)),
        };
        let node = Arc::new(ClipNode { parent: self.mask.clone(), depth, nested, rect, bytes, chain_bytes, shape, cover: OnceLock::new() });
        if depth >= MAX_CLIP_DEPTH || chain_bytes >= MAX_CLIP_BYTES {
            return bake_clip(rect, &node);
        }
        Clip { rect, mask: Some(node) }
    }

    /// Evaluates this clip into a smooth (depth 1) or 8×8-sampled (nested) [`Cov`] over `lim`, which
    /// lies in `whole`, the canvas painted on.
    pub(crate) fn eval_cov(&self, lim: IRect, whole: IRect, raster: &mut Raster, work: &mut ClipWork) -> Option<Arc<Cov>> {
        let node = self.mask.as_ref()?;
        let lim = lim.intersect(&self.rect);
        if lim.is_empty() {
            return Some(Arc::new(Cov::new(lim.y0)));
        }
        let ptr = Arc::as_ptr(node) as usize;
        if let Some(c) = work.cache_get(ptr, lim) {
            return Some(c);
        }
        let cov = if !node.nested {
            eval_single_cov(&node.shape, lim, raster)
        } else if node.depth >= MARK_DEPTH {
            eval_deep_cov(node, lim, whole, work)
        } else {
            eval_nested_cov(node, lim, &mut work.alive, &mut work.scan)
        };
        let cov = Arc::new(cov);
        work.cache_put(ptr, lim, cov.clone());
        Some(cov)
    }

    /// The same as [`Clip::eval_cov`], lent from what `work` keeps: nothing is counted or copied
    /// when the clip of one operation is that of the one before.
    #[inline]
    pub(crate) fn cov_in<'a>(&self, lim: IRect, whole: IRect, raster: &mut Raster, work: &'a mut ClipWork) -> Option<&'a Cov> {
        let node = self.mask.as_ref()?;
        let lim = lim.intersect(&self.rect);
        if lim.is_empty() {
            return Some(&work.none);
        }
        let ptr = Arc::as_ptr(node) as usize;
        let at = match work.cache.iter().rposition(|&(p, r, _)| p == ptr && r == lim) {
            Some(at) => at,
            None => {
                self.eval_cov(lim, whole, raster, work)?;
                work.cache.len() - 1
            }
        };
        Some(&*work.cache[at].2)
    }
}

/// Decodes a user-space path transformed by `ctm` into lines and cubics in device space.
fn decode_outline(path: &Path, ctm: &Matrix) -> Option<(Box<[[f64; 4]]>, Box<[[f64; 8]]>, [f64; 4])> {
    let mut lines: Vec<[f64; 4]> = Vec::new();
    let mut cubics: Vec<[f64; 8]> = Vec::new();
    let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    let mut grow = |p: Point| {
        x0 = x0.min(p.x);
        y0 = y0.min(p.y);
        x1 = x1.max(p.x);
        y1 = y1.max(p.y);
    };
    fn push_line(lines: &mut Vec<[f64; 4]>, a: Point, b: Point) {
        if a != b {
            lines.push([a.x, a.y, b.x, b.y]);
        }
    }
    fn push_cubic(lines: &mut Vec<[f64; 4]>, cubics: &mut Vec<[f64; 8]>, p0: Point, p1: Point, p2: Point, p3: Point) {
        if p0.y == p1.y && p1.y == p2.y && p2.y == p3.y {
            push_line(lines, p0, p3);
            return;
        }
        let dx = p3.x - p0.x;
        let dy = p3.y - p0.y;
        let len_sq = dx * dx + dy * dy;
        if len_sq > 0.0 {
            let v1x = p1.x - p0.x;
            let v1y = p1.y - p0.y;
            let v2x = p2.x - p0.x;
            let v2y = p2.y - p0.y;
            let d1 = v1x * dx + v1y * dy;
            let d2 = v2x * dx + v2y * dy;
            if d1 >= 0.0 && d1 <= d2 && d2 <= len_sq {
                let c1 = v1x * dy - v1y * dx;
                let c2 = v2x * dy - v2y * dx;
                if c1 * c1 <= 0.000225 * len_sq && c2 * c2 <= 0.000225 * len_sq {
                    push_line(lines, p0, p3);
                    return;
                }
            }
        } else {
            let u1x = 3.0 * p1.x - 2.0 * p0.x - p3.x;
            let u1y = 3.0 * p1.y - 2.0 * p0.y - p3.y;
            let u2x = 3.0 * p2.x - p0.x - 2.0 * p3.x;
            let u2y = 3.0 * p2.y - p0.y - 2.0 * p3.y;
            if (u1x * u1x + u1y * u1y).max(u2x * u2x + u2y * u2y) <= FLAT_LIMIT_SQ {
                return;
            }
        }
        cubics.push([p0.x, p0.y, p1.x, p1.y, p2.x, p2.y, p3.x, p3.y]);
    }
    let mut i = 0;
    let mut start = Point::new(0.0, 0.0);
    let mut cur = start;
    let mut has_cur = false;
    for v in &path.verbs {
        match v {
            Verb::Move => {
                if has_cur && cur != start {
                    push_line(&mut lines, cur, start);
                }
                let p = ctm.apply(path.pts[i].x, path.pts[i].y);
                i += 1;
                if !(p.x.is_finite() && p.y.is_finite()) {
                    return None;
                }
                grow(p);
                start = p;
                cur = p;
                has_cur = true;
            }
            Verb::Line => {
                let p = ctm.apply(path.pts[i].x, path.pts[i].y);
                i += 1;
                if !(p.x.is_finite() && p.y.is_finite()) {
                    return None;
                }
                grow(p);
                if has_cur {
                    push_line(&mut lines, cur, p);
                    cur = p;
                } else {
                    start = p;
                    cur = p;
                    has_cur = true;
                }
            }
            Verb::Quad => {
                let a = ctm.apply(path.pts[i].x, path.pts[i].y);
                let b = ctm.apply(path.pts[i + 1].x, path.pts[i + 1].y);
                i += 2;
                if !(a.x.is_finite() && a.y.is_finite() && b.x.is_finite() && b.y.is_finite()) {
                    return None;
                }
                grow(a);
                grow(b);
                if !has_cur {
                    start = a;
                    cur = a;
                    has_cur = true;
                }
                let c1 = Point::new((cur.x + 2.0 * a.x) * (1.0 / 3.0), (cur.y + 2.0 * a.y) * (1.0 / 3.0));
                let c2 = Point::new((b.x + 2.0 * a.x) * (1.0 / 3.0), (b.y + 2.0 * a.y) * (1.0 / 3.0));
                push_cubic(&mut lines, &mut cubics, cur, c1, c2, b);
                cur = b;
            }
            Verb::Cubic => {
                let a = ctm.apply(path.pts[i].x, path.pts[i].y);
                let b = ctm.apply(path.pts[i + 1].x, path.pts[i + 1].y);
                let c = ctm.apply(path.pts[i + 2].x, path.pts[i + 2].y);
                i += 3;
                if !(a.x.is_finite() && a.y.is_finite() && b.x.is_finite() && b.y.is_finite() && c.x.is_finite() && c.y.is_finite()) {
                    return None;
                }
                grow(a);
                grow(b);
                grow(c);
                if !has_cur {
                    start = a;
                    cur = a;
                    has_cur = true;
                }
                push_cubic(&mut lines, &mut cubics, cur, a, b, c);
                cur = c;
            }
            Verb::Close => {
                if has_cur && cur != start {
                    push_line(&mut lines, cur, start);
                }
                cur = start;
            }
        }
    }
    if has_cur && cur != start {
        push_line(&mut lines, cur, start);
    }
    Some((lines.into_boxed_slice(), cubics.into_boxed_slice(), [x0, y0, x1, y1]))
}

/// Feeds a path cut by `frame` into the rasteriser, which looks at `lim`.
fn feed_framed(path: &DevPath, frame: Option<[f64; 4]>, lim: IRect, r: &mut Raster) {
    let cut = frame.filter(|f| f[0] > lim.x0 as f64 || f[1] > lim.y0 as f64 || f[2] < lim.x1 as f64 || f[3] < lim.y1 as f64);
    match cut {
        None => feed_device_path(&path.verbs, &path.pts, r),
        Some(f) => {
            let guard = Rect::new(f[0] - 1.0, f[1] - 1.0, f[2] + 1.0, f[3] + 1.0);
            let guard = guard.intersect(&Rect::new(lim.x0 as f64 - 1.0, lim.y0 as f64 - 1.0, lim.x1 as f64 + 1.0, lim.y1 as f64 + 1.0));
            let mut contour: Vec<[f64; 2]> = Vec::new();
            let mut spare = Vec::new();
            let mut i = 0;
            let mut cur = Point::new(0.0, 0.0);
            for v in &path.verbs {
                match v {
                    Verb::Move => {
                        feed_cut(&mut contour, &mut spare, &f, r);
                        cur = path.pts[i];
                        contour.push([cur.x, cur.y]);
                        i += 1;
                    }
                    Verb::Line => {
                        cur = path.pts[i];
                        contour.push([cur.x, cur.y]);
                        i += 1;
                    }
                    Verb::Quad => {
                        let (a, b) = (path.pts[i], path.pts[i + 1]);
                        flatten_quad(cur, a, b, &guard, TOLERANCE, &mut |x, y| contour.push([x, y]));
                        cur = b;
                        i += 2;
                    }
                    Verb::Cubic => {
                        let (a, b, c) = (path.pts[i], path.pts[i + 1], path.pts[i + 2]);
                        flatten_cubic(cur, a, b, c, &guard, TOLERANCE, &mut |x, y| contour.push([x, y]));
                        cur = c;
                        i += 3;
                    }
                    Verb::Close => feed_cut(&mut contour, &mut spare, &f, r),
                }
            }
            feed_cut(&mut contour, &mut spare, &f, r);
        }
    }
}

/// Feeds what of a closed contour is inside `frame`, and empties it. Each side cuts it in turn: what
/// is beyond goes along the side instead, so it winds as before around every point inside.
fn feed_cut(contour: &mut Vec<[f64; 2]>, spare: &mut Vec<[f64; 2]>, frame: &[f64; 4], r: &mut Raster) {
    for side in 0..4 {
        let (axis, at, low) = (side & 1, frame[side], side < 2);
        let inside = |p: &[f64; 2]| if low { p[axis] >= at } else { p[axis] <= at };
        spare.clear();
        let Some(&last) = contour.last() else { return };
        let mut a = last;
        for &b in contour.iter() {
            if inside(&a) != inside(&b) {
                let t = (at - a[axis]) / (b[axis] - a[axis]);
                let mut p = [0.0; 2];
                p[axis] = at;
                p[1 - axis] = a[1 - axis] + (b[1 - axis] - a[1 - axis]) * t;
                spare.push(p);
            }
            if inside(&b) {
                spare.push(b);
            }
            a = b;
        }
        std::mem::swap(contour, spare);
    }
    if contour.len() > 2 {
        r.move_to(contour[0][0], contour[0][1]);
        for p in &contour[1..] {
            r.line_to(p[0], p[1]);
        }
        r.close();
    }
    contour.clear();
}

/// Feeds a device-space path into the analytical rasteriser.
fn feed_device_path(verbs: &[Verb], pts: &[Point], r: &mut Raster) {
    let clip = r.clip();
    let guard = Rect::new(clip.x0 as f64 - 1.0, clip.y0 as f64 - 1.0, clip.x1 as f64 + 1.0, clip.y1 as f64 + 1.0);
    let mut i = 0;
    let mut cur = Point::new(0.0, 0.0);
    for v in verbs {
        match v {
            Verb::Move => {
                cur = pts[i];
                r.move_to(cur.x, cur.y);
                i += 1;
            }
            Verb::Line => {
                cur = pts[i];
                r.line_to(cur.x, cur.y);
                i += 1;
            }
            Verb::Quad => {
                let (a, b) = (pts[i], pts[i + 1]);
                flatten_quad(cur, a, b, &guard, TOLERANCE, &mut |x, y| r.line_to(x, y));
                cur = b;
                i += 2;
            }
            Verb::Cubic => {
                let (a, b, c) = (pts[i], pts[i + 1], pts[i + 2]);
                flatten_cubic(cur, a, b, c, &guard, TOLERANCE, &mut |x, y| r.line_to(x, y));
                cur = c;
                i += 3;
            }
            Verb::Close => r.close(),
        }
    }
    r.close();
}

/// Smooth analytical rasterisation for a single (non-nested) clip shape over `lim`.
fn eval_single_cov(shape: &ClipShape, lim: IRect, raster: &mut Raster) -> Cov {
    match shape {
        ClipShape::Path { path, frame, rule } => {
            raster.begin(lim);
            feed_framed(path, *frame, lim, raster);
            raster.finish(*rule)
        }
        ClipShape::Shape(s) => {
            let b = s.bounds();
            let (y0, y1) = (lim.y0.max(b.y0), lim.y1.min(b.y1));
            if y0 < y1 { s.rows(&mut Scratch::default(), y0, y1).clip_rect(lim) } else { Cov::new(lim.y0) }
        }
        ClipShape::Rect(r) => {
            raster.begin(lim);
            raster.polygon(&[[r[0], r[1]], [r[2], r[1]], [r[2], r[3]], [r[0], r[3]]]);
            raster.finish(FillRule::NonZero)
        }
        ClipShape::Cov(c) => c.clip_rect(lim),
        ClipShape::Outline { .. } | ClipShape::Bit(_) => Cov::new(lim.y0),
    }
}

/// Evaluates a nested clip chain over `lim` in chunks of [`SCAN_ROWS`] rows, producing a [`Cov`].
fn eval_nested_cov(node: &ClipNode, lim: IRect, grid: &mut SpanGrid, scan: &mut SampleScan) -> Cov {
    let mut out = Cov::new(lim.y0);
    let mut y = lim.y0;
    while y < lim.y1 {
        let y1 = (y + SCAN_ROWS as i32).min(lim.y1);
        let strip = IRect { x0: lim.x0, y0: y, x1: lim.x1, y1 };
        grid.fill_rect(strip);
        intersect_chain_leaf_to_root(grid, node, scan, &mut |_, _, _| {});
        grid.append_to_cov(&mut out, &mut scan.row_masks);
        y = y1;
    }
    out.trim();
    out
}

/// [`eval_nested_cov`] for long chains, which go on from what is known of their ancestors.
fn eval_deep_cov(node: &Arc<ClipNode>, lim: IRect, whole: IRect, work: &mut ClipWork) -> Cov {
    let (grid, scan) = (&mut work.alive, &mut work.scan);
    let whole = if whole.intersect(&lim) == lim { whole } else { lim };
    let rows = SCAN_ROWS as i32;
    // Strips of the whole canvas: the same for every clip on it.
    let mut y = whole.y0 + (lim.y0 - whole.y0) / rows * rows;
    let mut out = Cov::new(y);
    while y < lim.y1 {
        let strip = IRect { x0: whole.x0, y0: y, x1: whole.x1, y1: (y + rows).min(whole.y1) };
        work.marks.resolve(node, strip, grid, scan);
        grid.kill_outside_rect(lim, |_, _, _| {});
        grid.append_to_cov(&mut out, &mut scan.row_masks);
        y = strip.y1;
    }
    out.trim();
    out
}

/// Bakes a long clip chain into a single [`ClipShape::Bit`] across threads to bound memory.
fn bake_clip(rect: IRect, node: &Arc<ClipNode>) -> Clip {
    if rect.is_empty() {
        return Clip::rect(IRect::EMPTY);
    }
    let rows = rect.height() as usize;
    let strips = rows.div_ceil(SCAN_ROWS);
    let parts: Vec<Mutex<BitCov>> = (0..strips).map(|_| Mutex::new(BitCov::new(0))).collect();
    pool().run(strips, |i| {
        let y0 = rect.y0 + (i * SCAN_ROWS) as i32;
        let y1 = (y0 + SCAN_ROWS as i32).min(rect.y1);
        let strip = IRect { x0: rect.x0, y0, x1: rect.x1, y1 };
        let mut grid = SpanGrid::default();
        let mut scan = SampleScan::default();
        grid.fill_rect(strip);
        intersect_chain_leaf_to_root(&mut grid, node, &mut scan, &mut |_, _, _| {});
        let bc = BitCov::from_spans(&grid, &mut scan.row_masks);
        *parts[i].lock().unwrap_or_else(|e| e.into_inner()) = bc;
    });
    let mut all = BitCov::new(rect.y0);
    for p in parts {
        all.append(&p.into_inner().unwrap_or_else(|e| e.into_inner()));
    }
    all.trim();
    if all.is_empty() {
        return Clip::rect(IRect::EMPTY);
    }
    if let Some(r) = all.as_rect() {
        return Clip::rect(r);
    }
    let b = all.bounds();
    let bytes = size_of::<ClipNode>() + all.bytes();
    let baked = Arc::new(ClipNode {
        parent: None,
        depth: 2,
        nested: true,
        rect: b,
        bytes,
        chain_bytes: bytes,
        shape: ClipShape::Bit(Arc::new(all)),
        cover: OnceLock::new(),
    });
    Clip { rect: b, mask: Some(baked) }
}

// -----------------------------------------------------------------------------
// 8×8 subpixel span grid & scanline intersector
// -----------------------------------------------------------------------------

/// Per-sub-row sorted disjoint 1/8-pixel live spans `[lo, hi)` over a band of up to [`SCAN_ROWS`]
/// pixel rows. Coordinates `lo, hi` are in `0..=w*8` relative to `rect.x0`.
pub(crate) struct SpanGrid {
    pub(crate) rect: IRect,
    pub(crate) w: usize,
    pub(crate) h: usize,
    pub(crate) n_sub: usize,
    /// Primary live interval per sub-row (hot, 2 KB for a 32-row band).
    span0: Box<[(i32, i32); MAX_SUB]>,
    /// Second live interval per sub-row (only accessed when `len[s] == 2`).
    span1: Box<[(i32, i32); MAX_SUB]>,
    len: [u8; MAX_SUB],
    extra: Vec<Vec<(i32, i32)>>,
    pub(crate) s_first: usize,
    pub(crate) s_last: usize,
    pub(crate) min_x: i32,
    pub(crate) max_x: i32,
    /// Exact min/max live sample-center coordinates `[mx0, my0, mx1, my1]` in device space.
    pub(crate) sub_active: [f64; 4],
    /// Per-8-row-strip tight bounds for hierarchical `test_outline_box` culling.
    n_q: usize,
    q_s0: [usize; MAX_Q],
    q_s1: [usize; MAX_Q],
    q_min_x: [i32; MAX_Q],
    q_max_x: [i32; MAX_Q],
    q_sub: [[f64; 4]; MAX_Q],
}

impl Default for SpanGrid {
    fn default() -> SpanGrid {
        SpanGrid {
            rect: IRect::EMPTY,
            w: 0,
            h: 0,
            n_sub: 0,
            span0: Box::new([(0, 0); MAX_SUB]),
            span1: Box::new([(0, 0); MAX_SUB]),
            len: [0; MAX_SUB],
            extra: Vec::new(),
            s_first: 0,
            s_last: 0,
            min_x: 0,
            max_x: 0,
            sub_active: [0.0; 4],
            n_q: 0,
            q_s0: [0; MAX_Q],
            q_s1: [0; MAX_Q],
            q_min_x: [0; MAX_Q],
            q_max_x: [0; MAX_Q],
            q_sub: [[0.0; 4]; MAX_Q],
        }
    }
}

impl SpanGrid {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.s_first >= self.s_last
    }

    #[inline]
    fn clear_bounds(&mut self) {
        self.s_first = 0;
        self.s_last = 0;
        self.min_x = 0;
        self.max_x = 0;
        self.sub_active = [0.0; 4];
        for q in 0..self.n_q {
            self.q_s0[q] = 0;
            self.q_s1[q] = 0;
            self.q_min_x[q] = 0;
            self.q_max_x[q] = 0;
            self.q_sub[q] = [0.0; 4];
        }
    }

    #[inline]
    fn row_spans_into<'a>(&'a self, s: usize, buf: &'a mut [(i32, i32); 2]) -> &'a [(i32, i32)] {
        let n = self.len[s];
        if n == EXTRA_TAG {
            &self.extra[s]
        } else if n == 0 {
            &[]
        } else if n == 1 {
            buf[0] = self.span0[s];
            &buf[..1]
        } else {
            buf[0] = self.span0[s];
            buf[1] = self.span1[s];
            &buf[..2]
        }
    }

    #[inline]
    fn set_row_spans(&mut self, s: usize, src: &[(i32, i32)]) {
        match src.len() {
            0 => self.len[s] = 0,
            1 => {
                self.span0[s] = src[0];
                self.len[s] = 1;
            }
            2 => {
                self.span0[s] = src[0];
                self.span1[s] = src[1];
                self.len[s] = 2;
            }
            _ => {
                if self.extra.is_empty() {
                    self.extra.resize_with(MAX_SUB, Vec::new);
                }
                self.extra[s].clear();
                self.extra[s].extend_from_slice(src);
                self.len[s] = EXTRA_TAG;
            }
        }
    }

    #[inline]
    fn row_minmax(&self, s: usize) -> (i32, i32) {
        let n = self.len[s];
        if n == 1 {
            self.span0[s]
        } else if n == 2 {
            (self.span0[s].0, self.span1[s].1)
        } else {
            let v = &self.extra[s];
            (v[0].0, v[v.len() - 1].1)
        }
    }

    #[inline]
    fn kill_row<F: FnMut(usize, i32, i32)>(&mut self, s: usize, on_dead: &mut F) {
        let n = self.len[s];
        if n == 0 {
            return;
        }
        let r = s >> 3;
        if n == 1 {
            let (lo, hi) = self.span0[s];
            on_dead(r, lo, hi);
        } else if n == 2 {
            let (lo0, hi0) = self.span0[s];
            let (lo1, hi1) = self.span1[s];
            on_dead(r, lo0, hi0);
            on_dead(r, lo1, hi1);
        } else {
            for &(lo, hi) in &self.extra[s] {
                on_dead(r, lo, hi);
            }
        }
        self.len[s] = 0;
    }

    #[inline]
    fn kill_quarter<F: FnMut(usize, i32, i32)>(&mut self, q: usize, on_dead: &mut F) {
        let qs0 = self.q_s0[q];
        let qs1 = self.q_s1[q];
        for s in qs0..qs1 {
            self.kill_row(s, on_dead);
        }
        self.q_s0[q] = 0;
        self.q_s1[q] = 0;
        self.q_min_x[q] = 0;
        self.q_max_x[q] = 0;
        self.q_sub[q] = [0.0; 4];
    }

    #[inline]
    fn kill_quarters<F: FnMut(usize, i32, i32)>(&mut self, mask: u8, mut on_dead: F) {
        let mut any = false;
        for q in 0..self.n_q {
            if (mask & (1u8 << q)) != 0 && self.q_s0[q] < self.q_s1[q] {
                self.kill_quarter(q, &mut on_dead);
                any = true;
            }
        }
        if any {
            self.recompute_band_from_quarters();
        }
    }

    #[inline]
    fn recompute_band_from_quarters(&mut self) {
        let (mut sf, mut sl, mut mn, mut mx) = (self.n_sub, 0usize, i32::MAX, i32::MIN);
        for q in 0..self.n_q {
            if self.q_s0[q] < self.q_s1[q] {
                if sf == self.n_sub {
                    sf = self.q_s0[q];
                }
                sl = self.q_s1[q];
                if self.q_min_x[q] < mn { mn = self.q_min_x[q]; }
                if self.q_max_x[q] > mx { mx = self.q_max_x[q]; }
            }
        }
        if sf < sl && mn < mx {
            self.s_first = sf;
            self.s_last = sl;
            self.min_x = mn;
            self.max_x = mx;
            let (gx0, gy0) = (self.rect.x0 as f64, self.rect.y0 as f64);
            self.sub_active = [
                gx0 + (mn as f64 + 0.5) * 0.125,
                gy0 + (sf as f64 + 0.5) * 0.125,
                gx0 + ((mx - 1) as f64 + 0.5) * 0.125,
                gy0 + ((sl - 1) as f64 + 0.5) * 0.125,
            ];
        } else {
            self.s_first = 0;
            self.s_last = 0;
            self.min_x = 0;
            self.max_x = 0;
            self.sub_active = [0.0; 4];
        }
    }

    #[inline]
    pub(crate) fn recompute_bounds(&mut self) {
        let (gx0, gy0) = (self.rect.x0 as f64, self.rect.y0 as f64);
        let (mut sf, mut sl, mut mn, mut mx) = (self.n_sub, 0usize, i32::MAX, i32::MIN);
        for q in 0..self.n_q {
            let base = q * Q_SUB;
            let end = (base + Q_SUB).min(self.n_sub);
            let (mut qf, mut ql, mut qmn, mut qmx) = (end, 0usize, i32::MAX, i32::MIN);
            for s in base..end {
                if self.len[s] == 0 {
                    continue;
                }
                if qf == end { qf = s; }
                ql = s + 1;
                let (lo, hi) = self.row_minmax(s);
                if lo < qmn { qmn = lo; }
                if hi > qmx { qmx = hi; }
            }
            if qf < ql && qmn < qmx {
                self.q_s0[q] = qf;
                self.q_s1[q] = ql;
                self.q_min_x[q] = qmn;
                self.q_max_x[q] = qmx;
                self.q_sub[q] = [
                    gx0 + (qmn as f64 + 0.5) * 0.125,
                    gy0 + (qf as f64 + 0.5) * 0.125,
                    gx0 + ((qmx - 1) as f64 + 0.5) * 0.125,
                    gy0 + ((ql - 1) as f64 + 0.5) * 0.125,
                ];
                if sf == self.n_sub { sf = qf; }
                sl = ql;
                if qmn < mn { mn = qmn; }
                if qmx > mx { mx = qmx; }
            } else {
                self.q_s0[q] = 0;
                self.q_s1[q] = 0;
                self.q_min_x[q] = 0;
                self.q_max_x[q] = 0;
                self.q_sub[q] = [0.0; 4];
            }
        }
        if sf < sl && mn < mx {
            self.s_first = sf;
            self.s_last = sl;
            self.min_x = mn;
            self.max_x = mx;
            self.sub_active = [
                gx0 + (mn as f64 + 0.5) * 0.125,
                gy0 + (sf as f64 + 0.5) * 0.125,
                gx0 + ((mx - 1) as f64 + 0.5) * 0.125,
                gy0 + ((sl - 1) as f64 + 0.5) * 0.125,
            ];
        } else {
            self.s_first = 0;
            self.s_last = 0;
            self.min_x = 0;
            self.max_x = 0;
            self.sub_active = [0.0; 4];
        }
    }

    #[inline]
    fn recompute_quarters_mask(&mut self, dirty_q: u8) {
        let (gx0, gy0) = (self.rect.x0 as f64, self.rect.y0 as f64);
        for q in 0..self.n_q {
            if (dirty_q & (1u8 << q)) == 0 {
                continue;
            }
            let base = q * Q_SUB;
            let end = (base + Q_SUB).min(self.n_sub);
            let (mut qf, mut ql, mut qmn, mut qmx) = (end, 0usize, i32::MAX, i32::MIN);
            for s in base..end {
                if self.len[s] == 0 {
                    continue;
                }
                if qf == end { qf = s; }
                ql = s + 1;
                let (lo, hi) = self.row_minmax(s);
                if lo < qmn { qmn = lo; }
                if hi > qmx { qmx = hi; }
            }
            if qf < ql && qmn < qmx {
                self.q_s0[q] = qf;
                self.q_s1[q] = ql;
                self.q_min_x[q] = qmn;
                self.q_max_x[q] = qmx;
                self.q_sub[q] = [
                    gx0 + (qmn as f64 + 0.5) * 0.125,
                    gy0 + (qf as f64 + 0.5) * 0.125,
                    gx0 + ((qmx - 1) as f64 + 0.5) * 0.125,
                    gy0 + ((ql - 1) as f64 + 0.5) * 0.125,
                ];
            } else {
                self.q_s0[q] = 0;
                self.q_s1[q] = 0;
                self.q_min_x[q] = 0;
                self.q_max_x[q] = 0;
                self.q_sub[q] = [0.0; 4];
            }
        }
        self.recompute_band_from_quarters();
    }

    /// Initialises the grid to all 8×8 samples live across `rect`.
    pub(crate) fn fill_rect(&mut self, rect: IRect) {
        let w = rect.width().max(0) as usize;
        let h = rect.height().max(0) as usize;
        debug_assert!(h <= SCAN_ROWS);
        let n_sub = h * 8;
        self.rect = rect;
        self.w = w;
        self.h = h;
        self.n_sub = n_sub;
        self.n_q = n_sub.div_ceil(Q_SUB);
        if w > 0 && h > 0 {
            let w8 = (w as i32) * 8;
            self.span0[..n_sub].fill((0, w8));
            self.len[..n_sub].fill(1);
            let (gx0, gy0) = (rect.x0 as f64, rect.y0 as f64);
            for q in 0..self.n_q {
                let s0 = q * Q_SUB;
                let s1 = (s0 + Q_SUB).min(n_sub);
                self.q_s0[q] = s0;
                self.q_s1[q] = s1;
                self.q_min_x[q] = 0;
                self.q_max_x[q] = w8;
                self.q_sub[q] = [
                    gx0 + 0.0625,
                    gy0 + (s0 as f64 + 0.5) * 0.125,
                    gx0 + ((w8 - 1) as f64 + 0.5) * 0.125,
                    gy0 + ((s1 - 1) as f64 + 0.5) * 0.125,
                ];
            }
            self.s_first = 0;
            self.s_last = n_sub;
            self.min_x = 0;
            self.max_x = w8;
            self.sub_active = [gx0 + 0.0625, gy0 + 0.0625, rect.x1 as f64 - 0.0625, rect.y1 as f64 - 0.0625];
        } else {
            self.len[..n_sub].fill(0);
            self.clear_bounds();
        }
    }

    /// Spans of the sub-rows that have more than two.
    fn spilled(&self) -> usize {
        let of = |s: usize| if self.len[s] == EXTRA_TAG { self.extra[s].len() } else { 0 };
        (self.s_first..self.s_last).map(of).sum()
    }

    /// Copies the subset of `src` lying inside `clip` into this grid (same band `rect`).
    pub(crate) fn copy_from_masked(&mut self, src: &SpanGrid, clip: IRect, tmp: &mut Vec<(i32, i32)>) {
        self.rect = src.rect;
        self.w = src.w;
        self.h = src.h;
        self.n_sub = src.n_sub;
        self.n_q = src.n_q;
        let lim = src.rect.intersect(&clip);
        if src.is_empty() || lim.is_empty() {
            self.len[..self.n_sub].fill(0);
            self.clear_bounds();
            return;
        }
        let sy0 = (((lim.y0 - src.rect.y0) as usize) * 8).max(src.s_first);
        let sy1 = (((lim.y1 - src.rect.y0) as usize) * 8).min(src.s_last);
        let sx0 = (lim.x0 - src.rect.x0) * 8;
        let sx1 = (lim.x1 - src.rect.x0) * 8;
        if sy0 >= sy1 || sx0 >= src.max_x || sx1 <= src.min_x {
            self.len[..self.n_sub].fill(0);
            self.clear_bounds();
            return;
        }
        self.len[..sy0].fill(0);
        self.len[sy1..self.n_sub].fill(0);
        let full_x = sx0 <= src.min_x && sx1 >= src.max_x;
        let mut buf = [(0, 0); 2];
        for s in sy0..sy1 {
            let sn = src.len[s];
            if sn == 0 {
                self.len[s] = 0;
                continue;
            }
            if full_x {
                self.set_row_spans(s, src.row_spans_into(s, &mut buf));
            } else if sn == 1 {
                let (a, b) = src.span0[s];
                let lo = a.max(sx0);
                let hi = b.min(sx1);
                if lo < hi {
                    self.span0[s] = (lo, hi);
                    self.len[s] = 1;
                } else {
                    self.len[s] = 0;
                }
            } else {
                tmp.clear();
                for &(a, b) in src.row_spans_into(s, &mut buf) {
                    let lo = a.max(sx0);
                    let hi = b.min(sx1);
                    if lo < hi {
                        tmp.push((lo, hi));
                    }
                }
                self.set_row_spans(s, tmp);
            }
        }
        self.recompute_bounds();
    }

    /// Kills every remaining live sample in the grid.
    pub(crate) fn kill_all<F: FnMut(usize, i32, i32)>(&mut self, mut on_dead: F) {
        if self.is_empty() {
            return;
        }
        for s in self.s_first..self.s_last {
            self.kill_row(s, &mut on_dead);
        }
        self.clear_bounds();
    }

    /// Kills every live sample outside pixel rectangle `keep`.
    pub(crate) fn kill_outside_rect<F: FnMut(usize, i32, i32)>(&mut self, keep: IRect, mut on_dead: F) {
        if self.is_empty() {
            return;
        }
        let sy0 = ((keep.y0 - self.rect.y0).max(0) as usize * 8).min(self.n_sub);
        let sy1 = ((keep.y1 - self.rect.y0).max(0) as usize * 8).min(self.n_sub);
        let sx0 = ((keep.x0 - self.rect.x0) * 8).max(0);
        let sx1 = ((keep.x1 - self.rect.x0) * 8).min((self.w as i32) * 8);
        if sy0 <= self.s_first && sy1 >= self.s_last && sx0 <= self.min_x && sx1 >= self.max_x {
            return;
        }
        if sy0 >= self.s_last || sy1 <= self.s_first || sx0 >= self.max_x || sx1 <= self.min_x {
            self.kill_all(on_dead);
            return;
        }
        self.intersect_sub_rect(sy0, sy1, sx0, sx1, &mut on_dead);
    }

    /// Intersects `self` with subpixel box `[sx0, sx1) × [sy0, sy1)`.
    fn intersect_sub_rect<F: FnMut(usize, i32, i32)>(&mut self, sy0: usize, sy1: usize, sx0: i32, sx1: i32, on_dead: &mut F) {
        for s in self.s_first..self.s_last {
            let n = self.len[s];
            if n == 0 {
                continue;
            }
            if s < sy0 || s >= sy1 {
                self.kill_row(s, on_dead);
                continue;
            }
            let r = s >> 3;
            if n == 1 {
                let (mut lo, mut hi) = self.span0[s];
                if sx0 >= hi || sx1 <= lo {
                    on_dead(r, lo, hi);
                    self.len[s] = 0;
                    continue;
                }
                if sx0 > lo {
                    on_dead(r, lo, sx0);
                    lo = sx0;
                }
                if sx1 < hi {
                    on_dead(r, sx1, hi);
                    hi = sx1;
                }
                self.span0[s] = (lo, hi);
            } else if n == 2 {
                let pair = [self.span0[s], self.span1[s]];
                let mut out = [(0, 0); 2];
                let mut m = 0usize;
                for &(lo, hi) in &pair {
                    if sx0 >= hi || sx1 <= lo {
                        on_dead(r, lo, hi);
                    } else {
                        let nlo = if sx0 > lo { on_dead(r, lo, sx0); sx0 } else { lo };
                        let nhi = if sx1 < hi { on_dead(r, sx1, hi); sx1 } else { hi };
                        out[m] = (nlo, nhi);
                        m += 1;
                    }
                }
                self.len[s] = m as u8;
                if m >= 1 { self.span0[s] = out[0]; }
                if m == 2 { self.span1[s] = out[1]; }
            } else {
                let v = &mut self.extra[s];
                let mut m = 0usize;
                for i in 0..v.len() {
                    let (lo, hi) = v[i];
                    if sx0 >= hi || sx1 <= lo {
                        on_dead(r, lo, hi);
                    } else {
                        let nlo = if sx0 > lo { on_dead(r, lo, sx0); sx0 } else { lo };
                        let nhi = if sx1 < hi { on_dead(r, sx1, hi); sx1 } else { hi };
                        v[m] = (nlo, nhi);
                        m += 1;
                    }
                }
                if m == 0 {
                    self.len[s] = 0;
                } else if m == 1 {
                    self.span0[s] = v[0];
                    self.len[s] = 1;
                } else if m == 2 {
                    self.span0[s] = v[0];
                    self.span1[s] = v[1];
                    self.len[s] = 2;
                } else {
                    v.truncate(m);
                }
            }
        }
        self.recompute_bounds();
    }

    /// Removes all samples in `other` from `self` (`self &= !other`) and tightens active bounds.
    pub(crate) fn subtract(&mut self, other: &SpanGrid, tmp: &mut Vec<(i32, i32)>) {
        if self.is_empty() || other.is_empty() {
            return;
        }
        let s0 = self.s_first.max(other.s_first);
        let s1 = self.s_last.min(other.s_last);
        if s0 >= s1 || other.max_x <= self.min_x || other.min_x >= self.max_x {
            return;
        }
        let mut abuf = [(0, 0); 2];
        let mut bbuf = [(0, 0); 2];
        for s in s0..s1 {
            let sn = self.len[s];
            let on = other.len[s];
            if sn == 0 || on == 0 {
                continue;
            }
            if sn == 1 && on == 1 {
                let (lo, hi) = self.span0[s];
                let (blo, bhi) = other.span0[s];
                if bhi <= lo || blo >= hi {
                    continue;
                }
                if blo <= lo && bhi >= hi {
                    self.len[s] = 0;
                } else if blo <= lo {
                    self.span0[s] = (bhi, hi);
                } else if bhi >= hi {
                    self.span0[s] = (lo, blo);
                } else {
                    self.span0[s] = (lo, blo);
                    self.span1[s] = (bhi, hi);
                    self.len[s] = 2;
                }
                continue;
            }
            tmp.clear();
            let b = other.row_spans_into(s, &mut bbuf);
            let mut j = 0usize;
            for &(mut lo, hi) in self.row_spans_into(s, &mut abuf) {
                while j < b.len() && b[j].1 <= lo {
                    j += 1;
                }
                while j < b.len() && b[j].0 < hi {
                    let (blo, bhi) = b[j];
                    if blo > lo {
                        tmp.push((lo, blo));
                    }
                    if bhi >= hi {
                        lo = hi;
                        break;
                    }
                    lo = bhi;
                    j += 1;
                }
                if lo < hi {
                    tmp.push((lo, hi));
                }
            }
            self.set_row_spans(s, tmp);
        }
        self.recompute_bounds();
    }

    /// Keeps of `self` the samples that are in `other` too (`self &= other`), a grid over the same
    /// rows, telling `on_dead` of the spans that go, and tightens active bounds.
    pub(crate) fn keep_common<F: FnMut(usize, i32, i32)>(&mut self, other: &SpanGrid, tmp: &mut Vec<(i32, i32)>, mut on_dead: F) {
        if self.is_empty() {
            return;
        }
        if other.is_empty() || other.s_first >= self.s_last || other.s_last <= self.s_first || other.max_x <= self.min_x || other.min_x >= self.max_x {
            self.kill_all(on_dead);
            return;
        }
        let mut abuf = [(0, 0); 2];
        let mut bbuf = [(0, 0); 2];
        let mut less = false;
        for s in self.s_first..self.s_last {
            let sn = self.len[s];
            if sn == 0 {
                continue;
            }
            let on = if s >= other.s_first && s < other.s_last { other.len[s] } else { 0 };
            if on == 0 {
                self.kill_row(s, &mut on_dead);
                less = true;
                continue;
            }
            let r = s >> 3;
            if sn == 1 && on == 1 {
                let (lo, hi) = self.span0[s];
                let (blo, bhi) = other.span0[s];
                let (a, b) = (lo.max(blo), hi.min(bhi));
                if a == lo && b == hi {
                    continue;
                }
                less = true;
                if a < b {
                    if a > lo {
                        on_dead(r, lo, a);
                    }
                    if b < hi {
                        on_dead(r, b, hi);
                    }
                    self.span0[s] = (a, b);
                } else {
                    on_dead(r, lo, hi);
                    self.len[s] = 0;
                }
                continue;
            }
            tmp.clear();
            let b = other.row_spans_into(s, &mut bbuf);
            let mut j = 0usize;
            let mut gone = false;
            for &(lo, hi) in self.row_spans_into(s, &mut abuf) {
                while j < b.len() && b[j].1 <= lo {
                    j += 1;
                }
                // How far the span is known to be kept or gone.
                let mut done = lo;
                let mut k = j;
                while k < b.len() && b[k].0 < hi {
                    let (x0, x1) = (lo.max(b[k].0), hi.min(b[k].1));
                    if x0 > done {
                        on_dead(r, done, x0);
                        gone = true;
                    }
                    tmp.push((x0, x1));
                    done = x1;
                    k += 1;
                }
                if done < hi {
                    on_dead(r, done, hi);
                    gone = true;
                }
                // The last one may reach the next span of `self` too.
                j = k.max(j + 1) - 1;
            }
            if gone {
                self.set_row_spans(s, tmp);
                less = true;
            }
        }
        if less {
            self.recompute_bounds();
        }
    }

    /// Builds 64-bit pixel masks for pixel row `r` across `[p_min, p_max)`.
    fn build_row_masks(&self, r: usize, masks: &mut Vec<u64>) -> (usize, usize) {
        let s_base = r * 8;
        let (mut p_min, mut p_max) = (self.w, 0usize);
        for v in 0..8usize {
            let s = s_base + v;
            if self.len[s] != 0 {
                let (lo, hi) = self.row_minmax(s);
                p_min = p_min.min((lo >> 3) as usize);
                p_max = p_max.max(((hi + 7) >> 3) as usize);
            }
        }
        if p_min >= p_max {
            return (0, 0);
        }
        let span_w = p_max - p_min;
        masks.clear();
        masks.resize(span_w, 0u64);
        let mut buf = [(0, 0); 2];
        for v in 0..8usize {
            let shift = v * 8;
            for &(a, b) in self.row_spans_into(s_base + v, &mut buf) {
                let p0 = (a >> 3) as usize - p_min;
                let r0 = (a & 7) as u32;
                let p1 = (b >> 3) as usize - p_min;
                let r1 = (b & 7) as u32;
                if p0 == p1 {
                    masks[p0] |= (((1u32 << r1) - (1u32 << r0)) as u64) << shift;
                } else {
                    let mut cur = p0;
                    if r0 != 0 {
                        masks[cur] |= ((0xFFu64 << r0) & 0xFF) << shift;
                        cur += 1;
                    }
                    let full = 0xFFu64 << shift;
                    for slot in &mut masks[cur..p1] {
                        *slot |= full;
                    }
                    if r1 != 0 {
                        masks[p1] |= (((1u64 << r1) - 1) & 0xFF) << shift;
                    }
                }
            }
        }
        (p_min, p_max)
    }

    /// Appends this grid's rows as coverage (`popcount / 64`) onto `out`.
    fn append_to_cov(&self, out: &mut Cov, row_masks: &mut Vec<u64>) {
        let x0 = self.rect.x0;
        for r in 0..self.h {
            let (p_min, p_max) = self.build_row_masks(r, row_masks);
            if p_min < p_max {
                let mut c = 0usize;
                let end = p_max - p_min;
                while c < end {
                    let m = row_masks[c];
                    if m == 0 {
                        c += 1;
                    } else if m == !0u64 {
                        let s = c;
                        c += 1;
                        while c < end && row_masks[c] == !0u64 {
                            c += 1;
                        }
                        out.push_solid(x0 + (p_min + s) as i32, x0 + (p_min + c) as i32);
                    } else {
                        out.push_px(x0 + (p_min + c) as i32, m.count_ones() as f32 * (1.0 / 64.0));
                        c += 1;
                    }
                }
            }
            out.end_row();
        }
    }
}

/// Accumulates a killed 1/8-pixel span `[x0, x1)` (band-relative) on pixel row `r` with solid RGB.
#[inline(always)]
pub(crate) fn commit_span(acc: &mut [[f32; 4]], row_off: usize, x0: i32, x1: i32, cr: f32, cg: f32, cb: f32) {
    debug_assert!(x0 < x1);
    let p0 = (x0 >> 3) as usize;
    let p1 = ((x1 - 1) >> 3) as usize;
    if p0 == p1 {
        let w = (x1 - x0) as f32 * (1.0 / 64.0);
        let a = &mut acc[row_off + p0];
        a[0] += cr * w;
        a[1] += cg * w;
        a[2] += cb * w;
        a[3] += w;
        return;
    }
    let r0 = x0 & 7;
    let mut cur = p0;
    if r0 != 0 {
        let w = (8 - r0) as f32 * (1.0 / 64.0);
        let a = &mut acc[row_off + cur];
        a[0] += cr * w;
        a[1] += cg * w;
        a[2] += cb * w;
        a[3] += w;
        cur += 1;
    }
    let full_end = (x1 >> 3) as usize;
    let (fr, fg, fb) = (cr * 0.125, cg * 0.125, cb * 0.125);
    for a in &mut acc[row_off + cur..row_off + full_end] {
        a[0] += fr;
        a[1] += fg;
        a[2] += fb;
        a[3] += 0.125;
    }
    let r1 = x1 & 7;
    if r1 != 0 {
        let w = r1 as f32 * (1.0 / 64.0);
        let a = &mut acc[row_off + full_end];
        a[0] += cr * w;
        a[1] += cg * w;
        a[2] += cb * w;
        a[3] += w;
    }
}

/// Calls `put` with each pixel that the 1/8-pixel span `[x0, x1)` of one row of samples touches, and
/// the part of the pixel that its samples there are.
#[inline(always)]
pub(crate) fn each_px(x0: i32, x1: i32, mut put: impl FnMut(usize, f32)) {
    debug_assert!(x0 < x1);
    let p0 = (x0 >> 3) as usize;
    let p1 = ((x1 - 1) >> 3) as usize;
    if p0 == p1 {
        put(p0, (x1 - x0) as f32 * (1.0 / 64.0));
        return;
    }
    let r0 = x0 & 7;
    let mut cur = p0;
    if r0 != 0 {
        put(cur, (8 - r0) as f32 * (1.0 / 64.0));
        cur += 1;
    }
    let full_end = (x1 >> 3) as usize;
    for p in cur..full_end {
        put(p, 0.125);
    }
    let r1 = x1 & 7;
    if r1 != 0 {
        put(full_end, r1 as f32 * (1.0 / 64.0));
    }
}

/// Accumulates a killed 1/8-pixel span like [`commit_span`], with twelve numbers to each sample
/// instead of a colour: what the coats over it add, keep and owe (see `tape::Veil`).
#[inline(always)]
pub(crate) fn commit_veil(acc: &mut [[f32; 12]], row_off: usize, x0: i32, x1: i32, v: &[f32; 12]) {
    debug_assert!(x0 < x1);
    let mut put = |p: usize, w: f32| {
        for (a, s) in acc[row_off + p].iter_mut().zip(v) {
            *a += s * w;
        }
    };
    let p0 = (x0 >> 3) as usize;
    let p1 = ((x1 - 1) >> 3) as usize;
    if p0 == p1 {
        put(p0, (x1 - x0) as f32 * (1.0 / 64.0));
        return;
    }
    let r0 = x0 & 7;
    let mut cur = p0;
    if r0 != 0 {
        put(cur, (8 - r0) as f32 * (1.0 / 64.0));
        cur += 1;
    }
    let full_end = (x1 >> 3) as usize;
    for p in cur..full_end {
        put(p, 0.125);
    }
    let r1 = x1 & 7;
    if r1 != 0 {
        put(full_end, r1 as f32 * (1.0 / 64.0));
    }
}

/// Intersects sorted disjoint spans `a` and `b`, writing `a ∩ b` to `out` and calling `on_dead`
/// for every interval of `a \ b`. Returns true if any sample was killed.
#[inline]
fn intersect_span_lists<F: FnMut(usize, i32, i32)>(a: &[(i32, i32)], b: &[(i32, i32)], r: usize, out: &mut Vec<(i32, i32)>, on_dead: &mut F) -> bool {
    out.clear();
    let mut dead = false;
    let mut j = 0usize;
    for &(mut lo, hi) in a {
        while j < b.len() && b[j].1 <= lo {
            j += 1;
        }
        while j < b.len() && b[j].0 < hi {
            let (blo, bhi) = b[j];
            if blo > lo {
                on_dead(r, lo, blo);
                dead = true;
            }
            let klo = lo.max(blo);
            let khi = hi.min(bhi);
            if klo < khi {
                out.push((klo, khi));
            }
            if bhi >= hi {
                lo = hi;
                break;
            }
            lo = bhi;
            j += 1;
        }
        if lo < hi {
            on_dead(r, lo, hi);
            dead = true;
        }
    }
    dead
}

/// Reusable scratch space for 8×8 subpixel scan-conversion of one shape over up to [`SCAN_ROWS`] rows.
pub(crate) struct SampleScan {
    inline_x: Box<[[u32; 4]; MAX_SUB]>,
    count: [u32; MAX_SUB],
    w_left: [i32; MAX_SUB],
    w_diff: [i32; MAX_SUB + 1],
    w_base: i32,
    dirty_w_left: usize,
    dirty_w_diff: usize,
    k_min: usize,
    k_max: usize,
    overflow: Vec<(u16, u32)>,
    /// What the crossings of each sample add to the winding number, once the list was too long.
    dense: Vec<i32>,
    dense_w: usize,
    dense_n: usize,
    dense_on: bool,
    ovf_starts: Vec<u32>,
    ovf_sorted: Vec<u32>,
    row_cross: Vec<u32>,
    keep_spans: Vec<(i32, i32)>,
    pub(crate) tmp_spans: Vec<(i32, i32)>,
    row_masks: Vec<u64>,
}

impl Default for SampleScan {
    fn default() -> SampleScan {
        SampleScan {
            inline_x: Box::new([[0; 4]; MAX_SUB]),
            count: [0; MAX_SUB],
            w_left: [0; MAX_SUB],
            w_diff: [0; MAX_SUB + 1],
            w_base: 0,
            dirty_w_left: 0,
            dirty_w_diff: 0,
            k_min: usize::MAX,
            k_max: 0,
            overflow: Vec::new(),
            dense: Vec::new(),
            dense_w: 0,
            dense_n: 0,
            dense_on: false,
            ovf_starts: Vec::new(),
            ovf_sorted: Vec::new(),
            row_cross: Vec::new(),
            keep_spans: Vec::new(),
            tmp_spans: Vec::new(),
            row_masks: Vec::new(),
        }
    }
}

/// Result of the O(segments) whole-box containment test.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BoxTest {
    Inside,
    Outside,
    Crosses,
}

/// If the convex hull of cubic `q` is strictly separated from `[rx0, rx1] × [ry0, ry1]` by a box
/// face or by a line parallel to the chord `p0 -> p3`, returns `Some(delta_wind)` for the leftward
/// ray `(-inf, rx0] × {py}`. Returns `None` if separation is not yet proven.
#[inline]
fn cubic_box_sep(q: &[f64; 8], rx0: f64, ry0: f64, rx1: f64, ry1: f64, py: f64) -> Option<i32> {
    let [x0, y0, x1, y1, x2, y2, x3, y3] = *q;
    let lo_y = y0.min(y1).min(y2).min(y3);
    let hi_y = y0.max(y1).max(y2).max(y3);
    if hi_y <= ry0 || lo_y >= ry1 {
        return Some(0);
    }
    let lo_x = x0.min(x1).min(x2).min(x3);
    if lo_x >= rx1 {
        return Some(0);
    }
    let hi_x = x0.max(x1).max(x2).max(x3);
    if hi_x <= rx0 {
        return Some(if y0 <= py && py < y3 { 1 } else if y3 <= py && py < y0 { -1 } else { 0 });
    }
    let nx = y0 - y3;
    let ny = x3 - x0;
    let s1 = nx * (x1 - x0) + ny * (y1 - y0);
    let s2 = nx * (x2 - x0) + ny * (y2 - y0);
    let c_min = 0.0f64.min(s1).min(s2);
    let c_max = 0.0f64.max(s1).max(s2);
    let bx_lo = if nx >= 0.0 { rx0 } else { rx1 };
    let by_lo = if ny >= 0.0 { ry0 } else { ry1 };
    let b_min = nx * (bx_lo - x0) + ny * (by_lo - y0);
    if c_max < b_min {
        return Some(if nx > 0.0 && y3 <= py && py < y0 { -1 } else { 0 });
    }
    let bx_hi = if nx >= 0.0 { rx1 } else { rx0 };
    let by_hi = if ny >= 0.0 { ry1 } else { ry0 };
    let b_max = nx * (bx_hi - x0) + ny * (by_hi - y0);
    if c_min > b_max {
        return Some(if nx < 0.0 && y0 <= py && py < y3 { 1 } else { 0 });
    }
    None
}

/// Tests whether the live sample-center box `sa = [mx0, my0, mx1, my1]` is wholly inside or wholly
/// outside an outline without rasterising. Clips lines to `[ry0, ry1]` and uses convex-hull chord
/// separation plus up to 4 de Casteljau splits for cubics.
#[inline]
fn test_outline_box(lines: &[[f64; 4]], cubics: &[[f64; 8]], rule: FillRule, sa: [f64; 4]) -> BoxTest {
    const EPS: f64 = 1e-5;
    let (rx0, ry0, rx1, ry1) = (sa[0] - EPS, sa[1] - EPS, sa[2] + EPS, sa[3] + EPS);
    let py = sa[1];
    let mut wind = 0i32;
    for &[x0, y0, x1, y1] in lines {
        let (ax, ay, bx, by, dir) = if y0 < y1 { (x0, y0, x1, y1, 1i32) } else { (x1, y1, x0, y0, -1i32) };
        if by <= ry0 || ay >= ry1 {
            continue;
        }
        let (lo_x, hi_x) = if ax < bx { (ax, bx) } else { (bx, ax) };
        if lo_x >= rx1 {
            continue;
        }
        if hi_x <= rx0 {
            if ay <= py && py < by {
                wind += dir;
            }
            continue;
        }
        let slope = (bx - ax) / (by - ay);
        if !slope.is_finite() {
            return BoxTest::Crosses;
        }
        let xa = if ay < ry0 { ax + (ry0 - ay) * slope } else { ax };
        let xb = if by > ry1 { ax + (ry1 - ay) * slope } else { bx };
        let (cx0, cx1) = if xa < xb { (xa, xb) } else { (xb, xa) };
        if cx0 >= rx1 {
            continue;
        }
        if cx1 <= rx0 {
            if ay <= py && py < by {
                wind += dir;
            }
            continue;
        }
        return BoxTest::Crosses;
    }
    for &c in cubics {
        if let Some(dw) = cubic_box_sep(&c, rx0, ry0, rx1, ry1, py) {
            wind += dw;
            continue;
        }
        if (c[1] > ry0 && c[1] < ry1 && c[0] > rx0 && c[0] < rx1) || (c[7] > ry0 && c[7] < ry1 && c[6] > rx0 && c[6] < rx1) {
            return BoxTest::Crosses;
        }
        let mut stack = [([0.0f64; 8], 0u8); 10];
        let mut sp = 1usize;
        stack[0] = (c, 0);
        while sp > 0 {
            sp -= 1;
            let (q, depth) = stack[sp];
            if depth >= 4 {
                return BoxTest::Crosses;
            }
            let m01x = 0.5 * (q[0] + q[2]);
            let m01y = 0.5 * (q[1] + q[3]);
            let m12x = 0.5 * (q[2] + q[4]);
            let m12y = 0.5 * (q[3] + q[5]);
            let m23x = 0.5 * (q[4] + q[6]);
            let m23y = 0.5 * (q[5] + q[7]);
            let m012x = 0.5 * (m01x + m12x);
            let m012y = 0.5 * (m01y + m12y);
            let m123x = 0.5 * (m12x + m23x);
            let m123y = 0.5 * (m12y + m23y);
            let midx = 0.5 * (m012x + m123x);
            let midy = 0.5 * (m012y + m123y);
            if midx > rx0 && midx < rx1 && midy > ry0 && midy < ry1 {
                return BoxTest::Crosses;
            }
            let nd = depth + 1;
            let right = [midx, midy, m123x, m123y, m23x, m23y, q[6], q[7]];
            if let Some(dw) = cubic_box_sep(&right, rx0, ry0, rx1, ry1, py) {
                wind += dw;
            } else {
                stack[sp] = (right, nd);
                sp += 1;
            }
            let left = [q[0], q[1], m01x, m01y, m012x, m012y, midx, midy];
            if let Some(dw) = cubic_box_sep(&left, rx0, ry0, rx1, ry1, py) {
                wind += dw;
            } else {
                stack[sp] = (left, nd);
                sp += 1;
            }
        }
    }
    let inside = match rule {
        FillRule::NonZero => wind != 0,
        FillRule::EvenOdd => (wind & 1) != 0,
    };
    if inside { BoxTest::Inside } else { BoxTest::Outside }
}

/// Deterministic 8×8 mask for a scalar coverage fallback (`ClipShape::Cov`).
#[inline]
fn cov_to_mask64(v: f32) -> u64 {
    let n = (v * 64.0 + 0.5).clamp(0.0, 64.0) as u32;
    if n == 0 {
        0
    } else if n >= 64 {
        !0u64
    } else {
        (1u64 << n) - 1
    }
}

/// Inline ceil clamped to `0..=max` without calling libm `ceil`.
#[inline(always)]
fn fast_ceil_clamped(v: f64, max: usize) -> usize {
    if !(v > 0.0) {
        return 0;
    }
    if v >= max as f64 {
        return max;
    }
    let i = v as i32;
    (i + (v > i as f64) as i32) as usize
}

/// Inline ceil to `i64` for finite values well inside `i64` range.
#[inline(always)]
fn fast_ceil_i64(v: f64) -> i64 {
    let i = v as i64;
    i + (v > i as f64) as i64
}

/// Inline round-to-nearest to `i64` for finite values well inside `i64` range.
#[inline(always)]
fn fast_round_i64(v: f64) -> i64 {
    if v >= 0.0 { (v + 0.5) as i64 } else { (v - 0.5) as i64 }
}

/// Appends the 1-bit runs of byte `b` (starting at band-relative subpixel `px_sub`) to `out`,
/// coalescing with the previous span when contiguous.
#[inline]
fn push_byte_spans(out: &mut Vec<(i32, i32)>, px_sub: i32, mut b: u8) {
    while b != 0 {
        let a = b.trailing_zeros() as i32;
        let shifted = b >> a;
        let len = (!shifted).trailing_zeros() as i32;
        let lo = px_sub + a;
        let hi = lo + len;
        if let Some(last) = out.last_mut()
            && last.1 == lo
        {
            last.1 = hi;
        } else {
            out.push((lo, hi));
        }
        let clear = (a + len) as u32;
        b = if clear >= 8 { 0 } else { b & !((1u8 << clear) - 1) };
    }
}

/// Parameters describing the active subpixel window for one scan pass.
#[derive(Clone, Copy)]
struct ScanWin {
    gx0f: f64,
    s0_base: usize,
    min_x: i32,
    max_x: i32,
    min_x_f: f64,
    max_x_f: f64,
    ay0f: f64,
    ay1f: f64,
    n_sub: usize,
}

impl ScanWin {
    #[inline]
    fn from_range(grid: &SpanGrid, s0: usize, s1: usize, min_x: i32, max_x: i32) -> ScanWin {
        let gx0f = grid.rect.x0 as f64;
        let gy0f = grid.rect.y0 as f64;
        ScanWin {
            gx0f,
            s0_base: s0,
            min_x,
            max_x,
            min_x_f: gx0f + min_x as f64 * 0.125,
            max_x_f: gx0f + max_x as f64 * 0.125,
            ay0f: gy0f + s0 as f64 * 0.125,
            ay1f: gy0f + s1 as f64 * 0.125,
            n_sub: s1 - s0,
        }
    }

    #[inline]
    fn of(grid: &SpanGrid) -> ScanWin {
        ScanWin::from_range(grid, grid.s_first, grid.s_last, grid.min_x, grid.max_x)
    }
}

#[inline(always)]
fn is_in<const EVEN_ODD: bool>(w: i32) -> bool {
    if EVEN_ODD { (w & 1) != 0 } else { w != 0 }
}

impl SampleScan {
    #[inline]
    fn reset(&mut self) {
        if self.k_min < self.k_max {
            self.count[self.k_min..self.k_max].fill(0);
            self.k_min = usize::MAX;
            self.k_max = 0;
        }
        self.w_base = 0;
        if self.dirty_w_left > 0 {
            self.w_left[..self.dirty_w_left].fill(0);
            self.dirty_w_left = 0;
        }
        if self.dirty_w_diff > 0 {
            self.w_diff[..self.dirty_w_diff].fill(0);
            self.dirty_w_diff = 0;
        }
        if !self.overflow.is_empty() {
            self.overflow.clear();
        }
        if self.dense_on {
            self.dense = Vec::new();
            self.dense_on = false;
        }
    }

    /// Moves the listed crossings to the grid of sums, which is kept by columns: an edge that crosses
    /// many sub-rows hardly moves sideways, and so it writes next to where it wrote last.
    #[cold]
    fn spill(&mut self, win: ScanWin) {
        if !self.dense_on {
            self.dense_on = true;
            self.dense_w = (win.max_x - win.min_x).max(0) as usize + 1;
            self.dense_n = win.n_sub;
            self.dense = vec![0; self.dense_w * self.dense_n];
        }
        let over = std::mem::take(&mut self.overflow);
        for &(s, val) in &over {
            self.tally(s as usize, val, win.min_x);
        }
        self.overflow = over;
        self.overflow.clear();
    }

    /// Adds a crossing to the grid of sums.
    #[inline(always)]
    fn tally(&mut self, s: usize, val: u32, min_x: i32) {
        let c = ((val >> 1) as i32 - min_x).clamp(0, self.dense_w as i32 - 1) as usize;
        self.dense[c * self.dense_n + s] += 1 - 2 * (val & 1) as i32;
    }

    /// Keeps a crossing of a sub-row that already has its first few.
    #[inline(always)]
    fn more(&mut self, s: usize, val: u32, min_x: i32) {
        if self.dense_on {
            self.tally(s, val, min_x);
        } else {
            self.overflow.push((s as u16, val));
        }
    }

    /// Writes the grid of sums back as lists of crossings: the shortest ones that leave the same
    /// samples inside, at most two for each sample of a sub-row whatever the edges were.
    #[cold]
    fn settle(&mut self, win: ScanWin, even_odd: bool, has_w_left: bool) {
        self.spill(win);
        let n = self.dense_n;
        let level = |x: i32| if even_odd { x & 1 } else { x.signum() };
        let (mut sum, mut at) = ([0i32; MAX_SUB], [0i32; MAX_SUB]);
        for k in 0..n {
            for i in 0..(self.count[k] as usize).min(4) {
                self.tally(k, self.inline_x[k][i], win.min_x);
            }
            self.count[k] = 0;
            sum[k] = if has_w_left { self.w_left[k] } else { self.w_base };
            at[k] = level(sum[k]);
            if has_w_left {
                self.w_left[k] = at[k];
            }
        }
        if !has_w_left {
            self.w_base = level(self.w_base);
        }
        let dense = std::mem::take(&mut self.dense);
        for (c, col) in dense.chunks_exact(n.max(1)).enumerate() {
            for (k, &d) in col.iter().enumerate() {
                if d == 0 {
                    continue;
                }
                sum[k] = sum[k].wrapping_add(d);
                let to = level(sum[k]);
                while at[k] != to {
                    let down = to < at[k];
                    at[k] += if down { -1 } else { 1 };
                    let val = (((c as i32 + win.min_x) as u32) << 1) | down as u32;
                    let i = self.count[k] as usize;
                    if i < 4 {
                        self.inline_x[k][i] = val;
                    } else {
                        self.overflow.push((k as u16, val));
                    }
                    self.count[k] += 1;
                }
            }
        }
        self.k_min = (0..n).find(|&k| self.count[k] > 0).unwrap_or(usize::MAX);
        self.k_max = (0..n).rfind(|&k| self.count[k] > 0).map_or(0, |k| k + 1);
        self.dense_on = false;
    }

    #[inline(always)]
    fn add_left_range(&mut self, s0: usize, s1: usize, dir: i32, n_sub: usize) {
        if s0 == 0 && s1 == n_sub {
            self.w_base += dir;
        } else if s0 < s1 {
            self.w_diff[s0] += dir;
            self.w_diff[s1] -= dir;
            self.dirty_w_diff = self.dirty_w_diff.max(n_sub + 1);
        }
    }

    #[inline]
    fn emit_line(&mut self, p: [f64; 2], q: [f64; 2], win: ScanWin) {
        if p[1] == q[1] {
            return;
        }
        let (a, b, dir) = if p[1] < q[1] { (p, q, 1i32) } else { (q, p, -1i32) };
        if b[1] <= win.ay0f || a[1] >= win.ay1f {
            return;
        }
        let (lo_x, hi_x) = if a[0] < b[0] { (a[0], b[0]) } else { (b[0], a[0]) };
        if lo_x >= win.max_x_f {
            return;
        }
        let s0 = fast_ceil_clamped((a[1] - win.ay0f) * 8.0 - 0.5, win.n_sub);
        let s1 = fast_ceil_clamped((b[1] - win.ay0f) * 8.0 - 0.5, win.n_sub);
        if s0 >= s1 {
            return;
        }
        if hi_x <= win.min_x_f {
            self.add_left_range(s0, s1, dir, win.n_sub);
            return;
        }
        let slope = (b[0] - a[0]) / (b[1] - a[1]);
        if !slope.is_finite() {
            return;
        }
        let dx_step = slope * 0.125;
        let y_first = win.ay0f + (s0 as f64 + 0.5) * 0.125;
        let x_first = a[0] + (y_first - a[1]) * slope;
        let x_last = x_first + (s1 - 1 - s0) as f64 * dx_step;
        let (c_lo, c_hi) = if x_first < x_last { (x_first, x_last) } else { (x_last, x_first) };
        if c_lo >= win.max_x_f {
            return;
        }
        if c_hi <= win.min_x_f {
            self.add_left_range(s0, s1, dir, win.n_sub);
            return;
        }
        let dir_bit = (dir < 0) as u32;
        let (mut s_lo, mut s_hi) = (s0, s1);
        let inside_all = c_lo > win.min_x_f + 0.25 && c_hi < win.max_x_f - 0.25;
        if !inside_all && s1 - s0 > 8 && dx_step.abs() > 1e-9 {
            // Analytically clip out all-left and all-right monotonic tails in O(1) with a 2-subrow safety margin.
            if dx_step > 0.0 {
                if x_first <= win.min_x_f {
                    let k = ((win.min_x_f - x_first) / dx_step).floor() as isize - 1;
                    if k > 0 {
                        let sp = (s0 + k as usize).min(s1);
                        self.add_left_range(s0, sp, dir, win.n_sub);
                        s_lo = sp;
                    }
                }
                if x_last >= win.max_x_f {
                    let k = ((win.max_x_f - x_first) / dx_step).ceil() as isize + 1;
                    let sp = if k <= 0 { s0 } else { (s0 + k as usize).min(s1) };
                    s_hi = s_hi.min(sp);
                }
            } else {
                if x_first >= win.max_x_f {
                    let k = ((win.max_x_f - x_first) / dx_step).floor() as isize - 1;
                    if k > 0 {
                        let sp = (s0 + k as usize).min(s1);
                        s_lo = sp;
                    }
                }
                if x_last <= win.min_x_f {
                    let k = ((win.min_x_f - x_first) / dx_step).ceil() as isize + 1;
                    let sp = if k <= 0 { s0 } else { (s0 + k as usize).min(s1) };
                    if sp < s1 {
                        self.add_left_range(sp, s1, dir, win.n_sub);
                    }
                    s_hi = s_hi.min(sp);
                }
            }
            if s_lo >= s_hi {
                return;
            }
        }
        let x_start = if s_lo == s0 { x_first } else { x_first + (s_lo - s0) as f64 * dx_step };
        let x0_sub = (x_start - win.gx0f) * 8.0 - 0.5;
        if x0_sub.abs() < 1e9 && slope.abs() < 1e7 {
            const FP_BITS: u32 = 24;
            const FP_ONE: i64 = 1i64 << FP_BITS;
            const FP: f64 = FP_ONE as f64;
            let mut xq = fast_ceil_i64(x0_sub * FP) + (FP_ONE - 1);
            let dxq = fast_round_i64(slope * FP);
            if inside_all {
                self.k_min = self.k_min.min(s_lo);
                self.k_max = self.k_max.max(s_hi);
                for s in s_lo..s_hi {
                    let sx = (xq >> FP_BITS) as u32;
                    xq += dxq;
                    let val = (sx << 1) | dir_bit;
                    let c = self.count[s] as usize;
                    if c < 4 {
                        self.inline_x[s][c] = val;
                    } else {
                        self.more(s, val, win.min_x);
                    }
                    self.count[s] = (c + 1) as u32;
                }
            } else {
                let mut touched_left = false;
                let (mut cl0, mut cl1) = (usize::MAX, 0usize);
                for s in s_lo..s_hi {
                    let sx = (xq >> FP_BITS) as i32;
                    xq += dxq;
                    if sx <= win.min_x {
                        self.w_left[s] += dir;
                        touched_left = true;
                    } else if sx < win.max_x {
                        if cl0 == usize::MAX { cl0 = s; }
                        cl1 = s + 1;
                        let val = ((sx as u32) << 1) | dir_bit;
                        let c = self.count[s] as usize;
                        if c < 4 {
                            self.inline_x[s][c] = val;
                        } else {
                            self.more(s, val, win.min_x);
                        }
                        self.count[s] = (c + 1) as u32;
                    }
                }
                if touched_left {
                    self.dirty_w_left = self.dirty_w_left.max(win.n_sub);
                }
                if cl0 < cl1 {
                    self.k_min = self.k_min.min(cl0);
                    self.k_max = self.k_max.max(cl1);
                }
            }
        } else {
            let mut touched_left = false;
            let (mut cl0, mut cl1) = (usize::MAX, 0usize);
            let mut xf = x0_sub;
            for s in s_lo..s_hi {
                let sxf = xf.ceil();
                xf += slope;
                if sxf <= win.min_x as f64 {
                    self.w_left[s] += dir;
                    touched_left = true;
                } else if sxf < win.max_x as f64 {
                    if cl0 == usize::MAX { cl0 = s; }
                    cl1 = s + 1;
                    let sx = sxf as i32;
                    let val = ((sx as u32) << 1) | dir_bit;
                    let c = self.count[s] as usize;
                    if c < 4 {
                        self.inline_x[s][c] = val;
                    } else {
                        self.more(s, val, win.min_x);
                    }
                    self.count[s] = (c + 1) as u32;
                }
            }
            if touched_left {
                self.dirty_w_left = self.dirty_w_left.max(win.n_sub);
            }
            if cl0 < cl1 {
                self.k_min = self.k_min.min(cl0);
                self.k_max = self.k_max.max(cl1);
            }
        }
        if self.overflow.len() >= SPILL {
            self.spill(win);
        }
    }

    /// Emits a left-of-box curve using homotopy invariance (endpoints only).
    #[inline]
    fn emit_left_endpoints(&mut self, y0: f64, y1: f64, win: ScanWin) {
        if y0 == y1 {
            return;
        }
        let (lo, hi, dir) = if y0 < y1 { (y0, y1, 1i32) } else { (y1, y0, -1i32) };
        if hi <= win.ay0f || lo >= win.ay1f {
            return;
        }
        let s0 = fast_ceil_clamped((lo - win.ay0f) * 8.0 - 0.5, win.n_sub);
        let s1 = fast_ceil_clamped((hi - win.ay0f) * 8.0 - 0.5, win.n_sub);
        if s0 < s1 {
            self.add_left_range(s0, s1, dir, win.n_sub);
        }
    }

    #[inline]
    fn emit_cubic(&mut self, c: [f64; 8], win: ScanWin) {
        let lo_y = c[1].min(c[3]).min(c[5]).min(c[7]);
        let hi_y = c[1].max(c[3]).max(c[5]).max(c[7]);
        if hi_y <= win.ay0f || lo_y >= win.ay1f {
            return;
        }
        let lo_x = c[0].min(c[2]).min(c[4]).min(c[6]);
        if lo_x >= win.max_x_f {
            return;
        }
        let hi_x = c[0].max(c[2]).max(c[4]).max(c[6]);
        if hi_x <= win.min_x_f {
            self.emit_left_endpoints(c[1], c[7], win);
            return;
        }
        let mut stack = [([0.0f64; 8], 0u8); 16];
        let mut sp = 1usize;
        stack[0] = (c, 0);
        while sp > 0 {
            sp -= 1;
            let (q, depth) = stack[sp];
            let u1x = 3.0 * q[2] - 2.0 * q[0] - q[6];
            let u1y = 3.0 * q[3] - 2.0 * q[1] - q[7];
            let u2x = 3.0 * q[4] - q[0] - 2.0 * q[6];
            let u2y = 3.0 * q[5] - q[1] - 2.0 * q[7];
            if depth >= MAX_CUBIC_DEPTH || ((u1x * u1x + u1y * u1y).max(u2x * u2x + u2y * u2y) <= FLAT_LIMIT_SQ) {
                self.emit_line([q[0], q[1]], [q[6], q[7]], win);
                continue;
            }
            // Once the sub-cubic fits near the band, use Wang's formula + Horner evaluation directly
            // when <= 8 chords suffice at 0.012 px accuracy (avoids deeper splits and bbox checks).
            let q_lo_y = q[1].min(q[3]).min(q[5]).min(q[7]);
            let q_hi_y = q[1].max(q[3]).max(q[5]).max(q[7]);
            if q_lo_y >= win.ay0f - 8.0 && q_hi_y <= win.ay1f + 8.0 {
                let d1x = q[0] - 2.0 * q[2] + q[4];
                let d1y = q[1] - 2.0 * q[3] + q[5];
                let d2x = q[2] - 2.0 * q[4] + q[6];
                let d2y = q[3] - 2.0 * q[5] + q[7];
                let m2 = (d1x * d1x + d1y * d1y).max(d2x * d2x + d2y * d2y);
                if m2 <= 1.0485 {
                    let n = (62.5 * m2.sqrt()).sqrt().ceil().max(1.0) as usize;
                    let step = 1.0 / n as f64;
                    let ax = -q[0] + 3.0 * q[2] - 3.0 * q[4] + q[6];
                    let bx = 3.0 * (q[0] - 2.0 * q[2] + q[4]);
                    let cx = 3.0 * (q[2] - q[0]);
                    let dx = q[0];
                    let ay = -q[1] + 3.0 * q[3] - 3.0 * q[5] + q[7];
                    let by = 3.0 * (q[1] - 2.0 * q[3] + q[5]);
                    let cy = 3.0 * (q[3] - q[1]);
                    let dy = q[1];
                    let mut prev = [dx, dy];
                    for k in 1..n {
                        let t = k as f64 * step;
                        let cur = [((ax * t + bx) * t + cx) * t + dx, ((ay * t + by) * t + cy) * t + dy];
                        self.emit_line(prev, cur, win);
                        prev = cur;
                    }
                    self.emit_line(prev, [q[6], q[7]], win);
                    continue;
                }
            }
            // De Casteljau split at t = 0.5, discarding halves outside the window immediately.
            let m01x = 0.5 * (q[0] + q[2]);
            let m01y = 0.5 * (q[1] + q[3]);
            let m12x = 0.5 * (q[2] + q[4]);
            let m12y = 0.5 * (q[3] + q[5]);
            let m23x = 0.5 * (q[4] + q[6]);
            let m23y = 0.5 * (q[5] + q[7]);
            let m012x = 0.5 * (m01x + m12x);
            let m012y = 0.5 * (m01y + m12y);
            let m123x = 0.5 * (m12x + m23x);
            let m123y = 0.5 * (m12y + m23y);
            let midx = 0.5 * (m012x + m123x);
            let midy = 0.5 * (m012y + m123y);
            let nd = depth + 1;
            let r_lo_y = midy.min(m123y).min(m23y).min(q[7]);
            let r_hi_y = midy.max(m123y).max(m23y).max(q[7]);
            if r_hi_y > win.ay0f && r_lo_y < win.ay1f {
                let r_lo_x = midx.min(m123x).min(m23x).min(q[6]);
                if r_lo_x < win.max_x_f {
                    let r_hi_x = midx.max(m123x).max(m23x).max(q[6]);
                    if r_hi_x <= win.min_x_f {
                        self.emit_left_endpoints(midy, q[7], win);
                    } else {
                        stack[sp] = ([midx, midy, m123x, m123y, m23x, m23y, q[6], q[7]], nd);
                        sp += 1;
                    }
                }
            }
            let l_lo_y = q[1].min(m01y).min(m012y).min(midy);
            let l_hi_y = q[1].max(m01y).max(m012y).max(midy);
            if l_hi_y > win.ay0f && l_lo_y < win.ay1f {
                let l_lo_x = q[0].min(m01x).min(m012x).min(midx);
                if l_lo_x < win.max_x_f {
                    let l_hi_x = q[0].max(m01x).max(m012x).max(midx);
                    if l_hi_x <= win.min_x_f {
                        self.emit_left_endpoints(q[1], midy, win);
                    } else {
                        stack[sp] = ([q[0], q[1], m01x, m01y, m012x, m012y, midx, midy], nd);
                        sp += 1;
                    }
                }
            }
        }
    }

    /// Scans a device-space path into the sub-row buffers.
    fn scan_path(&mut self, verbs: &[Verb], pts: &[Point], win: ScanWin) {
        let mut i = 0;
        let mut start = Point::new(0.0, 0.0);
        let mut cur = start;
        let mut has_cur = false;
        for v in verbs {
            match v {
                Verb::Move => {
                    if has_cur && cur != start {
                        self.emit_line([cur.x, cur.y], [start.x, start.y], win);
                    }
                    let p = pts[i];
                    i += 1;
                    start = p;
                    cur = p;
                    has_cur = true;
                }
                Verb::Line => {
                    let p = pts[i];
                    i += 1;
                    if has_cur {
                        self.emit_line([cur.x, cur.y], [p.x, p.y], win);
                        cur = p;
                    } else {
                        start = p;
                        cur = p;
                        has_cur = true;
                    }
                }
                Verb::Quad => {
                    let (a, b) = (pts[i], pts[i + 1]);
                    i += 2;
                    if !has_cur {
                        start = a;
                        cur = a;
                        has_cur = true;
                    }
                    let c1x = (cur.x + 2.0 * a.x) * (1.0 / 3.0);
                    let c1y = (cur.y + 2.0 * a.y) * (1.0 / 3.0);
                    let c2x = (b.x + 2.0 * a.x) * (1.0 / 3.0);
                    let c2y = (b.y + 2.0 * a.y) * (1.0 / 3.0);
                    self.emit_cubic([cur.x, cur.y, c1x, c1y, c2x, c2y, b.x, b.y], win);
                    cur = b;
                }
                Verb::Cubic => {
                    let (a, b, c) = (pts[i], pts[i + 1], pts[i + 2]);
                    i += 3;
                    if !has_cur {
                        start = a;
                        cur = a;
                        has_cur = true;
                    }
                    if (a == cur && (b == c || b == cur)) || (a == c && b == c) {
                        self.emit_line([cur.x, cur.y], [c.x, c.y], win);
                    } else {
                        self.emit_cubic([cur.x, cur.y, a.x, a.y, b.x, b.y, c.x, c.y], win);
                    }
                    cur = c;
                }
                Verb::Close => {
                    if has_cur && cur != start {
                        self.emit_line([cur.x, cur.y], [start.x, start.y], win);
                    }
                    cur = start;
                }
            }
        }
        if has_cur && cur != start {
            self.emit_line([cur.x, cur.y], [start.x, start.y], win);
        }
    }

    /// Applies the scanned sub-row crossings onto `grid`'s quarters selected by `cross_mask`.
    #[inline]
    fn apply_to_spans<F: FnMut(usize, i32, i32)>(&mut self, grid: &mut SpanGrid, win: ScanWin, cross_mask: u8, rule: FillRule, on_dead: F) {
        let has_w_left = if self.dirty_w_diff > 0 {
            let mut run = self.w_base;
            for k in 0..win.n_sub {
                run += self.w_diff[k];
                self.w_left[k] += run;
            }
            self.dirty_w_left = self.dirty_w_left.max(win.n_sub);
            true
        } else if self.dirty_w_left > 0 {
            if self.w_base != 0 {
                for w in &mut self.w_left[..win.n_sub] {
                    *w += self.w_base;
                }
            }
            true
        } else {
            false
        };
        if self.dense_on {
            self.settle(win, rule == FillRule::EvenOdd, has_w_left);
        }

        match (rule == FillRule::EvenOdd, has_w_left) {
            (false, false) => self.apply_to_spans_inner::<false, false, F>(grid, win, cross_mask, on_dead),
            (false, true) => self.apply_to_spans_inner::<false, true, F>(grid, win, cross_mask, on_dead),
            (true, false) => self.apply_to_spans_inner::<true, false, F>(grid, win, cross_mask, on_dead),
            (true, true) => self.apply_to_spans_inner::<true, true, F>(grid, win, cross_mask, on_dead),
        }
    }

    #[inline(always)]
    fn apply_to_spans_inner<const EVEN_ODD: bool, const HAS_W_LEFT: bool, F: FnMut(usize, i32, i32)>(
        &mut self,
        grid: &mut SpanGrid,
        win: ScanWin,
        cross_mask: u8,
        mut on_dead: F,
    ) {
        let s0_base = win.s0_base;
        let n_sub = win.n_sub;
        let min_x = win.min_x;
        let max_x = win.max_x;
        let w_base = self.w_base;
        let base_in = is_in::<EVEN_ODD>(w_base);
        let any_cross = self.k_min < self.k_max;

        if !any_cross {
            if !HAS_W_LEFT {
                if !base_in {
                    grid.kill_quarters(cross_mask, on_dead);
                }
                return;
            }
            let first = is_in::<EVEN_ODD>(self.w_left[0]);
            if self.w_left[1..n_sub].iter().all(|&w| is_in::<EVEN_ODD>(w) == first) {
                if !first {
                    grid.kill_quarters(cross_mask, on_dead);
                }
                return;
            }
        }

        if !self.overflow.is_empty() {
            self.ovf_starts.clear();
            self.ovf_starts.resize(n_sub + 1, 0);
            for &(s, _) in &self.overflow {
                self.ovf_starts[s as usize + 1] += 1;
            }
            let mut sum = 0u32;
            for v in &mut self.ovf_starts {
                sum += *v;
                *v = sum;
            }
            self.ovf_sorted.resize(self.overflow.len(), 0);
            let mut cursor = self.ovf_starts.clone();
            for &(s, val) in &self.overflow {
                let p = cursor[s as usize] as usize;
                self.ovf_sorted[p] = val;
                cursor[s as usize] = (p + 1) as u32;
            }
        }

        let mut dirty_q = 0u8;
        let mut rbuf = [(0, 0); 2];

        for q in 0..grid.n_q {
            if (cross_mask & (1u8 << q)) == 0 {
                continue;
            }
            let qs0 = grid.q_s0[q];
            let qs1 = grid.q_s1[q];
            if qs0 >= qs1 {
                continue;
            }
            let qmin = grid.q_min_x[q];
            let qmax = grid.q_max_x[q];
            let mut q_dirty = false;

            let (loop_s0, loop_s1) = if !HAS_W_LEFT && base_in && any_cross {
                // Sub-rows outside k_min..k_max have cnt == 0 and constant inside winding: skip in O(1).
                (qs0.max(s0_base + self.k_min), qs1.min(s0_base + self.k_max))
            } else {
                (qs0, qs1)
            };

            for s in loop_s0..loop_s1 {
                let k = s - s0_base;
                let cnt = self.count[k] as usize;
                let w0 = if HAS_W_LEFT { self.w_left[k] } else { w_base };

                if cnt == 0 {
                    if !is_in::<EVEN_ODD>(w0) && grid.len[s] != 0 {
                        let (lo, hi) = grid.row_minmax(s);
                        grid.kill_row(s, &mut on_dead);
                        if lo == qmin || hi == qmax || s == qs0 || s + 1 == qs1 {
                            q_dirty = true;
                        }
                    }
                    continue;
                }

                let gl = grid.len[s];
                if gl == 0 {
                    continue;
                }
                let r = s >> 3;

                if cnt == 1 && gl == 1 {
                    let a = self.inline_x[k][0];
                    let sx = (a >> 1) as i32;
                    let in0 = is_in::<EVEN_ODD>(w0);
                    let in1 = is_in::<EVEN_ODD>(w0 + 1 - 2 * (a & 1) as i32);
                    let (lo, hi) = grid.span0[s];
                    match (in0, in1) {
                        (true, true) => {}
                        (false, false) => {
                            on_dead(r, lo, hi);
                            grid.len[s] = 0;
                            if lo == qmin || hi == qmax || s == qs0 || s + 1 == qs1 {
                                q_dirty = true;
                            }
                        }
                        (false, true) => {
                            if sx > lo {
                                if sx >= hi {
                                    on_dead(r, lo, hi);
                                    grid.len[s] = 0;
                                    if lo == qmin || hi == qmax || s == qs0 || s + 1 == qs1 {
                                        q_dirty = true;
                                    }
                                } else {
                                    on_dead(r, lo, sx);
                                    grid.span0[s].0 = sx;
                                    if lo == qmin {
                                        q_dirty = true;
                                    }
                                }
                            }
                        }
                        (true, false) => {
                            if sx < hi {
                                if sx <= lo {
                                    on_dead(r, lo, hi);
                                    grid.len[s] = 0;
                                    if lo == qmin || hi == qmax || s == qs0 || s + 1 == qs1 {
                                        q_dirty = true;
                                    }
                                } else {
                                    on_dead(r, sx, hi);
                                    grid.span0[s].1 = sx;
                                    if hi == qmax {
                                        q_dirty = true;
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }

                // Hot convex path: 1 live interval intersected with 2 opposite-direction crossings and w0 == 0.
                if !HAS_W_LEFT && !base_in && cnt == 2 && gl == 1 {
                    let pair = self.inline_x[k];
                    let (a, b) = if pair[0] <= pair[1] { (pair[0], pair[1]) } else { (pair[1], pair[0]) };
                    if ((a ^ b) & 1) != 0 {
                        let sx0 = (a >> 1) as i32;
                        let sx1 = (b >> 1) as i32;
                        let (lo, hi) = grid.span0[s];
                        if sx0 > lo || sx1 < hi {
                            // Both crossings may fall between the same two samples: nothing is left.
                            if sx0 >= hi || sx1 <= lo || sx0 == sx1 {
                                on_dead(r, lo, hi);
                                grid.len[s] = 0;
                                if lo == qmin || hi == qmax || s == qs0 || s + 1 == qs1 {
                                    q_dirty = true;
                                }
                            } else {
                                let nlo = if sx0 > lo {
                                    on_dead(r, lo, sx0);
                                    if lo == qmin { q_dirty = true; }
                                    sx0
                                } else {
                                    lo
                                };
                                let nhi = if sx1 < hi {
                                    on_dead(r, sx1, hi);
                                    if hi == qmax { q_dirty = true; }
                                    sx1
                                } else {
                                    hi
                                };
                                grid.span0[s] = (nlo, nhi);
                            }
                        }
                        continue;
                    }
                }

                // General path: build sorted inside-intervals `keep_spans` from all crossings on sub-row `k`.
                self.keep_spans.clear();
                let mut w = w0;
                let mut was_in = is_in::<EVEN_ODD>(w);
                let mut cur = min_x;
                if cnt <= 4 {
                    let arr = &mut self.inline_x[k][..cnt];
                    if cnt == 2 {
                        if arr[0] > arr[1] {
                            arr.swap(0, 1);
                        }
                    } else if cnt > 2 {
                        for i in 1..cnt {
                            let key = arr[i];
                            let mut j = i;
                            while j > 0 && arr[j - 1] > key {
                                arr[j] = arr[j - 1];
                                j -= 1;
                            }
                            arr[j] = key;
                        }
                    }
                    for &val in arr.iter() {
                        let sx = (val >> 1) as i32;
                        w += 1 - 2 * (val & 1) as i32;
                        let now_in = is_in::<EVEN_ODD>(w);
                        if now_in != was_in {
                            if was_in {
                                if sx > cur {
                                    if let Some(last) = self.keep_spans.last_mut()
                                        && last.1 == cur
                                    {
                                        last.1 = sx;
                                    } else {
                                        self.keep_spans.push((cur, sx));
                                    }
                                }
                            } else {
                                cur = sx;
                            }
                            was_in = now_in;
                        }
                    }
                } else {
                    self.row_cross.clear();
                    self.row_cross.extend_from_slice(&self.inline_x[k]);
                    let (a, b) = (self.ovf_starts[k] as usize, self.ovf_starts[k + 1] as usize);
                    self.row_cross.extend_from_slice(&self.ovf_sorted[a..b]);
                    self.row_cross.sort_unstable();
                    for &val in &self.row_cross {
                        let sx = (val >> 1) as i32;
                        w += 1 - 2 * (val & 1) as i32;
                        let now_in = is_in::<EVEN_ODD>(w);
                        if now_in != was_in {
                            if was_in {
                                if sx > cur {
                                    if let Some(last) = self.keep_spans.last_mut()
                                        && last.1 == cur
                                    {
                                        last.1 = sx;
                                    } else {
                                        self.keep_spans.push((cur, sx));
                                    }
                                }
                            } else {
                                cur = sx;
                            }
                            was_in = now_in;
                        }
                    }
                }
                if was_in && max_x > cur {
                    if let Some(last) = self.keep_spans.last_mut()
                        && last.1 == cur
                    {
                        last.1 = max_x;
                    } else {
                        self.keep_spans.push((cur, max_x));
                    }
                }

                if self.keep_spans.len() == 1 && gl == 1 {
                    let (sx0, sx1) = self.keep_spans[0];
                    let (lo, hi) = grid.span0[s];
                    if sx0 > lo || sx1 < hi {
                        if sx0 >= hi || sx1 <= lo {
                            on_dead(r, lo, hi);
                            grid.len[s] = 0;
                            if lo == qmin || hi == qmax || s == qs0 || s + 1 == qs1 {
                                q_dirty = true;
                            }
                        } else {
                            let nlo = if sx0 > lo {
                                on_dead(r, lo, sx0);
                                if lo == qmin { q_dirty = true; }
                                sx0
                            } else {
                                lo
                            };
                            let nhi = if sx1 < hi {
                                on_dead(r, sx1, hi);
                                if hi == qmax { q_dirty = true; }
                                sx1
                            } else {
                                hi
                            };
                            grid.span0[s] = (nlo, nhi);
                        }
                    }
                    continue;
                }

                let (old_lo, old_hi) = grid.row_minmax(s);
                let row_dead = intersect_span_lists(grid.row_spans_into(s, &mut rbuf), &self.keep_spans, r, &mut self.tmp_spans, &mut on_dead);
                if row_dead {
                    grid.set_row_spans(s, &self.tmp_spans);
                    if self.tmp_spans.is_empty() {
                        if old_lo == qmin || old_hi == qmax || s == qs0 || s + 1 == qs1 {
                            q_dirty = true;
                        }
                    } else {
                        let new_lo = self.tmp_spans[0].0;
                        let new_hi = self.tmp_spans[self.tmp_spans.len() - 1].1;
                        if (new_lo != old_lo && old_lo == qmin) || (new_hi != old_hi && old_hi == qmax) {
                            q_dirty = true;
                        }
                    }
                }
            }

            if q_dirty {
                dirty_q |= 1u8 << q;
            }
        }

        if dirty_q != 0 {
            grid.recompute_quarters_mask(dirty_q);
        }
    }
}

/// Intersects `grid` with a device-space axis-aligned rectangle `[x0, y0, x1, y1]`.
pub(crate) fn intersect_dev_rect<F: FnMut(usize, i32, i32)>(grid: &mut SpanGrid, r: [f64; 4], mut on_dead: F) {
    if grid.is_empty() {
        return;
    }
    let (gx0f, gy0f) = (grid.rect.x0 as f64, grid.rect.y0 as f64);
    let sy0 = fast_ceil_clamped((r[1] - gy0f) * 8.0 - 0.5, grid.n_sub);
    let sy1 = fast_ceil_clamped((r[3] - gy0f) * 8.0 - 0.5, grid.n_sub);
    let sx0 = fast_ceil_clamped((r[0] - gx0f) * 8.0 - 0.5, grid.w * 8) as i32;
    let sx1 = fast_ceil_clamped((r[2] - gx0f) * 8.0 - 0.5, grid.w * 8) as i32;
    if sy0 >= sy1 || sx0 >= sx1 || sy0 >= grid.s_last || sy1 <= grid.s_first || sx0 >= grid.max_x || sx1 <= grid.min_x {
        grid.kill_all(on_dead);
        return;
    }
    if sy0 <= grid.s_first && sy1 >= grid.s_last && sx0 <= grid.min_x && sx1 >= grid.max_x {
        return;
    }
    grid.intersect_sub_rect(sy0, sy1, sx0, sx1, &mut on_dead);
}

/// Intersects `grid` with one [`ClipShape`], calling `on_dead(row, x0_sub, x1_sub)` for killed spans.
pub(crate) fn intersect_clip_shape<F: FnMut(usize, i32, i32)>(grid: &mut SpanGrid, shape: &ClipShape, scan: &mut SampleScan, mut on_dead: F) {
    if grid.is_empty() {
        return;
    }
    let b = shape.bbox();
    let sa = grid.sub_active;
    if b[2] <= sa[0] - 1e-5 || b[0] >= sa[2] + 1e-5 || b[3] <= sa[1] - 1e-5 || b[1] >= sa[3] + 1e-5 {
        grid.kill_all(on_dead);
        return;
    }
    match shape {
        ClipShape::Rect(r) => intersect_dev_rect(grid, *r, on_dead),
        ClipShape::Outline { lines, cubics, rule, .. } => {
            let mut cross_mask = !0u8;
            let mut win = ScanWin::of(grid);
            if lines.len() + cubics.len() <= MAX_CONTAIN_SEGS {
                match test_outline_box(lines, cubics, *rule, sa) {
                    BoxTest::Inside => return,
                    BoxTest::Outside => {
                        grid.kill_all(on_dead);
                        return;
                    }
                    BoxTest::Crosses => {}
                }
                if (grid.s_first >> 6) != ((grid.s_last - 1) >> 6) {
                    let mut mask = 0u8;
                    let mut killed_any = false;
                    let (mut sf, mut sl, mut mn, mut mx) = (grid.n_sub, 0usize, i32::MAX, i32::MIN);
                    for q in 0..grid.n_q {
                        if grid.q_s0[q] >= grid.q_s1[q] {
                            continue;
                        }
                        let qsa = grid.q_sub[q];
                        if b[2] <= qsa[0] - 1e-5 || b[0] >= qsa[2] + 1e-5 || b[3] <= qsa[1] - 1e-5 || b[1] >= qsa[3] + 1e-5 {
                            grid.kill_quarter(q, &mut on_dead);
                            killed_any = true;
                            continue;
                        }
                        match test_outline_box(lines, cubics, *rule, qsa) {
                            BoxTest::Inside => {}
                            BoxTest::Outside => {
                                grid.kill_quarter(q, &mut on_dead);
                                killed_any = true;
                            }
                            BoxTest::Crosses => {
                                mask |= 1u8 << q;
                                if sf == grid.n_sub { sf = grid.q_s0[q]; }
                                sl = grid.q_s1[q];
                                if grid.q_min_x[q] < mn { mn = grid.q_min_x[q]; }
                                if grid.q_max_x[q] > mx { mx = grid.q_max_x[q]; }
                            }
                        }
                    }
                    if killed_any {
                        grid.recompute_band_from_quarters();
                    }
                    if mask == 0 {
                        return;
                    }
                    cross_mask = mask;
                    win = ScanWin::from_range(grid, sf, sl, mn, mx);
                }
            }
            scan.reset();
            for &[x0, y0, x1, y1] in lines.iter() {
                scan.emit_line([x0, y0], [x1, y1], win);
            }
            for &c in cubics.iter() {
                scan.emit_cubic(c, win);
            }
            scan.apply_to_spans(grid, win, cross_mask, *rule, on_dead);
        }
        ClipShape::Path { path, frame, rule } => {
            if let Some(f) = frame {
                intersect_dev_rect(grid, *f, &mut on_dead);
                if grid.is_empty() {
                    return;
                }
            }
            let win = ScanWin::of(grid);
            scan.reset();
            scan.scan_path(&path.verbs, &path.pts, win);
            scan.apply_to_spans(grid, win, !0u8, *rule, on_dead);
        }
        ClipShape::Shape(s) => intersect_raster_shape(grid, s, scan, on_dead),
        ClipShape::Bit(bc) => intersect_bitcov(grid, bc, scan, on_dead),
        ClipShape::Cov(cov) => intersect_cov(grid, cov, scan, on_dead),
    }
}

/// Intersects `grid` with a [`Shape`] (from `Cmd::Shape`), calling `on_dead` for killed spans.
pub(crate) fn intersect_raster_shape<F: FnMut(usize, i32, i32)>(grid: &mut SpanGrid, shape: &Shape, scan: &mut SampleScan, on_dead: F) {
    if grid.is_empty() {
        return;
    }
    let sb = shape.bounds();
    let sa = grid.sub_active;
    if sb.x1 as f64 <= sa[0] - 1e-5 || sb.x0 as f64 >= sa[2] + 1e-5 || sb.y1 as f64 <= sa[1] - 1e-5 || sb.y0 as f64 >= sa[3] + 1e-5 {
        grid.kill_all(on_dead);
        return;
    }
    if let Some(r) = shape.as_rect() {
        intersect_dev_rect(grid, r, on_dead);
        return;
    }
    let py0 = grid.rect.y0 + (grid.s_first >> 3) as i32;
    let py1 = grid.rect.y0 + ((grid.s_last + 7) >> 3) as i32;
    let win = ScanWin::of(grid);
    scan.reset();
    if let Some(rule) = shape.each_edge(py0, py1, &mut |p, q| {
        scan.emit_line(p, q, win);
    }) {
        scan.apply_to_spans(grid, win, !0u8, rule, on_dead);
    } else {
        let mut ws = Scratch::default();
        let cov = shape.rows(&mut ws, py0, py1);
        intersect_cov(grid, &cov, scan, on_dead);
    }
}

fn intersect_bitcov<F: FnMut(usize, i32, i32)>(grid: &mut SpanGrid, bc: &BitCov, scan: &mut SampleScan, mut on_dead: F) {
    let (gx0, gy0, w8) = (grid.rect.x0, grid.rect.y0, (grid.w as i32) * 8);
    let r0 = grid.s_first >> 3;
    let r1 = (grid.s_last + 7) >> 3;
    let mut rbuf = [(0, 0); 2];
    for r in r0..r1 {
        let y = gy0 + r as i32;
        let runs = bc.row(y);
        let s_base = r * 8;
        for v in 0..8usize {
            let s = s_base + v;
            if grid.len[s] == 0 {
                continue;
            }
            if runs.is_empty() {
                grid.kill_row(s, &mut on_dead);
                continue;
            }
            scan.keep_spans.clear();
            let shift = v * 8;
            for run in runs {
                let x0 = (run.x0 - gx0).max(0);
                let x1 = (run.x1 - gx0).min(grid.w as i32);
                if x0 >= x1 {
                    continue;
                }
                if run.off == BIT_SOLID {
                    let lo = x0 * 8;
                    let hi = (x1 * 8).min(w8);
                    if let Some(last) = scan.keep_spans.last_mut()
                        && last.1 == lo
                    {
                        last.1 = hi;
                    } else {
                        scan.keep_spans.push((lo, hi));
                    }
                } else {
                    let moff = run.off as usize + (gx0 + x0 - run.x0) as usize;
                    for (k, px) in (x0..x1).enumerate() {
                        let byte = ((bc.masks[moff + k] >> shift) & 0xFF) as u8;
                        if byte != 0 {
                            push_byte_spans(&mut scan.keep_spans, px * 8, byte);
                        }
                    }
                }
            }
            let dead = intersect_span_lists(grid.row_spans_into(s, &mut rbuf), &scan.keep_spans, r, &mut scan.tmp_spans, &mut on_dead);
            if dead {
                grid.set_row_spans(s, &scan.tmp_spans);
            }
        }
    }
    grid.recompute_bounds();
}

fn intersect_cov<F: FnMut(usize, i32, i32)>(grid: &mut SpanGrid, cov: &Cov, scan: &mut SampleScan, mut on_dead: F) {
    let (gx0, gy0, w8) = (grid.rect.x0, grid.rect.y0, (grid.w as i32) * 8);
    let r0 = grid.s_first >> 3;
    let r1 = (grid.s_last + 7) >> 3;
    let mut rbuf = [(0, 0); 2];
    for r in r0..r1 {
        let y = gy0 + r as i32;
        let runs = cov.row(y);
        let s_base = r * 8;
        for v in 0..8usize {
            let s = s_base + v;
            if grid.len[s] == 0 {
                continue;
            }
            if runs.is_empty() {
                grid.kill_row(s, &mut on_dead);
                continue;
            }
            scan.keep_spans.clear();
            let shift = v * 8;
            for run in runs {
                let x0 = (run.x0 - gx0).max(0);
                let x1 = (run.x1 - gx0).min(grid.w as i32);
                if x0 >= x1 {
                    continue;
                }
                match cov.span(run) {
                    Span::Solid => {
                        let lo = x0 * 8;
                        let hi = (x1 * 8).min(w8);
                        if let Some(last) = scan.keep_spans.last_mut()
                            && last.1 == lo
                        {
                            last.1 = hi;
                        } else {
                            scan.keep_spans.push((lo, hi));
                        }
                    }
                    Span::Aa(vals) => {
                        let base = (gx0 + x0 - run.x0) as usize;
                        for (k, px) in (x0..x1).enumerate() {
                            let m = cov_to_mask64(vals[base + k]);
                            let byte = ((m >> shift) & 0xFF) as u8;
                            if byte != 0 {
                                push_byte_spans(&mut scan.keep_spans, px * 8, byte);
                            }
                        }
                    }
                }
            }
            let dead = intersect_span_lists(grid.row_spans_into(s, &mut rbuf), &scan.keep_spans, r, &mut scan.tmp_spans, &mut on_dead);
            if dead {
                grid.set_row_spans(s, &scan.tmp_spans);
            }
        }
    }
    grid.recompute_bounds();
}

/// Intersects `grid` with `node` and all its ancestors, walking leaf-to-root so inner shapes
/// narrow `sub_active` first and outer ancestors that contain it are skipped in O(segments).
pub(crate) fn intersect_chain_leaf_to_root<F: FnMut(usize, i32, i32)>(grid: &mut SpanGrid, node: &ClipNode, scan: &mut SampleScan, mut on_dead: F) {
    let mut cur: Option<&ClipNode> = Some(node);
    while let Some(n) = cur {
        if grid.is_empty() {
            break;
        }
        grid.kill_outside_rect(n.rect, &mut on_dead);
        if grid.is_empty() {
            break;
        }
        intersect_clip_shape(grid, &n.shape, scan, &mut on_dead);
        cur = n.parent.as_deref();
    }
}

/// Leaves in `grid` the samples of `rect`, a canvas of no more than [`SCAN_ROWS`] rows, that are
/// inside `lim`, in `within` and in the clip `clip`. Those of a long chain go on from what `marks`
/// keeps of its ancestors over `rect`: paint that begins anew at every level of the chain would
/// otherwise go through all of it each time.
pub(crate) fn clip_samples(clip: &Clip, lim: IRect, within: Option<&SpanGrid>, rect: IRect, grid: &mut SpanGrid, marks: &mut Marks, scan: &mut SampleScan) {
    match clip.mask.as_ref() {
        Some(node) if node.depth >= MARK_DEPTH => {
            marks.resolve(node, rect, grid, scan);
            grid.kill_outside_rect(lim, |_, _, _| {});
            if let Some(w) = within {
                grid.keep_common(w, &mut scan.tmp_spans, |_, _, _| {});
            }
        }
        node => {
            match within {
                Some(w) => grid.copy_from_masked(w, lim, &mut scan.tmp_spans),
                None => {
                    grid.fill_rect(rect);
                    grid.kill_outside_rect(lim, |_, _, _| {});
                }
            }
            if let Some(node) = node
                && !grid.is_empty()
            {
                intersect_chain_leaf_to_root(grid, node, scan, |_, _, _| {});
            }
        }
    }
}

/// Maximum depth gap checked when testing if one clip node is a descendant of another.
pub(crate) const MAX_CHAIN_GAP: u32 = 64;

/// Returns true when `next` is `prev` or a descendant of `prev` within [`MAX_CHAIN_GAP`] steps.
#[inline]
pub(crate) fn is_descendant(prev: Option<&Arc<ClipNode>>, next: Option<&Arc<ClipNode>>) -> bool {
    let Some(p) = prev else { return true };
    let Some(mut cur) = next else { return false };
    if cur.depth < p.depth || cur.depth - p.depth > MAX_CHAIN_GAP {
        return false;
    }
    let mut steps = cur.depth - p.depth;
    while steps > 0 {
        let Some(par) = cur.parent.as_ref() else { return false };
        cur = par;
        steps -= 1;
    }
    Arc::ptr_eq(p, cur)
}

/// Collects the nodes strictly after `prev` up to `next` in parent-to-child order.
pub(crate) fn collect_step_nodes<'a>(prev: Option<&Arc<ClipNode>>, next: Option<&'a Arc<ClipNode>>, out: &mut Vec<&'a ClipNode>) {
    out.clear();
    let Some(mut cur) = next else { return };
    loop {
        if let Some(p) = prev
            && Arc::ptr_eq(p, cur)
        {
            break;
        }
        out.push(cur);
        let Some(par) = cur.parent.as_ref() else { break };
        cur = par;
    }
    out.reverse();
}

/// The samples that clips met before leave of a strip of rows, for the chains that go on from them:
/// paint at every level of a deep chain would otherwise cost the square of its depth.
#[derive(Default)]
pub(crate) struct Marks {
    strips: Vec<(IRect, Vec<Mark>)>,
    /// Spans beyond two to a row in all of them.
    spilled: usize,
    clock: u64,
}

struct Mark {
    node: Arc<ClipNode>,
    used: u64,
    spilled: usize,
    grid: SpanGrid,
}

impl Marks {
    pub(crate) fn clear(&mut self) {
        self.strips.clear();
        self.spilled = 0;
    }

    /// Leaves in `grid` the samples of `strip` inside `node` and all its ancestors.
    fn resolve(&mut self, node: &Arc<ClipNode>, strip: IRect, grid: &mut SpanGrid, scan: &mut SampleScan) {
        if self.spilled > MAX_MARK_SPANS {
            self.clear();
        }
        self.clock += 1;
        let at = match self.strips.iter().position(|s| s.0 == strip) {
            Some(at) => at,
            None => {
                if self.strips.len() >= MAX_MARK_STRIPS {
                    self.clear();
                }
                self.strips.push((strip, Vec::new()));
                self.strips.len() - 1
            }
        };
        let marks = &mut self.strips[at].1;
        // The nodes below the nearest one that is known.
        let mut below: Vec<&Arc<ClipNode>> = Vec::new();
        let mut known = None;
        let mut cur = Some(node);
        while let Some(n) = cur {
            known = marks.iter().position(|m| Arc::ptr_eq(&m.node, n));
            if known.is_some() {
                break;
            }
            below.push(n);
            cur = n.parent.as_ref();
        }
        match known {
            Some(i) => {
                marks[i].used = self.clock;
                grid.copy_from_masked(&marks[i].grid, strip, &mut scan.tmp_spans);
            }
            None => grid.fill_rect(strip),
        }
        for (i, n) in below.iter().enumerate().rev() {
            grid.kill_outside_rect(n.rect, |_, _, _| {});
            intersect_clip_shape(grid, &n.shape, scan, |_, _, _| {});
            // The node itself is kept, for its children, and ancestors ever further apart, for what
            // comes after `Q`.
            if i != 0 && !i.is_power_of_two() {
                continue;
            }
            let mut m = Mark { node: Arc::clone(n), used: self.clock, spilled: grid.spilled(), grid: SpanGrid::default() };
            m.grid.copy_from_masked(grid, strip, &mut scan.tmp_spans);
            self.spilled += m.spilled;
            if marks.len() < MAX_MARKS {
                marks.push(m);
                continue;
            }
            // In place of one that lies deeper, which was left by `Q`, or of the one longest unused.
            let old = (0..marks.len()).min_by_key(|&k| (marks[k].node.depth <= node.depth, marks[k].used)).unwrap();
            self.spilled -= marks[old].spilled;
            marks[old] = m;
        }
    }
}

/// Per-thread reusable workspace for clip evaluation and sample-exact band compositing.
#[derive(Default)]
pub(crate) struct ClipWork {
    pub(crate) rem: SpanGrid,
    pub(crate) alive: SpanGrid,
    /// All the samples that a chain of clips still holds, when shapes have taken some from `alive`.
    pub(crate) whole: SpanGrid,
    /// Grids not in use.
    pub(crate) spare: Vec<SpanGrid>,
    pub(crate) acc: Vec<[f32; 4]>,
    /// The colours of a row of pixels.
    pub(crate) row: Vec<f32>,
    /// What see-through coats come to at each pixel (see `tape::Veil`).
    pub(crate) veils: Vec<[f32; 12]>,
    /// The coats of a chain that mix with what is under them, and what they come to.
    pub(crate) coats: Vec<crate::canvas::Coat>,
    pub(crate) grounds: crate::canvas::Grounds,
    pub(crate) scan: SampleScan,
    pub(crate) marks: Marks,
    cache: Vec<(usize, IRect, Arc<Cov>)>,
    /// What an empty area is clipped to.
    none: Cov,
}

impl ClipWork {
    pub(crate) fn clear_cache(&mut self) {
        self.cache.clear();
        self.marks.clear();
    }

    fn cache_get(&self, ptr: usize, lim: IRect) -> Option<Arc<Cov>> {
        self.cache.iter().find(|&&(p, r, _)| p == ptr && r == lim).map(|(_, _, c)| c.clone())
    }

    fn cache_put(&mut self, ptr: usize, lim: IRect, cov: Arc<Cov>) {
        if self.cache.len() >= 4 {
            self.cache.remove(0);
        }
        self.cache.push((ptr, lim, cov));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Random numbers (xorshift).
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 11) % n as u64) as usize
        }
    }

    /// A grid over `rect` with the given spans on each of its sub-rows.
    fn grid(rect: IRect, rows: &[Vec<(i32, i32)>]) -> SpanGrid {
        let mut g = SpanGrid::default();
        g.fill_rect(rect);
        for (s, spans) in rows.iter().enumerate() {
            g.set_row_spans(s, spans);
        }
        g.recompute_bounds();
        g
    }

    /// The samples of each sub-row, one after another.
    fn bits(g: &SpanGrid) -> Vec<bool> {
        let w8 = g.w * 8;
        let mut out = vec![false; g.n_sub * w8];
        let mut buf = [(0, 0); 2];
        for s in 0..g.n_sub {
            for &(lo, hi) in g.row_spans_into(s, &mut buf) {
                assert!(0 <= lo && lo < hi && hi as usize <= w8);
                out[s * w8 + lo as usize..s * w8 + hi as usize].fill(true);
            }
        }
        out
    }

    /// The spans of a row of samples.
    fn spans(row: &[bool]) -> Vec<(i32, i32)> {
        let mut out: Vec<(i32, i32)> = Vec::new();
        for (x, _) in row.iter().enumerate().filter(|(_, on)| **on) {
            match out.last_mut() {
                Some(last) if last.1 == x as i32 => last.1 += 1,
                _ => out.push((x as i32, x as i32 + 1)),
            }
        }
        out
    }

    #[test]
    fn what_a_clip_lets_through_is_the_same_whoever_keeps_it() {
        let lim = IRect { x0: 0, y0: 0, x1: 200, y1: 150 };
        let node = || {
            let mut p = Path::new();
            p.move_to(3.0, 2.0);
            p.line_to(190.0, 9.5);
            p.line_to(120.5, 140.0);
            p.line_to(10.0, 100.0);
            p.close();
            Clip::rect(lim).intersect_path(&p, &Matrix::IDENTITY, FillRule::NonZero, lim).unwrap().mask.unwrap()
        };
        let read = |node: &Arc<ClipNode>, own: &mut Option<Box<Cover>>| {
            let mut all = Vec::new();
            for y in -2..152 {
                for x in -2..202 {
                    all.push(ClipNode::cover(node, own, x, y, lim));
                }
            }
            all
        };
        // Kept by the clip, and counted.
        let kept = node();
        let mut own = None;
        let want = read(&kept, &mut own);
        assert!(own.is_none());
        assert!(kept.cover.get().and_then(|c| c.kept.as_ref()).is_some_and(|k| k.load(Ordering::Relaxed) > 1000));
        assert!(want.contains(&0) && want.contains(&255) && want.iter().any(|&v| v > 60 && v < 200));
        // With no room for what clips keep: kept by whoever asks, and the same.
        KEPT.fetch_add(MAX_KEPT, Ordering::Relaxed);
        let bare = node();
        let got = read(&bare, &mut own);
        KEPT.fetch_sub(MAX_KEPT, Ordering::Relaxed);
        assert!(bare.cover.get().is_none() && own.is_some());
        assert!(want == got);
    }

    #[test]
    fn what_two_grids_share_is_kept_and_the_rest_is_told() {
        let mut rng = Rng(0x9e3779b97f4a7c15);
        let mut tmp = Vec::new();
        for round in 0..3000 {
            let (w, h) = (1 + rng.below(12), 1 + rng.below(6));
            let rect = IRect { x0: 7, y0: 3, x1: 7 + w as i32, y1: 3 + h as i32 };
            let w8 = w * 8;
            // Rows with nothing, with everything, and with a few spans; whole stretches with nothing.
            let any = |rng: &mut Rng| {
                let (from, to) = (rng.below(h * 8), 1 + rng.below(h * 8));
                let mut all = vec![false; h * 8 * w8];
                for (s, row) in all.chunks_mut(w8).enumerate() {
                    if rng.below(4) == 0 && !(from..to).contains(&s) {
                        continue;
                    }
                    match rng.below(6) {
                        0 => {}
                        1 => row.fill(true),
                        _ => {
                            for _ in 0..1 + rng.below(4) {
                                let lo = rng.below(w8);
                                let hi = lo + 1 + rng.below(w8 - lo);
                                row[lo..hi].fill(true);
                            }
                        }
                    }
                }
                all
            };
            let (a, b) = (any(&mut rng), any(&mut rng));
            let rows = |all: &[bool]| all.chunks(w8).map(spans).collect::<Vec<_>>();
            let mut mine = grid(rect, &rows(&a));
            let other = grid(rect, &rows(&b));
            assert_eq!(bits(&mine), a, "round {round}");
            let mut told = vec![0usize; h];
            mine.keep_common(&other, &mut tmp, |r, x0, x1| {
                assert!(0 <= x0 && x0 < x1 && x1 as usize <= w8, "round {round}");
                told[r] += (x1 - x0) as usize;
            });
            let both: Vec<bool> = a.iter().zip(&b).map(|(a, b)| *a && *b).collect();
            assert_eq!(bits(&mine), both, "round {round}");
            for (r, told) in told.iter().enumerate() {
                let rows = r * 8 * w8..(r + 1) * 8 * w8;
                let gone = a[rows.clone()].iter().zip(&both[rows]).filter(|(a, k)| **a && !**k).count();
                assert_eq!(*told, gone, "round {round}, row {r}");
            }
            // And it knows where what is left lies, as a grid made of that alone does.
            let fresh = grid(rect, &rows(&both));
            assert_eq!(mine.is_empty(), fresh.is_empty(), "round {round}");
            assert_eq!(mine.is_empty(), !both.contains(&true), "round {round}");
            if !mine.is_empty() {
                assert_eq!((mine.s_first, mine.s_last, mine.min_x, mine.max_x), (fresh.s_first, fresh.s_last, fresh.min_x, fresh.max_x), "round {round}");
                assert_eq!(mine.sub_active, fresh.sub_active, "round {round}");
            }
        }
    }
}
