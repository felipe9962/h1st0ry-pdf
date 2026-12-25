//! The page driver: geometry, the page group and the final image.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use h1_core::doc::{Document, PageInfo};
use h1_core::error::{Error, Result};
use h1_core::geom::{Matrix, Rect};
use h1_core::object::Stream;
use h1_core::sys::abreast;
use h1_core::{filters, inflate, pflate};

use crate::canvas::{Blend, Canvas, Clip};
use crate::code;
use crate::interp::{Cache, Feed, Fleet, Interp, Layers};
use crate::tape::Painted;

/// Bytes of plain content in each piece that is read ahead by another thread.
const PIECE: usize = 1 << 19;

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
}

pub struct Rendered {
    pub width: usize,
    pub height: usize,
    /// 8-bit RGB, rows from the top.
    pub rgb: Vec<u8>,
    /// Page size in points, with /Rotate and /UserUnit applied.
    pub pt: [f64; 2],
    /// The time budget ran out before the page was finished.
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
        Renderer { doc, cache: Cache::default(), layers, fine: Fine::Auto }
    }

    /// Forgets everything kept between pages (after a failure in the middle of one).
    pub fn reset(&mut self) {
        self.cache = Cache::default();
    }

    /// Draws page `index` (from zero) with its longest side at `side` pixels.
    pub fn render(&mut self, index: usize, side: u32, deadline: Option<Instant>) -> Result<Rendered> {
        if side == 0 || side > MAX_SIDE {
            return Err(Error::new("image side out of range"));
        }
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
        let (partial, canvas) = self.draw(&page, w, h, ctm, 1.0, deadline, if self.fine == Fine::Auto { Pass::Watched } else { Pass::Plain });
        let Painted { mut rgb, met, work, late } = {
            let _p = h1_core::prof!("page.rgb8");
            canvas.into_rgb8_of(1)
        };
        let partial = partial || late;
        // Too many edges met for coverage to tell what the page asks for: again, finer.
        let (again, until) = match self.fine {
            Fine::Never => (false, deadline),
            Fine::Auto => {
                let end = begun + FINE_TOTAL;
                (met >= MET && work <= FINE_WORK, Some(deadline.map_or(end, |d| d.min(end))))
            }
            Fine::Always => (true, deadline),
        };
        let k = FINE;
        let mut fine = false;
        if again && !partial && (w.max(h) * k) as u64 <= MAX_SIDE as u64 && w * h * k * k <= FINE_PIXELS {
            let _p = h1_core::prof!("page.fine");
            let big = ctm.then(&Matrix::scale(k as f64, k as f64));
            let (cut, canvas) = self.draw(&page, w * k, h * k, big, k as f64, until, Pass::Fine);
            if !cut {
                let p = canvas.into_rgb8_of(k);
                if !p.late {
                    rgb = p.rgb;
                    fine = true;
                }
            }
        }
        Ok(Rendered { width: w, height: h, rgb, pt: [wpt * unit, hpt * unit], partial, met, work, fine })
    }

    /// Draws a page through `ctm` on `w × h` pixels: the whole page or, with the matrix moved, a
    /// piece of it, each pixel of the device `dev` of these across. Tells whether time ran out.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw(&mut self, page: &PageInfo, w: usize, h: usize, ctm: Matrix, dev: f64, deadline: Option<Instant>, pass: Pass) -> (bool, Canvas) {
        // Content deflated into many megabytes is inflated and read on every core while it runs.
        let threads = abreast();
        let streams = self.doc.page_content_streams(&page);
        let doc = &self.doc;
        fn big<'a>(doc: &'a Document, s: &'a h1_core::object::Stream) -> Option<std::borrow::Cow<'a, [u8]>> {
            doc.deflated(s).filter(|z| z.len() >= pflate::WORTH)
        }
        let piecewise = threads > 1 && streams.iter().any(|s| big(doc, s).is_some());
        let content = if piecewise {
            Vec::new()
        } else {
            let _p = h1_core::prof!("page.content");
            self.doc.page_content(&page)
        };
        let group = self
            .doc
            .key_dict(&page.dict, b"Group")
            .is_some_and(|g| self.doc.resolve_key(&g, b"S").as_name() == Some(b"Transparency"));
        // What was read in time is still painted, for as long again: a small file may ask for hours of it.
        let painted = deadline.and_then(|d| d.checked_add(d.saturating_duration_since(Instant::now())));
        // Out of order first, where the content allows it; in order if that came to nothing.
        let mut fleet_on = piecewise;
        loop {
            let mut canvas = Canvas::recording(w as i32, h as i32);
            if let Some(t) = canvas.tape() {
                t.until(if pass == Pass::Fine { deadline } else { painted });
                if pass == Pass::Watched {
                    t.watch();
                }
            }
            let rect = canvas.rect();
            let fleet = Fleet::new(&self.doc, &self.layers);
            self.cache.drawing += 1;
            let mut it = Interp::new(&self.doc, &mut self.cache, &self.layers, canvas, ctm, deadline);
            it.set_device(dev);
            it.set_resources(page.resources.clone());
            if group {
                // The page is an isolated group laid over the paper at the end.
                it.canvas_mut().push_group(rect, true, false, false);
            }
            if piecewise {
                let _p = h1_core::prof!("page.feed");
                let mut feed = if fleet_on { Feed::with(&fleet) } else { Feed::default() };
                // Small streams before a big one are run while the others begin with it.
                let mut lead = 0;
                for (i, s) in streams.iter().enumerate() {
                    let Some(z) = big(doc, s) else { continue };
                    let small = &streams[std::mem::replace(&mut lead, i + 1)..i];
                    // A damaged stream gives what it has, as it does when inflated in one go.
                    pflate::inflate_map_beside(
                        inflate::zlib_body(&z),
                        filters::MAX_DECODED,
                        pflate::Cuts::new(threads),
                        |seq, bytes, piece| {
                            let _p = h1_core::prof!("feed.tokenize");
                            let c = fleet.read(&bytes[piece.clone()], seq == 0, false);
                            (bytes, piece, c)
                        },
                        |piece| {
                            match piece {
                                None => feed_small(&mut it, &mut feed, &fleet, doc, small),
                                Some((bytes, piece, c)) => {
                                    it.feed_code(&mut feed, &bytes[piece], &c);
                                    let _p = h1_core::prof!("feed.spent");
                                    fleet.spent(bytes);
                                    fleet.done_with(c);
                                }
                            }
                            !it.stopped
                        },
                        Some(&fleet),
                    );
                    feed.gap();
                }
                for s in &streams[lead..] {
                    let _p = h1_core::prof!("feed.small");
                    let bytes = self.doc.stream_bytes(s);
                    if bytes.len() < 2 * PIECE {
                        it.feed(&mut feed, &bytes)
                    } else {
                        pflate::map_beside(
                            &bytes,
                            PIECE,
                            threads,
                            |seq, b| {
                                let _p = h1_core::prof!("feed.tokenize");
                                fleet.read(b, seq == 0, false)
                            },
                            |b, c| {
                                it.feed_code(&mut feed, b, &c);
                                fleet.done_with(c);
                                !it.stopped
                            },
                            Some(&fleet),
                        );
                    }
                    feed.gap();
                }
                {
                    let _p = h1_core::prof!("feed.end");
                    it.feed_end(&mut feed);
                }
                if it.lost && fleet_on {
                    fleet_on = false;
                    continue;
                }
            } else {
                let _p = h1_core::prof!("page.run");
                it.run(&content);
            }
            if group {
                it.canvas_mut().pop_group(&Clip::rect(rect), 1.0, Blend::Normal, None);
            }
            it.annotations(&page.dict, ctm);
            break (it.stopped, it.into_canvas());
        }
    }
}

/// Runs streams that are read whole, while others are at work beside: those inflate them, and read them
/// in pieces, before this thread gets there.
fn feed_small<'d>(it: &mut Interp, feed: &mut Feed, fleet: &Fleet<'d>, doc: &'d Document, streams: &'d [Arc<Stream>]) {
    let _p = h1_core::prof!("feed.small");
    let whole: Vec<_> = streams.iter().map(|s| fleet.send(move || Arc::new(doc.stream_bytes(s)))).collect();
    let ahead = 2 * abreast() + 2;
    for bytes in whole {
        // Those left are not waited for: a page that has to be run again drops all that waits.
        if it.stopped {
            return;
        }
        let bytes = fleet.wait(bytes);
        if bytes.len() < 2 * PIECE {
            it.feed(feed, &bytes);
        } else {
            let part = |i: usize| i * PIECE..((i + 1) * PIECE).min(bytes.len());
            let n = bytes.len().div_ceil(PIECE);
            let mut codes = VecDeque::new();
            for i in 0..n {
                if it.stopped {
                    return;
                }
                while codes.len() < ahead && i + codes.len() < n {
                    let (k, bytes) = (i + codes.len(), bytes.clone());
                    let r = part(k);
                    let mut code = fleet.blank();
                    codes.push_back(fleet.send(move || {
                        let _p = h1_core::prof!("feed.tokenize");
                        code::tokenize_into(&mut code, &bytes[r], k == 0, false);
                        code
                    }));
                }
                let Some(c) = codes.pop_front() else { break };
                let c = Arc::new(fleet.wait(c));
                it.feed_code(feed, &bytes[part(i)], &c);
                fleet.done_with(c);
            }
        }
        feed.gap();
    }
}
