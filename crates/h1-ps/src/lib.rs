//! PostScript calculator functions (function type 4): a small stack
//! language without loops. The program is compiled once into flat code with
//! relative jumps and run on a bounded operand stack.

mod batch;
mod exec;
mod ir;
mod kern;
mod lower;
mod plan;
mod simd;

/// Operand stack limit. The specification asks for at least 100.
const STACK_MAX: usize = 256;
/// Nesting limit for `{ }` blocks.
const MAX_BLOCKS: usize = 512;
/// Longest program accepted, in instructions.
const MAX_CODE: usize = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum V {
    I(i32),
    R(f64),
    B(bool),
}

impl V {
    #[inline]
    fn num(self) -> Option<f64> {
        match self {
            V::I(i) => Some(i as f64),
            V::R(r) => Some(r),
            V::B(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Abs,
    Add,
    Atan,
    Ceiling,
    Cos,
    Cvi,
    Cvr,
    Div,
    Exp,
    Floor,
    Idiv,
    Ln,
    Log,
    Mod,
    Mul,
    Neg,
    Round,
    Sin,
    Sqrt,
    Sub,
    Truncate,
    And,
    Bitshift,
    Eq,
    Ge,
    Gt,
    Le,
    Lt,
    Ne,
    Not,
    Or,
    Xor,
    Copy,
    Dup,
    Exch,
    Index,
    Pop,
    Roll,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ins {
    Push(V),
    Op(Op),
    /// `n copy` with a literal count.
    CopyN(u32),
    /// `n index` with a literal position.
    IndexN(u32),
    /// `n j roll` with literal operands; `j` already reduced to `0..n`.
    RollN(u32, u32),
    /// Pops a boolean; when false, skips this many instructions.
    Unless(u32),
    /// Skips this many instructions.
    Skip(u32),
}

#[derive(Debug)]
pub struct Program {
    pub code: Vec<Ins>,
    pub n_in: usize,
    pub n_out: usize,
    batch: batch::Engine,
}

fn op_by_name(t: &[u8]) -> Option<Op> {
    Some(match t {
        b"abs" => Op::Abs,
        b"add" => Op::Add,
        b"atan" => Op::Atan,
        b"ceiling" => Op::Ceiling,
        b"cos" => Op::Cos,
        b"cvi" => Op::Cvi,
        b"cvr" => Op::Cvr,
        b"div" => Op::Div,
        b"exp" => Op::Exp,
        b"floor" => Op::Floor,
        b"idiv" => Op::Idiv,
        b"ln" => Op::Ln,
        b"log" => Op::Log,
        b"mod" => Op::Mod,
        b"mul" => Op::Mul,
        b"neg" => Op::Neg,
        b"round" => Op::Round,
        b"sin" => Op::Sin,
        b"sqrt" => Op::Sqrt,
        b"sub" => Op::Sub,
        b"truncate" => Op::Truncate,
        b"and" => Op::And,
        b"bitshift" => Op::Bitshift,
        b"eq" => Op::Eq,
        b"ge" => Op::Ge,
        b"gt" => Op::Gt,
        b"le" => Op::Le,
        b"lt" => Op::Lt,
        b"ne" => Op::Ne,
        b"not" => Op::Not,
        b"or" => Op::Or,
        b"xor" => Op::Xor,
        b"copy" => Op::Copy,
        b"dup" => Op::Dup,
        b"exch" => Op::Exch,
        b"index" => Op::Index,
        b"pop" => Op::Pop,
        b"roll" => Op::Roll,
        _ => return None,
    })
}

fn parse_number(t: &[u8]) -> Option<V> {
    let s = std::str::from_utf8(t).ok()?;
    if let Some(p) = s.find('#') {
        // Radix number: base#digits.
        let base: u32 = s[..p].parse().ok()?;
        if !(2..=36).contains(&base) {
            return None;
        }
        return i64::from_str_radix(&s[p + 1..], base).ok().map(|v| V::I(v as u32 as i32));
    }
    let b = s.as_bytes();
    let digits = b.iter().filter(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let is_int = b.iter().enumerate().all(|(i, c)| c.is_ascii_digit() || (i == 0 && (*c == b'+' || *c == b'-')));
    if is_int {
        return Some(match s.parse::<i64>() {
            Ok(v) if v >= i32::MIN as i64 && v <= i32::MAX as i64 => V::I(v as i32),
            _ => V::R(s.parse::<f64>().ok()?),
        });
    }
    if !b.iter().all(|c| c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'.' | b'e' | b'E')) {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite()).map(V::R)
}

impl Program {
    /// Compiles the text of a calculator function. `None` when it is not a
    /// well-formed program.
    pub fn parse(src: &[u8], n_in: usize, n_out: usize) -> Option<Program> {
        // Each open block: its code so far and the procedures waiting for an
        // `if` or `ifelse`.
        struct Block {
            code: Vec<Ins>,
            procs: Vec<Vec<Ins>>,
        }
        let mut blocks: Vec<Block> = Vec::new();
        let mut done: Option<Vec<Ins>> = None;
        let mut total = 0usize;
        let mut i = 0;
        let n = src.len();
        while i < n {
            let c = src[i];
            if c == b'%' {
                while i < n && src[i] != b'\n' && src[i] != b'\r' {
                    i += 1;
                }
                continue;
            }
            if matches!(c, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0) {
                i += 1;
                continue;
            }
            if c == b'{' {
                i += 1;
                if done.is_some() || blocks.len() >= MAX_BLOCKS {
                    return None;
                }
                blocks.push(Block { code: Vec::new(), procs: Vec::new() });
                continue;
            }
            if c == b'}' {
                i += 1;
                let b = blocks.pop()?;
                if !b.procs.is_empty() {
                    return None;
                }
                match blocks.last_mut() {
                    Some(parent) => {
                        if parent.procs.len() >= 2 {
                            return None;
                        }
                        parent.procs.push(b.code);
                    }
                    None => done = Some(b.code),
                }
                continue;
            }
            let start = i;
            while i < n && !matches!(src[i], b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0 | b'{' | b'}' | b'%') {
                i += 1;
            }
            let tok = &src[start..i];
            let blk = blocks.last_mut()?;
            total += 1;
            if total > MAX_CODE {
                return None;
            }
            match tok {
                b"if" => {
                    if blk.procs.len() != 1 {
                        return None;
                    }
                    let body = blk.procs.pop().unwrap();
                    blk.code.push(Ins::Unless(body.len() as u32));
                    blk.code.extend(body);
                }
                b"ifelse" => {
                    if blk.procs.len() != 2 {
                        return None;
                    }
                    let no = blk.procs.pop().unwrap();
                    let yes = blk.procs.pop().unwrap();
                    blk.code.push(Ins::Unless(yes.len() as u32 + 1));
                    blk.code.extend(yes);
                    blk.code.push(Ins::Skip(no.len() as u32));
                    blk.code.extend(no);
                }
                _ => {
                    if !blk.procs.is_empty() {
                        return None;
                    }
                    let ins = match tok {
                        b"true" => Ins::Push(V::B(true)),
                        b"false" => Ins::Push(V::B(false)),
                        _ => match op_by_name(tok) {
                            Some(op) => Ins::Op(op),
                            None => Ins::Push(parse_number(tok)?),
                        },
                    };
                    blk.code.push(ins);
                    fuse(&mut blk.code);
                }
            }
        }
        if !blocks.is_empty() {
            return None;
        }
        let code = done?;
        Some(Program { code, n_in, n_out, batch: batch::Engine::default() })
    }

    /// Runs the program on `x`. On success the last `out.len()` stack
    /// values are written to `out`; on failure `out` is zeroed.
    pub fn eval(&self, x: &[f64], out: &mut [f64]) -> bool {
        let mut st = [V::I(0); STACK_MAX];
        let mut sp = 0usize;
        for v in x.iter().take(STACK_MAX / 2) {
            st[sp] = V::R(*v);
            sp += 1;
        }
        let ok = run(&self.code, &mut st, &mut sp);
        if !ok || sp < out.len() {
            out.fill(0.0);
            return false;
        }
        let base = sp - out.len();
        for (o, v) in out.iter_mut().zip(&st[base..sp]) {
            *o = match v {
                V::I(i) => *i as f64,
                V::R(r) => *r,
                V::B(b) => *b as i32 as f64,
            };
        }
        true
    }
}

/// Folds a literal operand into the stack operator that follows it.
fn fuse(code: &mut Vec<Ins>) {
    let n = code.len();
    match code[n - 1] {
        Ins::Op(Op::Copy) if n >= 2 => {
            if let Ins::Push(V::I(k)) = code[n - 2] {
                if k >= 0 {
                    code.truncate(n - 2);
                    code.push(Ins::CopyN(k as u32));
                }
            }
        }
        Ins::Op(Op::Index) if n >= 2 => {
            if let Ins::Push(V::I(k)) = code[n - 2] {
                if k >= 0 {
                    code.truncate(n - 2);
                    code.push(Ins::IndexN(k as u32));
                }
            }
        }
        Ins::Op(Op::Roll) if n >= 3 => {
            if let (Ins::Push(V::I(k)), Ins::Push(V::I(j))) = (code[n - 3], code[n - 2]) {
                if k > 0 {
                    code.truncate(n - 3);
                    code.push(Ins::RollN(k as u32, j.rem_euclid(k) as u32));
                } else if k == 0 {
                    code.truncate(n - 3);
                }
            }
        }
        _ => {}
    }
}

#[inline]
fn deg_sin(x: f64) -> f64 {
    let r = x % 360.0;
    if r == 0.0 || r == 180.0 || r == -180.0 {
        0.0
    } else if r == 90.0 || r == -270.0 {
        1.0
    } else if r == -90.0 || r == 270.0 {
        -1.0
    } else {
        r.to_radians().sin()
    }
}

#[inline]
fn deg_cos(x: f64) -> f64 {
    let r = x % 360.0;
    if r == 0.0 {
        1.0
    } else if r == 90.0 || r == -90.0 || r == 270.0 || r == -270.0 {
        0.0
    } else if r == 180.0 || r == -180.0 {
        -1.0
    } else {
        r.to_radians().cos()
    }
}

#[inline]
fn deg_atan(a: f64, b: f64) -> f64 {
    let d = a.atan2(b).to_degrees();
    if d < 0.0 { d + 360.0 } else { d }
}

/// Logical shift: left for positive `s`, right for negative.
#[inline]
fn bitshift(x: i32, s: i32) -> i32 {
    if s >= 32 || s <= -32 {
        0
    } else if s >= 0 {
        ((x as u32) << s) as i32
    } else {
        ((x as u32) >> -s) as i32
    }
}

#[inline]
fn roll(s: &mut [V], j: usize) {
    // Positive j moves the top j elements to the bottom of the group.
    let n = s.len();
    if j != 0 && j < n {
        s.rotate_right(j);
    }
}

/// The interpreter proper. Returns false on a type error, stack overflow
/// or underflow.
pub fn run(code: &[Ins], st: &mut [V; STACK_MAX], sp_io: &mut usize) -> bool {
    let mut sp = *sp_io;
    let mut pc = 0usize;
    let n = code.len();
    macro_rules! need {
        ($k:expr) => {
            if sp < $k {
                return false;
            }
        };
    }
    macro_rules! room {
        ($k:expr) => {
            if sp + $k > STACK_MAX {
                return false;
            }
        };
    }
    macro_rules! real1 {
        ($f:expr) => {{
            need!(1);
            let Some(a) = st[sp - 1].num() else { return false };
            st[sp - 1] = V::R($f(a));
        }};
    }
    macro_rules! arith {
        ($checked:ident, $f:expr) => {{
            need!(2);
            let (a, b) = (st[sp - 2], st[sp - 1]);
            sp -= 1;
            st[sp - 1] = match (a, b) {
                (V::R(x), V::R(y)) => V::R($f(x, y)),
                (V::I(x), V::I(y)) => match x.$checked(y) {
                    Some(v) => V::I(v),
                    None => V::R($f(x as f64, y as f64)),
                },
                (V::R(x), V::I(y)) => V::R($f(x, y as f64)),
                (V::I(x), V::R(y)) => V::R($f(x as f64, y)),
                _ => return false,
            };
        }};
    }
    macro_rules! compare {
        ($f:expr) => {{
            need!(2);
            let (a, b) = (st[sp - 2], st[sp - 1]);
            sp -= 1;
            st[sp - 1] = match (a, b) {
                (V::R(x), V::R(y)) => V::B($f(&x, &y)),
                (V::I(x), V::I(y)) => V::B($f(&x, &y)),
                (V::R(x), V::I(y)) => V::B($f(&x, &(y as f64))),
                (V::I(x), V::R(y)) => V::B($f(&(x as f64), &y)),
                _ => return false,
            };
        }};
    }
    macro_rules! logic {
        ($fb:expr, $fi:expr) => {{
            need!(2);
            let (a, b) = (st[sp - 2], st[sp - 1]);
            sp -= 1;
            st[sp - 1] = match (a, b) {
                (V::B(x), V::B(y)) => V::B($fb(x, y)),
                (V::I(x), V::I(y)) => V::I($fi(x, y)),
                _ => return false,
            };
        }};
    }
    while pc < n {
        let ins = code[pc];
        pc += 1;
        match ins {
            Ins::Push(v) => {
                room!(1);
                st[sp] = v;
                sp += 1;
            }
            Ins::Unless(k) => {
                need!(1);
                sp -= 1;
                match st[sp] {
                    V::B(true) => {}
                    V::B(false) => pc += k as usize,
                    _ => return false,
                }
            }
            Ins::Skip(k) => pc += k as usize,
            Ins::CopyN(k) => {
                let k = k as usize;
                need!(k);
                room!(k);
                st.copy_within(sp - k..sp, sp);
                sp += k;
            }
            Ins::IndexN(k) => {
                let k = k as usize;
                need!(k + 1);
                room!(1);
                st[sp] = st[sp - 1 - k];
                sp += 1;
            }
            Ins::RollN(k, j) => {
                let k = k as usize;
                need!(k);
                roll(&mut st[sp - k..sp], j as usize);
            }
            Ins::Op(op) => match op {
                Op::Add => arith!(checked_add, |x: f64, y: f64| x + y),
                Op::Sub => arith!(checked_sub, |x: f64, y: f64| x - y),
                Op::Mul => arith!(checked_mul, |x: f64, y: f64| x * y),
                Op::Div => {
                    need!(2);
                    let (Some(a), Some(b)) = (st[sp - 2].num(), st[sp - 1].num()) else { return false };
                    sp -= 1;
                    st[sp - 1] = V::R(a / b);
                }
                Op::Idiv => {
                    need!(2);
                    let (a, b) = (st[sp - 2], st[sp - 1]);
                    sp -= 1;
                    st[sp - 1] = match (a, b) {
                        (V::I(_), V::I(0)) => return false,
                        (V::I(x), V::I(y)) => V::I(x.wrapping_div(y)),
                        _ => {
                            let (Some(x), Some(y)) = (a.num(), b.num()) else { return false };
                            if y == 0.0 {
                                return false;
                            }
                            V::I((x / y).trunc() as i32)
                        }
                    };
                }
                Op::Mod => {
                    need!(2);
                    let (a, b) = (st[sp - 2], st[sp - 1]);
                    sp -= 1;
                    st[sp - 1] = match (a, b) {
                        (V::I(_), V::I(0)) => return false,
                        (V::I(x), V::I(y)) => V::I(x.wrapping_rem(y)),
                        _ => {
                            let (Some(x), Some(y)) = (a.num(), b.num()) else { return false };
                            if y == 0.0 {
                                return false;
                            }
                            V::I((x % y) as i32)
                        }
                    };
                }
                Op::Neg => {
                    need!(1);
                    st[sp - 1] = match st[sp - 1] {
                        V::I(x) => x.checked_neg().map(V::I).unwrap_or(V::R(-(x as f64))),
                        V::R(x) => V::R(-x),
                        _ => return false,
                    };
                }
                Op::Abs => {
                    need!(1);
                    st[sp - 1] = match st[sp - 1] {
                        V::I(x) => x.checked_abs().map(V::I).unwrap_or(V::R((x as f64).abs())),
                        V::R(x) => V::R(x.abs()),
                        _ => return false,
                    };
                }
                Op::Ceiling | Op::Floor | Op::Round | Op::Truncate => {
                    need!(1);
                    st[sp - 1] = match st[sp - 1] {
                        V::I(x) => V::I(x),
                        V::R(x) => V::R(match op {
                            Op::Ceiling => x.ceil(),
                            Op::Floor => x.floor(),
                            Op::Round => (x + 0.5).floor(),
                            _ => x.trunc(),
                        }),
                        _ => return false,
                    };
                }
                Op::Cvi => {
                    need!(1);
                    st[sp - 1] = match st[sp - 1] {
                        V::I(x) => V::I(x),
                        V::R(x) => V::I(x.trunc() as i32),
                        _ => return false,
                    };
                }
                Op::Cvr => real1!(|a: f64| a),
                Op::Sqrt => real1!(|a: f64| a.sqrt()),
                Op::Sin => real1!(deg_sin),
                Op::Cos => real1!(deg_cos),
                Op::Ln => real1!(|a: f64| a.ln()),
                Op::Log => real1!(|a: f64| a.log10()),
                Op::Atan => {
                    need!(2);
                    let (Some(a), Some(b)) = (st[sp - 2].num(), st[sp - 1].num()) else { return false };
                    sp -= 1;
                    st[sp - 1] = V::R(deg_atan(a, b));
                }
                Op::Exp => {
                    need!(2);
                    let (Some(a), Some(b)) = (st[sp - 2].num(), st[sp - 1].num()) else { return false };
                    sp -= 1;
                    st[sp - 1] = V::R(a.powf(b));
                }
                Op::Eq | Op::Ne => {
                    need!(2);
                    let (a, b) = (st[sp - 2], st[sp - 1]);
                    sp -= 1;
                    let e = match (a, b) {
                        (V::B(x), V::B(y)) => x == y,
                        _ => {
                            let (Some(x), Some(y)) = (a.num(), b.num()) else { return false };
                            x == y
                        }
                    };
                    st[sp - 1] = V::B(e == (op == Op::Eq));
                }
                Op::Lt => compare!(PartialOrd::lt),
                Op::Le => compare!(PartialOrd::le),
                Op::Gt => compare!(PartialOrd::gt),
                Op::Ge => compare!(PartialOrd::ge),
                Op::And => logic!(|x, y| x & y, |x, y| x & y),
                Op::Or => logic!(|x, y| x | y, |x, y| x | y),
                Op::Xor => logic!(|x, y| x ^ y, |x, y| x ^ y),
                Op::Not => {
                    need!(1);
                    st[sp - 1] = match st[sp - 1] {
                        V::B(x) => V::B(!x),
                        V::I(x) => V::I(!x),
                        _ => return false,
                    };
                }
                Op::Bitshift => {
                    need!(2);
                    let (V::I(x), V::I(s)) = (st[sp - 2], st[sp - 1]) else { return false };
                    sp -= 1;
                    st[sp - 1] = V::I(bitshift(x, s));
                }
                Op::Dup => {
                    need!(1);
                    room!(1);
                    st[sp] = st[sp - 1];
                    sp += 1;
                }
                Op::Exch => {
                    need!(2);
                    st.swap(sp - 1, sp - 2);
                }
                Op::Pop => {
                    need!(1);
                    sp -= 1;
                }
                Op::Copy => {
                    need!(1);
                    let V::I(k) = st[sp - 1] else { return false };
                    sp -= 1;
                    if k < 0 {
                        return false;
                    }
                    let k = k as usize;
                    need!(k);
                    room!(k);
                    st.copy_within(sp - k..sp, sp);
                    sp += k;
                }
                Op::Index => {
                    need!(1);
                    let V::I(k) = st[sp - 1] else { return false };
                    sp -= 1;
                    if k < 0 {
                        return false;
                    }
                    let k = k as usize;
                    need!(k + 1);
                    st[sp] = st[sp - 1 - k];
                    sp += 1;
                }
                Op::Roll => {
                    need!(2);
                    let (V::I(k), V::I(j)) = (st[sp - 2], st[sp - 1]) else { return false };
                    sp -= 2;
                    if k < 0 {
                        return false;
                    }
                    let k = k as usize;
                    need!(k);
                    if k > 0 {
                        roll(&mut st[sp - k..sp], j.rem_euclid(k as i32) as usize);
                    }
                }
            },
        }
    }
    *sp_io = sp;
    true
}

#[cfg(test)]
mod differ;
#[cfg(test)]
mod tests {
    use super::*;

    fn ev(src: &str, x: &[f64], n_out: usize) -> Option<Vec<f64>> {
        let p = Program::parse(src.as_bytes(), x.len(), n_out)?;
        let mut out = vec![0.0; n_out];
        p.eval(x, &mut out).then_some(out)
    }

    #[test]
    fn arithmetic_and_stack() {
        assert_eq!(ev("{ add 2 mul }", &[1.0, 2.0], 1), Some(vec![6.0]));
        assert_eq!(ev("{ 3 1 roll }", &[1.0, 2.0, 3.0], 3), Some(vec![3.0, 1.0, 2.0]));
        assert_eq!(ev("{ 3 -1 roll }", &[1.0, 2.0, 3.0], 3), Some(vec![2.0, 3.0, 1.0]));
        assert_eq!(ev("{ 2 copy add }", &[1.0, 2.0], 3), Some(vec![1.0, 2.0, 3.0]));
        assert_eq!(ev("{ 1 index }", &[5.0, 7.0], 3), Some(vec![5.0, 7.0, 5.0]));
        assert_eq!(ev("{ dup 0 gt { 2 mul } { neg } ifelse }", &[-3.0], 1), Some(vec![3.0]));
        assert_eq!(ev("{ dup 0 gt { 2 mul } if }", &[4.0], 1), Some(vec![8.0]));
        assert_eq!(ev("{ pop 7 2 idiv 7 2 mod 7 2 div }", &[0.0], 3), Some(vec![3.0, 1.0, 3.5]));
        assert_eq!(ev("{ pop 90 sin 180 cos 1 1 atan }", &[0.0], 3), Some(vec![1.0, -1.0, 45.0]));
        assert_eq!(ev("{ pop 5 3 and 5 3 xor 1 4 bitshift }", &[0.0], 3), Some(vec![1.0, 6.0, 16.0]));
        assert_eq!(ev("{ pop true false or { 1 } { 2 } ifelse }", &[0.0], 1), Some(vec![1.0]));
    }

    #[test]
    fn failures_are_clean() {
        assert_eq!(ev("{ add add add }", &[1.0], 1), None);
        assert_eq!(ev("{ 1 { 2 } if }", &[1.0], 1), None);
        assert!(Program::parse(b"{ 1 2 ", 1, 1).is_none());
        assert!(Program::parse(b"{ { 1 } }", 1, 1).is_none());
        assert!(Program::parse(b"{ bogus }", 1, 1).is_none());
        // Stack overflow.
        let mut s = String::from("{ ");
        for _ in 0..40 {
            s.push_str("dup 2 copy 4 copy 8 copy ");
        }
        s.push('}');
        assert_eq!(ev(&s, &[1.0], 1), None);
    }
}
