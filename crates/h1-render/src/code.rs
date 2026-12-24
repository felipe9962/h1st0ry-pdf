//! Content streams as compact code.
//!
//! A piece of a content stream is turned into operators and operands that need no more reading:
//! numbers are parsed, strings unescaped, names made once. Any thread can do it for any piece, without
//! knowing what comes before it: it starts at the first white space, as if that were between two
//! tokens, and notes where its first operators end. Whoever runs the stream in order reads on from the
//! piece before, as usual, until it stands on one of those places; from there on the code is what it
//! would have read (see `Interp::feed_code`). If it never does, the code is of no use, and nothing is
//! lost but the time.

use h1_core::lexer::{Parser, is_delim, is_regular, is_ws};
use h1_core::object::{Name, Object};

/// Operands kept for an operator: no operator takes more, and hostile streams may never use one.
pub const MAX_OPERANDS: usize = 4096;
/// Places noted for falling in step.
pub const SYNCS: usize = 64;
/// Operators in a part of a run that builds a path.
pub const PART: u32 = 4096;

/// In an operator word: all its operands are numbers.
pub const NUMERIC: u32 = 1 << 31;
/// Operands from this value on are not numbers (no number parses to a NaN).
pub const REF: u64 = 0xFFF8 << 48;
const KIND_STR: u64 = 0;
const KIND_OBJ: u64 = 1;
const KIND_WORD: u64 = 2;
const KIND_ARR: u64 = 3;

macro_rules! operators {
    ($($name:ident = $kw:literal),* $(,)?) => {
        #[repr(u8)]
        #[derive(Clone, Copy)]
        #[allow(clippy::upper_case_acronyms, non_camel_case_types)]
        enum Op { Other = 0, $($name),* }
        /// Operator numbers; zero is any other word.
        pub mod op {
            $(pub const $name: u8 = super::Op::$name as u8;)*
        }
        /// The word of each operator number.
        pub static KEYWORDS: &[&[u8]] = &[b"", $($kw),*];
        fn slow_opcode(kw: &[u8]) -> u8 {
            match kw {
                $($kw => Op::$name as u8,)*
                _ => Op::Other as u8,
            }
        }
    };
}

operators! {
    SAVE = b"q", RESTORE = b"Q", CM = b"cm", WIDTH = b"w", CAP = b"J", JOIN = b"j", MITER = b"M", DASH = b"d",
    INTENT = b"ri", FLAT = b"i", GS = b"gs",
    MOVE = b"m", LINE = b"l", CURVE = b"c", CURVE_V = b"v", CURVE_Y = b"y", CLOSE = b"h", RECT = b"re",
    STROKE = b"S", CLOSE_STROKE = b"s", FILL = b"f", FILL_OLD = b"F", EO_FILL = b"f*", FILL_STROKE = b"B",
    EO_FILL_STROKE = b"B*", CLOSE_FILL_STROKE = b"b", CLOSE_EO_FILL_STROKE = b"b*", END_PATH = b"n",
    CLIP = b"W", EO_CLIP = b"W*",
    GRAY = b"g", GRAY_S = b"G", RGB = b"rg", RGB_S = b"RG", CMYK = b"k", CMYK_S = b"K", CS = b"cs", CS_S = b"CS",
    SC = b"sc", SCN = b"scn", SC_S = b"SC", SCN_S = b"SCN",
    DO = b"Do", SHADE = b"sh", INLINE = b"BI",
    BMC = b"BMC", BDC = b"BDC", EMC = b"EMC", MP = b"MP", DP = b"DP", BX = b"BX", EX = b"EX",
    BT = b"BT", ET = b"ET", TC = b"Tc", TW = b"Tw", TZ = b"Tz", TL = b"TL", TS = b"Ts", TR = b"Tr", TF = b"Tf",
    TD = b"Td", TD_L = b"TD", TM = b"Tm", T_STAR = b"T*", TJ = b"Tj", TJ_A = b"TJ", QUOTE = b"'", DQUOTE = b"\"",
    D0 = b"d0", D1 = b"d1",
}

/// Operators of one and two characters, by `c0 | c1 << 7`.
const fn build_short() -> [u8; 1 << 14] {
    let mut t = [0u8; 1 << 14];
    let mut i = 1;
    while i < KEYWORDS.len() {
        let k = KEYWORDS[i];
        if k.len() == 1 {
            t[k[0] as usize] = i as u8;
        } else if k.len() == 2 {
            t[k[0] as usize | (k[1] as usize) << 7] = i as u8;
        }
        i += 1;
    }
    t
}
static SHORT: [u8; 1 << 14] = build_short();

#[inline(always)]
fn opcode(kw: &[u8]) -> u8 {
    match *kw {
        [a] if a < 128 => SHORT[a as usize],
        [a, b] if a < 128 && b < 128 && b != 0 => SHORT[a as usize | (b as usize) << 7],
        _ => slow_opcode(kw),
    }
}

static POW10: [f64; 20] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19,
];

static POW10_INT: [u64; 9] = [1, 10, 100, 1_000, 10_000, 100_000, 1_000_000, 10_000_000, 100_000_000];

/// The digits that eight characters begin with (the first one in the low byte of `w`): how many
/// there are, and the number they write.
#[inline(always)]
fn digits8(w: u64) -> (u64, usize) {
    let x = w ^ 0x3030_3030_3030_3030;
    // The high bit of each byte that is no digit; right up to the first of them, which is what counts.
    let other = (x.wrapping_add(0x7676_7676_7676_7676) | x) & 0x8080_8080_8080_8080;
    let k = (other.trailing_zeros() / 8) as usize;
    if k == 0 {
        return (0, 0);
    }
    // Zeros before the digits, then pairs, fours and all eight.
    let v = x << (64 - 8 * k);
    let v = v.wrapping_mul(2561) >> 8;
    let v = (v & 0x00FF_00FF_00FF_00FF).wrapping_mul(6_553_601) >> 16;
    let v = (v & 0x0000_FFFF_0000_FFFF).wrapping_mul(42_949_672_960_001) >> 32;
    (v, k)
}

/// The number that starts at `*p` (a digit, a sign or a dot), and whether it is written as an integer.
/// Always moves past the whole token: whatever is glued to the number ("1.5.3", "12abc") is dropped.
#[inline(always)]
pub fn number(d: &[u8], p: &mut usize) -> (f64, bool) {
    // What nearly all numbers are: at most a sign, fewer than eight digits, and fewer than eight more
    // after a dot. Eight characters at a time.
    if let Some(head) = d.get(*p..*p + 19) {
        let neg = head[0] == b'-';
        let mut j = neg as usize;
        let (a, ka) = digits8(u64::from_le_bytes(head[j..j + 8].try_into().unwrap()));
        if ka < 8 {
            j += ka;
            if head[j] == b'.' {
                let (b, kb) = digits8(u64::from_le_bytes(head[j + 1..j + 9].try_into().unwrap()));
                j += 1 + kb;
                if kb < 8 && ka + kb > 0 && !is_regular(head[j]) {
                    *p += j;
                    let mut v = (a * POW10_INT[kb] + b) as f64;
                    if kb > 0 {
                        v /= POW10[kb];
                    }
                    return (if neg { -v } else { v }, false);
                }
            } else if ka > 0 && !is_regular(head[j]) {
                *p += j;
                let v = a as f64;
                return (if neg { -v } else { v }, true);
            }
        }
    }
    number_slow(d, p)
}

/// [`number`] for any number, one character at a time.
fn number_slow(d: &[u8], p: &mut usize) -> (f64, bool) {
    let n = d.len();
    let mut i = *p;
    let mut neg = false;
    while i < n && (d[i] == b'-' || d[i] == b'+') {
        neg ^= d[i] == b'-';
        i += 1;
    }
    let mut int: u64 = 0;
    let mut digits = 0u32;
    let mut overflow = 0i32;
    while i < n && d[i].wrapping_sub(b'0') < 10 {
        if digits < 18 {
            int = int * 10 + (d[i] - b'0') as u64;
            digits += 1;
        } else {
            overflow += 1;
        }
        i += 1;
    }
    let mut real = false;
    let mut frac = 0usize;
    if i < n && d[i] == b'.' {
        real = true;
        i += 1;
        while i < n && d[i].wrapping_sub(b'0') < 10 {
            if digits < 18 {
                int = int * 10 + (d[i] - b'0') as u64;
                digits += 1;
                frac += 1;
            }
            i += 1;
        }
    }
    while i < n && is_regular(d[i]) {
        i += 1;
    }
    *p = i;
    let mut v = int as f64;
    if frac > 0 {
        v /= POW10[frac];
    }
    if overflow > 0 {
        v *= 10f64.powi(overflow);
    }
    (if neg { -v } else { v }, !real && overflow == 0)
}

/// A place in the code: an operator, and where its operands start.
pub type Pos = (u32, u32);

/// What an operator is to someone who runs the code out of order (see [`Code::stretches`]).
const HARD: u8 = 0;
const BUILD: u8 = 1;
const PAINT: u8 = 2;
const TEXT_BEGIN: u8 = 3;
const TEXT_END: u8 = 4;
const TEXT: u8 = 5;
const STATE: u8 = 6;

const fn set(mut t: [u8; 256], ops: &[u8], kind: u8) -> [u8; 256] {
    let mut i = 0;
    while i < ops.len() {
        t[ops[i] as usize] = kind;
        i += 1;
    }
    t
}

const fn build_kinds() -> [u8; 256] {
    let t = [HARD; 256];
    let t = set(t, &[op::MOVE, op::LINE, op::CURVE, op::CURVE_V, op::CURVE_Y, op::CLOSE, op::RECT], BUILD);
    let t = set(t, 
        &[
            op::STROKE,
            op::CLOSE_STROKE,
            op::FILL,
            op::FILL_OLD,
            op::EO_FILL,
            op::FILL_STROKE,
            op::EO_FILL_STROKE,
            op::CLOSE_FILL_STROKE,
            op::CLOSE_EO_FILL_STROKE,
            op::END_PATH,
        ],
        PAINT,
    );
    let t = set(t, &[op::BT], TEXT_BEGIN);
    let t = set(t, &[op::ET], TEXT_END);
    let t = set(t, &[op::TD, op::TM, op::T_STAR, op::TJ, op::TJ_A, op::QUOTE], TEXT);
    let t = set(t, 
        &[
            op::SAVE,
            op::RESTORE,
            op::CM,
            op::WIDTH,
            op::CAP,
            op::JOIN,
            op::MITER,
            op::DASH,
            op::INTENT,
            op::FLAT,
            op::GS,
            op::GRAY,
            op::GRAY_S,
            op::RGB,
            op::RGB_S,
            op::CMYK,
            op::CMYK_S,
            op::CS,
            op::CS_S,
            op::SC,
            op::SCN,
            op::SC_S,
            op::SCN_S,
            op::TC,
            op::TW,
            op::TZ,
            op::TL,
            op::TF,
            op::TS,
            op::BMC,
            op::BDC,
            op::EMC,
            op::MP,
            op::DP,
            op::BX,
            op::EX,
        ],
        STATE,
    );
    t
}
/// The kind of every operator. Those that only build a path, paint it or show text leave the graphics
/// state as it was; those of `STATE` change it and need nothing but it; the rest (clips, forms,
/// images, shadings, text modes, words that are no operator) are `HARD`: they are run in order.
static KINDS: [u8; 256] = build_kinds();

/// The operands each operator that builds a path takes.
static TAKES: [u8; 256] = {
    let t = [0; 256];
    let t = set(t, &[op::MOVE, op::LINE], 2);
    let t = set(t, &[op::CURVE_V, op::CURVE_Y, op::RECT], 4);
    set(t, &[op::CURVE], 6)
};

/// A run of operators with none of the `HARD` kind in it, and where it can be cut: where there is
/// no path and no text object is open, which is right after a path is painted or a text object ends.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stretch {
    /// The first and the last cut of each kind: [`Stretch::SURE`] ones, those that are cuts if there
    /// was no path where the stretch begins, and those that are if no text object was open there.
    pub cuts: [[Option<Pos>; 2]; 3],
    /// Where it ends: at the operator that has to be run in order, or at the end of the code.
    pub end: Pos,
}

impl Stretch {
    pub const SURE: usize = 0;
    pub const IF_NO_PATH: usize = 1;
    pub const IF_NO_TEXT: usize = 2;

    /// The first and the last place to cut, given what is known where the stretch begins.
    pub fn ends(&self, no_path: bool, no_text: bool) -> Option<(Pos, Pos)> {
        let ok = [true, no_path, no_text];
        let of = |i: usize| (0..3).filter(|&k| ok[k]).filter_map(move |k| self.cuts[k][i]);
        Some((of(0).min()?, of(1).max()?))
    }

    fn cut(&mut self, kind: usize, at: Pos) {
        if self.cuts[kind][0].is_none() {
            self.cuts[kind][0] = Some(at);
        }
        self.cuts[kind][1] = Some(at);
    }
}

/// A piece of content stream, read.
#[derive(Default)]
pub struct Code {
    /// An operator each: its number, how many operands it has from bit 8 on, and `NUMERIC`.
    pub ops: Vec<u32>,
    /// The operands of all of them, in order; after those of a word that is no operator, the word.
    pub vals: Vec<u64>,
    bytes: Vec<u8>,
    objs: Vec<Object>,
    /// The items of the arrays that hold nothing but numbers and plain strings, as operands.
    items: Vec<u64>,
    /// Where the first operators end, with the operators and operands read by then.
    pub sync: Vec<(usize, usize, usize)>,
    /// Where the last operator ends: what follows is for whoever reads on.
    pub end: usize,
    /// An inline image follows `end`: the rest has to be read in order.
    pub stopped: bool,
    /// Where the plan below starts: past the places of `sync`.
    pub plan: Pos,
    /// From `plan` on, the operators that change the graphics state, in order…
    pub states: Vec<Pos>,
    /// … and the stretches the code is made of.
    pub stretches: Vec<Stretch>,
    /// Parts of the long runs of operators that do nothing but build a path, with numbers for
    /// operands and all the ones they take: each from an operator that begins a subpath up to
    /// another, [`PART`] operators or more. What a part builds does not depend on what came before.
    pub parts: Vec<(Pos, Pos)>,
}

/// An operand.
pub enum Val<'a> {
    Num(f64),
    Str(&'a [u8]),
    Obj(&'a Object),
    /// An array of numbers and strings: each of them, as an operand.
    Arr(&'a [u64]),
}

impl Code {
    #[inline(always)]
    pub fn val(&self, v: u64) -> Val<'_> {
        if v < REF {
            return Val::Num(f64::from_bits(v));
        }
        let (off, len) = ((v & 0xffff_ffff) as usize, (v >> 32 & 0xffff) as usize);
        match v >> 48 & 7 {
            KIND_OBJ => Val::Obj(&self.objs[off]),
            KIND_ARR => Val::Arr(&self.items[off..off + len]),
            _ => Val::Str(&self.bytes[off..off + len]),
        }
    }

    /// The items of an operand that is an array of numbers and strings.
    #[inline(always)]
    pub fn array(&self, v: u64) -> Option<&[u64]> {
        if v >= REF && v >> 48 & 7 == KIND_ARR {
            let (off, len) = ((v & 0xffff_ffff) as usize, (v >> 32 & 0xffff) as usize);
            Some(&self.items[off..off + len])
        } else {
            None
        }
    }

    /// The object at an operand that is one (a name, an array, a dictionary…).
    #[inline(always)]
    pub fn obj(&self, v: u64) -> Option<(usize, &Object)> {
        if v >= REF && v >> 48 & 7 == KIND_OBJ {
            let i = (v & 0xffff_ffff) as usize;
            Some((i, &self.objs[i]))
        } else {
            None
        }
    }

    /// The bytes of an operand that is a string.
    #[inline(always)]
    pub fn string(&self, v: u64) -> Option<&[u8]> {
        if v >= REF && v >> 48 & 7 == KIND_STR {
            let (off, len) = ((v & 0xffff_ffff) as usize, (v >> 32 & 0xffff) as usize);
            Some(&self.bytes[off..off + len])
        } else {
            None
        }
    }

    pub fn objects(&self) -> usize {
        self.objs.len()
    }

    /// An operand as the general interpreter wants it.
    pub fn object(&self, v: u64) -> Object {
        match self.val(v) {
            Val::Num(x) => {
                if x.fract() == 0.0 && x.abs() < 9.0e15 {
                    Object::Int(x as i64)
                } else {
                    Object::Real(x)
                }
            }
            Val::Str(s) => Object::Str(s.into()),
            Val::Obj(o) => o.clone(),
            Val::Arr(items) => Object::Array(std::sync::Arc::new(items.iter().map(|&v| self.object(v)).collect())),
        }
    }

    fn push_bytes(&mut self, s: &[u8], kind: u64) {
        if s.len() < 1 << 16 && self.bytes.len() < 1 << 32 {
            let v = REF | kind << 48 | (s.len() as u64) << 32 | self.bytes.len() as u64;
            self.bytes.extend_from_slice(s);
            self.vals.push(v);
        } else {
            self.push_obj(Object::Str(s.into()));
        }
    }

    fn push_obj(&mut self, o: Object) {
        let i = self.objs.len().min(u32::MAX as usize);
        self.objs.push(o);
        self.vals.push(REF | KIND_OBJ << 48 | i as u64);
    }
}

/// Reads `d`, a piece of a content stream: the first one if `first`, and with nothing after it if
/// `last`.
pub fn tokenize(d: &[u8], first: bool, last: bool) -> Code {
    let n = d.len();
    let mut code = Code::default();
    code.ops.reserve(n / 12);
    code.vals.reserve(n / 8);
    let mut p = if first { 0 } else { d.iter().position(|&c| is_ws(c)).unwrap_or(n) };
    code.end = p;
    // Operands since the last operator start here; `plain` while all of them are numbers.
    let mut args_at = 0usize;
    let mut plain = true;
    // Names seen lately: where they are written, and their object.
    let mut names: [(usize, usize, u64); 4] = [(0, 0, 0); 4];
    let mut name_at = 0usize;
    // The plan: whether it has begun, the stretch being read, and the last operator seen in it that
    // opens or closes a text object, and the last that builds or paints a path.
    let mut planned = false;
    let mut stretch = Stretch::default();
    let (mut bracket, mut pen) = (HARD, HARD);
    // Where the part of a run that builds a path began, while one is being read.
    let mut part: Option<Pos> = None;
    loop {
        while p < n && is_ws(d[p]) {
            p += 1;
        }
        if p >= n {
            break;
        }
        let c = d[p];
        match c {
            b'0'..=b'9' | b'-' | b'+' | b'.' => {
                let (v, _) = number(d, &mut p);
                code.vals.push(v.to_bits());
            }
            b'%' => {
                while p < n && d[p] != b'\n' && d[p] != b'\r' {
                    p += 1;
                }
                continue;
            }
            b'/' => {
                plain = false;
                let s = p + 1;
                let mut e = s;
                while e < n && is_regular(d[e]) && d[e] != b'#' {
                    e += 1;
                }
                if e < n && d[e] == b'#' {
                    general(&mut code, d, &mut p);
                } else {
                    p = e;
                    let raw = &d[s..e];
                    match names.iter().find(|k| k.2 != 0 && &d[k.0..k.1] == raw) {
                        Some(k) => code.vals.push(k.2),
                        None => {
                            code.push_obj(Object::Name(Name::new(raw)));
                            names[name_at & 3] = (s, e, *code.vals.last().unwrap());
                            name_at += 1;
                        }
                    }
                }
            }
            b'(' => {
                plain = false;
                let s = p + 1;
                let mut e = s;
                while e < n && !matches!(d[e], b')' | b'\\' | b'(' | b'\r') {
                    e += 1;
                }
                if e < n && d[e] == b')' {
                    p = e + 1;
                    code.push_bytes(&d[s..e], KIND_STR);
                } else {
                    general(&mut code, d, &mut p);
                }
            }
            b'[' => {
                plain = false;
                if !array(&mut code, d, &mut p) {
                    general(&mut code, d, &mut p);
                }
            }
            b'<' => {
                plain = false;
                general(&mut code, d, &mut p);
            }
            b')' | b'>' | b']' | b'{' | b'}' => p += 1,
            _ => {
                let s = p;
                while p < n && !is_ws(d[p]) && !is_delim(d[p]) {
                    p += 1;
                }
                if p == s {
                    p += 1;
                    continue;
                }
                if p == n && !last {
                    // It may go on in the next piece.
                    break;
                }
                let kw = &d[s..p];
                let o = opcode(kw);
                if o == 0 {
                    let word = match kw {
                        b"true" => Some(Object::Bool(true)),
                        b"false" => Some(Object::Bool(false)),
                        b"null" => Some(Object::Null),
                        _ => None,
                    };
                    if let Some(w) = word {
                        plain = false;
                        code.push_obj(w);
                        continue;
                    }
                }
                if o == op::INLINE {
                    code.stopped = true;
                    break;
                }
                let args = code.vals.len() - args_at;
                if o == 0 {
                    code.push_bytes(kw, KIND_WORD);
                }
                code.ops.push(o as u32 | (args as u32) << 8 | if plain { NUMERIC } else { 0 });
                let here = (code.ops.len() as u32 - 1, args_at as u32);
                args_at = code.vals.len();
                let numeric = plain;
                plain = true;
                code.end = p;
                if code.sync.len() < SYNCS {
                    code.sync.push((p, code.ops.len(), args_at));
                    continue;
                }
                if !planned {
                    planned = true;
                    code.plan = here;
                }
                let next = (code.ops.len() as u32, args_at as u32);
                let kind = KINDS[o as usize];
                if kind != BUILD || !numeric || args < TAKES[o as usize] as usize {
                    part = None;
                } else if o == op::MOVE || o == op::RECT {
                    match part {
                        None => part = Some(here),
                        Some(from) if here.0 - from.0 >= PART => {
                            code.parts.push((from, here));
                            part = Some(here);
                        }
                        _ => {}
                    }
                }
                match kind {
                    BUILD => pen = BUILD,
                    PAINT => {
                        pen = PAINT;
                        if bracket != TEXT_BEGIN {
                            stretch.cut(if bracket == TEXT_END { Stretch::SURE } else { Stretch::IF_NO_TEXT }, next);
                        }
                    }
                    TEXT_BEGIN => bracket = TEXT_BEGIN,
                    TEXT_END => {
                        bracket = TEXT_END;
                        if pen != BUILD {
                            stretch.cut(if pen == PAINT { Stretch::SURE } else { Stretch::IF_NO_PATH }, next);
                        }
                    }
                    STATE => code.states.push(here),
                    HARD => {
                        stretch.end = here;
                        code.stretches.push(std::mem::take(&mut stretch));
                        (bracket, pen) = (HARD, HARD);
                    }
                    _ => {}
                }
                continue;
            }
        }
        if code.vals.len() - args_at > MAX_OPERANDS {
            code.vals.drain(args_at..args_at + MAX_OPERANDS / 2);
        }
    }
    code.vals.truncate(args_at);
    if planned {
        stretch.end = (code.ops.len() as u32, args_at as u32);
        code.stretches.push(stretch);
    }
    code
}

/// The array that starts at `*p`, if it holds nothing but numbers and strings written plainly, as
/// those of the text that is shown with gaps do: its items are kept as they are, with no object made
/// for it. Says whether it was one; if not, nothing has changed.
#[inline]
fn array(code: &mut Code, d: &[u8], p: &mut usize) -> bool {
    let n = d.len();
    let (items_at, bytes_at) = (code.items.len(), code.bytes.len());
    let mut q = *p + 1;
    let ok = loop {
        while q < n && is_ws(d[q]) {
            q += 1;
        }
        if q >= n {
            break false;
        }
        match d[q] {
            b']' => break true,
            b'(' => {
                let s = q + 1;
                let mut e = s;
                while e < n && !matches!(d[e], b')' | b'\\' | b'(' | b'\r') {
                    e += 1;
                }
                if e >= n || d[e] != b')' || e - s >= 1 << 16 || code.bytes.len() >= 1 << 32 {
                    break false;
                }
                code.items.push(REF | KIND_STR << 48 | ((e - s) as u64) << 32 | code.bytes.len() as u64);
                code.bytes.extend_from_slice(&d[s..e]);
                q = e + 1;
            }
            b'0'..=b'9' | b'-' | b'.' => {
                let at = q;
                let (v, _) = number(d, &mut q);
                // Only numbers that anybody reads the same way: digits, with a sign before them and
                // one dot among them at most.
                let t = &d[at..q];
                let digits = t.iter().filter(|c| c.is_ascii_digit()).count();
                let dots = t.iter().filter(|&&c| c == b'.').count();
                if digits == 0 || dots > 1 || digits + dots + (t[0] == b'-') as usize != t.len() {
                    break false;
                }
                code.items.push(v.to_bits());
            }
            _ => break false,
        }
    };
    let len = code.items.len() - items_at;
    if !ok || len >= 1 << 16 || items_at >= 1 << 32 {
        code.items.truncate(items_at);
        code.bytes.truncate(bytes_at);
        return false;
    }
    *p = q + 1;
    code.vals.push(REF | KIND_ARR << 48 | (len as u64) << 32 | items_at as u64);
    true
}

/// Any object, through the general parser.
#[cold]
fn general(code: &mut Code, d: &[u8], p: &mut usize) {
    let mut ps = Parser::new(d, *p);
    let o = ps.object();
    let np = ps.pos();
    // Always make progress, whatever the parser thought.
    *p = if np > *p { np } else { *p + 1 };
    match o {
        Some(Object::Str(s)) => code.push_bytes(&s, KIND_STR),
        Some(o) => code.push_obj(o),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::ContentLexer;

    /// What the code says, as the lexer would: operands and operator of each.
    fn listing(code: &Code, from: (usize, usize)) -> Vec<(Vec<String>, Vec<u8>)> {
        let mut out = Vec::new();
        let mut vi = from.1;
        for &w in &code.ops[from.0..] {
            let n = (w >> 8 & 0xffff) as usize;
            let args: Vec<String> = code.vals[vi..vi + n].iter().map(|&v| format!("{:?}", code.object(v))).collect();
            vi += n;
            let o = (w & 0xff) as usize;
            let kw = if o == 0 {
                vi += 1;
                match code.val(code.vals[vi - 1]) {
                    Val::Str(s) => s.to_vec(),
                    _ => panic!(),
                }
            } else {
                KEYWORDS[o].to_vec()
            };
            assert_eq!(w & NUMERIC != 0, code.vals[vi - n - (o == 0) as usize..vi - (o == 0) as usize].iter().all(|&v| v < REF));
            out.push((args, kw));
        }
        out
    }

    fn classic(src: &[u8]) -> Vec<(Vec<String>, Vec<u8>)> {
        let mut lx = ContentLexer::new(src);
        let mut out = Vec::new();
        let mut st = Vec::new();
        while let Some(op) = lx.next_op(&mut st) {
            let args = st
                .iter()
                .map(|o| match o {
                    // Numbers come back as integers when they are whole.
                    Object::Real(r) if r.fract() == 0.0 && r.abs() < 9.0e15 => format!("{:?}", Object::Int(*r as i64)),
                    o => format!("{o:?}"),
                })
                .collect();
            out.push((args, op.to_vec()));
            st.clear();
        }
        out
    }

    const SAMPLE: &[u8] = b"q 1 0 0 -1.5 .25 +3 cm % a comment\n/F1 12 Tf (a\\)b) Tj [1 (x) -2.5] TJ [1 2] 0 d \
        5.e 7 re--3 w 1.2.3 w /A#42 gs <48 65> Tj (plain) ' true false null foo 0.5 g 1 0 0 rg\n\
        10 20 m 30 40 l 1 2 3 4 5 6 c h f* B* W* n /P <</MCID 0>> BDC EMC (un(bal)anced) Tj\r\n\
        0 0 100 100 re S Q 3 4 Td T* 1 2 3 (q) \" BT ET";

    #[test]
    fn numbers_fast_and_slow() {
        let cases: &[&[u8]] = &[
            b"0", b"1", b"-1", b"+1", b"--3", b"12345678", b"1234567", b"123456789", b"0.5", b".5", b"-.5", b"5.", b"-5.",
            b".", b"-", b"-.", b"1.2.3", b"12abc", b"1e5", b"4472.71880", b"13246.0313", b"0.84375", b"1234567.1234567",
            b"1234567.12345678", b"12345678.5", b"99999999999999999999", b"0.000000000000000000001", b"-0", b"-0.0",
            b"1/", b"1.5(", b"7]", b"3.25>", b"1.5\x00", b"00012.500", b"9999999.9999999", b"+.5", b"1-2", b"1.-2",
        ];
        for c in cases {
            for tail in [&b" "[..], b"\n", b" 1 0 0 1 0 0 cm 1 2 3 4 5 6 7 8 9", b"", b"]", b"/N 1 2 3 4 5 6 7 8 9 0 1"] {
                let mut d = c.to_vec();
                d.extend_from_slice(tail);
                let (mut p, mut q) = (0, 0);
                let (a, b) = (number(&d, &mut p), number_slow(&d, &mut q));
                assert_eq!((a.0.to_bits(), a.1, p), (b.0.to_bits(), b.1, q), "{:?}", String::from_utf8_lossy(&d));
            }
        }
        // And whatever comes out of mixing digits, dots and signs.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..200_000 {
            let mut d = Vec::new();
            for _ in 0..24 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let pool = b"0123456789012345678901234567890123456789....--+ \n/]a";
                d.push(pool[(seed >> 33) as usize % pool.len()]);
            }
            for at in 0..5 {
                if !matches!(d[at], b'0'..=b'9' | b'.' | b'-' | b'+') {
                    continue;
                }
                let (mut p, mut q) = (at, at);
                let (a, b) = (number(&d, &mut p), number_slow(&d, &mut q));
                assert_eq!((a.0.to_bits(), a.1, p), (b.0.to_bits(), b.1, q), "{:?} at {at}", String::from_utf8_lossy(&d));
            }
        }
    }

    #[test]
    fn same_as_the_lexer() {
        let code = tokenize(SAMPLE, true, true);
        assert_eq!(listing(&code, (0, 0)), classic(SAMPLE));
        assert_eq!(code.end, SAMPLE.len());
        assert!(!code.stopped);
    }

    #[test]
    fn falls_in_step_anywhere() {
        let all = classic(SAMPLE);
        for cut in 1..SAMPLE.len() {
            let code = tokenize(&SAMPLE[cut..], false, true);
            // A reader in order stands, sooner or later, where one of the first operators of the piece
            // ends; from there on both say the same.
            let mut lx = ContentLexer::new(SAMPLE);
            let mut st = Vec::new();
            let mut done = 0;
            let mut hit = None;
            loop {
                if lx.pos >= cut
                    && let Some(s) = code.sync.iter().find(|s| s.0 + cut == lx.pos)
                {
                    hit = Some((s.1, s.2));
                    break;
                }
                if lx.next_op(&mut st).is_none() {
                    break;
                }
                st.clear();
                done += 1;
            }
            if let Some(from) = hit {
                assert_eq!(listing(&code, from), all[done..], "cut at {cut}");
            } else {
                assert!(done == all.len(), "cut at {cut}");
            }
        }
    }

    #[test]
    fn stops_where_it_cannot_know() {
        let code = tokenize(b"1 2 m 3 4 l 5 6", true, false);
        assert_eq!((code.ops.len(), code.vals.len(), code.end), (2, 4, 11));
        // A word at the very end may go on.
        let code = tokenize(b"1 2 m 3 4 l", true, false);
        assert_eq!((code.ops.len(), code.end), (1, 5));
        let code = tokenize(b"1 2 m 3 4 l", true, true);
        assert_eq!((code.ops.len(), code.end), (2, 11));
        let code = tokenize(b"q BI /W 1 ID x EI Q", true, true);
        assert!(code.stopped && code.ops.len() == 1 && code.end == 1);
        // More operands than any operator takes.
        let mut long = Vec::new();
        for i in 0..10_000 {
            long.extend_from_slice(format!("{i} ").as_bytes());
        }
        long.extend_from_slice(b"m");
        let code = tokenize(&long, true, true);
        assert_eq!(listing(&code, (0, 0)), classic(&long));
    }

    #[test]
    fn numbers() {
        for s in ["0", "-0", "12", "-12.5", "+.5", "5.", "--3", "1.2.3", "123456789012345678901234", "0.000001", "13725.84380", "1e5", "4-2", "."] {
            let mut p = 0;
            let (v, int) = number(s.as_bytes(), &mut p);
            assert_eq!(p, s.len());
            let mut lx = ContentLexer::new(s.as_bytes());
            let mut st = Vec::new();
            assert!(lx.next_op(&mut st).is_none());
            match &st[0] {
                Object::Int(i) => assert!(int && *i as f64 == v, "{s}"),
                Object::Real(r) => assert!(!int && *r == v, "{s}"),
                _ => panic!(),
            }
        }
    }
}
