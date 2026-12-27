//! Batch evaluation against the interpreter: every engine, every tier,
//! programs written by hand and at random.

use std::fmt::Write;

use crate::Program;
use crate::batch::TIERS;
use crate::exec::Scratch;
use crate::kern::Machine;

pub struct Rng(u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, a: f64, b: f64) -> f64 {
        a + self.unit() * (b - a)
    }
    fn of<'a>(&mut self, v: &[&'a str]) -> &'a str {
        v[self.below(v.len())]
    }
}

const ODD: [f64; 24] = [
    0.0,
    -0.0,
    1.0,
    -1.0,
    0.5,
    -0.5,
    2.0,
    3.0,
    90.0,
    -270.0,
    180.0,
    360.0,
    1e-320,
    1e300,
    -1e300,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NAN,
    2147483647.0,
    2147483648.0,
    -2147483648.0,
    -2147483649.0,
    4503599627370497.5,
    9007199254740993.0,
];

/// Coordinates of `n` points; `wild` ones include the odd values.
fn points(r: &mut Rng, n: usize, wild: bool) -> Vec<f64> {
    (0..n)
        .map(|_| match r.below(if wild { 8 } else { 5 }) {
            0 => r.range(-300.0, 300.0),
            1 => r.range(-40.0, 40.0).trunc(),
            2..5 => r.range(-2.0, 2.0),
            5 => r.range(-4e9, 4e9),
            _ => ODD[r.below(ODD.len())],
        })
        .collect()
}

fn same(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits() || a.is_nan() && b.is_nan()
}

/// Compares every engine and tier with the interpreter on `xs`: the first
/// difference, if any.
fn differs(src: &str, n_in: usize, n_out: usize, xs: &[f64]) -> Option<String> {
    let p = Program::parse(src.as_bytes(), n_in, n_out)?;
    let n = xs.len() / n_in;
    let mut want = vec![0.0; n * n_out];
    let ok = p.each(xs, &mut want);
    let mut s = Scratch::default();
    for m in Machine::all() {
        for tier in 0..TIERS.len() {
            let p = Program::parse(src.as_bytes(), n_in, n_out)?;
            let mut got = vec![7.0; n * n_out];
            let r = p.tiers(tier, xs.len() / p.n_in, m, xs, &mut got, &mut s);
            for i in 0..n {
                let (w, g) = (&want[i * n_out..][..n_out], &got[i * n_out..][..n_out]);
                if !w.iter().zip(g).all(|(a, b)| same(*a, *b)) {
                    return Some(format!("{m:?} tier {tier} at {:?} ({i} of {n}): want {w:?}, got {g:?}", &xs[i * n_in..][..n_in]));
                }
            }
            if r != ok {
                return Some(format!("{m:?} tier {tier}: returned {r}"));
            }
        }
    }
    None
}

/// The same, with panics as differences.
fn fails(src: &str, n_in: usize, n_out: usize, xs: &[f64]) -> Option<String> {
    std::panic::catch_unwind(|| differs(src, n_in, n_out, xs)).unwrap_or(Some("panic".into()))
}

/// Shows the smallest program found that still fails.
fn check(src: &str, n_in: usize, n_out: usize, xs: &[f64]) {
    assert!(Program::parse(src.as_bytes(), n_in, n_out).is_some(), "does not parse: {src}");
    let Some(mut why) = fails(src, n_in, n_out, xs) else { return };
    let mut t: Vec<&str> = src.split_whitespace().collect();
    let mut len = t.len() / 2;
    let mut size = t.len();
    while len > 0 {
        let mut i = 0;
        while i + len <= t.len() {
            let mut u = t.clone();
            u.drain(i..i + len);
            match fails(&u.join(" "), n_in, n_out, xs) {
                Some(w) => (t, why) = (u, w),
                None => i += len,
            }
        }
        // Brackets go in pairs.
        for i in (0..t.len()).rev() {
            if t.get(i) == Some(&"{") {
                let mut deep = 0;
                let end = t[i..].iter().position(|x| {
                    deep += (*x == "{") as i32 - (*x == "}") as i32;
                    deep == 0
                });
                if let Some(j) = end {
                    let mut u = t.clone();
                    u.remove(i + j);
                    u.remove(i);
                    if i + j < u.len() + 1 && u.get(i + j - 1).is_some_and(|x| x.starts_with("if")) {
                        u.remove(i + j - 1);
                    }
                    if let Some(w) = fails(&u.join(" "), n_in, n_out, xs) {
                        (t, why) = (u, w);
                    }
                }
            }
        }
        len = if len > 12 { len / 2 } else { len - 1 };
        // Again, as long as it helps.
        if len == 0 && t.len() < size {
            (size, len) = (t.len(), 12.min(t.len()));
        }
    }
    let s = t.join(" ");
    panic!("{n_in} -> {n_out}, {} points: {why}\n{}", xs.len() / n_in, s.chars().take(3000).collect::<String>());
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum T {
    I,
    R,
    B,
}

/// Writes programs that are well typed most of the time.
struct Gen<'a> {
    r: &'a mut Rng,
    s: String,
    st: Vec<T>,
    /// Percentage of careless operations.
    wild: usize,
}

impl Gen<'_> {
    fn put(&mut self, t: &str) {
        self.s.push_str(t);
        self.s.push(' ');
    }

    fn int(&mut self) -> String {
        let r = &mut self.r;
        match r.below(12) {
            0 => r.of(&["0", "1", "-1", "2", "31", "-2147483648", "2147483647", "65535", "32768"]).into(),
            1 => (r.next() as i32).to_string(),
            2 | 3 => (1 << r.below(14)).to_string(),
            4 => (r.next() as i32 >> 14).to_string(),
            _ => (r.below(40) as i32 - 12).to_string(),
        }
    }

    fn real(&mut self) -> String {
        let r = &mut self.r;
        match r.below(10) {
            0 => r.of(&["0.0", "-0.0", "1.0", "-1.0", "90.0", "1e10", "3e9", "360.0", "1e-300", "4.0", "17.0"]).into(),
            1 => format!("{:.1}", r.range(-300.0, 300.0)),
            _ => format!("{:.4}", r.range(-3.0, 3.0)),
        }
    }

    fn push(&mut self, t: T) {
        let c = match t {
            T::I => self.int(),
            T::R => self.real(),
            T::B => self.r.of(&["true", "false"]).into(),
        };
        self.put(&c);
        self.st.push(t);
    }

    fn step(&mut self, nest: usize) {
        if self.r.below(1000) < self.wild {
            let t = self.r.of(&["pop", "add", "and", "not", "mod", "idiv", "sqrt", "exch", "3 1 roll", "bitshift", "2 index", "eq", "copy", "index"]);
            self.put(t);
            return;
        }
        let n = self.st.len();
        let k = self.r.below(100);
        if n < 2 || (k < 14 && n < 12) {
            let t = [T::I, T::R, T::R, T::I, T::I, T::B][self.r.below(6)];
            self.push(t);
            return;
        }
        if k < 22 && n < 12 {
            let i = self.r.below(n);
            let t = self.st[n - 1 - i];
            if i == 0 && self.r.chance(60) {
                self.put("dup");
            } else {
                self.put(&format!("{i} index"));
            }
            self.st.push(t);
            return;
        }
        if k < 26 && n < 10 {
            let i = 1 + self.r.below(n.min(4));
            self.put(&format!("{i} copy"));
            self.st.extend_from_within(n - i..);
            return;
        }
        if k < 34 {
            let i = 1 + self.r.below(n.min(5));
            let j = self.r.below(2 * i + 1) as i32 - i as i32;
            self.put(&format!("{i} {j} roll"));
            self.st[n - i..].rotate_right(j.rem_euclid(i as i32) as usize);
            return;
        }
        if k < 38 {
            self.put("pop");
            self.st.pop();
            return;
        }
        if k < 42 {
            self.put("exch");
            self.st.swap(n - 1, n - 2);
            return;
        }
        let (a, b) = (self.st[n - 2], self.st[n - 1]);
        if b == T::B {
            if nest > 0 && self.r.chance(70) {
                return self.cond(nest);
            }
            if a == T::B && self.r.chance(60) {
                let t = self.r.of(&["and", "or", "xor", "eq", "ne"]);
                self.put(t);
                self.st.pop();
            } else if self.r.chance(50) {
                self.put("not");
            } else {
                self.put("pop");
                self.st.pop();
            }
            return;
        }
        if a == T::B || k < 62 {
            // One operand.
            let u = if b == T::I {
                self.r.of(&["neg", "abs", "cvi", "cvr", "not", "floor", "round", "sqrt", "sin", "3 bitshift", "-2 bitshift", "7 mod", "12 idiv", "255 and", "-9 mod", "cos"])
            } else {
                self.r.of(&["neg", "abs", "cvi", "cvi", "cvr", "floor", "ceiling", "round", "truncate", "sqrt", "sin", "cos", "ln", "log", "neg", "360 mod", "3 idiv"])
            };
            self.put(u);
            let last = u.split(' ').next_back().unwrap_or(u);
            let keep = matches!(last, "neg" | "abs" | "floor" | "ceiling" | "round" | "truncate");
            self.st[n - 1] = match last {
                _ if keep => b,
                "cvi" | "not" | "bitshift" | "mod" | "idiv" | "and" => T::I,
                _ => T::R,
            };
            return;
        }
        self.st.truncate(n - 2);
        if k < 72 {
            let t = self.r.of(&["eq", "ne", "lt", "le", "gt", "ge", "lt", "gt"]);
            self.put(t);
            self.st.push(T::B);
        } else if a == T::I && b == T::I && k < 86 {
            let t = self.r.of(&["and", "or", "xor", "bitshift", "mod", "idiv", "mod", "xor"]);
            self.put(t);
            self.st.push(T::I);
        } else {
            let t = self.r.of(&["add", "sub", "mul", "add", "sub", "mul", "add", "sub", "mul", "div", "atan", "exp", "mod", "idiv"]);
            self.put(t);
            let t = match t {
                "div" | "atan" | "exp" => T::R,
                "mod" | "idiv" => T::I,
                _ if a == T::I && b == T::I => T::I,
                _ => T::R,
            };
            self.st.push(t);
        }
    }

    fn arm(&mut self, nest: usize, want: &[T]) {
        self.put("{");
        for _ in 0..self.r.below(8) {
            self.step(nest - 1);
        }
        // The arms must leave the same stack, except by mistake.
        if self.r.below(1000) >= self.wild {
            while self.st.len() > want.len() {
                self.put("pop");
                self.st.pop();
            }
            for t in &want[self.st.len()..] {
                self.push(*t);
            }
            for (i, w) in want.iter().enumerate().rev() {
                if self.st[i] != *w && self.r.chance(90) {
                    let d = want.len() - i;
                    self.put(&format!("{d} -1 roll pop"));
                    self.st.remove(i);
                    self.push(*w);
                    self.put(&format!("{d} 1 roll"));
                    self.st.rotate_right(0);
                    let t = self.st.pop().unwrap_or(*w);
                    self.st.insert(i, t);
                }
            }
        }
        self.put("}");
    }

    fn cond(&mut self, nest: usize) {
        self.st.pop();
        let before = self.st.clone();
        self.arm(nest, &before);
        if self.r.chance(50) {
            self.put("if");
            self.st = before;
        } else {
            let after = self.st.clone();
            self.st = before;
            self.arm(nest, &after);
            self.put("ifelse");
            self.st = after;
        }
    }

    /// Something of a loop: the same conditional many times over.
    fn repeat(&mut self, times: usize) {
        let kinds = 1 + self.r.below(3);
        let before = self.st.clone();
        let mut texts = Vec::new();
        let start = std::mem::take(&mut self.s);
        for _ in 0..kinds {
            self.st = before.clone();
            for _ in 0..self.r.below(3) {
                self.step(0);
            }
            while self.st.len() < before.len() {
                self.push(T::R);
            }
            let n = self.st.len();
            match self.st.last() {
                Some(T::B) => {}
                Some(_) => {
                    let c = if self.r.chance(50) { self.real() } else { self.int() };
                    let o = self.r.of(&["lt", "gt", "le", "ne", "ge"]);
                    self.put(&format!("dup {c} {o}"));
                    self.st.push(T::B);
                }
                None => self.push(T::B),
            }
            let _ = n;
            self.cond(2);
            while self.st.len() > before.len() {
                self.put("pop");
                self.st.pop();
            }
            texts.push(std::mem::take(&mut self.s));
        }
        self.s = start;
        // One after another, or in any order.
        let order = self.r.chance(60);
        for i in 0..times * kinds {
            let k = if order { i % kinds } else { self.r.below(kinds) };
            self.s.push_str(&texts[k]);
        }
    }
}

fn random(r: &mut Rng, wild: usize, loops: bool) -> (String, usize, usize) {
    let n_in = 1 + r.below(3);
    let n_out = 1 + r.below(3);
    let len = 3 + r.below(40);
    let mut g = Gen { r, s: String::from("{ "), st: vec![T::R; n_in], wild };
    for _ in 0..len {
        g.step(3);
    }
    if loops {
        while g.st.len() < 2 {
            g.push(T::R);
        }
        let times = 30 + g.r.below(200);
        g.repeat(times);
        for _ in 0..g.r.below(12) {
            g.step(2);
        }
    }
    while g.st.len() < n_out {
        g.push(T::R);
    }
    g.put("}");
    (g.s, n_in, n_out)
}

/// The number of random cases: `H1_PS_CASES` times the usual.
fn times(n: usize) -> usize {
    n * std::env::var("H1_PS_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(1)
}

fn seed() -> u64 {
    std::env::var("H1_PS_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(1)
}

#[test]
fn random_programs() {
    let mut r = Rng(seed());
    for i in 0..times(3000) {
        let (src, n_in, n_out) = random(&mut r, if i % 4 == 0 { 30 } else { 2 }, false);
        let n = 60 + r.below(500);
        let xs = points(&mut r, n * n_in, i % 3 == 0);
        check(&src, n_in, n_out, &xs);
    }
}

#[test]
fn random_loops() {
    let mut r = Rng(seed() ^ 0x55);
    for i in 0..times(500) {
        let (src, n_in, n_out) = random(&mut r, 1, true);
        let n = 60 + r.below(500);
        let xs = points(&mut r, n * n_in, i % 3 == 0);
        check(&src, n_in, n_out, &xs);
    }
}

fn unroll(head: &str, body: &str, times: usize, tail: &str) -> String {
    let mut s = String::from(head);
    for i in 0..times {
        // Constants may depend on the iteration.
        s.push_str(&body.replace("$i", &i.to_string()));
        s.push('\n');
    }
    s + tail
}

#[test]
fn by_hand() {
    let mut r = Rng(9);
    let short = [
        "{ add }",
        "{ pop }",
        "{ }",
        "{ 2 copy }",
        "{ cvi exch cvi mod }",
        "{ cvi exch cvi idiv }",
        "{ mod }",
        "{ idiv }",
        "{ cvi exch cvi mul }",
        "{ cvi exch cvi mul cvi }",
        "{ cvi exch cvi add 1000000000 add }",
        "{ cvi exch cvi mul 10 mod }",
        "{ cvi exch cvi 2147483647 add mul 10 idiv }",
        "{ cvi neg exch cvi neg mul neg }",
        "{ cvi abs exch cvi abs bitshift }",
        "{ 0 lt { cvi } if 0 mul }",
        "{ 0 lt { cvi } if neg 1 exch div }",
        "{ 0 lt { cvi } if 0.5 add 1 exch div }",
        "{ 0 lt { cvi } { 1 add } ifelse dup mul cvi 7 mod }",
        "{ 0 lt { true } if pop 1 }",
        "{ 0 lt { true } if }",
        "{ 0 lt { pop 1 2 } if }",
        "{ 0 lt { pop } if }",
        "{ 0 lt { 1 0 idiv pop } if }",
        "{ 0 lt { pop true } if 0 lt }",
        "{ 0 lt { add } if }",
        "{ 0 eq { 0 } { 1 } ifelse 0 eq { sin } { cos } ifelse }",
        "{ gt { 1 } { 2 } ifelse dup 1 eq { pop 5 } if }",
        "{ 1 exch dup 1 gt { pop pop 3 } { 0 lt { 4 add } if } ifelse }",
        "{ cvi 2 copy pop cvi 3 index pop bitshift }",
        "{ -2147483648 exch cvi idiv exch cvi -1 mod add }",
        "{ cvi 2147483647 and exch cvi 1 and mul 2147483647 sub }",
        "{ atan 360 mod }",
        "{ round exch round eq }",
        "{ floor exch ceiling sub -0.0 mul 1 exch div }",
        "{ sin exch cos exp }",
        "{ sub neg abs neg 3 sub }",
        "{ sub abs exch }",
    ];
    for s in short {
        for n_out in 1..=2 {
            let wild = points(&mut r, 1200, true);
            check(s, 2, n_out, &wild);
            let tame = points(&mut r, 1200, false);
            check(s, 2, n_out, &tame);
        }
    }
    let loops = [
        // Escapes, converges, or neither, with a counter.
        ("{ 0 0 0 ", "2 copy dup mul exch dup mul add 4 lt { 2 copy mul 2 mul 3 1 roll dup mul exch dup mul exch sub 4 index add exch 3 index add 3 -1 roll 1 add 3 1 roll } if", " }"),
        // Another conditional in between, that keeps changing the state to the same value.
        ("{ 0 0 0 ", "2 copy dup mul exch dup mul add 4 lt { 2 copy mul 2 mul 3 1 roll dup mul exch dup mul exch sub 4 index add exch 3 index add 3 -1 roll 1 add 3 1 roll } if 2 copy 31 mul sin exch 31 mul sin mul 0.8 gt { exch pop 100 exch } if", " }"),
        // Counters that overflow, that are not integers, that lose bits.
        ("{ 2147483600 exch ", "dup 1 lt { .5 mul .25 add exch 1 add exch } if", " }"),
        ("{ 9007199254740900 exch ", "dup 1 lt { .5 mul .25 add exch 1 add exch } if", " }"),
        ("{ -0.0 exch ", "dup 1 lt { .5 mul .25 add exch -0.0 add exch } if", " exch 1 exch div }"),
        ("{ 0.0 exch ", "dup 1 lt { .5 mul .25 add exch .1 add exch } if", " }"),
        ("{ 5.0 exch ", "dup 1 lt { .5 mul .25 add exch 3 sub exch } if", " }"),
        ("{ 7 exch ", "dup 1 lt { .5 mul .25 add exch 1000000 sub exch } if", " }"),
        ("{ cvr exch ", "dup 1 lt { .5 mul .25 add exch 1 add exch } if", " }"),
        // Integers with short and long cycles.
        ("{ cvi abs 1000 mod exch cvi abs 1000 mod ", "dup 3 ne { dup mul 1 index add 97 mod } if", " }"),
        ("{ cvi abs 10 mod exch cvi ", "dup 5000 lt { 7 mul 1 index add 1009 mod } { 5000 sub } ifelse", " }"),
        // The arm that does nothing is the first one.
        ("{ 0 exch ", "dup 1 ge { } { dup mul 2 index add exch 1 add exch } ifelse", " }"),
        ("{ 0 exch ", "dup 1 lt { dup mul 2 index add exch 1 add exch } { } ifelse dup abs .01 lt { } { .9 mul } ifelse", " }"),
        // The same condition, different things to do; other conditions; and
        // something that fails outside the arms, only once.
        ("{ 0 exch ", "dup 4 lt { dup mul $i 7 mod .1 mul add } if", " }"),
        ("{ 0 exch ", "dup 4 lt { dup mul .3$i add exch 1 add exch } if dup $i 5 mod gt { 1 sub } if", " }"),
        ("{ 0 exch ", "1 $i 40 sub 4 index cvi add idiv pop dup 1 lt { dup mul 1.$i mul .1 add } if", " }"),
        // No conditional in some segment; the depth changes inside a period.
        ("{ ", "dup 0 gt { 0.5 mul dup } { 0.25 add 1 } ifelse 1 gt { 1 sub } if", " }"),
        ("{ 0 ", "exch dup 0 lt { 1 add } { 1 sub } ifelse exch 1 add dup 50 gt { pop 0 } if", " }"),
        // Booleans in the state.
        ("{ 0 lt exch ", "1 index { neg exch not exch } { 1.5 mul dup 9 gt { pop 1 } if exch not exch } ifelse", " exch }"),
        // Constants that depend on the iteration.
        ("{ 0 exch ", "dup 4 lt { dup mul 3 index 0.$i mul add exch 1 add exch } if", " }"),
        ("{ 0 exch ", "dup 4 lt { dup mul .3 sub exch $i add exch } if", " }"),
        // Fails for some points along the way.
        ("{ cvi exch cvi ", "2 copy idiv 1 add 1000 mod exch", " }"),
        ("{ cvi exch cvi ", "dup 3 gt { exch 1 sub exch 1 index 0 eq { 1 0 idiv pop } if } if", " }"),
        ("{ cvi exch cvi ", "2 copy gt { exch } if 1 index 2 mul exch", " }"),
    ];
    for (a, b, c) in loops {
        for times in [47, 48, 100, 611, 1000] {
            let s = unroll(a, b, times, c);
            for wild in [false, true] {
                let xs = points(&mut r, 1500, wild);
                check(&s, 2, 2, &xs);
            }
        }
    }
}

/// Integer code that fits narrow lanes, with many moduli and shapes.
#[test]
fn modular() {
    let mut r = Rng(seed() ^ 77);
    for _ in 0..times(150) {
        let kinds = 1 + r.below(2);
        let mods: Vec<usize> = (0..kinds)
            .map(|_| match r.below(6) {
                0 => 1 << (2 + r.below(14)),
                1 => 2 + r.below(60),
                2 => 2 + r.below(46000),
                _ => (3 + r.below(14000)) | 1,
            })
            .collect();
        let mut s = String::from("{ ");
        let first = mods[0];
        let _ = write!(s, "cvi abs {first} mod exch cvi abs {first} mod ");
        for i in 0..20 + r.below(400) {
            let m = mods[i * kinds / 420 % kinds];
            let (k, c) = (r.below(m), r.below(m));
            let mul = match r.below(4) {
                0 => "dup dup mul".to_string(),
                1 => format!("dup {k} mul"),
                2 => format!("dup {k} add {k} mul"),
                _ => format!("dup 3 mul {k} sub"),
            };
            let mix = if m.is_power_of_two() { r.of(&["xor", "add", "or", "and", "sub"]) } else { r.of(&["add", "add", "sub", "xor", "add"]) };
            let red = if m.is_power_of_two() && r.chance(50) { format!("{} and", m - 1) } else { format!("{m} mod") };
            let _ = writeln!(s, "{mul} {c} add 3 -1 roll {mix} {red}");
        }
        s.push('}');
        let n = 100 + r.below(4000);
        let xs: Vec<f64> = (0..2 * n).map(|_| r.range(-10.0, 70000.0)).collect();
        check(&s, 2, 2, &xs);
    }
}

/// Comparisons of sines against values that some of the points hit exactly.
#[test]
fn estimates() {
    let mut r = Rng(seed() ^ 99);
    let shapes = [
        "{ 2 copy sin exch sin mul $c $o { 1 } { 2 } ifelse }",
        "{ 2 copy 31234 mul sin exch 31234 mul cos mul $c $o { 1 } { 2 } ifelse }",
        "{ 2 copy sin exch cos .3 mul sub $c $o }",
        "{ 2 copy sin exch cos sub abs 1 exch sub $c exch $o }",
        "{ 2 copy sin exch cos $o }",
        "{ 2 copy sin dup mul exch cos dup mul add $c $o }",
        "{ 2 copy sin 1e12 mul exch add $c $o }",
        "{ 2 copy pop sin neg $c $o { pop 3 } if }",
        "{ 2 copy pop dup 0 gt { sin 2 mul $c $o } { cos $c $o } ifelse }",
        "{ 1000 mul cvi exch 2 copy sin exch 30 mul sin mul $c $o }",
        "{ 2 copy lt { dup sin .5 mul .5 add $c $o { exch } if } if }",
        "{ 1e14 mul exch 1e9 mul exch 2 copy sin exch cos mul $c $o }",
    ];
    for shape in shapes {
        for _ in 0..times(12) {
            // The value of what precedes the threshold at some point.
            let mut xs = points(&mut r, 500, false);
            for i in 0..100 {
                xs[2 * i] = (r.below(49) as f64 - 24.0) * 15.0;
                xs[2 * i + 1] = (r.below(49) as f64 - 24.0) * 15.0;
            }
            let at = r.below(200);
            let mut c = match r.below(4) {
                0 => r.of(&["0", "0.0", "1", ".5", "-1", "0.25", "-.5"]).to_string(),
                _ => {
                    let cut = shape.find("$c").or(shape.find("$o")).unwrap_or(0);
                    let part = &shape[..cut];
                    let open = part.matches('{').count() - part.matches('}').count();
                    let p = format!("{part}{}", if open == 1 { "}" } else { "0 } { 0 } ifelse }" });
                    let mut y = [0.0];
                    if let Some(p) = Program::parse(p.as_bytes(), 2, 1) {
                        p.eval(&xs[2 * at..][..2], &mut y);
                    }
                    format!("{:?}", y[0])
                }
            };
            if c.contains('e') {
                c = "0.1".into();
            }
            // And its neighbours.
            for i in 200..250 {
                let k = 2 * at + i % 2;
                let x = xs[k];
                xs[2 * i] = xs[2 * at];
                xs[2 * i + 1] = xs[2 * at + 1];
                xs[2 * i + i % 2] = f64::from_bits((x.to_bits() as i64 + i as i64 / 2 - 112) as u64);
            }
            let o = r.of(&["lt", "le", "gt", "ge", "eq", "ne"]);
            check(&shape.replace("$c", &c).replace("$o", o), 2, 1, &xs);
        }
    }
}

/// The three kinds of heavy page: a map iterated until it escapes, the same
/// with a trap, and rounds of modular arithmetic; each step spelled in one
/// of several ways.
#[test]
fn heavy() {
    let mut r = Rng(seed() ^ 1234);
    for case in 0..times(12) {
        let (k, l) = (format!("{:.3}", r.range(0.5, 2.1)), format!("{:.2}", r.range(3.0, 5.0)));
        let trap = format!("{:.1}", r.range(-1.0, 1.0));
        let abs = r.of(&["", "abs "]);
        let steps: Vec<String> = [
            "2 copy dup mul exch dup mul add $l lt { 2 copy mul $k mul $a3 1 roll dup mul exch dup mul exch sub 4 index add exch 3 index add 3 -1 roll 1 add 3 1 roll } if",
            "2 copy dup exch mul exch dup mul add $l lt { 2 copy exch mul $k mul $a3 -2 roll dup mul 2 -1 roll dup mul exch sub 4 index add exch 3 index add 3 -1 roll -1 sub 3 -2 roll } if",
            "2 copy dup mul exch dup mul add $l ge not { 2 copy mul $k exch mul $a3 1 roll dup mul exch dup mul sub neg 4 index exch add exch 3 index add 3 2 roll 1 exch add 3 1 roll } if",
            "2 copy dup mul 2 1 roll 1 copy mul add $l exch gt { 2 copy mul $k mul $a3 1 roll dup mul exch dup mul exch sub 4 index add exch 3 index exch add 3 -1 roll 1 add 3 1 roll } if",
            "2 copy dup mul exch dup mul add $l ge { } { 2 copy mul $k mul $a3 1 roll dup mul exch dup mul exch sub 4 index add exch 3 index add 3 -1 roll 1 add 3 1 roll } ifelse",
        ]
        .iter()
        .map(|t| t.replace("$l", &l).replace("$k", &k).replace("$a", abs))
        .collect();
        let traps = [format!("2 copy 311 mul sin exch 311 mul sin mul {trap} gt {{ exch pop 100 exch }} if"), format!("1 index 311 mul sin 1 index 311 mul sin mul {trap} exch lt {{ exch pop 100 exch }} if")];
        let mut s = String::from("{ 0 0 0\n");
        let from = r.below(40);
        for i in 0..100 + r.below(1200) {
            s += &steps[r.below(steps.len())];
            s.push('\n');
            if case % 2 == 1 && i > from {
                s += &traps[r.below(2)];
                s.push('\n');
            }
        }
        s += "pop pop 3 1 roll pop pop dup 7 mod 7 div exch 255 div }";
        let xs: Vec<f64> = (0..1500).map(|i| if i % 2 == 0 { r.range(-2.0, 0.7) } else { r.range(-1.2, 1.2) }).collect();
        check(&s, 2, 2, &xs);
        let p = Program::parse(s.as_bytes(), 2, 2).map(|p| p.describe()).unwrap_or_default();
        assert!(p.contains(" loop "), "{p}");
    }
}

/// A step that takes the distance between two values, spelled each time in one of the ways that give
/// the same number to the last bit: the steps are still one loop.
#[test]
fn a_distance_spelled_any_way_is_one_loop() {
    let mut r = Rng(seed() ^ 4321);
    let ways = ["sub", "exch sub", "sub neg", "exch sub neg"];
    for _ in 0..times(12) {
        let (near, k) = (format!("{:.2}", r.range(0.5, 3.0)), format!("{:.3}", r.range(0.6, 0.95)));
        let mut s = String::from("{ 0 3 1 roll\n");
        for _ in 0..100 + r.below(500) {
            let (a, b) = (r.of(&ways), r.of(&ways));
            s += &format!("2 copy {a} abs {near} lt {{ 2 copy {b} abs 4 -1 roll add 0.5 mul 3 1 roll exch {k} mul 0.1 add exch }} if\n");
        }
        s += "pop }";
        for wild in [false, true] {
            let xs = points(&mut r, 1500, wild);
            check(&s, 2, 2, &xs);
        }
        let p = Program::parse(s.as_bytes(), 2, 2).map(|p| p.describe()).unwrap_or_default();
        assert!(p.contains(" loop ") && p.contains(" by 1 "), "{p}");
    }
}

/// The documents that the engine was measured with, when they are around.
#[test]
#[ignore]
fn files() {
    let mut r = Rng(seed());
    let n = times(1000);
    for f in std::env::var("H1_PS_FILES").unwrap_or_default().split(':').filter(|f| !f.is_empty()) {
        let src = std::fs::read(f).unwrap_or_default();
        for (lo, hi) in [(-1.2, 1.2), (0.0, 1000.0)] {
            let xs: Vec<f64> = (0..2 * n).map(|_| r.range(lo, hi)).collect();
            let (mut want, mut got) = (vec![0.0; 3 * n], vec![0.0; 3 * n]);
            let mut s = Scratch::default();
            for (i, m) in Machine::all().into_iter().enumerate() {
                // A new one, so that it compiles the plan for this machine.
                let p = Program::parse(&src, 2, 3).unwrap_or_else(|| panic!("{f}"));
                if i == 0 {
                    p.each(&xs, &mut want);
                }
                assert!(p.tiers(0, xs.len() / 2, m, &xs, &mut got, &mut s));
                assert!(want.iter().zip(&got).all(|(a, b)| same(*a, *b)), "{f} {m:?}");
            }
        }
    }
}

/// The public entry, from several threads, in pieces of any size.
#[test]
fn entry() {
    let mut r = Rng(5);
    let src = unroll("{ 0 3 1 roll ", "2 copy dup mul exch dup mul add 9 lt { 2 copy mul 3 1 roll dup mul exch dup mul sub 3 -1 roll 1 add 3 1 roll 0.4 add exch 0.1 sub exch 3 1 roll exch 3 -1 roll exch } if", 300, " }");
    for (src, n_in, n_out) in [("{ add }", 2, 1), ("{ }", 1, 1), ("{ 1 2 }", 0, 2), ("{ 1 0 idiv }", 0, 1), ("{ pop }", 1, 0), ("{ add }", 1, 0), ("{ 0 lt { pop } if }", 2, 1), (src.as_str(), 2, 3)] {
        let p = Program::parse(src.as_bytes(), n_in, n_out).expect("parses");
        std::thread::scope(|s| {
            for _ in 0..4 {
                let seed = r.next();
                let p = &p;
                s.spawn(move || {
                    let mut r = Rng(seed);
                    for _ in 0..40 {
                        let most = if r.chance(50) { 40 } else { 900 };
                        let n = r.below(most);
                        let xs = points(&mut r, n * n_in, false);
                        let wild = points(&mut r, n * n_in, true);
                        for xs in [&xs, &wild] {
                            let (mut want, mut got) = (vec![1.0; n * n_out], vec![2.0; n * n_out]);
                            let mut ok = true;
                            for i in 0..n {
                                ok &= p.eval(&xs[i * n_in..][..n_in], &mut want[i * n_out..][..n_out]);
                            }
                            let r = p.eval_many(xs, &mut got);
                            assert!(n_in == 0 || r == ok, "{src}");
                            assert!(want.iter().zip(&got).all(|(a, b)| same(*a, *b)), "{src}");
                        }
                    }
                });
            }
        });
    }
}

/// Programs made to waste time or memory.
#[test]
fn hostile() {
    let big = |head: &str, body: &str, n: usize, tail: &str| unroll(head, body, n, tail);
    let n = if cfg!(debug_assertions) { 20_000 } else { 200_000 };
    let cases = [
        big("{ ", "dup mul 1.0000$i add", n, "}"),
        big("{ ", "dup 0.$i gt { $i sub } { $i mul } ifelse", n, "}"),
        big("{ cvi ", "dup $i xor add 12345 mod", n, "}"),
        big("{ ", "dup", 250, "}"),
        big("{ ", "dup", 300, "}"),
        big("{ ", "dup dup mul exch pop 2 copy pop pop", n, "}"),
        // Every segment moves the bounds of an integer.
        big("{ cvi ", "dup 100 gt { $i add } if", n, "}"),
        big("{ ", &"dup sin 0.$i gt { 1 add } if ".repeat(3), n / 3, "}"),
        // One long arm; a deep nest; a wide stack.
        format!("{{ dup 0 gt {{ {} }} if }}", "dup mul 1 add ".repeat(n)),
        format!("{{ {} {} }}", "dup 0 gt { 1 sub ".repeat(60), "} if ".repeat(60)),
        format!("{{ {} {} }}", "dup 0 gt { 1 sub ".repeat(5000), "} if ".repeat(5000)),
        format!("{{ {} {} }}", "dup ".repeat(200), "add 200 1 roll 200 copy 200 { pop } if ".repeat(2000)),
        format!("{{ {} {} }}", "dup ".repeat(200), "dup 0 gt { 200 7 roll 1 add } if ".repeat(n / 20)),
        format!("{{ {} }}", "dup 0 gt { dup 1 gt { dup 2 gt { 3 sub } if } { 1 add } ifelse } { dup -1 lt { 7 add } if } ifelse ".repeat(n / 8)),
    ];
    let mut r = Rng(3);
    for (i, s) in cases.iter().enumerate() {
        let Some(p) = Program::parse(s.as_bytes(), 1, 1) else { continue };
        let xs = points(&mut r, 100, false);
        let (mut want, mut got) = (vec![0.0; 100], vec![0.0; 100]);
        let ok = p.each(&xs, &mut want);
        let t = std::time::Instant::now();
        let r = p.eval_many(&xs, &mut got);
        eprintln!("{i}: {} instructions, {:?}, {}", p.code.len(), t.elapsed(), p.describe().chars().take(150).collect::<String>());
        assert_eq!(r, ok);
        assert!(want.iter().zip(&got).all(|(a, b)| same(*a, *b)), "case {i}");
    }
}

/// One program from the environment, for debugging.
#[test]
#[ignore]
fn one() {
    let Ok(src) = std::env::var("H1_PS_SRC") else { return };
    let v = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(1);
    let (i, o) = (v("H1_PS_IN"), v("H1_PS_OUT"));
    let mut r = Rng(seed());
    let xs = points(&mut r, i * 1000, true);
    if let Some(e) = differs(&src, i, o, &xs) {
        panic!("{e}");
    }
}
