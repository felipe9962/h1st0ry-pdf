//! From a program to a sequence of compiled segments, and the stretches
//! where the sequence repeats.
//!
//! The program is cut after every top-level conditional. Segments that say
//! the same, however they are spelled, share their code, so a loop that was
//! unrolled thousands of times is compiled once and shows as a run of equal
//! segments.

use std::collections::HashMap;

use crate::ir::*;
use crate::kern::Machine;
use crate::lower::{Variant, lower};
use crate::{Ins, STACK_MAX, V};

/// Code without conditionals is cut in pieces of about this many
/// instructions.
const WINDOW: usize = 2048;
/// Longest segment whose text is remembered.
const MEMO: usize = 512;
/// Most kernels in a plan.
const MAX_OPS: usize = 2 << 20;
/// Longest repeating pattern looked for, in segments.
const MAX_PERIOD: usize = 16;
/// Shortest repeating stretch worth special treatment, in segments.
const MIN_LOOP: usize = 48;
/// Most different conditions in a stretch that does not repeat.
const MAX_CLASSES: usize = 8;

/// A stretch `from..to` of the segment sequence, a whole number of times a
/// pattern of `period` segments.
pub struct Loop {
    pub from: usize,
    pub to: usize,
    pub period: usize,
    /// There is no pattern (and `period` is 1), but every segment leaves
    /// alone the points that fail its condition, and there are only this
    /// many conditions: a point that fails them all in a row is done.
    pub tests: Option<usize>,
    /// Slots that a period can change, other than `acc`, at its boundary.
    pub core: Vec<u16>,
    /// Slots that only have constants added, with the largest total
    /// magnitude added in a period and whether they are integers.
    pub acc: Vec<(u16, f64, bool)>,
}

pub enum Step {
    Run(usize, usize),
    Loop(Loop),
}

pub struct Plan {
    pub vars: Vec<Variant>,
    pub seq: Vec<u32>,
    pub steps: Vec<Step>,
    /// Lanes per batch.
    pub batch: usize,
    pub regs: usize,
    pub kout: Box<[Kd]>,
    pub checks: bool,
    /// Made for inputs as in [`Ty::TAME`].
    pub tame: bool,
}

/// Net stack effect of an instruction; approximate for operators whose
/// count is not literal.
fn delta(i: &Ins) -> isize {
    use crate::Op::*;
    match i {
        Ins::Push(_) | Ins::IndexN(_) | Ins::Op(Dup) => 1,
        Ins::CopyN(k) => *k as isize,
        Ins::RollN(..) | Ins::Skip(_) => 0,
        Ins::Unless(_) => -1,
        Ins::Op(Add | Sub | Mul | Div | Idiv | Mod | Atan | Exp | And | Or | Xor | Bitshift | Eq | Ne | Lt | Le | Gt | Ge | Pop | Copy) => -1,
        Ins::Op(Roll) => -2,
        Ins::Op(_) => 0,
    }
}

/// End of the segment that starts at `from`, and whether it ends in a
/// conditional.
fn cut(code: &[Ins], from: usize) -> Option<(usize, bool)> {
    let (mut depth, mut best, mut at) = (0isize, isize::MAX, from);
    for pc in from..code.len() {
        if let Ins::Unless(_) = code[pc] {
            return Some((if_parts(code, pc, code.len())?.2, true));
        }
        depth += delta(&code[pc]);
        let n = pc - from + 1;
        if n >= WINDOW / 2 && depth <= best {
            (best, at) = (depth, pc + 1);
        }
        if n >= WINDOW {
            return Some((at, false));
        }
    }
    Some((code.len(), false))
}

/// The exact text of a segment.
fn spell(code: &[Ins], key: &mut Vec<u64>) {
    for i in code {
        let (t, v) = match *i {
            Ins::Push(V::I(x)) => (1, x as u32 as u64),
            Ins::Push(V::R(x)) => (2, x.to_bits()),
            Ins::Push(V::B(x)) => (3, x as u64),
            Ins::Op(o) => (4, o as u64),
            Ins::CopyN(k) => (5, k as u64),
            Ins::IndexN(k) => (6, k as u64),
            Ins::RollN(k, j) => (7, k as u64 | (j as u64) << 32),
            Ins::Unless(k) => (8, k as u64),
            Ins::Skip(k) => (9, k as u64),
        };
        key.push(t);
        key.push(v);
    }
}

/// What is known of a slot along the program.
#[derive(Clone, Copy)]
struct Slot {
    /// The type the code of the next segment is compiled for.
    ty: Ty,
    /// How often that type has been widened.
    moves: u32,
    /// Bounds of the value itself, for integers: they may be tighter than
    /// those of `ty`.
    lo: f64,
    hi: f64,
}

impl Slot {
    fn new(ty: Ty, moves: u32) -> Slot {
        Slot { ty, moves, lo: ty.lo, hi: ty.hi }
    }
}

/// A number for the condition of a guard: the same for the same function of
/// the stack.
fn class(g: &Graph, (test, flip): (Id, bool), known: &mut HashMap<[u64; 3], u32>) -> u32 {
    let mut num = |key: [u64; 3]| {
        let next = known.len() as u32 + 1;
        *known.entry(key).or_insert(next)
    };
    // Only what comes before the condition can matter to it.
    let mut ids = vec![0u32; test as usize + 1];
    for i in 0..=test as usize {
        let v = &g.n[i];
        let of = |r: Id| ids.get(r as usize).copied().unwrap_or(0) as u64;
        let imm = if i < g.depth_in { (i as u64) << 8 | v.ty.k as u64 } else { v.imm };
        ids[i] = num([v.k as u64, imm, of(v.a) << 32 | of(v.b)]);
    }
    num([u64::MAX, flip as u64, ids[test as usize] as u64])
}

impl Plan {
    /// `None` when the program is better left to the interpreter.
    pub fn build(code: &[Ins], n_in: usize, n_out: usize, assume: Assume, m: Machine) -> Option<Plan> {
        let mut st = vec![Slot::new(if assume.tame { Ty::TAME } else { Ty::REAL }, 0); n_in.min(STACK_MAX / 2)];
        let mut p = Plan { vars: Vec::new(), seq: Vec::new(), steps: Vec::new(), batch: 0, regs: 0, kout: Box::new([]), checks: false, tame: assume.tame };
        let mut b = Builder::new(assume);
        let mut by_text: HashMap<Vec<u64>, (u32, Vec<Ty>)> = HashMap::new();
        let mut by_graph: HashMap<Vec<u64>, u32> = HashMap::new();
        let mut tests: HashMap<[u64; 3], u32> = HashMap::new();
        let (mut pc, mut ops) = (0, 0);
        while pc < code.len() {
            let (end, branches) = cut(code, pc)?;
            let entry: Vec<Ty> = st.iter().map(|s| s.ty).collect();
            let mut text = Vec::new();
            if end - pc <= MEMO {
                text.reserve(entry.len() * 3 + (end - pc) * 2);
                text.extend(entry.iter().flat_map(|t| t.key()));
                spell(&code[pc..end], &mut text);
            }
            let known = if text.is_empty() { None } else { by_text.get(&text) };
            let (var, exit) = match known {
                Some(k) => k.clone(),
                None => {
                    b.build(code, pc, end, &entry)?;
                    let exit: Vec<Ty> = b.g.outs.iter().map(|&o| b.g.n[o as usize].ty).collect();
                    let mut key = b.canonical();
                    key.extend(entry.iter().flat_map(|t| t.key()));
                    let var = match by_graph.get(&key) {
                        Some(&v) => v,
                        None => {
                            let mut v = lower(&b.g, m)?;
                            if let Some(g) = &mut v.guard
                                && g.keeps
                                && g.pure
                            {
                                g.class = class(&b.g, g.test, &mut tests);
                            }
                            ops += v.size();
                            if ops > MAX_OPS {
                                return None;
                            }
                            p.vars.push(v);
                            by_graph.insert(key, p.vars.len() as u32 - 1);
                            p.vars.len() as u32 - 1
                        }
                    };
                    if !text.is_empty() {
                        by_text.insert(text, (var, exit.clone()));
                    }
                    (var, exit)
                }
            };
            p.seq.push(var);
            st = step(&st, &exit, &p.vars[var as usize], branches);
            pc = end;
        }
        let last = p.seq.last().map(|&v| &p.vars[v as usize])?;
        p.kout = last.kout.clone();
        if p.kout.len() < n_out || p.kout[p.kout.len() - n_out..].contains(&Kd::X) {
            return None;
        }
        p.regs = p.vars.iter().map(|v| v.regs).max()?;
        p.checks = p.vars.iter().any(|v| v.checks);
        let cost = |narrow| p.seq.iter().map(|&v| &p.vars[v as usize]).filter(|v| v.narrow == narrow).map(|v| v.cost).sum::<f64>();
        p.batch = if cost(true) > cost(false) { 2048 } else { 256 };
        p.find_loops();
        Some(p)
    }

    /// Its shape, in one line.
    pub fn summary(&self) -> String {
        let ops: usize = self.vars.iter().map(Variant::size).sum();
        let mut t = format!("{} segments, {} distinct, {ops} kernels, {} registers, batches of {}:", self.seq.len(), self.vars.len(), self.regs, self.batch);
        for s in self.steps.iter().take(12) {
            t += &match s {
                Step::Run(a, b) => format!(" run {}", b - a),
                Step::Loop(Loop { from, to, tests: Some(n), .. }) => format!(" stretch {} with {n} tests", to - from),
                Step::Loop(l) => format!(" loop {} by {} (state {:?}, sums {:?})", l.to - l.from, l.period, l.core, l.acc),
            };
        }
        if self.steps.len() > 12 { t + " ..." } else { t }
    }

    fn find_loops(&mut self) {
        let n = self.seq.len();
        let mut runs = Vec::new();
        for period in 1..=MAX_PERIOD {
            let mut from = 0;
            for i in period..=n {
                if i == n || self.seq[i] != self.seq[i - period] {
                    let len = (i - from) / period * period;
                    if len >= MIN_LOOP.max(4 * period) {
                        runs.push((from, from + len, period));
                    }
                    from = i + 1 - period;
                }
            }
        }
        // The longest first; a multiple of a period covers no more than the
        // period itself, give or take the rounding.
        runs.sort_by_key(|&(a, b, p)| (std::cmp::Reverse((b - a) / 64), p, a));
        let mut taken = vec![false; n];
        let mut loops = Vec::new();
        for (a, b, period) in runs {
            if taken[a..b].contains(&true) {
                // Overlapping runs of different patterns are rare: the
                // rest of this one runs without shortcuts.
                continue;
            }
            taken[a..b].fill(true);
            loops.push((a, b, period));
        }
        loops.sort_unstable();
        let mut at = 0;
        for (from, to, period) in loops {
            self.stretches(at, from);
            at = to;
            self.steps.push(Step::Loop(self.describe(from, to, period)));
        }
        self.stretches(at, n);
    }

    /// Adds the steps for a part of the sequence without repetitions.
    fn stretches(&mut self, from: usize, to: usize) {
        let test = |v: u32| self.vars[v as usize].guard.as_ref().map_or(0, |g| g.class);
        let mut steps = Vec::new();
        // `done`: up to where there are steps; `at`: start of the stretch.
        let (mut done, mut at, mut seen) = (from, from, Vec::new());
        for i in from..=to {
            let c = if i < to { test(self.seq[i]) } else { 0 };
            let fits = c != 0 && (at == i || self.vars[self.seq[i] as usize].kin == self.vars[self.seq[at] as usize].kin);
            if fits && (seen.contains(&c) || seen.len() < MAX_CLASSES) {
                if !seen.contains(&c) {
                    seen.push(c);
                }
                continue;
            }
            if i - at >= MIN_LOOP {
                if done < at {
                    steps.push(Step::Run(done, at));
                }
                let l = Loop { from: at, to: i, period: 1, tests: Some(seen.len()), core: Vec::new(), acc: Vec::new() };
                steps.push(Step::Loop(l));
                done = i;
            }
            // The segment that did not fit may begin the next one.
            seen.clear();
            at = if c != 0 { i } else { i + 1 };
            if c != 0 {
                seen.push(c);
            }
        }
        if done < to {
            steps.push(Step::Run(done, to));
        }
        self.steps.append(&mut steps);
    }

    fn describe(&self, from: usize, to: usize, period: usize) -> Loop {
        let vars: Vec<&Variant> = self.seq[from..from + period].iter().map(|&v| &self.vars[v as usize]).collect();
        let d = vars[0].kin.len();
        let (mut core, mut acc) = (Vec::new(), Vec::new());
        let same = vars.iter().all(|v| v.kin == vars[0].kin);
        for s in 0..d {
            if same && vars.iter().all(|v| v.fixed[s]) {
                continue;
            }
            let sum = vars.iter().map(|v| if v.fixed[s] { Some((0.0, 0.0)) } else { v.acc[s] });
            let sum = sum.map(|x| x.map(|(l, h)| h.max(-l))).sum::<Option<f64>>();
            match sum.filter(|_| same) {
                Some(x) => acc.push((s as u16, x, vars[0].kin[s] == Kd::I)),
                None => core.push(s as u16),
            }
        }
        // The top of the stack is usually the busiest.
        core.reverse();
        Loop { from, to, period, tests: None, core, acc }
    }
}

/// The slots after a segment.
fn step(old: &[Slot], exit: &[Ty], v: &Variant, branches: bool) -> Vec<Slot> {
    if !branches {
        return exit.iter().map(|&t| Slot::new(t, 0)).collect();
    }
    let same = old.len() == exit.len();
    let next = |(i, t): (usize, &Ty)| {
        let Some(o) = old.get(i) else { return Slot::new(*t, 0) };
        let (mut lo, mut hi) = (t.lo, t.hi);
        if t.k == Kd::I && o.ty.k == Kd::I && same {
            if v.fixed[i] {
                return *o;
            }
            if let Some((l, h)) = v.acc[i] {
                (lo, hi) = (lo.max(o.lo + l), hi.min(o.hi + h));
            }
        }
        let mut s = Slot { lo, hi, ..*o };
        if t.k == Kd::I && o.ty.k == Kd::I && lo >= o.ty.lo && hi <= o.ty.hi {
            return s;
        }
        s.ty = settle(&o.ty, &if t.k == Kd::I { Ty::int(lo, hi) } else { *t }, &mut s.moves);
        s
    };
    exit.iter().enumerate().map(next).collect()
}
