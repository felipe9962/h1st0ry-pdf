//! Runs a plan over many points.
//!
//! Points are processed in batches of lanes. Without loops a batch goes from
//! the inputs to the outputs. A loop works on a pool with the state of every
//! point at a common time, so that points can leave early: the ones whose
//! state repeats are moved forward in time by whole cycles, and the batches
//! are filled again with the rest.

use crate::ir::{Kd, TAME};
use crate::kern::{self, Cx, Machine, Op};
use crate::lower::{Cl, Code, Guard, ONES, SLOT0, Variant};
use crate::plan::{Loop, Plan, Step};

#[derive(Clone, Copy)]
#[repr(align(64))]
struct Line(#[allow(dead_code)] [u64; 8]);

/// Segments between two checks that a batch is full enough, in a loop.
const ROUND: usize = 256;
/// Segments between two checks that some lanes are left, in a stretch
/// without a period.
const GROUP: usize = 16;
/// Segments before the first checkpoint of a loop.
const FIRST: usize = 32;
/// Words of state in a pool.
const POOL: usize = 1 << 18;

/// Working memory; grows to what the largest plan needs.
#[derive(Default)]
pub struct Scratch {
    mem: Vec<Line>,
    ptr: Vec<*mut u8>,
    bad: Vec<u64>,
    /// State of the points: a row of `f64`, `i32` or `bool` bits per slot.
    pool: Vec<u64>,
    /// State at the last checkpoint.
    ck: Vec<u64>,
    /// Points for the interpreter, one bit each.
    failed: Vec<u64>,
    active: Vec<u32>,
    next: Vec<u32>,
    tail: Vec<(u32, u32)>,
}

/// Registers of the current batch.
struct Bank<'a> {
    ptr: &'a mut [*mut u8],
    bad: &'a mut [u64],
    lanes: usize,
}

/// Mask of the lanes in word `w`.
fn part(lanes: usize, w: usize) -> u64 {
    match lanes.saturating_sub(w * 64) {
        0 => 0,
        n if n >= 64 => u64::MAX,
        n => (1 << n) - 1,
    }
}

fn each_bit(mut m: u64, w: usize, mut f: impl FnMut(usize)) {
    while m != 0 {
        f(w * 64 + m.trailing_zeros() as usize);
        m &= m - 1;
    }
}

impl<'a> Bank<'a> {
    /// `regs` registers of `cap` lanes.
    fn new(mem: &'a mut Vec<Line>, ptr: &'a mut Vec<*mut u8>, bad: &'a mut Vec<u64>, regs: usize, cap: usize) -> Bank<'a> {
        // Kernels work by strips of sixteen lanes. The extra lines keep
        // equal lanes of different registers from sharing a cache set.
        let stride = cap.next_multiple_of(16) / 8 + 3;
        if mem.len() < regs * stride {
            mem.resize(regs * stride, Line([0; 8]));
        }
        let base = mem.as_mut_ptr();
        ptr.clear();
        // In bounds: `mem` has `regs * stride` lines.
        ptr.extend((0..regs).map(|r| unsafe { base.add(r * stride) }.cast::<u8>()));
        bad.clear();
        bad.resize(cap.div_ceil(64) + 1, 0);
        let b = Bank { ptr, bad, lanes: 0 };
        for w in 0..cap.div_ceil(64) {
            // A register has at least one bit per lane, in whole words.
            unsafe { *b.words(ONES).add(w) = u64::MAX };
        }
        b
    }

    fn row<T>(&self, r: u16) -> *mut T {
        self.ptr[r as usize].cast()
    }

    fn words(&self, r: u16) -> *mut u64 {
        self.row(r)
    }

    /// Lane `i` of a register, as stored in the pool.
    unsafe fn get(&self, r: u16, k: Kd, i: usize) -> u64 {
        // The caller keeps `i` under the capacity.
        unsafe {
            match Cl::of(k) {
                Cl::B => *self.words(r).add(i / 64) >> (i % 64) & 1,
                Cl::I => *self.row::<u32>(r).add(i) as u64,
                _ => *self.words(r).add(i),
            }
        }
    }

    unsafe fn set(&self, r: u16, k: Kd, i: usize, v: u64) {
        unsafe {
            match Cl::of(k) {
                Cl::B => {
                    let p = self.words(r).add(i / 64);
                    *p = *p & !(1 << (i % 64)) | v << (i % 64);
                }
                Cl::I => *self.row::<u32>(r).add(i) = v as u32,
                _ => *self.words(r).add(i) = v,
            }
        }
    }

    unsafe fn ops(&mut self, ops: &[Op], ctl: bool) {
        let mut cx = Cx { ptr: self.ptr.as_ptr(), lanes: self.lanes, skip: 0, bad: self.bad.as_mut_ptr() };
        unsafe {
            if ctl {
                let mut i = 0;
                while let Some(o) = ops.get(i) {
                    (o.f)(&mut cx, o);
                    i += 1 + std::mem::take(&mut cx.skip);
                }
            } else {
                for o in ops {
                    (o.f)(&mut cx, o);
                }
            }
        }
    }

    unsafe fn code(&mut self, c: &Code) {
        unsafe { self.ops(&c.ops, c.ctl) };
        for &(a, b) in &c.perm {
            self.ptr.swap(a as usize, b as usize);
        }
    }

    /// Lanes among the active ones where a mask register is set.
    fn count(&self, r: u16) -> usize {
        // `lanes` is within the capacity.
        (0..self.lanes.div_ceil(64)).map(|w| (unsafe { *self.words(r).add(w) } & part(self.lanes, w)).count_ones() as usize).sum()
    }

    unsafe fn arms(&mut self, g: &Guard, on: usize) {
        unsafe {
            if on == self.lanes {
                self.code(&g.yes);
            } else if on == 0 {
                self.code(&g.no);
            } else {
                self.code(&g.mix);
            }
        }
    }

    unsafe fn segment(&mut self, v: &Variant) {
        unsafe {
            self.code(&v.pre);
            if let Some(g) = &v.guard {
                let on = self.count(g.reg);
                self.arms(g, on);
            }
        }
    }
}

/// State of the points between steps.
struct Pool<'a> {
    v: &'a mut [u64],
    n: usize,
}

impl Pool<'_> {
    fn at(&mut self, slot: usize, id: usize) -> &mut u64 {
        &mut self.v[slot * self.n + id]
    }

    fn load(&self, b: &Bank, slot: usize, r: u16, k: Kd, ids: impl Iterator<Item = usize>) {
        let row = &self.v[slot * self.n..][..self.n];
        // One id per lane, so under the capacity.
        unsafe {
            match Cl::of(k) {
                Cl::B => ids.enumerate().for_each(|(i, id)| b.set(r, k, i, row[id])),
                Cl::I => {
                    let p = b.row::<u32>(r);
                    ids.enumerate().for_each(|(i, id)| *p.add(i) = row[id] as u32);
                }
                _ => {
                    let p = b.words(r);
                    ids.enumerate().for_each(|(i, id)| *p.add(i) = row[id]);
                }
            }
        }
    }

    fn store(&mut self, b: &Bank, slot: usize, r: u16, k: Kd, ids: impl Iterator<Item = usize>) {
        let row = &mut self.v[slot * self.n..][..self.n];
        unsafe {
            match Cl::of(k) {
                Cl::B => ids.enumerate().for_each(|(i, id)| row[id] = b.get(r, k, i)),
                Cl::I => {
                    let p = b.row::<u32>(r);
                    ids.enumerate().for_each(|(i, id)| row[id] = *p.add(i) as u64);
                }
                _ => {
                    let p = b.words(r);
                    ids.enumerate().for_each(|(i, id)| row[id] = *p.add(i));
                }
            }
        }
    }
}

fn slot(s: usize) -> u16 {
    SLOT0 + s as u16
}

/// The number that a stored value stands for.
fn number(k: Kd, v: u64) -> f64 {
    match k {
        Kd::I => v as u32 as i32 as f64,
        Kd::B => v as f64,
        _ => f64::from_bits(v),
    }
}

/// Evaluates every point of `xs`. Calls `fail` for the ones that must go
/// through the interpreter; their output is not meaningful.
pub fn run(p: &Plan, m: Machine, n_in: usize, n_out: usize, xs: &[f64], out: &mut [f64], s: &mut Scratch, mut fail: impl FnMut(usize)) {
    let depth = p.vars.iter().map(|v| v.kin.len().max(v.kout.len())).max().unwrap_or(0).max(1);
    let looped = p.steps.iter().any(|s| matches!(s, Step::Loop(_)));
    let most = if looped { (POOL / depth).max(1024) } else { p.batch };
    let mut first = 0;
    for (xs, out) in xs.chunks(most * n_in).zip(out.chunks_mut(most * n_out)) {
        let n = xs.len() / n_in;
        s.failed.clear();
        s.failed.resize(n.div_ceil(64), 0);
        if p.tame {
            let ok = |x: &f64| x.abs() <= TAME && x.to_bits() != 1 << 63;
            for (i, x) in xs.chunks_exact(n_in).enumerate() {
                s.failed[i / 64] |= (!x.iter().all(ok) as u64) << (i % 64);
            }
        }
        if looped {
            pooled(p, m, n_in, n_out, n, depth, xs, out, s);
        } else {
            let mut b = Bank::new(&mut s.mem, &mut s.ptr, &mut s.bad, p.regs, p.batch);
            b.lanes = n;
            // Registers were numbered by `lower` for a bank of `p.regs`.
            unsafe {
                inputs(&b, n_in, xs);
                for &v in &p.seq {
                    b.segment(&p.vars[v as usize]);
                }
                outputs(&b, p, n_out, out);
            }
            note(&b, 0, &mut s.failed);
        }
        for (w, &f) in s.failed.iter().enumerate() {
            each_bit(f & part(n, w), w, |i| fail(first + i));
        }
        first += n;
    }
}

/// Points past the first `STACK_MAX / 2` coordinates never see the rest.
unsafe fn inputs(b: &Bank, n_in: usize, xs: &[f64]) {
    for j in 0..n_in.min(crate::STACK_MAX / 2) {
        let r = b.row::<f64>(slot(j));
        for (i, x) in xs.chunks_exact(n_in).enumerate() {
            unsafe { *r.add(i) = x[j] };
        }
    }
}

unsafe fn outputs(b: &Bank, p: &Plan, n_out: usize, out: &mut [f64]) {
    let from = p.kout.len() - n_out;
    for j in 0..n_out {
        let (k, r) = (p.kout[from + j], slot(from + j));
        for (i, o) in out.chunks_exact_mut(n_out).enumerate() {
            o[j] = number(k, unsafe { b.get(r, k, i) });
        }
    }
}

/// Records the failed lanes of a batch whose lanes are points from `at` on.
fn note(b: &Bank, at: usize, failed: &mut [u64]) {
    for w in 0..b.lanes.div_ceil(64) {
        each_bit(b.bad[w] & part(b.lanes, w), w, |i| failed[(at + i) / 64] |= 1 << ((at + i) % 64));
    }
}

#[allow(clippy::too_many_arguments)]
fn pooled(p: &Plan, m: Machine, n_in: usize, n_out: usize, n: usize, depth: usize, xs: &[f64], out: &mut [f64], s: &mut Scratch) {
    if s.pool.len() < depth * n {
        s.pool.resize(depth * n, 0);
    }
    let mut pool = Pool { v: &mut s.pool, n };
    let batches = |at: usize| (at, (n - at).min(p.batch));
    for (i, step) in p.steps.iter().enumerate() {
        match *step {
            Step::Run(from, to) => {
                let seq = &p.seq[from..to];
                let kin = &p.vars[seq[0] as usize].kin;
                let kout = &p.vars[seq[seq.len() - 1] as usize].kout;
                for (at, lanes) in (0..n).step_by(p.batch).map(batches) {
                    let mut b = Bank::new(&mut s.mem, &mut s.ptr, &mut s.bad, p.regs, p.batch);
                    b.lanes = lanes;
                    unsafe {
                        if i == 0 {
                            inputs(&b, n_in, &xs[at * n_in..][..lanes * n_in]);
                        } else {
                            for (j, &k) in kin.iter().enumerate() {
                                pool.load(&b, j, slot(j), k, at..at + lanes);
                            }
                        }
                        for &v in seq {
                            b.segment(&p.vars[v as usize]);
                        }
                        if i + 1 == p.steps.len() {
                            outputs(&b, p, n_out, &mut out[at * n_out..][..lanes * n_out]);
                        } else {
                            for (j, &k) in kout.iter().enumerate() {
                                pool.store(&b, j, slot(j), k, at..at + lanes);
                            }
                        }
                    }
                    note(&b, at, &mut s.failed);
                }
            }
            Step::Loop(ref l) => {
                let all = if l.tests.is_some() { l.to } else { l.from + l.period };
                let vars: Vec<&Variant> = p.seq[l.from..all].iter().map(|&v| &p.vars[v as usize]).collect();
                if i == 0 {
                    for j in 0..n_in.min(crate::STACK_MAX / 2) {
                        for (id, x) in xs.chunks_exact(n_in).enumerate() {
                            *pool.at(j, id) = x[j].to_bits();
                        }
                    }
                }
                s.active.clear();
                s.active.extend((0..n as u32).filter(|&i| s.failed[i as usize / 64] >> (i % 64) & 1 == 0));
                s.tail.clear();
                if s.ck.len() < depth * n {
                    s.ck.resize(depth * n, 0);
                }
                let rows = l.core.len() + l.acc.len();
                let b = Bank::new(&mut s.mem, &mut s.ptr, &mut s.bad, p.regs + rows + 1, p.batch);
                let mut r = Runner {
                    l,
                    vars: &vars,
                    kin: &vars[0].kin,
                    b,
                    pool: &mut pool,
                    ck: Pool { v: &mut s.ck, n },
                    extra: p.regs as u16,
                    m,
                    ids: Vec::with_capacity(p.batch),
                    dead: vec![0; p.batch.div_ceil(64)],
                    tail: &mut s.tail,
                    failed: &mut s.failed,
                };
                r.all(&mut s.active, &mut s.next, p.batch);
                if i + 1 == p.steps.len() {
                    let from = p.kout.len() - n_out;
                    for j in 0..n_out {
                        for (id, o) in out.chunks_exact_mut(n_out).enumerate() {
                            o[j] = number(p.kout[from + j], *pool.at(from + j, id));
                        }
                    }
                }
            }
        }
    }
}

/// One loop over the points of a pool.
struct Runner<'a, 'p> {
    l: &'a Loop,
    /// The segments of a period, or all of them if there is none.
    vars: &'a [&'a Variant],
    /// Kinds of the slots between periods.
    kin: &'a [Kd],
    b: Bank<'a>,
    pool: &'a mut Pool<'p>,
    ck: Pool<'a>,
    /// First of the registers with the checkpoint: a row per slot of `core`
    /// and `acc`, and one more for the result of comparing.
    extra: u16,
    m: Machine,
    /// Point of each lane.
    ids: Vec<u32>,
    /// Lanes that have already left.
    dead: Vec<u64>,
    /// Points with some segments left to run, less than a cycle.
    tail: &'a mut Vec<(u32, u32)>,
    failed: &'a mut [u64],
}

impl Runner<'_, '_> {
    /// Slot and kind of the checkpoint rows.
    fn rows(&self) -> impl Iterator<Item = (usize, Kd)> + use<> {
        let kin = self.kin;
        let v: Vec<_> = self.l.core.iter().copied().chain(self.l.acc.iter().map(|a| a.0)).map(|s| (s as usize, kin[s as usize])).collect();
        v.into_iter()
    }

    /// Runs the loop for the points in `active`.
    fn all(&mut self, active: &mut Vec<u32>, next: &mut Vec<u32>, batch: usize) {
        let period = self.l.period;
        let total = self.l.to - self.l.from;
        let (mut t, mut from, mut window) = (0, 0, FIRST.next_multiple_of(period));
        while t < total && !active.is_empty() {
            if t == from + window {
                from = t;
                window *= 2;
            }
            let len = ROUND.next_multiple_of(period).min(from + window - t).min(total - t);
            next.clear();
            for ids in active.chunks(batch) {
                self.batch(ids, t, len, from, from + window, total, next);
            }
            std::mem::swap(active, next);
            t += len;
        }
        // The points that jumped forward, in the order they must start.
        self.tail.sort_unstable_by_key(|&(left, id)| (std::cmp::Reverse(left), id));
        let tail = std::mem::take(self.tail);
        for part in tail.chunks(batch) {
            self.finish(part);
        }
        *self.tail = tail;
    }

    /// Runs a batch from `t` to `t + len`. The checkpoint is at `from` and
    /// the next one at `to`.
    #[allow(clippy::too_many_arguments)]
    fn batch(&mut self, ids: &[u32], t: usize, len: usize, from: usize, to: usize, total: usize, next: &mut Vec<u32>) {
        let period = self.l.period;
        self.ids.clear();
        self.ids.extend_from_slice(ids);
        self.b.lanes = ids.len();
        self.b.bad.fill(0);
        self.dead.fill(0);
        let id = || ids.iter().map(|&i| i as usize);
        for (s, &k) in self.kin.iter().enumerate() {
            self.pool.load(&self.b, s, slot(s), k, id());
        }
        for (j, (s, k)) in self.rows().enumerate() {
            let r = self.extra + j as u16;
            if t == from {
                self.pool.load(&self.b, s, r, k, id());
                if t + len < to {
                    self.ck.store(&self.b, s, r, k, id());
                }
            } else {
                self.ck.load(&self.b, s, r, k, id());
            }
        }
        // Compares the first slot of `core` with the checkpoint.
        let hit = self.extra + (self.l.core.len() + self.l.acc.len()) as u16;
        let probe = self.l.core.first().and_then(|&s| {
            let f = match self.kin[s as usize] {
                Kd::I => kern::icmp(self.m, kern::EQ, false),
                Kd::R | Kd::N => kern::fcmp(self.m, kern::FST, kern::EQ, false, false),
                _ => return None,
            };
            let (a, c) = (slot(s as usize), self.extra);
            Some(Op { f, k: [0; 2], d: hit, a, b: c, c, m: ONES })
        });
        let keeps = self.vars.iter().all(|v| v.guard.as_ref().is_some_and(|g| g.keeps));
        let pack = 3.0 * (self.kin.len() + self.l.core.len() + self.l.acc.len()) as f64;
        let (mut waste, mut gone) = (0.0, 0);
        // Lanes that have failed every condition since the start of the period
        // or, without a period, since `tests` was empty; it has the
        // conditions met from then on.
        let mut still = [u64::MAX; 64];
        let mut tests: Vec<u32> = Vec::new();
        let mut now = t;
        while now < t + len {
            let words = self.b.lanes.div_ceil(64);
            // The segments up to the next look around.
            let vars = match self.l.tests {
                Some(_) => &self.vars[now..(now + GROUP).min(t + len)],
                None => self.vars,
            };
            let cost: f64 = vars.iter().map(|v| v.cost).sum();
            if self.l.tests.is_none() {
                still[..words].fill(u64::MAX);
            }
            for (c, v) in vars.iter().enumerate() {
                // Registers were numbered by `lower` for this bank.
                unsafe { self.b.code(&v.pre) };
                let Some(g) = &v.guard else { continue };
                let last = match self.l.tests {
                    Some(n) => {
                        if !tests.contains(&g.class) {
                            tests.push(g.class);
                        }
                        tests.len() == n
                    }
                    None => keeps && c + 1 == period,
                };
                let (mut all, mut none) = (true, true);
                for w in 0..words {
                    let on = unsafe { *self.b.words(g.reg).add(w) };
                    let lanes = part(self.b.lanes, w);
                    still[w] &= !on;
                    if last && still[w] & lanes & !self.dead[w] != 0 {
                        // Unchanged for a whole period, or since a time when
                        // they failed every condition there is, and this
                        // segment is not going to touch them.
                        let done = still[w] & lanes & !self.dead[w];
                        each_bit(done, w, |i| self.leave(i, total, total, 0));
                        self.dead[w] |= done;
                        gone += done.count_ones() as usize;
                    }
                    all &= (on | self.dead[w]) & lanes == lanes;
                    none &= on & lanes & !self.dead[w] == 0;
                }
                if last && self.l.tests.is_some() {
                    still[..words].fill(u64::MAX);
                    tests.clear();
                }
                unsafe {
                    if none {
                        // Nobody left, or nobody goes in.
                        self.b.code(&g.no);
                    } else if all {
                        self.b.code(&g.yes);
                    } else {
                        self.b.code(&g.mix);
                    }
                }
            }
            now += vars.len();
            if let Some(op) = &probe {
                unsafe { self.b.ops(std::slice::from_ref(op), false) };
                for w in 0..words {
                    let hits = unsafe { *self.b.words(hit).add(w) } & part(self.b.lanes, w) & !self.dead[w];
                    each_bit(hits, w, |i| {
                        if self.repeats(i) && self.jump(i, now, now - from, total) {
                            self.dead[w] |= 1 << (i % 64);
                            gone += 1;
                        }
                    });
                }
            }
            if gone > 0 {
                if gone == self.b.lanes {
                    return;
                }
                waste += gone as f64 * cost;
                if waste > pack * self.b.lanes as f64 {
                    (waste, gone) = (0.0, 0);
                    self.compact();
                    // The lanes have moved.
                    still.fill(u64::MAX);
                    tests.clear();
                }
            }
        }
        self.compact();
        for (s, &k) in self.kin.iter().enumerate() {
            self.pool.store(&self.b, s, slot(s), k, self.ids.iter().map(|&i| i as usize));
        }
        for (i, &id) in self.ids.iter().enumerate() {
            if self.b.bad[i / 64] >> (i % 64) & 1 == 0 {
                next.push(id);
            } else {
                self.failed[id as usize / 64] |= 1 << (id % 64);
            }
        }
    }

    /// Whether lane `i` is in the state of the checkpoint.
    fn repeats(&self, i: usize) -> bool {
        self.l.core.iter().enumerate().all(|(j, &s)| {
            let k = self.kin[s as usize];
            unsafe { self.b.get(slot(s as usize), k, i) == self.b.get(self.extra + j as u16, k, i) }
        })
    }

    /// Stores the final state of a lane, or the state from which it has
    /// `left` segments to go.
    fn leave(&mut self, i: usize, now: usize, total: usize, left: usize) {
        let id = self.ids[i];
        if self.b.bad[i / 64] >> (i % 64) & 1 != 0 {
            self.failed[id as usize / 64] |= 1 << (id % 64);
            return;
        }
        debug_assert!(now <= total);
        for (s, &k) in self.kin.iter().enumerate() {
            *self.pool.at(s, id as usize) = unsafe { self.b.get(slot(s), k, i) };
        }
        if left > 0 {
            self.tail.push((left as u32, id));
        }
    }

    /// Lane `i` repeats with period `cycle` at time `now`: moves it as far
    /// ahead as whole cycles go. The slots that only accumulate constants
    /// get the sum of the skipped cycles, provided it is exact.
    fn jump(&mut self, i: usize, now: usize, cycle: usize, total: usize) -> bool {
        let left = total - now;
        let times = (left / cycle) as f64;
        let at = self.extra + self.l.core.len() as u16;
        let mut sums = [(0u64, false); 16];
        if self.l.acc.len() > sums.len() {
            return false;
        }
        for (j, &(s, most, int)) in self.l.acc.iter().enumerate() {
            let k = self.kin[s as usize];
            let (a, b) = unsafe { (self.b.get(at + j as u16, k, i), self.b.get(slot(s as usize), k, i)) };
            if a == b {
                continue;
            }
            let (x, y) = (number(k, a), number(k, b));
            let far = y.abs() + most * (left / self.l.period) as f64;
            let sum = y + times * (y - x);
            if int {
                if far > i32::MAX as f64 {
                    return false;
                }
                sums[j] = (sum as i32 as u32 as u64, true);
            } else {
                // Sums of integers below 2^53 are exact in any order.
                let near = x.abs() + most * (cycle / self.l.period) as f64;
                if x.fract() != 0.0 || y.fract() != 0.0 || !(far.max(near) < 9007199254740992.0) || a == 1 << 63 || b == 1 << 63 {
                    return false;
                }
                sums[j] = (sum.to_bits(), true);
            }
        }
        for (j, &(s, ..)) in self.l.acc.iter().enumerate() {
            if sums[j].1 {
                unsafe { self.b.set(slot(s as usize), self.kin[s as usize], i, sums[j].0) };
            }
        }
        self.leave(i, now, total, left % cycle);
        true
    }

    /// Closes the gaps left by the dead lanes.
    fn compact(&mut self) {
        let lanes = self.b.lanes;
        let mut keep = Vec::with_capacity(lanes);
        for w in 0..lanes.div_ceil(64) {
            each_bit(!self.dead[w] & part(lanes, w), w, |i| keep.push(i));
        }
        if keep.len() == lanes {
            return;
        }
        let regs = self.kin.iter().enumerate().map(|(s, &k)| (slot(s), k));
        let regs = regs.chain(self.rows().enumerate().map(|(j, (_, k))| (self.extra + j as u16, k)));
        for (r, k) in regs {
            // Lanes only move down, so each is read before it is written.
            unsafe {
                match Cl::of(k) {
                    Cl::B => keep.iter().enumerate().for_each(|(j, &i)| self.b.set(r, k, j, self.b.get(r, k, i))),
                    Cl::I => {
                        let p = self.b.row::<u32>(r);
                        keep.iter().enumerate().for_each(|(j, &i)| *p.add(j) = *p.add(i));
                    }
                    _ => {
                        let p = self.b.words(r);
                        keep.iter().enumerate().for_each(|(j, &i)| *p.add(j) = *p.add(i));
                    }
                }
            }
        }
        for (j, &i) in keep.iter().enumerate() {
            self.ids[j] = self.ids[i];
            let bad = self.b.bad[i / 64] >> (i % 64) & 1;
            self.b.bad[j / 64] = self.b.bad[j / 64] & !(1 << (j % 64)) | bad << (j % 64);
        }
        self.ids.truncate(keep.len());
        self.b.lanes = keep.len();
        // Junk past the end never counts, but the next lanes may land there.
        for w in 0..self.b.bad.len() {
            self.b.bad[w] &= part(keep.len(), w);
        }
        self.dead.fill(0);
    }

    /// Runs the last segments of points that have `left` to go, the longest
    /// first.
    fn finish(&mut self, part: &[(u32, u32)]) {
        let period = self.l.period;
        self.b.bad.fill(0);
        self.b.lanes = 0;
        let mut left = part.first().map_or(0, |p| p.0 as usize);
        while left > 0 {
            while let Some(&(l, id)) = part.get(self.b.lanes)
                && l as usize == left
            {
                for (s, &k) in self.kin.iter().enumerate() {
                    unsafe { self.b.set(slot(s), k, self.b.lanes, *self.pool.at(s, id as usize)) };
                }
                self.b.lanes += 1;
            }
            for v in self.vars {
                unsafe { self.b.segment(v) };
            }
            left -= period;
        }
        for (s, &k) in self.kin.iter().enumerate() {
            self.pool.store(&self.b, s, slot(s), k, part.iter().map(|p| p.1 as usize));
        }
        for (i, p) in part.iter().enumerate() {
            if self.b.bad[i / 64] >> (i % 64) & 1 != 0 {
                self.failed[p.1 as usize / 64] |= 1 << (p.1 % 64);
            }
        }
    }
}
