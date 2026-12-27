//! The page driver: geometry, the page group and the final image.

use std::sync::Arc;
use std::time::{Duration, Instant};

use h1_core::doc::{Document, PageInfo};
use h1_core::error::{Error, Result};
use h1_core::geom::{Matrix, Rect};
use h1_core::sys::abreast;

use crate::canvas::Canvas;
use crate::interp::{Cache, Feed, Fleet, Interp, Layers, WHOLE_MOST, heavy};
use crate::shade::Grid;
use crate::tape::{Painted, Paper, Pixels};

/// Largest image side the renderer accepts.
pub const MAX_SIDE: u32 = 32768;

/// Edges that meet in a thousand watched pixels (see `canvas::Probe`) from which a page is drawn
/// again finer.
const MET: u32 = 100;
/// How many times finer, each way.
const FINE: usize = 4;
/// Most pixels of a page drawn finer.
const FINE_PIXELS: usize = 1 << 26;
/// Most work (see `Painted::work`) of a first drawing for [`Fine::Auto`] to draw the page again. It is
/// counted, not timed, so that a page looks the same however busy or slow the machine: this much takes
/// a few seconds more, and pages that meet that many edges mostly have a tenth of it or less.
const FINE_WORK: u64 = 1 << 30;
/// Where [`Fine::Auto`] gives up a second drawing all the same, for pages whose work says nothing of
/// the time they take.
const FINE_TOTAL: Duration = Duration::from_secs(40);
/// The longest that what was read in time is still painted for once the time to read is up.
pub const AFTER: Duration = Duration::from_secs(6);

/// How [`Renderer::draw`] goes about it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pass {
    Plain,
    /// Watching for edges that meet.
    Watched,
    /// Of no use unless it ends in time: the painting gives up as soon as time runs out.
    Fine,
}

/// When [`Renderer::render`] draws a page a second time, finer, and reduces it: where many edges
/// meet in the same pixels, coverage alone cannot tell what the page asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fine {
    Never,
    /// Pages that need it and are quick to draw, within a time budget.
    Auto,
    /// Every page, however long it takes.
    Always,
}

pub struct Renderer {
    pub doc: Arc<Document>,
    cache: Cache,
    layers: Layers,
    /// Whether [`Renderer::render`] draws again, finer, the pages where coverage falls short.
    pub fine: Fine,
    /// Reads and runs the content in order, on one thread, however much of it there is: what the
    /// other way, with every core at it, is held against.
    pub in_order: bool,
    /// Bytes of memory that drawing a page may take, counted in large blocks, before what can be
    /// made again is let go so that only what is in use stays; a page that takes twice as many is
    /// left as it is, partial. Only where [`h1_core::sys::Counted`] is the allocator of the
    /// program: nothing is counted otherwise.
    pub room: usize,
}

pub struct Rendered<P = Vec<u8>> {
    pub width: usize,
    pub height: usize,
    /// 8-bit RGB, rows from the top.
    pub rgb: P,
    /// Page size in points, with /Rotate and /UserUnit applied.
    pub pt: [f64; 2],
    /// The time budget, or the room in memory, ran out before the page was finished.
    pub partial: bool,
    /// Edges that met in a thousand watched pixels of the first drawing (0 if nothing watched).
    pub met: u32,
    /// How much work the first drawing was, by a count that does not depend on the machine.
    pub work: u64,
    /// The image comes from a second, finer drawing.
    pub fine: bool,
}

/// Pixel size of a page whose longest side takes `side` pixels.
pub fn fit(w: f64, h: f64, side: u32) -> (usize, usize) {
    let s = side as f64;
    let (wp, hp) = if w >= h { (s, (s * h / w + 0.5).floor()) } else { ((s * w / h + 0.5).floor(), s) };
    (wp.max(1.0) as usize, hp.max(1.0) as usize)
}

impl Renderer {
    pub fn new(doc: Document) -> Renderer {
        Renderer::shared(Arc::new(doc))
    }

    /// A renderer over a document other renderers use too, each on its own thread.
    pub fn shared(doc: Arc<Document>) -> Renderer {
        let layers = Layers::load(&doc);
        Renderer { doc, cache: Cache::default(), layers, fine: Fine::Auto, in_order: false, room: crate::interp::ROOM }
    }

    /// Forgets everything kept between pages (after a failure in the middle of one).
    pub fn reset(&mut self) {
        self.cache = Cache::default();
    }

    /// Draws page `index` (from zero) with its longest side at `side` pixels.
    pub fn render(&mut self, index: usize, side: u32, deadline: Option<Instant>) -> Result<Rendered> {
        self.render_as(index, side, deadline)
    }

    /// [`Renderer::render`], with the pixels of a large page in pieces that follow one another:
    /// each thread paints in memory of its own, which the system gives sooner than it gives one
    /// block to all of them. The same pixels, all of them painted when this returns.
    pub fn render_in_pieces(&mut self, index: usize, side: u32, deadline: Option<Instant>) -> Result<Rendered<Pixels>> {
        self.render_as(index, side, deadline)
    }

    fn render_as<P: Paper>(&mut self, index: usize, side: u32, deadline: Option<Instant>) -> Result<Rendered<P>> {
        if side == 0 || side > MAX_SIDE {
            return Err(Error::new("image side out of range"));
        }
        let _p = h1_core::prof!("page");
        crate::clip::new_page();
        let page = self.doc.page(index)?;
        let mut bx = page.crop_box.intersect(&page.media_box);
        if bx.is_empty() || !(bx.width() > 0.0 && bx.height() > 0.0) {
            bx = page.media_box;
        }
        if bx.is_empty() || !(bx.width() > 0.0 && bx.height() > 0.0) || !bx.width().is_finite() || !bx.height().is_finite() {
            bx = Rect::new(0.0, 0.0, 612.0, 792.0);
        }
        let unit = if page.user_unit.is_finite() && page.user_unit > 0.0 { page.user_unit } else { 1.0 };
        let turned = page.rotate == 90 || page.rotate == 270;
        let (wpt, hpt) = if turned { (bx.height(), bx.width()) } else { (bx.width(), bx.height()) };
        let (w, h) = fit(wpt, hpt, side);
        // One scale for both axes, from the longest side; the page hangs from its top left corner.
        let k = side as f64 / wpt.max(hpt);
        let (sx, sy) = (k, k);
        // User space to device space (y down), for each rotation.
        let ctm = match page.rotate {
            90 => Matrix::new(0.0, sy, sx, 0.0, -bx.y0 * sx, -bx.x0 * sy),
            180 => Matrix::new(-sx, 0.0, 0.0, sy, bx.x1 * sx, -bx.y0 * sy),
            270 => Matrix::new(0.0, -sy, -sx, 0.0, bx.y1 * sx, bx.x1 * sy),
            _ => Matrix::new(sx, 0.0, 0.0, -sy, -bx.x0 * sx, bx.y1 * sy),
        };
        let begun = Instant::now();
        let grid = Grid::of(&bx, page.rotate, wpt.max(hpt), side, ctm);
        let (partial, canvas) = self.draw(&page, w, h, ctm, 1.0, Some(grid), deadline, if self.fine == Fine::Auto { Pass::Watched } else { Pass::Plain });
        let Painted { mut rgb, met, work, late } = {
            let _p = h1_core::prof!("page.rgb8");
            canvas.into_rgb8_as::<P>(1)
        };
        let partial = partial || late;
        // Too many edges met for coverage to tell what the page asks for: again, finer.
        let (again, until) = match self.fine {
            Fine::Never => (false, deadline),
            Fine::Auto => {
                // What there is to paint the page after the time to read it, and this is painting.
                let end = begun + FINE_TOTAL;
                let last = deadline.and_then(|d| d.checked_add(d.saturating_duration_since(begun).min(AFTER))).map_or(end, |d| d.min(end));
                (met >= MET && work <= FINE_WORK, Some(last))
            }
            Fine::Always => (true, deadline),
        };
        let k = FINE;
        let mut fine = false;
        if again && !partial && (w.max(h) * k) as u64 <= MAX_SIDE as u64 && w * h * k * k <= FINE_PIXELS {
            let _p = h1_core::prof!("page.fine");
            let big = ctm.then(&Matrix::scale(k as f64, k as f64));
            let (cut, canvas) = self.draw(&page, w * k, h * k, big, k as f64, None, until, Pass::Fine);
            if !cut {
                let p = canvas.into_rgb8_as::<P>(k);
                if !p.late {
                    rgb = p.rgb;
                    fine = true;
                }
            }
        }
        Ok(Rendered { width: w, height: h, rgb, pt: [wpt * unit, hpt * unit], partial, met, work, fine })
    }

    /// Draws a page through `ctm` on `w × h` pixels: the whole page or, with the matrix moved, a
    /// piece of it, each pixel of the device `dev` of these across. `grid` tells how the pixels
    /// lie on the page, when they are the page's own. Tells whether time ran out.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw(&mut self, page: &PageInfo, w: usize, h: usize, ctm: Matrix, dev: f64, grid: Option<Grid>, deadline: Option<Instant>, pass: Pass) -> (bool, Canvas) {
        // Content that is megabytes long is decoded and read on every core while it runs.
        let threads = if self.in_order { 1 } else { abreast() };
        let streams = self.doc.page_content_streams(&page);
        // Megabytes of it that may not be in memory yet: the system reads them in one go when it
        // knows that all of them are wanted. A second drawing finds them read.
        if pass != Pass::Fine {
            streams.iter().for_each(|s| self.doc.soon(s));
        }
        let mut piecewise = threads > 1 && heavy(&self.doc, &streams);
        let content = if piecewise {
            Vec::new()
        } else {
            let _p = h1_core::prof!("page.content");
            // Little in the file may be much once decoded: that is read stream by stream too.
            self.doc.page_content_within(page, WHOLE_MOST).unwrap_or_else(|| {
                piecewise = true;
                Vec::new()
            })
        };
        // What was read in time is still painted, for as long again and no longer than `AFTER`: a small
        // file may ask for hours of it.
        let painted = deadline.and_then(|d| d.checked_add(d.saturating_duration_since(Instant::now()).min(AFTER)));
        // Out of order first, where the content allows it; in order if that came to nothing.
        let mut fleet_on = threads > 1;
        self.cache.room = Some(self.room);
        let live = self.cache.air();
        loop {
            let mut canvas = Canvas::recording(w as i32, h as i32);
            if let Some(t) = canvas.tape() {
                t.until(if pass == Pass::Fine { deadline } else { painted });
                if pass == Pass::Watched {
                    t.watch();
                }
            }
            let fleet = Fleet::new(&self.doc, &self.layers);
            self.cache.drawing += 1;
            let mut it = Interp::new(&self.doc, &mut self.cache, &self.layers, canvas, ctm, deadline);
            it.set_device(dev);
            it.set_grid(grid);
            it.set_room(live);
            it.set_resources(page.resources.clone());
            it.set_beside(fleet_on);
            if piecewise {
                let mut feed = if fleet_on { Feed::with(&fleet) } else { Feed::default() };
                it.feed_streams(&mut feed, &fleet, &streams);
                let _p = h1_core::prof!("feed.end");
                it.feed_end(&mut feed);
            } else {
                let _p = h1_core::prof!("page.run");
                it.run(&content);
            }
            // A form may have been run out of order too.
            if it.lost && fleet_on {
                fleet_on = false;
                continue;
            }
            it.annotations(&page.dict, ctm);
            break (it.stopped, it.into_canvas());
        }
    }
}

