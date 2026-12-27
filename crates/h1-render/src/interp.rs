//! The content stream interpreter: graphics state, paths, painting,
//! forms, transparency groups, soft masks and patterns.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use h1_core::doc::Document;
use h1_core::geom::{IRect, Matrix, Rect};
use h1_core::object::{Dict, Name, ObjRef, Object, Stream};
use h1_core::path::{Path, Verb};
use h1_core::raster::{FillRule, Raster};
use h1_core::stroke::{Cap, FINEST_DASHES, Join, StrokeStyle, dash_rows, dashes_many, stroke_into, stroke_parts};

use crate::canvas::{Blend, Canvas, Clip, Mask, Paint, Shader, SoftMask, Source};
use crate::color::ColorSpace;
use crate::content::ContentLexer;
use crate::function::{Function, MAX_ARITY};
use crate::shade::{Grid, Recent, Shading, keep_few};
use crate::tex::{LayerShader, Tex, TexShader};
use crate::tiles::{Alone, Cell, Tiles, lay_cell, mask_values};
use h1_font::{Font, Glyph};

#[path = "annot.rs"]
mod annot;
#[path = "exec.rs"]
mod exec;
#[path = "field.rs"]
mod field;
#[path = "formtex.rs"]
mod formtex;
#[path = "image.rs"]
mod image;
#[path = "lod.rs"]
pub(crate) mod lod;
#[path = "text.rs"]
mod text;
pub(crate) use exec::{WHOLE_MOST, heavy};
pub use exec::{Feed, Fleet};
use formtex::FormTex;
pub use text::{Run, Shown, TextSink, TextState};
use text::TextObject;

/// Nesting of forms, patterns, masks and glyph procedures.
pub const MAX_DEPTH: usize = 72;
/// Saved graphics states; `q` beyond this is counted but not stored.
const MAX_SAVED: usize = 1 << 18;
/// Entries of the per-page resource cache.
const MAX_RES_CACHE: usize = 1 << 16;
/// Bytes of decoded form content and textures kept between pages.
const MAX_CACHE_BYTES: usize = 384 << 20;
/// Bytes of samples that the images remembered may keep between them all.
const MAX_IMAGE_BYTES: usize = 384 << 20;
/// Bytes of large blocks that drawing a page may add to those alive when it began before what can
/// be made again is let go; with twice as many the page is left as it is. What is remembered from
/// page to page is forgotten when a page begins with half as many added since nothing was.
pub(crate) const ROOM: usize = 2 << 30;
/// What every thread there is to paint with asks of that room, which is no less than [`ROOM`] nor
/// more than twice as much: each keeps at hand what it is working on, the rows of an image or a
/// piece of the content, and where they are many a page that is nothing out of the way needs more.
const ROOM_EACH: usize = 128 << 20;
/// How many bytes an operator and what it is given may take before the clock is looked at once
/// more after it: what is given to one can go on for hundreds of megabytes.
const FAR: usize = 1 << 20;

// ---------------------------------------------------------------- resources

pub struct Group {
    pub isolated: bool,
    pub knockout: bool,
    pub cs: Option<Arc<ColorSpace>>,
}

/// A form XObject (also a pattern cell or a glyph procedure) ready to run.
pub struct Form {
    /// Identity for recursion checks and caches.
    pub key: usize,
    pub content: Arc<[u8]>,
    /// The stream it is in, when that is so much that it is not kept decoded: it is read each time
    /// the form is run, in pieces and by every core where there are some (see `exec`).
    pub heavy: Option<Arc<Stream>>,
    pub resources: Option<Arc<Dict>>,
    pub matrix: Matrix,
    pub bbox: Rect,
    pub group: Option<Group>,
    pub oc: Option<Object>,
}

pub struct Tiling {
    pub form: Arc<Form>,
    /// 1 coloured, 2 uncoloured.
    pub paint_type: i64,
    pub xstep: f64,
    pub ystep: f64,
}

pub enum Pattern {
    Tiling(Tiling),
    Shading { shading: Arc<Shading>, matrix: Matrix },
}

pub struct MaskSpec {
    pub form: Arc<Form>,
    pub luminosity: bool,
    /// Backdrop colour, already in RGB.
    pub backdrop: [f32; 3],
    pub transfer: Option<Function>,
}

/// A soft mask as set by `gs`: rendered the first time something is
/// painted through it.
pub struct MaskState {
    spec: Arc<MaskSpec>,
    ctm: Matrix,
    rect: IRect,
    /// Whether `rect` is all that paint can reach while the mask is set: its form cuts nothing off.
    whole: bool,
    done: OnceLock<Option<Arc<SoftMask>>>,
}

/// A soft mask that lets this much through everywhere is no mask: what it holds back is less
/// than a tenth of a level.
const CLEAR: f32 = 1.0 - 1.0 / 4096.0;

#[derive(Default)]
pub struct ExtG {
    width: Option<f64>,
    cap: Option<Cap>,
    join: Option<Join>,
    miter: Option<f64>,
    dash: Option<(Arc<[f64]>, f64)>,
    fill_alpha: Option<f32>,
    stroke_alpha: Option<f32>,
    blend: Option<Blend>,
    smask: Option<Option<Arc<MaskSpec>>>,
    font: Option<(Arc<Font>, f64)>,
}

#[derive(Clone)]
enum Res {
    Missing,
    Cs(Arc<ColorSpace>),
    ExtG(Arc<ExtG>),
    Form(Arc<Form>),
    Image(Arc<Stream>),
    Pattern(Arc<Pattern>),
    Shading(Arc<Shading>),
    Props(Object),
    Font(Arc<Font>),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Cat {
    ColorSpace,
    ExtGState,
    XObject,
    Pattern,
    Shading,
    Properties,
    Font,
}

impl Cat {
    fn key(self) -> &'static [u8] {
        match self {
            Cat::ColorSpace => b"ColorSpace",
            Cat::ExtGState => b"ExtGState",
            Cat::XObject => b"XObject",
            Cat::Pattern => b"Pattern",
            Cat::Shading => b"Shading",
            Cat::Properties => b"Properties",
            Cat::Font => b"Font",
        }
    }
}

/// What survives from one page to the next.
#[derive(Default)]
pub struct Cache {
    forms: HashMap<ObjRef, Arc<Form>>,
    textures: HashMap<(usize, u32, u32, [u32; 3]), Arc<Tex>>,
    fonts: HashMap<ObjRef, Arc<Font>>,
    /// The images drawn, each with the bytes of samples it was last seen to keep, and the sum.
    images: HashMap<ObjRef, (Option<Arc<h1_image::Image>>, usize)>,
    image_bytes: usize,
    /// Isolated groups seen so far, by form, texture width and height.
    form_tex: HashMap<(usize, u32, u32), Vec<FormTex>>,
    /// Tells one drawing of a page from the next.
    pub(crate) drawing: usize,
    fallback_font: Option<Arc<Font>>,
    /// What the form fields of the document share.
    book: field::Book,
    bytes: usize,
    next_key: usize,
    /// The bytes of large blocks that were alive when nothing was remembered here.
    floor: Option<usize>,
    /// The room of a page, where it is not [`ROOM`].
    pub(crate) room: Option<usize>,
}

impl Cache {
    fn fresh_key(&mut self) -> usize {
        self.next_key += 1;
        self.next_key
    }

    /// The image of a stream, if it was drawn before and is remembered.
    pub(crate) fn image(&self, id: &ObjRef) -> Option<Option<Arc<h1_image::Image>>> {
        self.images.get(id).map(|(i, _)| i.clone())
    }

    /// Remembers the image of a stream, no more than `most` of them.
    pub(crate) fn keep_image(&mut self, id: ObjRef, image: Option<Arc<h1_image::Image>>, most: usize) {
        if self.images.len() >= most {
            self.forget_images();
        }
        self.images.insert(id, (image, 0));
    }

    /// Counts the samples that an image remembered keeps now that it was drawn. An image keeps
    /// its samples for as long as it is remembered, and a file may have thousands of large ones:
    /// when they keep more than [`MAX_IMAGE_BYTES`] between them all, all are forgotten, and the
    /// samples go when what was painted with them is on the page.
    pub(crate) fn weigh_image(&mut self, id: &ObjRef, kept: usize) {
        if let Some((_, counted)) = self.images.get_mut(id) {
            self.image_bytes = self.image_bytes.saturating_sub(*counted) + kept;
            *counted = kept;
        }
        if self.image_bytes > MAX_IMAGE_BYTES {
            self.forget_images();
        }
    }

    fn forget_images(&mut self) {
        self.images.clear();
        self.image_bytes = 0;
    }

    fn trim(&mut self) {
        if self.bytes > MAX_CACHE_BYTES {
            self.forms.clear();
            self.textures.clear();
            self.form_tex.clear();
            self.bytes = 0;
        }
    }

    fn room(&self) -> usize {
        self.room.unwrap_or_else(|| h1_core::sys::pool().threads().saturating_mul(ROOM_EACH).clamp(ROOM, 2 * ROOM))
    }

    /// Forgets everything that can be made again.
    fn forget(&mut self) {
        self.forms.clear();
        self.textures.clear();
        self.form_tex.clear();
        self.bytes = 0;
        self.fonts.clear();
        self.forget_images();
    }

    /// Called when a page begins: the bytes of large blocks alive then, which what the page takes
    /// is measured from. Fonts and the like are remembered from page to page without being
    /// weighed, and a file may have any number of them, of any size: when that much has been added
    /// since nothing was remembered, all is forgotten.
    pub(crate) fn air(&mut self) -> usize {
        let live = h1_core::sys::large();
        let floor = *self.floor.get_or_insert(live);
        if live > floor.saturating_add(self.room() / 2) {
            self.forget();
            // What is left belongs to others.
            let left = h1_core::sys::large();
            self.floor = Some(left);
            return left;
        }
        if live < floor {
            self.floor = Some(live);
        }
        live
    }
}

// ---------------------------------------------------------------- state

#[derive(Clone)]
pub struct PaintState {
    pub cs: Arc<ColorSpace>,
    pub rgb: [f32; 3],
    pub pattern: Option<Arc<Pattern>>,
}

/// How the fill and the stroke of one path are painted.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Together {
    /// One after the other.
    Apart,
    /// One after the other, the fill thinner where the stroke falls on it.
    Under,
    /// In a knockout group of their own.
    Group,
}

/// What a fill and a stroke painted as one object leave aside while their group is open.
pub(crate) struct Both {
    clip: Clip,
    smask: Option<Arc<MaskState>>,
    mask: Option<Arc<SoftMask>>,
}

#[derive(Clone)]
pub struct GState {
    pub ctm: Matrix,
    pub clip: Clip,
    pub fill: PaintState,
    pub stroke: PaintState,
    pub line: StrokeStyle,
    pub fill_alpha: f32,
    pub stroke_alpha: f32,
    pub blend: Blend,
    pub smask: Option<Arc<MaskState>>,
    pub text: TextState,
}

impl GState {
    pub fn new(ctm: Matrix, clip: Clip, gray: &Arc<ColorSpace>) -> GState {
        let black = PaintState { cs: gray.clone(), rgb: [0.0; 3], pattern: None };
        GState {
            ctm,
            clip,
            fill: black.clone(),
            stroke: black,
            line: StrokeStyle::default(),
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            blend: Blend::Normal,
            smask: None,
            text: TextState::default(),
        }
    }
}

/// Optional content configuration (the default one of the document).
#[derive(Default)]
pub struct Layers {
    base_off: bool,
    on: HashSet<ObjRef>,
    off: HashSet<ObjRef>,
    /// What came of the membership dictionaries looked at so far.
    known: Mutex<HashMap<ObjRef, bool>>,
}

/// Terms looked at of a visibility expression, which may contain itself any number of times.
const MAX_TERMS: usize = 1 << 14;

impl Layers {
    pub fn load(doc: &Document) -> Layers {
        let mut l = Layers::default();
        let Some(props) = doc.key_dict(doc.catalog(), b"OCProperties") else { return l };
        let Some(d) = doc.key_dict(&props, b"D") else { return l };
        l.base_off = doc.resolve_key(&d, b"BaseState").as_name() == Some(b"OFF");
        for (key, set) in [(&b"ON"[..], &mut l.on), (&b"OFF"[..], &mut l.off)] {
            if let Some(a) = doc.resolve_key(&d, key).as_array() {
                for o in a.iter().take(1 << 20) {
                    if let Object::Ref(r) = o {
                        set.insert(*r);
                    }
                }
            }
        }
        l
    }

    fn group_on(&self, r: ObjRef) -> bool {
        if self.off.contains(&r) {
            false
        } else if self.on.contains(&r) {
            true
        } else {
            !self.base_off
        }
    }

    /// Whether content tagged with this group or membership dictionary shows.
    pub fn visible(&self, doc: &Document, o: &Object) -> bool {
        let Object::Ref(r) = o else { return self.look(doc, o) };
        let known = || self.known.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&v) = known().get(r) {
            return v;
        }
        let v = self.look(doc, o);
        known().insert(*r, v);
        v
    }

    fn look(&self, doc: &Document, o: &Object) -> bool {
        let d = doc.resolve(o);
        let Some(d) = d.as_dict() else { return true };
        if doc.resolve_key(d, b"Type").as_name() != Some(b"OCMD") {
            return match o {
                Object::Ref(r) => self.group_on(*r),
                _ => true,
            };
        }
        let ve = doc.resolve_key(d, b"VE");
        if ve.as_array().is_some() {
            return self.expression(doc, &ve, 0, &mut MAX_TERMS.clone());
        }
        let groups = match d.get(b"OCGs") {
            None => return true,
            Some(g) => g,
        };
        let mut states = Vec::new();
        match groups {
            Object::Ref(r) if doc.get(*r).as_dict().is_some() => states.push(self.group_on(*r)),
            other => {
                if let Some(a) = doc.resolve(other).as_array() {
                    for g in a.iter().take(1 << 16) {
                        if let Object::Ref(r) = g {
                            if !doc.get(*r).is_null() {
                                states.push(self.group_on(*r));
                            }
                        }
                    }
                }
            }
        }
        if states.is_empty() {
            return true;
        }
        match doc.resolve_key(d, b"P").as_name() {
            Some(b"AllOn") => states.iter().all(|s| *s),
            Some(b"AnyOff") => states.iter().any(|s| !*s),
            Some(b"AllOff") => states.iter().all(|s| !*s),
            _ => states.iter().any(|s| *s),
        }
    }

    fn expression(&self, doc: &Document, e: &Object, depth: usize, left: &mut usize) -> bool {
        if depth > 16 || *left == 0 {
            return true;
        }
        *left -= 1;
        if let Object::Ref(r) = e {
            if doc.get(*r).as_dict().is_some() {
                return self.group_on(*r);
            }
        }
        let e = doc.resolve(e);
        let Some(a) = e.as_array() else { return true };
        let op = a.first().map(|o| doc.resolve(o));
        let mut args = a.iter().skip(1).take(1 << 12);
        match op.as_ref().and_then(|o| o.as_name()) {
            Some(b"Not") => !args.next().map(|x| self.expression(doc, x, depth + 1, left)).unwrap_or(false),
            Some(b"And") => args.all(|x| self.expression(doc, x, depth + 1, left)),
            Some(b"Or") => args.any(|x| self.expression(doc, x, depth + 1, left)),
            _ => true,
        }
    }
}

/// State that belongs to one drawing target and is swapped as a whole when
/// a pattern cell, a mask or a cached form is rendered on the side.
struct Target {
    canvas: Canvas,
    gs: GState,
    saved: Vec<GState>,
    floor: usize,
    unsaved: usize,
    path: Path,
    pending_clip: Option<FillRule>,
    hidden: u32,
    marks: Vec<bool>,
    no_color: bool,
}

pub struct Interp<'a> {
    pub doc: &'a Document,
    pub cache: &'a mut Cache,
    pub layers: &'a Layers,
    t: Target,
    raster: Raster,
    res: Option<Arc<Dict>>,
    res_cache: HashMap<(usize, Cat, Name), Res>,
    res_keep: HashMap<usize, Arc<Dict>>,
    shades: Recent,
    /// How the pixels of the page lie on it, when this draws them.
    pub(crate) grid: Option<Grid>,
    /// Soft masks rendered a short while ago: many objects in a row may set the same one again.
    masks: VecDeque<Arc<MaskState>>,
    /// Matrix of the content stream being run: where pattern space hangs.
    base: Matrix,
    depth: usize,
    active: Vec<usize>,
    gray: Arc<ColorSpace>,
    rgb: Arc<ColorSpace>,
    cmyk: Arc<ColorSpace>,
    ops: u64,
    text: TextObject,
    glyphs: Vec<Glyph>,
    /// The ink of glyphs drawn smaller than a pixel.
    inks: lod::Inks,
    /// Room for the outlines drawn smaller than a pixel.
    outline: lod::Outline,
    tiny: Option<Box<text::Tiny>>,
    /// Nesting of Type 3 glyph procedures being run.
    glyph_depth: u32,
    /// Pixels of the current target per device pixel (above 1 inside a texture).
    os: f64,
    /// Pixels of the page's target per pixel of the device (above 1 when drawn finer to be reduced).
    dev: f64,
    /// Texels of the pattern texture being drawn per pixel of the target its pattern is laid on.
    tiled: f64,
    deadline: Option<Instant>,
    /// Bytes of large blocks alive past which room is made (see `crowded`), and those past which
    /// the page is left as it is.
    pub(crate) roomy: usize,
    pub(crate) most: usize,
    /// The stretch of content, by where it is in memory, already looked through for the images it
    /// draws (see `images_ahead`).
    sought: (usize, usize),
    /// Set when the time budget ran out; everything unwinds quietly.
    pub stopped: bool,
    /// Set (with `stopped`) when content run out of order turned out to need what came before it
    /// (see `exec`): the page has to be run again, in order.
    pub lost: bool,
    /// Where text goes when it is being read instead of drawn.
    pub sink: Option<Box<TextSink>>,
    /// What the path begins with, while only the code that builds it is known (see `exec`): what has
    /// been built since goes on from there. Whatever needs all of the path asks for it with `weave`.
    lazy: Vec<exec::Seg>,
    /// Long thin strokes for other threads to lay, each with what was painted before it.
    strokes: Vec<(crate::tape::Tape, exec::Stroke)>,
    /// Whether there are others to lay them.
    fleeted: bool,
    /// Whether a form with much in it is read in pieces by every core, as the content of a page is
    /// (see `exec`): only where the page is drawn, not in what others run of it.
    beside: bool,
    /// Whether this runs a stretch of the page while others run what comes before it.
    pub(crate) unit: bool,
    /// What the dashes of the page have taken so far, whoever drew them (see [`Interp::dash_finest`]).
    pub(crate) dashes: Arc<AtomicU64>,
    /// What was painted out of order and waits for its turn to go on the tape of the page (see
    /// [`Interp::weigh`]); how many bytes of it are from here, and which of the clips and buffers
    /// that several may keep are kept here.
    pub(crate) waiting: Arc<exec::Waiting>,
    pub(crate) weighed: usize,
    pub(crate) kept: Vec<usize>,
}

/// How many rows of pixels the dashes of a page that come closer than a pixel apart may cross
/// between them all, for every pixel it has, and all be drawn dash by dash. A page is not the time
/// its dashes take: beyond this, the finest of them are drawn as the tone they average to, which is
/// what a dash too small for a pixel comes to.
const DASH_ROWS: f64 = 8.0;
/// How many more of those rows make the finest dashes that are drawn twice as coarse.
const DASH_ROWS_TWICE: f64 = 1.0;
/// The fewest pixels a target is taken to have for that.
const DASH_ROOM: f64 = 65536.0;
/// What one of those rows for every pixel counts as in [`Interp::dashes`].
const DASH_UNIT: f64 = (1u64 << 32) as f64;
/// What a row of pixels crossed by a dash counts as in the work of a page (see `Tape::effort`).
const DASH_WORK: f64 = 128.0;

fn num(o: &Object) -> f64 {
    match o {
        Object::Int(i) => *i as f64,
        Object::Real(r) => *r,
        _ => 0.0,
    }
}

/// The last `N` operands as numbers (zeros when there are fewer).
#[inline]
fn args<const N: usize>(st: &[Object]) -> [f64; N] {
    let mut out = [0.0; N];
    let k = st.len();
    if k >= N {
        for i in 0..N {
            out[i] = num(&st[k - N + i]);
        }
    } else {
        for i in 0..k {
            out[i] = num(&st[i]);
        }
    }
    out
}

fn rect_of(v: &[f64]) -> Rect {
    Rect::from_corners(v[0], v[1], v[2], v[3])
}

impl<'a> Interp<'a> {
    pub fn new(doc: &'a Document, cache: &'a mut Cache, layers: &'a Layers, canvas: Canvas, ctm: Matrix, deadline: Option<Instant>) -> Interp<'a> {
        let gray = Arc::new(ColorSpace::Gray);
        let clip = Clip::rect(canvas.rect());
        let gs = GState::new(ctm, clip, &gray);
        let live = h1_core::sys::large();
        let room = cache.room();
        Interp {
            doc,
            cache,
            layers,
            t: Target {
                canvas,
                gs,
                saved: Vec::new(),
                floor: 0,
                unsaved: 0,
                path: Path::new(),
                pending_clip: None,
                hidden: 0,
                marks: Vec::new(),
                no_color: false,
            },
            raster: Raster::new(),
            res: None,
            res_cache: HashMap::new(),
            res_keep: HashMap::new(),
            shades: Recent::default(),
            grid: None,
            masks: VecDeque::new(),
            base: ctm,
            depth: 0,
            active: Vec::new(),
            gray,
            rgb: Arc::new(ColorSpace::Rgb),
            cmyk: Arc::new(ColorSpace::Cmyk),
            ops: 0,
            text: TextObject::default(),
            glyphs: Vec::new(),
            inks: lod::Inks::default(),
            outline: lod::Outline::default(),
            tiny: None,
            glyph_depth: 0,
            os: 1.0,
            dev: 1.0,
            tiled: 1.0,
            deadline,
            roomy: live.saturating_add(room),
            most: live.saturating_add(room.saturating_mul(2)),
            sought: (0, 0),
            stopped: false,
            lost: false,
            sink: None,
            lazy: Vec::new(),
            strokes: Vec::new(),
            fleeted: false,
            beside: false,
            unit: false,
            dashes: Arc::default(),
            waiting: Arc::default(),
            weighed: 0,
            kept: Vec::new(),
        }
    }

    /// Lets forms with much in them be read by every core.
    pub fn set_beside(&mut self, on: bool) {
        self.beside = on;
    }

    fn lose(&mut self) {
        self.lost = true;
        self.stopped = true;
    }

    /// Measures what the page takes from `live`, the bytes of large blocks alive when it began.
    pub(crate) fn set_room(&mut self, live: usize) {
        let room = self.cache.room();
        self.roomy = live.saturating_add(room);
        self.most = live.saturating_add(room.saturating_mul(2));
    }

    /// Makes room when the page has taken more memory than a page needs. A file can ask for any
    /// amount of it in ways that nothing else here counts: fonts, forms and tables without number,
    /// each a little different from the last and each remembered. What can be made again is let
    /// go and what is recorded is painted, so that only what is in use stays; a page that goes on
    /// growing after that is left as it is, like one that ran out of time.
    #[cold]
    pub(crate) fn crowded(&mut self, live: usize) {
        if self.unit || self.fleeted {
            // What is painted ahead of its turn waits whole: in order nothing does.
            self.lose();
            return;
        }
        if live > self.most {
            self.stopped = true;
            return;
        }
        self.res_cache.clear();
        self.cache.forget();
        self.doc.forget_object_streams();
        self.masks.clear();
        self.shades = Recent::default();
        if let Some(t) = self.t.canvas.tape() {
            t.press();
        }
        // What is still alive is in use: asked again when it has grown by half as much.
        let room = self.cache.room();
        let left = h1_core::sys::large();
        self.roomy = left.saturating_add(room / 2).max(self.most.saturating_sub(room));
    }

    pub fn into_canvas(self) -> Canvas {
        self.t.canvas
    }

    pub fn canvas_mut(&mut self) -> &mut Canvas {
        &mut self.t.canvas
    }

    /// Tells how the pixels of the page lie on it.
    pub fn set_grid(&mut self, grid: Option<Grid>) {
        self.grid = grid;
    }

    /// Tells how many pixels of the target make one of the device, each way.
    pub fn set_device(&mut self, dev: f64) {
        self.dev = dev;
    }

    /// The line to stroke with through `m`: a zero width asks for the thinnest line of the device,
    /// one of its pixels across, however many of the target's that is.
    pub(crate) fn line_for<'l>(line: &'l StrokeStyle, m: &Matrix, px: f64) -> std::borrow::Cow<'l, StrokeStyle> {
        let scale = m.mean_scale();
        if line.width > 0.0 || px == 1.0 || !(scale.is_finite() && scale > 0.0) {
            return std::borrow::Cow::Borrowed(line);
        }
        let mut l = line.clone();
        l.width = px / scale;
        std::borrow::Cow::Owned(l)
    }

    /// The shortest period, in pixels of the target, of the dashes that the stroke of `path`
    /// through `m` within `lim` is drawn with one by one (see [`StrokeStyle::finest`]). The dashes
    /// of a page are counted by the rows of pixels they cross, which is what they take to draw:
    /// while they are few for the pixels it has, every one is drawn. Past that, each stroke is
    /// coarser than the one before by as much as they have gone past it. Only dashes that come
    /// closer than a pixel apart are counted at all: those are what take more rows than the stroke
    /// has pixels, and their tone is what a pixel shows of them. Dashes that come a pixel apart or
    /// more are each seen and are always drawn one by one. So no page takes much longer for its
    /// dashes than for painting what they cover, however many it asks for, and it always looks
    /// the same. A stroke that is not drawn dash by dash counts for nothing.
    pub(crate) fn dash_finest(&mut self, path: &Path, m: &Matrix, lim: IRect) -> f64 {
        if self.t.gs.line.dash.is_empty() {
            return FINEST_DASHES;
        }
        let px = self.os * self.dev;
        let line = Self::line_for(&self.t.gs.line, m, px);
        let rows = dash_rows(path, &line, m, lim) / px;
        let period = line.dash_period() * m.mean_scale();
        if !(rows > 0.0) {
            return FINEST_DASHES;
        }
        if line.dash_pitch() * m.min_scale() >= px {
            if let Some(t) = self.t.canvas.tape() {
                t.toil((rows * DASH_WORK) as u64);
            }
            return FINEST_DASHES;
        }
        let r = self.t.canvas.rect();
        let room = (r.width() as f64 * r.height() as f64 / (px * px)).max(DASH_ROOM);
        let add = (rows / room * DASH_UNIT).ceil() as u64;
        let before = self.dashes.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_add(add))).unwrap_or(0);
        let over = before.saturating_add(add) as f64 / DASH_UNIT - DASH_ROWS;
        let finest = if over <= 0.0 {
            FINEST_DASHES
        } else if self.beside || self.fleeted || self.unit {
            // Out of order nobody knows how many came before: the page is run again, in order, and
            // nothing of this stroke is kept.
            self.lose();
            f64::INFINITY
        } else {
            FINEST_DASHES * px * (over / DASH_ROWS_TWICE).min(64.0).exp2()
        };
        if period < finest {
            let _ = self.dashes.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_sub(add)));
        } else if let Some(t) = self.t.canvas.tape() {
            t.toil((rows * DASH_WORK) as u64);
        }
        finest
    }

    pub fn set_resources(&mut self, res: Option<Arc<Dict>>) {
        self.res = res;
    }

    // ------------------------------------------------------------ resources

    fn lookup(&mut self, cat: Cat, name: &Name) -> Res {
        let ptr = self.res.as_ref().map(|r| Arc::as_ptr(r) as usize).unwrap_or(0);
        let key = (ptr, cat, name.clone());
        if let Some(r) = self.res_cache.get(&key) {
            return r.clone();
        }
        let Some(res) = self.res.clone() else { return Res::Missing };
        // The cache is keyed by address: keep the dictionary alive.
        self.res_keep.entry(ptr).or_insert_with(|| res.clone());
        let raw = self.doc.key_dict(&res, cat.key()).and_then(|d| d.get(name.as_bytes()).cloned());
        let r = match raw {
            None => Res::Missing,
            Some(o) => {
                let r = self.load(cat, &o, &res);
                // Loading may take long and much room: a file can name a new one each time.
                self.clock();
                r
            }
        };
        if self.res_cache.len() >= MAX_RES_CACHE {
            self.res_cache.clear();
        }
        self.res_cache.insert(key, r.clone());
        r
    }

    fn load(&mut self, cat: Cat, raw: &Object, res: &Arc<Dict>) -> Res {
        let doc = self.doc;
        let o = doc.resolve(raw);
        match cat {
            Cat::ColorSpace => ColorSpace::load(doc, &o, Some(res)).map(Res::Cs).unwrap_or(Res::Missing),
            Cat::ExtGState => match o.as_dict() {
                Some(d) => Res::ExtG(Arc::new(self.load_extg(d))),
                None => Res::Missing,
            },
            Cat::XObject => match &o {
                Object::Stream(s) => {
                    if doc.resolve_key(&s.dict, b"Subtype").as_name() == Some(b"Image") {
                        Res::Image(s.clone())
                    } else {
                        Res::Form(self.form(s))
                    }
                }
                _ => Res::Missing,
            },
            Cat::Pattern => self.load_pattern(&o, res).map(|p| Res::Pattern(Arc::new(p))).unwrap_or(Res::Missing),
            Cat::Shading => Shading::load(doc, &o, Some(res)).map(|s| Res::Shading(Arc::new(s))).unwrap_or(Res::Missing),
            Cat::Properties => Res::Props(raw.clone()),
            Cat::Font => self.font(raw).map(Res::Font).unwrap_or(Res::Missing),
        }
    }

    /// The runnable form of a stream, cached by object number.
    pub fn form(&mut self, s: &Arc<Stream>) -> Arc<Form> {
        if s.id.num != 0 {
            if let Some(f) = self.cache.forms.get(&s.id) {
                return f.clone();
            }
        }
        let doc = self.doc;
        let d = &s.dict;
        let heavy = exec::heavy(doc, std::slice::from_ref(s)).then(|| s.clone());
        let content: Arc<[u8]> = if heavy.is_some() { Arc::from(&[][..]) } else { Arc::from(doc.stream_bytes(s)) };
        let matrix = doc.key_nums(d, b"Matrix").and_then(|v| Matrix::from_slice(&v)).unwrap_or(Matrix::IDENTITY);
        let bbox = doc.key_nums(d, b"BBox").filter(|v| v.len() >= 4).map(|v| rect_of(&v)).unwrap_or(Rect::INFINITE);
        let group = doc.key_dict(d, b"Group").filter(|g| doc.resolve_key(g, b"S").as_name() == Some(b"Transparency")).map(|g| {
            let cs = doc.resolve_key(&g, b"CS");
            Group {
                isolated: doc.resolve_key(&g, b"I").as_bool().unwrap_or(false),
                knockout: doc.resolve_key(&g, b"K").as_bool().unwrap_or(false),
                cs: if cs.is_null() { None } else { ColorSpace::load(doc, &cs, None) },
            }
        });
        let f = Arc::new(Form {
            key: self.cache.fresh_key(),
            content,
            heavy,
            resources: doc.key_dict(d, b"Resources"),
            matrix,
            bbox,
            group,
            oc: d.get(b"OC").cloned(),
        });
        if s.id.num != 0 {
            self.cache.bytes += f.content.len() + 256;
            self.cache.trim();
            self.cache.forms.insert(s.id, f.clone());
        }
        f
    }

    fn load_pattern(&mut self, o: &Object, res: &Arc<Dict>) -> Option<Pattern> {
        let doc = self.doc;
        let d = match o {
            Object::Stream(s) => &s.dict,
            Object::Dict(d) => &**d,
            _ => return None,
        };
        let matrix = doc.key_nums(d, b"Matrix").and_then(|v| Matrix::from_slice(&v)).unwrap_or(Matrix::IDENTITY);
        match doc.key_int(d, b"PatternType") {
            Some(2) => {
                let shading = Shading::load(doc, &doc.resolve_key(d, b"Shading"), Some(res))?;
                Some(Pattern::Shading { shading: Arc::new(shading), matrix })
            }
            _ => {
                let Object::Stream(s) = o else { return None };
                let form = self.form(s);
                Some(Pattern::Tiling(Tiling {
                    form,
                    paint_type: doc.key_int(d, b"PaintType").unwrap_or(1),
                    xstep: doc.key_num(d, b"XStep").unwrap_or(0.0),
                    ystep: doc.key_num(d, b"YStep").unwrap_or(0.0),
                }))
            }
        }
    }

    fn load_extg(&mut self, d: &Dict) -> ExtG {
        let doc = self.doc;
        let mut g = ExtG { width: doc.key_num(d, b"LW"), miter: doc.key_num(d, b"ML"), ..Default::default() };
        g.cap = doc.key_int(d, b"LC").map(cap_of);
        g.join = doc.key_int(d, b"LJ").map(join_of);
        if let Some(a) = doc.resolve_key(d, b"D").as_array() {
            if a.len() >= 2 {
                if let Some(pat) = doc.nums(&a[0]) {
                    g.dash = Some((Arc::from(pat), num(&doc.resolve(&a[1]))));
                }
            }
        }
        g.fill_alpha = doc.key_num(d, b"ca").map(|v| v.clamp(0.0, 1.0) as f32);
        g.stroke_alpha = doc.key_num(d, b"CA").map(|v| v.clamp(0.0, 1.0) as f32);
        let bm = doc.resolve_key(d, b"BM");
        if let Some(n) = bm.as_name() {
            g.blend = Some(Blend::from_name(n));
        } else if let Some(a) = bm.as_array() {
            // The first mode the reader knows.
            g.blend = Some(a.iter().take(32).find_map(|o| doc.resolve(o).as_name().and_then(Blend::known)).unwrap_or(Blend::Normal));
        }
        if let Some(a) = doc.resolve_key(d, b"Font").as_array() {
            if a.len() >= 2 {
                if let Some(f) = self.font(&a[0]) {
                    g.font = Some((f, num(&doc.resolve(&a[1]))));
                }
            }
        }
        let sm = doc.resolve_key(d, b"SMask");
        if sm.as_name().is_some() {
            g.smask = Some(None);
        } else if let Some(m) = sm.as_dict() {
            g.smask = Some(self.load_mask(m));
        }
        g
    }

    fn load_mask(&mut self, m: &Dict) -> Option<Arc<MaskSpec>> {
        let doc = self.doc;
        let Object::Stream(s) = doc.resolve_key(m, b"G") else { return None };
        let form = self.form(&s);
        let luminosity = doc.resolve_key(m, b"S").as_name() == Some(b"Luminosity");
        let group = form.group.as_ref().and_then(|g| g.cs.clone());
        let backdrop = match (doc.key_nums(m, b"BC"), group) {
            (Some(bc), group) => {
                let c: Vec<f32> = bc.iter().map(|v| *v as f32).collect();
                group.unwrap_or_else(|| ColorSpace::device(c.len())).to_rgb(&c)
            }
            // Without /BC every component is zero, which in a subtractive space is no ink at
            // all: that, and not black, is what readers take.
            (None, Some(cs)) => cs.to_rgb(&[0.0; MAX_ARITY][..cs.ncomp().min(MAX_ARITY)]),
            (None, None) => [0.0; 3],
        };
        let tr = doc.resolve_key(m, b"TR");
        let transfer = if tr.is_null() || tr.as_name().is_some() { None } else { Function::load(doc, &tr) };
        Some(Arc::new(MaskSpec { form, luminosity, backdrop, transfer }))
    }

    // ------------------------------------------------------------ running

    /// Runs a content stream in the current state.
    pub fn run(&mut self, data: &[u8]) {
        if self.sink.is_some() {
            return self.run_text(data);
        }
        self.fonts_ahead(data);
        let mut lx = ContentLexer::new(data);
        let mut st: Vec<Object> = Vec::with_capacity(16);
        let mut at = 0;
        while let Some(op) = lx.next_op(&mut st) {
            self.ops += 1;
            // Every so many operators, and after one whose operands went on for very long.
            if self.ops & 0x3ff == 0 || lx.pos - at > FAR {
                self.clock();
            }
            if self.stopped {
                break;
            }
            self.op(op, &st, &mut lx);
            st.clear();
            at = lx.pos;
        }
    }

    fn hidden(&self) -> bool {
        self.t.hidden > 0
    }

    fn op(&mut self, op: &[u8], st: &[Object], lx: &mut ContentLexer<'_>) {
        if !self.lazy.is_empty() && !matches!(op, b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re" | b"S" | b"s") {
            self.weave();
        }
        match op {
            // ---- graphics state
            b"q" => {
                if self.t.saved.len() >= MAX_SAVED {
                    self.t.unsaved += 1;
                } else {
                    self.t.saved.push(self.t.gs.clone());
                }
            }
            b"Q" => {
                if self.t.unsaved > 0 {
                    self.t.unsaved -= 1;
                } else if self.t.saved.len() > self.t.floor {
                    self.t.gs = self.t.saved.pop().unwrap();
                }
            }
            b"cm" => {
                if let Some(m) = Matrix::from_slice(&args::<6>(st)) {
                    self.t.gs.ctm = m.then(&self.t.gs.ctm);
                }
            }
            b"w" => self.t.gs.line.width = args::<1>(st)[0],
            b"J" => self.t.gs.line.cap = cap_of(args::<1>(st)[0] as i64),
            b"j" => self.t.gs.line.join = join_of(args::<1>(st)[0] as i64),
            b"M" => self.t.gs.line.miter_limit = args::<1>(st)[0],
            b"d" => {
                if st.len() >= 2 {
                    if let Some(a) = st[st.len() - 2].as_array() {
                        let pat: Vec<f64> = a.iter().map(num).collect();
                        self.t.gs.line.dash = Arc::from(pat);
                        self.t.gs.line.dash_phase = num(&st[st.len() - 1]);
                    }
                }
            }
            b"ri" | b"i" => {}
            b"gs" => {
                if let Some(Object::Name(n)) = st.last() {
                    if let Res::ExtG(g) = self.lookup(Cat::ExtGState, n) {
                        self.apply_extg(&g);
                    }
                }
            }

            // ---- paths
            b"m" => {
                let [x, y] = args::<2>(st);
                self.t.path.move_to(x, y);
            }
            b"l" => {
                let [x, y] = args::<2>(st);
                self.t.path.line_to(x, y);
            }
            b"c" => {
                let [a, b, c, d, e, f] = args::<6>(st);
                self.t.path.cubic_to(a, b, c, d, e, f);
            }
            b"v" => {
                let [c, d, e, f] = args::<4>(st);
                let p = self.t.path.current().unwrap_or(h1_core::geom::Point::new(c, d));
                self.t.path.cubic_to(p.x, p.y, c, d, e, f);
            }
            b"y" => {
                let [a, b, e, f] = args::<4>(st);
                self.t.path.cubic_to(a, b, e, f, e, f);
            }
            b"h" => self.t.path.close(),
            b"re" => {
                let [x, y, w, h] = args::<4>(st);
                self.t.path.rect(x, y, w, h);
            }

            // ---- painting
            b"S" => self.paint_path(None, true, false),
            b"s" => self.paint_path(None, true, true),
            b"f" | b"F" => self.paint_path(Some(FillRule::NonZero), false, false),
            b"f*" => self.paint_path(Some(FillRule::EvenOdd), false, false),
            b"B" => self.paint_path(Some(FillRule::NonZero), true, false),
            b"B*" => self.paint_path(Some(FillRule::EvenOdd), true, false),
            b"b" => self.paint_path(Some(FillRule::NonZero), true, true),
            b"b*" => self.paint_path(Some(FillRule::EvenOdd), true, true),
            b"n" => self.paint_path(None, false, false),
            b"W" => self.t.pending_clip = Some(FillRule::NonZero),
            b"W*" => self.t.pending_clip = Some(FillRule::EvenOdd),

            // ---- colour
            b"g" | b"G" => {
                let v = args::<1>(st)[0] as f32;
                self.set_color(op == b"G", self.gray.clone(), &[v]);
            }
            b"rg" | b"RG" => {
                let v = args::<3>(st).map(|x| x as f32);
                self.set_color(op == b"RG", self.rgb.clone(), &v);
            }
            b"k" | b"K" => {
                let v = args::<4>(st).map(|x| x as f32);
                self.set_color(op == b"K", self.cmyk.clone(), &v);
            }
            b"cs" | b"CS" => {
                if let Some(Object::Name(n)) = st.last() {
                    let cs = match n.as_bytes() {
                        b"DeviceGray" | b"G" => Some(self.gray.clone()),
                        b"DeviceRGB" | b"RGB" => Some(self.rgb.clone()),
                        b"DeviceCMYK" | b"CMYK" => Some(self.cmyk.clone()),
                        b"Pattern" => Some(Arc::new(ColorSpace::Pattern(None))),
                        _ => match self.lookup(Cat::ColorSpace, n) {
                            Res::Cs(c) => Some(c),
                            _ => None,
                        },
                    };
                    if let Some(cs) = cs {
                        let mut init = [0.0f32; 32];
                        let k = cs.ncomp().min(32);
                        cs.initial(&mut init[..k]);
                        self.set_color(op == b"CS", cs, &init[..k]);
                    }
                }
            }
            b"sc" | b"scn" | b"SC" | b"SCN" => self.op_color(st, op[0] == b'S'),

            // ---- objects
            b"Do" => {
                if let Some(Object::Name(n)) = st.last() {
                    match self.lookup(Cat::XObject, n) {
                        Res::Form(f) => {
                            if !self.hidden() && f.oc.as_ref().is_none_or(|o| self.layers.visible(self.doc, o)) {
                                self.do_form(&f, false);
                            }
                        }
                        Res::Image(s) => {
                            if !self.hidden() && s.dict.get(b"OC").is_none_or(|o| self.layers.visible(self.doc, o)) {
                                self.images_ahead(&s, lx);
                                self.do_image(&s);
                            }
                        }
                        _ => {}
                    }
                }
            }
            b"sh" => {
                if let Some(Object::Name(n)) = st.last() {
                    if let Res::Shading(s) = self.lookup(Cat::Shading, n) {
                        self.do_shading(&s);
                    }
                }
            }
            b"BI" => {
                let dict = lx.inline_dict();
                self.do_inline_image(dict, lx);
            }

            // ---- marked content
            b"BMC" => self.push_mark(false),
            b"BDC" => {
                let mut hide = false;
                if st.len() >= 2 && st[st.len() - 2].as_name() == Some(b"OC") {
                    let props = match &st[st.len() - 1] {
                        Object::Name(n) => match self.lookup(Cat::Properties, n) {
                            Res::Props(o) => Some(o),
                            _ => None,
                        },
                        other => Some(other.clone()),
                    };
                    if let Some(p) = props {
                        hide = !self.layers.visible(self.doc, &p);
                    }
                }
                self.push_mark(hide);
            }
            b"EMC" => {
                if let Some(h) = self.t.marks.pop() {
                    if h {
                        self.t.hidden -= 1;
                    }
                }
            }
            _ => self.text_op(op, st),
        }
    }

    fn push_mark(&mut self, hide: bool) {
        if self.t.marks.len() < 1 << 16 {
            self.t.marks.push(hide);
            if hide {
                self.t.hidden += 1;
            }
        }
    }

    fn apply_extg(&mut self, g: &ExtG) {
        let gs = &mut self.t.gs;
        if let Some(w) = g.width {
            gs.line.width = w;
        }
        if let Some(c) = g.cap {
            gs.line.cap = c;
        }
        if let Some(j) = g.join {
            gs.line.join = j;
        }
        if let Some(m) = g.miter {
            gs.line.miter_limit = m;
        }
        if let Some((d, ph)) = &g.dash {
            gs.line.dash = d.clone();
            gs.line.dash_phase = *ph;
        }
        if let Some(a) = g.fill_alpha {
            gs.fill_alpha = a;
        }
        if let Some(a) = g.stroke_alpha {
            gs.stroke_alpha = a;
        }
        if let Some(b) = g.blend {
            gs.blend = b;
        }
        if let Some((f, size)) = &g.font {
            gs.text.font = Some(f.clone());
            gs.text.size = *size;
        }
        if let Some(m) = &g.smask {
            gs.smask = match m {
                None => None,
                Some(spec) => {
                    // The mask covers what the clip lets through now, within the mask form itself.
                    let reach = gs.clip.rect.intersect(&self.t.canvas.rect());
                    let mut rect = reach;
                    let fm = spec.form.matrix.then(&gs.ctm);
                    if spec.form.bbox.x0.is_finite() && fm.is_finite() {
                        rect = rect.intersect(&IRect::covering(&fm.transform_rect(&spec.form.bbox)));
                    }
                    if rect.is_empty() {
                        rect = IRect::EMPTY;
                    }
                    let whole = rect == reach;
                    // One that was all there was to reach may have been found to be no mask at all.
                    let same = |m: &&Arc<MaskState>| Arc::ptr_eq(&m.spec, spec) && m.ctm == gs.ctm && m.rect.intersect(&rect) == rect && (whole || !m.whole);
                    // Within its own form a mask counts for nothing (see `render_mask`).
                    let known = if self.active.contains(&spec.form.key) { None } else { self.masks.iter().find(same) };
                    Some(known.cloned().unwrap_or_else(|| Arc::new(MaskState { spec: spec.clone(), ctm: gs.ctm, rect, whole, done: OnceLock::new() })))
                }
            };
        }
    }

    // ------------------------------------------------------------ colour

    fn set_color(&mut self, stroke: bool, cs: Arc<ColorSpace>, comps: &[f32]) {
        if self.t.no_color {
            return;
        }
        let rgb = cs.to_rgb(comps);
        let p = if stroke { &mut self.t.gs.stroke } else { &mut self.t.gs.fill };
        p.cs = cs;
        p.rgb = rgb;
        p.pattern = None;
    }

    /// The colour `v` of the red, green and blue of the device.
    #[inline]
    fn set_rgb(&mut self, stroke: bool, v: &[f32; 3]) {
        let p = if stroke { &mut self.t.gs.stroke } else { &mut self.t.gs.fill };
        // From one to the next only the numbers change.
        if !self.t.no_color && p.pattern.is_none() && Arc::ptr_eq(&p.cs, &self.rgb) {
            p.rgb = self.rgb.to_rgb(v);
        } else {
            self.set_color(stroke, self.rgb.clone(), v);
        }
    }

    fn op_color(&mut self, st: &[Object], stroke: bool) {
        if self.t.no_color {
            return;
        }
        let cs = if stroke { self.t.gs.stroke.cs.clone() } else { self.t.gs.fill.cs.clone() };
        let mut comps = [0.0f32; 32];
        let mut k = 0;
        for o in st.iter() {
            if matches!(o, Object::Int(_) | Object::Real(_)) && k < 32 {
                comps[k] = num(o) as f32;
                k += 1;
            }
        }
        match &*cs {
            ColorSpace::Pattern(under) => {
                let Some(Object::Name(n)) = st.last() else { return };
                let pat = match self.lookup(Cat::Pattern, n) {
                    Res::Pattern(p) => Some(p),
                    _ => None,
                };
                let rgb = match under {
                    Some(u) => u.to_rgb(&comps[..k]),
                    None => [0.0; 3],
                };
                let p = if stroke { &mut self.t.gs.stroke } else { &mut self.t.gs.fill };
                p.rgb = rgb;
                // An unusable pattern paints nothing.
                p.pattern = Some(pat.unwrap_or_else(|| {
                    Arc::new(Pattern::Tiling(Tiling {
                        form: Arc::new(Form { key: 0, content: Arc::from(&[][..]), heavy: None, resources: None, matrix: Matrix::IDENTITY, bbox: Rect::EMPTY, group: None, oc: None }),
                        paint_type: 1,
                        xstep: 0.0,
                        ystep: 0.0,
                    }))
                }));
            }
            _ => {
                let rgb = cs.to_rgb(&comps[..k]);
                let p = if stroke { &mut self.t.gs.stroke } else { &mut self.t.gs.fill };
                p.rgb = rgb;
                p.pattern = None;
            }
        }
    }

    // ------------------------------------------------------------ painting

    /// The area paint can reach right now.
    fn reach(&self) -> IRect {
        let r = self.t.gs.clip.rect.intersect(&self.t.canvas.rect());
        if r.is_empty() { IRect::EMPTY } else { r }
    }

    /// Paints the path, clips with it, or both. Its shape may take longer alone than there is for
    /// the page: what makes it stops short when the time is out, and the page stops there.
    fn paint_path(&mut self, fill: Option<FillRule>, stroke: bool, close: bool) {
        let within = h1_core::sys::limit(self.deadline);
        self.paint_whole_path(fill, stroke, close);
        if within.passed() {
            self.stopped = true;
        }
    }

    fn paint_whole_path(&mut self, fill: Option<FillRule>, stroke: bool, close: bool) {
        if close {
            self.t.path.close();
        }
        let lim = self.reach();
        if !self.lazy.is_empty() {
            if fill.is_none() && stroke && self.t.pending_clip.is_none() && self.stroke_later(lim) {
                return;
            }
            self.weave();
        }
        if !lim.is_empty() && !self.t.path.is_empty() && !self.hidden() {
            let how = if fill.is_some() && stroke { self.together(&self.t.gs.ctm) } else { Together::Apart };
            let both = if how == Together::Group { self.begin_both(self.inked(&self.t.path, &self.t.gs.ctm, lim)) } else { None };
            let lim = if both.is_some() { self.reach() } else { lim };
            let mut under = None;
            if let Some(rule) = fill.filter(|_| stroke || !self.fill_tiny(lim)) {
                // A stroke painted after it, apart, takes nothing from a fill that covers the clip.
                let path = std::mem::take(&mut self.t.path);
                let cov = self.fill_cover(&path, rule, lim, !stroke || how == Together::Apart);
                self.t.path = path;
                if let Some(cov) = cov {
                    let _p = h1_core::prof!("fill.paint");
                    if how == Together::Under {
                        under = Some(cov);
                    } else {
                        self.paint(cov, false, 1.0);
                    }
                }
            }
            if stroke && !(fill.is_none() && self.path_dot()) && !self.stroke_misses(lim) && !self.stroke_hair(lim) {
                let mut finest = FINEST_DASHES;
                if !self.t.gs.line.dash.is_empty() {
                    self.clock();
                    let (path, ctm) = (std::mem::take(&mut self.t.path), self.t.gs.ctm);
                    finest = self.dash_finest(&path, &ctm, lim);
                    self.t.path = path;
                }
                let (cov, tint) = {
                    let _p = h1_core::prof!("stroke.raster");
                    self.raster.begin(lim);
                    let mut line = Self::line_for(&self.t.gs.line, &self.t.gs.ctm, self.os * self.dev);
                    if finest > line.finest {
                        line.to_mut().finest = finest;
                    }
                    if dashes_many(&self.t.path, &line, &self.t.gs.ctm, lim) {
                        (Mask::Cov(stroke_parts(&self.t.path, &line, &self.t.gs.ctm, &mut self.raster, lim)), 1.0)
                    } else {
                        let tint = stroke_into(&self.t.path, &line, &self.t.gs.ctm, &mut self.raster);
                        (self.mask(FillRule::NonZero), tint)
                    }
                };
                let _p = h1_core::prof!("stroke.paint");
                match under.take() {
                    Some(fill) => self.paint_both(fill, cov, tint as f32),
                    None => self.paint(cov, true, tint as f32),
                }
            }
            if let Some(fill) = under {
                self.paint(fill, false, 1.0);
            }
            if let Some(b) = both {
                self.end_both(b);
            }
        }
        if let Some(rule) = self.t.pending_clip.take() {
            let _p = h1_core::prof!("clip.push");
            if lim.is_empty() || self.t.path.is_empty() {
                // An empty path clips everything away.
                if self.t.path.is_empty() {
                    self.t.gs.clip = Clip::rect(IRect::EMPTY);
                }
            } else if let Some(clip) = self.t.gs.clip.intersect_path(&self.t.path, &self.t.gs.ctm, rule, lim) {
                self.t.gs.clip = clip;
            } else {
                self.raster.begin(lim);
                self.t.path.fill_into(&self.t.gs.ctm, &mut self.raster);
                let cov = self.raster.finish(rule);
                self.t.gs.clip = self.t.gs.clip.intersect(cov);
            }
        }
        self.t.path.clear();
    }

    /// What `path` covers within `lim` when filled, to paint with the fill of the state; nothing if
    /// it has been painted here already. `alone`: no stroke goes with it as one object.
    ///
    /// What covers all that a clip lets through, whatever its outline, paints the clip itself: under
    /// a nest of clips there are no samples of its own to meet with theirs, and under one clip it is
    /// the rectangle of the clip.
    pub(crate) fn fill_cover(&mut self, path: &Path, rule: FillRule, lim: IRect, alone: bool) -> Option<Mask> {
        let ctm = self.t.gs.ctm;
        let full = alone && !self.t.gs.clip.is_rect() && {
            let within = Rect::new(lim.x0 as f64 + 2e-7, lim.y0 as f64 + 2e-7, lim.x1 as f64 - 2e-7, lim.y1 as f64 - 2e-7);
            path.covers(&ctm, rule, &within)
        };
        if full && self.t.gs.clip.is_nested() {
            let _p = h1_core::prof!("fill.paint");
            self.paint_clip(lim);
            return None;
        }
        let _p = h1_core::prof!("fill.raster");
        self.raster.begin(lim);
        if full && path.as_rect().is_none_or(|_| !ctm.is_rectilinear()) {
            let (x0, y0, x1, y1) = (lim.x0 as f64, lim.y0 as f64, lim.x1 as f64, lim.y1 as f64);
            self.raster.polygon(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]]);
        } else {
            let _p = h1_core::prof!("fill.flatten");
            path.fill_into(&ctm, &mut self.raster);
            self.raster.close();
        }
        Some(self.mask(rule))
    }

    /// Whether the stroke of the path is sure to leave no ink within `lim`, under a clip that is not
    /// a rectangle: paint there costs what the clip does, even paint that falls all outside it, as
    /// the line around something that covers it does.
    fn stroke_misses(&self, lim: IRect) -> bool {
        if self.t.gs.clip.is_rect() {
            return false;
        }
        let (line, m) = (&self.t.gs.line, &self.t.gs.ctm);
        // As far as joins and caps can go from the outline, and the pixels that touch them.
        let half = if line.width > 0.0 { line.width * 0.5 * m.max_scale() } else { 0.5 };
        let reach = half * line.miter_limit.max(1.5) + 2.0;
        self.t.path.misses(m, &lim.to_rect(), reach)
    }

    /// Lays the stroke of the path as a speck if it is one line, no more than a dot, or a point
    /// that is closed.
    fn path_dot(&mut self) -> bool {
        let p = &self.t.path;
        match p.verbs[..] {
            [Verb::Move, Verb::Line] => self.stroke_dot(p.pts[0], p.pts[1]),
            [Verb::Move, Verb::Close] => self.stroke_dot(p.pts[0], p.pts[0]),
            _ => false,
        }
    }

    /// The pixels within `lim` that filling and stroking `path` can touch.
    pub(crate) fn inked(&self, path: &Path, m: &Matrix, lim: IRect) -> IRect {
        let b = m.transform_rect(&path.bounds());
        let line = &self.t.gs.line;
        let half = if line.width > 0.0 { line.width * 0.5 * m.max_scale() } else { 0.5 };
        let grow = half * line.miter_limit.max(1.5) + 2.0;
        if !(b.x0.is_finite() && b.y0.is_finite() && b.x1.is_finite() && b.y1.is_finite() && grow.is_finite()) {
            return lim;
        }
        let r = IRect::covering(&Rect::new(b.x0 - grow, b.y0 - grow, b.x1 + grow, b.y1 + grow)).intersect(&lim);
        if r.is_empty() { IRect::EMPTY } else { r }
    }

    /// A path filled and stroked at once is one object (ISO 32000-2, 11.7.4.4): where the two overlap only
    /// the stroke shows, as in a knockout group that is not isolated. How to paint them so, with lines
    /// drawn under the matrix `m`.
    pub(crate) fn together(&self, m: &Matrix) -> Together {
        let gs = &self.t.gs;
        let plain = gs.blend == Blend::Normal && gs.smask.is_none();
        // A stroke that hides what is under it does so painted after the fill, and in a knockout
        // group whatever is painted later does. Lines too thin to see are not worth more either.
        if gs.stroke_alpha >= 1.0 && plain || self.t.canvas.in_knockout() || gs.line.width > 0.0 && gs.line.width * m.max_scale() <= lod::HAIR {
            Together::Apart
        } else if plain && gs.fill.pattern.is_none() && gs.stroke.pattern.is_none() {
            Together::Under
        } else {
            Together::Group
        }
    }

    /// Paints the masks of a fill and its stroke, both of plain colour, as one object.
    pub(crate) fn paint_both(&mut self, fill: Mask, stroke: Mask, scale: f32) {
        let gs = &self.t.gs;
        let pf = Paint { src: Source::Solid(gs.fill.rgb), alpha: gs.fill_alpha, blend: Blend::Normal, smask: None };
        let ps = Paint { src: Source::Solid(gs.stroke.rgb), alpha: gs.stroke_alpha * scale, blend: Blend::Normal, smask: None };
        self.t.canvas.fill_both(fill, stroke, &self.t.gs.clip, &pf, &ps);
    }

    /// Opens over `rect` the group a fill and its stroke are painted in as one object;
    /// [`Interp::end_both`] closes it.
    pub(crate) fn begin_both(&mut self, rect: IRect) -> Option<Both> {
        if rect.is_empty() {
            return None;
        }
        let mask = self.current_mask();
        self.t.canvas.push_group(rect, false, true, false);
        let gs = &mut self.t.gs;
        let clip = std::mem::replace(&mut gs.clip, Clip::rect(rect));
        Some(Both { clip, smask: gs.smask.take(), mask })
    }

    pub(crate) fn end_both(&mut self, b: Both) {
        self.t.canvas.pop_group(&b.clip, 1.0, Blend::Normal, b.mask.as_ref());
        self.t.gs.clip = b.clip;
        self.t.gs.smask = b.smask;
    }

    /// What has been added to the rasteriser, as a mask to paint: an outline to rasterise later
    /// when the target records its paint, coverage otherwise.
    pub(crate) fn mask(&mut self, rule: FillRule) -> Mask {
        if self.t.canvas.taping() {
            match self.raster.finish_shape(rule) {
                Some(s) => Mask::Shape(s),
                None => Mask::empty(),
            }
        } else {
            Mask::Cov(self.raster.finish(rule))
        }
    }

    /// Paints the whole current clip region with the fill colour or pattern of the state.
    fn paint_clip(&mut self, region: IRect) {
        let (rgb, pattern, alpha) = {
            let gs = &self.t.gs;
            (gs.fill.rgb, gs.fill.pattern.clone(), gs.fill_alpha)
        };
        let mask = self.current_mask();
        let blend = self.t.gs.blend;
        match pattern {
            None => {
                let p = Paint { src: Source::Solid(rgb), alpha, blend, smask: mask.as_ref() };
                self.t.canvas.fill_clip(&self.t.gs.clip, &p);
            }
            Some(pat) => {
                if let Some(sh) = self.pattern_shader(&pat, rgb, region) {
                    let p = Paint { src: Source::of(&sh), alpha, blend, smask: mask.as_ref() };
                    self.t.canvas.fill_clip(&self.t.gs.clip, &p);
                }
            }
        }
    }

    /// Whether what is painted with the fill colour of the state, or with that for strokes, can be
    /// left for the canvas to work out: it records, and the colour is a plain one, which needs not
    /// know where the shape is.
    pub(crate) fn leaves_for_later(&self, stroke: bool) -> bool {
        let gs = &self.t.gs;
        self.t.canvas.taping() && if stroke { &gs.stroke } else { &gs.fill }.pattern.is_none()
    }

    /// Paints with the fill colour of the state, or with that for strokes, letters whose shape is
    /// still to be worked out. Only while [`Interp::leaves_for_later`].
    pub(crate) fn paint_later(&mut self, later: h1_core::later::Later, stroke: bool) {
        let gs = &self.t.gs;
        let (rgb, alpha) = if stroke { (gs.stroke.rgb, gs.stroke_alpha) } else { (gs.fill.rgb, gs.fill_alpha) };
        let mask = self.current_mask();
        let p = Paint { src: Source::Solid(rgb), alpha, blend: self.t.gs.blend, smask: mask.as_ref() };
        self.t.canvas.fill_later(later, &self.t.gs.clip, &p);
    }

    /// Paints a mask with the fill or stroke colour of the state.
    pub fn paint(&mut self, cov: Mask, stroke: bool, scale: f32) {
        if cov.is_empty() {
            return;
        }
        let (rgb, pattern, alpha) = {
            let gs = &self.t.gs;
            let p = if stroke { &gs.stroke } else { &gs.fill };
            (p.rgb, p.pattern.clone(), if stroke { gs.stroke_alpha } else { gs.fill_alpha } * scale)
        };
        let mask = self.current_mask();
        let blend = self.t.gs.blend;
        match pattern {
            None => {
                let p = Paint { src: Source::Solid(rgb), alpha, blend, smask: mask.as_ref() };
                self.t.canvas.fill_mask(cov, &self.t.gs.clip, &p);
            }
            Some(pat) => {
                let region = cov.bounds().intersect(&self.reach());
                if region.is_empty() {
                    return;
                }
                if let Some(sh) = self.pattern_shader(&pat, rgb, region) {
                    let p = Paint { src: Source::of(&sh), alpha, blend, smask: mask.as_ref() };
                    self.t.canvas.fill_mask(cov, &self.t.gs.clip, &p);
                }
            }
        }
    }

    fn do_shading(&mut self, s: &Arc<Shading>) {
        if self.hidden() {
            return;
        }
        self.clock();
        let saved_clip = self.t.gs.clip.clone();
        if let Some(b) = &s.bbox {
            self.clip_user_rect(b);
        }
        let region = self.reach();
        if !region.is_empty() {
            let ctm = self.t.gs.ctm;
            if let Some(sh) = self.shades.shader(s, &ctm, region, false, self.os > 1.0, self.grid.as_ref()) {
                let mask = self.current_mask();
                let p = Paint { src: Source::of(&sh), alpha: self.t.gs.fill_alpha, blend: self.t.gs.blend, smask: mask.as_ref() };
                self.t.canvas.fill_clip(&self.t.gs.clip, &p);
            }
        }
        self.t.gs.clip = saved_clip;
    }

    /// Intersects the clip with a rectangle given in user space.
    fn clip_user_rect(&mut self, r: &Rect) {
        if !r.x0.is_finite() || !r.x1.is_finite() || !r.y0.is_finite() || !r.y1.is_finite() {
            return;
        }
        let lim = self.reach();
        if lim.is_empty() {
            self.t.gs.clip = Clip::rect(IRect::EMPTY);
            return;
        }
        let m = &self.t.gs.ctm;
        if m.is_rectilinear() {
            let d = m.transform_rect(r);
            self.t.gs.clip = self.t.gs.clip.intersect_dev_rect(d, lim);
            return;
        }
        let mut p = Path::new();
        p.rect(r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0);
        if let Some(clip) = self.t.gs.clip.intersect_path(&p, m, FillRule::NonZero, lim) {
            self.t.gs.clip = clip;
            return;
        }
        let pts = [m.apply(r.x0, r.y0), m.apply(r.x1, r.y0), m.apply(r.x1, r.y1), m.apply(r.x0, r.y1)];
        self.raster.begin(lim);
        self.raster.polygon(&[[pts[0].x, pts[0].y], [pts[1].x, pts[1].y], [pts[2].x, pts[2].y], [pts[3].x, pts[3].y]]);
        let cov = self.raster.finish(FillRule::NonZero);
        self.t.gs.clip = self.t.gs.clip.intersect(cov);
    }

    // ------------------------------------------------------------ forms

    /// Runs `f` with a fresh drawing target and gives the target back.
    fn aside(&mut self, canvas: Canvas, gs: GState, no_color: bool, f: impl FnOnce(&mut Self)) -> Canvas {
        let t = Target { canvas, gs, saved: Vec::new(), floor: 0, unsaved: 0, path: Path::new(), pending_clip: None, hidden: 0, marks: Vec::new(), no_color };
        let outer = std::mem::replace(&mut self.t, t);
        let text = self.text_save();
        f(self);
        self.text_restore(text);
        std::mem::replace(&mut self.t, outer).canvas
    }

    /// Runs the content of a form in the current state (matrix and clip
    /// already set up by the caller).
    fn run_form(&mut self, form: &Arc<Form>) {
        if self.depth >= MAX_DEPTH || self.active.contains(&form.key) {
            return;
        }
        let floor = std::mem::replace(&mut self.t.floor, self.t.saved.len());
        let unsaved = std::mem::replace(&mut self.t.unsaved, 0);
        let path = std::mem::take(&mut self.t.path);
        let pending = self.t.pending_clip.take();
        let marks = std::mem::take(&mut self.t.marks);
        let hidden = self.t.hidden;
        let base = std::mem::replace(&mut self.base, self.t.gs.ctm);
        let res = match &form.resources {
            Some(r) => std::mem::replace(&mut self.res, Some(r.clone())),
            None => self.res.clone(),
        };
        let text = self.text_save();
        self.depth += 1;
        self.active.push(form.key);
        match &form.heavy {
            Some(s) if self.beside && self.sink.is_none() => self.run_beside(s),
            Some(s) => {
                let content = self.doc.stream_bytes(s);
                self.run(&content);
            }
            None => {
                let content = form.content.clone();
                self.run(&content);
            }
        }
        self.active.pop();
        self.depth -= 1;
        self.text_restore(text);
        self.res = res;
        self.base = base;
        self.t.hidden = hidden;
        self.t.marks = marks;
        self.t.pending_clip = pending;
        self.t.path = path;
        self.t.saved.truncate(self.t.floor);
        self.t.unsaved = unsaved;
        self.t.floor = floor;
    }

    /// Draws a form XObject. With `force_group` it is painted as an isolated
    /// group whatever its dictionary says (soft masks).
    pub fn do_form(&mut self, form: &Arc<Form>, force_group: bool) {
        if self.depth >= MAX_DEPTH || self.active.contains(&form.key) {
            return;
        }
        if self.sink.is_some() {
            return self.form_text(form);
        }
        let saved = self.t.gs.clone();
        self.t.gs.ctm = form.matrix.then(&saved.ctm);
        if !self.t.gs.ctm.is_finite() {
            self.t.gs = saved;
            return;
        }
        if !force_group && form.group.as_ref().is_some_and(|g| g.isolated && !g.knockout) && (self.draw_cached(form, &saved) || self.draw_fine(form, &saved)) {
            self.t.gs = saved;
            return;
        }
        self.clip_user_rect(&form.bbox);
        let rect = self.reach();
        if rect.is_empty() {
            self.t.gs = saved;
            return;
        }
        let (isolated, knockout) = match &form.group {
            Some(g) => (g.isolated || force_group, g.knockout),
            None => (force_group, false),
        };
        let (alpha, blend) = (saved.fill_alpha, saved.blend);
        // In a knockout group a group is one thing painted, however many it is made of.
        let whole = isolated || knockout || alpha != 1.0 || blend != Blend::Normal || saved.smask.is_some() || self.t.canvas.in_knockout();
        let group = force_group || (form.group.is_some() && whole);
        if group {
            let mask = self.current_mask();
            let clip = self.t.gs.clip.clone();
            self.t.canvas.push_group(rect, isolated, knockout, !isolated && blend != Blend::Normal);
            let gs = &mut self.t.gs;
            gs.clip = Clip::rect(rect);
            gs.fill_alpha = 1.0;
            gs.stroke_alpha = 1.0;
            gs.blend = Blend::Normal;
            gs.smask = None;
            self.run_form(form);
            self.t.canvas.pop_group(&clip, alpha, blend, mask.as_ref());
        } else {
            if form.group.is_some() {
                // The group is painted with the alpha for fills. The one for strokes, if it is
                // another, is not for what the group holds.
                self.t.gs.stroke_alpha = 1.0;
            }
            self.run_form(form);
        }
        self.t.gs = saved;
    }

    // ------------------------------------------------------------ soft masks

    fn current_mask(&mut self) -> Option<Arc<SoftMask>> {
        let ms = self.t.gs.smask.clone()?;
        if let Some(m) = ms.done.get() {
            if m.is_none() {
                // Known to be none: nothing has to ask again.
                self.t.gs.smask = None;
            }
            return m.clone();
        }
        let m = self.render_mask(&ms);
        let drawn = m.is_some();
        // One that lets everything through, wherever paint can get to, is no mask: paint under it
        // is what it is with none, and goes as fast.
        let m = m.filter(|m| !((ms.whole || m.outside >= CLEAR) && m.data.iter().all(|&v| v >= CLEAR)));
        let _ = ms.done.set(m.clone());
        if m.is_none() {
            self.t.gs.smask = None;
        }
        if drawn {
            self.masks.push_back(ms);
            keep_few(&mut self.masks, |m| m.done.get().and_then(Option::as_ref).map_or(0, |m| std::mem::size_of_val(&m.data[..])));
        }
        m
    }

    fn render_mask(&mut self, ms: &MaskState) -> Option<Arc<SoftMask>> {
        let spec = &ms.spec;
        let lum = |c: [f32; 3]| 0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2];
        let transfer = |v: f32| -> f32 {
            match &spec.transfer {
                None => v,
                Some(f) => {
                    let mut out = [0.0f64; 1];
                    f.eval(&[v as f64], &mut out);
                    (out[0] as f32).clamp(0.0, 1.0)
                }
            }
        };
        let outside = transfer(if spec.luminosity { lum(spec.backdrop) } else { 0.0 });
        if self.depth >= MAX_DEPTH || self.active.contains(&spec.form.key) {
            // A mask that needs itself: as if there were none.
            return None;
        }
        let rect = ms.rect;
        if rect.is_empty() {
            return Some(Arc::new(SoftMask { rect: IRect::EMPTY, data: Vec::new(), outside }));
        }
        // The transfer function is sampled once.
        let table: Option<Vec<f32>> = spec.transfer.as_ref().map(|_| (0..=255).map(|i| transfer(i as f32 / 255.0)).collect());
        let apply = |v: f32| -> f32 {
            match &table {
                None => v,
                Some(t) => {
                    let f = v.clamp(0.0, 1.0) * 255.0;
                    let i = (f as usize).min(254);
                    t[i] + (t[i + 1] - t[i]) * (f - i as f32)
                }
            }
        };
        if self.sink.is_none() && !spec.form.group.as_ref().is_some_and(|g| g.knockout) {
            let gs = GState::new(ms.ctm, Clip::rect(rect), &self.gray);
            let data = self.mask_abreast(&spec.form, gs, rect, spec.luminosity.then_some(spec.backdrop), &apply);
            return Some(Arc::new(SoftMask { rect, data, outside }));
        }
        let mut canvas = Canvas::transparent(rect);
        if spec.luminosity {
            let b = spec.backdrop;
            for p in canvas.layers[0].px.chunks_exact_mut(4) {
                p.copy_from_slice(&[b[0], b[1], b[2], 1.0]);
            }
        }
        let gs = GState::new(ms.ctm, Clip::rect(rect), &self.gray);
        let form = spec.form.clone();
        let canvas = self.aside(canvas, gs, false, |me| me.do_form(&form, true));
        let px = &canvas.layers[0].px;
        let data: Vec<f32> = if spec.luminosity {
            px.chunks_exact(4).map(|p| apply(lum([p[0], p[1], p[2]]).clamp(0.0, 1.0))).collect()
        } else {
            px.chunks_exact(4).map(|p| apply(p[3].clamp(0.0, 1.0))).collect()
        };
        Some(Arc::new(SoftMask { rect, data, outside }))
    }

    /// The values of a soft mask over `rect` whose group knocks nothing out. The group is painted
    /// alone, on nothing, as [`Interp::do_form`] paints one, and kept as the paint it is of where
    /// all of it can wait; then it is laid on what the mask has behind it as the values are made,
    /// a few rows at a time, by all the threads. Painted on that backdrop and read afterwards it
    /// gives the same, value for value.
    fn mask_abreast(&mut self, form: &Arc<Form>, gs: GState, rect: IRect, backdrop: Option<[f32; 3]>, apply: &(dyn Fn(f32) -> f32 + Sync)) -> Vec<f32> {
        // What the box of the group leaves of the mask: the group is laid through it.
        let mut through: Option<Clip> = None;
        let mut canvas = self.aside(Canvas::listing(rect), gs, false, |me| {
            me.t.gs.ctm = form.matrix.then(&me.t.gs.ctm);
            if !me.t.gs.ctm.is_finite() {
                return;
            }
            me.clip_user_rect(&form.bbox);
            let lim = me.reach();
            if lim.is_empty() {
                return;
            }
            through = Some(std::mem::replace(&mut me.t.gs.clip, Clip::rect(lim)));
            me.run_form(form);
        });
        let Some(through) = through else {
            return mask_values(rect, IRect::EMPTY, &Alone::Waits(&[]), None, backdrop, apply);
        };
        let lim = through.rect.intersect(&rect);
        let clip = canvas.resolve_clip(&through, lim);
        let fills = canvas.take_listed();
        let group = match &fills {
            Some(fills) => Alone::Waits(fills),
            None => Alone::Painted(&canvas.layers[0]),
        };
        mask_values(rect, lim, &group, clip.as_deref(), backdrop, apply)
    }

    // ------------------------------------------------------------ patterns

    fn pattern_shader(&mut self, pat: &Arc<Pattern>, rgb: [f32; 3], region: IRect) -> Option<Arc<dyn Shader>> {
        match &**pat {
            Pattern::Shading { shading, matrix } => self.shades.shader(shading, &matrix.then(&self.base), region, true, self.os > 1.0, self.grid.as_ref()),
            Pattern::Tiling(t) => self.tiling_shader(t, rgb, region),
        }
    }

    fn tiling_shader(&mut self, t: &Tiling, rgb: [f32; 3], region: IRect) -> Option<Arc<dyn Shader>> {
        let form = &t.form;
        if self.depth >= MAX_DEPTH || self.active.contains(&form.key) || (form.content.is_empty() && form.heavy.is_none()) {
            return None;
        }
        let bbox = form.bbox;
        if !(bbox.x0.is_finite() && bbox.x1.is_finite() && bbox.y0.is_finite() && bbox.y1.is_finite()) || bbox.width() <= 0.0 || bbox.height() <= 0.0 {
            return None;
        }
        let pm = form.matrix.then(&self.base);
        if !pm.is_finite() {
            return None;
        }
        let inv = pm.invert()?;
        let xs = if t.xstep.is_finite() && t.xstep != 0.0 { t.xstep.abs() } else { bbox.width() };
        let ys = if t.ystep.is_finite() && t.ystep != 0.0 { t.ystep.abs() } else { bbox.height() };
        // Tiles that touch the region.
        let r = inv.transform_rect(&region.to_rect());
        let i0 = ((r.x0 - bbox.x1) / xs).ceil();
        let i1 = ((r.x1 - bbox.x0) / xs).floor();
        let j0 = ((r.y0 - bbox.y1) / ys).ceil();
        let j1 = ((r.y1 - bbox.y0) / ys).floor();
        if !(i0.is_finite() && i1.is_finite() && j0.is_finite() && j1.is_finite()) || i1 < i0 || j1 < j0 {
            return None;
        }
        let count = (i1 - i0 + 1.0) * (j1 - j0 + 1.0);
        let dx = {
            let v = pm.apply_vec(xs, 0.0);
            v.x.hypot(v.y)
        };
        let dy = {
            let v = pm.apply_vec(0.0, ys);
            v.x.hypot(v.y)
        };
        let color = if t.paint_type == 2 { Some(rgb) } else { None };
        // Cells drawn one by one keep the sharpness of the page, but where they lie askew to the
        // pixels every shared edge runs through pixels both cells have a part in, and what a cell
        // paints up to its edge is conflated there. A texture of the cell has its edges between
        // texels.
        let askew = !pm.is_rectilinear() && 4.0 * dx.max(dy) <= ASKEW_SIDE;
        // Nor is there a texture fine enough for a very long cell.
        let long = dx.max(dy) > MOST_TEXELS;
        if count <= 4.0 || (dx >= 48.0 && dy >= 48.0 && count <= 4096.0 && !askew) || (long && count <= 16384.0) {
            let tiles = (i0 as i64, i1 as i64, j0 as i64, j1 as i64);
            return self.tiles_direct(form, &pm, xs, ys, tiles, color, region);
        }
        // A texture of one period, finer than the device. A pixel takes whole the texels inside it
        // and of those at its rim the part it covers, as if each were the same all over. A cell
        // that fills with patterns of its own is not: it has detail finer than any texel
        // everywhere, so on its way to the page it is given more of them. One laid inside another
        // texture keeps the usual count, since the texels above it average what it gets wrong.
        let nested = form.resources.as_ref().and_then(|r| self.doc.key_dict(r, b"Pattern")).is_some_and(|d| !d.is_empty());
        let finer = if nested { (NESTED_TEXELS / (self.tiled * self.os * self.dev)).max(4.0) } else { 4.0 };
        let size = |d: f64| -> u32 {
            let want = (finer * d).min(d.max(1024.0)).clamp(128.0, MOST_TEXELS);
            (want.ceil() as u32).next_power_of_two()
        };
        let (tw, th) = (size(dx), size(dy));
        let key = (form.key, tw, th, color.map(|c| c.map(f32::to_bits)).unwrap_or([u32::MAX; 3]));
        let to_tex = Matrix::translate(-bbox.x0, -bbox.y0).then(&Matrix::scale(tw as f64 / xs, th as f64 / ys));
        let tex = match self.cache.textures.get(&key) {
            Some(t) => t.clone(),
            None => {
                let rect = IRect::new(0, 0, tw as i32, th as i32);
                let gs = GState::new(to_tex, Clip::rect(rect), &self.gray);
                // The cells that reach into the period, which are many where the step is short.
                let kx = ((bbox.width() / xs).ceil() as i64 - 1).clamp(0, 4096);
                let ky = ((bbox.height() / ys).ceil() as i64 - 1).clamp(0, 4096 / (kx + 1));
                let form = form.clone();
                let inner = self.tiled * ((tw as f64 / dx) * (th as f64 / dy)).sqrt();
                let tiled = std::mem::replace(&mut self.tiled, inner);
                let canvas = self.aside(Canvas::transparent(rect), gs, color.is_some(), |me| {
                    for j in -ky..=0 {
                        for i in -kx..=0 {
                            let m = Matrix::translate(i as f64 * xs, j as f64 * ys).then(&to_tex);
                            me.run_cell(&form, m, rect, color);
                        }
                    }
                });
                self.tiled = tiled;
                let tex = Arc::new(Tex::new(&canvas.layers[0].px, tw as usize, th as usize, true));
                if !self.stopped {
                    self.cache.bytes += tex.bytes();
                    self.cache.trim();
                    self.cache.textures.insert(key, tex.clone());
                }
                tex
            }
        };
        Some(Arc::new(TexShader::new(tex, inv.then(&to_tex))))
    }

    /// Runs one pattern cell with the given matrix, clipped to its box.
    fn run_cell(&mut self, form: &Arc<Form>, m: Matrix, rect: IRect, color: Option<[f32; 3]>) {
        let mut gs = GState::new(m, Clip::rect(rect), &self.gray);
        if let Some(c) = color {
            gs.fill.rgb = c;
            gs.stroke.rgb = c;
        }
        self.t.gs = gs;
        self.t.saved.clear();
        self.clip_user_rect(&form.bbox);
        if !self.reach().is_empty() {
            self.run_form(form);
        }
    }

    /// Draws the visible tiles straight into a layer over `region`.
    #[allow(clippy::too_many_arguments)]
    fn tiles_direct(&mut self, form: &Arc<Form>, pm: &Matrix, xs: f64, ys: f64, tiles: (i64, i64, i64, i64), color: Option<[f32; 3]>, region: IRect) -> Option<Arc<dyn Shader>> {
        let (i0, i1, j0, j1) = tiles;
        let w = region.width() as usize;
        let h = region.height() as usize;
        // The cells, for as long as each is of paint that can wait (see [`Tiles`]), and the pixels
        // of them all from the first that is not.
        let mut cells = Some(Vec::new());
        let mut acc: Vec<f32> = Vec::new();
        let bbox = form.bbox;
        // Tiles that do not overlap add up; overlapping ones cover each other.
        let additive = bbox.width() <= xs * (1.0 + 1e-9) && bbox.height() <= ys * (1.0 + 1e-9);
        for j in j0..=j1 {
            for i in i0..=i1 {
                if self.stopped {
                    break;
                }
                let m = Matrix::translate(i as f64 * xs, j as f64 * ys).then(pm);
                let tb = IRect::covering(&m.transform_rect(&bbox)).intersect(&region);
                if tb.is_empty() {
                    continue;
                }
                let gs = GState::new(m, Clip::rect(tb), &self.gray);
                let form2 = form.clone();
                let on = if cells.is_some() { Canvas::listing(tb) } else { Canvas::transparent(tb) };
                let mut canvas = self.aside(on, gs, color.is_some(), |me| {
                    let mut gs = GState::new(m, Clip::rect(tb), &me.gray);
                    if let Some(c) = color {
                        gs.fill.rgb = c;
                        gs.stroke.rgb = c;
                    }
                    me.t.gs = gs;
                    me.run_form(&form2);
                });
                // Weight by the part of each pixel inside the cell box.
                self.raster.begin(tb);
                let p = [m.apply(bbox.x0, bbox.y0), m.apply(bbox.x1, bbox.y0), m.apply(bbox.x1, bbox.y1), m.apply(bbox.x0, bbox.y1)];
                self.raster.polygon(&[[p[0].x, p[0].y], [p[1].x, p[1].y], [p[2].x, p[2].y], [p[3].x, p[3].y]]);
                let cov = self.raster.finish(FillRule::NonZero);
                if let Some(kept) = &mut cells {
                    if let Some(fills) = canvas.take_listed() {
                        kept.push(Cell { rect: tb, edge: cov, fills });
                        continue;
                    }
                    // This one was painted: so are those before it, now.
                    acc = vec![0.0f32; w * h * 4];
                    for c in cells.take().unwrap_or_default() {
                        let made = Canvas::of_listed(c.rect, c.fills);
                        lay_cell(&mut acc, region, &made.layers[0], &c.edge, additive);
                    }
                }
                lay_cell(&mut acc, region, &canvas.layers[0], &cov, additive);
            }
        }
        match cells {
            Some(cells) => Some(Arc::new(Tiles::new(region, additive, cells))),
            None => Some(Arc::new(LayerShader::from_premul(region, acc))),
        }
    }

}

/// The longest side, in texels, of the texture of a pattern.
const MOST_TEXELS: f64 = 4096.0;

/// Texels to a pixel of the device, each way, in the texture of a cell that fills with patterns.
const NESTED_TEXELS: f64 = 16.0;

/// The longest side, in texels, of the texture that stands in for cells askew to the pixels.
const ASKEW_SIDE: f64 = 2048.0;

fn cap_of(v: i64) -> Cap {
    match v {
        1 => Cap::Round,
        2 => Cap::Square,
        _ => Cap::Butt,
    }
}

fn join_of(v: i64) -> Join {
    match v {
        1 => Join::Round,
        2 => Join::Bevel,
        _ => Join::Miter,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Images are remembered until the samples they keep are more than [`MAX_IMAGE_BYTES`]
    /// between them all: then all are forgotten, and the count begins again. An image that is
    /// drawn again is counted once, with what it keeps now.
    #[test]
    fn images_are_forgotten_when_they_keep_too_much() {
        let id = |num| ObjRef { num, generation: 0 };
        let mut cache = Cache::default();
        let each = MAX_IMAGE_BYTES / 4;
        for n in 1..=4 {
            cache.keep_image(id(n), None, 4096);
            cache.weigh_image(&id(n), each);
            // The same one again, keeping less and then as much as before.
            cache.weigh_image(&id(n), each / 2);
            cache.weigh_image(&id(n), each);
        }
        assert!((1..=4).all(|n| cache.image(&id(n)).is_some()));
        assert_eq!(cache.image_bytes, MAX_IMAGE_BYTES);
        // One byte more than they may keep.
        cache.keep_image(id(5), None, 4096);
        cache.weigh_image(&id(5), 1);
        assert!((1..=5).all(|n| cache.image(&id(n)).is_none()));
        assert_eq!(cache.image_bytes, 0);
        // One that is not remembered counts for nothing.
        cache.weigh_image(&id(6), MAX_IMAGE_BYTES);
        assert_eq!(cache.image_bytes, 0);
        // And no more of them than `most`, whatever they keep.
        for n in 10..13 {
            cache.keep_image(id(n), None, 2);
        }
        assert!(cache.image(&id(10)).is_none() && cache.image(&id(11)).is_none() && cache.image(&id(12)).is_some());
    }

    /// The fonts that content sets are found by the `Tf` that sets them: each name once, in the order
    /// they come, whatever stands between the name, the size and the operator; and nothing that only
    /// looks like one.
    #[test]
    fn the_fonts_that_content_sets_are_found() {
        let found = |d: &'static [u8]| text::fonts_set(d).into_iter().map(|n| String::from_utf8_lossy(n).into_owned()).collect::<Vec<_>>();
        assert_eq!(found(b"BT /F1 12 Tf (a) Tj /F2 9.5 Tf (b) Tj /F1 12 Tf ET"), ["F1", "F2"]);
        assert_eq!(found(b"/TT0 1 Tf"), ["TT0"]);
        assert_eq!(found(b"q\n/C2_0\t-10.02\r\nTf\n[(x)]TJ /A+B 0 Tf/Next 1 Tf<00>Tj"), ["C2_0", "A+B", "Next"]);
        // At the very end, and at the very beginning.
        assert_eq!(found(b"/F 1 Tf"), ["F"]);
        assert_eq!(found(b"Tf /F 1 Tf"), ["F"]);
        // No size, no name, another operator, a longer word, a name with an escape, an empty name.
        assert_eq!(found(b"/F1 Tf  12 Tf  /F1 12 Tfx  /F1 12 Tz  /F#31 12 Tf  / 12 Tf  /F112 Tf  F1 12 Tf  (a) 12 Tf"), [] as [&str; 0]);
        assert_eq!(found(b""), [] as [&str; 0]);
        assert_eq!(found(b"T"), [] as [&str; 0]);
        // Only the first few of very many.
        let many: Vec<u8> = (0..500).flat_map(|i| format!("/F{i} 1 Tf ").into_bytes()).collect();
        let names = text::fonts_set(&many);
        assert!(names.len() >= 2 && names.len() < 100);
        assert_eq!(names[0], b"F0");
    }

    /// Fonts read ahead are the ones that would have been read as the content went, and a page draws
    /// the same with them.
    #[test]
    fn fonts_read_ahead_are_those_read_in_turn() {
        use h1_core::sys::pool;
        let font = |n: u32, base: &str| format!("{n} 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /{base} >>\nendobj\n");
        let mut pdf = String::from("%PDF-1.4\n");
        let mut at = Vec::new();
        let mut put = |pdf: &mut String, body: String| {
            at.push(pdf.len());
            pdf.push_str(&body);
        };
        put(&mut pdf, "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".into());
        put(&mut pdf, "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".into());
        put(&mut pdf, "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /A 4 0 R /B 5 0 R /C 6 0 R /D 4 0 R >> >> >>\nendobj\n".into());
        put(&mut pdf, font(4, "Helvetica"));
        put(&mut pdf, font(5, "Times-Roman"));
        put(&mut pdf, font(6, "Courier"));
        let xref = pdf.len();
        pdf.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", at.len() + 1));
        for a in &at {
            pdf.push_str(&format!("{a:010} 00000 n \n"));
        }
        pdf.push_str(&format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", at.len() + 1));
        let doc = Document::from_bytes(pdf.into_bytes()).unwrap();
        let page = doc.page(0).unwrap();
        let layers = Layers::load(&doc);
        let content = b"BT /A 10 Tf (a) Tj /B 10 Tf (b) Tj /D 10 Tf (d) Tj /Gone 10 Tf (g) Tj ET";
        let id = |num| ObjRef { num, generation: 0 };

        let mut cache = Cache::default();
        let mut it = Interp::new(&doc, &mut cache, &layers, Canvas::new(200, 100), Matrix::IDENTITY, None);
        it.set_resources(page.resources.clone());
        it.fonts_ahead(content);
        drop(it);
        // Those the content sets, each once, and not the one it does not: with one thread, none.
        let ahead: Vec<bool> = [4, 5, 6].iter().map(|&n| cache.fonts.contains_key(&id(n))).collect();
        assert_eq!(ahead, if pool().width() < 2 { [false, false, false] } else { [true, true, false] });

        let mut it = Interp::new(&doc, &mut cache, &layers, Canvas::new(200, 100), Matrix::IDENTITY, None);
        it.set_resources(page.resources.clone());
        it.run(content);
        drop(it);
        assert!(cache.fonts.contains_key(&id(4)) && cache.fonts.contains_key(&id(5)) && !cache.fonts.contains_key(&id(6)));
    }
}
