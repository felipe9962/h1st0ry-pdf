//! Typed value graph of one program segment.
//!
//! The operand stack is interpreted symbolically: stack operators cost
//! nothing, every arithmetic operator becomes a node with a static type and
//! a value range, and `if`/`ifelse` become structured conditionals with
//! `Phi` nodes. Whatever the static analysis cannot represent (a type error,
//! a tag only known at run time, an unbalanced conditional...) makes the
//! enclosing block *bad*: the points that reach it are evaluated again, from
//! the start, by the scalar interpreter. The graph never has to describe a
//! failing execution.

use crate::{Ins, Op, STACK_MAX, V, run};

pub type Id = u32;
pub const NONE: Id = u32::MAX;

/// Deepest nesting of conditionals the vector engine follows.
const MAX_NEST: usize = 48;
/// Most nodes in one segment.
pub const MAX_NODES: usize = 1 << 20;

pub const IMIN: f64 = i32::MIN as f64;
pub const IMAX: f64 = i32::MAX as f64;
/// Largest magnitude below which every integer is an `f64`.
const EXACT: f64 = 9007199254740992.0;

/// Largest input that the fast code expects.
pub const TAME: f64 = 1048576.0;

/// Kind of a value.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Kd {
    /// Boolean.
    B,
    /// 32-bit integer.
    I,
    /// Real.
    R,
    /// A number that is an integer for some points and a real for others.
    /// Held as `f64`; an integer zero is held as `+0.0`.
    N,
    /// Unusable (a boolean for some points, a number for others).
    X,
}

#[derive(Clone, Copy, Debug)]
pub struct Ty {
    pub k: Kd,
    /// The value is known to be integral.
    pub int: bool,
    /// May be NaN.
    pub nan: bool,
    /// May be `-0.0`.
    pub mz: bool,
    /// Of kind `N`: may be the integer zero, which has no sign.
    pub zi: bool,
    pub lo: f64,
    pub hi: f64,
}

impl Ty {
    pub const BOOL: Ty = Ty { k: Kd::B, int: false, nan: false, mz: false, zi: false, lo: 0.0, hi: 1.0 };
    pub const REAL: Ty = Ty { k: Kd::R, int: false, nan: true, mz: true, zi: false, lo: f64::NEG_INFINITY, hi: f64::INFINITY };
    pub const BADK: Ty = Ty { k: Kd::X, int: false, nan: true, mz: true, zi: true, lo: f64::NEG_INFINITY, hi: f64::INFINITY };

    pub fn int(lo: f64, hi: f64) -> Ty {
        Ty { k: Kd::I, int: true, nan: false, mz: false, zi: false, lo: lo.max(IMIN), hi: hi.min(IMAX) }
    }

    /// A real or mixed number in `lo..=hi`; loses the range when it is not finite.
    fn f(k: Kd, lo: f64, hi: f64, int: bool, nan: bool, mz: bool) -> Ty {
        if lo.is_finite() && hi.is_finite() {
            Ty { k, int, nan, mz, zi: k == Kd::N && lo <= 0.0 && hi >= 0.0, lo, hi }
        } else {
            Ty::any(k)
        }
    }

    /// Any number of kind `k`, which is not `I`.
    fn any(k: Kd) -> Ty {
        Ty { k, zi: k == Kd::N, ..Ty::REAL }
    }

    /// An input that is finite, not huge and not `-0.0`.
    pub const TAME: Ty = Ty { nan: false, mz: false, lo: -TAME, hi: TAME, ..Ty::REAL };

    fn zero(&self) -> bool {
        self.lo <= 0.0 && self.hi >= 0.0
    }

    /// Whether it may be an integer zero, as opposed to a real one.
    fn int_zero(&self) -> bool {
        match self.k {
            Kd::I => self.zero(),
            Kd::N => self.zi,
            _ => false,
        }
    }

    fn finite(&self) -> bool {
        !self.nan && self.lo.is_finite() && self.hi.is_finite()
    }

    pub fn key(&self) -> [u64; 3] {
        let f = self.k as u64 | (self.int as u64) << 8 | (self.nan as u64) << 9 | (self.mz as u64) << 10 | (self.zi as u64) << 11;
        [f, self.lo.to_bits(), self.hi.to_bits()]
    }

    fn is_num(&self) -> bool {
        matches!(self.k, Kd::I | Kd::R | Kd::N)
    }

    pub fn abs_max(&self) -> f64 {
        self.lo.abs().max(self.hi.abs())
    }
}

/// Node kinds. `F*` work on `f64` (integer operands are converted), `I*` on
/// `i32`, `B*` on booleans.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[repr(u8)]
pub enum Kn {
    In,
    CI,
    CF,
    CB,
    FAdd,
    FSub,
    FMul,
    FDiv,
    FNeg,
    FAbs,
    FSqrt,
    FFloor,
    FCeil,
    FTrunc,
    FRound,
    FSin,
    FCos,
    FLn,
    FLog,
    FAtan,
    FExp,
    /// Integer to real.
    I2F,
    /// Real to integer, truncating and saturating.
    F2I,
    IAdd,
    ISub,
    IMul,
    IAbs,
    IAnd,
    IOr,
    IXor,
    /// Shift left by a constant.
    IShl,
    /// Logical shift right by a constant.
    IShr,
    /// Shift by a variable amount, with the semantics of `bitshift`.
    IShift,
    IDiv,
    IRem,
    /// `idiv` and `mod` on reals.
    FDivI,
    FRemI,
    FLt,
    FLe,
    FEq,
    ILt,
    ILe,
    IEq,
    BAnd,
    BOr,
    BXor,
    BNot,
    /// Conditional: `a` condition, `b`/`c` indices of the two blocks.
    If,
    /// `a` when the condition of the `If` node `c` holds, else `b`.
    Phi,
}

/// The operation can fail (division by zero): never removed.
pub const F_ERR: u8 = 1;
/// Integer operation whose overflow is checked at run time.
pub const F_CHK: u8 = 2;
/// The point is handed to the interpreter when the result is `-0.0`.
pub const F_NEGZ: u8 = 4;
/// The point is handed to the interpreter when the operand is `+0.0`.
pub const F_ZERO: u8 = 8;
/// The point is handed to the interpreter when the quotient is 2^31.
pub const F_AMB: u8 = 16;
/// The point is handed to the interpreter when the result is negative.
pub const F_NEG: u8 = 32;

#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub k: Kn,
    pub fl: u8,
    pub a: Id,
    pub b: Id,
    pub c: Id,
    pub imm: u64,
    pub ty: Ty,
}

/// A block of nodes: the ids in `start..end` (constants excepted, which are
/// visible everywhere).
#[derive(Clone, Copy, Debug)]
pub struct Blk {
    pub start: Id,
    pub end: Id,
    /// Every point that enters is evaluated again by the interpreter.
    pub bad: bool,
    /// Contains something that must run even if no value is used.
    pub eff: bool,
}

#[derive(Default, Clone, Debug)]
pub struct Graph {
    pub n: Vec<Node>,
    pub blocks: Vec<Blk>,
    pub outs: Vec<Id>,
    pub depth_in: usize,
}

/// What the graph takes for granted and checks at run time; the points that
/// break an assumption go to the interpreter.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Assume {
    /// `cvi` of a real gives a non-negative integer.
    pub positive: bool,
    /// Integer operations stay within 32 bits. Otherwise they are computed
    /// in `f64`, with a tag that depends on the point.
    pub fits: bool,
    /// The inputs are as in [`Ty::TAME`].
    pub tame: bool,
}

/// The rest of the block cannot be represented.
pub struct Bad;
type Res<T> = Result<T, Bad>;

pub struct Builder {
    pub g: Graph,
    hash: Vec<u64>,
    blk: Vec<u32>,
    /// Checks that must run even if the value turns out not to matter,
    /// because something else was decided by taking them as passed.
    must: Vec<bool>,
    /// Types to put back when leaving the arm where they were narrowed.
    over: Vec<(Id, Ty)>,
    open: Vec<bool>,
    st: Vec<Id>,
    cur: u32,
    cse: Vec<Id>,
    assume: Assume,
    vm: Box<[V; STACK_MAX]>,
}

fn mix(h: u64, v: u64) -> u64 {
    let x = (h ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^ (x >> 29)
}

fn is_const(k: Kn) -> bool {
    matches!(k, Kn::CI | Kn::CF | Kn::CB)
}

fn commutative(k: Kn) -> bool {
    use Kn::*;
    matches!(k, FAdd | FMul | FEq | IAdd | IMul | IAnd | IOr | IXor | IEq | BAnd | BOr | BXor)
}

fn mul_range(a: &Ty, b: &Ty) -> (f64, f64) {
    let p = [a.lo * b.lo, a.lo * b.hi, a.hi * b.lo, a.hi * b.hi];
    if p.iter().any(|v| v.is_nan()) {
        return (f64::NEG_INFINITY, f64::INFINITY);
    }
    (p.iter().copied().fold(f64::INFINITY, f64::min), p.iter().copied().fold(f64::NEG_INFINITY, f64::max))
}

/// Smallest `2^k - 1` that covers `v`.
fn ones(v: f64) -> f64 {
    let v = v as u32;
    if v == 0 { 0.0 } else { (u32::MAX >> v.leading_zeros()) as f64 }
}

const CSE: usize = 1 << 11;
/// Longest graph that is put in canonical order, which takes recursion as
/// deep as the longest chain of operations.
const DEEP: usize = 3000;

/// `(then, else, next)` instruction ranges of the conditional whose `Unless`
/// is at `pc`, inside a region that ends at `end`.
pub fn if_parts(code: &[Ins], pc: usize, end: usize) -> Option<((usize, usize), (usize, usize), usize)> {
    let Ins::Unless(k) = code[pc] else { return None };
    // A nested `ifelse` with an empty second arm that ends an enclosing arm
    // jumps one past the end of that arm: the same place.
    let tgt = (pc + 1).checked_add(k as usize)?.min(end);
    if tgt > pc + 1
        && let Ins::Skip(m) = code[tgt - 1]
    {
        let next = tgt.checked_add(m as usize)?;
        if next > end {
            return None;
        }
        return Some(((pc + 1, tgt - 1), (tgt, next), next));
    }
    Some(((pc + 1, tgt), (tgt, tgt), tgt))
}

impl Builder {
    pub fn new(assume: Assume) -> Builder {
        Builder {
            g: Graph::default(),
            hash: Vec::new(),
            blk: Vec::new(),
            must: Vec::new(),
            over: Vec::new(),
            open: Vec::new(),
            st: Vec::new(),
            cur: 0,
            cse: vec![NONE; CSE],
            assume,
            vm: Box::new([V::I(0); STACK_MAX]),
        }
    }

    /// Builds the graph of `code[from..to]` for a stack with the given
    /// types. `None` when every point would need the interpreter.
    pub fn build(&mut self, code: &[Ins], from: usize, to: usize, entry: &[Ty]) -> Option<()> {
        self.g.n.clear();
        self.g.blocks.clear();
        self.g.outs.clear();
        self.g.depth_in = entry.len();
        self.hash.clear();
        self.blk.clear();
        self.must.clear();
        self.over.clear();
        self.open.clear();
        self.cse.fill(NONE);
        self.st.clear();
        self.cur = 0;
        self.g.blocks.push(Blk { start: 0, end: 0, bad: false, eff: false });
        self.open.push(true);
        for (i, t) in entry.iter().enumerate() {
            self.g.n.push(Node { k: Kn::In, fl: 0, a: NONE, b: NONE, c: NONE, imm: i as u64, ty: *t });
            self.hash.push(mix(0x51, i as u64));
            self.blk.push(0);
            self.must.push(false);
        }
        for (i, t) in entry.iter().enumerate() {
            // A range with a single value is a constant.
            let id = if t.k == Kd::I && t.lo == t.hi { self.ci(t.lo as i32) } else { i as Id };
            self.st.push(id);
        }
        self.walk(code, from, to, 0).ok()?;
        self.g.blocks[0].end = self.g.n.len() as Id;
        // A constant that is still where it was needs no work.
        let g = &mut self.g;
        for (s, &o) in self.st.iter().enumerate() {
            let there = |t: &Ty| t.k == Kd::I && t.lo == t.hi && g.n[o as usize].k == Kn::CI && g.n[o as usize].ty.lo == t.lo;
            g.outs.push(if entry.get(s).is_some_and(there) { s as Id } else { o });
        }
        Some(())
    }

    fn ty(&self, a: Id) -> Ty {
        self.g.n[a as usize].ty
    }

    fn kn(&self, a: Id) -> Kn {
        self.g.n[a as usize].k
    }

    fn push_node(&mut self, n: Node, h: u64, blk: u32) -> Id {
        let id = self.g.n.len() as Id;
        self.g.n.push(n);
        self.hash.push(h);
        self.blk.push(blk);
        self.must.push(n.fl & F_ERR != 0);
        id
    }

    /// Notes that an operation looks at the type of `a`: the assumptions
    /// behind it now matter, whatever happens to the value.
    fn rely(&mut self, a: Id) {
        if self.g.n[a as usize].fl & (F_CHK | F_NEG) != 0 {
            self.must[a as usize] = true;
            self.g.blocks[self.blk[a as usize] as usize].eff = true;
        }
    }

    /// Makes a node or finds an equal one that is visible from here.
    fn mk(&mut self, k: Kn, fl: u8, mut a: Id, mut b: Id, imm: u64, ty: Ty) -> Res<Id> {
        if self.g.n.len() >= MAX_NODES {
            return Err(Bad);
        }
        if commutative(k) {
            let (ka, kb) = (is_const(self.kn(a)), is_const(self.kn(b)));
            if (ka && !kb) || (ka == kb && self.hash[a as usize] > self.hash[b as usize]) {
                std::mem::swap(&mut a, &mut b);
            }
        }
        let mut h = mix(k as u64 + 0x100 * fl as u64, imm);
        if a != NONE {
            h = mix(h, self.hash[a as usize]);
        }
        if b != NONE {
            h = mix(h, self.hash[b as usize].rotate_left(17));
        }
        // The table forgets on collision: sharing is an optimisation and the
        // cost per node stays constant whatever the input.
        let slot = (h >> 20) as usize % CSE;
        let old = self.cse[slot];
        if old != NONE {
            let o = &self.g.n[old as usize];
            if o.k == k && o.fl == fl && o.a == a && o.b == b && o.imm == imm && self.open[self.blk[old as usize] as usize] {
                return Ok(old);
            }
        }
        let blk = if is_const(k) { 0 } else { self.cur };
        let id = self.push_node(Node { k, fl, a, b, c: NONE, imm, ty }, h, blk);
        self.cse[slot] = id;
        if fl & F_ERR != 0 {
            self.g.blocks[self.cur as usize].eff = true;
        }
        Ok(id)
    }

    fn cst(&mut self, v: V) -> Id {
        let (k, imm, ty) = match v {
            V::I(i) => (Kn::CI, i as u32 as u64, Ty::int(i as f64, i as f64)),
            V::R(r) => {
                let nan = r.is_nan();
                let mz = r == 0.0 && r.is_sign_negative();
                let ty = if nan { Ty::REAL } else { Ty { k: Kd::R, int: r.is_finite() && r.fract() == 0.0, nan, mz, zi: false, lo: r, hi: r } };
                (Kn::CF, r.to_bits(), ty)
            }
            V::B(b) => (Kn::CB, b as u64, Ty::BOOL),
        };
        // Only fails when the graph is full; the caller's next node fails too.
        self.mk(k, 0, NONE, NONE, imm, ty).unwrap_or(0)
    }

    fn ci(&mut self, i: i32) -> Id {
        self.cst(V::I(i))
    }

    fn const_of(&self, a: Id) -> Option<V> {
        let n = &self.g.n[a as usize];
        Some(match n.k {
            Kn::CI => V::I(n.imm as u32 as i32),
            Kn::CF => V::R(f64::from_bits(n.imm)),
            Kn::CB => V::B(n.imm != 0),
            _ => return None,
        })
    }

    fn ci_of(&self, a: Id) -> Option<i32> {
        match self.const_of(a) {
            Some(V::I(i)) => Some(i),
            _ => None,
        }
    }

    fn pop(&mut self) -> Res<Id> {
        self.st.pop().ok_or(Bad)
    }

    fn push(&mut self, id: Id) -> Res<()> {
        if self.st.len() >= STACK_MAX {
            return Err(Bad);
        }
        self.st.push(id);
        Ok(())
    }

    /// Runs one operator on constants with the interpreter itself.
    fn fold(&mut self, op: Op, args: &[V]) -> Res<Id> {
        let mut code = [Ins::Op(op); 3];
        for (c, v) in code.iter_mut().zip(args) {
            *c = Ins::Push(*v);
        }
        let mut sp = 0;
        if !run(&code[..args.len() + 1], &mut self.vm, &mut sp) || sp != 1 {
            return Err(Bad);
        }
        let v = self.vm[0];
        Ok(self.cst(v))
    }

    fn walk(&mut self, code: &[Ins], mut pc: usize, end: usize, nest: usize) -> Res<()> {
        while pc < end {
            match code[pc] {
                Ins::Push(v) => {
                    let c = self.cst(v);
                    self.push(c)?;
                }
                Ins::CopyN(k) => self.copy(k as usize)?,
                Ins::IndexN(k) => self.index(k as usize)?,
                Ins::RollN(k, j) => self.roll(k as usize, j as usize)?,
                Ins::Op(op) => self.op(op)?,
                Ins::Skip(0) => {}
                Ins::Skip(_) => return Err(Bad),
                Ins::Unless(_) => {
                    let (yes, no, next) = if_parts(code, pc, end).ok_or(Bad)?;
                    self.cond(code, yes, no, nest)?;
                    pc = next;
                    continue;
                }
            }
            pc += 1;
        }
        Ok(())
    }

    fn cond(&mut self, code: &[Ins], mut yes: (usize, usize), mut no: (usize, usize), nest: usize) -> Res<()> {
        let mut c = self.pop()?;
        if self.ty(c).k != Kd::B {
            return Err(Bad);
        }
        if let Some(V::B(v)) = self.const_of(c) {
            let arm = if v { yes } else { no };
            return self.walk(code, arm.0, arm.1, nest);
        }
        while self.kn(c) == Kn::BNot {
            c = self.g.n[c as usize].a;
            std::mem::swap(&mut yes, &mut no);
        }
        // The strict form of a comparison that is false when the other is
        // true.
        let n = self.g.n[c as usize];
        if n.k == Kn::ILe || n.k == Kn::FLe && !self.ty(n.a).nan && !self.ty(n.b).nan {
            c = self.bnot(c)?;
            std::mem::swap(&mut yes, &mut no);
        }
        if nest >= MAX_NEST {
            return Err(Bad);
        }
        let parent = self.cur;
        let base = self.st.clone();
        let mut types = [Vec::new(), Vec::new()];
        let mark = self.over.len();
        self.learn(c, true, &mut 24);
        let (tb, tst) = self.arm(code, yes, nest);
        types[0].extend(tst.iter().flatten().map(|&i| self.ty(i)));
        self.forget(mark);
        self.st = base;
        self.learn(c, false, &mut 24);
        let (eb, est) = self.arm(code, no, nest);
        types[1].extend(est.iter().flatten().map(|&i| self.ty(i)));
        self.forget(mark);
        self.cur = parent;
        let (Some(a), Some(b)) = (tst.as_ref().or(est.as_ref()), est.as_ref().or(tst.as_ref())) else {
            return Err(Bad);
        };
        if a.len() != b.len() {
            return Err(Bad);
        }
        for (&x, &y) in a.iter().zip(b) {
            if x != y {
                self.rely(x);
                self.rely(y);
            }
        }
        let h = mix(self.hash[c as usize], 0x1f);
        let eff = self.g.blocks[tb as usize].eff || self.g.blocks[eb as usize].eff;
        if self.g.n.len() + a.len() >= MAX_NODES {
            return Err(Bad);
        }
        let ifn = self.push_node(Node { k: Kn::If, fl: 0, a: c, b: tb, c: eb, imm: 0, ty: Ty::BOOL }, h, parent);
        self.g.blocks[parent as usize].eff |= eff;
        let mut out = Vec::with_capacity(a.len());
        for (i, (&x, &y)) in a.iter().zip(b).enumerate() {
            if x == y && self.open[self.blk[x as usize] as usize] {
                out.push(x);
                continue;
            }
            // An arm that always fails has no say.
            let ty = match (types[0].get(i), types[1].get(i)) {
                (Some(a), Some(b)) => join(a, b),
                (Some(t), None) | (None, Some(t)) => *t,
                _ => return Err(Bad),
            };
            let hp = mix(mix(h, self.hash[x as usize]), self.hash[y as usize].rotate_left(23));
            out.push(self.push_node(Node { k: Kn::Phi, fl: 0, a: x, b: y, c: ifn, imm: 0, ty }, hp, parent));
        }
        self.st = out;
        Ok(())
    }

    /// Notes, until `forget`, what follows from condition `c` being `yes`.
    fn learn(&mut self, c: Id, yes: bool, fuel: &mut u32) {
        if *fuel == 0 {
            return;
        }
        *fuel -= 1;
        const INF: f64 = f64::INFINITY;
        let n = self.g.n[c as usize];
        if matches!(n.k, Kn::BNot | Kn::BAnd | Kn::BOr) {
            let yes = if n.k == Kn::BNot { !yes } else { yes };
            if n.k == Kn::BNot || yes == (n.k == Kn::BAnd) {
                self.learn(n.a, yes, fuel);
                if n.b != NONE {
                    self.learn(n.b, yes, fuel);
                }
            }
            return;
        }
        if !matches!(n.k, Kn::FLt | Kn::FLe | Kn::FEq | Kn::ILt | Kn::ILe | Kn::IEq) {
            return;
        }
        let (x, y) = (self.ty(n.a), self.ty(n.b));
        let one = if matches!(n.k, Kn::ILt | Kn::ILe) && (n.k == Kn::ILt) == yes { 1.0 } else { 0.0 };
        match (n.k, yes) {
            (Kn::FEq | Kn::IEq, true) => {
                self.narrow(n.a, y.lo, y.hi, fuel);
                self.narrow(n.b, x.lo, x.hi, fuel);
            }
            (Kn::FEq | Kn::IEq, false) => {}
            (_, true) => {
                self.narrow(n.a, -INF, y.hi - one, fuel);
                self.narrow(n.b, x.lo + one, INF, fuel);
            }
            // Also false when one of them is NaN.
            (_, false) if x.nan || y.nan => {}
            (_, false) => {
                self.narrow(n.a, y.lo + one, INF, fuel);
                self.narrow(n.b, -INF, x.hi - one, fuel);
            }
        }
    }

    /// Notes that `i` is in `lo..=hi`, and not NaN, and what that says of
    /// its operands. Bounds derived through a rounded operation are pushed
    /// outwards.
    fn narrow(&mut self, i: Id, lo: f64, hi: f64, fuel: &mut u32) {
        const INF: f64 = f64::INFINITY;
        let n = self.g.n[i as usize];
        let t = n.ty;
        if *fuel == 0 || !t.is_num() || is_const(n.k) {
            return;
        }
        *fuel -= 1;
        // A NaN comes from two infinities: nothing known.
        let (lo, hi) = (if lo.is_nan() { -INF } else { lo }, if hi.is_nan() { INF } else { hi });
        let (lo, hi) = if t.int { (lo.ceil(), hi.floor()) } else { (lo, hi) };
        let (l, h) = (t.lo.max(lo), t.hi.min(hi));
        // An empty range: this arm never runs.
        if l > h || l == t.lo && h == t.hi && !t.nan {
            return;
        }
        let z = l <= 0.0 && h >= 0.0;
        self.over.push((i, t));
        self.g.n[i as usize].ty = Ty { lo: l, hi: h, nan: false, mz: t.mz && z, zi: t.zi && z, ..t };
        let (dn, up) = (l.next_down(), h.next_up());
        let of = |s: &Self, i: Id| if i == NONE { Ty::REAL } else { s.ty(i) };
        let (x, y) = (of(self, n.a), of(self, n.b));
        let k = if n.b == NONE { None } else { self.const_of(n.b) };
        match (n.k, k) {
            (Kn::FAdd, _) => {
                self.narrow(n.a, (dn - y.hi).next_down(), (up - y.lo).next_up(), fuel);
                self.narrow(n.b, (dn - x.hi).next_down(), (up - x.lo).next_up(), fuel);
            }
            (Kn::FSub, _) => {
                self.narrow(n.a, (dn + y.lo).next_down(), (up + y.hi).next_up(), fuel);
                self.narrow(n.b, (x.lo - up).next_down(), (x.hi - dn).next_up(), fuel);
            }
            (Kn::FMul, _) if n.a == n.b => {
                let m = dn.abs().max(up.abs()).sqrt().next_up();
                self.narrow(n.a, -m, m, fuel);
            }
            (Kn::FMul, Some(V::R(c))) if (1e-100..1e100).contains(&c.abs()) => {
                let (p, q) = (dn / c, up / c);
                self.narrow(n.a, p.min(q).next_down(), p.max(q).next_up(), fuel);
            }
            (Kn::FMul | Kn::FDiv, _) => {
                self.narrow(n.a, -INF, INF, fuel);
                self.narrow(n.b, -INF, INF, fuel);
            }
            (Kn::FAbs, _) => self.narrow(n.a, -h, h, fuel),
            (Kn::FNeg, _) => self.narrow(n.a, -h, -l, fuel),
            (Kn::FSqrt, _) => self.narrow(n.a, 0.0, (up * up).next_up(), fuel),
            (Kn::I2F, _) => self.narrow(n.a, l, h, fuel),
            (Kn::IAdd, Some(V::I(c))) => self.narrow(n.a, l - c as f64, h - c as f64, fuel),
            _ => {}
        }
    }

    fn forget(&mut self, mark: usize) {
        for (i, t) in self.over.drain(mark..).rev() {
            self.g.n[i as usize].ty = t;
        }
    }

    /// Walks one arm in a block of its own. The stack is `None` when the
    /// block is bad.
    fn arm(&mut self, code: &[Ins], r: (usize, usize), nest: usize) -> (u32, Option<Vec<Id>>) {
        let id = self.g.blocks.len() as u32;
        let start = self.g.n.len() as Id;
        self.g.blocks.push(Blk { start, end: start, bad: false, eff: false });
        self.open.push(true);
        self.cur = id;
        let ok = self.walk(code, r.0, r.1, nest + 1).is_ok();
        self.cur = id;
        self.open[id as usize] = false;
        let b = &mut self.g.blocks[id as usize];
        b.end = self.g.n.len() as Id;
        if ok {
            (id, Some(std::mem::take(&mut self.st)))
        } else {
            b.bad = true;
            b.eff = true;
            // Blocks opened below by nested conditionals that failed.
            for o in &mut self.open[id as usize..] {
                *o = false;
            }
            (id, None)
        }
    }

    fn copy(&mut self, k: usize) -> Res<()> {
        let n = self.st.len();
        if k > n || n + k > STACK_MAX {
            return Err(Bad);
        }
        self.st.extend_from_within(n - k..);
        Ok(())
    }

    fn index(&mut self, k: usize) -> Res<()> {
        let n = self.st.len();
        if k >= n {
            return Err(Bad);
        }
        self.push(self.st[n - 1 - k])
    }

    fn roll(&mut self, k: usize, j: usize) -> Res<()> {
        let n = self.st.len();
        if k > n {
            return Err(Bad);
        }
        if j != 0 && j < k {
            self.st[n - k..].rotate_right(j);
        }
        Ok(())
    }

    fn op(&mut self, op: Op) -> Res<()> {
        match op {
            Op::Dup => return self.copy(1),
            Op::Exch => return if self.st.len() < 2 { Err(Bad) } else { self.roll(2, 1) },
            Op::Pop => return self.pop().map(|_| ()),
            Op::Copy | Op::Index => {
                let k = self.pop()?;
                let k = usize::try_from(self.ci_of(k).ok_or(Bad)?).map_err(|_| Bad)?;
                return if op == Op::Copy { self.copy(k) } else { self.index(k) };
            }
            Op::Roll => {
                let (j, k) = (self.pop()?, self.pop()?);
                let (Some(k), Some(j)) = (self.ci_of(k), self.ci_of(j)) else { return Err(Bad) };
                return match k {
                    ..0 => Err(Bad),
                    0 => Ok(()),
                    _ => self.roll(k as usize, j.rem_euclid(k) as usize),
                };
            }
            _ => {}
        }
        let unary = matches!(
            op,
            Op::Abs | Op::Ceiling | Op::Cos | Op::Cvi | Op::Cvr | Op::Floor | Op::Ln | Op::Log | Op::Neg | Op::Round | Op::Sin | Op::Sqrt | Op::Truncate | Op::Not
        );
        let r = if unary {
            let a = self.pop()?;
            self.rely(a);
            match self.const_of(a) {
                Some(v) => self.fold(op, &[v])?,
                None => self.unary(op, a)?,
            }
        } else {
            let (b, a) = (self.pop()?, self.pop()?);
            self.rely(a);
            self.rely(b);
            match (self.const_of(a), self.const_of(b)) {
                (Some(x), Some(y)) => self.fold(op, &[x, y])?,
                _ => self.binary(op, a, b)?,
            }
        };
        self.push(r)
    }

    fn unary(&mut self, op: Op, a: Id) -> Res<Id> {
        let t = self.ty(a);
        if op == Op::Not {
            return match t.k {
                Kd::B => self.bnot(a),
                Kd::I => {
                    let m = self.ci(-1);
                    self.mk(Kn::IXor, 0, a, m, 0, Ty::int(-1.0 - t.hi, -1.0 - t.lo))
                }
                _ => Err(Bad),
            };
        }
        if !t.is_num() {
            return Err(Bad);
        }
        let any = Ty::REAL;
        match op {
            Op::Neg => match t.k {
                Kd::I => {
                    let z = self.ci(0);
                    self.arith(Op::Sub, z, a)
                }
                Kd::R => {
                    // -(-x) is x.
                    let n = self.g.n[a as usize];
                    if n.k == Kn::FNeg && n.fl == 0 && self.ty(n.a).k == Kd::R {
                        return Ok(n.a);
                    }
                    self.mk(Kn::FNeg, 0, a, NONE, 0, Ty::f(Kd::R, -t.hi, -t.lo, t.int, t.nan, true))
                }
                _ => {
                    let fl = if t.zi { F_ZERO } else { 0 };
                    self.mk(Kn::FNeg, fl, a, NONE, 0, Ty { zi: t.zi, ..Ty::f(Kd::N, -t.hi, -t.lo, t.int, t.nan, fl == 0) })
                }
            },
            Op::Abs => {
                let hi = t.abs_max();
                let lo = if t.lo <= 0.0 && t.hi >= 0.0 { 0.0 } else { t.lo.abs().min(t.hi.abs()) };
                if t.k == Kd::I {
                    if t.lo >= 0.0 {
                        return Ok(a);
                    }
                    if t.lo > IMIN {
                        return self.mk(Kn::IAbs, 0, a, NONE, 0, Ty::int(lo, hi));
                    }
                    if self.assume.fits {
                        return self.mk(Kn::IAbs, F_CHK, a, NONE, 0, Ty::int(lo, IMAX));
                    }
                }
                let k = if t.k == Kd::R { Kd::R } else { Kd::N };
                // |-x| and ||x|| are |x|.
                let n = self.g.n[a as usize];
                let a = if n.k == Kn::FNeg && n.fl == 0 && self.ty(n.a).k == t.k { n.a } else { a };
                if n.k == Kn::FAbs {
                    return Ok(a);
                }
                // |x - y| is |y - x|, to the last bit: both are written one
                // way, with a constant last and otherwise in the order that
                // sums and products take.
                let n = self.g.n[a as usize];
                let a = if n.k == Kn::FSub && n.fl == 0 && (is_const(self.kn(n.a)) || self.hash[n.a as usize] > self.hash[n.b as usize]) {
                    let ty = Ty { mz: self.ty(n.b).mz, lo: -n.ty.hi, hi: -n.ty.lo, ..n.ty };
                    self.less(n.b, n.a, ty)?
                } else {
                    a
                };
                self.mk(Kn::FAbs, 0, a, NONE, 0, Ty::f(k, lo, hi, t.int, t.nan, false))
            }
            Op::Ceiling | Op::Floor | Op::Round | Op::Truncate => {
                if t.k == Kd::I {
                    return Ok(a);
                }
                let kn = match op {
                    Op::Ceiling => Kn::FCeil,
                    Op::Floor => Kn::FFloor,
                    Op::Round => Kn::FRound,
                    _ => Kn::FTrunc,
                };
                let ty = if t.lo.abs() < EXACT && t.hi.abs() < EXACT {
                    Ty::f(t.k, (t.lo - 1.0).floor(), (t.hi + 1.0).ceil(), true, t.nan, true)
                } else {
                    Ty::any(t.k)
                };
                self.mk(kn, 0, a, NONE, 0, ty)
            }
            Op::Cvi => {
                if t.k == Kd::I {
                    return Ok(a);
                }
                let (mut lo, mut hi) = (t.lo.trunc(), t.hi.trunc());
                if t.nan {
                    (lo, hi) = (lo.min(0.0), hi.max(0.0));
                }
                let fl = if self.assume.positive && lo < 0.0 && hi >= 0.0 { F_NEG } else { 0 };
                if fl != 0 {
                    lo = 0.0;
                }
                self.mk(Kn::F2I, fl, a, NONE, 0, Ty::int(lo.min(IMAX), hi.max(IMIN)))
            }
            Op::Cvr => match t.k {
                Kd::R => Ok(a),
                _ => self.mk(Kn::I2F, 0, a, NONE, 0, Ty { k: Kd::R, zi: false, ..t }),
            },
            Op::Sqrt => {
                let ty = if t.lo >= 0.0 { Ty::f(Kd::R, t.lo.sqrt(), t.hi.sqrt(), false, t.nan, t.mz) } else { any };
                self.mk(Kn::FSqrt, 0, a, NONE, 0, ty)
            }
            Op::Sin | Op::Cos => {
                let kn = if op == Op::Sin { Kn::FSin } else { Kn::FCos };
                self.mk(kn, 0, a, NONE, 0, Ty { lo: -1.0, hi: 1.0, nan: !t.finite(), ..any })
            }
            Op::Ln | Op::Log => {
                // The extremes of ln are -744.4 and 709.8.
                let ty = if t.finite() && t.lo > 0.0 { Ty { lo: -745.0, hi: 710.0, nan: false, ..any } } else { any };
                self.mk(if op == Op::Ln { Kn::FLn } else { Kn::FLog }, 0, a, NONE, 0, ty)
            }
            _ => Err(Bad),
        }
    }

    fn bnot(&mut self, a: Id) -> Res<Id> {
        let n = self.g.n[a as usize];
        match n.k {
            Kn::BNot => Ok(n.a),
            Kn::ILt => self.mk(Kn::ILe, 0, n.b, n.a, 0, Ty::BOOL),
            Kn::ILe => self.mk(Kn::ILt, 0, n.b, n.a, 0, Ty::BOOL),
            // Only without NaN.
            Kn::FLt | Kn::FLe if !self.ty(n.a).nan && !self.ty(n.b).nan => {
                self.mk(if n.k == Kn::FLt { Kn::FLe } else { Kn::FLt }, 0, n.b, n.a, 0, Ty::BOOL)
            }
            _ => self.mk(Kn::BNot, 0, a, NONE, 0, Ty::BOOL),
        }
    }

    fn arith(&mut self, op: Op, a: Id, b: Id) -> Res<Id> {
        let (x, y) = (self.ty(a), self.ty(b));
        let (lo, hi) = match op {
            Op::Add => (x.lo + y.lo, x.hi + y.hi),
            Op::Sub => (x.lo - y.hi, x.hi - y.lo),
            _ if a == b => {
                let m = x.abs_max();
                let l = if x.lo <= 0.0 && x.hi >= 0.0 { 0.0 } else { x.lo.abs().min(x.hi.abs()) };
                (l * l, m * m)
            }
            _ => mul_range(&x, &y),
        };
        if x.k == Kd::I && y.k == Kd::I {
            let fits = lo >= IMIN && hi <= IMAX;
            if fits || self.assume.fits {
                let (mut kn, mut b) = (if op == Op::Add { Kn::IAdd } else if op == Op::Sub { Kn::ISub } else { Kn::IMul }, b);
                if let Some(k) = self.ci_of(b) {
                    if kn == Kn::ISub && k != i32::MIN {
                        b = self.ci(-k);
                        kn = Kn::IAdd;
                    }
                    if (kn == Kn::IAdd && k == 0) || (kn == Kn::IMul && k == 1) {
                        return Ok(a);
                    }
                }
                if kn == Kn::IAdd && self.ci_of(a) == Some(0) || kn == Kn::IMul && self.ci_of(a) == Some(1) {
                    return Ok(b);
                }
                return self.mk(kn, if fits { 0 } else { F_CHK }, a, b, 0, Ty::int(lo, hi));
            }
            // Integers, or a real once out of range: the value is the same
            // `f64` either way, but an integer zero has no sign.
            let int = lo.abs() < EXACT && hi.abs() < EXACT;
            let ty = Ty { zi: true, ..Ty::f(Kd::N, lo, hi, int, false, false) };
            let kn = if op == Op::Add { Kn::FAdd } else if op == Op::Sub { Kn::FSub } else { Kn::FMul };
            let r = self.mk(kn, 0, a, b, 0, ty)?;
            if kn == Kn::FMul && (x.lo < 0.0 || y.lo < 0.0) {
                let z = self.cst(V::R(0.0));
                return self.mk(Kn::FAdd, 0, r, z, 0, ty);
            }
            return Ok(r);
        }
        let k = if x.k == Kd::R || y.k == Kd::R { Kd::R } else { Kd::N };
        let (mut a, mut b) = (a, b);
        if k == Kd::R {
            (a, b) = (self.realise(a), self.realise(b));
        }
        let nan = x.nan || y.nan;
        let int = x.int && y.int && lo.abs() < EXACT && hi.abs() < EXACT;
        match op {
            Op::Mul => {
                if k == Kd::R {
                    // (-a) * (-b) and |a| * |a|.
                    let (p, q) = (self.g.n[a as usize], self.g.n[b as usize]);
                    if p.k == Kn::FNeg && q.k == Kn::FNeg && p.fl | q.fl == 0 {
                        (a, b) = (p.a, q.a);
                    } else if a == b && p.k == Kn::FAbs {
                        (a, b) = (p.a, p.a);
                    }
                }
                let signed = a != b && (x.lo < 0.0 || y.lo < 0.0 || x.mz || y.mz);
                // With an unknown tag, a zero may be the integer (no sign)
                // or the real (signed) one.
                let zi = k == Kd::N && (x.int_zero() || y.int_zero());
                let fl = if zi && signed { F_NEGZ } else { 0 };
                self.mk(Kn::FMul, fl, a, b, 0, Ty { zi, ..Ty::f(k, lo, hi, int, nan, signed && fl == 0) })
            }
            Op::Add => {
                let ty = Ty::f(k, lo, hi, int, nan, x.mz && y.mz);
                if a == b && k == Kd::R {
                    let two = self.cst(V::R(2.0));
                    return self.mk(Kn::FMul, 0, a, two, 0, ty);
                }
                // a + (-b) is a - b.
                for (p, q) in [(a, b), (b, a)] {
                    let n = self.g.n[q as usize];
                    if n.k == Kn::FNeg && n.fl == 0 {
                        return self.minus(p, n.a, ty);
                    }
                }
                self.mk(Kn::FAdd, 0, a, b, 0, ty)
            }
            _ => {
                let ty = Ty::f(k, lo, hi, int, nan, x.mz);
                let n = self.g.n[b as usize];
                if n.k == Kn::FNeg && n.fl == 0 {
                    return self.mk(Kn::FAdd, 0, a, n.a, 0, ty);
                }
                self.minus(a, b, ty)
            }
        }
    }

    /// The same number as a real constant when it is an integer one.
    fn realise(&mut self, a: Id) -> Id {
        match self.ci_of(a) {
            Some(i) => self.cst(V::R(i as f64)),
            None => a,
        }
    }

    /// `a - b`, which is `a + (d - c)` when `b` is `c - d` and `a` cannot
    /// be `-0.0`, and `a + -b` when `b` is constant.
    fn minus(&mut self, a: Id, b: Id, ty: Ty) -> Res<Id> {
        let n = self.g.n[b as usize];
        if n.k == Kn::FSub && n.fl == 0 && !self.ty(a).mz {
            let t = Ty { mz: self.ty(n.b).mz, lo: -n.ty.hi, hi: -n.ty.lo, ..n.ty };
            let r = self.less(n.b, n.a, t)?;
            return self.mk(Kn::FAdd, 0, a, r, 0, ty);
        }
        self.less(a, b, ty)
    }

    fn less(&mut self, a: Id, b: Id, ty: Ty) -> Res<Id> {
        let c = match self.const_of(b) {
            Some(V::R(r)) => r,
            Some(V::I(i)) => i as f64,
            _ => return self.mk(Kn::FSub, 0, a, b, 0, ty),
        };
        let c = self.cst(V::R(-c));
        self.mk(Kn::FAdd, 0, a, c, 0, ty)
    }

    fn div(&mut self, a: Id, b: Id) -> Res<Id> {
        let (x, y) = (self.ty(a), self.ty(b));
        let b = self.realise(b);
        let ty = if x.finite() && y.finite() && !y.zero() {
            let q = [x.lo / y.lo, x.lo / y.hi, x.hi / y.lo, x.hi / y.hi];
            let (lo, hi) = q.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(l, h), &v| (l.min(v), h.max(v)));
            Ty::f(Kd::R, lo, hi, false, false, true)
        } else {
            Ty::REAL
        };
        // Division by a power of two is exact, or rounds the same way.
        if let Some(V::R(c)) = self.const_of(b)
            && c.is_normal()
            && (1.0 / c).is_normal()
            && c.to_bits() << 12 == 0
        {
            let r = self.cst(V::R(1.0 / c));
            return self.mk(Kn::FMul, 0, a, r, 0, ty);
        }
        self.mk(Kn::FDiv, 0, a, b, 0, ty)
    }

    fn binary(&mut self, op: Op, a: Id, b: Id) -> Res<Id> {
        let (x, y) = (self.ty(a), self.ty(b));
        let (bb, ii) = (x.k == Kd::B && y.k == Kd::B, x.k == Kd::I && y.k == Kd::I);
        let nums = x.is_num() && y.is_num();
        match op {
            Op::And | Op::Or | Op::Xor if bb => {
                let kn = if op == Op::And { Kn::BAnd } else if op == Op::Or { Kn::BOr } else { Kn::BXor };
                self.mk(kn, 0, a, b, 0, Ty::BOOL)
            }
            Op::And | Op::Or | Op::Xor if ii => self.logic(op, a, b),
            Op::Eq | Op::Ne if bb => {
                let x = self.mk(Kn::BXor, 0, a, b, 0, Ty::BOOL)?;
                if op == Op::Eq { self.bnot(x) } else { Ok(x) }
            }
            Op::Bitshift if ii => self.shift(a, b),
            _ if !nums => Err(Bad),
            Op::Add | Op::Sub | Op::Mul => self.arith(op, a, b),
            Op::Div => self.div(a, b),
            Op::Atan => self.mk(Kn::FAtan, 0, a, b, 0, Ty { lo: 0.0, hi: 360.0, nan: x.nan || y.nan, ..Ty::REAL }),
            Op::Exp => self.mk(Kn::FExp, 0, a, b, 0, Ty::REAL),
            Op::Idiv => self.idiv(a, b),
            Op::Mod => self.modulo(a, b),
            Op::Eq | Op::Ne => {
                let (a, b) = if ii { (a, b) } else { (self.realise(a), self.realise(b)) };
                let e = self.mk(if ii { Kn::IEq } else { Kn::FEq }, 0, a, b, 0, Ty::BOOL)?;
                if op == Op::Ne { self.bnot(e) } else { Ok(e) }
            }
            Op::Lt | Op::Le | Op::Gt | Op::Ge => {
                let strict = matches!(op, Op::Lt | Op::Gt);
                let (a, b, x, y) = if matches!(op, Op::Lt | Op::Le) { (a, b, x, y) } else { (b, a, y, x) };
                if !x.nan && !y.nan {
                    if if strict { x.hi < y.lo } else { x.hi <= y.lo } {
                        return Ok(self.cst(V::B(true)));
                    }
                    if if strict { x.lo >= y.hi } else { x.lo > y.hi } {
                        return Ok(self.cst(V::B(false)));
                    }
                }
                let (a, b) = if ii { (a, b) } else { (self.realise(a), self.realise(b)) };
                let kn = match (ii, strict) {
                    (true, true) => Kn::ILt,
                    (true, false) => Kn::ILe,
                    (false, true) => Kn::FLt,
                    (false, false) => Kn::FLe,
                };
                self.mk(kn, 0, a, b, 0, Ty::BOOL)
            }
            _ => Err(Bad),
        }
    }

    fn logic(&mut self, op: Op, a: Id, b: Id) -> Res<Id> {
        let (x, y) = (self.ty(a), self.ty(b));
        let (px, py) = (x.lo >= 0.0, y.lo >= 0.0);
        if op == Op::And {
            for (p, q, tp) in [(a, b, &x), (b, a, &y)] {
                // x and 2^k-1 is x when x is already in range.
                if let Some(m) = self.ci_of(q)
                    && m >= 0
                    && (m as u32 + 1).is_power_of_two()
                    && tp.lo >= 0.0
                    && tp.hi <= m as f64
                {
                    return Ok(p);
                }
            }
            let ty = match (px, py) {
                (true, true) => Ty::int(0.0, x.hi.min(y.hi)),
                (true, false) => Ty::int(0.0, x.hi),
                (false, true) => Ty::int(0.0, y.hi),
                _ => Ty::int(IMIN, IMAX),
            };
            return self.mk(Kn::IAnd, 0, a, b, 0, ty);
        }
        let ty = if px && py { Ty::int(0.0, ones(x.hi.max(y.hi))) } else { Ty::int(IMIN, IMAX) };
        self.mk(if op == Op::Or { Kn::IOr } else { Kn::IXor }, 0, a, b, 0, ty)
    }

    fn shift(&mut self, a: Id, b: Id) -> Res<Id> {
        let x = self.ty(a);
        let Some(s) = self.ci_of(b) else {
            return self.mk(Kn::IShift, 0, a, b, 0, Ty::int(IMIN, IMAX));
        };
        if s == 0 {
            return Ok(a);
        }
        if !(-31..=31).contains(&s) {
            return Ok(self.ci(0));
        }
        if s > 0 {
            let f = (1i64 << s) as f64;
            let ty = if x.lo * f >= IMIN && x.hi * f <= IMAX { Ty::int(x.lo * f, x.hi * f) } else { Ty::int(IMIN, IMAX) };
            return self.mk(Kn::IShl, 0, a, NONE, s as u64, ty);
        }
        let s = -s;
        let ty = if x.lo >= 0.0 {
            Ty::int((x.lo as i32 >> s) as f64, (x.hi as i32 >> s) as f64)
        } else {
            Ty::int(0.0, (u32::MAX >> s) as f64)
        };
        self.mk(Kn::IShr, 0, a, NONE, s as u64, ty)
    }

    fn idiv(&mut self, a: Id, b: Id) -> Res<Id> {
        let (x, y) = (self.ty(a), self.ty(b));
        let zero = y.lo <= 0.0 && y.hi >= 0.0;
        if zero && y.lo == y.hi && !y.nan {
            return Err(Bad);
        }
        let err = if zero || y.nan { F_ERR } else { 0 };
        if x.k == Kd::I && y.k == Kd::I {
            let ty = match self.ci_of(b) {
                Some(1) => return Ok(a),
                Some(c) if c > 0 => Ty::int((x.lo / c as f64).trunc(), (x.hi / c as f64).trunc()),
                _ if x.lo >= 0.0 && y.lo >= 0.0 => Ty::int(0.0, x.hi),
                _ => Ty::int(-x.abs_max(), x.abs_max()),
            };
            return self.mk(Kn::IDiv, err, a, b, 0, ty);
        }
        let amb = if x.k == Kd::R || y.k == Kd::R { 0 } else { F_AMB };
        self.mk(Kn::FDivI, err | amb, a, b, 0, Ty::int(IMIN, IMAX))
    }

    fn modulo(&mut self, a: Id, b: Id) -> Res<Id> {
        let (x, y) = (self.ty(a), self.ty(b));
        let zero = y.lo <= 0.0 && y.hi >= 0.0;
        if zero && y.lo == y.hi && !y.nan {
            return Err(Bad);
        }
        let err = if zero || y.nan { F_ERR } else { 0 };
        let m = y.abs_max();
        if x.k == Kd::I && y.k == Kd::I {
            if self.ci_of(b).is_some() {
                if x.lo > -m && x.hi < m {
                    return Ok(a);
                }
                if m == 1.0 {
                    return Ok(self.ci(0));
                }
                if x.lo >= 0.0 && (m as u32).is_power_of_two() {
                    let k = self.ci((m - 1.0) as i32);
                    return self.logic(Op::And, a, k);
                }
            }
            let ty = Ty::int(if x.lo < 0.0 { (1.0 - m).max(x.lo) } else { 0.0 }, if x.hi > 0.0 { (m - 1.0).min(x.hi) } else { 0.0 });
            return self.mk(Kn::IRem, err, a, b, 0, ty);
        }
        let ty = if m < IMAX && !y.nan { Ty::int(if x.lo < 0.0 { -m.floor() } else { 0.0 }, m.floor()) } else { Ty::int(IMIN, IMAX) };
        self.mk(Kn::FRemI, err, a, b, 0, ty)
    }

    /// Reorders the graph so that equivalent spellings give the same node
    /// list, dropping dead nodes. Returns the list as an exact key.
    pub fn canonical(&mut self) -> Vec<u64> {
        let g = &self.g;
        let mut c = Canon {
            g,
            new: vec![NONE; g.n.len()],
            lists: vec![Vec::new(); g.blocks.len()],
            phis: vec![Vec::new(); g.n.len()],
            blk: &self.blk,
            must: Vec::new(),
        };
        // Which `Phi` nodes are used: in decreasing order users come first.
        let mut live = vec![false; g.n.len()];
        for &o in &g.outs {
            live[o as usize] = true;
        }
        let mut in_eff: Vec<bool> = vec![false; g.blocks.len()];
        in_eff[0] = true;
        for i in (0..g.n.len()).rev() {
            let n = &g.n[i];
            let b = self.blk[i] as usize;
            if n.k == Kn::If && (g.blocks[n.b as usize].eff || g.blocks[n.c as usize].eff) && in_eff[b] {
                live[i] = true;
                in_eff[n.b as usize] = true;
                in_eff[n.c as usize] = true;
            }
            if self.must[i] && in_eff[b] {
                live[i] = true;
            }
            if !live[i] {
                continue;
            }
            live[n.a as usize % g.n.len()] |= n.a != NONE;
            if n.k == Kn::Phi {
                live[n.b as usize] = true;
                live[n.c as usize] = true;
                c.phis[n.c as usize].push(i as Id);
            } else if n.k != Kn::If && n.b != NONE {
                live[n.b as usize] = true;
            }
        }
        for p in &mut c.phis {
            p.reverse();
        }
        // What runs for its own sake. Blocks abandoned half way, because
        // the enclosing one turned out bad, have nothing live.
        c.must = (0..g.n.len())
            .map(|i| {
                let n = &g.n[i];
                live[i] && (self.must[i] || n.k == Kn::If && (g.blocks[n.b as usize].eff || g.blocks[n.c as usize].eff))
            })
            .collect();
        for i in 0..g.depth_in {
            c.new[i] = i as Id;
        }
        if g.n.len() <= DEEP {
            for &o in &g.outs {
                c.visit(o);
            }
            for i in 0..g.n.len() {
                if live[i] && (self.must[i] || g.n[i].k == Kn::If) {
                    c.visit(i as Id);
                }
            }
        } else {
            // Too long to recurse: only drops what is dead.
            for i in g.depth_in..g.n.len() {
                if live[i] && !is_const(g.n[i].k) {
                    c.lists[self.blk[i] as usize].push(i as Id);
                }
            }
        }
        // Lay the blocks out again, contiguous and in order.
        let mut out = Graph { depth_in: g.depth_in, ..Graph::default() };
        out.n.extend_from_slice(&g.n[..g.depth_in]);
        out.blocks.push(Blk { start: 0, end: 0, bad: false, eff: g.blocks[0].eff });
        let Canon { mut new, lists, .. } = c;
        for (i, v) in new.iter_mut().enumerate() {
            *v = if i < g.depth_in { i as Id } else { NONE };
        }
        emit(g, &lists, 0, 0, &mut new, &mut out);
        out.blocks[0].end = out.n.len() as Id;
        out.outs = g.outs.iter().map(|&o| remap(g, o, &mut new, &mut out)).collect();
        // Constants made for the outputs sit past the root block; that is
        // where they belong too.
        out.blocks[0].end = out.n.len() as Id;
        let key = out.key();
        self.g = out;
        key
    }
}

impl Graph {
    fn key(&self) -> Vec<u64> {
        let mut key = Vec::with_capacity(self.n.len() * 3 + self.outs.len() + self.blocks.len());
        for n in &self.n[self.depth_in..] {
            key.push(n.k as u64 | (n.fl as u64) << 8 | (n.a as u64) << 32);
            key.push(n.b as u64 | (n.c as u64) << 32);
            key.push(n.imm);
        }
        key.push(u64::MAX);
        key.extend(self.outs.iter().map(|&o| o as u64));
        key.push(u64::MAX);
        key.extend(self.blocks.iter().map(|b| b.start as u64 | (b.end as u64) << 32 ^ (b.bad as u64) << 63));
        key
    }
}

struct Canon<'a> {
    g: &'a Graph,
    /// Marks visited nodes.
    new: Vec<Id>,
    lists: Vec<Vec<Id>>,
    phis: Vec<Vec<Id>>,
    blk: &'a [u32],
    must: Vec<bool>,
}

impl Canon<'_> {
    fn visit(&mut self, i: Id) {
        if self.new[i as usize] != NONE {
            return;
        }
        let n = self.g.n[i as usize];
        self.new[i as usize] = 0;
        if is_const(n.k) {
            return;
        }
        match n.k {
            Kn::If => {
                self.visit(n.a);
                for p in self.phis[i as usize].clone() {
                    let q = self.g.n[p as usize];
                    self.visit(q.a);
                    self.visit(q.b);
                }
                for b in [n.b, n.c] {
                    let r = self.g.blocks[b as usize];
                    if r.eff {
                        for j in r.start..r.end {
                            if self.must[j as usize] {
                                self.visit(j);
                            }
                        }
                    }
                }
                self.lists[self.blk[i as usize] as usize].push(i);
                for p in self.phis[i as usize].clone() {
                    self.new[p as usize] = 0;
                    self.lists[self.blk[i as usize] as usize].push(p);
                }
            }
            Kn::Phi => self.visit(n.c),
            _ => {
                if n.a != NONE {
                    self.visit(n.a);
                }
                if n.b != NONE {
                    self.visit(n.b);
                }
                self.lists[self.blk[i as usize] as usize].push(i);
            }
        }
    }
}

fn remap(g: &Graph, i: Id, new: &mut [Id], out: &mut Graph) -> Id {
    if i == NONE {
        return NONE;
    }
    if new[i as usize] == NONE {
        // Only constants are met before being laid out.
        debug_assert!(is_const(g.n[i as usize].k));
        new[i as usize] = out.n.len() as Id;
        out.n.push(g.n[i as usize]);
    }
    new[i as usize]
}

fn emit(g: &Graph, lists: &[Vec<Id>], old: usize, now: usize, new: &mut [Id], out: &mut Graph) {
    out.blocks[now].start = out.n.len() as Id;
    out.blocks[now].bad = g.blocks[old].bad;
    out.blocks[now].eff = g.blocks[old].eff;
    for &i in &lists[old] {
        let mut n = g.n[i as usize];
        n.a = remap(g, n.a, new, out);
        match n.k {
            Kn::If => {
                let (tb, eb) = (out.blocks.len(), out.blocks.len() + 1);
                let e = Blk { start: 0, end: 0, bad: false, eff: false };
                out.blocks.push(e);
                out.blocks.push(e);
                emit(g, lists, n.b as usize, tb, new, out);
                emit(g, lists, n.c as usize, eb, new, out);
                n.b = tb as u32;
                n.c = eb as u32;
            }
            _ => {
                n.b = remap(g, n.b, new, out);
                n.c = remap(g, n.c, new, out);
            }
        }
        new[i as usize] = out.n.len() as Id;
        out.n.push(n);
    }
    out.blocks[now].end = out.n.len() as Id;
}

/// The type of a value that is `a` for some points and `b` for others.
fn join(a: &Ty, b: &Ty) -> Ty {
    if a.k == Kd::B && b.k == Kd::B {
        return Ty::BOOL;
    }
    if !a.is_num() || !b.is_num() {
        return Ty::BADK;
    }
    let k = if a.k == b.k { a.k } else { Kd::N };
    Ty { k, int: a.int && b.int, nan: a.nan || b.nan, mz: a.mz || b.mz, zi: k == Kd::N && (a.int_zero() || b.int_zero()), lo: a.lo.min(b.lo), hi: a.hi.max(b.hi) }
}

/// Leaves room for a sum.
const HALF: f64 = 1073741824.0;

/// The type to assume after a conditional for a slot that had type `old`
/// before it, so that a long chain of segments settles on one type.
/// `moves` counts how often the slot has changed.
pub fn settle(old: &Ty, new: &Ty, moves: &mut u32) -> Ty {
    if new.key() == old.key() {
        return *old;
    }
    match new.k {
        Kd::B | Kd::X => *new,
        Kd::R | Kd::N => {
            let mut t = *new;
            if old.k == new.k {
                t.int &= old.int;
                t.nan |= old.nan;
                t.mz |= old.mz;
                t.zi |= old.zi;
                t.lo = t.lo.min(old.lo);
                t.hi = t.hi.max(old.hi);
                if t.key() == old.key() {
                    return *old;
                }
            }
            *moves += 1;
            if *moves > 8 {
                return Ty { int: t.int && t.abs_max() < EXACT, ..Ty::any(t.k) };
            }
            // Few bounds, far apart, so that a value that keeps growing does
            // not change type at every step.
            let steps = [16.0, 256.0, 65536.0, 16777216.0, 4294967296.0, EXACT - 1.0, 1.4e32, 1.4e64];
            let far = |v: f64| {
                if v <= 0.0 {
                    return 0.0;
                }
                let k = steps.iter().position(|&s| v <= s).map(|k| if *moves > 3 { k.max(4) } else { k });
                k.map_or(f64::INFINITY, |k| steps[k])
            };
            (t.lo, t.hi) = (-far(-t.lo), far(t.hi));
            if t.lo.is_finite() && t.hi.is_finite() { t } else { Ty::any(t.k) }
        }
        Kd::I => {
            *moves += 1;
            if *moves <= 2 || old.k != Kd::I {
                return *new;
            }
            let (lo, hi) = (old.lo.min(new.lo), old.hi.max(new.hi));
            if lo == old.lo && hi == old.hi {
                return *old;
            }
            if lo >= 0.0 {
                Ty::int(0.0, if hi <= 32767.0 && *moves <= 4 { 32767.0 } else if hi <= HALF { HALF } else { IMAX })
            } else if lo >= -32768.0 && hi <= 32767.0 && *moves <= 4 {
                Ty::int(-32768.0, 32767.0)
            } else {
                Ty::int(IMIN, IMAX)
            }
        }
    }
}
