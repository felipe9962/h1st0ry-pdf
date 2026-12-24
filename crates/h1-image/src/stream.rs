//! Flate images too large to be held: decompressed, unfiltered and added up in pieces, by several threads.
//!
//! Deflate has no entry points, but a decoder can start at any block without knowing the 32 KB before it,
//! by leaving marks where they would be copied, to be filled in once those bytes are known. So the
//! compressed data are split in chunks, and
//!
//! * *guesses* look for a block near the beginning of a chunk and decode from there to the next one;
//! * the *chain* follows the stream in order from its beginning. When a guess starts exactly where the
//!   chain has got to, it is what the chain would have decoded, and is taken as a whole; if not, it is
//!   dropped, and the chain decodes that stretch itself. The result is always that of decoding in order;
//! * *rows* are worked out for each piece from the first one that does not need the row above it;
//! * the *seam* deals in order with the rows before that one and those cut by the border of a piece, and
//!   puts together the output rows that several pieces have a part in.

use crate::paint::{Canvas, Painter, Worker};
use crate::reduce::Partial;
use crate::resident::Reader;
use crate::source::{Samples, expired};
use crate::unfilter::{is_png, unfilter};
use h1_core::filters::{PredictorParams, tiff_unpredict_row};
use h1_core::inflate::{self, Inflater, MARK, Step, WINDOW};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Instant;

/// How the work is cut.
#[derive(Clone, Copy)]
pub struct Cuts {
    pub threads: usize,
    /// Decoded size that is aimed at for a piece, and the most there can be in one.
    pub piece: usize,
    pub most: usize,
    /// The most that is decoded with marks, in symbols.
    pub most_marked: usize,
    /// How many symbols are decoded between looks at whether there are any marks left.
    pub look: usize,
}

impl Cuts {
    pub fn new(threads: usize) -> Cuts {
        Cuts { threads, piece: 6 << 20, most: 16 << 20, most_marked: 8 << 20, look: 128 << 10 }
    }
}

/// How far into a chunk a block is looked for, in bits, and how many false ones are tried.
const SEARCH: u64 = 256 << 13;
const TRIES: usize = 8;
/// Guesses in a row that come to nothing before giving up on them.
const PATIENCE: usize = 8;

/// Decoded bytes in order: `buf[start..end]`.
struct Piece {
    seq: usize,
    /// Position of the first one in the whole.
    off: u64,
    buf: Vec<u8>,
    start: usize,
    end: usize,
    /// The first `n_marks` bytes are to be taken from `marks`, with the bytes before the piece.
    marks: Vec<u16>,
    n_marks: usize,
    window: Vec<u8>,
    /// No more of them.
    last: bool,
}

/// A piece whose rows are done but for the first ones and the last.
struct Rows {
    piece: Piece,
    /// The rows done, by number.
    from: u64,
    to: u64,
    /// Output rows that had others before or after.
    partials: Vec<Partial>,
}

/// What was decoded from a block found by chance.
struct Guess<'a> {
    start: u64,
    /// Where it got to, and why it stopped there.
    end: u64,
    step: Step,
    buf: Vec<u8>,
    len: usize,
    marks: Vec<u16>,
    n_marks: usize,
    /// To go on, when there was no more room.
    open: Option<Box<Inflater<'a>>>,
}

struct Chain<'a> {
    /// Position, in bits, up to which all is decoded, unless `open`, and the chunk where it lies.
    pos: u64,
    chunk: usize,
    /// Decoded bytes so far.
    off: u64,
    seq: usize,
    /// The last bytes decoded, up to `WINDOW`.
    window: Vec<u8>,
    /// In the middle of a block, and where to stop.
    open: Option<(Box<Inflater<'a>>, u64)>,
    guess: Option<Guess<'a>>,
    /// `guess` is what there is for this chunk.
    looked: bool,
    misses: usize,
}

struct Seam {
    /// Beginning of a row that goes on in the next piece.
    carry: Vec<u8>,
    /// The row above, once unfiltered.
    above: Vec<u8>,
    /// Number of the row being read.
    row: u64,
    pending: Option<Partial>,
}

enum Slot<'a> {
    Running,
    Ready(Option<Guess<'a>>),
}

/// Everything that threads hand to each other.
struct State<'a> {
    chain: Option<Box<Chain<'a>>>,
    /// Chunk where the chain is, also while it is being worked on.
    chunk: usize,
    slots: BTreeMap<usize, Slot<'a>>,
    next_guess: usize,
    pieces: VecDeque<Piece>,
    /// Pieces decoded and not finished with.
    in_flight: usize,
    rows: BTreeMap<usize, Rows>,
    seam: Option<Box<Seam>>,
    next_seam: usize,
    /// Buffers to use again: they have been paid for already.
    bufs: Vec<Vec<u8>>,
    marks: Vec<Vec<u16>>,
    /// The chain has got to the end.
    all_decoded: bool,
    finished: bool,
    failed: bool,
}

enum Task<'a> {
    Seam(Box<Seam>, Rows),
    Rows(Piece),
    Chain(Box<Chain<'a>>),
    Guess(usize),
}

struct Pipeline<'a> {
    /// Deflate data, without the header.
    data: &'a [u8],
    reader: Reader,
    /// Bytes per row, with the filter byte if any, and whether there is one.
    record: usize,
    png: usize,
    params: PredictorParams,
    height: u64,
    /// Rows from this one on are not needed.
    end: u64,
    filler: u8,
    painter: &'a Painter<'a>,
    canvas: &'a Canvas<'a>,
    /// Size of a chunk in bits, and how many there are.
    chunk: u64,
    chunks: usize,
    cuts: Cuts,
    deadline: Option<Instant>,
    state: Mutex<State<'a>>,
    news: Condvar,
}

/// Decompresses `data` and gives its rows to the painter. `None` if the deadline passes.
pub fn run<'a>(
    painter: &'a Painter<'a>,
    s: &Samples<'_>,
    data: &'a [u8],
    predictor: &PredictorParams,
    canvas: &'a Canvas<'a>,
    cuts: Cuts,
    deadline: Option<Instant>,
) -> Option<()> {
    let threads = cuts.threads;
    let png = is_png(predictor) as usize;
    let body = inflate::zlib_body(data);
    let record = s.stride + png;
    let total = record as u64 * s.height as u64;
    let ratio = (total / body.len().max(1) as u64).clamp(1, 1032);
    let chunk = (cuts.piece as u64 / ratio).clamp(4 << 10, 4 << 20);
    let chunks = (body.len() as u64).div_ceil(chunk).max(1) as usize;
    let pipeline = Pipeline {
        data: body,
        reader: Reader::new(data),
        record,
        png,
        params: *predictor,
        height: s.height as u64,
        end: painter.rows().end as u64,
        filler: s.filler(),
        painter,
        canvas,
        chunk: chunk * 8,
        chunks,
        cuts,
        deadline,
        state: Mutex::new(State {
            chain: Some(Box::new(Chain {
                pos: 0,
                chunk: 0,
                off: 0,
                seq: 0,
                window: Vec::new(),
                open: None,
                guess: None,
                looked: false,
                misses: 0,
            })),
            chunk: 0,
            slots: BTreeMap::new(),
            // Alone, there is nobody to guess ahead of the chain.
            next_guess: if threads > 1 { 1 } else { chunks },
            pieces: VecDeque::new(),
            in_flight: 0,
            rows: BTreeMap::new(),
            seam: Some(Box::new(Seam { carry: Vec::new(), above: vec![0; record], row: 0, pending: None })),
            next_seam: 0,
            bufs: Vec::new(),
            marks: Vec::new(),
            all_decoded: false,
            finished: false,
            failed: false,
        }),
        news: Condvar::new(),
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            // Fewer threads than wanted will do.
            let _ = std::thread::Builder::new().spawn_scoped(scope, || pipeline.work());
        }
        pipeline.work();
    });
    let st = pipeline.lock();
    (st.finished && !st.failed).then_some(())
}

/// Makes the other threads stop if this one panics, instead of waiting for it.
struct Alarm<'p, 'a>(&'p Pipeline<'a>);
impl Drop for Alarm<'_, '_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.lock().failed = true;
            self.0.news.notify_all();
        }
    }
}

impl<'a> Pipeline<'a> {
    fn lock(&self) -> MutexGuard<'_, State<'a>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Bit where a chunk ends.
    fn end_of(&self, chunk: usize) -> u64 {
        if chunk + 1 >= self.chunks { u64::MAX } else { (chunk as u64 + 1) * self.chunk }
    }

    fn work(&self) {
        let _alarm = Alarm(self);
        let mut st = self.lock();
        loop {
            if expired(self.deadline) {
                st.failed = true;
            }
            if st.failed || st.finished {
                drop(st);
                self.news.notify_all();
                return;
            }
            let Some(task) = self.pick(&mut st) else {
                st = self.news.wait(st).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            // Whatever this one frees or leaves to do may be for others.
            match task {
                Task::Seam(mut seam, rows) => {
                    drop(st);
                    let last = rows.piece.last;
                    let buf = self.join(&mut seam, rows);
                    st = self.lock();
                    st.bufs.push(buf);
                    st.seam = Some(seam);
                    st.next_seam += 1;
                    st.in_flight -= 1;
                    st.finished |= last;
                }
                Task::Rows(piece) => {
                    drop(st);
                    let mut rows = self.rows(piece);
                    st = self.lock();
                    if rows.piece.marks.capacity() > 0 {
                        st.marks.push(std::mem::take(&mut rows.piece.marks));
                    }
                    st.rows.insert(rows.piece.seq, rows);
                }
                Task::Chain(mut chain) => {
                    let buf = st.bufs.pop();
                    drop(st);
                    let (piece, rest) = self.follow(&mut chain, buf);
                    let last = piece.last;
                    st = self.lock();
                    if let Some(g) = rest {
                        st.recycle(g);
                    }
                    st.in_flight += 1;
                    st.pieces.push_back(piece);
                    st.chunk = chain.chunk;
                    if chain.misses >= PATIENCE {
                        st.next_guess = self.chunks;
                    }
                    // Guesses for chunks left behind.
                    let ahead = st.slots.split_off(&chain.chunk);
                    for (_, slot) in std::mem::replace(&mut st.slots, ahead) {
                        if let Slot::Ready(Some(g)) = slot {
                            st.recycle(g);
                        }
                    }
                    st.next_guess = st.next_guess.max(chain.chunk);
                    st.all_decoded = last;
                    if !last {
                        st.chain = Some(chain);
                    }
                }
                Task::Guess(c) => {
                    let (buf, marks) = (st.bufs.pop(), st.marks.pop());
                    drop(st);
                    let got = self.guess(c, buf, marks);
                    st = self.lock();
                    if c >= st.chunk {
                        st.slots.insert(c, Slot::Ready(got));
                    } else if let Some(g) = got {
                        st.recycle(g);
                    }
                }
            }
            self.news.notify_all();
        }
    }

    /// The most urgent thing to do: what frees memory first.
    fn pick(&self, st: &mut State<'a>) -> Option<Task<'a>> {
        let next = st.next_seam;
        if st.seam.is_some()
            && let Some(rows) = st.rows.remove(&next)
        {
            return st.seam.take().map(|seam| Task::Seam(seam, rows));
        }
        if let Some(piece) = st.pieces.pop_front() {
            return Some(Task::Rows(piece));
        }
        if st.in_flight < self.cuts.threads + 2
            && let Some(chain) = &mut st.chain
        {
            let c = chain.chunk;
            let mut ready = chain.open.is_some() || chain.looked;
            if !ready {
                match st.slots.remove(&c) {
                    Some(Slot::Running) => _ = st.slots.insert(c, Slot::Running),
                    Some(Slot::Ready(g)) => {
                        chain.misses += g.is_none() as usize;
                        chain.guess = g;
                        ready = true;
                    }
                    None => {
                        st.next_guess = st.next_guess.max(c + 1);
                        ready = true;
                    }
                }
                chain.looked = ready;
            }
            if ready {
                return st.chain.take().map(Task::Chain);
            }
        }
        if st.slots.len() < self.cuts.threads + 1 && st.next_guess < self.chunks && !st.all_decoded {
            let c = st.next_guess;
            st.next_guess += 1;
            st.slots.insert(c, Slot::Running);
            return Some(Task::Guess(c));
        }
        None
    }

    /// Decodes from the first block that seems to begin in a chunk to the end of the chunk.
    fn guess(&self, c: usize, mut buf: Option<Vec<u8>>, mut marks: Option<Vec<u16>>) -> Option<Guess<'a>> {
        let from = c as u64 * self.chunk;
        let to = (from + self.chunk).min(self.data.len() as u64 * 8).min(from + SEARCH);
        let mut at = from;
        for _ in 0..TRIES {
            let start = inflate::find_block(self.data, at, to)?;
            let g = self.guess_at(start, self.end_of(c), buf.take(), marks.take());
            if g.step != Step::Error || g.len > self.cuts.look {
                return Some(g);
            }
            // Not a block after all.
            (buf, marks) = (Some(g.buf), Some(g.marks));
            at = start + 1;
        }
        None
    }

    fn guess_at(&self, start: u64, stop: u64, buf: Option<Vec<u8>>, marks: Option<Vec<u16>>) -> Guess<'a> {
        let mut buf = buf.unwrap_or_else(|| vec![0; self.cuts.most]);
        let mut marks = marks.unwrap_or_else(|| vec![0; WINDOW + self.cuts.most_marked]);
        for (i, m) in marks[..WINDOW].iter_mut().enumerate() {
            *m = MARK + i as u16;
        }
        let mut inf = Box::new(Inflater::at_bit(self.data, start));
        let mut op = WINDOW;
        // After the last mark.
        let mut clean = WINDOW;
        let mut step;
        loop {
            let from = op;
            let room = (op + self.cuts.look).min(marks.len());
            step = inf.run_marked(&mut marks[..room], &mut op, stop);
            if let Some(i) = marks[from..op].iter().rposition(|&m| m >= MARK) {
                clean = from + i + 1;
            }
            if step != Step::OutputFull || room == marks.len() || op - clean >= WINDOW {
                break;
            }
        }
        let mut len = op - WINDOW;
        let mut n_marks = len;
        if step == Step::OutputFull && op - clean >= WINDOW {
            // The last 32 KB are known: from here on, as usual.
            n_marks -= WINDOW;
            for (b, &m) in buf[n_marks..len].iter_mut().zip(&marks[n_marks + WINDOW..op]) {
                *b = m as u8;
            }
            step = inf.run_until(&mut buf, &mut len, stop);
        }
        let end = inf.bit_pos();
        let open = (step == Step::OutputFull).then_some(inf);
        Guess { start, end, step, buf, len, marks, n_marks, open }
    }

    /// Takes the chain one piece further. Also gives back a guess that was of no use.
    fn follow(&self, ch: &mut Chain<'a>, buf: Option<Vec<u8>>) -> (Piece, Option<Guess<'a>>) {
        let mut wasted = None;
        let from = ch.pos;
        let mut piece;
        if ch.open.is_none()
            && let Some(g) = ch.guess.take_if(|g| g.start == ch.pos)
        {
            // It decoded what comes next.
            ch.misses = 0;
            piece = Piece {
                seq: ch.seq,
                off: ch.off,
                buf: g.buf,
                start: 0,
                end: g.len,
                marks: g.marks,
                n_marks: g.n_marks,
                window: std::mem::take(&mut ch.window),
                last: false,
            };
            ch.window = window_after(&piece);
            match g.open {
                Some(inf) => ch.open = Some((inf, self.end_of(ch.chunk))),
                None => {
                    ch.pos = g.end;
                    piece.last = g.step != Step::Boundary;
                }
            }
            if let Some(b) = buf {
                // Goes back with the others.
                let (marks, start) = (Vec::new(), 0);
                wasted = Some(Guess { start, end: 0, step: Step::Done, buf: b, len: 0, marks, n_marks: 0, open: None });
            }
        } else {
            let (mut inf, stop) = ch.open.take().unwrap_or_else(|| {
                if ch.guess.as_ref().is_some_and(|g| g.start < ch.pos) {
                    ch.misses += 1;
                    wasted = ch.guess.take();
                }
                let stop = ch.guess.as_ref().map_or(self.end_of(ch.chunk), |g| g.start);
                (Box::new(Inflater::at_bit(self.data, ch.pos)), stop)
            });
            let mut buf = buf.unwrap_or_else(|| vec![0; self.cuts.most]);
            let start = ch.window.len();
            buf[..start].copy_from_slice(&ch.window);
            let mut end = start;
            let step = inf.run_until(&mut buf, &mut end, stop);
            let last = !matches!(step, Step::Boundary | Step::OutputFull);
            let (marks, window) = Default::default();
            piece = Piece { seq: ch.seq, off: ch.off, buf, start, end, marks, n_marks: 0, window, last };
            ch.window.clear();
            ch.window.extend_from_slice(&piece.buf[end.saturating_sub(WINDOW)..end]);
            if step == Step::OutputFull {
                ch.open = Some((inf, stop));
            } else {
                ch.pos = inf.bit_pos();
            }
        }
        ch.seq += 1;
        ch.off += (piece.end - piece.start) as u64;
        if ch.off >= self.end * self.record as u64 {
            piece.last = true;
        }
        if ch.open.is_none() {
            while ch.pos >= self.end_of(ch.chunk) {
                ch.chunk += 1;
                ch.looked = false;
                wasted = wasted.or(ch.guess.take());
            }
            let byte = |bit: u64| ((bit / 8) as usize).min(self.data.len());
            self.reader.done_with(&self.data[byte(from)..byte(ch.pos)]);
        }
        (piece, wasted)
    }

    /// Undoes the predictor of a whole row, given the one above.
    fn unpredict(&self, row: &mut [u8], above: &[u8]) {
        if self.png == 1 {
            let (filter, row) = row.split_at_mut(1);
            unfilter(filter[0], self.params.bpp(), row, &above[1..]);
        } else if self.params.predictor == 2 {
            tiff_unpredict_row(&self.params, row);
        }
    }

    /// Works out the rows of a piece from the first one that can be.
    fn rows(&self, mut piece: Piece) -> Rows {
        fill_marks(&mut piece);
        let n = self.record;
        let first = piece.off.div_ceil(n as u64);
        let mut at = piece.start + (first * n as u64 - piece.off) as usize;
        let mut from = first;
        while at + n <= piece.end && from > 0 && self.png == 1 && matches!(piece.buf[at], 2..=4) {
            at += n;
            from += 1;
        }
        let mut to = from;
        let mut partials = Vec::new();
        if at + n <= piece.end && from < self.end {
            let zeros = vec![0; if from == 0 { n } else { 1 }];
            let mut emit = |part: Partial| self.give(part, &mut |p| partials.push(p));
            let mut worker = self.worker(from);
            while at + n <= piece.end && to < self.end {
                let (before, row) = piece.buf.split_at_mut(at);
                let row = &mut row[..n];
                // Nothing is above row 0, and what is above another one that comes first does not matter.
                self.unpredict(row, if to > from { &before[at - n..] } else { &zeros });
                worker.push(to as u32, &row[self.png..], &mut emit);
                at += n;
                to += 1;
            }
            worker.finish(&mut emit);
        }
        Rows { piece, from, to, partials }
    }

    fn worker(&self, row: u64) -> Worker<'a> {
        let row = row as u32;
        self.painter.worker(self.painter.cells(row..row + 1).start..self.painter.size().1)
    }

    /// Paints an output row that is complete, or keeps it.
    fn give(&self, part: Partial, keep: &mut dyn FnMut(Partial)) {
        if part.first && part.last { self.canvas.put(&part) } else { keep(part) }
    }

    /// Puts a piece after the ones before. Gives back its buffer.
    fn join(&self, s: &mut Seam, mut r: Rows) -> Vec<u8> {
        let n = self.record;
        let data = &mut r.piece.buf[r.piece.start..r.piece.end];
        let mut at = 0;
        // Where the last whole row begins, if it is in this piece.
        let mut above = None;
        let mut parts = Vec::new();
        let mut worker = None;
        let mut push = |y: u64, row: &[u8]| {
            if y < self.end {
                let w = worker.get_or_insert_with(|| self.worker(y));
                w.push(y as u32, &row[self.png..], &mut |p| parts.push(p));
            }
        };
        if !s.carry.is_empty() {
            at = (n - s.carry.len()).min(data.len());
            s.carry.extend_from_slice(&data[..at]);
            if s.carry.len() == n {
                self.unpredict(&mut s.carry, &s.above);
                push(s.row, &s.carry);
                std::mem::swap(&mut s.carry, &mut s.above);
                s.carry.clear();
                s.row += 1;
            }
        }
        while (s.row < r.from || r.to == r.from) && at + n <= data.len() && s.row < self.end {
            let (before, row) = data.split_at_mut(at);
            self.unpredict(&mut row[..n], above.map_or(&s.above[..], |a: usize| &before[a..]));
            push(s.row, &row[..n]);
            above = Some(at);
            at += n;
            s.row += 1;
        }
        if let Some(mut w) = worker {
            w.finish(&mut |p| parts.push(p));
        }
        for p in parts {
            self.commit(s, p);
        }
        for p in r.partials.drain(..) {
            self.commit(s, p);
        }
        if r.to > r.from && s.row == r.from {
            at += (r.to - r.from) as usize * n;
            above = Some(at - n);
            s.row = r.to;
        }
        if let Some(a) = above {
            s.above.copy_from_slice(&data[a..a + n]);
        }
        if s.row < self.end && at < data.len() {
            // Less than a row, or it would have been dealt with.
            s.carry.extend_from_slice(&data[at..]);
        }
        if r.piece.last {
            self.end_of_data(s);
        }
        r.piece.buf
    }

    /// The data are over, perhaps in the middle of a row.
    fn end_of_data(&self, s: &mut Seam) {
        if s.carry.len() > self.png && s.row < self.end.min(self.height) {
            self.unpredict(&mut s.carry, &s.above);
            s.carry.resize(self.record, self.filler);
            let mut parts = Vec::new();
            let mut worker = self.worker(s.row);
            worker.push(s.row as u32, &s.carry[self.png..], &mut |p| parts.push(p));
            worker.finish(&mut |p| parts.push(p));
            for p in parts {
                self.commit(s, p);
            }
        }
        if let Some(p) = s.pending.take() {
            self.canvas.put(&p);
        }
    }

    /// Adds sums that come in order to those of the same output row.
    fn commit(&self, s: &mut Seam, part: Partial) {
        match &mut s.pending {
            Some(p) if p.j == part.j => {
                p.sums.iter_mut().zip(&part.sums).for_each(|(a, b)| *a += b);
                p.rows += part.rows;
                p.first |= part.first;
                p.last |= part.last;
            }
            p => {
                if let Some(old) = p.replace(part) {
                    self.canvas.put(&old);
                }
            }
        }
        if let Some(p) = s.pending.take_if(|p| p.last) {
            self.canvas.put(&p);
        }
    }
}

impl<'a> State<'a> {
    fn recycle(&mut self, g: Guess<'a>) {
        self.bufs.push(g.buf);
        if g.marks.capacity() > 0 {
            self.marks.push(g.marks);
        }
    }
}

/// The byte that each symbol stands for, given those before the piece.
fn meanings(window: &[u8]) -> Box<[u8; 65536]> {
    let mut t = Box::new([0u8; 65536]);
    for (i, v) in t[..256].iter_mut().enumerate() {
        *v = i as u8;
    }
    // A shorter window is the end of one that would begin before the data.
    let at = MARK as usize + WINDOW - window.len();
    t[at..at + window.len()].copy_from_slice(window);
    t
}

fn fill_marks(p: &mut Piece) {
    if p.n_marks > 0 {
        let t = meanings(&p.window);
        for (b, &m) in p.buf[..p.n_marks].iter_mut().zip(&p.marks[WINDOW..]) {
            *b = t[m as usize];
        }
    }
}

/// The last bytes of a piece that may have marks, and of what came before it if it is short.
fn window_after(p: &Piece) -> Vec<u8> {
    let from = p.end.saturating_sub(WINDOW);
    let mut w = Vec::with_capacity(WINDOW);
    let short = WINDOW.saturating_sub(p.end);
    w.extend_from_slice(&p.window[p.window.len().saturating_sub(short)..]);
    if from < p.n_marks {
        let t = meanings(&p.window);
        w.extend(p.marks[WINDOW + from..WINDOW + p.n_marks].iter().map(|&m| t[m as usize]));
    }
    w.extend_from_slice(&p.buf[from.max(p.n_marks)..p.end]);
    w
}
