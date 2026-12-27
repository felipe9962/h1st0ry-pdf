//! Content that arrives in pieces.
//!
//! A page whose content is hundreds of megabytes is inflated and read by every core at once (see
//! `h1_core::pflate` and [`crate::code`]) while this thread runs it, piece by piece, in order. Between
//! two pieces the usual lexer reads on from where the last one stopped until it stands on a place the
//! code of the next one knows; from there the code is run, which needs no reading at all.
//!
//! How the content is packed makes no difference to who reads it: one long stream or thousands of
//! short ones, deflated or not, on the page itself or in a form that the page draws
//! ([`Interp::feed_streams`]).

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use h1_core::doc::Document;
use h1_core::geom::{IRect, Matrix, Point};
use h1_core::object::{Dict, Name, ObjRef, Object, Stream};
use h1_core::path::Path;
use h1_core::pflate::Side;
use h1_core::raster::FillRule;
use h1_core::sys::{abreast, pool};
use h1_core::{filters, inflate, pflate};
use h1_font::Font;

use super::lod::{HAIR_PART, HAIR_SPLIT, HairInk};
use super::text::{Bit, finite};
use super::{Cache, Cat, FAR, GState, Interp, Layers, Res};
use crate::canvas::Canvas;
use crate::code::{self, Code, KEYWORDS, NUMERIC, Pos, REF, Val, op, tokenize_into};
use crate::content::ContentLexer;
use crate::tape::Tape;

/// Bytes of content, as they are in the file, from which it is read in pieces by every core while
/// this thread runs it.
const HEAVY: usize = pflate::WORTH;
/// Bytes of plain content in each piece that is read ahead by another thread.
const PIECE: usize = 1 << 19;
/// Bytes in the file of the short streams that one thread decodes and reads together.
const BATCH: usize = 1 << 18;
/// Decoded bytes of such a batch up to which whoever decoded it reads it too, as one piece: more is
/// read in pieces, by as many threads as there are.
const BATCH_WHOLE: usize = 8 * PIECE;
/// Decoded bytes of a batch from which the streams left in it wait for the next: a few kilobytes of
/// file may inflate into gigabytes.
const BATCH_MOST: usize = 64 << 20;
/// Decoded bytes that may wait for this thread to get there, at the size of the largest batch so
/// far: batches are sent ahead by how much they hold, not only by how many they are.
const AHEAD_BYTES: usize = 512 << 20;
/// Bytes left to be read in one go at the end from which they are read between two streams
/// instead, where the content is whole.
const REST_MOST: usize = 64 << 20;
/// Decoded bytes of content up to which a page that is not read in pieces holds it whole.
pub(crate) const WHOLE_MOST: usize = 64 << 20;
/// How long a thread with nothing to do waits before it asks the fleet again.
const NAP: Duration = Duration::from_micros(200);
/// Bytes left over from a piece beyond which they are no longer taken for the operands of one
/// operator: the rest of the content is then read in one go at the end.
const MAX_CARRY: usize = 1 << 20;
/// Operators from which a stretch of code is worth a unit of its own.
const UNIT_OPS: u32 = 2048;
/// Bytes of text shown from which it is, however few the operators: a glyph that is laid out takes
/// as long as many operators of the other kinds.
const UNIT_TEXT: usize = 512;
/// Saved states and resources a unit may be given.
const UNIT_SAVED: usize = 64;
/// Parts of a run that builds a path that are worth several threads.
const PARTS: usize = 4;
const UNIT_RESOURCES: usize = 4096;
/// What follows where a line begins, if it is all there is to stroke.
const DOT: [u32; 2] = [op::LINE as u32 | 2 << 8 | NUMERIC, op::STROKE as u32 | NUMERIC];
/// The same for a point that is closed and stroked, written in its two ways.
const SPOT: [u32; 2] = [op::CLOSE as u32 | NUMERIC, op::STROKE as u32 | NUMERIC];
const SPOT_SHORT: [u32; 1] = [op::CLOSE_STROKE as u32 | NUMERIC];

/// The content of a page on its way in.
#[derive(Default)]
pub struct Feed<'f, 'd> {
    /// What the pieces so far left unrun: the start of an operator whose end has not come.
    carry: Vec<u8>,
    /// How many bytes of it have been read again, beyond those that came with it each time.
    again: usize,
    /// Set once the pieces can no longer be told apart (an inline image, operands without end):
    /// all that is left, to be run when it is complete.
    rest: Option<Vec<u8>>,
    /// Who runs the stretches of code that can be run out of order.
    fleet: Option<&'f Fleet<'d>>,
    /// The tape of the page while some of what goes on it is still being run…
    main: Option<Tape>,
    /// … and what goes on it, in order.
    pending: VecDeque<Pending>,
    units: usize,
}

enum Pending {
    /// What was painted in order between two units.
    Tape(Tape),
    Unit(usize),
}

impl<'f, 'd> Feed<'f, 'd> {
    /// A feed that hands the stretches of code that allow it to `fleet`.
    pub fn with(fleet: &'f Fleet<'d>) -> Feed<'f, 'd> {
        Feed { fleet: Some(fleet), ..Feed::default() }
    }

    /// Keeps what was painted in order until now; what comes from now on goes after what is pending.
    fn painted(&mut self, so_far: Tape) {
        if self.main.is_none() {
            self.main = Some(so_far);
        } else {
            self.pending.push_back(Pending::Tape(so_far));
        }
    }

    /// The line feed that goes between two content streams.
    pub fn gap(&mut self) {
        match &mut self.rest {
            Some(r) => r.push(b'\n'),
            None => self.carry.push(b'\n'),
        }
    }

    /// Whether these bytes only join the rest. Small pieces after a long operand without its operator
    /// would read it again for each of them: past a point they wait for the end, too.
    fn waits(&mut self, bytes: &[u8]) -> bool {
        if self.rest.is_none() {
            self.again = (self.again + self.carry.len()).saturating_sub(bytes.len());
            if self.again > 16 * MAX_CARRY {
                self.rest = Some(std::mem::take(&mut self.carry));
            }
        }
        match &mut self.rest {
            Some(r) => {
                r.extend_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

/// The graphics state a stretch of code starts from, and what it needs to find its resources.
struct Snap {
    gs: GState,
    saved: Vec<GState>,
    unsaved: usize,
    hidden: u32,
    marks: Vec<bool>,
    res: Option<Arc<Dict>>,
    res_cache: HashMap<(usize, Cat, Name), Res>,
    res_keep: HashMap<usize, Arc<Dict>>,
    fonts: HashMap<ObjRef, Arc<Font>>,
    fallback_font: Option<Arc<Font>>,
    next_key: usize,
    base: Matrix,
    grid: Option<crate::shade::Grid>,
    os: f64,
    dev: f64,
    tiled: f64,
    deadline: Option<Instant>,
    roomy: usize,
    most: usize,
    tape: Tape,
    /// The form it is in, if it is in one: how deep, inside which, and the saved states that are
    /// not its own to restore.
    depth: usize,
    active: Vec<usize>,
    floor: usize,
    /// What the dashes of the page have taken, counted by everyone who draws it.
    dashes: Arc<std::sync::atomic::AtomicU64>,
    /// What was painted out of order and waits for its turn, counted by everyone who paints so.
    waiting: Arc<Waiting>,
}

/// A stretch of code to be run on its own: no operator in it needs what the ones before it painted,
/// built or showed, only the graphics state they left.
struct Unit {
    code: Arc<Code>,
    from: Pos,
    to: usize,
    snap: Snap,
}

/// What became of a unit.
struct Done {
    tape: Option<Tape>,
    /// It met something that had to be known and was not: the page has to be run in order.
    lost: bool,
    stopped: bool,
    /// Bytes it counted as waiting (see [`Interp::weigh`]), and the clips and buffers it keeps that
    /// others may keep too.
    weighed: usize,
    kept: Vec<usize>,
}

/// A stretch of a path: built, or the code that builds it, one or more of [`Code::parts`].
pub enum Seg {
    Built(Path),
    Code(Arc<Code>, Pos, Pos),
}

impl Seg {
    /// The operators it takes to build it.
    fn ops(&self) -> usize {
        match self {
            Seg::Built(p) => p.verbs.len(),
            Seg::Code(_, from, to) => (to.0 - from.0) as usize,
        }
    }
}

/// A long thin stroke that others lay: the ink, and the path in stretches.
pub struct Stroke {
    ink: HairInk,
    path: Vec<Seg>,
}

/// The same on its way: what each thread takes of it, and how many are not done.
struct Lines {
    slot: usize,
    ink: HairInk,
    groups: Vec<Mutex<Vec<Seg>>>,
    left: AtomicUsize,
    tape: Mutex<Option<Tape>>,
}

/// Something to be done by whoever is free.
enum Job<'d> {
    Unit(usize, Box<Unit>),
    /// One of the groups of a stroke.
    Lines(Arc<Lines>, usize),
    Errand(Box<dyn FnOnce() + Send + 'd>),
}

/// What an errand brings back, or the panic it ended in.
type Brought<T> = Arc<Mutex<Option<std::thread::Result<T>>>>;

/// Something asked of the fleet, on its way (see [`Fleet::send`]).
pub struct Errand<T>(Brought<T>);

/// Units waiting for a thread, and those that were run.
pub struct Fleet<'d> {
    doc: &'d Document,
    layers: &'d Layers,
    queue: Mutex<VecDeque<Job<'d>>>,
    done: Mutex<HashMap<usize, Done>>,
    news: Condvar,
    /// Pieces that were run, for the room they take: their bytes and their code.
    bytes: Mutex<Vec<Vec<u8>>>,
    codes: Mutex<Vec<Code>>,
}

/// Bytes a buffer may have grown to and be kept for another piece.
const MAX_ROOM: usize = 32 << 20;

/// Bytes that the units of a page may have painted between them all and still wait to go on its
/// tape: twice what the tape itself keeps before it is played. They are the coverage, outlines and
/// marks of each, and the clips, masks and textures behind their paint, each of these once.
const MOST_WAITING: usize = 768 << 20;

/// What the units of a page painted and waits for its turn to go on the tape of the page.
#[derive(Default)]
pub(crate) struct Waiting {
    /// Bytes of it.
    bytes: AtomicUsize,
    /// The clips and buffers that the paint of several units may keep alive: the bytes of each, and
    /// how many units that wait keep it.
    kept: Mutex<HashMap<usize, (usize, u32)>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl<'d> Fleet<'d> {
    pub fn new(doc: &'d Document, layers: &'d Layers) -> Fleet<'d> {
        Fleet {
            doc,
            layers,
            queue: Mutex::new(VecDeque::new()),
            done: Mutex::new(HashMap::new()),
            news: Condvar::new(),
            bytes: Mutex::new(Vec::new()),
            codes: Mutex::new(Vec::new()),
        }
    }

    /// Reads a piece as [`tokenize_into`] does, in the room of one that was run.
    pub fn read(&self, d: &[u8], first: bool, last: bool) -> Arc<Code> {
        let mut code = self.blank();
        tokenize_into(&mut code, d, first, last);
        Arc::new(code)
    }

    /// A code with nothing in it, but room maybe.
    pub fn blank(&self) -> Code {
        lock(&self.codes).pop().unwrap_or_default()
    }

    /// Takes back the bytes of a piece.
    pub fn spent(&self, b: Vec<u8>) {
        if b.capacity() <= MAX_ROOM {
            lock(&self.bytes).push(b);
        }
    }

    /// Lets go of a piece: whoever is the last to do it leaves its room for another.
    pub fn done_with(&self, code: Arc<Code>) {
        if let Some(c) = Arc::into_inner(code)
            && c.room() <= MAX_ROOM
        {
            lock(&self.codes).push(c);
        }
    }

    /// Asks whoever is free first to do `f`.
    pub fn send<T: Send + 'd>(&self, f: impl FnOnce() -> T + Send + 'd) -> Errand<T> {
        let out: Brought<T> = Arc::new(Mutex::new(None));
        let to = out.clone();
        lock(&self.queue).push_back(Job::Errand(Box::new(move || {
            let r = catch_unwind(AssertUnwindSafe(f));
            *lock(&to) = Some(r);
        })));
        Errand(out)
    }

    /// What an errand brings, once it is done; meanwhile this thread helps.
    pub fn wait<T>(&self, e: Errand<T>) -> T {
        loop {
            let got = lock(&e.0).take();
            match got {
                Some(Ok(t)) => return t,
                Some(Err(panic)) => std::panic::resume_unwind(panic),
                None => {
                    if !self.help() {
                        let done = lock(&self.done);
                        if lock(&e.0).is_none() {
                            drop(self.news.wait_timeout(done, Duration::from_micros(500)));
                        }
                    }
                }
            }
        }
    }

    /// Runs a unit that waits, if there is one.
    pub fn help(&self) -> bool {
        let Some(job) = lock(&self.queue).pop_front() else { return false };
        let failed = Done { tape: None, lost: true, stopped: false, weighed: 0, kept: Vec::new() };
        let (slot, done) = match job {
            Job::Unit(slot, unit) => (slot, Some(catch_unwind(AssertUnwindSafe(|| unit.run(self))).unwrap_or(failed))),
            Job::Lines(l, k) => (l.slot, catch_unwind(AssertUnwindSafe(|| l.gather(k, self))).unwrap_or(Some(failed))),
            Job::Errand(run) => {
                run();
                self.news.notify_all();
                return true;
            }
        };
        if let Some(done) = done {
            lock(&self.done).insert(slot, done);
            self.news.notify_all();
        }
        true
    }

    /// What became of the unit `slot`; with `wait`, as soon as it is known.
    fn take(&self, slot: usize, wait: bool) -> Option<Done> {
        loop {
            if let Some(d) = lock(&self.done).remove(&slot) {
                return Some(d);
            }
            if !wait {
                return None;
            }
            if !self.help() {
                // Somebody else is running it.
                let done = lock(&self.done);
                if !done.contains_key(&slot) {
                    drop(self.news.wait_timeout(done, Duration::from_millis(2)));
                }
            }
        }
    }
}

impl Drop for Fleet<'_> {
    fn drop(&mut self) {
        // The room it kept is much to give back, and whoever drops it has better things to do.
        let room = (std::mem::take(&mut *lock(&self.bytes)), std::mem::take(&mut *lock(&self.codes)));
        h1_core::sys::drop_aside(room);
    }
}

impl Side for Fleet<'_> {
    fn waiting(&self) -> bool {
        !lock(&self.queue).is_empty()
    }

    fn work(&self) -> bool {
        self.help()
    }

    fn room(&self) -> Vec<u8> {
        lock(&self.bytes).pop().unwrap_or_default()
    }
}

impl Lines {
    /// Gathers the ink of a group; the last one to finish lays all of it.
    fn gather(&self, k: usize, fleet: &Fleet<'_>) -> Option<Done> {
        let _p = h1_core::prof!("feed.lines");
        let segs = std::mem::take(&mut *lock(&self.groups[k]));
        let mut path = Path::new();
        for s in segs {
            match s {
                Seg::Built(mut p) => self.ink.gather(&p.verbs, &mut p.pts),
                Seg::Code(code, from, to) => {
                    path.clear();
                    build_onto(&mut path, &code, from, to);
                    fleet.done_with(code);
                    self.ink.gather(&path.verbs, &mut path.pts);
                }
            }
        }
        if self.left.fetch_sub(1, Ordering::AcqRel) > 1 {
            return None;
        }
        let mut tape = lock(&self.tape).take()?;
        self.ink.lay(&mut tape);
        Some(Done { tape: Some(tape), lost: false, stopped: false, weighed: 0, kept: Vec::new() })
    }
}

impl Unit {
    fn run(self, fleet: &Fleet<'_>) -> Done {
        let _p = h1_core::prof!("feed.unit");
        let Unit { code, from, to, snap } = self;
        let mut cache = Cache::default();
        cache.fonts = snap.fonts;
        cache.fallback_font = snap.fallback_font;
        cache.next_key = snap.next_key;
        let mut it = Interp::new(fleet.doc, &mut cache, fleet.layers, Canvas::taped(snap.tape), snap.base, snap.deadline);
        it.t.gs = snap.gs;
        it.t.saved = snap.saved;
        it.t.unsaved = snap.unsaved;
        it.t.hidden = snap.hidden;
        it.t.marks = snap.marks;
        it.res = snap.res;
        it.res_cache = snap.res_cache;
        it.res_keep = snap.res_keep;
        it.grid = snap.grid;
        it.os = snap.os;
        it.dev = snap.dev;
        it.tiled = snap.tiled;
        it.depth = snap.depth;
        it.active = snap.active;
        it.t.floor = snap.floor;
        it.unit = true;
        it.roomy = snap.roomy;
        it.most = snap.most;
        it.dashes = snap.dashes;
        it.waiting = snap.waiting;
        it.text.stale = true;
        it.run_ops(&code, &mut Cx::default(), from, to);
        it.weigh();
        // A unit ends where it began: with no path and outside any text.
        let lost = it.lost || !it.t.path.is_empty() || it.text.inside || !it.t.canvas.can_dab();
        let stopped = it.stopped && !it.lost;
        let (weighed, kept) = (it.weighed, std::mem::take(&mut it.kept));
        fleet.done_with(code);
        Done { tape: if lost { None } else { it.into_canvas().into_tape() }, lost, stopped, weighed, kept }
    }
}

/// Whether the content in `streams` is so much that it is worth reading in pieces.
pub(crate) fn heavy(doc: &Document, streams: &[Arc<Stream>]) -> bool {
    let mut n = 0usize;
    streams.iter().any(|s| {
        n = n.saturating_add(doc.encoded_len(s));
        n >= HEAVY
    })
}

/// The deflated bytes of a stream that are worth inflating by several threads at once.
fn big<'a>(doc: &'a Document, s: &'a Stream) -> Option<Cow<'a, [u8]>> {
    if doc.encoded_len(s) < pflate::WORTH {
        return None;
    }
    doc.deflated(s).filter(|z| z.len() >= pflate::WORTH)
}

/// Content that was decoded, or that is in the file as it is.
enum Plain<'d> {
    Made(Vec<u8>),
    There(&'d [u8]),
}

impl std::ops::Deref for Plain<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Plain::Made(v) => v,
            Plain::There(b) => b,
        }
    }
}

/// Runs `f` on this thread while the others do what the fleet is asked for.
fn serve<R>(fleet: &Fleet<'_>, threads: usize, f: impl FnOnce() -> R) -> R {
    /// Lets the others go when `f` is over, however it ends.
    struct Over<'a>(&'a AtomicBool);
    impl Drop for Over<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let over = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 1..threads {
            // Fewer threads than wanted will do.
            let _ = std::thread::Builder::new().spawn_scoped(scope, || {
                while !over.load(Ordering::Acquire) {
                    // What is asked of the fleet comes without news.
                    if !fleet.help() {
                        std::thread::sleep(NAP);
                    }
                }
            });
        }
        let _over = Over(&over);
        f()
    })
}

impl Interp<'_> {
    /// Runs the content that `streams` hold, one after the other, read by every core ahead of this
    /// thread: `fleet` is who is asked to. A stream that is deflated into megabytes is inflated by
    /// several threads at once; the others are decoded each by one, and read in pieces or in batches
    /// by whether they are long or short. [`Interp::feed_end`] ends it.
    pub fn feed_streams<'d>(&mut self, feed: &mut Feed<'_, 'd>, fleet: &Fleet<'d>, streams: &[Arc<Stream>]) {
        let _p = h1_core::prof!("page.feed");
        let doc = fleet.doc;
        let threads = abreast();
        // The streams before one that is inflated so are run while the others begin with it.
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
                        None => self.feed_batches(feed, fleet, small),
                        Some((bytes, piece, c)) => {
                            self.feed_code(feed, &bytes[piece], &c);
                            let _p = h1_core::prof!("feed.spent");
                            fleet.spent(bytes);
                            fleet.done_with(c);
                        }
                    }
                    !self.stopped
                },
                Some(fleet),
            );
            self.gap(feed);
        }
        let rest = &streams[lead..];
        let mut n = 0usize;
        if rest.iter().any(|s| {
            n = n.saturating_add(doc.encoded_len(s));
            n >= BATCH
        }) {
            serve(fleet, threads, || self.feed_batches(feed, fleet, rest));
        } else {
            // So little is not worth waking anybody for.
            for s in rest {
                if self.stopped {
                    return;
                }
                let _p = h1_core::prof!("feed.small");
                let bytes = doc.stream_bytes(s);
                if bytes.len() <= PIECE {
                    self.feed(feed, &bytes);
                } else {
                    // A short stream may hold much: in pieces, not to have all of it twice.
                    for piece in bytes.chunks(PIECE) {
                        self.feed(feed, piece);
                    }
                }
                self.gap(feed);
            }
        }
    }

    /// Runs streams that are decoded whole, by the threads at work beside, before this one gets
    /// there. The short ones go in batches, each decoded and read by one thread; one that is long is
    /// decoded by one and read in pieces by several.
    fn feed_batches<'d>(&mut self, feed: &mut Feed<'_, 'd>, fleet: &Fleet<'d>, streams: &[Arc<Stream>]) {
        let _p = h1_core::prof!("feed.small");
        let doc = fleet.doc;
        let ahead = 2 * abreast() + 2;
        // Asks for the streams of a batch, decoded and joined; those that are too much for one batch
        // come back as they were.
        let send = |batch: Vec<Arc<Stream>>| {
            let mut code = fleet.blank();
            fleet.send(move || {
                // What they hold, with a line feed between one and the next, as
                // `Document::page_content` has it.
                let mut taken = 1;
                let bytes = match &batch[..] {
                    [s] => doc.stored(s).map(Plain::There).unwrap_or_else(|| Plain::Made(doc.stream_bytes(s))),
                    _ => {
                        let mut bytes = Vec::new();
                        taken = 0;
                        for (i, s) in batch.iter().enumerate() {
                            if bytes.len() >= BATCH_MOST {
                                break;
                            }
                            if i > 0 {
                                bytes.push(b'\n');
                            }
                            match doc.stored(s) {
                                Some(b) => bytes.extend_from_slice(b),
                                None if i == 0 => bytes = doc.stream_bytes(s),
                                None => bytes.extend_from_slice(&doc.stream_bytes(s)),
                            }
                            taken += 1;
                        }
                        Plain::Made(bytes)
                    }
                };
                let whole = bytes.len() <= BATCH_WHOLE;
                if whole {
                    let _p = h1_core::prof!("feed.tokenize");
                    tokenize_into(&mut code, &bytes, true, false);
                }
                (Arc::new(bytes), code, whole, batch[taken..].to_vec())
            })
        };
        let mut next = 0;
        let mut sent = VecDeque::new();
        // The most a batch has held; before the first comes back nothing is known of them.
        let mut most = 0usize;
        loop {
            // Those left are not waited for: a page that has to be run again drops all that waits.
            if self.stopped {
                return;
            }
            let fit = if most == 0 { 1 } else { (AHEAD_BYTES / most).clamp(1, ahead) };
            while sent.len() < fit && next < streams.len() {
                let from = next;
                let mut n = 0usize;
                while next < streams.len() && n < BATCH {
                    n = n.saturating_add(doc.encoded_len(&streams[next]));
                    next += 1;
                }
                sent.push_back(send(streams[from..next].to_vec()));
            }
            let Some(b) = sent.pop_front() else { break };
            let (bytes, code, whole, left) = fleet.wait(b);
            most = most.max(bytes.len()).max(1);
            let code = Arc::new(code);
            if whole {
                self.feed_code(feed, &bytes, &code);
                fleet.done_with(code);
            } else {
                fleet.done_with(code);
                let part = |i: usize| i * PIECE..((i + 1) * PIECE).min(bytes.len());
                let n = bytes.len().div_ceil(PIECE);
                let mut codes = VecDeque::new();
                for i in 0..n {
                    if self.stopped {
                        return;
                    }
                    while codes.len() < ahead && i + codes.len() < n {
                        let (k, bytes) = (i + codes.len(), bytes.clone());
                        let r = part(k);
                        let mut code = fleet.blank();
                        codes.push_back(fleet.send(move || {
                            let _p = h1_core::prof!("feed.tokenize");
                            tokenize_into(&mut code, &bytes[r], k == 0, false);
                            code
                        }));
                    }
                    let Some(c) = codes.pop_front() else { break };
                    let c = Arc::new(fleet.wait(c));
                    self.feed_code(feed, &bytes[part(i)], &c);
                    fleet.done_with(c);
                }
            }
            self.gap(feed);
            if !left.is_empty() {
                // They come next, before those already asked for, once this much is let go.
                drop(bytes);
                sent.push_front(send(left));
            }
        }
    }

    /// Runs the content of a form that has much in it as that of a page is run: read by every core,
    /// and what allows it run by them out of order. It has a fleet of its own, whatever there is
    /// around it.
    pub(super) fn run_beside(&mut self, s: &Arc<Stream>) {
        let fleet = Fleet::new(self.doc, self.layers);
        let mut feed = Feed::with(&fleet);
        // What the content around it left for later is not of this feed.
        let lazy = std::mem::take(&mut self.lazy);
        let strokes = std::mem::take(&mut self.strokes);
        let fleeted = self.fleeted;
        // One at a time: the forms inside it are read by this thread alone.
        self.beside = false;
        self.feed_streams(&mut feed, &fleet, std::slice::from_ref(s));
        self.feed_end(&mut feed);
        self.beside = true;
        self.fleeted = fleeted;
        self.strokes = strokes;
        self.lazy = lazy;
    }
}

/// What running code keeps from one operator to the next.
#[derive(Default)]
struct Cx {
    st: Vec<Object>,
    /// The font of the last `Tf`, by the operand that named it.
    font: Option<(usize, Option<Arc<Font>>)>,
    lasting: Lasting,
}

/// States a stretch may save one inside the other for [`lasting`] to tell what lasts.
const MAX_NESTED: usize = 1 << 12;
/// The place of an operator that turned out not to last.
const GONE: Pos = (u32::MAX, u32::MAX);

/// What an operator that sets a colour space names: nothing, a space that is always there, or one
/// to look up.
#[derive(PartialEq)]
enum Space {
    None,
    Device,
    Named,
}

fn last_name(code: &Code, w: u32, p: Pos) -> Option<&Name> {
    let n = (w >> 8 & 0x7f_ffff) as usize;
    match code.obj(*code.vals.get((p.1 as usize + n).checked_sub(1)?)?) {
        Some((_, Object::Name(name))) if n > 0 => Some(name),
        _ => None,
    }
}

fn space(code: &Code, w: u32, p: Pos) -> Space {
    match last_name(code, w, p).map(|n| n.as_bytes()) {
        None => Space::None,
        Some(b"DeviceGray" | b"G" | b"DeviceRGB" | b"RGB" | b"DeviceCMYK" | b"CMYK" | b"Pattern") => Space::Device,
        Some(_) => Space::Named,
    }
}

/// What [`lasting`] makes of the operators of a stretch.
#[derive(Default)]
struct Lasting {
    /// Those whose effect lasts, in order.
    live: Vec<Pos>,
    /// Those that do not last, but look up something whoever runs the stretch will want found.
    warm: Vec<Pos>,
    open: Vec<usize>,
}

/// Of the operators `states` of `code`, which only change the graphics state, those whose effect is
/// still there after the last of them: running them leaves the state that running them all would.
/// What is set between `q` and its `Q` is gone with the `Q`, and so is what is set before a `Q` that
/// restores a state from before; a colour, a line width or a font set again with no `q` in between
/// is gone too. `saved` is how many states there are to restore. Says `false` when it cannot tell.
fn lasting(code: &Code, states: &[Pos], saved: usize, out: &mut Lasting) -> bool {
    let Lasting { live, warm, open } = out;
    live.clear();
    warm.clear();
    // `open`: the `Q`s whose `q` has not been seen, by their place in `live`. Then what was set after
    // where the scan stands, since the last `q` that stays, and the last operands warmed.
    open.clear();
    let (mut fill, mut stroke, mut width, mut font) = (false, false, false, false);
    let mut warmed = [(0u64, 0u8); 4];
    let mut warm_at = 0;
    for &p in states.iter().rev() {
        let Some(&w) = code.ops.get(p.0 as usize) else { return false };
        let o = (w & 0xff) as u8;
        // Marks are not of the graphics state: they are not saved and restored.
        if matches!(o, op::BMC | op::BDC | op::EMC | op::MP | op::DP | op::BX | op::EX) {
            live.push(p);
            continue;
        }
        if o == op::RESTORE {
            if open.len() >= MAX_NESTED {
                return false;
            }
            open.push(live.len());
            live.push(p);
            continue;
        }
        let gone = if let Some(&q) = open.last() {
            if o == op::SAVE {
                live[q] = GONE;
                open.pop();
            }
            true
        } else {
            match o {
                op::SAVE => {
                    (fill, stroke, width, font) = (false, false, false, false);
                    false
                }
                op::GRAY | op::RGB | op::CMYK => std::mem::replace(&mut fill, true),
                op::GRAY_S | op::RGB_S | op::CMYK_S => std::mem::replace(&mut stroke, true),
                op::CS if space(code, w, p) == Space::Device => std::mem::replace(&mut fill, true),
                op::CS_S if space(code, w, p) == Space::Device => std::mem::replace(&mut stroke, true),
                op::CS | op::SC | op::SCN => fill,
                op::CS_S | op::SC_S | op::SCN_S => stroke,
                op::WIDTH => std::mem::replace(&mut width, true),
                op::TF => std::mem::replace(&mut font, true),
                _ => false,
            }
        };
        if !gone {
            live.push(p);
            continue;
        }
        if w & NUMERIC != 0 {
            continue;
        }
        match o {
            // A pattern may be looked up or not, by the colour space of the moment.
            op::SC | op::SCN | op::SC_S | op::SCN_S => {
                if last_name(code, w, p).is_some() {
                    return false;
                }
            }
            op::TF | op::GS | op::CS | op::CS_S => {
                if o != op::TF && space(code, w, p) != Space::Named {
                    continue;
                }
                // The operand that names it, where it is known which one it is.
                let n = (w >> 8 & 0x7f_ffff) as usize;
                let at = match o {
                    op::TF if n == 2 => Some(p.1 as usize),
                    op::TF => None,
                    _ => (p.1 as usize + n).checked_sub(1),
                };
                let v = at.and_then(|i| code.vals.get(i)).copied().filter(|&v| v >= REF);
                if !v.is_some_and(|v| warmed.contains(&(v, o))) {
                    if let Some(v) = v {
                        warmed[warm_at & 3] = (v, o);
                        warm_at += 1;
                    }
                    warm.push(p);
                }
            }
            _ => {}
        }
    }
    // A `Q` with nothing to restore does nothing, and what comes before it lasts.
    if open.len() > saved {
        return false;
    }
    live.retain(|&p| p != GONE);
    live.reverse();
    true
}

/// The path that the operators from `from` up to `to` build, one of [`Code::parts`]: what
/// [`Interp::run_ops`] would add to the path there was.
fn build(code: &Code, from: Pos, to: Pos) -> Path {
    let mut path = Path::new();
    build_onto(&mut path, code, from, to);
    path
}

/// Goes on building `path` with the operators from `from` up to `to`, which do nothing else.
fn build_onto(path: &mut Path, code: &Code, from: Pos, to: Pos) {
    let (mut oi, mut vi) = (from.0 as usize, from.1 as usize);
    let ops = &code.ops[..(to.0 as usize).min(code.ops.len())];
    while oi < ops.len() {
        let w = ops[oi];
        let n = (w >> 8 & 0x7f_ffff) as usize;
        let Some(a) = code.vals.get(vi..vi + n) else { break };
        oi += 1;
        vi += n;
        match (w & 0xff) as u8 {
            op::MOVE if n >= 2 => path.move_to(f(a[n - 2]), f(a[n - 1])),
            op::LINE if n >= 2 => path.line_to(f(a[n - 2]), f(a[n - 1])),
            op::CURVE if n >= 6 => {
                let a = &a[n - 6..];
                path.cubic_to(f(a[0]), f(a[1]), f(a[2]), f(a[3]), f(a[4]), f(a[5]));
            }
            op::CURVE_V if n >= 4 => {
                let a = &a[n - 4..];
                let p = path.current().unwrap_or(Point::new(f(a[0]), f(a[1])));
                path.cubic_to(p.x, p.y, f(a[0]), f(a[1]), f(a[2]), f(a[3]));
            }
            op::CURVE_Y if n >= 4 => {
                let a = &a[n - 4..];
                path.cubic_to(f(a[0]), f(a[1]), f(a[2]), f(a[3]), f(a[2]), f(a[3]));
            }
            op::RECT if n >= 4 => {
                let a = &a[n - 4..];
                path.rect(f(a[0]), f(a[1]), f(a[2]), f(a[3]));
            }
            op::CLOSE => path.close(),
            _ => {}
        }
    }
}

/// How the lexer left a piece.
enum Part {
    /// On the place the code knows as number…
    Synced(usize),
    /// At the last operator that is complete: what follows from here is not run yet.
    Ended(usize),
    /// In front of an inline image, here.
    Inline(usize),
}

#[inline(always)]
fn f(v: u64) -> f64 {
    f64::from_bits(v)
}

impl Interp<'_> {
    #[inline]
    fn tick(&mut self) {
        self.ops += 1;
        if self.ops & 0x3f == 0 {
            if self.ops & 0x3ff == 0 {
                self.clock();
            }
            if self.unit {
                self.weigh();
            }
        }
    }

    /// Counts what this unit has painted since it was last asked. What units paint waits whole,
    /// each for those before it, and cannot be played meanwhile as the tape of the page is when it
    /// grows long: content that paints megabytes with each operator, or under a mask or with a
    /// texture of its own each time, would hold all of them at once. Past [`MOST_WAITING`] between
    /// them all the page is lost to them, and is read in order, where nothing waits.
    fn weigh(&mut self) {
        let Some((now, fresh)) = self.t.canvas.tape().map(|t| t.weight()) else { return };
        let mut more = now.saturating_sub(self.weighed);
        self.weighed += more;
        if !fresh.is_empty() {
            // A clip, a mask or a texture is counted by the first that keeps it.
            let mut kept = lock(&self.waiting.kept);
            for (id, bytes) in fresh {
                let k = kept.entry(id).or_insert((bytes, 0));
                if k.1 == 0 {
                    more += k.0;
                }
                k.1 += 1;
                self.kept.push(id);
            }
        }
        if self.waiting.bytes.fetch_add(more, Ordering::Relaxed) + more > MOST_WAITING {
            self.lose();
        }
    }

    /// Stops when time ran out. Asked every so many operators, and by each one that may take long alone.
    pub(super) fn clock(&mut self) {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            self.stopped = true;
        }
        let live = h1_core::sys::large();
        if live > self.roomy {
            self.crowded(live);
        }
    }

    /// Runs the operators of `data` that are complete; with `last`, all of them. `sync` holds places
    /// of `data`, `shift` bytes further on, where to stop instead.
    fn run_part(&mut self, data: &[u8], last: bool, sync: &[(usize, usize, usize)], shift: usize) -> Part {
        let mut lx = ContentLexer::new(data);
        let mut st: Vec<Object> = Vec::with_capacity(16);
        let mut next = 0;
        loop {
            let at = lx.pos;
            while next < sync.len() && sync[next].0 + shift < at {
                next += 1;
            }
            if next < sync.len() && sync[next].0 + shift == at {
                return Part::Synced(next);
            }
            let Some(op) = lx.next_op(&mut st) else { return Part::Ended(at) };
            if !last {
                // The image may not be whole, and neither may a word that touches the end.
                if op == b"BI" {
                    return Part::Inline(at);
                }
                if lx.pos >= data.len() {
                    return Part::Ended(at);
                }
            }
            self.tick();
            if lx.pos - at > FAR {
                // Operands that went on for very long.
                self.clock();
            }
            if self.stopped {
                return Part::Ended(data.len());
            }
            self.op(op, &st, &mut lx);
            st.clear();
        }
    }

    /// Takes the next bytes of the content.
    pub fn feed(&mut self, feed: &mut Feed, bytes: &[u8]) {
        // Content may go on for long without an operator in it.
        self.clock();
        if self.stopped {
            return;
        }
        if feed.waits(bytes) {
            return;
        }
        let mut buf = std::mem::take(&mut feed.carry);
        buf.extend_from_slice(bytes);
        self.feed_plain(feed, buf);
    }

    fn feed_plain(&mut self, feed: &mut Feed, buf: Vec<u8>) {
        match self.run_part(&buf, false, &[], 0) {
            Part::Inline(at) => feed.rest = Some(buf[at..].to_vec()),
            Part::Synced(_) => {}
            Part::Ended(at) => {
                let left = buf[at.min(buf.len())..].to_vec();
                if left.len() > MAX_CARRY {
                    feed.rest = Some(left);
                } else {
                    feed.carry = left;
                }
            }
        }
    }

    /// Takes the next bytes of the content with their code (see [`crate::code::tokenize`]).
    pub fn feed_code(&mut self, feed: &mut Feed, bytes: &[u8], code: &Arc<Code>) {
        self.fleeted = feed.fleet.is_some();
        self.settle(feed, false);
        self.clock();
        if self.stopped {
            return;
        }
        let Some(&(last, ..)) = code.sync.last() else { return self.feed(feed, bytes) };
        if feed.waits(bytes) {
            return;
        }
        // Up to the last place the code knows, and one byte more for the word before it to be whole.
        let head = (last + 1).min(bytes.len());
        let mut buf = std::mem::take(&mut feed.carry);
        let shift = buf.len();
        buf.extend_from_slice(&bytes[..head]);
        match self.run_part(&buf, false, &code.sync, shift) {
            Part::Synced(k) => {
                let (_, ops, vals) = code.sync[k];
                {
                    let _p = h1_core::prof!("feed.code");
                    self.run_plan(feed, code, (ops as u32, vals as u32));
                }
                let left = bytes[code.end.min(bytes.len())..].to_vec();
                if code.stopped || left.len() > MAX_CARRY {
                    feed.rest = Some(left);
                } else {
                    feed.carry = left;
                }
            }
            // The code starts in the middle of something: this piece is read as usual.
            Part::Ended(at) => {
                let mut b = buf[at.min(buf.len())..].to_vec();
                b.extend_from_slice(&bytes[head..]);
                self.feed_plain(feed, b);
            }
            Part::Inline(at) => {
                let mut r = buf[at..].to_vec();
                r.extend_from_slice(&bytes[head..]);
                feed.rest = Some(r);
            }
        }
        self.release(feed);
    }

    /// What goes between two content streams. Streams end between tokens, so what was left to be read
    /// in one go at the end is whole here: once it is much it is read at once, and what follows is
    /// told apart again.
    fn gap(&mut self, feed: &mut Feed) {
        feed.gap();
        if self.stopped || feed.rest.as_ref().is_none_or(|r| r.len() < REST_MOST) {
            return;
        }
        self.finish(feed);
        let rest = feed.rest.take().unwrap_or_default();
        feed.again = 0;
        if !self.stopped {
            self.run(&rest);
            self.finish(feed);
        }
    }

    /// Runs what is left once the content is complete.
    pub fn feed_end(&mut self, feed: &mut Feed) {
        self.finish(feed);
        let buf = feed.rest.take().unwrap_or_else(|| std::mem::take(&mut feed.carry));
        if !self.stopped {
            self.run(&buf);
            self.finish(feed);
        }
        self.lazy.clear();
    }

    /// Waits for all that others are doing, and lends every thread to it.
    fn finish(&mut self, feed: &mut Feed) {
        self.release(feed);
        if let Some(fleet) = feed.fleet {
            let _p = h1_core::prof!("feed.settle");
            pool().run(abreast(), |_| while fleet.help() {});
        }
        self.settle(feed, true);
    }

    /// Builds what the path begins with, by several threads: from here on it is a path like any other.
    pub(super) fn weave(&mut self) {
        let _p = h1_core::prof!("feed.build");
        let segs = std::mem::take(&mut self.lazy);
        let built: Vec<Mutex<Option<Path>>> = segs.iter().map(|_| Mutex::new(None)).collect();
        pool().run(segs.len(), |i| {
            if let Seg::Code(code, from, to) = &segs[i] {
                *lock(&built[i]) = Some(build(code, *from, *to));
            }
        });
        let tail = std::mem::take(&mut self.t.path);
        for (b, s) in built.into_iter().zip(segs) {
            let b = b.into_inner().unwrap_or_else(|e| e.into_inner());
            let p = match s {
                Seg::Built(p) => p,
                Seg::Code(code, from, to) => b.unwrap_or_else(|| build(&code, from, to)),
            };
            if self.t.path.verbs.is_empty() { self.t.path = p } else { self.t.path.extend(&p) }
        }
        self.t.path.extend(&tail);
    }

    /// Leaves the stroke of a path whose beginning has not been built for others to lay, if it is long
    /// and thin enough. Says whether it did; the path is gone then.
    pub(super) fn stroke_later(&mut self, lim: IRect) -> bool {
        // A path as long as this is laid as one, whoever does it (see `stroke_hair`).
        let ops = self.lazy.iter().map(Seg::ops).sum::<usize>();
        if !self.fleeted || ops < 2 * HAIR_SPLIT {
            return false;
        }
        let Some(job) = self.hair_job(lim) else { return false };
        let Some(side) = self.t.canvas.tape().map(|t| t.side()) else { return false };
        let Some(before) = self.t.canvas.swap_tape(side) else { return false };
        let mut path = std::mem::take(&mut self.lazy);
        let lines = ops + self.t.path.verbs.len();
        path.push(Seg::Built(std::mem::take(&mut self.t.path)));
        self.strokes.push((before, Stroke { ink: HairInk::new(job, lines), path }));
        true
    }

    /// Hands to the fleet the strokes left for later.
    fn release(&mut self, feed: &mut Feed) {
        if self.strokes.is_empty() {
            return;
        }
        let Some(fleet) = feed.fleet else { return };
        for (before, stroke) in std::mem::take(&mut self.strokes) {
            let tape = before.side();
            feed.painted(before);
            let mut groups = Vec::new();
            let (mut group, mut ops) = (Vec::new(), 0);
            for s in stroke.path {
                ops += s.ops();
                group.push(s);
                if ops >= HAIR_PART {
                    groups.push(Mutex::new(std::mem::take(&mut group)));
                    ops = 0;
                }
            }
            if !group.is_empty() {
                groups.push(Mutex::new(group));
            }
            let slot = feed.units;
            feed.units += 1;
            let n = groups.len();
            let lines = Arc::new(Lines { slot, ink: stroke.ink, groups, left: AtomicUsize::new(n), tape: Mutex::new(Some(tape)) });
            lock(&fleet.queue).extend((0..n).map(|k| Job::Lines(lines.clone(), k)));
            feed.pending.push_back(Pending::Unit(slot));
        }
    }

    /// Whether what follows can be run by somebody else, given only the graphics state.
    fn can_fork(&self) -> bool {
        let t = &self.t;
        self.glyph_depth == 0
            && t.path.is_empty()
            && self.lazy.is_empty()
            && t.pending_clip.is_none()
            && !t.no_color
            && !self.text.inside
            && !self.text.clip_used
            && t.saved.len() <= UNIT_SAVED
            && self.res_cache.len() <= UNIT_RESOURCES
            // Text that clips changes the state where its object ends.
            && t.gs.text.mode < 4
            && t.saved.iter().all(|g| g.text.mode < 4)
            && t.canvas.can_dab()
    }

    /// Runs the code from `at` on; the stretches of it that allow it, as units of the fleet.
    fn run_plan(&mut self, feed: &mut Feed, code: &Arc<Code>, mut at: Pos) {
        let mut cx = Cx::default();
        if feed.fleet.is_some() && at.0 <= code.plan.0 {
            for s in &code.stretches {
                if self.stopped {
                    return;
                }
                if at.0 < code.plan.0 {
                    at = self.run_ops(code, &mut cx, at, code.plan.0 as usize);
                }
                if let Some((e, l)) = s.ends(self.t.path.is_empty() && self.lazy.is_empty(), !self.text.inside)
                    && e.0 >= at.0
                    && (l.0 >= e.0.saturating_add(UNIT_OPS) || code.holds_text(e.1 as usize, l.1 as usize, UNIT_TEXT))
                {
                    {
                        let _p = h1_core::prof!("plan.head");
                        at = self.run_built(code, &mut cx, at, e.0 as usize);
                    }
                    if at == e && !self.stopped && self.can_fork() {
                        let Some(tape) = self.t.canvas.tape().map(|t| t.side()) else { return };
                        let mut snap = self.snap(tape);
                        // The state at the other end: what the unit does to it and lasts, done here too.
                        let p_states = h1_core::prof!("scan.states");
                        let states = &code.states;
                        let lo = states.partition_point(|p| p.0 < e.0);
                        let hi = states.partition_point(|p| p.0 < l.0);
                        let mut out = std::mem::take(&mut cx.lasting);
                        if lasting(code, &states[lo..hi], self.t.saved.len() - self.t.floor.min(self.t.saved.len()), &mut out) {
                            for &p in &out.warm {
                                self.warm(code, p);
                            }
                        } else {
                            out.live.clear();
                            out.live.extend_from_slice(&states[lo..hi]);
                        }
                        for &p in &out.live {
                            if self.stopped {
                                break;
                            }
                            self.run_ops(code, &mut cx, p, p.0 as usize + 1);
                        }
                        cx.lasting = out;
                        drop(p_states);
                        if self.stopped {
                            return;
                        }
                        // What it looks up was looked up here by now.
                        snap.res_cache = self.res_cache.clone();
                        snap.res_keep = self.res_keep.clone();
                        snap.fonts = self.cache.fonts.clone();
                        snap.fallback_font = self.cache.fallback_font.clone();
                        snap.next_key = self.cache.next_key;
                        self.launch(feed, Unit { code: code.clone(), from: e, to: l.0 as usize, snap });
                        self.text.stale = true;
                        at = l;
                    }
                }
                let _p = h1_core::prof!("scan.rest");
                at = self.run_built(code, &mut cx, at, s.end.0 as usize + 1);
            }
        }
        self.run_built(code, &mut cx, at, code.ops.len());
    }

    /// Looks up what the operator at `p`, one that sets the state, would look up, and does no more.
    fn warm(&mut self, code: &Code, p: Pos) {
        let Some(&w) = code.ops.get(p.0 as usize) else { return };
        let n = (w >> 8 & 0x7f_ffff) as usize;
        let Some(a) = code.vals.get(p.1 as usize..p.1 as usize + n) else { return };
        let name = |v: &u64| match code.obj(*v) {
            Some((_, Object::Name(name))) => Some(name.clone()),
            _ => None,
        };
        let found = match (w & 0xff) as u8 {
            op::TF => a.iter().rev().find_map(name).map(|n| (Cat::Font, n)),
            op::GS => a.last().and_then(name).map(|n| (Cat::ExtGState, n)),
            op::CS | op::CS_S if space(code, w, p) == Space::Named => a.last().and_then(name).map(|n| (Cat::ColorSpace, n)),
            _ => None,
        };
        if let Some((cat, name)) = found {
            self.lookup(cat, &name);
        }
    }

    fn snap(&self, tape: Tape) -> Snap {
        let _p = h1_core::prof!("plan.snap");
        Snap {
            gs: self.t.gs.clone(),
            saved: self.t.saved.clone(),
            unsaved: self.t.unsaved,
            hidden: self.t.hidden,
            marks: self.t.marks.clone(),
            res: self.res.clone(),
            res_cache: HashMap::new(),
            res_keep: HashMap::new(),
            fonts: HashMap::new(),
            fallback_font: None,
            next_key: 0,
            base: self.base,
            grid: self.grid,
            os: self.os,
            dev: self.dev,
            tiled: self.tiled,
            deadline: self.deadline,
            roomy: self.roomy,
            most: self.most,
            tape,
            depth: self.depth,
            active: self.active.clone(),
            floor: self.t.floor,
            dashes: self.dashes.clone(),
            waiting: self.waiting.clone(),
        }
    }

    /// Hands a unit to the fleet. What is painted from now on goes after what the unit paints.
    fn launch(&mut self, feed: &mut Feed, unit: Unit) {
        self.release(feed);
        let Some(fleet) = feed.fleet else { return };
        let Some(side) = self.t.canvas.tape().map(|t| t.side()) else { return };
        let Some(so_far) = self.t.canvas.swap_tape(side) else { return };
        feed.painted(so_far);
        let slot = feed.units;
        feed.units += 1;
        lock(&fleet.queue).push_back(Job::Unit(slot, Box::new(unit)));
        feed.pending.push_back(Pending::Unit(slot));
        // No more waiting than there are hands for.
        let most = 2 * abreast() + 2;
        loop {
            self.settle(feed, false);
            if feed.pending.len() <= 2 * most || !fleet.help() {
                break;
            }
        }
    }

    /// Puts on the tape of the page what the units that are over painted, in order; with `wait`,
    /// all of them, and what is painted in order from then on goes on it again.
    fn settle(&mut self, feed: &mut Feed, wait: bool) {
        self.release(feed);
        let Some(fleet) = feed.fleet else { return };
        // Until then it is kept apart, however soon the units are over: a tape makes one of the dabs
        // that fall on the same pixel, which comes to the same only up to rounding, and what goes on
        // each must not depend on how long the others take. Much of it is not kept: how much there is
        // does not depend on that either.
        let wait = wait || (feed.main.is_some() && self.t.canvas.tape().is_some_and(|t| t.long()));
        let Some(main) = &mut feed.main else { return };
        let _p = h1_core::prof!("feed.join");
        loop {
            match feed.pending.front() {
                None => break,
                Some(Pending::Tape(_)) => {
                    if let Some(Pending::Tape(t)) = feed.pending.pop_front() {
                        main.append(t);
                    }
                }
                Some(Pending::Unit(slot)) => {
                    let Some(done) = fleet.take(*slot, wait && !self.lost) else { break };
                    feed.pending.pop_front();
                    if done.lost {
                        self.lose();
                    }
                    self.stopped |= done.stopped;
                    // What it painted waits no more: the tape of the page is played when it is long.
                    let mut less = done.weighed;
                    if !done.kept.is_empty() {
                        let mut kept = lock(&self.waiting.kept);
                        for id in &done.kept {
                            if let Some(k) = kept.get_mut(id) {
                                k.1 -= 1;
                                if k.1 == 0 {
                                    less += k.0;
                                    kept.remove(id);
                                }
                            }
                        }
                    }
                    let _ = self.waiting.bytes.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_sub(less)));
                    if let Some(t) = done.tape {
                        main.append(t);
                    }
                }
            }
            if self.lost {
                feed.pending.clear();
                lock(&fleet.queue).clear();
            }
        }
        if wait
            && feed.pending.is_empty()
            && let Some(main) = feed.main.take()
            && let Some(last) = self.t.canvas.swap_tape(main)
            && let Some(main) = self.t.canvas.tape()
        {
            main.append(last);
        }
    }

    /// Runs the code as [`Interp::run_ops`] does, but for the long runs of operators that only build a
    /// path: those are noted, to be built when it is known what for.
    fn run_built(&mut self, code: &Arc<Code>, cx: &mut Cx, mut at: Pos, to: usize) -> Pos {
        let parts = &code.parts;
        let mut k = parts.partition_point(|p| p.0.0 < at.0);
        while k < parts.len() && parts[k].1.0 as usize <= to && pool().threads() > 1 {
            // The ones that follow each other.
            let mut n = 1;
            while k + n < parts.len() && parts[k + n].0 == parts[k + n - 1].1 && parts[k + n].1.0 as usize <= to {
                n += 1;
            }
            let run = &parts[k..k + n];
            k += n;
            if n < PARTS {
                continue;
            }
            at = self.run_ops(code, cx, at, run[0].0.0 as usize);
            if at != run[0].0 || self.stopped {
                break;
            }
            let path = std::mem::take(&mut self.t.path);
            if !path.verbs.is_empty() {
                self.lazy.push(Seg::Built(path));
            }
            // Some parts together, for the memory they share.
            for few in run.chunks(PARTS) {
                self.lazy.push(Seg::Code(code.clone(), few[0].0, few[few.len() - 1].1));
            }
            at = run[n - 1].1;
        }
        self.run_ops(code, cx, at, to)
    }

    /// Runs the code from the operator at `from` up to the operator number `to`, and says where it
    /// got to.
    fn run_ops(&mut self, code: &Code, cx: &mut Cx, from: Pos, to: usize) -> Pos {
        let (mut oi, mut vi) = (from.0 as usize, from.1 as usize);
        let mut lx = ContentLexer::new(&[]);
        let (ops, vals) = (&code.ops[..to.min(code.ops.len())], &code.vals[..]);
        while oi < ops.len() {
            let w = ops[oi];
            let n = (w >> 8 & 0x7f_ffff) as usize;
            let o = (w & 0xff) as u8;
            let Some(a) = vals.get(vi..vi + n) else { break };
            oi += 1;
            vi += n + (o == 0) as usize;
            self.tick();
            if self.stopped {
                break;
            }
            if o == 0 {
                // A word that is no operator.
                continue;
            }
            if !self.lazy.is_empty() && !code::builds(o) && o != op::STROKE {
                self.weave();
            }
            if w & NUMERIC != 0 {
                match o {
                    op::MOVE if n >= 2 => {
                        // Some outlines are nothing but ink, and there may be millions; but not the last
                        // one of a path whose beginning has only been noted.
                        if n == 2
                            && self.t.path.is_empty()
                            && self.lazy.is_empty()
                            && self.t.pending_clip.is_none()
                            && let Some((o, v)) = self.fill_code([a[0], a[1]], &ops[oi..], &vals[vi..])
                        {
                            oi += o;
                            vi += v;
                            continue;
                        }
                        if n == 2
                            && ops[oi..].starts_with(&DOT)
                            && self.t.path.is_empty()
                            && self.t.pending_clip.is_none()
                            && self.lazy.is_empty()
                            && let Some(v) = vals.get(vi..vi + 2)
                            && self.stroke_dot(Point::new(f(a[0]), f(a[1])), Point::new(f(v[0]), f(v[1])))
                        {
                            oi += DOT.len();
                            vi += 2;
                            continue;
                        }
                        if n == 2
                            && let Some(spot) = [&SPOT[..], &SPOT_SHORT[..]].into_iter().find(|s| ops[oi..].starts_with(s))
                            && self.t.path.is_empty()
                            && self.t.pending_clip.is_none()
                            && self.lazy.is_empty()
                            && self.stroke_dot(Point::new(f(a[0]), f(a[1])), Point::new(f(a[0]), f(a[1])))
                        {
                            oi += spot.len();
                            continue;
                        }
                        self.t.path.move_to(f(a[n - 2]), f(a[n - 1]));
                        continue;
                    }
                    op::LINE if n >= 2 => {
                        self.t.path.line_to(f(a[n - 2]), f(a[n - 1]));
                        continue;
                    }
                    op::CURVE if n >= 6 => {
                        let a = &a[n - 6..];
                        self.t.path.cubic_to(f(a[0]), f(a[1]), f(a[2]), f(a[3]), f(a[4]), f(a[5]));
                        continue;
                    }
                    op::CURVE_V if n >= 4 => {
                        let a = &a[n - 4..];
                        let p = self.t.path.current().unwrap_or(Point::new(f(a[0]), f(a[1])));
                        self.t.path.cubic_to(p.x, p.y, f(a[0]), f(a[1]), f(a[2]), f(a[3]));
                        continue;
                    }
                    op::CURVE_Y if n >= 4 => {
                        let a = &a[n - 4..];
                        self.t.path.cubic_to(f(a[0]), f(a[1]), f(a[2]), f(a[3]), f(a[2]), f(a[3]));
                        continue;
                    }
                    op::RECT if n >= 4 => {
                        let a = &a[n - 4..];
                        self.t.path.rect(f(a[0]), f(a[1]), f(a[2]), f(a[3]));
                        continue;
                    }
                    op::CLOSE => {
                        self.t.path.close();
                        continue;
                    }
                    op::FILL | op::FILL_OLD => {
                        self.paint_path(Some(FillRule::NonZero), false, false);
                        continue;
                    }
                    op::EO_FILL => {
                        self.paint_path(Some(FillRule::EvenOdd), false, false);
                        continue;
                    }
                    op::END_PATH => {
                        self.paint_path(None, false, false);
                        continue;
                    }
                    op::CLIP => {
                        self.t.pending_clip = Some(FillRule::NonZero);
                        continue;
                    }
                    op::EO_CLIP => {
                        self.t.pending_clip = Some(FillRule::EvenOdd);
                        continue;
                    }
                    op::SAVE => {
                        if self.t.saved.len() >= super::MAX_SAVED {
                            self.t.unsaved += 1;
                        } else {
                            self.t.saved.push(self.t.gs.clone());
                        }
                        continue;
                    }
                    op::RESTORE => {
                        if self.t.unsaved > 0 {
                            self.t.unsaved -= 1;
                        } else if self.t.saved.len() > self.t.floor {
                            self.t.gs = self.t.saved.pop().unwrap();
                        }
                        continue;
                    }
                    op::STROKE => {
                        self.paint_path(None, true, false);
                        continue;
                    }
                    op::RGB | op::RGB_S if n >= 3 => {
                        let v = [f(a[n - 3]) as f32, f(a[n - 2]) as f32, f(a[n - 1]) as f32];
                        self.set_rgb(o == op::RGB_S, &v);
                        continue;
                    }
                    op::SC | op::SCN if n == 3 && !self.t.no_color && Arc::ptr_eq(&self.t.gs.fill.cs, &self.rgb) => {
                        let v = [f(a[0]) as f32, f(a[1]) as f32, f(a[2]) as f32];
                        self.set_rgb(false, &v);
                        continue;
                    }
                    op::GRAY | op::GRAY_S if n >= 1 => {
                        self.set_color(o == op::GRAY_S, self.gray.clone(), &[f(a[n - 1]) as f32]);
                        continue;
                    }
                    op::WIDTH if n >= 1 => {
                        self.t.gs.line.width = f(a[n - 1]);
                        continue;
                    }
                    op::TD if n >= 2 => {
                        self.move_line(finite(f(a[n - 2])), finite(f(a[n - 1])));
                        continue;
                    }
                    op::BT | op::ET => {
                        self.text_op(KEYWORDS[o as usize], &[]);
                        continue;
                    }
                    op::TM if n >= 6 => {
                        let a = &a[n - 6..];
                        self.text_matrix([f(a[0]), f(a[1]), f(a[2]), f(a[3]), f(a[4]), f(a[5])]);
                        continue;
                    }
                    _ => {}
                }
            } else {
                match o {
                    op::TF if n == 2 && a[1] < REF => {
                        if let Some((i, Object::Name(name))) = code.obj(a[0]) {
                            let size = finite(f(a[1]));
                            match &cx.font {
                                Some((at, known)) if *at == i => {
                                    // The same font again and again is the rule: its count, which
                                    // every thread shares, is left alone.
                                    let same = match (&self.t.gs.text.font, known) {
                                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                                        (None, None) => true,
                                        _ => false,
                                    };
                                    if !same {
                                        self.t.gs.text.font = known.clone();
                                    }
                                    self.t.gs.text.size = size;
                                }
                                _ => {
                                    self.set_font(Some(name), size);
                                    cx.font = Some((i, self.t.gs.text.font.clone()));
                                }
                            }
                            continue;
                        }
                    }
                    op::TJ if n >= 1 => {
                        if let Some(s) = code.string(a[n - 1]) {
                            self.show_bytes(s);
                            continue;
                        }
                    }
                    op::TJ_A if n >= 1 => {
                        if let Some(items) = code.array(a[n - 1]) {
                            self.show_bits(items.iter().filter_map(|&v| match code.val(v) {
                                Val::Num(x) => Some(Bit::Shift(finite(x))),
                                Val::Str(s) => Some(Bit::Str(s)),
                                _ => None,
                            }));
                            continue;
                        }
                        if let Some((_, Object::Array(items))) = code.obj(a[n - 1]) {
                            self.show(items);
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            cx.st.clear();
            cx.st.extend(a.iter().map(|&v| code.object(v)));
            self.op(KEYWORDS[o as usize], &cx.st, &mut lx);
        }
        (oi as u32, vi as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code::tokenize;

    /// What the operators that only change the state do to it, each setting told by its place.
    #[derive(Clone, Default, PartialEq, Debug)]
    struct Model {
        fill: (Pos, Pos),
        stroke: (Pos, Pos),
        width: Pos,
        cap: Pos,
        font: Pos,
        matrix: Vec<Pos>,
    }

    /// Runs `ops`; `found` says whether the colour spaces that have to be looked up are there.
    fn run(code: &Code, ops: &[Pos], saved: usize, found: bool) -> (Model, Vec<Model>, Vec<Pos>) {
        let mut gs = Model::default();
        let mut stack: Vec<Model> = (0..saved).map(|i| Model { width: (9, i as u32), ..Default::default() }).collect();
        let mut marks = Vec::new();
        for &p in ops {
            let w = code.ops[p.0 as usize];
            match (w & 0xff) as u8 {
                op::SAVE => stack.push(gs.clone()),
                op::RESTORE => {
                    if let Some(g) = stack.pop() {
                        gs = g;
                    }
                }
                op::GRAY | op::RGB | op::CMYK => gs.fill = (p, p),
                op::GRAY_S | op::RGB_S | op::CMYK_S => gs.stroke = (p, p),
                op::CS if found || space(code, w, p) == Space::Device => gs.fill = (p, p),
                op::CS_S if found || space(code, w, p) == Space::Device => gs.stroke = (p, p),
                op::CS | op::CS_S => {}
                op::SC | op::SCN => gs.fill.1 = p,
                op::SC_S | op::SCN_S => gs.stroke.1 = p,
                op::WIDTH => gs.width = p,
                op::CAP => gs.cap = p,
                op::TF => gs.font = p,
                op::CM | op::GS => gs.matrix.push(p),
                op::BMC | op::EMC => marks.push(p),
                o => panic!("{o}"),
            }
        }
        (gs, stack, marks)
    }

    #[test]
    fn what_lasts_is_enough() {
        let words: [&str; 26] = [
            "q", "q", "Q", "Q", ".5 g", "1 0 0 rg", "0 0 0 1 k", "0 G", "0 1 0 RG", "2 w", "1 J", "/F1 9 Tf", "/F2 7 Tf", "/F1 5 Tf",
            "1 0 0 1 3 4 cm", "/M BMC EMC", "/DeviceRGB cs", "/Cs1 cs", ".1 .2 .3 scn", ".4 sc", "/DeviceGray CS", "/Cs2 CS", ".7 SCN",
            "/G1 gs", "5 /G2 gs", "5 /G3 gs",
        ];
        let mut x = 0x2545_f491u32;
        let mut rnd = |n: usize| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as usize % n
        };
        let (mut told, mut fewer) = (0, 0);
        for round in 0..6000 {
            // The plan begins once the places to fall in step are taken.
            let mut src = "n ".repeat(crate::code::SYNCS + 2);
            for _ in 0..rnd(40) {
                src.push_str(words[rnd(words.len())]);
                src.push(' ');
            }
            let code = tokenize(src.as_bytes(), true, true);
            let saved = rnd(4);
            let mut out = Lasting::default();
            if !lasting(&code, &code.states, saved, &mut out) {
                continue;
            }
            told += 1;
            fewer += (out.live.len() < code.states.len()) as usize;
            for found in [false, true] {
                assert_eq!(run(&code, &out.live, saved, found), run(&code, &code.states, saved, found), "{round}: {src}");
            }
            // Whatever is looked up by name is still looked up.
            for &p in &code.states {
                let w = code.ops[p.0 as usize];
                let o = (w & 0xff) as u8;
                let looks = o == op::TF || o == op::GS || (matches!(o, op::CS | op::CS_S) && space(&code, w, p) == Space::Named);
                // The name is the first operand of `Tf` and the last of the others.
                let named = |q: &Pos| match code.obj(code.vals[q.1 as usize + (o != op::TF) as usize * ((code.ops[q.0 as usize] >> 8 & 0xff) as usize - 1)]) {
                    Some((_, Object::Name(n))) => Some(n.as_bytes().to_vec()),
                    _ => None,
                };
                let same = |q: &Pos| code.ops[q.0 as usize] & 0xff == w & 0xff && named(q) == named(&p);
                assert!(!looks || out.live.iter().chain(&out.warm).any(same), "{round}: {src}");
            }
        }
        assert!(told > 3000 && fewer > 2000, "{told} {fewer}");
    }

    #[test]
    fn patterns_are_left_alone() {
        let lead = "n ".repeat(crate::code::SYNCS + 2);
        let mut out = Lasting::default();
        let code = tokenize(format!("{lead}/Pattern cs /P1 scn 1 g").as_bytes(), true, true);
        assert!(!lasting(&code, &code.states, 0, &mut out));
        let code = tokenize(format!("{lead}1 g /Pattern cs /P1 scn").as_bytes(), true, true);
        assert!(lasting(&code, &code.states, 0, &mut out));
        assert_eq!(out.live, code.states[1..]);
        // A `Q` with nothing to restore.
        let code = tokenize(format!("{lead}1 g Q 2 w").as_bytes(), true, true);
        assert!(!lasting(&code, &code.states, 0, &mut out));
        assert!(lasting(&code, &code.states, 1, &mut out));
        assert_eq!(out.live, code.states[1..]);
    }

    #[test]
    fn parts_build_the_same_path() {
        let mut seed = 7u64;
        let mut rnd = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut found = 0;
        for round in 0..6 {
            let mut src = "n ".repeat(crate::code::SYNCS + 2);
            for _ in 0..60_000 {
                let (a, b) = (rnd(900), rnd(900));
                // What breaks a run is rare: an operand that is no number, one that is missing, paint.
                let s = match rnd(if round == 0 { 12 } else { 30_000 }) {
                    0 => "1 l ".to_string(),
                    1 => "/N 2 l ".to_string(),
                    2 => "S ".to_string(),
                    3 => "0 g ".to_string(),
                    4 => "word ".to_string(),
                    _ => match rnd(16) {
                        0 | 1 => format!("{a} {b} m "),
                        2 => format!("{a} {b} m {b} {a} m "),
                        3 => format!("{a} {b} 3 4 re "),
                        4 => format!("{a} {b} {b} {a} 5 6 c "),
                        5 => format!("{a} {b} 7 8 v "),
                        6 => format!("{a} {b} 9 1 y "),
                        7 | 8 => "h ".to_string(),
                        9 => format!("0 {a} {b} l "),
                        _ => format!("{a}.5 {b} l "),
                    },
                };
                src.push_str(&s);
            }
            let code = tokenize(src.as_bytes(), true, true);
            let mut k = 0;
            while k < code.parts.len() {
                let mut n = 1;
                while k + n < code.parts.len() && code.parts[k + n].0 == code.parts[k + n - 1].1 {
                    n += 1;
                }
                let run = &code.parts[k..k + n];
                k += n;
                for &(from, to) in run {
                    assert!(to.0 - from.0 >= crate::code::PART);
                    assert!(matches!((code.ops[from.0 as usize] & 0xff) as u8, op::MOVE | op::RECT));
                    for &w in &code.ops[from.0 as usize..to.0 as usize] {
                        assert!(w & NUMERIC != 0 && matches!((w & 0xff) as u8, op::MOVE | op::LINE | op::CURVE | op::CURVE_V | op::CURVE_Y | op::RECT | op::CLOSE));
                    }
                }
                // One after the other onto a path that ends in a move, as onto any other.
                for lead in 0..2 {
                    let mut whole = Path::new();
                    let mut joined = Path::new();
                    for p in [&mut whole, &mut joined] {
                        p.move_to(1.0, 2.0);
                        if lead == 1 {
                            p.line_to(3.0, 4.0);
                        }
                    }
                    let all = build(&code, run[0].0, run[n - 1].1);
                    build_onto(&mut whole, &code, run[0].0, run[n - 1].1);
                    for &(from, to) in run {
                        joined.extend(&build(&code, from, to));
                    }
                    assert_eq!(whole.verbs, joined.verbs, "{round}");
                    assert_eq!(whole.pts, joined.pts, "{round}");
                    assert_eq!(whole.current(), joined.current());
                    // The move it ended in is gone, as a move after a move is.
                    assert_eq!(whole.verbs.len(), 2 * lead + all.verbs.len());
                    found += n;
                }
            }
        }
        assert!(found > 40, "{found}");
    }
}
