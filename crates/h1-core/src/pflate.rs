//! A deflate stream decoded by several threads, in order and in pieces.
//!
//! Deflate has no entry points, but a decoder can start at any block without knowing the 32 KiB before
//! it (see `inflate`). The compressed data are cut in chunks, and
//!
//! * *guesses* look for a block near the beginning of a chunk and decode from there, with marks, to the
//!   first block that starts in the next chunk;
//! * the *chain* follows the stream in order. A guess that starts exactly where the chain has got to is
//!   what the chain would have decoded, and is taken whole; any other is dropped, and the chain decodes
//!   that stretch itself. So the result is always that of decoding in order;
//! * each piece is then turned into bytes and given to `map`, on whatever thread is free, and what
//!   `map` makes of it goes to `sink`, in order, on the calling thread.
//!
//! Where one piece ends and the next begins does not depend on which guesses got there in time, nor on
//! how many threads there are: what is decoded from the block the chain is at to the first one that
//! begins in the next chunk is cut every `piece` bytes, whoever decoded it. Whoever gets the pieces may
//! do with each what cannot be told apart from doing it with all of them only up to rounding, and the
//! same stream then gives the same result every time.
//!
//! Memory stays bounded: no more than a few pieces per thread are alive at a time.

use crate::inflate::{self, Inflater, MARK, Step, WINDOW};
use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How the work is cut.
#[derive(Clone, Copy, Debug)]
pub struct Cuts {
    pub threads: usize,
    /// Compressed bytes in a chunk.
    pub chunk: usize,
    /// The most bytes in a piece: what a chunk decodes to is cut at every multiple of it. Data that
    /// deflate well would otherwise make pieces many times longer than the rest, and the last ones
    /// are waited for with nothing else left to do.
    pub piece: usize,
}

impl Cuts {
    pub fn new(threads: usize) -> Cuts {
        Cuts { threads, chunk: 512 << 10, piece: 3 << 20 }
    }
}

/// Compressed size from which several threads pay for themselves.
pub const WORTH: usize = 4 << 20;

/// How far into a chunk a block is looked for, in bits, and how many false ones are tried.
const SEARCH: u64 = 256 << 13;
const TRIES: usize = 8;
/// Guesses in a row that come to nothing before giving up on them.
const PATIENCE: usize = 8;
/// A guess that decodes to more than this many times its chunk is left to the chain.
const MOST_RATIO: usize = 64;
/// The room a guess starts with, in times its chunk: enough for what packs well, as long lists of
/// numbers do, since making more of it half way costs as much as decoding a good part of it. Room
/// that is never written to takes up no memory.
const FIRST_RATIO: usize = 16;
/// Symbols that make an error in a guess one of the stream, and not of a false start.
const TRUSTED: usize = 128 << 10;
/// Room past the end of a piece: more than the longest match.
const SLACK: usize = 640;
/// How long a thread with nothing to do waits before it looks for side work again.
const IDLE: Duration = Duration::from_micros(500);
/// Guesses whose time is kept, to know what one usually takes.
const PACES: usize = 16;
/// How many times the usual a guess takes on a thread that lags: one on a core that is slower than the
/// others, or that it has to share.
const LAG: u64 = 2;

/// What was decoded from a block found in a chunk.
struct Guess {
    start: u64,
    end: u64,
    step: Step,
    /// `WINDOW` marks, then `len` symbols.
    syms: Vec<u16>,
    len: usize,
}

enum Slot {
    /// Since when, and whether by a thread that lags.
    Running(Instant, bool),
    Ready(Option<Guess>),
}

impl Slot {
    /// The room of a guess that is of no use, to decode another in.
    fn room(self) -> Option<Vec<u16>> {
        match self {
            Slot::Ready(Some(g)) => Some(g.syms),
            _ => None,
        }
    }
}

/// A piece before it is bytes.
enum Raw {
    /// Those symbols of a guess, with the bytes that came before the guess.
    Marked(Arc<Guess>, Arc<Vec<u8>>, Range<usize>),
    /// Those of the bytes: before them are some of the window, and after them whatever was there.
    Plain(Vec<u8>, Range<usize>),
}

struct Chain<'a> {
    /// Bit where the next piece starts, when no decoder is open.
    pos: u64,
    /// Chunk that piece ends in.
    chunk: usize,
    /// The last bytes decoded, `WINDOW` at most.
    window: Vec<u8>,
    /// How many of them are of the next piece: decoded beyond the end of the last one.
    over: usize,
    seq: usize,
    total: usize,
    misses: usize,
    /// A decoder stopped in the middle of the chunk.
    open: Option<Box<Inflater<'a>>>,
}

struct State<'a, T> {
    chain: Option<Box<Chain<'a>>>,
    /// Chunk the chain is at.
    chunk: usize,
    slots: BTreeMap<usize, Slot>,
    /// The first chunk that may still be worth a guess.
    next_guess: usize,
    /// What the last guesses took, in nanoseconds for a whole chunk, how many there were, and what one
    /// usually takes.
    paces: [u64; PACES],
    paced: usize,
    usual: u64,
    raws: VecDeque<(usize, Raw)>,
    outs: BTreeMap<usize, T>,
    next_out: usize,
    /// Pieces that left the chain and have not reached the sink.
    in_flight: usize,
    last_seq: Option<usize>,
    ok: bool,
    stop: bool,
    spare: Vec<Vec<u16>>,
}

enum Task<'a, T> {
    Sink(T),
    Map(usize, Raw),
    Chain(Box<Chain<'a>>, Option<Guess>),
    Guess(usize, Option<Vec<u16>>),
}

/// Other work the threads of the pipeline take on: what the sink hands out to be done by whoever is
/// free. The threads that are not the caller do it first, so that it does not pile up.
pub trait Side: Sync {
    /// Whether there is some.
    fn waiting(&self) -> bool;
    /// Does one piece of it, if there is one.
    fn work(&self) -> bool;
    /// Room for the bytes of a piece: one that was used before is already in the caches and paid for.
    fn room(&self) -> Vec<u8> {
        Vec::new()
    }
}

struct Pipeline<'a, T, M> {
    side: Option<&'a dyn Side>,
    body: &'a [u8],
    max: usize,
    /// Bits in a chunk.
    chunk: u64,
    chunks: usize,
    cuts: Cuts,
    map: M,
    state: Mutex<State<'a, T>>,
    news: Condvar,
}

/// Decodes the raw deflate stream `body` (see `inflate::zlib_body`), `max` bytes of it at most, in
/// pieces. `map` gets each piece and its number on some thread, and `sink` what `map` returned, in order,
/// on this one; when it says `false` the rest is dropped. Returns whether the stream was complete and
/// valid, and all of it was taken.
pub fn inflate_map<T, M, S>(body: &[u8], max: usize, cuts: Cuts, map: M, sink: S) -> bool
where
    T: Send,
    M: Fn(usize, Vec<u8>) -> T + Sync,
    S: FnMut(T) -> bool,
{
    let mut sink = sink;
    let map = |seq, mut bytes: Vec<u8>, piece: Range<usize>| {
        bytes.truncate(piece.end);
        bytes.drain(..piece.start);
        map(seq, bytes)
    };
    inflate_map_beside(body, max, cuts, map, |t| t.is_none_or(&mut sink), None)
}

/// [`inflate_map`] whose threads also do the work of `side`, all of it before it returns. `map` is told
/// which of the bytes it gets are the piece: the rest are of other pieces, there because the room they
/// come in is used again and again, and is not written where it does not have to be. `sink` is
/// first called with `None`, as soon as the others are at work: what the caller has to do before the
/// first piece gets there is best done then.
pub fn inflate_map_beside<T, M, S>(body: &[u8], max: usize, cuts: Cuts, map: M, mut sink: S, side: Option<&dyn Side>) -> bool
where
    T: Send,
    M: Fn(usize, Vec<u8>, Range<usize>) -> T + Sync,
    S: FnMut(Option<T>) -> bool,
{
    let cuts = Cuts { threads: cuts.threads.max(1), chunk: cuts.chunk.max(1024), piece: cuts.piece.max(WINDOW) };
    let chunk = cuts.chunk as u64 * 8;
    let chunks = (body.len() as u64 * 8).div_ceil(chunk).max(1) as usize;
    let p = Pipeline {
        side,
        body,
        max,
        chunk,
        chunks,
        cuts,
        map,
        state: Mutex::new(State {
            chain: Some(Box::new(Chain {
                pos: 0,
                chunk: 0,
                window: Vec::new(),
                over: 0,
                seq: 0,
                total: 0,
                misses: 0,
                open: None,
            })),
            chunk: 0,
            slots: BTreeMap::new(),
            // Alone, there is nobody to guess ahead of the chain.
            next_guess: if cuts.threads > 1 { 1 } else { chunks },
            paces: [0; PACES],
            paced: 0,
            usual: 0,
            raws: VecDeque::new(),
            outs: BTreeMap::new(),
            next_out: 0,
            in_flight: 0,
            last_seq: None,
            ok: true,
            stop: false,
            spare: Vec::new(),
        }),
        news: Condvar::new(),
    };
    std::thread::scope(|scope| {
        for i in 1..cuts.threads {
            // Fewer threads than wanted will do.
            let p = &p;
            let _ = std::thread::Builder::new().spawn_scoped(scope, move || p.work(None, slowness(cuts.threads - i)));
        }
        {
            let _alarm = Alarm(&p);
            if !sink(None) {
                p.lock().stop = true;
                p.news.notify_all();
            }
        }
        p.work(Some(&mut |t| sink(Some(t))), 1);
    });
    let mut st = p.lock();
    let ok = st.ok && !st.stop;
    // The room of the guesses is much to give back, and the caller has better things to do.
    let mut spare = std::mem::take(&mut st.spare);
    spare.extend(std::mem::take(&mut st.slots).into_values().filter_map(Slot::room));
    drop(st);
    crate::sys::drop_aside(spare);
    ok
}

/// How many times slower than it is the `i`th thread from the last makes believe to be: a way to see,
/// when profiling, what cores of two speeds do to the pipeline. `H1_SLOW=N:K` makes N threads K times
/// slower.
fn slowness(_i: usize) -> u32 {
    #[cfg(feature = "prof")]
    if let Ok(v) = std::env::var("H1_SLOW") {
        let mut it = v.split(':').map(|x| x.parse::<usize>().unwrap_or(0));
        let (n, k) = (it.next().unwrap_or(0), it.next().unwrap_or(3));
        if _i <= n {
            return k.max(1) as u32;
        }
    }
    1
}

/// Waits as long as a thread `slow` times slower would still be busy with what was begun at `t`.
#[inline(always)]
fn late(slow: u32, t: Option<Instant>) {
    if let Some(t) = t.filter(|_| slow > 1) {
        std::thread::sleep(t.elapsed() * (slow - 1));
    }
}

/// The same for bytes that are already plain: `map` gets each piece of `piece` bytes and its number on
/// some thread, and `sink` the piece and what `map` returned, in order, on this one; when it says
/// `false` the rest is dropped. The pieces are cut anywhere. Returns whether all of them were taken.
pub fn map_beside<T, M, S>(bytes: &[u8], piece: usize, threads: usize, map: M, mut sink: S, side: Option<&dyn Side>) -> bool
where
    T: Send,
    M: Fn(usize, &[u8]) -> T + Sync,
    S: FnMut(&[u8], T) -> bool,
{
    struct Plain<T> {
        /// The next piece nobody has taken.
        next: usize,
        /// The next piece for the sink.
        out: usize,
        ready: BTreeMap<usize, T>,
        stop: bool,
    }
    let piece = piece.max(1);
    let n = bytes.len().div_ceil(piece);
    let part = |i: usize| &bytes[i * piece..((i + 1) * piece).min(bytes.len())];
    let state = Mutex::new(Plain { next: 0, out: 0, ready: BTreeMap::new(), stop: false });
    let news = Condvar::new();
    let lock = || state.lock().unwrap_or_else(|e| e.into_inner());
    // How far ahead of the sink the others go.
    let ahead = 2 * threads.max(1) + 2;
    /// Lets the others go when the caller is done, or when a thread panics.
    struct Halt<'a, T>(&'a Mutex<Plain<T>>, &'a Condvar, bool);
    impl<T> Drop for Halt<'_, T> {
        fn drop(&mut self) {
            if self.2 || std::thread::panicking() {
                self.0.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
                self.1.notify_all();
            }
        }
    }
    let mut all = true;
    std::thread::scope(|scope| {
        for _ in 1..threads.min(n) {
            let _ = std::thread::Builder::new().spawn_scoped(scope, || {
                let _halt = Halt(&state, &news, false);
                let mut st = lock();
                while !st.stop {
                    if st.next < n && st.next < st.out + ahead {
                        let i = st.next;
                        st.next += 1;
                        drop(st);
                        let t = map(i, part(i));
                        st = lock();
                        st.ready.insert(i, t);
                        news.notify_all();
                    } else if side.is_some_and(|s| s.waiting()) {
                        drop(st);
                        side.unwrap().work();
                        st = lock();
                    } else {
                        // Side work comes without news.
                        st = news.wait_timeout(st, IDLE).unwrap_or_else(|e| e.into_inner()).0;
                    }
                }
            });
        }
        let _halt = Halt(&state, &news, true);
        let mut st = lock();
        while st.out < n && !st.stop {
            let i = st.out;
            let t = if let Some(t) = st.ready.remove(&i) {
                drop(st);
                t
            } else if st.next == i {
                st.next += 1;
                drop(st);
                map(i, part(i))
            } else {
                st = news.wait(st).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let go = sink(part(i), t);
            st = lock();
            st.out += 1;
            st.stop |= !go;
            all &= go;
            news.notify_all();
        }
        all &= st.out == n;
    });
    all
}

/// Makes the other threads stop if this one panics, instead of waiting for it.
struct Alarm<'p, 'a, T, M>(&'p Pipeline<'a, T, M>);
impl<T, M> Drop for Alarm<'_, '_, T, M> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.lock().stop = true;
            self.0.news.notify_all();
        }
    }
}

/// What each symbol stands for, given the bytes before the place where decoding began.
fn meanings(window: &[u8]) -> Box<[u8; 65536]> {
    let mut t: Box<[u8; 65536]> = vec![0u8; 65536].into_boxed_slice().try_into().unwrap();
    for (i, v) in t[..256].iter_mut().enumerate() {
        *v = i as u8;
    }
    // A shorter window is the end of one that would begin before the data.
    let at = MARK as usize + WINDOW - window.len();
    t[at..at + window.len()].copy_from_slice(window);
    t
}

/// Makes `buf` at least `len` bytes long. What it already holds stays as it is: nothing is written
/// that does not have to be, and nothing is moved, as growing it where it is would do.
fn at_least(buf: &mut Vec<u8>, len: usize) {
    if buf.capacity() < len {
        *buf = vec![0; len];
    } else if buf.len() < len {
        buf.resize(len, 0);
    }
}

/// Writes what `syms` stand for at the start of `out`, which is made that long if it is shorter.
fn plain_bytes(syms: &[u16], t: &[u8; 65536], out: &mut Vec<u8>) {
    at_least(out, syms.len());
    let (runs, rest) = syms.as_chunks::<8>();
    let (room, tail) = out[..syms.len()].as_chunks_mut::<8>();
    for (r, b) in runs.iter().zip(room) {
        // Two reads and one write for all eight, besides the table.
        let half = |r: &[u16]| {
            let w = r.iter().rev().fold(0u64, |w, &m| w << 16 | m as u64);
            let at = |i: u32| (t[(w >> (16 * i)) as u16 as usize] as u32) << (8 * i);
            at(0) | at(1) | at(2) | at(3)
        };
        *b = (half(&r[..4]) as u64 | (half(&r[4..]) as u64) << 32).to_le_bytes();
    }
    for (b, &m) in tail.iter_mut().zip(rest) {
        *b = t[m as usize];
    }
}

/// The window after `syms`, which come after `window`.
fn window_after(window: &[u8], syms: &[u16]) -> Vec<u8> {
    let t = meanings(window);
    let from = syms.len().saturating_sub(WINDOW);
    let keep = (WINDOW - (syms.len() - from)).min(window.len());
    let mut w = Vec::with_capacity(WINDOW);
    w.extend_from_slice(&window[window.len() - keep..]);
    w.extend(syms[from..].iter().map(|&m| t[m as usize]));
    w
}

impl<'a, T, M> Pipeline<'a, T, M> {
    fn lock(&self) -> MutexGuard<'_, State<'a, T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<T> State<'_, T> {
    /// Takes note of what a guess took, for a whole chunk, and tells whether that is far too long.
    fn lags(&mut self, took: u64) -> bool {
        self.paces[self.paced % PACES] = took;
        self.paced += 1;
        let n = self.paced.min(PACES);
        let mut v = self.paces;
        v[..n].sort_unstable();
        // The quick ones are never few: a slow thread makes fewer guesses in the same time.
        self.usual = v[n / 4];
        n >= 4 && took > LAG * self.usual
    }

    /// Whether the chain had better wait for the guess of its chunk than decode the stretch itself:
    /// when one is on its way, and neither late nor in the hands of a thread that lags.
    fn awaited(&self, c: usize) -> bool {
        match self.slots.get(&c) {
            Some(Slot::Running(since, lagging)) => !lagging && (self.usual == 0 || (since.elapsed().as_nanos() as u64) < self.usual + self.usual / 4),
            _ => false,
        }
    }
}

impl<'a, T, M> Pipeline<'a, T, M>
where
    T: Send,
    M: Fn(usize, Vec<u8>, Range<usize>) -> T + Sync,
{
    fn room(&self) -> Vec<u8> {
        self.side.map(|s| s.room()).unwrap_or_default()
    }

    /// Bit where a chunk ends.
    fn end_of(&self, chunk: usize) -> u64 {
        if chunk + 1 >= self.chunks { u64::MAX } else { (chunk as u64 + 1) * self.chunk }
    }

    fn work(&self, mut sink: Option<&mut dyn FnMut(T) -> bool>, slow: u32) {
        let _alarm = Alarm(self);
        let now = || (slow > 1).then(Instant::now);
        // A thread that lags keeps to what nobody waits for: side work, and guesses far ahead. What it
        // takes the others wait for, in order, for as long as it takes.
        let mut lagging = false;
        let mut st = self.lock();
        loop {
            // Once the chain is done little is left, and a thread that lags would be waited for.
            if st.stop || st.last_seq.is_some_and(|l| st.next_out > l || lagging) {
                drop(st);
                self.news.notify_all();
                // What is left beside it.
                while !lagging && self.side.is_some_and(|s| s.work()) {}
                return;
            }
            // Asked with the lock held: whoever hands out side work takes the lock before telling.
            let side = self.side.filter(|s| s.waiting());
            if let Some(s) = side.filter(|_| sink.is_none()) {
                drop(st);
                let t = now();
                s.work();
                late(slow, t);
                st = self.lock();
                continue;
            }
            let Some(task) = self.pick(&mut st, sink.is_some(), lagging) else {
                if let Some(s) = side {
                    drop(st);
                    let t = now();
                    s.work();
                    late(slow, t);
                    st = self.lock();
                } else {
                    let _p = crate::prof!("pflate.idle");
                    // Side work comes without news, and so does a guess being late.
                    st = self.news.wait_timeout(st, IDLE).unwrap_or_else(|e| e.into_inner()).0;
                }
                continue;
            };
            match task {
                Task::Sink(t) => {
                    drop(st);
                    let go = sink.as_mut().is_some_and(|s| s(t));
                    st = self.lock();
                    st.next_out += 1;
                    st.in_flight -= 1;
                    st.stop |= !go;
                }
                Task::Map(seq, raw) => {
                    drop(st);
                    let t = now();
                    let (bytes, piece, spare) = match raw {
                        Raw::Plain(b, piece) => (b, piece, None),
                        Raw::Marked(g, window, part) => {
                            let _p = crate::prof!("pflate.bytes");
                            let t = meanings(&window);
                            let mut b = self.room();
                            plain_bytes(&g.syms[WINDOW + part.start..WINDOW + part.end], &t, &mut b);
                            // Whoever is the last to be done with the guess leaves its room for another.
                            (b, 0..part.len(), Arc::into_inner(g).map(|g| g.syms))
                        }
                    };
                    let out = (self.map)(seq, bytes, piece);
                    late(slow, t);
                    st = self.lock();
                    st.outs.insert(seq, out);
                    st.spare.extend(spare);
                }
                Task::Chain(mut chain, guess) => {
                    drop(st);
                    let seq = chain.seq;
                    let t = now();
                    let (parts, last, ok, wasted) = {
                        let _p = crate::prof!("pflate.follow");
                        self.follow(&mut chain, guess)
                    };
                    late(slow, t);
                    let n = parts.len();
                    chain.seq += n - 1;
                    st = self.lock();
                    st.spare.extend(wasted);
                    st.in_flight += n;
                    st.raws.extend(parts.into_iter().enumerate().map(|(i, r)| (seq + i, r)));
                    let seq = seq + n - 1;
                    st.ok &= ok;
                    st.chunk = chain.chunk;
                    // Guesses for chunks left behind.
                    let ahead = st.slots.split_off(&chain.chunk);
                    let behind = std::mem::replace(&mut st.slots, ahead);
                    st.spare.extend(behind.into_values().filter_map(Slot::room));
                    if last {
                        st.last_seq = Some(seq);
                        st.next_guess = self.chunks;
                        // Guesses nobody will look at: their room is not given back with the lock held.
                        let rest = std::mem::take(&mut st.slots);
                        st.spare.extend(rest.into_values().filter_map(Slot::room));
                    } else {
                        if chain.misses >= PATIENCE {
                            st.next_guess = self.chunks;
                        }
                        st.next_guess = st.next_guess.max(chain.chunk);
                        st.chain = Some(chain);
                    }
                }
                Task::Guess(c, spare) => {
                    drop(st);
                    let t = now();
                    let began = Instant::now();
                    let got = {
                        let _p = crate::prof!("pflate.guess");
                        self.guess(c, spare)
                    };
                    late(slow, t);
                    let took = began.elapsed().as_nanos() as u64;
                    st = self.lock();
                    // The caller is never taken for one that lags: there has to be somebody for everything.
                    if let Some(bits) = got.as_ref().map(|g| g.end - g.start).filter(|&b| b >= self.chunk / 4) {
                        lagging = st.lags((took as u128 * self.chunk as u128 / bits as u128) as u64) && sink.is_none();
                    }
                    if st.last_seq.is_none() && c >= st.chunk {
                        st.slots.insert(c, Slot::Ready(got));
                    } else if let Some(g) = got {
                        st.spare.push(g.syms);
                    }
                }
            }
            self.news.notify_all();
        }
    }

    /// The most urgent thing to do: what frees memory first.
    fn pick(&self, st: &mut State<'a, T>, caller: bool, lagging: bool) -> Option<Task<'a, T>> {
        if caller && let Some(t) = st.outs.remove(&st.next_out) {
            return Some(Task::Sink(t));
        }
        if !lagging && let Some((seq, raw)) = st.raws.pop_front() {
            return Some(Task::Map(seq, raw));
        }
        if !lagging
            && st.in_flight < self.cuts.threads + 2
            && let Some(chain) = &st.chain
        {
            let c = chain.chunk;
            let open = chain.open.is_some();
            if open || c == 0 || !st.awaited(c) {
                let mut chain = st.chain.take()?;
                let mut guess = None;
                if !open && c > 0 {
                    match st.slots.remove(&c) {
                        Some(Slot::Ready(g)) => {
                            chain.misses += g.is_none() as usize;
                            guess = g;
                        }
                        // Nobody will look at it any more.
                        _ => st.next_guess = st.next_guess.max(c + 1),
                    }
                }
                return Some(Task::Chain(chain, guess));
            }
        }
        if st.last_seq.is_none() && st.slots.len() < self.cuts.threads + 1 {
            // A thread that lags takes one the chain will not get to before it is done.
            let mut c = if lagging { st.next_guess.max(st.chunk + self.cuts.threads) } else { st.next_guess };
            while st.slots.contains_key(&c) {
                c += 1;
            }
            if c < self.chunks {
                if !lagging {
                    st.next_guess = c + 1;
                }
                st.slots.insert(c, Slot::Running(Instant::now(), lagging));
                return Some(Task::Guess(c, st.spare.pop()));
            }
        }
        None
    }

    /// Decodes from the first block that seems to begin in a chunk to the first one that begins after it.
    fn guess(&self, c: usize, spare: Option<Vec<u16>>) -> Option<Guess> {
        let from = c as u64 * self.chunk;
        let to = (from + self.chunk).min(from + SEARCH);
        let stop = self.end_of(c);
        let mut syms = spare.unwrap_or_default();
        let most = WINDOW + self.cuts.chunk.saturating_mul(MOST_RATIO);
        let want = (WINDOW + self.cuts.chunk.saturating_mul(FIRST_RATIO)).min(most);
        if syms.len() < want {
            syms = vec![0; want];
        }
        let mut at = from;
        for _ in 0..TRIES {
            let start = inflate::find_block(self.body, at, to)?;
            for (i, m) in syms[..WINDOW].iter_mut().enumerate() {
                *m = MARK + i as u16;
            }
            let mut inf = Inflater::at_bit(self.body, start);
            let mut op = WINDOW;
            let step = loop {
                let step = inf.run_marked(&mut syms, &mut op, stop);
                if step != Step::OutputFull || syms.len() >= most {
                    break step;
                }
                let n = (syms.len() * 2).min(most);
                syms.resize(n, 0);
            };
            if step == Step::OutputFull {
                // Too much to hold at once: the chain does it in pieces.
                return None;
            }
            let len = op - WINDOW;
            if step != Step::Error || len > TRUSTED {
                return Some(Guess { start, end: inf.bit_pos(), step, syms, len });
            }
            // Not a block after all.
            at = start + 1;
        }
        None
    }

    /// Takes the chain further: the pieces it got to, whether they are the last ones and whether the
    /// stream is still good, and the symbols of a guess that was of no use.
    fn follow(&self, ch: &mut Chain<'a>, guess: Option<Guess>) -> (Vec<Raw>, bool, bool, Option<Vec<u16>>) {
        let stop = self.end_of(ch.chunk);
        let room = self.max - ch.total.min(self.max);
        let piece = self.cuts.piece;
        let mut wasted = None;
        ch.seq += 1;
        if let Some(mut g) = guess {
            // A guess takes it that there is a whole window before it. When there is not, a match may
            // reach further back than the data go, and only the chain sees that it is an error.
            if ch.open.is_none() && g.start == ch.pos && ch.window.len() == WINDOW {
                // It decoded what comes next.
                ch.misses = 0;
                let mut last = g.step != Step::Boundary;
                let mut ok = g.step != Step::Error;
                if g.len > room {
                    g.len = room;
                    (last, ok) = (true, false);
                }
                let window = window_after(&ch.window, &g.syms[WINDOW..WINDOW + g.len]);
                let before = Arc::new(std::mem::replace(&mut ch.window, window));
                ch.pos = g.end;
                ch.chunk += 1;
                ch.total += g.len;
                let len = g.len;
                let g = Arc::new(g);
                // Cut where the chain would have cut it.
                let n = len.div_ceil(piece).max(1);
                let raws = (0..n).map(|i| Raw::Marked(g.clone(), before.clone(), i * piece..((i + 1) * piece).min(len))).collect();
                return (raws, last, ok, None);
            }
            ch.misses += 1;
            wasted = Some(g.syms);
        }
        let mut inf = ch.open.take().unwrap_or_else(|| Box::new(Inflater::at_bit(self.body, ch.pos)));
        let pre = ch.window.len();
        // The piece begins with what was decoded beyond the end of the last one.
        let start = pre - ch.over;
        // The decoder stops short of the end when a whole match does not fit: with some slack, it always
        // gets past the end of the piece.
        let need = (start + piece).min(pre + room) + SLACK;
        let mut buf = self.room();
        at_least(&mut buf, need);
        buf[..pre].copy_from_slice(&ch.window);
        let mut op = pre;
        let mut step = inf.run_until(&mut buf[..need], &mut op, stop);
        if op - pre > room || (op - pre == room && step != Step::Done) {
            (op, step) = (pre + room, Step::OutputFull);
        }
        ch.window = buf[op.saturating_sub(WINDOW)..op].to_vec();
        ch.total += op - pre;
        let (last, ok) = match step {
            Step::Done => (true, true),
            Step::Error => (true, false),
            Step::Boundary => {
                ch.pos = inf.bit_pos();
                ch.chunk += 1;
                (false, true)
            }
            Step::OutputFull if ch.total >= self.max => (true, false),
            Step::OutputFull => {
                ch.open = Some(inf);
                (false, true)
            }
        };
        // The piece ends where it would in a guess, which knows nothing of where the decoder stopped.
        // What there is beyond it waits for the next call, or is a piece now if the decoder is done here.
        let cut = op.min(start + piece);
        ch.over = if ch.open.is_some() { op - cut } else { 0 };
        let tail = (ch.over == 0 && cut < op).then(|| Raw::Plain(buf[cut..op].to_vec(), 0..op - cut));
        let mut raws = vec![Raw::Plain(buf, start..cut)];
        raws.extend(tail);
        (raws, last, ok, wasted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inflate::tests::sample;

    fn decode(z: &[u8], max: usize, cuts: Cuts) -> (Vec<u8>, bool, usize) {
        let mut out = Vec::new();
        let mut seqs = Vec::new();
        let ok = inflate_map(
            z,
            max,
            cuts,
            |seq, bytes| (seq, bytes),
            |(seq, bytes)| {
                seqs.push(seq);
                out.extend_from_slice(&bytes);
                true
            },
        );
        assert!(seqs.iter().enumerate().all(|(i, &s)| i == s));
        (out, ok, seqs.len())
    }

    #[test]
    fn same_as_in_order() {
        for (i, matches) in [0u32, 60, 200, 254].into_iter().enumerate() {
            let (z, plain, _) = sample(31 + i as u32, 60, 3000, matches);
            for threads in [1, 2, 4, 7] {
                for chunk in [1024, 3000, 20_000, 1 << 20] {
                    for piece in [WINDOW, 40_000, 100_000, 1 << 30] {
                        let (out, ok, _) = decode(&z, 1 << 30, Cuts { threads, chunk, piece });
                        assert!(ok && out == plain, "{matches} {threads} {chunk} {piece}");
                    }
                }
            }
        }
    }

    #[test]
    fn guesses_are_taken() {
        let (z, plain, _) = sample(3, 80, 3000, 180);
        let cuts = Cuts { threads: 4, chunk: 4096, piece: 1 << 30 };
        let (out, ok, pieces) = decode(&z, 1 << 30, cuts);
        assert!(ok && out == plain);
        // Had the chain decoded it all, there would be a piece per chunk at most; guesses make as many.
        assert!(pieces > z.len() / 4096 / 2, "{pieces}");
        // What a chunk comes to is given in parts when it is far more than a part.
        let cuts = Cuts { chunk: 1 << 16, ..cuts };
        let (out, ok, pieces) = decode(&z, 1 << 30, cuts);
        assert!(ok && out == plain);
        let (out, ok, parts) = decode(&z, 1 << 30, Cuts { piece: WINDOW, ..cuts });
        assert!(ok && out == plain);
        assert!(parts > 2 * pieces && parts >= plain.len() / (2 * WINDOW), "{parts} and {pieces} in {}", plain.len());
    }

    #[test]
    fn cuts_do_not_depend_on_who_decodes() {
        let lens = |z: &[u8], cuts: Cuts| {
            let mut lens = Vec::new();
            let ok = inflate_map(
                z,
                1 << 30,
                cuts,
                |_, bytes| bytes.len(),
                |n| {
                    lens.push(n);
                    true
                },
            );
            assert!(ok);
            lens
        };
        let mut cut = 0;
        for (i, matches) in [60u32, 200, 250, 254].into_iter().enumerate() {
            let (z, plain, _) = sample(71 + i as u32, 40, 3000, matches);
            for chunk in [1024, 4096, 1 << 16] {
                for piece in [WINDOW, 50_000, 1 << 30] {
                    // Alone there are no guesses: the chain decodes it all.
                    let alone = lens(&z, Cuts { threads: 1, chunk, piece });
                    assert_eq!(alone.iter().sum::<usize>(), plain.len());
                    assert!(alone.iter().all(|&n| n <= piece));
                    cut += alone.iter().filter(|&&n| n == piece).count();
                    // Who gets there first changes from one time to the next.
                    for threads in [2, 4, 7].repeat(4) {
                        assert!(lens(&z, Cuts { threads, chunk, piece }) == alone, "{matches} {threads} {chunk} {piece}");
                    }
                }
            }
        }
        // Some of what a chunk came to was longer than a piece.
        assert!(cut > 100, "{cut}");
    }

    #[test]
    fn matches_from_before_the_data() {
        // A stream that lost its beginning: its matches reach further back than the data go, which is an
        // error wherever decoding began.
        let (z, _, starts) = (0..).map(|i| sample(50 + i, 30, 3000, 200)).find(|(_, _, s)| s[20] % 8 == 0).unwrap();
        let mut cut = [0u8, 0, 0, 255, 255].repeat(205);
        cut.extend_from_slice(&z[starts[20] as usize / 8..]);
        let (plain, whole) = inflate::inflate(&cut, false, 0, 1 << 30);
        // Who gets there first changes from one time to the next.
        for threads in [1, 4].repeat(20) {
            let (out, ok, _) = decode(&cut, 1 << 30, Cuts { threads, chunk: 1024, piece: 1 << 16 });
            assert!(ok == whole && out == plain, "{threads}: {} bytes and not {}", out.len(), plain.len());
        }
    }

    #[test]
    fn capped_truncated_and_stopped() {
        let (z, plain, _) = sample(8, 40, 3000, 200);
        for threads in [1, 3] {
            let cuts = Cuts { threads, chunk: 2048, piece: 50_000 };
            let (out, ok, _) = decode(&z, 70_001, cuts);
            assert!(!ok && out == plain[..70_001]);
            let (out, ok, _) = decode(&z[..z.len() / 2], 1 << 30, cuts);
            assert!(!ok && plain.starts_with(&out) && out.len() > plain.len() / 3);
            let mut n = 0;
            let ok = inflate_map(
                &z,
                1 << 30,
                cuts,
                |_, b| b,
                |_| {
                    n += 1;
                    n < 3
                },
            );
            assert!(!ok && n == 3);
            let (out, ok, _) = decode(&[], 1 << 30, cuts);
            assert!(!ok && out.is_empty());
        }
    }

    #[test]
    fn garbage() {
        let mut x = 99u32;
        for len in [0usize, 1, 7, 100, 5000, 40_000] {
            let v: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            let (plain, _) = inflate::inflate(&v, false, 0, 1 << 20);
            let (out, _, _) = decode(&v, 1 << 20, Cuts { threads: 3, chunk: 1024, piece: WINDOW });
            assert!(out == plain, "{len}");
        }
    }
}
