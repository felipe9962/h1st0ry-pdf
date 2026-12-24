//! From the graph of a segment to kernels over registers.
//!
//! The conditional that ends a segment gets three versions of its code: all
//! points take the first arm, all take the second, or both are computed and
//! merged with selections. Nested conditionals always merge, but an arm that
//! no point takes is skipped.

use crate::ir::*;
use crate::kern::{self as k, Kern, Machine, Op};

/// What a register holds per lane.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Cl {
    F,
    I,
    H,
    B,
}

impl Cl {
    pub fn bits(self) -> usize {
        match self {
            Cl::F => 64,
            Cl::I => 32,
            Cl::H => 16,
            Cl::B => 1,
        }
    }

    pub fn of(k: Kd) -> Cl {
        match k {
            Kd::B => Cl::B,
            Kd::I => Cl::I,
            _ => Cl::F,
        }
    }
}

/// Register with every bit set, never written.
pub const ONES: u16 = 0;
/// Register of the first stack slot at the start and end of a segment.
pub const SLOT0: u16 = 1;
const MAX_REGS: usize = 4096;

pub struct Code {
    pub ops: Box<[Op]>,
    /// Register swaps that bring the results to the slots.
    pub perm: Box<[(u16, u16)]>,
    /// Uses the control kernels.
    pub ctl: bool,
}

pub struct Guard {
    /// Register with the condition, or with its opposite, at the end of the
    /// common part.
    pub reg: u16,
    /// For the points where it is set.
    pub yes: Code,
    pub no: Code,
    pub mix: Code,
    /// Points that fail the condition keep their whole stack.
    pub keeps: bool,
    /// Node of the graph with the condition; whether `reg` is its opposite.
    pub test: (Id, bool),
    /// The common part does nothing but compute, so points that fail the
    /// condition go through the segment without a trace.
    pub pure: bool,
    /// Guards of the same number, other than 0, test the same thing.
    pub class: u32,
}

pub struct Variant {
    pub kin: Box<[Kd]>,
    pub kout: Box<[Kd]>,
    pub pre: Code,
    pub guard: Option<Guard>,
    /// Some kernel may send points to the interpreter.
    pub checks: bool,
    pub regs: usize,
    /// Rough cost of the common case, in simple operations.
    pub cost: f64,
    /// 16-bit lanes dominate.
    pub narrow: bool,
    /// Slots that only ever have constants added: the least and the most
    /// that one pass can add.
    pub acc: Vec<Option<(f64, f64)>>,
    /// Slots that never change.
    pub fixed: Vec<bool>,
}

impl Variant {
    /// Kernels in it.
    pub fn size(&self) -> usize {
        let g = self.guard.as_ref().map_or(0, |g| g.yes.ops.len() + g.no.ops.len() + g.mix.ops.len());
        // Even an empty one takes room.
        self.pre.ops.len() + g + 8
    }
}

/// Operation on virtual registers.
#[derive(Clone, Copy)]
struct VOp {
    f: Kern,
    k: [u64; 2],
    d: u32,
    r: [u32; 4],
}

type Reg = u32;
const VONES: Reg = 0;
const VSLOT0: Reg = 1;

/// Too many registers, or a case the 16-bit code does not handle.
pub struct Fail;
type Res<T> = Result<T, Fail>;

struct Lower<'a> {
    g: &'a Graph,
    m: Machine,
    blk: Vec<u32>,
    uses: Vec<u32>,
    /// Computed as part of its only user.
    inside: Vec<bool>,
    /// Computed when the comparison that uses it asks.
    late: Vec<bool>,
    /// Comparisons that begin with an estimate, and the nodes they estimate.
    guess: Vec<(Id, Vec<Id>)>,
    cl: Vec<Cl>,
    ops: Vec<VOp>,
    /// Node value, its `f64` and 16-bit versions, rows filled with constants.
    val: Vec<Reg>,
    val_f: Vec<Reg>,
    val_h: Vec<Reg>,
    /// Entries of the last two to forget when a block ends.
    log: Vec<Id>,
    act: Reg,
    checks: bool,
    ctl: bool,
    cost: f64,
    ring: Option<Ring>,
}

const LIB_COST: f64 = 30.0;
/// Most nodes that a comparison estimates.
const MAX_GUESS: usize = 24;

/// The slots whose value is only used to add constants to it.
fn accumulators(g: &Graph) -> Vec<Option<(f64, f64)>> {
    let d = g.depth_in;
    let n = g.n.len();
    if g.outs.len() != d {
        return vec![None; d];
    }
    // owner[i]: the slot whose running value node i is.
    let mut owner = vec![NONE; n];
    let mut sum = vec![(0.0f64, 0.0f64); d];
    let mut ok = vec![true; d];
    for (i, o) in owner.iter_mut().enumerate().take(d) {
        *o = i as Id;
        ok[i] = matches!(g.n[i].ty.k, Kd::I | Kd::R);
    }
    for i in d..n {
        let v = &g.n[i];
        let k = if v.b == NONE || v.k == Kn::If { Kn::In } else { g.n[v.b as usize].k };
        let imm = || g.n[v.b as usize].imm;
        let step = match (v.k, k) {
            (Kn::IAdd, Kn::CI) => Some(imm() as u32 as i32 as f64),
            (Kn::FAdd, Kn::CI) if v.ty.k == Kd::R => Some(imm() as u32 as i32 as f64),
            (Kn::FAdd, Kn::CF) if v.ty.k == Kd::R => Some(f64::from_bits(imm())).filter(|c| c.fract() == 0.0),
            _ => None,
        };
        if let Some(c) = step {
            let o = owner[v.a as usize];
            if o != NONE {
                owner[i] = o;
                let s = &mut sum[o as usize];
                *s = (s.0 + c.min(0.0), s.1 + c.max(0.0));
            }
            continue;
        }
        if v.k == Kn::Phi {
            let (x, y) = (owner[v.a as usize], owner[v.b as usize]);
            if x == y {
                owner[i] = x;
                continue;
            }
        }
        for r in refs(v) {
            if r != NONE && owner[r as usize] != NONE {
                ok[owner[r as usize] as usize] = false;
            }
        }
    }
    for (s, &o) in g.outs.iter().enumerate() {
        let w = owner[o as usize];
        if w != s as Id {
            ok[s] = false;
            if w != NONE {
                ok[w as usize] = false;
            }
        }
    }
    (0..d).map(|s| ok[s].then_some(sum[s])).collect()
}

fn unchanged(g: &Graph) -> Vec<bool> {
    (0..g.depth_in)
        .map(|s| {
            let Some(&o) = g.outs.get(s) else { return false };
            let (v, t) = (&g.n[o as usize], &g.n[s].ty);
            // An integer of known value was replaced with a constant.
            o == s as Id || v.k == Kn::CI && t.k == Kd::I && t.lo == t.hi && v.imm as u32 as i32 as f64 == t.lo
        })
        .collect()
}

/// Value operands of a node.
fn refs(v: &Node) -> [Id; 2] {
    match v.k {
        Kn::If => [v.a, NONE],
        _ => [v.a, v.b],
    }
}

fn arith(k: Kn) -> Option<u8> {
    Some(match k {
        Kn::FAdd => k::ADD,
        Kn::FSub => k::SUB,
        Kn::FMul => k::MUL,
        _ => return None,
    })
}

fn swapped(o: u8) -> u8 {
    match o {
        k::SUB => k::RSUB,
        k::RSUB => k::SUB,
        k::DIV => k::RDIV,
        k::RDIV => k::DIV,
        o => o,
    }
}

impl<'a> Lower<'a> {
    fn new(g: &'a Graph, m: Machine) -> Lower<'a> {
        let n = g.n.len();
        let mut blk = vec![0u32; n];
        for (b, r) in g.blocks.iter().enumerate() {
            // Inner blocks come later in the list and overwrite.
            blk[r.start as usize..r.end as usize].fill(b as u32);
        }
        let mut uses = vec![0u32; n];
        for v in &g.n {
            for r in refs(v) {
                if r != NONE {
                    uses[r as usize] += 1;
                }
            }
        }
        for &o in &g.outs {
            uses[o as usize] += 1;
        }
        let mut cl = vec![Cl::B];
        cl.extend(g.n[..g.depth_in].iter().map(|v| Cl::of(v.ty.k)));
        let mut val = vec![NONE; n];
        for (i, v) in val.iter_mut().enumerate().take(g.depth_in) {
            *v = VSLOT0 + i as Reg;
        }
        let mut l = Lower {
            g,
            m,
            blk,
            uses,
            inside: vec![false; n],
            late: vec![false; n],
            guess: Vec::new(),
            cl,
            ops: Vec::new(),
            val,
            val_f: vec![NONE; n],
            val_h: vec![NONE; n],
            log: Vec::new(),
            act: VONES,
            checks: false,
            ctl: false,
            cost: 0.0,
            ring: None,
        };
        l.find_guesses();
        l.fold_in();
        l
    }

    /// Finds the comparisons that depend on sines or cosines nobody else
    /// needs. An estimate with a known margin of error settles them for
    /// nearly every point, and the exact value is only computed for the rest.
    fn find_guesses(&mut self) {
        for i in self.g.depth_in as Id..self.g.n.len() as Id {
            let v = self.node(i);
            if !matches!(v.k, Kn::FLt | Kn::FLe | Kn::FEq) {
                continue;
            }
            let mut set = Vec::new();
            let mut todo = vec![(v.a, i), (v.b, i)];
            while let Some((u, by)) = todo.pop() {
                if set.contains(&u) || !self.private(u, by) {
                    continue;
                }
                let w = self.node(u);
                match w.k {
                    Kn::FSin | Kn::FCos => {}
                    Kn::FAdd | Kn::FSub | Kn::FMul => todo.extend([(w.a, u), (w.b, u)]),
                    Kn::FNeg | Kn::FAbs => todo.push((w.a, u)),
                    _ => continue,
                }
                set.push(u);
                if set.len() > MAX_GUESS {
                    break;
                }
            }
            let trig = set.iter().any(|&u| matches!(self.node(u).k, Kn::FSin | Kn::FCos));
            if !trig || set.len() > MAX_GUESS || self.margin(i, &set).is_none() {
                continue;
            }
            set.sort_unstable();
            for &u in &set {
                self.late[u as usize] = true;
            }
            self.guess.push((i, set));
        }
    }

    /// Whether `v` is the only user of `u`.
    fn private(&self, u: Id, v: Id) -> bool {
        let w = self.node(v);
        let here = (w.a == u) as u32 + (w.b == u) as u32;
        u >= self.g.depth_in as Id && self.uses[u as usize] == here && self.blk[u as usize] == self.blk[v as usize] && self.node(u).fl == 0
    }

    /// Bound of the magnitude of a node, if it is a finite number.
    fn size(&self, u: Id) -> Option<f64> {
        let t = &self.node(u).ty;
        let s = t.lo.abs().max(t.hi.abs());
        (!t.nan && s < 1e200).then_some(s)
    }

    /// Bound of the distance between the value of node `u` and an estimate
    /// that follows the same steps, except for the sines and cosines, over
    /// the nodes of `set`.
    fn error(&self, u: Id, set: &[Id]) -> Option<f64> {
        if !set.contains(&u) {
            return self.size(u).map(|_| 0.0);
        }
        let v = self.node(u);
        if matches!(v.k, Kn::FSin | Kn::FCos) {
            return (self.size(v.a)? <= k::TRIG_MAX).then_some(k::TRIG_ERR);
        }
        let (x, a) = (self.size(v.a)?, self.error(v.a, set)?);
        if matches!(v.k, Kn::FNeg | Kn::FAbs) {
            return Some(a);
        }
        let (y, b) = (self.size(v.b)?, self.error(v.b, set)?);
        if a == 0.0 && b == 0.0 {
            // The same operation on the same numbers.
            return Some(0.0);
        }
        // Both results are rounded: a relative 2^-53 each, or less than
        // 10^-300. The slack of the constants covers the rounding here.
        let (e, most) = match v.k {
            Kn::FMul => (x * b + y * a + a * b, (x + a) * (y + b)),
            _ => (a + b, x + a + y + b),
        };
        Some((e + most * 3e-16) * (1.0 + 1e-9) + 1e-300)
    }

    /// The error of the estimate of both sides of a comparison together.
    fn margin(&self, i: Id, set: &[Id]) -> Option<f64> {
        let v = self.node(i);
        let (x, y) = (self.size(v.a)?, self.size(v.b)?);
        let (a, b) = (self.error(v.a, set)?, self.error(v.b, set)?);
        // For the rounding of the difference, or of the constants.
        let e = (a + b + (x + a + y + b) * 3e-16) * (1.0 + 1e-9);
        (e.is_finite() && e < 1e-3 * (x + y)).then_some(e)
    }

    /// Row with the estimate of a node.
    fn estimate(&mut self, u: Id, set: &[Id]) -> Res<Reg> {
        if !set.contains(&u) {
            return self.fr(u);
        }
        let v = self.node(u);
        let o = arith(v.k).unwrap_or(k::ADD);
        let a = match v.k {
            Kn::FSin | Kn::FCos => self.fr(v.a)?,
            Kn::FNeg | Kn::FAbs => self.estimate(v.a, set)?,
            _ => {
                let (o, a, b) = if self.fk(v.a).is_some() { (swapped(o), v.b, v.a) } else { (o, v.a, v.b) };
                let r = self.estimate(a, set)?;
                let (rb, kb, isb) = match self.fk(b) {
                    Some(c) => (NONE, c.to_bits(), true),
                    None if b == a => (r, 0, false),
                    None => (self.estimate(b, set)?, 0, false),
                };
                return Ok(self.op(k::f2(self.m, o, isb), Cl::F, [r, rb, NONE], [kb, 0]));
            }
        };
        let f = match v.k {
            Kn::FSin | Kn::FCos => {
                self.cost += 3.0;
                k::trig(self.m, v.k == Kn::FCos)
            }
            Kn::FNeg => k::f1(self.m, k::NEG),
            _ => k::f1(self.m, k::ABS),
        };
        Ok(self.op(f, Cl::F, [a, NONE, NONE], [0; 2]))
    }

    /// A comparison of [`Lower::find_guesses`].
    fn guess(&mut self, i: Id, c: u8, set: &[Id]) -> Res<Reg> {
        let v = self.node(i);
        let e = self.margin(i, set).ok_or(Fail)?;
        // a - b is within `e` of the difference of the estimates.
        let (row, at) = if let Some(y) = self.fk(v.b) {
            (self.estimate(v.a, set)?, y)
        } else {
            let (a, b) = (self.estimate(v.a, set)?, self.estimate(v.b, set)?);
            (self.op(k::f2(self.m, k::SUB, false), Cl::F, [a, b, NONE], [0; 2]), 0.0)
        };
        let test = |s: &mut Self, c, x: f64| s.op(k::fcmp(s.m, k::FST, c, false, true), Cl::B, [row, NONE, NONE], [0, x.to_bits()]);
        let below = test(self, k::LT, at - e);
        let near = test(self, k::LE, at + e);
        let near = self.op(k::b3(k::BANDN), Cl::B, [near, below, NONE], [0; 2]);
        let outer = self.act;
        let near = if outer == VONES { near } else { self.op(k::b3(k::BAND), Cl::B, [near, outer, NONE], [0; 2]) };
        // The exact code, for the lanes in doubt.
        let (from, mark, cost) = (self.ops.len(), self.log.len(), self.cost);
        self.ops.push(VOp { f: k::skip_none, k: [0; 2], d: NONE, r: [NONE, NONE, NONE, near] });
        self.ctl = true;
        self.act = near;
        for &u in set {
            if !self.inside[u as usize] {
                self.emit(u)?;
            }
        }
        let exact = self.fcompare(i, c)?;
        self.ops[from].k[0] = (self.ops.len() - from - 1) as u64;
        self.act = outer;
        self.forget(mark);
        self.cost = cost + 1.0;
        let r = self.op(k::b3(k::BAND), Cl::B, [near, exact, NONE], [0; 2]);
        Ok(if c == k::EQ { r } else { self.op(k::b3(k::BOR), Cl::B, [below, r, NONE], [0; 2]) })
    }

    fn node(&self, i: Id) -> &'a Node {
        &self.g.n[i as usize]
    }

    /// Whether `u` can be computed inside its user `v`.
    fn can(&self, u: Id, v: Id) -> bool {
        self.uses[u as usize] == 1 && self.blk[u as usize] == self.blk[v as usize] && self.node(u).fl == 0 && !self.inside[u as usize]
    }

    /// Whether `u`, of kind `FAbs`, can take its operand in.
    fn abs_of(&self, u: Id) -> bool {
        let w = self.node(u).a;
        matches!(self.node(w).k, Kn::FMul | Kn::FSub) && self.can(w, u)
    }

    /// Decides which nodes are computed inside their user.
    fn fold_in(&mut self) {
        for i in (self.g.depth_in as Id..self.g.n.len() as Id).rev() {
            if self.inside[i as usize] {
                continue;
            }
            let v = *self.node(i);
            match v.k {
                Kn::FAdd | Kn::FSub | Kn::FMul => {
                    let pick = [v.a, v.b].into_iter().find(|&u| self.can(u, i) && arith(self.node(u).k).is_some());
                    let pick = pick.or_else(|| [v.a, v.b].into_iter().find(|&u| self.can(u, i) && self.node(u).k == Kn::FAbs));
                    let Some(u) = pick else { continue };
                    if self.node(u).k == Kn::FAbs {
                        if self.abs_of(u) {
                            // |a * b| + c
                            let w = self.node(u).a;
                            self.inside[u as usize] = true;
                            self.inside[w as usize] = true;
                        } else if v.k == Kn::FMul {
                            // a * |b|
                            self.inside[u as usize] = true;
                        }
                        continue;
                    }
                    self.inside[u as usize] = true;
                    if self.node(u).k == Kn::FMul {
                        // a * |b| + c
                        let w = self.node(u);
                        if let Some(x) = [w.a, w.b].into_iter().find(|&x| self.node(x).k == Kn::FAbs && self.can(x, u)) {
                            self.inside[x as usize] = true;
                        }
                    }
                }
                Kn::FAbs if self.abs_of(i) => self.inside[v.a as usize] = true,
                Kn::FLt | Kn::FLe | Kn::FEq => {
                    if let Some(u) = [v.a, v.b].into_iter().find(|&u| self.can(u, i) && arith(self.node(u).k).is_some()) {
                        self.inside[u as usize] = true;
                    }
                }
                _ => {}
            }
        }
    }

    fn reg(&mut self, c: Cl) -> Reg {
        self.cl.push(c);
        self.cl.len() as Reg - 1
    }

    fn op(&mut self, f: Kern, c: Cl, r: [Reg; 3], k: [u64; 2]) -> Reg {
        let d = self.reg(c);
        self.ops.push(VOp { f, k, d, r: [r[0], r[1], r[2], self.act] });
        self.cost += c.bits().max(8) as f64 / 64.0;
        d
    }

    /// An operation without result.
    fn act(&mut self, f: Kern, a: Reg, k: [u64; 2]) {
        self.ops.push(VOp { f, k, d: NONE, r: [a, NONE, NONE, self.act] });
        self.checks = true;
    }

    /// The constant value of a node, as a real.
    fn fk(&self, i: Id) -> Option<f64> {
        let v = self.node(i);
        match v.k {
            Kn::CI => Some(v.imm as u32 as i32 as f64),
            Kn::CF => Some(f64::from_bits(v.imm)),
            _ => None,
        }
    }

    fn ik(&self, i: Id) -> Option<i32> {
        let v = self.node(i);
        (v.k == Kn::CI).then_some(v.imm as u32 as i32)
    }

    /// Row with the value as `f64`.
    fn fr(&mut self, i: Id) -> Res<Reg> {
        if self.val_f[i as usize] != NONE {
            return Ok(self.val_f[i as usize]);
        }
        let r = if let Some(c) = self.fk(i) {
            self.op(k::ffill, Cl::F, [NONE; 3], [c.to_bits(), 0])
        } else if self.node(i).ty.k == Kd::I {
            let a = self.ir(i)?;
            self.op(k::i2f(self.m), Cl::F, [a, NONE, NONE], [0; 2])
        } else {
            return self.row(i);
        };
        self.val_f[i as usize] = r;
        self.log.push(i);
        Ok(r)
    }

    /// Row with an integer value.
    fn ir(&mut self, i: Id) -> Res<Reg> {
        if self.val[i as usize] != NONE {
            return Ok(self.val[i as usize]);
        }
        if let Some(c) = self.ik(i) {
            return Ok(self.op(k::ifill, Cl::I, [NONE; 3], [c as u32 as u64, 0]));
        }
        if self.ring.is_some() {
            return self.widen(i);
        }
        self.row(i)
    }

    fn br(&mut self, i: Id) -> Res<Reg> {
        let v = self.node(i);
        if v.k == Kn::CB {
            let w = if v.imm != 0 { u64::MAX } else { 0 };
            return Ok(self.op(k::bfill, Cl::B, [NONE; 3], [w, 0]));
        }
        self.row(i)
    }

    fn row(&mut self, i: Id) -> Res<Reg> {
        let r = self.val[i as usize];
        // Everything a node uses comes before it.
        if r == NONE { Err(Fail) } else { Ok(r) }
    }

    /// Row with the value of node `i` as a slot of kind `kd`.
    fn slot(&mut self, i: Id, kd: Kd) -> Res<Reg> {
        match kd {
            Kd::B => self.br(i),
            Kd::I => self.ir(i),
            Kd::R | Kd::N => self.fr(i),
            Kd::X => Ok(self.nil(kd)),
        }
    }

    /// Row for a slot that nobody will read.
    fn nil(&mut self, kd: Kd) -> Reg {
        let c = Cl::of(kd);
        let f = match c {
            Cl::B => k::bfill,
            Cl::I => k::ifill,
            _ => k::ffill,
        };
        self.op(f, c, [NONE; 3], [0; 2])
    }

    /// The operation of a node computed inside another one: code, first and
    /// second operands, the second one possibly constant.
    fn inner(&self, u: Id) -> (u8, Id, Id) {
        let v = self.node(u);
        if v.k == Kn::FAbs {
            let (o, a, b) = self.inner(v.a);
            return (if o == k::MUL { k::ABSMUL } else { k::ABSSUB }, a, b);
        }
        let o = arith(v.k).unwrap_or(k::ADD);
        if o == k::MUL {
            for (x, y) in [(v.a, v.b), (v.b, v.a)] {
                if self.inside[y as usize] && self.node(y).k == Kn::FAbs {
                    return (k::MULABS, x, self.node(y).a);
                }
            }
        }
        if self.fk(v.a).is_some() { (swapped(o), v.b, v.a) } else { (o, v.a, v.b) }
    }

    /// Second operand: a register or a constant.
    fn fkr(&mut self, i: Id) -> Res<(Reg, u64, bool)> {
        match self.fk(i) {
            Some(c) => Ok((NONE, c.to_bits(), true)),
            None => Ok((self.fr(i)?, 0, false)),
        }
    }

    /// `a o b` with whatever is folded into it.
    fn farith(&mut self, i: Id) -> Res<Reg> {
        let v = self.node(i);
        let o = arith(v.k).unwrap_or(k::ADD);
        for (u, c, p) in [(v.a, v.b, o), (v.b, v.a, swapped(o))] {
            let n = self.node(u);
            if !self.inside[u as usize] || n.k == Kn::FAbs && !self.inside[n.a as usize] {
                continue;
            }
            let (q, a, b) = self.inner(u);
            let ra = self.fr(a)?;
            let (rb, kb, isb) = self.fkr(b)?;
            let (rc, kc, isc) = self.fkr(c)?;
            // |a * b| and a * |b| have no form with a constant on the left.
            return Ok(self.op(k::f3(self.m, q, p, isb, isc), Cl::F, [ra, rb, rc], [kb, kc]));
        }
        let (q, a, b) = self.inner(i);
        let ra = self.fr(a)?;
        let (rb, kb, isb) = self.fkr(b)?;
        Ok(self.op(k::f2(self.m, q, isb), Cl::F, [ra, rb, NONE], [kb, 0]))
    }

    fn fcompare(&mut self, i: Id, c: u8) -> Res<Reg> {
        let v = self.node(i);
        let back = match c {
            k::LT => k::GT,
            k::LE => k::GE,
            c => c,
        };
        for (u, w, c) in [(v.a, v.b, c), (v.b, v.a, back)] {
            if self.inside[u as usize] {
                let (mut q, mut a, mut b) = self.inner(u);
                if q == k::RSUB {
                    // k - b: only the plain subtraction has a kernel.
                    (q, a, b) = (k::SUB, b, a);
                }
                let ra = self.fr(a)?;
                let (rb, kb, isb) = self.fkr(b)?;
                let (rc, kc, isc) = self.fkr(w)?;
                return Ok(self.op(k::fcmp(self.m, q, c, isb, isc), Cl::B, [ra, rb, rc], [kb, kc]));
            }
        }
        let (a, b, c) = if self.fk(v.a).is_some() { (v.b, v.a, back) } else { (v.a, v.b, c) };
        let ra = self.fr(a)?;
        let (rb, kb, isb) = self.fkr(b)?;
        Ok(self.op(k::fcmp(self.m, k::FST, c, false, isb), Cl::B, [ra, NONE, rb], [0, kb]))
    }

    fn emit(&mut self, i: Id) -> Res<()> {
        if let Some(r) = &self.ring
            && (r.defer[i as usize] || self.emit16(i)?)
        {
            return Ok(());
        }
        let v = self.node(i);
        let m = self.m;
        let two = |s: &mut Self| -> Res<[Reg; 3]> { Ok([s.fr(v.a)?, s.fr(v.b)?, NONE]) };
        let r = match v.k {
            Kn::In | Kn::CI | Kn::CF | Kn::CB => return Ok(()),
            Kn::If => return self.cond(i),
            Kn::Phi => self.phi(i)?,
            Kn::FAdd | Kn::FSub | Kn::FMul => {
                let r = self.farith(i)?;
                if v.fl & F_NEGZ != 0 {
                    self.act(k::chk_negz, r, [0; 2]);
                }
                r
            }
            Kn::FDiv => {
                let (o, a, b) = if self.fk(v.a).is_some() { (k::RDIV, v.b, v.a) } else { (k::DIV, v.a, v.b) };
                let ra = self.fr(a)?;
                let (rb, kb, isb) = self.fkr(b)?;
                self.cost += 6.0;
                self.op(k::f2(m, o, isb), Cl::F, [ra, rb, NONE], [kb, 0])
            }
            Kn::FNeg | Kn::FSqrt | Kn::FFloor | Kn::FCeil | Kn::FTrunc | Kn::FRound => {
                let o = match v.k {
                    Kn::FNeg => k::NEG,
                    Kn::FSqrt => k::SQRT,
                    Kn::FFloor => k::FLOOR,
                    Kn::FCeil => k::CEIL,
                    Kn::FTrunc => k::TRUNC,
                    _ => k::ROUND,
                };
                let a = self.fr(v.a)?;
                if v.fl & F_ZERO != 0 {
                    self.act(k::chk_posz, a, [0; 2]);
                }
                self.op(k::f1(m, o), Cl::F, [a, NONE, NONE], [0; 2])
            }
            Kn::FAbs => {
                if self.inside[v.a as usize] {
                    let (o, a, b) = self.inner(i);
                    let ra = self.fr(a)?;
                    let (rb, kb, isb) = self.fkr(b)?;
                    self.op(k::f2(m, o, isb), Cl::F, [ra, rb, NONE], [kb, 0])
                } else {
                    let a = self.fr(v.a)?;
                    self.op(k::f1(m, k::ABS), Cl::F, [a, NONE, NONE], [0; 2])
                }
            }
            Kn::FSin | Kn::FCos | Kn::FLn | Kn::FLog => {
                let o = match v.k {
                    Kn::FSin => k::SIN,
                    Kn::FCos => k::COS,
                    Kn::FLn => k::LN,
                    _ => k::LOG,
                };
                let a = self.fr(v.a)?;
                self.cost += LIB_COST;
                self.op(k::lib1(m, o), Cl::F, [a, NONE, NONE], [0; 2])
            }
            Kn::FAtan | Kn::FExp => {
                let r = two(self)?;
                self.cost += LIB_COST;
                self.op(if v.k == Kn::FAtan { k::atan } else { k::exp }, Cl::F, r, [0; 2])
            }
            Kn::I2F => self.fr(v.a)?,
            Kn::F2I => {
                let a = self.fr(v.a)?;
                let chk = v.fl & F_NEG != 0;
                self.checks |= chk;
                self.op(k::f2i(m, chk), Cl::I, [a, NONE, NONE], [0; 2])
            }
            Kn::FDivI => {
                let r = two(self)?;
                self.checks = true;
                self.cost += 6.0;
                self.op(k::fdivi, Cl::I, r, [(v.fl & F_AMB) as u64, 0])
            }
            Kn::FRemI => match self.fk(v.b) {
                Some(y) if k::rem_k_ok(y) => {
                    let a = self.fr(v.a)?;
                    self.cost += 10.0;
                    self.op(k::fremk(m), Cl::I, [a, NONE, NONE], [y.to_bits(), 0])
                }
                _ => {
                    let r = two(self)?;
                    self.checks = true;
                    self.cost += 20.0;
                    self.op(k::fremi, Cl::I, r, [0; 2])
                }
            },
            Kn::IAdd | Kn::ISub | Kn::IMul | Kn::IAnd | Kn::IOr | Kn::IXor => {
                let o = match v.k {
                    Kn::IAdd => k::IADD,
                    Kn::ISub => k::ISUB,
                    Kn::IMul => k::IMUL,
                    Kn::IAnd => k::IAND,
                    Kn::IOr => k::IOR,
                    _ => k::IXOR,
                };
                let chk = v.fl & F_CHK != 0;
                self.checks |= chk;
                let a = self.ir(v.a)?;
                if let Some(c) = self.ik(v.b) {
                    self.op(k::i2(m, o, true, chk), Cl::I, [a, NONE, NONE], [c as u32 as u64, 0])
                } else {
                    let b = self.ir(v.b)?;
                    self.op(k::i2(m, o, false, chk), Cl::I, [a, b, NONE], [0; 2])
                }
            }
            Kn::IAbs => {
                self.checks |= v.fl & F_CHK != 0;
                let a = self.ir(v.a)?;
                self.op(k::iabs(m), Cl::I, [a, NONE, NONE], [0; 2])
            }
            Kn::IShl | Kn::IShr => {
                let a = self.ir(v.a)?;
                self.op(if v.k == Kn::IShl { k::ishl(m) } else { k::ishr(m) }, Cl::I, [a, NONE, NONE], [v.imm, 0])
            }
            Kn::IDiv | Kn::IRem => match self.ik(v.b) {
                Some(c) if c != 0 => {
                    let a = self.ir(v.a)?;
                    let rem = v.k == Kn::IRem;
                    if c.unsigned_abs() == 1 {
                        // x / -1 wraps; the rest never gets here.
                        let z = self.op(k::ifill, Cl::I, [NONE; 3], [0; 2]);
                        if rem {
                            z
                        } else if c == 1 {
                            a
                        } else {
                            self.op(k::i2(m, k::ISUB, false, false), Cl::I, [z, a, NONE], [0; 2])
                        }
                    } else {
                        let pos = self.node(v.a).ty.lo >= 0.0;
                        self.cost += 3.0;
                        let q = self.op(k::idivk(m, rem, pos), Cl::I, [a, NONE, NONE], k::magic(c.unsigned_abs()));
                        if !rem && c < 0 {
                            let z = self.op(k::ifill, Cl::I, [NONE; 3], [0; 2]);
                            self.op(k::i2(m, k::ISUB, false, false), Cl::I, [z, q, NONE], [0; 2])
                        } else {
                            q
                        }
                    }
                }
                _ => {
                    let (a, b) = (self.ir(v.a)?, self.ir(v.b)?);
                    self.checks = true;
                    self.cost += 10.0;
                    self.op(if v.k == Kn::IDiv { k::idiv } else { k::irem }, Cl::I, [a, b, NONE], [0; 2])
                }
            },
            Kn::IShift => {
                let (a, b) = (self.ir(v.a)?, self.ir(v.b)?);
                self.cost += 5.0;
                self.op(k::ishift, Cl::I, [a, b, NONE], [0; 2])
            }
            Kn::FLt | Kn::FLe | Kn::FEq => {
                let c = match v.k {
                    Kn::FLt => k::LT,
                    Kn::FLe => k::LE,
                    _ => k::EQ,
                };
                match self.guess.iter().position(|g| g.0 == i) {
                    Some(g) => {
                        let set = std::mem::take(&mut self.guess[g].1);
                        let r = self.guess(i, c, &set)?;
                        // The other versions of the code need it again.
                        self.guess[g].1 = set;
                        r
                    }
                    None => self.fcompare(i, c)?,
                }
            }
            Kn::ILt | Kn::ILe | Kn::IEq => {
                let (c, back) = match v.k {
                    Kn::ILt => (k::LT, k::GT),
                    Kn::ILe => (k::LE, k::GE),
                    _ => (k::EQ, k::EQ),
                };
                if let Some(x) = self.ik(v.b) {
                    let a = self.ir(v.a)?;
                    self.op(k::icmp(m, c, true), Cl::B, [a, NONE, NONE], [x as u32 as u64, 0])
                } else if let Some(x) = self.ik(v.a) {
                    let b = self.ir(v.b)?;
                    self.op(k::icmp(m, back, true), Cl::B, [b, NONE, NONE], [x as u32 as u64, 0])
                } else {
                    let (a, b) = (self.ir(v.a)?, self.ir(v.b)?);
                    self.op(k::icmp(m, c, false), Cl::B, [a, b, NONE], [0; 2])
                }
            }
            Kn::BAnd | Kn::BOr | Kn::BXor => {
                let o = if v.k == Kn::BAnd { k::BAND } else if v.k == Kn::BOr { k::BOR } else { k::BXOR };
                let (a, b) = (self.br(v.a)?, self.br(v.b)?);
                self.op(k::b3(o), Cl::B, [a, b, NONE], [0; 2])
            }
            Kn::BNot => {
                let a = self.br(v.a)?;
                self.op(k::b3(k::BNOT), Cl::B, [a, NONE, NONE], [0; 2])
            }
        };
        self.val[i as usize] = r;
        Ok(())
    }

    fn block(&mut self, b: u32, act: Reg) -> Res<()> {
        let r = self.g.blocks[b as usize];
        let (old, mark) = (self.act, self.log.len());
        self.act = act;
        for i in r.start..r.end {
            // Deeper blocks are emitted by their conditional.
            if self.blk[i as usize] == b && !self.inside[i as usize] && !self.late[i as usize] {
                self.emit(i)?;
            }
        }
        if r.bad {
            self.act(k::deopt, NONE, [0; 2]);
        }
        self.act = old;
        self.forget(mark);
        Ok(())
    }

    /// Forgets the rows made since `mark`: the code that computes them may
    /// be skipped.
    fn forget(&mut self, mark: usize) {
        for i in self.log.drain(mark..) {
            self.val_f[i as usize] = NONE;
            self.val_h[i as usize] = NONE;
        }
    }

    /// A conditional in the middle of a block.
    fn cond(&mut self, i: Id) -> Res<()> {
        let v = self.node(i);
        let c = self.br(v.a)?;
        self.val[i as usize] = c;
        let outer = self.act;
        for (b, neg) in [(v.b, false), (v.c, true)] {
            let r = self.g.blocks[b as usize];
            if r.start == r.end && !r.bad {
                continue;
            }
            let on = match (outer == VONES, neg) {
                (true, false) => c,
                (true, true) => self.op(k::b3(k::BNOT), Cl::B, [c, NONE, NONE], [0; 2]),
                (false, false) => self.op(k::b3(k::BAND), Cl::B, [outer, c, NONE], [0; 2]),
                (false, true) => self.op(k::b3(k::BANDN), Cl::B, [outer, c, NONE], [0; 2]),
            };
            let at = self.ops.len();
            self.ops.push(VOp { f: k::skip_none, k: [0; 2], d: NONE, r: [NONE, NONE, NONE, on] });
            self.ctl = true;
            self.block(b, on)?;
            self.ops[at].k[0] = (self.ops.len() - at - 1) as u64;
        }
        Ok(())
    }

    fn phi(&mut self, i: Id) -> Res<Reg> {
        let v = self.node(i);
        let c = self.row(v.c)?;
        Ok(match v.ty.k {
            Kd::B => {
                let (a, b) = (self.br(v.a)?, self.br(v.b)?);
                self.op(k::b3(k::BSEL), Cl::B, [a, b, c], [0; 2])
            }
            Kd::I => {
                let (ka, kb) = (self.ik(v.a), self.ik(v.b));
                let a = if ka.is_some() { NONE } else { self.ir(v.a)? };
                let b = if kb.is_some() { NONE } else { self.ir(v.b)? };
                let f = |c: Option<i32>| c.unwrap_or(0) as u32 as u64;
                self.op(k::isel(self.m, ka.is_some(), kb.is_some()), Cl::I, [a, b, c], [f(ka), f(kb)])
            }
            Kd::R | Kd::N => {
                let (a, ka, isa) = self.fkr(v.a)?;
                let (b, kb, isb) = self.fkr(v.b)?;
                self.op(k::fsel(self.m, isa, isb), Cl::F, [a, b, c], [ka, kb])
            }
            Kd::X => self.nil(Kd::X),
        })
    }

    fn outs(&mut self, pick: impl Fn(&Node) -> Option<Id>) -> Res<Vec<Reg>> {
        let mut v = Vec::with_capacity(self.g.outs.len());
        for &o in &self.g.outs {
            let n = self.node(o);
            let r = self.slot(pick(n).unwrap_or(o), n.ty.k)?;
            // Two slots cannot share a register.
            let r = if v.contains(&r) {
                let c = self.cl[r as usize];
                self.op(k::copy, c, [r, NONE, NONE], [c.bits() as u64, 0])
            } else {
                r
            };
            v.push(r);
        }
        Ok(v)
    }
}

/// Physical registers.
#[derive(Clone)]
struct Alloc {
    loc: Vec<u16>,
    free: Vec<u16>,
    regs: usize,
}

impl Alloc {
    fn take(&mut self, v: Reg) -> Res<u16> {
        let p = match self.free.pop() {
            Some(p) => p,
            None => {
                if self.regs >= MAX_REGS {
                    return Err(Fail);
                }
                self.regs += 1;
                self.regs as u16 - 1
            }
        };
        self.loc[v as usize] = p;
        Ok(p)
    }

    fn release(&mut self, v: Reg) {
        let p = std::mem::replace(&mut self.loc[v as usize], u16::MAX);
        if p != u16::MAX && p != ONES {
            self.free.push(p);
        }
    }

    /// Assigns registers to `ops`. `keep[v]` marks values that outlive them.
    fn run(&mut self, ops: &[VOp], cl: &[Cl], keep: &[bool]) -> Res<Vec<Op>> {
        self.loc.resize(cl.len(), u16::MAX);
        let mut last = vec![u32::MAX; cl.len()];
        for (i, o) in ops.iter().enumerate() {
            for r in o.r {
                if r != NONE {
                    last[r as usize] = i as u32;
                }
            }
        }
        let mut out = Vec::with_capacity(ops.len());
        for (i, o) in ops.iter().enumerate() {
            let at = |s: &Alloc, r: Reg| if r == NONE { ONES } else { s.loc[r as usize] };
            let r = o.r.map(|r| at(self, r));
            let dies = |r: Reg| r != NONE && r != VONES && last[r as usize] == i as u32 && !keep[r as usize];
            let mut d = ONES;
            if o.d != NONE {
                // An operand can be overwritten when its lanes are at least
                // as wide as those of the result.
                for r in o.r {
                    if dies(r) && cl[r as usize].bits() >= cl[o.d as usize].bits() {
                        self.release(r);
                    }
                }
                d = self.take(o.d)?;
            }
            for r in o.r {
                if dies(r) {
                    self.release(r);
                }
            }
            if o.d != NONE && last[o.d as usize] == u32::MAX && !keep[o.d as usize] {
                self.release(o.d);
            }
            out.push(Op { f: o.f, k: o.k, d, a: r[0], b: r[1], c: r[2], m: r[3] });
        }
        Ok(out)
    }

    /// The swaps that move `outs` to the slots.
    fn settle(&mut self, outs: &[Reg]) -> Res<Vec<(u16, u16)>> {
        let n = self.regs.max(outs.len() + SLOT0 as usize);
        if n > MAX_REGS {
            return Err(Fail);
        }
        self.regs = n;
        let mut at: Vec<u16> = (0..n as u16).collect();
        let mut pos = at.clone();
        let mut swaps = Vec::new();
        for (s, &o) in outs.iter().enumerate() {
            let (s, p) = (s + SLOT0 as usize, self.loc[o as usize] as usize);
            let j = pos[p] as usize;
            if j != s {
                swaps.push((s as u16, j as u16));
                at.swap(s, j);
                pos[at[s] as usize] = s as u16;
                pos[at[j] as usize] = j as u16;
            }
        }
        Ok(swaps)
    }
}

/// The conditional that can have three versions: the only one of the root
/// block, with nothing after it.
fn last_if(l: &Lower) -> Option<Id> {
    let g = l.g;
    let mut it = (0..g.n.len() as Id).filter(|&i| g.n[i as usize].k == Kn::If && l.blk[i as usize] == 0);
    let one = it.next()?;
    if it.next().is_some() {
        return None;
    }
    let after = |i: Id| i != NONE && g.n[i as usize].k == Kn::Phi && l.blk[i as usize] == 0;
    let used = (0..g.n.len()).any(|i| l.blk[i] == 0 && g.n[i].k != Kn::If && refs(&g.n[i]).into_iter().any(after));
    (!used).then_some(one)
}

/// Compiles a canonical graph. `None` when it needs too many registers.
pub fn lower(g: &Graph, m: Machine) -> Option<Variant> {
    if let Some(r) = Ring::plan(g) {
        let mut l = Lower::new(g, m);
        l.ring = Some(r);
        if let Ok(v) = finish(l) {
            return Some(v);
        }
    }
    finish(Lower::new(g, m)).ok()
}

fn finish(mut l: Lower) -> Res<Variant> {
    let g = l.g;
    let d = g.depth_in;
    let kin: Box<[Kd]> = g.n[..d].iter().map(|v| v.ty.k).collect();
    let kout: Box<[Kd]> = g.outs.iter().map(|&o| g.n[o as usize].ty.k).collect();
    let mut al = Alloc { loc: Vec::new(), free: Vec::new(), regs: d + SLOT0 as usize };
    al.loc.extend(0..al.regs as u16);
    let pack = |ops: Vec<Op>, perm: Vec<(u16, u16)>, ctl| Code { ops: ops.into(), perm: perm.into(), ctl };
    let Some(cond) = last_if(&l) else {
        l.block(0, VONES)?;
        let outs = l.outs(|_| None)?;
        let mut keep = vec![false; l.cl.len()];
        for &o in &outs {
            keep[o as usize] = true;
        }
        let ops = al.run(&l.ops, &l.cl, &keep)?;
        let perm = al.settle(&outs)?;
        let narrow = l.ring.is_some();
        return Ok(Variant {
            kin,
            kout,
            pre: pack(ops, perm, l.ctl),
            guard: None,
            checks: l.checks,
            regs: al.regs,
            cost: l.cost,
            narrow,
            acc: accumulators(g),
            fixed: unchanged(g),
        });
    };
    for i in g.blocks[0].start..g.blocks[0].end {
        if l.blk[i as usize] == 0 && !l.inside[i as usize] && !l.late[i as usize] && !matches!(g.n[i as usize].k, Kn::If | Kn::Phi) {
            l.emit(i)?;
        }
    }
    let v = *l.node(cond);
    let c = l.br(v.a)?;
    l.val[cond as usize] = c;
    // Which arm leaves the stack as it was.
    let idle = |b: Id, yes: bool| {
        let r = g.blocks[b as usize];
        let same = |(s, &o): (usize, &Id)| {
            let n = &g.n[o as usize];
            o == s as Id || n.k == Kn::Phi && n.c == cond && (if yes { n.a } else { n.b }) == s as Id
        };
        r.start == r.end && !r.bad && kin == kout && g.outs.iter().enumerate().all(same)
    };
    // The executor wants the idle arm, if any, to be the second.
    let flip = idle(v.b, true) && !idle(v.c, false);
    let on = if flip { l.op(k::b3(k::BNOT), Cl::B, [c, NONE, NONE], [0; 2]) } else { c };
    let ctl0 = std::mem::replace(&mut l.ctl, false);
    let pre = std::mem::take(&mut l.ops);
    let (mark, cost0) = (l.log.len(), l.cost);
    // The three versions, on virtual registers.
    let mut ver = Vec::new();
    let mut cost = 0.0f64;
    for w in 0..3 {
        l.cost = 0.0;
        l.ctl = false;
        let outs = match w {
            0 | 1 => {
                let yes = (w == 0) != flip;
                let b = if yes { v.b } else { v.c };
                l.block(b, VONES)?;
                if g.blocks[b as usize].bad {
                    // The stack in the graph is that of the other arm.
                    kout.iter().map(|&t| l.nil(t)).collect()
                } else {
                    l.outs(|n| (n.k == Kn::Phi).then_some(if yes { n.a } else { n.b }))?
                }
            }
            _ => {
                l.cond(cond)?;
                for i in g.blocks[0].start..g.blocks[0].end {
                    if l.blk[i as usize] == 0 && g.n[i as usize].k == Kn::Phi {
                        l.emit(i)?;
                    }
                }
                l.outs(|_| None)?
            }
        };
        if w < 2 {
            cost = cost.max(l.cost);
        }
        l.forget(mark);
        ver.push((std::mem::take(&mut l.ops), outs, l.ctl));
    }
    let n = l.cl.len();
    // What each version reads of what the common part leaves.
    let reads: Vec<Vec<bool>> = ver
        .iter()
        .map(|(ops, outs, _)| {
            let mut r = vec![false; n];
            for x in ops.iter().flat_map(|o| o.r).chain(outs.iter().copied()) {
                if x != NONE {
                    r[x as usize] = true;
                }
            }
            r
        })
        .collect();
    let mut keep = vec![false; n];
    for r in &reads {
        for (k, x) in keep.iter_mut().zip(r) {
            *k |= *x;
        }
    }
    keep[on as usize] = true;
    keep[..d + VSLOT0 as usize].fill(true);
    let pre_ops = al.run(&pre, &l.cl, &keep)?;
    let mut made: Vec<bool> = vec![false; n];
    made[..d + VSLOT0 as usize].fill(true);
    for o in &pre {
        if o.d != NONE {
            made[o.d as usize] = true;
        }
    }
    let reg = al.loc[on as usize];
    let mut codes = Vec::new();
    let mut regs = al.regs;
    for (w, (ops, outs, ctl)) in ver.into_iter().enumerate() {
        let mut a = al.clone();
        for x in VSLOT0 as usize..n {
            if made[x] && keep[x] && !reads[w][x] {
                a.release(x as Reg);
            }
        }
        let mut keep = vec![false; n];
        for &o in &outs {
            keep[o as usize] = true;
        }
        let ops = a.run(&ops, &l.cl, &keep)?;
        let perm = a.settle(&outs)?;
        regs = regs.max(a.regs);
        codes.push(pack(ops, perm, ctl));
    }
    let mix = codes.pop().ok_or(Fail)?;
    let no = codes.pop().ok_or(Fail)?;
    let yes = codes.pop().ok_or(Fail)?;
    let keeps = no.ops.is_empty() && no.perm.is_empty() && kin == kout;
    let arms = [g.blocks[v.b as usize], g.blocks[v.c as usize]];
    let common = |i: Id| arms.iter().all(|r| i < r.start || i >= r.end);
    let pure = (d as Id..g.n.len() as Id).all(|i| g.n[i as usize].fl == 0 || !common(i));
    Ok(Variant {
        kin,
        kout,
        pre: pack(pre_ops, Vec::new(), ctl0),
        guard: Some(Guard { reg, yes, no, mix, keeps, test: (v.a, flip), pure, class: 0 }),
        checks: l.checks,
        regs,
        cost: cost0 + cost,
        narrow: false,
        acc: accumulators(g),
        fixed: unchanged(g),
    })
}

// ---- 16-bit lanes ----

/// How much of an integer its users need.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Need {
    Nothing,
    /// The value modulo 2^k, `k <= 16`.
    Low(u8),
    /// The value modulo an odd number.
    Mod(u32),
    All,
}

impl Need {
    fn join(self, o: Need) -> Need {
        match (self, o) {
            (Need::Nothing, x) | (x, Need::Nothing) => x,
            (Need::Low(a), Need::Low(b)) => Need::Low(a.max(b)),
            (a, b) if a == b => a,
            _ => Need::All,
        }
    }
}

/// Where a node is computed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dom {
    /// 32-bit lanes, or not an integer.
    Wide,
    /// 16-bit lanes, modulo 2^16.
    Low,
    /// 16-bit lanes, as a residue: some number congruent to the value times
    /// 2^16, of known bounds.
    Res(u32),
}

/// Straight integer code in 16-bit lanes. Integer sums and products only
/// carry upwards, so when the users of a value keep its low bits the rest is
/// never computed; and when they keep its remainder by an odd number the
/// value is represented by any member of its residue class, multiplied by
/// Montgomery's method. Both rest on `ir` having proved that the 32-bit
/// operations involved do not overflow and that the dividends are not
/// negative.
struct Ring {
    need: Vec<Need>,
    dom: Vec<Dom>,
    /// Bounds of the residues, by node.
    lim: Vec<(i32, i32)>,
    /// Left for its only user, which can often do it in the same kernel.
    defer: Vec<bool>,
}

/// Constants of a modulus.
#[derive(Clone, Copy)]
struct Modulus {
    p: i64,
    pinv: i16,
    /// Factor of the approximate reduction.
    v: i16,
}

/// Largest modulus for 16-bit residues: sums of a few must fit.
const MAX_MOD: u32 = 14000;
/// Residues beyond this are reduced.
const RES_LIMIT: i32 = 12000;

impl Modulus {
    fn new(p: u32) -> Modulus {
        // Newton's iteration for the inverse modulo 2^16.
        let q = p as u16;
        let mut x = q;
        for _ in 0..4 {
            x = x.wrapping_mul(2u16.wrapping_sub(q.wrapping_mul(x)));
        }
        Modulus { p: p as i64, pinv: x as i16, v: ((32768 + p / 2) / p) as i16 }
    }

    /// The member of the class of `c` closest to zero.
    fn mid(&self, c: i64) -> i64 {
        let r = c.rem_euclid(self.p);
        if r > self.p / 2 { r - self.p } else { r }
    }

    /// The same for `c * 2^16`.
    fn enter(&self, c: i64) -> i64 {
        self.mid(self.mid(c) * 65536)
    }

    /// Kernel constants for a factor and an addend.
    fn pack(&self, f: i64, add: i64) -> [u64; 2] {
        let f = f as i16;
        k::pack_h([self.p as i16, self.pinv, f, f.wrapping_mul(self.pinv), self.v, add as i16, 0, 0])
    }

    /// Bounds of a Montgomery product.
    fn mont(&self, a: (i32, i32), b: (i32, i32), square: bool) -> (i64, i64) {
        let q = [a.0 as i64 * b.0 as i64, a.0 as i64 * b.1 as i64, a.1 as i64 * b.0 as i64, a.1 as i64 * b.1 as i64];
        let lo = if square { 0 } else { q.into_iter().min().unwrap_or(0) };
        let hi = q.into_iter().max().unwrap_or(0);
        ((lo - 32767 * self.p).div_euclid(65536), (hi + 32768 * self.p).div_euclid(65536) + 1)
    }

    /// Bounds after the approximate reduction of something in `lo..=hi`.
    fn reduced(&self, lo: i64, hi: i64) -> (i64, i64) {
        let m = lo.abs().max(hi.abs()) as f64;
        let e = (1.0 - self.p as f64 * self.v as f64 / 32768.0).abs();
        let r = (self.p as f64 / 2.0 + m * e) as i64 + 2;
        (-r, r)
    }
}

fn fits16(t: &Ty) -> bool {
    t.lo >= 0.0 && t.hi <= 65535.0 || t.lo >= -32768.0 && t.hi <= 32767.0
}

impl Ring {
    fn plan(g: &Graph) -> Option<Ring> {
        if g.blocks.len() != 1 {
            return None;
        }
        let n = g.n.len();
        let mut need = vec![Need::Nothing; n];
        for &o in &g.outs {
            need[o as usize] = Need::All;
        }
        let ik = |i: Id| (i != NONE && g.n[i as usize].k == Kn::CI).then(|| g.n[i as usize].imm as u32 as i32);
        let modulus = |v: &Node| {
            let p = ik(v.b)?;
            (v.k == Kn::IRem && v.fl == 0 && p >= 3 && p as u32 <= MAX_MOD && p & 1 == 1 && g.n[v.a as usize].ty.lo >= 0.0).then_some(p as u32)
        };
        let mut dom = vec![Dom::Wide; n];
        let mut gain = 0;
        for i in (g.depth_in..n).rev() {
            let v = &g.n[i];
            let me = need[i];
            let small = v.ty.k == Kd::I && fits16(&v.ty);
            // What is needed of the operands if computed modulo 2^16.
            let low = match me {
                Need::Low(b) => Some(b),
                _ if small => Some(16),
                _ => None,
            };
            let mut ask = [Need::All; 2];
            match v.k {
                Kn::IAdd | Kn::ISub | Kn::IMul if v.fl == 0 => {
                    if let Need::Mod(p) = me {
                        dom[i] = Dom::Res(p);
                        ask = [Need::Mod(p); 2];
                        gain += 1;
                    } else if let Some(b) = low {
                        dom[i] = Dom::Low;
                        ask = [Need::Low(b); 2];
                        gain += 1;
                    }
                }
                Kn::IXor | Kn::IOr | Kn::IAnd => {
                    let m = if v.k == Kn::IAnd { ik(v.b).filter(|m| (0..=65535).contains(m)) } else { None };
                    if let Some(m) = m {
                        let b = (32 - m.leading_zeros()) as u8;
                        dom[i] = Dom::Low;
                        ask = [Need::Low(low.map_or(b, |l| l.min(b))); 2];
                        gain += 1;
                    } else if let Some(b) = low {
                        dom[i] = Dom::Low;
                        ask = [Need::Low(b); 2];
                        gain += 1;
                    }
                }
                Kn::IRem => {
                    if let Some(p) = modulus(v) {
                        dom[i] = if me == Need::Mod(p) { Dom::Res(p) } else { Dom::Low };
                        ask = [Need::Mod(p), Need::Nothing];
                        gain += 3;
                    }
                }
                _ => {}
            }
            for (r, a) in refs(v).into_iter().zip(ask) {
                if r != NONE {
                    need[r as usize] = need[r as usize].join(a);
                }
            }
        }
        // Entering and leaving costs a few operations per slot.
        if gain < 24 {
            return None;
        }
        let mut uses = vec![0u32; n];
        for r in g.n.iter().flat_map(refs).chain(g.outs.iter().copied()).filter(|&r| r != NONE) {
            uses[r as usize] += 1;
        }
        let (mut defer, mut depth) = (vec![false; n], vec![0u8; n]);
        for i in g.depth_in..n {
            if dom[i] == Dom::Wide {
                continue;
            }
            for u in refs(&g.n[i]).into_iter().filter(|&u| u != NONE).map(|u| u as usize) {
                // The remainder leaves the ring by itself, and code for long
                // chains must not recurse without bound.
                if uses[u] == 1 && dom[u] == dom[i] && depth[u] < 6 && !(dom[u] == Dom::Low && g.n[u].k == Kn::IRem) {
                    defer[u] = true;
                    depth[i] = depth[i].max(depth[u] + 1);
                }
            }
        }
        Some(Ring { need, dom, lim: vec![(0, 0); n], defer })
    }
}

impl Lower<'_> {
    fn ring(&self) -> Res<&Ring> {
        self.ring.as_ref().ok_or(Fail)
    }

    fn dom(&self, i: Id) -> Dom {
        self.ring.as_ref().map_or(Dom::Wide, |r| r.dom[i as usize])
    }

    /// 32-bit row of a node that lives in 16-bit lanes.
    fn widen(&mut self, i: Id) -> Res<Reg> {
        let t = self.node(i).ty;
        if self.dom(i) != Dom::Low || !fits16(&t) {
            return Err(Fail);
        }
        let h = self.low(i)?;
        let r = self.op(k::h2i(self.m, t.lo < 0.0), Cl::I, [h, NONE, NONE], [0; 2]);
        self.val[i as usize] = r;
        Ok(r)
    }

    /// Row with the low bits of a node, computed now if it was deferred.
    fn low(&mut self, i: Id) -> Res<Reg> {
        if self.val_h[i as usize] != NONE {
            return Ok(self.val_h[i as usize]);
        }
        match self.dom(i) {
            Dom::Wide => {}
            Dom::Low => {
                self.emit16(i)?;
                return Ok(self.val_h[i as usize]);
            }
            Dom::Res(_) => return Err(Fail),
        }
        let a = self.ir(i)?;
        let r = self.op(k::i2h(self.m), Cl::H, [a, NONE, NONE], [0; 2]);
        self.val_h[i as usize] = r;
        Ok(r)
    }

    /// Row with a residue of a node modulo `p`.
    fn residue(&mut self, i: Id, q: &Modulus) -> Res<(Reg, (i32, i32))> {
        if let Some(c) = self.ik(i) {
            let c = q.enter(c as i64);
            let r = self.op(k::ifill, Cl::I, [NONE; 3], [c as u32 as u64, 0]);
            return Ok((self.op(k::i2h(self.m), Cl::H, [r, NONE, NONE], [0; 2]), (c as i32, c as i32)));
        }
        if self.dom(i) == Dom::Res(q.p as u32) {
            if self.val_h[i as usize] == NONE {
                self.emit16(i)?;
            }
            return Ok((self.val_h[i as usize], self.ring()?.lim[i as usize]));
        }
        if let Dom::Res(_) = self.dom(i) {
            return Err(Fail);
        }
        // Not cached: `need` makes other uses of the node rare.
        let t = self.node(i).ty;
        let (h, lim) = if t.lo >= -32768.0 && t.hi <= 32767.0 {
            (self.low(i)?, (t.lo as i32, t.hi as i32))
        } else {
            let a = self.ir(i)?;
            let w = self.op(k::idivk(self.m, true, false), Cl::I, [a, NONE, NONE], k::magic(q.p as u32));
            (self.op(k::i2h(self.m), Cl::H, [w, NONE, NONE], [0; 2]), (1 - q.p as i32, q.p as i32 - 1))
        };
        let f = q.enter(65536);
        let b = q.mont(lim, (f as i32, f as i32), false);
        let r = self.op(k::hmod(self.m, k::M_MULK, k::X_NONE, false), Cl::H, [h, NONE, NONE], q.pack(f, 0));
        Ok((r, (b.0 as i32, b.1 as i32)))
    }

    /// `u` can be computed inside its only user, in the same domain.
    fn joins(&self, u: Id, d: Dom) -> bool {
        self.dom(u) == d && self.ring.as_ref().is_some_and(|r| r.defer[u as usize])
    }

    /// Computes a node in 16-bit lanes; false when it is not one of those.
    fn emit16(&mut self, i: Id) -> Res<bool> {
        let v = self.node(i);
        match self.dom(i) {
            Dom::Wide => Ok(false),
            Dom::Res(p) => {
                let q = Modulus::new(p);
                let (r, lim) = if v.k == Kn::IRem { self.residue(v.a, &q)? } else { self.residue_sum(i, &q)? };
                self.val_h[i as usize] = r;
                self.ring.as_mut().ok_or(Fail)?.lim[i as usize] = lim;
                Ok(true)
            }
            Dom::Low => {
                let r = if v.k == Kn::IRem {
                    let q = Modulus::new(self.ik(v.b).ok_or(Fail)? as u32);
                    let (a, _) = self.residue(v.a, &q)?;
                    self.op(k::hout(self.m), Cl::H, [a, NONE, NONE], q.pack(1, 0))
                } else {
                    self.low_expr(i)?
                };
                self.val_h[i as usize] = r;
                Ok(true)
            }
        }
    }

    /// Sums, products and bit operations modulo 2^16.
    fn low_expr(&mut self, i: Id) -> Res<Reg> {
        let v = self.node(i);
        let (mut top, mut mask) = (i, None);
        if v.k == Kn::IAnd
            && let Some(m) = self.ik(v.b)
        {
            if let Need::Low(b) = self.ring()?.need[i as usize]
                && m as u32 & ((1 << b) - 1) == (1 << b) - 1
            {
                // The users drop the same bits.
                return self.low(v.a);
            }
            mask = Some(m as i16);
            top = v.a;
            if !self.joins(top, Dom::Low) || self.node(top).k == Kn::IRem {
                let a = self.low(top)?;
                return Ok(self.op(k::hlow(self.m, k::M_FST, k::X_NONE, true), Cl::H, [a, NONE, NONE], k::pack_h([0, 0, m as i16, 0, 0, 0, 0, 0])));
            }
        }
        self.low_sum(top, mask)
    }

    fn low_sum(&mut self, i: Id, mask: Option<i16>) -> Res<Reg> {
        let v = self.node(i);
        // Which operand becomes the product plus constant.
        let base = |s: &Self, u: Id| {
            let n = s.node(u);
            s.joins(u, Dom::Low) && (n.k == Kn::IMul || n.k == Kn::IAdd && s.ik(n.b).is_some())
        };
        let (b, x, o) = match v.k {
            Kn::IMul => (i, NONE, k::X_NONE),
            Kn::IAdd | Kn::IXor | Kn::IOr | Kn::IAnd | Kn::ISub => {
                if v.k == Kn::IAdd && self.ik(v.b).is_some() {
                    (i, NONE, k::X_NONE)
                } else {
                    let (o, back) = match v.k {
                        Kn::IAdd => (k::X_ADD, k::X_ADD),
                        Kn::IXor => (k::X_XOR, k::X_XOR),
                        Kn::IOr => (k::X_OR, k::X_OR),
                        Kn::IAnd => (k::X_AND, k::X_AND),
                        _ => (k::X_SUB, k::X_RSUB),
                    };
                    if !base(self, v.a) && base(self, v.b) || self.ik(v.a).is_some() { (v.b, v.a, back) } else { (v.a, v.b, o) }
                }
            }
            _ => return Err(Fail),
        };
        let rx = if x == NONE { NONE } else { self.low(x)? };
        let own = b == i;
        let (mut at, mut add) = (b, 0i16);
        if own || base(self, b) {
            let n = self.node(at);
            if n.k == Kn::IAdd {
                add = self.ik(n.b).ok_or(Fail)? as i16;
                at = n.a;
            }
            let n = self.node(at);
            if n.k == Kn::IMul && (at == i || self.joins(at, Dom::Low)) {
                let ra = self.low(n.a)?;
                if let Some(c) = self.ik(n.b) {
                    let kk = k::pack_h([c as i16, add, mask.unwrap_or(0), 0, 0, 0, 0, 0]);
                    return Ok(self.op(k::hlow(self.m, k::M_MULK, o, mask.is_some()), Cl::H, [ra, NONE, rx], kk));
                }
                let rb = self.low(n.b)?;
                let kk = k::pack_h([0, add, mask.unwrap_or(0), 0, 0, 0, 0, 0]);
                return Ok(self.op(k::hlow(self.m, k::M_MUL, o, mask.is_some()), Cl::H, [ra, rb, rx], kk));
            }
        }
        let ra = self.low(at)?;
        let kk = k::pack_h([0, add, mask.unwrap_or(0), 0, 0, 0, 0, 0]);
        Ok(self.op(k::hlow(self.m, k::M_FST, o, mask.is_some()), Cl::H, [ra, NONE, rx], kk))
    }

    /// `a * b + c + x` and its parts, modulo `q`.
    fn residue_sum(&mut self, i: Id, q: &Modulus) -> Res<(Reg, (i32, i32))> {
        // Flatten the sum: at most one product and one other term go into a
        // kernel, together with every constant.
        let d = Dom::Res(q.p as u32);
        let (mut c, mut terms, mut stack) = (0i64, Vec::new(), vec![(i, false)]);
        while let Some((u, neg)) = stack.pop() {
            let n = self.node(u);
            if let Some(x) = self.ik(u) {
                c += if neg { -(x as i64) } else { x as i64 };
            } else if matches!(n.k, Kn::IAdd | Kn::ISub) && (u == i || self.joins(u, d)) {
                stack.push((n.a, neg));
                stack.push((n.b, neg ^ (n.k == Kn::ISub)));
            } else {
                terms.push((u, neg));
            }
        }
        let c = q.enter(c.rem_euclid(q.p));
        let is_mul = |s: &Self, u: Id| s.node(u).k == Kn::IMul && (u == i || s.joins(u, d));
        // The product first; a constant factor can absorb the sign.
        terms.sort_by_key(|&(u, neg)| if is_mul(self, u) { neg as u8 } else { 2 + neg as u8 });
        let mut acc: Option<(Reg, (i32, i32))> = None;
        let mut at = 0;
        let mut left = c;
        while at < terms.len() || acc.is_none() {
            let Some(&(u, neg)) = terms.get(at) else { return Err(Fail) };
            at += 1;
            let (mul, r, lim, f, minus);
            if is_mul(self, u) {
                let n = self.node(u);
                let (ra, la) = self.residue(n.a, q)?;
                if let Some(x) = self.ik(n.b) {
                    f = q.enter(if neg { -(x as i64) } else { x as i64 });
                    (mul, r, minus) = (k::M_MULK, [ra, NONE], false);
                    lim = q.mont(la, (f as i32, f as i32), false);
                } else {
                    let (rb, lb) = if n.b == n.a { (ra, la) } else { self.residue(n.b, q)? };
                    f = 0;
                    (mul, r, minus) = (k::M_MUL, [ra, rb], neg);
                    lim = q.mont(la, lb, n.a == n.b);
                }
            } else {
                let (ra, la) = self.residue(u, q)?;
                if neg && terms.len() == 1 {
                    f = q.enter(-1);
                    (mul, r, minus) = (k::M_MULK, [ra, NONE], false);
                    lim = q.mont(la, (f as i32, f as i32), false);
                } else {
                    f = 0;
                    (mul, r, minus) = (k::M_FST, [ra, NONE], neg);
                    lim = (la.0 as i64, la.1 as i64);
                }
            }
            // The other operand: the sum so far, or the next plain term.
            let (x, lx, xneg) = match acc.take() {
                Some((r, l)) => (r, l, false),
                None => match terms.get(at) {
                    Some(&(w, wneg)) if !is_mul(self, w) && !(minus && wneg) => {
                        at += 1;
                        let (r, l) = self.residue(w, q)?;
                        (r, l, wneg)
                    }
                    _ => (NONE, (0, 0), false),
                },
            };
            let (lx0, lx1) = (lx.0 as i64, lx.1 as i64);
            // The kernel computes t = first + add, then t + x, t - x or x - t.
            let (o, lo, hi, s) = match (x == NONE, minus, xneg) {
                (true, false, _) => (k::X_NONE, lim.0, lim.1, 1),
                (false, false, false) => (k::X_ADD, lim.0 + lx0, lim.1 + lx1, 1),
                (false, false, true) => (k::X_SUB, lim.0 - lx1, lim.1 - lx0, 1),
                (false, true, _) => (k::X_RSUB, lx0 - lim.1, lx1 - lim.0, -1),
                // Alone and negative.
                (true, true, _) => return Err(Fail),
            };
            // The addend is any member of its class: take the one that
            // centres the result.
            let last = at >= terms.len();
            let add = if last { std::mem::take(&mut left) } else { 0 };
            let mid = (lo + hi) / 2;
            let add = add - (add + mid + if add + mid >= 0 { q.p / 2 } else { -q.p / 2 }) / q.p * q.p;
            let (lo, hi) = (lo + add, hi + add);
            if lo < -32768 || hi > 32767 {
                return Err(Fail);
            }
            let red = lo < -RES_LIMIT as i64 || hi > RES_LIMIT as i64;
            let (lo, hi) = if red { q.reduced(lo, hi) } else { (lo, hi) };
            let reg = self.op(k::hmod(self.m, mul, o, red), Cl::H, [r[0], r[1], x], q.pack(f, s * add));
            acc = Some((reg, (lo as i32, hi as i32)));
        }
        acc.ok_or(Fail)
    }
}
