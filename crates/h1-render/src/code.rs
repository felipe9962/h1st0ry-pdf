//! Content streams as compact code.
//!
//! A piece of a content stream is turned into operators and operands that need no more reading:
//! numbers are parsed, strings unescaped, names made once. Any thread can do it for any piece, without
//! knowing what comes before it: it starts at the first white space, as if that were between two
//! tokens, and notes where its first operators end. Whoever runs the stream in order reads on from the
//! piece before, as usual, until it stands on one of those places; from there on the code is what it
//! would have read (see `Interp::feed_code`). If it never does, the code is of no use, and nothing is
//! lost but the time.

use h1_core::lexer::{Parser, is_regular, is_ws};
use h1_core::object::{Name, Object};
use h1_core::scan;

use crate::digits::{self, POW10, POW10_INT};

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
    // Zero times a power of ten that is infinite would be no number.
    if overflow > 0 && int > 0 {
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

/// Whether an operator does nothing but go on with the path.
#[inline(always)]
pub fn builds(o: u8) -> bool {
    KINDS[o as usize] == BUILD
}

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
    /// Where the tokens of a block begin, while it is being read.
    starts: Vec<u32>,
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
    /// Empties it; the room stays.
    fn clear(&mut self) {
        let Code { ops, vals, bytes, objs, items, sync, end, stopped, plan, states, stretches, parts, starts } = self;
        ops.clear();
        vals.clear();
        bytes.clear();
        objs.clear();
        items.clear();
        sync.clear();
        (*end, *stopped, *plan) = (0, false, (0, 0));
        states.clear();
        stretches.clear();
        parts.clear();
        starts.clear();
    }

    /// The bytes its buffers take.
    pub fn room(&self) -> usize {
        4 * self.ops.capacity() + 8 * (self.vals.capacity() + self.items.capacity() + self.states.capacity()) + self.bytes.capacity()
    }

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

    /// Whether the strings among the operands `from..to`, and in the arrays among them, hold `most`
    /// bytes or more between all. Looks at no more operands than it would take if all were strings.
    pub fn holds_text(&self, from: usize, to: usize, most: usize) -> bool {
        let Some(vals) = self.vals.get(from..to.min(from.saturating_add(4 * most))) else { return false };
        let len = |v: u64| if v >= REF && v >> 48 & 7 == KIND_STR { (v >> 32 & 0xffff) as usize } else { 0 };
        let mut n = 0;
        for &v in vals {
            n += match self.array(v) {
                Some(items) => items.iter().map(|&i| len(i)).sum(),
                None => len(v),
            };
            if n >= most {
                return true;
            }
        }
        false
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

/// Bytes looked through at a time for the places where tokens begin.
const BLOCK: usize = 8 << 10;
/// Tokens nearer than this to the end of the piece are read with all the checks.
const NEAR: usize = 48;

/// Reads `d`, a piece of a content stream: the first one if `first`, and with nothing after it if
/// `last`.
pub fn tokenize(d: &[u8], first: bool, last: bool) -> Code {
    let mut code = Code::default();
    tokenize_into(&mut code, d, first, last);
    code
}

/// [`tokenize`] in the room of a code that is no longer wanted.
pub fn tokenize_into(code: &mut Code, d: &[u8], first: bool, last: bool) {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx2,bmi1,popcnt")]
        fn fast(code: &mut Code, d: &[u8], first: bool, last: bool) {
            // SAFETY: `read` gives it places `NEAR` or more before the end of the piece.
            Reader::new(code, d, first, last).read(|h, _, _| digits::vector(unsafe { &*h.cast() }), |h| digits::plain_text(h))
        }
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("bmi1") && std::is_x86_feature_detected!("popcnt") {
            // SAFETY: the features were just detected.
            return unsafe { fast(code, d, first, last) };
        }
        // SAFETY: `read` gives it places `NEAR` or more before the end of the piece.
        Reader::new(code, d, first, last).read(|h, _, _| digits::plain(unsafe { &*h.cast() }), digits::plain_text_slow)
    }
    #[cfg(target_arch = "aarch64")]
    {
        let hand = digits::Hand::new();
        // SAFETY: `read` gives it places `NEAR` or more before the end of the piece, and `MARKS`.
        Reader::new(code, d, first, last).read(move |h, neg, marks| unsafe { digits::vector_at(h, neg, &hand, marks) }, digits::plain_text);
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    Reader::new(code, d, first, last).read(|h, _, _| digits::plain(unsafe { &*h.cast() }), digits::plain_text_slow);
}

/// What is known while a piece is read.
struct Reader<'a> {
    code: &'a mut Code,
    d: &'a [u8],
    last: bool,
    /// Everything before it has been read.
    p: usize,
    /// Operands since the last operator start here; `plain` while all of them are numbers.
    args_at: usize,
    plain: bool,
    /// Names seen lately: where they are written, and their object.
    names: [(usize, usize, u64); 4],
    name_at: usize,
    /// Those of up to eight characters: them, and the object.
    short_names: [(u64, u64); 4],
    /// The plan: whether it has begun, the stretch being read, and the last operator seen in it that
    /// opens or closes a text object, and the last that builds or paints a path.
    planned: bool,
    stretch: Stretch,
    bracket: u8,
    pen: u8,
    /// Where the part of a run that builds a path began, while one is being read.
    part: Option<Pos>,
}

/// Makes room for `n` in `v`, which holds nothing, and for some more: pieces are not all as long, and
/// room that grows a little with each one is moved every time, with all it used to hold.
fn make_room<T>(v: &mut Vec<T>, n: usize) {
    if v.capacity() < n {
        *v = Vec::with_capacity(n + n / 4);
    }
}

impl<'a> Reader<'a> {
    fn new(code: &'a mut Code, d: &'a [u8], first: bool, last: bool) -> Reader<'a> {
        code.clear();
        let p = if first { 0 } else { d.iter().position(|&c| is_ws(c)).unwrap_or(d.len()) };
        code.end = p;
        // What a piece full of numbers takes. Room that is not used is not touched, and growing it is
        // dearer than asking for it.
        make_room(&mut code.vals, d.len() / 4);
        make_room(&mut code.ops, d.len() / 6);
        Reader {
            code,
            d,
            last,
            p,
            args_at: 0,
            plain: true,
            names: [(0, 0, 0); 4],
            name_at: 0,
            short_names: [(0, 0); 4],
            planned: false,
            stretch: Stretch::default(),
            bracket: HARD,
            pen: HARD,
            part: None,
        }
    }

    /// Reads the piece. `quick` reads the number at the place it is given, which has 32 bytes or more
    /// after it and begins with a minus sign if it is told a one, if it is one of those it knows; it
    /// says what [`number`] would, and is given `MARKS` as [`at_hand`] leaves it. `text` says how many characters come before the first one that a
    /// string cannot hold as it is.
    #[inline(always)]
    fn read(mut self, quick: impl Fn(*const u8, usize, *const u8) -> Option<f64> + Copy, text: impl Fn(&[u8; 32]) -> usize + Copy) {
        let (d, n) = (self.d, self.d.len());
        let far = n.saturating_sub(NEAR);
        let mut starts = std::mem::take(&mut self.code.starts);
        // The starts of tokens before it are known.
        let mut block = self.p;
        'read: while block < n {
            let end = (block + BLOCK).min(n);
            starts.clear();
            scan::token_starts(&d[block..end], block > 0 && is_regular(d[block - 1]), block as u32, &mut starts);
            // A token makes an operand or an operator at most, and one more where it is cut in two.
            self.code.vals.reserve(2 * starts.len() + 2);
            self.code.ops.reserve(2 * starts.len() + 2);
            // What is copied of the strings, and what is written past them.
            self.code.bytes.reserve(end - block + 64);
            let quickly = if self.code.bytes.capacity() < 1 << 32 { starts.partition_point(|&s| (s as usize) < far) } else { 0 };
            let mut i = 0;
            while i < starts.len() {
                if (starts[i] as usize) < self.p {
                    // Inside something longer that was read whole.
                    i += 1;
                    continue;
                }
                if i < quickly && self.planned {
                    // SAFETY: those tokens are that far from the end, and there is room for all.
                    i = unsafe { self.run(&starts[..quickly], i, quick, text) };
                    if i == quickly {
                        continue;
                    }
                }
                if !self.token(starts[i] as usize) {
                    break 'read;
                }
                i += 1;
            }
            // What was read whole may go far beyond this block.
            block = end.max(self.p);
        }
        let Reader { code, args_at, planned, mut stretch, .. } = self;
        code.starts = starts;
        code.vals.truncate(args_at);
        if planned {
            stretch.end = (code.ops.len() as u32, args_at as u32);
            code.stretches.push(stretch);
        }
    }

    /// Reads tokens from the `i`th on while they are of the kinds that most are: numbers, operators
    /// that do not end a stretch, plain strings and names seen lately. Returns the first it has not
    /// read.
    ///
    /// # Safety
    /// `starts` are places in the piece `NEAR` or more before its end, and not before `p` from the
    /// `i`th on; there is room for a value and an operator more for each, and for the bytes of the
    /// strings that start there and 32 more.
    #[inline(never)]
    unsafe fn run(&mut self, starts: &[u32], i: usize, quick: impl Fn(*const u8, usize, *const u8) -> Option<f64>, text: impl Fn(&[u8; 32]) -> usize) -> usize {
        let d = self.d.as_ptr();
        let base = self.code.vals.as_mut_ptr();
        let ops = self.code.ops.as_mut_ptr();
        let marks = at_hand(MARKS.as_ptr());
        let words = at_hand(WORDS.as_ptr());
        let first = starts.as_ptr();
        let pos = |(o, v): (*mut u32, *mut u64)| unsafe { (o.offset_from_unsigned(ops) as u32, v.offset_from_unsigned(base) as u32) };
        // SAFETY: as this function requires. The lengths are put right at the end.
        unsafe {
            let end = first.add(starts.len());
            // The token after the one being read.
            let mut at = first.add(i);
            let mut v = base.add(self.code.vals.len());
            let mut args = base.add(self.args_at);
            let mut o = ops.add(self.code.ops.len());
            let mut done = d.add(self.code.end);
            // What is known of the operands and of the part, kept here while the tokens are read.
            let mut plain = self.plain;
            let mut part = match self.part {
                Some((o, v)) => (ops.add(o as usize), base.add(v as usize)),
                None => (std::ptr::null_mut(), std::ptr::null_mut()),
            };
            let regular = |c: u8| *marks.add(c as usize) & digits::ENDS == 0;
            // Whether the last token it looked at was read.
            let read = 'run: {
                while at != end {
                    let mut t = d.add(*at as usize);
                    at = at.add(1);
                    let mut m = *marks.add(*t as usize);
                    if m & NUMBER != 0 {
                        // Most tokens are numbers, and they come in rows: those are read with nothing
                        // else to look at.
                        loop {
                            let Some(x) = quick(t, (m / MINUS & 1) as usize, marks) else { break 'run false };
                            v.write(x.to_bits());
                            v = v.add(1);
                            if at == end {
                                break 'run true;
                            }
                            t = d.add(*at as usize);
                            at = at.add(1);
                            m = *marks.add(*t as usize);
                            if m & NUMBER == 0 {
                                break;
                            }
                        }
                    }
                    if m & WORD != 0 {
                        // One or two characters, with any other after them.
                        let e = *words.add(t.cast::<u16>().read_unaligned().to_le() as usize) as usize;
                        if e & TWO != 0 && regular(*t.add(2)) {
                            break 'run false;
                        }
                        let kind = (e / KIND & 7) as u8;
                        let n = v.offset_from_unsigned(args);
                        if kind == HARD || n > MAX_OPERANDS {
                            break 'run false;
                        }
                        o.write((e & 0x7f) as u32 | (n as u32) << 8 | (plain as u32) << 31);
                        let here = (o, args);
                        o = o.add(1);
                        args = v;
                        done = t.add(e / LONG);
                        if kind == BUILD {
                            self.pen = BUILD;
                            if !plain || n < e / TAKEN & 7 {
                                part.0 = std::ptr::null_mut();
                            } else if e & BEGINS != 0 {
                                // A subpath begins at an operator with numbers for operands, and all
                                // that it takes.
                                if part.0.is_null() {
                                    part = here;
                                } else if here.0.offset_from_unsigned(part.0) >= PART as usize {
                                    self.code.parts.push((pos(part), pos(here)));
                                    part = here;
                                }
                            }
                            plain = true;
                            continue;
                        }
                        plain = true;
                        part.0 = std::ptr::null_mut();
                        self.plan(kind, pos(here), pos((o, args)));
                    } else if m & STRING != 0 {
                        let from = t.add(1);
                        let n = text(&*from.cast());
                        if n >= 32 || *from.add(n) != b')' {
                            break 'run false;
                        }
                        let bytes = &mut self.code.bytes;
                        let kept = bytes.len();
                        debug_assert!(kept + 32 <= bytes.capacity());
                        bytes.as_mut_ptr().add(kept).copy_from_nonoverlapping(from, 32);
                        bytes.set_len(kept + n);
                        v.write(REF | KIND_STR << 48 | (n as u64) << 32 | kept as u64);
                        v = v.add(1);
                        plain = false;
                        self.p = t.offset_from_unsigned(d) + n + 2;
                        while at != end && (*at as usize) < self.p {
                            at = at.add(1);
                        }
                    } else if m & NAME != 0 {
                        let mut n = 1;
                        while n < 9 && regular(*t.add(n)) {
                            n += 1;
                        }
                        // The characters after the slash; none of them is a zero.
                        let w = t.cast::<u64>().read_unaligned().to_le() >> 8 & !(!0 << (8 * n - 8).min(63));
                        let Some(k) = self.short_names.iter().find(|k| k.0 == w && n < 9 && n > 1) else { break 'run false };
                        v.write(k.1);
                        v = v.add(1);
                        plain = false;
                        self.p = t.offset_from_unsigned(d) + n;
                        // What it is made of is a token of its own.
                        while at != end && (*at as usize) < self.p {
                            at = at.add(1);
                        }
                    } else {
                        break 'run false;
                    }
                }
                true
            };
            self.code.vals.set_len(v.offset_from_unsigned(base));
            self.code.ops.set_len(o.offset_from_unsigned(ops));
            self.args_at = args.offset_from_unsigned(base);
            self.code.end = done.offset_from_unsigned(d);
            self.plain = plain;
            self.part = if part.0.is_null() { None } else { Some(pos(part)) };
            at.offset_from_unsigned(first) - !read as usize
        }
    }

    /// Drops the first operands of too many.
    fn trim(&mut self) {
        let n = self.code.vals.len() - self.args_at;
        if n > MAX_OPERANDS {
            let half = MAX_OPERANDS / 2;
            self.code.vals.drain(self.args_at..self.args_at + (n - MAX_OPERANDS).div_ceil(half) * half);
        }
    }

    /// Reads the token at `s`, whatever it is. Says whether to go on.
    fn token(&mut self, mut s: usize) -> bool {
        let (d, n) = (self.d, self.d.len());
        // Once, unless what is read there ends in the middle of a word.
        loop {
            match d[s] {
                b'0'..=b'9' | b'-' | b'+' | b'.' => {
                    let v = number(d, &mut { s }).0;
                    self.code.vals.push(v.to_bits());
                    self.trim();
                    return true;
                }
                b'%' => {
                    while s < n && d[s] != b'\n' && d[s] != b'\r' {
                        s += 1;
                    }
                    self.p = s;
                    return true;
                }
                b')' | b'>' | b']' | b'{' | b'}' => return true,
                b'/' | b'(' | b'[' | b'<' => {
                    self.plain = false;
                    self.p = s;
                    operand(self.code, d, &mut self.p, &mut self.names, &mut self.name_at);
                    self.trim();
                    let p = self.p;
                    if d[s] == b'/' && (2..=8).contains(&(p - s)) && !d[s..p].contains(&b'#') {
                        let w = d[s + 1..p].iter().rev().fold(0, |w, &c| w << 8 | c as u64);
                        if self.short_names.iter().all(|k| k.0 != w) {
                            self.short_names.rotate_right(1);
                            self.short_names[0] = (w, self.code.vals[self.code.vals.len() - 1]);
                        }
                    }
                    if p < n && is_regular(d[p]) && is_regular(d[p - 1]) {
                        s = p;
                        continue;
                    }
                    return true;
                }
                _ => return self.word(s),
            }
        }
    }

    /// Reads the word at `s`. Says whether to go on.
    fn word(&mut self, s: usize) -> bool {
        let (d, n) = (self.d, self.d.len());
        let mut e = s + 1;
        while e < n && is_regular(d[e]) {
            e += 1;
        }
        if e == n && !self.last {
            // It may go on in the next piece.
            return false;
        }
        let o = opcode(&d[s..e]);
        if o == 0 {
            let word = match &d[s..e] {
                b"true" => Some(Object::Bool(true)),
                b"false" => Some(Object::Bool(false)),
                b"null" => Some(Object::Null),
                _ => None,
            };
            if let Some(w) = word {
                self.plain = false;
                self.code.push_obj(w);
                return true;
            }
        }
        if o == op::INLINE {
            self.code.stopped = true;
            return false;
        }
        self.trim();
        let code = &mut *self.code;
        let args = code.vals.len() - self.args_at;
        if o == 0 {
            code.push_bytes(&d[s..e], KIND_WORD);
        }
        let numeric = std::mem::replace(&mut self.plain, true);
        code.ops.push(o as u32 | (args as u32) << 8 | if numeric { NUMERIC } else { 0 });
        let here = (code.ops.len() as u32 - 1, self.args_at as u32);
        self.args_at = code.vals.len();
        code.end = e;
        if code.sync.len() < SYNCS {
            code.sync.push((e, code.ops.len(), self.args_at));
            return true;
        }
        if !self.planned {
            self.planned = true;
            code.plan = here;
        }
        let next = (code.ops.len() as u32, self.args_at as u32);
        let kind = KINDS[o as usize];
        if kind != BUILD || !numeric || args < TAKES[o as usize] as usize {
            self.part = None;
        } else if o == op::MOVE || o == op::RECT {
            self.begins(here);
        }
        self.plan(kind, here, next);
        true
    }

    /// A subpath begins at an operator with numbers for operands, and all that it takes.
    #[inline(always)]
    fn begins(&mut self, here: Pos) {
        match self.part {
            None => self.part = Some(here),
            Some(from) if here.0 - from.0 >= PART => {
                self.code.parts.push((from, here));
                self.part = Some(here);
            }
            _ => {}
        }
    }

    /// What an operator of `kind`, which is at `here` and has the next one at `next`, does to the plan.
    #[inline(always)]
    fn plan(&mut self, kind: u8, here: Pos, next: Pos) {
        match kind {
            BUILD => self.pen = BUILD,
            PAINT => {
                self.pen = PAINT;
                if self.bracket != TEXT_BEGIN {
                    self.stretch.cut(if self.bracket == TEXT_END { Stretch::SURE } else { Stretch::IF_NO_TEXT }, next);
                }
            }
            TEXT_BEGIN => self.bracket = TEXT_BEGIN,
            TEXT_END => {
                self.bracket = TEXT_END;
                if self.pen != BUILD {
                    self.stretch.cut(if self.pen == PAINT { Stretch::SURE } else { Stretch::IF_NO_PATH }, next);
                }
            }
            STATE => self.code.states.push(here),
            HARD => {
                self.stretch.end = here;
                self.code.stretches.push(std::mem::take(&mut self.stretch));
                (self.bracket, self.pen) = (HARD, HARD);
            }
            _ => {}
        }
    }
}

/// What a character says of the token it begins: a number, and one with a minus sign, a word, a
/// string or a name, or none of them. And with [`digits::ENDS`], that a token ends before it.
const NUMBER: u8 = 1;
const MINUS: u8 = 2;
const WORD: u8 = 4;
const STRING: u8 = 8;
const NAME: u8 = 16;
static MARKS: [u8; 256] = {
    let t = set([WORD; 256], b"0123456789+.", NUMBER);
    let t = set(t, b"-", NUMBER | MINUS);
    let t = set(t, b"\0\t\n\x0c\r %)>]{}[<", digits::ENDS);
    set(set(t, b"(", STRING | digits::ENDS), b"/", NAME | digits::ENDS)
};

/// What the two characters a word begins with say of it, the first in the low byte: nothing, unless it
/// is an operator of one character, with one after it that ends a token, or one of two. Then, its
/// number, [`BEGINS`] if it begins a subpath, its kind from [`KIND`] on, the operands it takes from
/// [`TAKEN`] on if it builds a path, and how long it is from [`LONG`] on; which is [`TWO`], for two.
static WORDS: [u16; 1 << 16] = {
    let mut t = [0; 1 << 16];
    assert!(KEYWORDS.len() <= BEGINS);
    let mut i = 1;
    while i < KEYWORDS.len() {
        let k = KEYWORDS[i];
        let begins = if i == op::MOVE as usize || i == op::RECT as usize { BEGINS } else { 0 };
        let e = (i | begins | KINDS[i] as usize * KIND | TAKES[i] as usize * TAKEN) as u16;
        if k.len() == 2 {
            t[k[0] as usize | (k[1] as usize) << 8] = e | TWO as u16;
        } else if k.len() == 1 {
            let mut c = 0;
            while c < 256 {
                if MARKS[c] & digits::ENDS != 0 {
                    t[k[0] as usize | c << 8] = e | LONG as u16;
                }
                c += 1;
            }
        }
        i += 1;
    }
    t
};
const BEGINS: usize = 1 << 7;
const KIND: usize = 1 << 8;
const TAKEN: usize = 1 << 11;
const LONG: usize = 1 << 14;
const TWO: usize = 2 * LONG;

/// A table where the readers want it: on AArch64, as a value they know nothing of, which is kept in
/// a register and not found again each time it is looked at.
#[inline(always)]
fn at_hand<T>(p: *const T) -> *const T {
    if cfg!(target_arch = "aarch64") { std::hint::black_box(p) } else { p }
}

/// The operand that starts at `*p` with a delimiter.
#[inline]
fn operand(code: &mut Code, d: &[u8], p: &mut usize, names: &mut [(usize, usize, u64); 4], name_at: &mut usize) {
    let n = d.len();
    match d[*p] {
        b'/' => {
            let s = *p + 1;
            let mut e = s;
            while e < n && is_regular(d[e]) && d[e] != b'#' {
                e += 1;
            }
            if e < n && d[e] == b'#' {
                return general(code, d, p);
            }
            *p = e;
            let raw = &d[s..e];
            match names.iter().find(|k| k.2 != 0 && &d[k.0..k.1] == raw) {
                Some(k) => code.vals.push(k.2),
                None => {
                    code.push_obj(Object::Name(Name::new(raw)));
                    names[*name_at & 3] = (s, e, *code.vals.last().unwrap());
                    *name_at += 1;
                }
            }
        }
        b'(' => {
            let s = *p + 1;
            let mut e = s;
            while e < n && !matches!(d[e], b')' | b'\\' | b'(' | b'\r') {
                e += 1;
            }
            if e < n && d[e] == b')' {
                *p = e + 1;
                code.push_bytes(&d[s..e], KIND_STR);
            } else {
                general(code, d, p);
            }
        }
        b'[' if array(code, d, p) => {}
        _ => general(code, d, p),
    }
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
                    // And as reals when they are too long to be told from the ones next to them.
                    Object::Int(i) if (*i as f64).abs() >= 9.0e15 => format!("{:?}", Object::Real(*i as f64)),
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
            b"123456789012345", b"123456789012345.", b"-123456789012345.", b"12345678901234.5", b".123456789012345",
            b"1234567890123456", b"1234567890123456.", b"123456789012345.6", b"-.123456789012345", b"999999999999999.",
            b"0.12345678901234", b"1.23456789012345", b"12345678.1234567", b"1234567.12345678", b"900719925474099.",
        ];
        for c in cases {
            for tail in [&b" "[..], b"\n", b" 1 0 0 1 0 0 cm 1 2 3 4 5 6 7 8 9", b"", b"]", b"/N 1 2 3 4 5 6 7 8 9 0 1"] {
                let mut d = c.to_vec();
                d.extend_from_slice(tail);
                let (mut p, mut q) = (0, 0);
                let (a, b) = (number(&d, &mut p), number_slow(&d, &mut q));
                assert_eq!((a.0.to_bits(), a.1, p), (b.0.to_bits(), b.1, q), "{:?}", String::from_utf8_lossy(&d));
                same_or_nothing(&d);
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
                same_or_nothing(&d[at..]);
            }
        }
    }

    #[test]
    fn no_end_of_zeros() {
        // As many as would make the power of ten infinite: times zero, that is no number.
        for zeros in [18, 19, 326, 327, 5000] {
            let mut d = vec![b'0'; zeros];
            d.push(b' ');
            assert_eq!(number(&d, &mut 0).0.to_bits(), 0, "{zeros}");
            d.extend_from_slice(b"w ");
            let mut st = Vec::new();
            assert_eq!(crate::content::ContentLexer::new(&d).next_op(&mut st), Some(&b"w"[..]));
            assert_eq!(st[0].as_num(), Some(0.0), "{zeros}");
        }
    }

    /// The quick readers say what the slow one does, or that it is not for them; and they take on all
    /// that is short and well written.
    fn same_or_nothing(d: &[u8]) {
        let mut h = [b' '; 32];
        let n = d.len().min(32);
        h[..n].copy_from_slice(&d[..n]);
        let mut end = 0;
        let v = number_slow(&h, &mut end).0;
        let word = &h[..end];
        let bare = word.strip_prefix(b"-").unwrap_or(word);
        let dots = bare.iter().filter(|&&c| c == b'.').count();
        let good = bare.iter().all(|c| c.is_ascii_digit() || *c == b'.') && dots < 2 && bare.len() > dots;
        let short = bare.iter().position(|&c| c == b'.').map_or(bare.len() < 8, |at| at < 8 && bare.len() - at - 1 < 8);
        let check = |got: Option<f64>, sure: bool| match got {
            Some(x) => assert_eq!(x.to_bits(), v.to_bits(), "{:?}", String::from_utf8_lossy(&h)),
            None => assert!(!sure, "{:?}", String::from_utf8_lossy(&h)),
        };
        check(digits::plain(&h), good && short);
        #[cfg(target_arch = "x86_64")]
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("bmi1") {
            // SAFETY: the features were just detected.
            check(unsafe { digits::vector(&h) }, good && bare.len() < 16);
        }
        // Up to fifteen characters, or fifteen digits and a dot after them.
        #[cfg(target_arch = "aarch64")]
        check(digits::vector(&h), good && (bare.len() < 16 || bare.len() == 16 && bare[15] == b'.'));
    }

    #[test]
    fn plain_text_ends_where_it_should() {
        let check = |h: &[u8; 32]| {
            let slow = digits::plain_text_slow(h);
            #[cfg(target_arch = "x86_64")]
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("bmi1") {
                // SAFETY: the features were just detected.
                assert_eq!(unsafe { digits::plain_text(h) }, slow);
            }
            #[cfg(target_arch = "aarch64")]
            assert_eq!(digits::plain_text(h), slow);
            slow
        };
        assert_eq!(check(&[b'x'; 32]), 32);
        for at in 0..32 {
            for c in 0..=255 {
                let mut h = [b'x'; 32];
                h[31] = b')';
                h[at] = c;
                let ends = matches!(c, b'(' | b')' | b'\\' | b'\r');
                assert_eq!(check(&h), if ends { at } else if at == 31 { 32 } else { 31 });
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
    fn tables_of_the_quick_run() {
        for c in 0..=255u8 {
            let m = MARKS[c as usize];
            assert_eq!(m & digits::ENDS != 0, !is_regular(c), "{c}");
            let look = match c {
                b'-' => NUMBER | MINUS,
                b'0'..=b'9' | b'+' | b'.' => NUMBER,
                b'(' => STRING,
                b'/' => NAME,
                c if is_regular(c) => WORD,
                _ => 0,
            };
            assert_eq!(m & !digits::ENDS, look, "{c}");
        }
        for w in 0..1usize << 16 {
            // The operator, as the table of the short ones has it: of one character if a token ends
            // at the second, of two if not; and none with a character that is not ASCII.
            let two = is_regular((w >> 8) as u8);
            let op = if w & 0x8080 != 0 { 0 } else { SHORT[if two { w & 0x7f | w >> 8 << 7 } else { w & 0xff }] as usize };
            let e = WORDS[w] as usize;
            if op == 0 {
                assert_eq!(e, 0, "{w:04x}");
                continue;
            }
            assert_eq!(e & 0x7f, op, "{w:04x}");
            assert_eq!(e & BEGINS != 0, op == op::MOVE as usize || op == op::RECT as usize, "{w:04x}");
            assert_eq!((e / KIND & 7) as u8, KINDS[op], "{w:04x}");
            assert_eq!(e / TAKEN & 7, TAKES[op] as usize, "{w:04x}");
            assert_eq!((e / LONG, e & TWO != 0), (1 + two as usize, two), "{w:04x}");
        }
    }

    #[test]
    fn whatever_is_written() {
        // Tokens of every kind, glued and apart, and the odd byte: the same as read one by one.
        let pool: &[&[u8]] = &[
            b"0", b"1", b"-1", b"12.5", b"-0.25", b".5", b"100", b"3.14159", b"123456789012345.", b"123456789012345", b"1234567890123456",
            b"12345678.12345678", b"1.2.3", b"--4", b"+7", b"5.", b"1e3", b"12abc", b"-", b".",
            b"m", b"l", b"c", b"v", b"y", b"h", b"re", b"f", b"F", b"f*", b"S", b"s", b"B", b"B*", b"b", b"b*", b"n", b"W", b"W*",
            b"q", b"Q", b"cm", b"w", b"J", b"j", b"M", b"d", b"ri", b"i", b"gs", b"g", b"G", b"rg", b"RG", b"k", b"K", b"cs", b"CS",
            b"sc", b"scn", b"SC", b"SCN", b"Do", b"sh", b"BMC", b"BDC", b"EMC", b"MP", b"DP", b"BX", b"EX", b"BT", b"ET",
            b"Tc", b"Tw", b"Tz", b"TL", b"Ts", b"Tr", b"Tf", b"Td", b"TD", b"Tm", b"T*", b"Tj", b"TJ", b"'", b"\"", b"d0", b"d1",
            b"mm", b"ml", b"rex", b"x", b"fo", b"f**", b"Tjj", b"m\x80", b"\x80", b"\xff\xfe", b"m\xa0", b"T", b"r", b"true", b"null",
            b"/F1", b"/F1", b"/GS0", b"/A#42", b"/", b"/LongerThanEight", b"/Im1", b"/P",
            b"(abc)", b"()", b"(a\\)b)", b"(un(bal)anced)", b"(a string that is longer than thirty-two characters, no doubt)", b"(a\rb)",
            b"<48656c6c6f>", b"<</MCID 0>>", b"[1 2 3]", b"[(a) -120 (b)]", b"[]", b"]", b">", b"{", b"}", b"% a comment\n",
        ];
        let seps: &[&[u8]] = &[b" ", b" ", b" ", b"\n", b"\r\n", b"\t", b"\x00", b"\x0c", b"  ", b""];
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for round in 0..400 {
            let mut d = Vec::new();
            // Where most of it is numbers and operators that build paths, and where it is anything.
            let tame = round % 2 == 0;
            for _ in 0..600 {
                let t = if tame && next(8) != 0 { pool[next(40)] } else { pool[next(pool.len())] };
                d.extend_from_slice(t);
                d.extend_from_slice(seps[next(seps.len())]);
            }
            d.extend_from_slice(b" Q\n");
            let code = tokenize(&d, true, true);
            assert!(!code.stopped, "round {round}");
            let (ours, theirs) = (listing(&code, (0, 0)), classic(&d));
            if let Some(at) = (0..ours.len().max(theirs.len())).find(|&i| ours.get(i) != theirs.get(i)) {
                panic!("round {round}, operator {at}: {:?}, and not {:?}", ours.get(at), theirs.get(at));
            }
        }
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
