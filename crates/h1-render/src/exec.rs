//! Content that arrives in pieces.
//!
//! A page whose content is hundreds of megabytes is inflated and read by every core at once (see
//! `h1_core::pflate` and [`crate::code`]) while this thread runs it, piece by piece, in order. Between
//! two pieces the usual lexer reads on from where the last one stopped until it stands on a place the
//! code of the next one knows; from there the code is run, which needs no reading at all.

use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use h1_core::doc::Document;
use h1_core::geom::{Matrix, Point};
use h1_core::object::{Dict, Name, ObjRef, Object};
use h1_core::path::Path;
use h1_core::pflate::Side;
use h1_core::raster::FillRule;
use h1_core::sys::pool;
use h1_font::Font;

use super::text::{Bit, finite};
use super::{Cache, Cat, GState, Interp, Layers, Res};
use crate::canvas::Canvas;
use crate::code::{Code, KEYWORDS, NUMERIC, Pos, REF, Val, op};
use crate::content::ContentLexer;
use crate::tape::Tape;

/// Bytes left over from a piece beyond which they are no longer taken for the operands of one
/// operator: the rest of the content is then read in one go at the end.
const MAX_CARRY: usize = 1 << 20;
/// Operators from which a stretch of code is worth a unit of its own.
const UNIT_OPS: u32 = 2048;
/// Saved states and resources a unit may be given.
const UNIT_SAVED: usize = 64;
/// Parts of a run that builds a path that are worth several threads.
const PARTS: usize = 4;
const UNIT_RESOURCES: usize = 4096;

/// The content of a page on its way in.
#[derive(Default)]
pub struct Feed<'f> {
    /// What the pieces so far left unrun: the start of an operator whose end has not come.
    carry: Vec<u8>,
    /// Set once the pieces can no longer be told apart (an inline image, operands without end):
    /// all that is left, to be run when it is complete.
    rest: Option<Vec<u8>>,
    /// Who runs the stretches of code that can be run out of order.
    fleet: Option<&'f Fleet<'f>>,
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

impl<'f> Feed<'f> {
    /// A feed that hands the stretches of code that allow it to `fleet`.
    pub fn with(fleet: &'f Fleet<'f>) -> Feed<'f> {
        Feed { fleet: Some(fleet), ..Feed::default() }
    }

    /// The line feed that goes between two content streams.
    pub fn gap(&mut self) {
        match &mut self.rest {
            Some(r) => r.push(b'\n'),
            None => self.carry.push(b'\n'),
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
    os: f64,
    dev: f64,
    deadline: Option<Instant>,
    tape: Tape,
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
}

/// Units waiting for a thread, and those that were run.
pub struct Fleet<'d> {
    doc: &'d Document,
    layers: &'d Layers,
    queue: Mutex<VecDeque<(usize, Unit)>>,
    done: Mutex<HashMap<usize, Done>>,
    news: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl<'d> Fleet<'d> {
    pub fn new(doc: &'d Document, layers: &'d Layers) -> Fleet<'d> {
        Fleet { doc, layers, queue: Mutex::new(VecDeque::new()), done: Mutex::new(HashMap::new()), news: Condvar::new() }
    }

    /// Runs a unit that waits, if there is one.
    pub fn help(&self) -> bool {
        let Some((slot, unit)) = lock(&self.queue).pop_front() else { return false };
        let done = catch_unwind(AssertUnwindSafe(|| unit.run(self.doc, self.layers))).unwrap_or(Done { tape: None, lost: true, stopped: false });
        lock(&self.done).insert(slot, done);
        self.news.notify_all();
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

impl Side for Fleet<'_> {
    fn waiting(&self) -> bool {
        !lock(&self.queue).is_empty()
    }

    fn work(&self) -> bool {
        self.help()
    }
}

impl Unit {
    fn run(self, doc: &Document, layers: &Layers) -> Done {
        let _p = h1_core::prof!("feed.unit");
        let Unit { code, from, to, snap } = self;
        let mut cache = Cache::default();
        cache.fonts = snap.fonts;
        cache.fallback_font = snap.fallback_font;
        cache.next_key = snap.next_key;
        let mut it = Interp::new(doc, &mut cache, layers, Canvas::taped(snap.tape), snap.base, snap.deadline);
        it.t.gs = snap.gs;
        it.t.saved = snap.saved;
        it.t.unsaved = snap.unsaved;
        it.t.hidden = snap.hidden;
        it.t.marks = snap.marks;
        it.res = snap.res;
        it.res_cache = snap.res_cache;
        it.res_keep = snap.res_keep;
        it.os = snap.os;
        it.dev = snap.dev;
        it.text.stale = true;
        it.run_ops(&code, &mut Cx::default(), from, to);
        // A unit ends where it began: with no path and outside any text.
        let lost = it.lost || !it.t.path.is_empty() || it.text.inside || !it.t.canvas.can_dab();
        let stopped = it.stopped && !it.lost;
        Done { tape: if lost { None } else { it.into_canvas().into_tape() }, lost, stopped }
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
        if self.ops & 0x3ff == 0 {
            if let Some(d) = self.deadline {
                if Instant::now() >= d {
                    self.stopped = true;
                }
            }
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
            if self.stopped {
                return Part::Ended(data.len());
            }
            self.op(op, &st, &mut lx);
            st.clear();
        }
    }

    /// Takes the next bytes of the content.
    pub fn feed(&mut self, feed: &mut Feed, bytes: &[u8]) {
        if self.stopped {
            return;
        }
        if let Some(r) = &mut feed.rest {
            r.extend_from_slice(bytes);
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
        self.settle(feed, false);
        if self.stopped {
            return;
        }
        if let Some(r) = &mut feed.rest {
            r.extend_from_slice(bytes);
            return;
        }
        let Some(&(last, ..)) = code.sync.last() else { return self.feed(feed, bytes) };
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
    }

    /// Runs what is left once the content is complete.
    pub fn feed_end(&mut self, feed: &mut Feed) {
        if let Some(fleet) = feed.fleet {
            // Whatever units are left, on every thread.
            let _p = h1_core::prof!("feed.settle");
            let n = pool().threads();
            pool().run(n, |_| while fleet.help() {});
        }
        self.settle(feed, true);
        let buf = feed.rest.take().unwrap_or_else(|| std::mem::take(&mut feed.carry));
        if !self.stopped {
            self.run(&buf);
        }
    }

    /// Whether what follows can be run by somebody else, given only the graphics state.
    fn can_fork(&self) -> bool {
        let t = &self.t;
        self.depth == 0
            && self.glyph_depth == 0
            && self.active.is_empty()
            && t.floor == 0
            && t.path.is_empty()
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
                if let Some((e, l)) = s.ends(self.t.path.is_empty(), !self.text.inside)
                    && l.0 >= e.0.saturating_add(UNIT_OPS)
                    && e.0 >= at.0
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
                        if lasting(code, &states[lo..hi], self.t.saved.len(), &mut out) {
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
            os: self.os,
            dev: self.dev,
            deadline: self.deadline,
            tape,
        }
    }

    /// Hands a unit to the fleet. What is painted from now on goes after what the unit paints.
    fn launch(&mut self, feed: &mut Feed, unit: Unit) {
        let Some(fleet) = feed.fleet else { return };
        let Some(side) = self.t.canvas.tape().map(|t| t.side()) else { return };
        let Some(so_far) = self.t.canvas.swap_tape(side) else { return };
        if feed.main.is_none() {
            feed.main = Some(so_far);
        } else {
            feed.pending.push_back(Pending::Tape(so_far));
        }
        let slot = feed.units;
        feed.units += 1;
        lock(&fleet.queue).push_back((slot, unit));
        feed.pending.push_back(Pending::Unit(slot));
        // No more waiting than there are hands for.
        let most = 2 * pool().threads() + 2;
        loop {
            self.settle(feed, false);
            if feed.pending.len() <= 2 * most || !fleet.help() {
                break;
            }
        }
    }

    /// Puts on the tape of the page what the units that are over painted, in order; with `wait`,
    /// all of them.
    fn settle(&mut self, feed: &mut Feed, wait: bool) {
        let Some(fleet) = feed.fleet else { return };
        let Some(main) = &mut feed.main else { return };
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
        if feed.pending.is_empty()
            && let Some(main) = feed.main.take()
            && let Some(last) = self.t.canvas.swap_tape(main)
            && let Some(main) = self.t.canvas.tape()
        {
            main.append(last);
        }
    }

    /// Runs the code as [`Interp::run_ops`] does, with the long runs of operators that only build
    /// a path built by several threads, a part each.
    fn run_built(&mut self, code: &Code, cx: &mut Cx, mut at: Pos, to: usize) -> Pos {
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
            let _p = h1_core::prof!("feed.build");
            let built: Vec<Mutex<Option<Path>>> = run.iter().map(|_| Mutex::new(None)).collect();
            pool().run(n, |i| *lock(&built[i]) = Some(build(code, run[i].0, run[i].1)));
            for (b, &(from, end)) in built.into_iter().zip(run) {
                let b = b.into_inner().unwrap_or_else(|e| e.into_inner());
                self.t.path.extend(&b.unwrap_or_else(|| build(code, from, end)));
                at = end;
            }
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
            if w & NUMERIC != 0 {
                match o {
                    op::MOVE if n >= 2 => {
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
                    op::STROKE => {
                        self.paint_path(None, true, false);
                        continue;
                    }
                    op::RGB | op::RGB_S if n >= 3 => {
                        let v = [f(a[n - 3]) as f32, f(a[n - 2]) as f32, f(a[n - 1]) as f32];
                        self.set_color(o == op::RGB_S, self.rgb.clone(), &v);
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
