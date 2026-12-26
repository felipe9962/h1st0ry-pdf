//! The programs a TrueType font carries, and a machine that runs them.
//!
//! A font may come with a program that runs once, another that runs for each size, and one more
//! for every glyph. Nearly every font uses them only to nudge its outlines onto the pixel grid,
//! which is of no use to a reader that draws from the outline itself. A few fonts, though,
//! store their glyphs in pieces and leave it to the programs to put the pieces in place, and
//! those come out as a jumble unless the programs are run.
//!
//! The machine works at the size where one unit of the font is one pixel. Nothing has to be
//! scaled there, whole units are already on the grid, and what a glyph's program leaves is the
//! glyph as the font means it at any size.
//!
//! Every glyph starts from what the font's own two programs left, whatever other glyphs were
//! fitted before it, so a glyph comes out the same whenever it is asked for. A program may take
//! only as many steps as whoever runs it allows.

use std::borrow::Cow;

use crate::reader::{read_i16, read_u16};

/// The point is on the outline, and not a control point between two that are.
pub(crate) const ON: u8 = 1;
/// A program has put the point where it wants it, across or up.
const SET: [u8; 2] = [2, 4];

/// One, for the vectors a program measures and moves along.
const ONE: i32 = 0x4000;
/// A pixel, in the sixty-fourths that programs count in. At the machine's size, also a unit of the font.
pub(crate) const PIXEL: i32 = 64;
/// How many functions may be waiting for one another to return.
const DEEP: usize = 32;
/// Steps the font's own two programs may take for each byte of theirs and of the values they measure by.
const STEPS: u64 = 256;
/// Steps they may take whatever their size.
const SPARE: u64 = 1 << 12;

/// The font's own program, the one for the size, and the glyph's.
const FONT: usize = 0;
const SIZE: usize = 1;
const GLYPH: usize = 2;

/// Points, where they were before the program ran (`first`) and where they are (`now`).
#[derive(Clone, Default)]
pub(crate) struct Zone {
    pub(crate) first: Vec<[i32; 2]>,
    pub(crate) now: Vec<[i32; 2]>,
    pub(crate) tags: Vec<u8>,
    /// The last point of each contour.
    pub(crate) ends: Vec<usize>,
}

impl Zone {
    fn blank(points: usize) -> Zone {
        Zone { first: vec![[0; 2]; points], now: vec![[0; 2]; points], tags: vec![0; points], ends: Vec::new() }
    }

    pub(crate) fn push(&mut self, at: [i32; 2], tag: u8) {
        self.first.push(at);
        self.now.push(at);
        self.tags.push(tag);
    }
}

/// A function or an instruction the font has defined: where its code is.
#[derive(Clone, Copy)]
struct Def {
    which: usize,
    start: usize,
    end: usize,
}

#[derive(Clone, Default)]
struct Known {
    functions: Vec<Option<Def>>,
    instructions: Vec<(u8, Def)>,
}

struct Call {
    which: usize,
    back: usize,
    def: Def,
    left: i32,
}

#[derive(Clone, Copy)]
enum Round {
    Grid,
    Half,
    Double,
    Down,
    Up,
    Off,
    /// A grid of the program's own: how far apart, how far off, and from where a value goes up.
    Own { period: i32, phase: i32, threshold: i32, halves: bool },
}

/// What a program sets and the instructions after it go by.
#[derive(Clone)]
struct State {
    measure: [i32; 2],
    measured: [i32; 2],
    go: [i32; 2],
    /// How much of a step along `go` shows along `measure`.
    shows: i32,
    refs: [usize; 3],
    zones: [usize; 3],
    times: i32,
    least: i32,
    round: Round,
    flip: bool,
    near: i32,
    width_near: i32,
    width: i32,
    delta_from: i32,
    delta_step: i32,
    control: i32,
}

impl State {
    fn new() -> State {
        State {
            measure: [ONE, 0],
            measured: [ONE, 0],
            go: [ONE, 0],
            shows: ONE,
            refs: [0; 3],
            zones: [1; 3],
            times: 1,
            least: PIXEL,
            round: Round::Grid,
            flip: true,
            near: PIXEL * 17 / 16,
            width_near: 0,
            width: 0,
            delta_from: 9,
            delta_step: 3,
            control: 0,
        }
    }

    /// What every program starts with, whatever the one before it left.
    fn fresh(&mut self) {
        (self.measure, self.measured, self.go, self.shows) = ([ONE, 0], [ONE, 0], [ONE, 0], ONE);
        (self.refs, self.zones, self.times, self.round) = ([0; 3], [1; 3], 1, Round::Grid);
    }

    fn aim(&mut self) {
        let shows = (self.measure[0] as i64 * self.go[0] as i64 + self.measure[1] as i64 * self.go[1] as i64) >> 14;
        // Nearly at right angles, a step along one would have to be endless to show along the other.
        self.shows = if shows.abs() < 0x400 { ONE } else { shows as i32 };
    }

    fn round(&self, far: i32) -> i32 {
        let size = far.wrapping_abs();
        let to = match self.round {
            Round::Off => size,
            Round::Grid => size.wrapping_add(32) & !63,
            Round::Half => (size & !63).wrapping_add(32),
            Round::Double => size.wrapping_add(16) & !31,
            Round::Down => size & !63,
            Round::Up => size.wrapping_add(63) & !63,
            Round::Own { period, phase, threshold, halves } => {
                let from = size.wrapping_add(threshold - phase);
                let on = if halves { from / period * period } else { from & -period };
                on.wrapping_add(phase).max(phase)
            }
        };
        if far < 0 { to.wrapping_neg() } else { to }
    }

    /// The step along `go` that shows as `far` along `measure`.
    fn step(&self, far: i32) -> [i32; 2] {
        [muldiv(far, self.go[0], self.shows), muldiv(far, self.go[1], self.shows)]
    }

    /// A step of `far` along `go`.
    fn stretch(&self, far: i32) -> [i32; 2] {
        [part(far, self.go[0]), part(far, self.go[1])]
    }

    /// A length no shorter than the least there may be, the way `was` went.
    fn at_least(&self, far: i32, was: i32) -> i32 {
        if was >= 0 { far.max(self.least) } else { far.min(self.least.wrapping_neg()) }
    }

    /// The one width the font may have set for all its stems, if `far` is near enough to it.
    fn one_width(&self, far: i32) -> i32 {
        if far.wrapping_sub(self.width).wrapping_abs() >= self.width_near {
            far
        } else if far >= 0 {
            self.width
        } else {
            self.width.wrapping_neg()
        }
    }
}

/// `a * b / c`, to the nearest.
fn muldiv(a: i32, b: i32, c: i32) -> i32 {
    if b == c {
        return a;
    }
    if c == 0 {
        return 0;
    }
    let (top, under) = (a as i64 * b as i64, (c as i64).abs());
    let size = (top.abs() + under / 2) / under;
    (if (top < 0) != (c < 0) { -size } else { size }) as i32
}

/// A length times a part of one.
fn part(far: i32, of: i32) -> i32 {
    let all = far as i64 * of as i64;
    let size = (all.abs() + 0x2000) >> 14;
    (if all < 0 { -size } else { size }) as i32
}

fn along(v: [i32; 2], unit: [i32; 2]) -> i32 {
    let all = v[0] as i64 * unit[0] as i64 + v[1] as i64 * unit[1] as i64;
    ((all + 0x2000 + (all >> 63)) >> 14) as i32
}

fn apart(a: [i32; 2], b: [i32; 2]) -> [i32; 2] {
    [a[0].wrapping_sub(b[0]), a[1].wrapping_sub(b[1])]
}

fn add(a: [i32; 2], b: [i32; 2]) -> [i32; 2] {
    [a[0].wrapping_add(b[0]), a[1].wrapping_add(b[1])]
}

/// The vector of length one that points the way of `(x, y)`.
fn unit(x: i32, y: i32) -> Option<[i32; 2]> {
    if x == 0 && y == 0 {
        return None;
    }
    let (x, y) = (x as f64, y as f64);
    let long = (x * x + y * y).sqrt();
    Some([(x / long * ONE as f64).round() as i32, (y / long * ONE as f64).round() as i32])
}

/// The way from `q` to `p`, or across it. Two points in one place point along the page.
fn line(p: [i32; 2], q: [i32; 2], across: bool) -> [i32; 2] {
    let [x, y] = apart(p, q);
    match unit(x, y) {
        Some([x, y]) if across => [-y, x],
        Some(way) => way,
        None => [ONE, 0],
    }
}

/// How long the instruction at `at` is, with the values it carries.
fn long(code: &[u8], at: usize) -> Option<usize> {
    Some(match *code.get(at)? {
        0x40 => 2 + *code.get(at + 1)? as usize,
        0x41 => 2 + 2 * *code.get(at + 1)? as usize,
        op @ 0xB0..=0xB7 => 2 + (op - 0xB0) as usize,
        op @ 0xB8..=0xBF => 3 + 2 * (op - 0xB8) as usize,
        _ => 1,
    })
}

/// How many values each instruction takes off the stack before it does anything else.
const TAKES: [u8; 256] = {
    let mut takes = [0u8; 256];
    let mut op = 0;
    while op < 256 {
        takes[op] = match op {
            0x0F => 5,
            0x8A => 3,
            0x06..=0x0B | 0x23 | 0x27 | 0x2A | 0x3A | 0x3B | 0x3E | 0x3F | 0x42 | 0x44 | 0x48..=0x4A | 0x50..=0x55
            | 0x5A | 0x5B | 0x60..=0x63 | 0x70 | 0x78 | 0x79 | 0x81 | 0x82 | 0x86 | 0x87 | 0x8B | 0x8C | 0x8E
            | 0xE0..=0xFF => 2,
            0x10..=0x17 | 0x1A | 0x1C..=0x21 | 0x25 | 0x26 | 0x29 | 0x2B | 0x2C | 0x2E | 0x2F | 0x34..=0x38 | 0x43
            | 0x45..=0x47 | 0x4F | 0x56..=0x58 | 0x5C..=0x5F | 0x64..=0x6F | 0x71..=0x77 | 0x7E | 0x7F | 0x85 | 0x88
            | 0x89 | 0x8D | 0xC0..=0xDF => 1,
            _ => 0,
        };
        op += 1;
    }
    takes
};

struct Machine<'p> {
    code: [&'p [u8]; 3],
    /// The program that was started, whichever one is running now.
    began: usize,
    which: usize,
    ip: usize,
    stack: Vec<i32>,
    room: usize,
    calls: Vec<Call>,
    known: Cow<'p, Known>,
    values: Cow<'p, [i32]>,
    store: Cow<'p, [i32]>,
    twilight: Cow<'p, Zone>,
    glyph: Zone,
    gs: State,
    ppem: i32,
    left: u64,
}

impl Machine<'_> {
    /// Runs one of the three programs from its start. False if it could not be run to its end.
    fn run(&mut self, which: usize) -> bool {
        (self.began, self.which, self.ip) = (which, which, 0);
        self.stack.clear();
        self.calls.clear();
        loop {
            let Some(&op) = self.code[self.which].get(self.ip) else { return self.calls.is_empty() };
            self.ip += 1;
            if self.spend(1).and_then(|()| self.step(op)).is_none() {
                return false;
            }
        }
    }

    fn spend(&mut self, steps: usize) -> Option<()> {
        self.left = self.left.checked_sub(steps as u64)?;
        Some(())
    }

    fn pop(&mut self) -> i32 {
        self.stack.pop().unwrap_or(0)
    }

    fn point(&mut self) -> usize {
        self.pop() as u32 as usize
    }

    fn push(&mut self, value: i32) -> Option<()> {
        if self.stack.len() >= self.room {
            return None;
        }
        self.stack.push(value);
        Some(())
    }

    /// How many points an instruction that takes several is to work on: none, if the stack has not that many.
    fn times(&mut self) -> usize {
        let times = std::mem::replace(&mut self.gs.times, 1).max(0) as usize;
        if times > self.stack.len() { 0 } else { times }
    }

    fn zone(&self, which: usize) -> &Zone {
        if which == 0 { &self.twilight } else { &self.glyph }
    }

    /// A zone to write to. The points every glyph starts from are copied the first time one is moved.
    fn zone_mut(&mut self, which: usize) -> Option<&mut Zone> {
        if which != 0 {
            return Some(&mut self.glyph);
        }
        if let Cow::Borrowed(all) = self.twilight {
            self.spend(all.now.len())?;
        }
        Some(self.twilight.to_mut())
    }

    fn now(&self, zone: usize, point: usize) -> Option<[i32; 2]> {
        self.zone(zone).now.get(point).copied()
    }

    fn first(&self, zone: usize, point: usize) -> Option<[i32; 2]> {
        self.zone(zone).first.get(point).copied()
    }

    fn has(&self, zone: usize, point: usize) -> bool {
        point < self.zone(zone).now.len()
    }

    /// Moves a point so that it measures `far` more than it did.
    fn nudge(&mut self, zone: usize, point: usize, far: i32) -> Option<()> {
        self.shift(zone, point, self.gs.step(far), true)
    }

    /// Moves a point by `by`, only the ways the program is moving points.
    fn shift(&mut self, zone: usize, point: usize, by: [i32; 2], set: bool) -> Option<()> {
        let go = self.gs.go;
        let zone = self.zone_mut(zone)?;
        if let (Some(at), Some(tag)) = (zone.now.get_mut(point), zone.tags.get_mut(point)) {
            for axis in 0..2 {
                if go[axis] != 0 {
                    at[axis] = at[axis].wrapping_add(by[axis]);
                    if set {
                        *tag |= SET[axis];
                    }
                }
            }
        }
        Some(())
    }

    /// Puts a point of the twilight zone somewhere, as if it had always been there.
    fn place(&mut self, point: usize, at: [i32; 2]) -> Option<()> {
        let zone = self.zone_mut(0)?;
        if let (Some(first), Some(now)) = (zone.first.get_mut(point), zone.now.get_mut(point)) {
            (*first, *now) = (at, at);
        }
        Some(())
    }

    /// How far the point a shift goes by has moved, and which point of which zone it is.
    fn moved(&self, op: u8) -> Option<(usize, usize, [i32; 2])> {
        let (zone, point) =
            if op & 1 != 0 { (self.gs.zones[0], self.gs.refs[1]) } else { (self.gs.zones[1], self.gs.refs[2]) };
        let far = along(apart(self.now(zone, point)?, self.first(zone, point)?), self.gs.measure);
        Some((zone, point, self.gs.step(far)))
    }

    fn call(&mut self, def: Def, times: i32) -> Option<()> {
        if times <= 0 {
            return Some(());
        }
        if self.calls.len() >= DEEP {
            return None;
        }
        self.calls.push(Call { which: self.which, back: self.ip, def, left: times });
        (self.which, self.ip) = (def.which, def.start);
        Some(())
    }

    /// Goes `by` bytes on from the instruction that asks for it.
    fn jump(&mut self, by: i32) -> Option<()> {
        let to = usize::try_from(self.ip as i64 - 1 + by as i64).ok()?;
        if by == 0 || self.calls.last().is_some_and(|call| to > call.def.end) {
            return None;
        }
        self.ip = to;
        Some(())
    }

    /// Passes over code that is not to be run: up to where an `IF` ends, or to its `ELSE`.
    fn skip(&mut self, or_else: bool) -> Option<()> {
        let code = self.code[self.which];
        let mut deep = 1;
        loop {
            let op = *code.get(self.ip)?;
            self.ip += long(code, self.ip)?;
            self.spend(1)?;
            match op {
                0x58 => deep += 1,
                0x1B if deep == 1 && or_else => return Some(()),
                0x59 if deep == 1 => return Some(()),
                0x59 => deep -= 1,
                _ => {}
            }
        }
    }

    /// Reads a definition: its code runs from here to the next `ENDF`.
    fn define(&mut self) -> Option<Def> {
        // Only the font's own programs say what its functions are.
        if self.began == GLYPH {
            return None;
        }
        let code = self.code[self.which];
        let start = self.ip;
        loop {
            match *code.get(self.ip)? {
                0x2C | 0x89 => return None,
                0x2D => break,
                _ => self.ip += long(code, self.ip)?,
            }
            self.spend(1)?;
        }
        self.ip += 1;
        Some(Def { which: self.which, start, end: self.ip - 1 })
    }

    /// The values an instruction carries with it go on the stack.
    fn carry(&mut self, count: usize, wide: bool) -> Option<()> {
        let code = self.code[self.which];
        let bytes = code.get(self.ip..self.ip + count * (1 + wide as usize))?;
        self.ip += bytes.len();
        self.spend(count)?;
        if self.stack.len() + count > self.room {
            return None;
        }
        if wide {
            self.stack.extend(bytes.chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]]) as i32));
        } else {
            self.stack.extend(bytes.iter().map(|&b| b as i32));
        }
        Some(())
    }

    /// One of the values the font measures by, to write to. They are copied the first time a glyph changes one.
    fn value(&mut self, at: usize) -> Option<Option<&mut i32>> {
        if at >= self.values.len() {
            return Some(None);
        }
        if let Cow::Borrowed(all) = self.values {
            self.spend(all.len())?;
        }
        Some(self.values.to_mut().get_mut(at))
    }

    fn step(&mut self, op: u8) -> Option<()> {
        let takes = TAKES[op as usize] as usize;
        if self.stack.len() < takes {
            // A program that asks for more than there is gets nothing at all.
            self.stack.clear();
            self.stack.resize(takes, 0);
        }
        let [z0, z1, z2] = self.gs.zones;
        match op {
            // Which way to measure, which way to move.
            0x00..=0x05 => {
                let axis = if op & 1 != 0 { [ONE, 0] } else { [0, ONE] };
                if op < 4 {
                    (self.gs.measure, self.gs.measured) = (axis, axis);
                }
                if !(2..4).contains(&op) {
                    self.gs.go = axis;
                }
                self.gs.aim();
            }
            0x06..=0x09 => {
                let (a, b) = (self.point(), self.point());
                if let (Some(p), Some(q)) = (self.now(z1, b), self.now(z2, a)) {
                    let way = line(p, q, op & 1 != 0);
                    if op < 8 {
                        (self.gs.measure, self.gs.measured) = (way, way);
                    } else {
                        self.gs.go = way;
                    }
                    self.gs.aim();
                }
            }
            0x0A | 0x0B => {
                let (y, x) = (self.pop() as i16, self.pop() as i16);
                if let Some(way) = unit(x as i32, y as i32) {
                    if op == 0x0A {
                        (self.gs.measure, self.gs.measured) = (way, way);
                    } else {
                        self.gs.go = way;
                    }
                    self.gs.aim();
                }
            }
            0x0C | 0x0D => {
                let way = if op == 0x0C { self.gs.measure } else { self.gs.go };
                self.push(way[0])?;
                self.push(way[1])?;
            }
            0x0E => {
                self.gs.go = self.gs.measure;
                self.gs.aim();
            }
            0x86 | 0x87 => {
                let (a, b) = (self.point(), self.point());
                if let (Some(p), Some(q), Some(was_p), Some(was_q)) =
                    (self.now(z1, b), self.now(z2, a), self.first(z1, b), self.first(z2, a))
                {
                    let across = op & 1 != 0 && was_p != was_q;
                    self.gs.measured = line(was_p, was_q, across);
                    self.gs.measure = line(p, q, across);
                    self.gs.aim();
                }
            }
            // A point goes where two lines cross.
            0x0F => {
                let (b1, b0, a1, a0, p) = (self.point(), self.point(), self.point(), self.point(), self.point());
                if let (Some(b0), Some(b1), Some(a0), Some(a1)) =
                    (self.now(z0, b0), self.now(z0, b1), self.now(z1, a0), self.now(z1, a1))
                {
                    let f = |v: [i32; 2]| [v[0] as f64, v[1] as f64];
                    let (da, db, d) = (f(apart(a1, a0)), f(apart(b1, b0)), f(apart(b0, a0)));
                    let cross = da[0] * db[1] - da[1] * db[0];
                    let at = if cross != 0.0 {
                        let t = (d[0] * db[1] - d[1] * db[0]) / cross;
                        add(a0, [(t * da[0]).round() as i32, (t * da[1]).round() as i32])
                    } else {
                        // Lines that never cross: half way between them.
                        let mid = |axis: usize| {
                            ((a0[axis] as i64 + a1[axis] as i64 + b0[axis] as i64 + b1[axis] as i64) / 4) as i32
                        };
                        [mid(0), mid(1)]
                    };
                    let zone = self.zone_mut(z2)?;
                    if let (Some(now), Some(tag)) = (zone.now.get_mut(p), zone.tags.get_mut(p)) {
                        *now = at;
                        *tag |= SET[0] | SET[1];
                    }
                }
            }
            0x10..=0x12 => self.gs.refs[(op - 0x10) as usize] = self.point(),
            0x13..=0x16 => {
                let zone = self.point();
                if zone > 1 {
                    return None;
                }
                match op {
                    0x16 => self.gs.zones = [zone; 3],
                    _ => self.gs.zones[(op - 0x13) as usize] = zone,
                }
            }
            0x17 => {
                let times = self.pop();
                if times < 0 {
                    return None;
                }
                self.gs.times = times.min(0xFFFF);
            }
            0x18 => self.gs.round = Round::Grid,
            0x19 => self.gs.round = Round::Half,
            0x3D => self.gs.round = Round::Double,
            0x7A => self.gs.round = Round::Off,
            0x7C => self.gs.round = Round::Up,
            0x7D => self.gs.round = Round::Down,
            0x76 | 0x77 => {
                let how = self.pop();
                // The grid is a pixel wide, or the diagonal of half of one.
                let grid = if op == 0x76 { 0x4000 } else { 0x2D41 };
                let period = match how & 0xC0 {
                    0 => grid / 2,
                    0x80 => grid * 2,
                    _ => grid,
                };
                let phase = period * ((how & 0x30) >> 4) / 4;
                let threshold = if how & 15 == 0 { period - 1 } else { ((how & 15) - 4) * period / 8 };
                self.gs.round =
                    Round::Own { period: period >> 8, phase: phase >> 8, threshold: threshold >> 8, halves: op == 0x77 };
            }
            0x1A => self.gs.least = self.pop(),
            0x1D => self.gs.near = self.pop(),
            0x1E => self.gs.width_near = self.pop(),
            0x1F => self.gs.width = self.pop().wrapping_mul(PIXEL),
            0x4D => self.gs.flip = true,
            0x4E => self.gs.flip = false,
            0x5E => self.gs.delta_from = self.pop() as u16 as i32,
            0x5F => {
                let step = self.pop();
                if !(0..=6).contains(&step) {
                    return None;
                }
                self.gs.delta_step = step;
            }
            0x8E => {
                let (which, value) = (self.pop(), self.pop());
                if !(1..=3).contains(&which) {
                    return None;
                }
                let bit = 1 << (which - 1);
                if value != 0 && value != bit {
                    return None;
                }
                // What is to hold for every glyph is for the size's program to say.
                if self.began == SIZE {
                    self.gs.control = self.gs.control & !bit | value;
                }
            }
            // Things said for whoever fills the outline: nothing to do with where its points are.
            0x4F | 0x7E | 0x7F | 0x85 | 0x8D => {
                self.pop();
            }

            // The stack.
            0x20 => {
                let top = self.pop();
                self.push(top)?;
                self.push(top)?;
            }
            0x21 => {
                self.pop();
            }
            0x22 => self.stack.clear(),
            0x23 => {
                let (a, b) = (self.pop(), self.pop());
                self.push(a)?;
                self.push(b)?;
            }
            0x24 => self.push(self.stack.len() as i32)?,
            0x25 => {
                let down = self.point();
                let value = if (1..=self.stack.len()).contains(&down) { self.stack[self.stack.len() - down] } else { 0 };
                self.push(value)?;
            }
            0x26 => {
                let down = self.point();
                if (1..=self.stack.len()).contains(&down) {
                    let value = self.stack.remove(self.stack.len() - down);
                    self.spend(down)?;
                    self.push(value)?;
                }
            }
            0x8A => {
                let from = self.stack.len() - 3;
                self.stack[from..].rotate_left(1);
            }
            0x40 | 0x41 => {
                let count = *self.code[self.which].get(self.ip)? as usize;
                self.ip += 1;
                self.carry(count, op == 0x41)?;
            }
            0xB0..=0xB7 => self.carry((op - 0xB0) as usize + 1, false)?,
            0xB8..=0xBF => self.carry((op - 0xB8) as usize + 1, true)?,

            // What the font keeps: values to measure by, and a place to put things.
            0x42 => {
                let (value, at) = (self.pop(), self.point());
                if at < self.store.len() {
                    if let Cow::Borrowed(all) = self.store {
                        self.spend(all.len())?;
                    }
                    self.store.to_mut()[at] = value;
                }
            }
            0x43 => {
                let at = self.point();
                self.push(self.store.get(at).copied().unwrap_or(0))?;
            }
            0x44 | 0x70 => {
                let (value, at) = (self.pop(), self.point());
                if let Some(kept) = self.value(at)? {
                    *kept = if op == 0x70 { value.wrapping_mul(PIXEL) } else { value };
                }
            }
            0x45 => {
                let at = self.point();
                self.push(self.values.get(at).copied().unwrap_or(0))?;
            }

            // Sums and comparisons.
            0x50..=0x55 | 0x5A | 0x5B | 0x60..=0x63 | 0x8B | 0x8C => {
                let (b, a) = (self.pop(), self.pop());
                self.push(match op {
                    0x50 => (a < b) as i32,
                    0x51 => (a <= b) as i32,
                    0x52 => (a > b) as i32,
                    0x53 => (a >= b) as i32,
                    0x54 => (a == b) as i32,
                    0x55 => (a != b) as i32,
                    0x5A => (a != 0 && b != 0) as i32,
                    0x5B => (a != 0 || b != 0) as i32,
                    0x60 => a.wrapping_add(b),
                    0x61 => a.wrapping_sub(b),
                    0x62 if b == 0 => return None,
                    0x62 => (a as i64 * PIXEL as i64 / b as i64) as i32,
                    0x63 => muldiv(a, b, PIXEL),
                    0x8B => a.max(b),
                    _ => a.min(b),
                })?;
            }
            0x56 | 0x57 | 0x5C | 0x64..=0x6F => {
                let a = self.pop();
                self.push(match op {
                    0x56 => (self.gs.round(a) & 127 == 64) as i32,
                    0x57 => (self.gs.round(a) & 127 == 0) as i32,
                    0x5C => (a == 0) as i32,
                    0x64 => a.wrapping_abs(),
                    0x65 => a.wrapping_neg(),
                    0x66 => a & !63,
                    0x67 => a.wrapping_add(63) & !63,
                    0x68..=0x6B => self.gs.round(a),
                    _ => a,
                })?;
            }

            // Which way the program goes.
            0x58 => {
                if self.pop() == 0 {
                    self.skip(true)?;
                }
            }
            0x1B => self.skip(false)?,
            0x59 => {}
            0x1C => {
                let by = self.pop();
                self.jump(by)?;
            }
            0x78 | 0x79 => {
                let (when, by) = (self.pop(), self.pop());
                if (when != 0) == (op == 0x78) {
                    self.jump(by)?;
                }
            }
            0x2C => {
                let number = self.point();
                let def = self.define()?;
                if number > 0xFFFF {
                    return None;
                }
                let functions = &mut self.known.to_mut().functions;
                if functions.len() <= number {
                    functions.resize(number + 1, None);
                }
                functions[number] = Some(def);
            }
            0x89 => {
                let which = u8::try_from(self.pop()).ok()?;
                let def = self.define()?;
                let instructions = &mut self.known.to_mut().instructions;
                match instructions.iter_mut().find(|(op, _)| *op == which) {
                    Some(known) => known.1 = def,
                    None => instructions.push((which, def)),
                }
            }
            0x2A | 0x2B => {
                let number = self.point();
                let times = if op == 0x2A { self.pop() } else { 1 };
                let def = (*self.known.functions.get(number)?)?;
                self.call(def, times)?;
            }
            0x2D => {
                let call = self.calls.last_mut()?;
                call.left -= 1;
                if call.left > 0 {
                    self.ip = call.def.start;
                } else {
                    (self.which, self.ip) = (call.which, call.back);
                    self.calls.pop();
                }
            }

            // What the program can find out.
            0x4B | 0x4C => self.push(self.ppem)?,
            0x88 => {
                let what = self.pop();
                // Which machine this is, and that it draws in greys.
                self.push(if what & 1 != 0 { 35 } else { 0 } | if what & 32 != 0 { 1 << 12 } else { 0 })?;
            }
            0x46 | 0x47 => {
                let p = self.point();
                let at = if op == 0x46 {
                    self.now(z2, p).map(|at| along(at, self.gs.measure))
                } else {
                    self.first(z2, p).map(|at| along(at, self.gs.measured))
                };
                self.push(at.unwrap_or(0))?;
            }
            0x49 | 0x4A => {
                let (a, b) = (self.point(), self.point());
                let far = if op == 0x49 {
                    self.now(z0, b).zip(self.now(z1, a)).map(|(p, q)| along(apart(p, q), self.gs.measure))
                } else {
                    self.first(z0, b).zip(self.first(z1, a)).map(|(p, q)| along(apart(p, q), self.gs.measured))
                };
                self.push(far.unwrap_or(0))?;
            }

            // Points moved one at a time.
            0x2E | 0x2F => {
                let p = self.point();
                if let Some(at) = self.now(z0, p) {
                    let is = along(at, self.gs.measure);
                    let far = if op & 1 != 0 { self.gs.round(is).wrapping_sub(is) } else { 0 };
                    self.nudge(z0, p, far)?;
                    (self.gs.refs[0], self.gs.refs[1]) = (p, p);
                }
            }
            0x3E | 0x3F => {
                let (value, p) = (self.point(), self.point());
                if let (Some(mut want), true) = (self.values.get(value).copied(), self.has(z0, p)) {
                    if z0 == 0 {
                        self.place(p, self.gs.stretch(want))?;
                    }
                    let is = self.now(z0, p).map_or(0, |at| along(at, self.gs.measure));
                    if op & 1 != 0 {
                        // A value too far from what the outline says is not meant for this point.
                        if want.wrapping_sub(is).wrapping_abs() > self.gs.near {
                            want = is;
                        }
                        want = self.gs.round(want);
                    }
                    self.nudge(z0, p, want.wrapping_sub(is))?;
                }
                (self.gs.refs[0], self.gs.refs[1]) = (p, p);
            }
            0x3A | 0x3B => {
                let (far, p) = (self.pop(), self.point());
                let from = self.gs.refs[0];
                if let (Some(at_from), Some(was_from), true) = (self.now(z0, from), self.first(z0, from), self.has(z1, p)) {
                    if z1 == 0 {
                        self.place(p, add(was_from, self.gs.step(far)))?;
                    }
                    let is = self.now(z1, p).map_or(0, |at| along(apart(at, at_from), self.gs.measure));
                    self.nudge(z1, p, far.wrapping_sub(is))?;
                    (self.gs.refs[1], self.gs.refs[2]) = (from, p);
                    if op & 1 != 0 {
                        self.gs.refs[0] = p;
                    }
                }
            }
            0xC0..=0xDF => {
                let p = self.point();
                let from = self.gs.refs[0];
                if let (Some(was), Some(was_from), Some(at), Some(at_from)) =
                    (self.first(z1, p), self.first(z0, from), self.now(z1, p), self.now(z0, from))
                {
                    let mut was = along(apart(was, was_from), self.gs.measured);
                    if self.gs.width_near > 0 {
                        was = self.gs.one_width(was);
                    }
                    let mut far = if op & 4 != 0 { self.gs.round(was) } else { was };
                    if op & 8 != 0 {
                        far = self.gs.at_least(far, was);
                    }
                    let is = along(apart(at, at_from), self.gs.measure);
                    self.nudge(z1, p, far.wrapping_sub(is))?;
                }
                (self.gs.refs[1], self.gs.refs[2]) = (from, p);
                if op & 16 != 0 {
                    self.gs.refs[0] = p;
                }
            }
            0xE0..=0xFF => {
                let (value, p) = (self.pop(), self.point());
                let from = self.gs.refs[0];
                // The value before the first is nothing at all.
                let want = if value == -1 { Some(0) } else { self.values.get(value as u32 as usize).copied() };
                if let (Some(want), Some(was_from), Some(at_from), true) =
                    (want, self.first(z0, from), self.now(z0, from), self.has(z1, p))
                {
                    let mut want = self.gs.one_width(want);
                    if z1 == 0 {
                        self.place(p, add(was_from, self.gs.stretch(want)))?;
                    }
                    let was = self.first(z1, p).map_or(0, |was| along(apart(was, was_from), self.gs.measured));
                    let is = self.now(z1, p).map_or(0, |at| along(apart(at, at_from), self.gs.measure));
                    if self.gs.flip && (was ^ want) < 0 {
                        want = want.wrapping_neg();
                    }
                    let mut far = want;
                    if op & 4 != 0 {
                        // A value too far from what the outline says is not meant for these two points.
                        if z0 == z1 && want.wrapping_sub(was).wrapping_abs() > self.gs.near {
                            far = was;
                        }
                        far = self.gs.round(far);
                    }
                    if op & 8 != 0 {
                        far = self.gs.at_least(far, was);
                    }
                    self.nudge(z1, p, far.wrapping_sub(is))?;
                }
                (self.gs.refs[1], self.gs.refs[2]) = (from, p);
                if op & 16 != 0 {
                    self.gs.refs[0] = p;
                }
            }
            0x48 => {
                let (want, p) = (self.pop(), self.point());
                if let Some(at) = self.now(z2, p) {
                    self.nudge(z2, p, want.wrapping_sub(along(at, self.gs.measure)))?;
                    if z2 == 0 {
                        let zone = self.zone_mut(0)?;
                        zone.first[p] = zone.now[p];
                    }
                }
            }
            0x27 => {
                let (a, b) = (self.point(), self.point());
                if let (Some(p), Some(q)) = (self.now(z0, a), self.now(z1, b)) {
                    let half = along(apart(p, q), self.gs.measure) / 2;
                    self.nudge(z1, b, half)?;
                    self.nudge(z0, a, half.wrapping_neg())?;
                }
            }
            0x29 => {
                let p = self.point();
                let go = self.gs.go;
                if let Some(tag) = self.zone_mut(z0)?.tags.get_mut(p) {
                    for axis in 0..2 {
                        if go[axis] != 0 {
                            *tag &= !SET[axis];
                        }
                    }
                }
            }

            // Points moved several at a time.
            0x32 | 0x33 => {
                let by = self.moved(op);
                for _ in 0..self.times() {
                    let p = self.point();
                    if let Some((_, _, by)) = by {
                        self.shift(z2, p, by, true)?;
                    }
                }
            }
            0x34..=0x37 => {
                let which = self.point();
                let whole = op >= 0x36;
                let all = self.zone(z2);
                // The twilight zone has no contours: it is one.
                let points = if z2 == 0 {
                    (which == 0 || whole).then_some(0..all.now.len())
                } else if whole {
                    Some(0..all.ends.last().map_or(0, |end| end + 1))
                } else {
                    let from = if which == 0 { Some(0) } else { all.ends.get(which - 1).map(|end| end + 1) };
                    from.zip(all.ends.get(which)).map(|(from, end)| from..end + 1)
                };
                if let (Some(points), Some((zone, point, by)), true) = (points, self.moved(op), which < 2 || !whole) {
                    let points = points.start..points.end.min(self.zone(z2).now.len());
                    self.spend(points.len())?;
                    for p in points {
                        if zone != z2 || point != p {
                            // Shifting a whole zone leaves its points as free as they were.
                            self.shift(z2, p, by, !whole)?;
                        }
                    }
                }
            }
            0x38 => {
                let far = self.pop();
                let by = self.gs.stretch(far);
                for _ in 0..self.times() {
                    let p = self.point();
                    self.shift(z2, p, by, true)?;
                }
            }
            0x39 => {
                let (a, b) = (self.gs.refs[1], self.gs.refs[2]);
                let was_from = self.first(z0, a);
                let (was_all, all) = match (was_from, self.now(z0, a), self.first(z1, b), self.now(z1, b)) {
                    (Some(was_from), Some(from), Some(was), Some(at)) => {
                        (along(apart(was, was_from), self.gs.measured), along(apart(at, from), self.gs.measure))
                    }
                    _ => (0, 0),
                };
                for _ in 0..self.times() {
                    let p = self.point();
                    if let (Some(was_from), Some(from), Some(was), Some(at)) =
                        (was_from, self.now(z0, a), self.first(z2, p), self.now(z2, p))
                    {
                        let was = along(apart(was, was_from), self.gs.measured);
                        let want = if was == 0 || was_all == 0 { was } else { muldiv(was, all, was_all) };
                        self.nudge(z2, p, want.wrapping_sub(along(apart(at, from), self.gs.measure)))?;
                    }
                }
            }
            0x3C => {
                for _ in 0..self.times() {
                    let p = self.point();
                    if let (Some(from), Some(at)) = (self.now(z0, self.gs.refs[0]), self.now(z1, p)) {
                        self.nudge(z1, p, along(apart(at, from), self.gs.measure).wrapping_neg())?;
                    }
                }
            }
            0x30 | 0x31 => {
                self.spend(self.glyph.now.len())?;
                self.smooth((op == 0x30) as usize);
            }
            0x80 => {
                for _ in 0..self.times() {
                    let p = self.point();
                    if let Some(tag) = self.glyph.tags.get_mut(p) {
                        *tag ^= ON;
                    }
                }
            }
            0x81 | 0x82 => {
                let (last, first) = (self.point(), self.point());
                if first <= last && last < self.glyph.tags.len() {
                    self.spend(last - first)?;
                    for tag in &mut self.glyph.tags[first..=last] {
                        *tag = if op == 0x81 { *tag | ON } else { *tag & !ON };
                    }
                }
            }

            // Nudges for one size only.
            0x5D | 0x71..=0x75 => {
                let pairs = self.pop();
                let sizes = self.gs.delta_from
                    + match op {
                        0x5D | 0x73 => 0,
                        0x71 | 0x74 => 16,
                        _ => 32,
                    };
                for _ in 0..pairs.max(0) {
                    if self.stack.len() < 2 {
                        self.stack.clear();
                        break;
                    }
                    let (what, how) = (self.point(), self.pop());
                    if sizes + ((how >> 4) & 15) != self.ppem {
                        continue;
                    }
                    let steps = (how & 15) - 8;
                    let far = (steps + (steps >= 0) as i32) * (1 << (6 - self.gs.delta_step));
                    if op < 0x73 {
                        if self.has(z0, what) {
                            self.nudge(z0, what, far)?;
                        }
                    } else if let Some(kept) = self.value(what)? {
                        *kept = kept.wrapping_add(far);
                    }
                }
            }

            // Anything else is an instruction of the font's own, or nothing this machine knows.
            _ => {
                let def = self.known.instructions.iter().find(|(known, _)| *known == op)?.1;
                self.call(def, 1)?;
            }
        }
        Some(())
    }

    /// The points no program set go along with the ones on either side of them that it did.
    fn smooth(&mut self, axis: usize) {
        let Zone { first, now, tags, ends } = &mut self.glyph;
        let set = |p: usize| tags[p] & SET[axis] != 0;
        let mut from = 0;
        for &end in ends.iter() {
            if end < from || end >= now.len() {
                continue;
            }
            let start = from;
            from = end + 1;
            let Some(lead) = (start..=end).find(|&p| set(p)) else { continue };
            let mut last = lead;
            for p in lead + 1..=end {
                if set(p) {
                    between(first, now, axis, last + 1..p, last, p);
                    last = p;
                }
            }
            if last == lead {
                let by = now[lead][axis].wrapping_sub(first[lead][axis]);
                for p in (start..=end).filter(|&p| p != lead) {
                    now[p][axis] = now[p][axis].wrapping_add(by);
                }
            } else {
                between(first, now, axis, last + 1..end + 1, last, lead);
                between(first, now, axis, start..lead, last, lead);
            }
        }
    }
}

/// Points between two that were set: those that were between them stay between them, in proportion, and
/// those that were beyond go along with the nearer one.
fn between(first: &[[i32; 2]], now: &mut [[i32; 2]], axis: usize, points: std::ops::Range<usize>, a: usize, b: usize) {
    let (a, b) = if first[a][axis] > first[b][axis] { (b, a) } else { (a, b) };
    let (was_a, was_b, at_a, at_b) = (first[a][axis], first[b][axis], now[a][axis], now[b][axis]);
    for p in points {
        let was = first[p][axis];
        now[p][axis] = if was <= was_a {
            was.wrapping_add(at_a.wrapping_sub(was_a))
        } else if was >= was_b {
            was.wrapping_add(at_b.wrapping_sub(was_b))
        } else {
            at_a.wrapping_add(muldiv(was.wrapping_sub(was_a), at_b.wrapping_sub(at_a), was_b.wrapping_sub(was_a)))
        };
    }
}

/// A font's programs, with what the first two leave for every glyph's to start from. It keeps its own
/// copy of the two, so it outlives the reading of the font it was made from.
pub(crate) struct Programs {
    code: [Vec<u8>; 2],
    known: Known,
    values: Vec<i32>,
    store: Vec<i32>,
    twilight: Zone,
    gs: State,
    room: usize,
    ppem: i32,
}

impl Programs {
    /// Runs the font's program and the one for the size. `None` if either cannot be run to its end.
    ///
    /// `limits` is the table where the font says how much room its programs need.
    pub(crate) fn new(font: &[u8], size: &[u8], values: &[u8], limits: &[u8], ppem: u16) -> Option<Programs> {
        let limit = |at: usize| read_u16(limits, at).unwrap_or(0) as usize;
        let values: Vec<i32> =
            (0..values.len() / 2).filter_map(|i| read_i16(values, 2 * i)).map(|v| v as i32 * PIXEL).collect();
        let mut machine = Machine {
            code: [font, size, &[]],
            began: FONT,
            which: FONT,
            ip: 0,
            stack: Vec::new(),
            room: limit(24) + 32,
            calls: Vec::new(),
            known: Cow::Owned(Known::default()),
            left: STEPS * (font.len() + size.len() + values.len()) as u64 + SPARE,
            values: Cow::Owned(values),
            store: Cow::Owned(vec![0; limit(18)]),
            twilight: Cow::Owned(Zone::blank(limit(16) + 4)),
            glyph: Zone::default(),
            gs: State::new(),
            ppem: ppem as i32,
        };
        if !machine.run(FONT) {
            return None;
        }
        machine.gs = State::new();
        if !machine.run(SIZE) {
            return None;
        }
        Some(Programs {
            code: [font.to_vec(), size.to_vec()],
            known: machine.known.into_owned(),
            values: machine.values.into_owned(),
            store: machine.store.into_owned(),
            twilight: machine.twilight.into_owned(),
            gs: machine.gs,
            room: machine.room,
            ppem: machine.ppem,
        })
    }

    /// Runs a glyph's program on its points, taking the steps it needs out of `left`. False if it could not be
    /// run to its end; the points are then wherever it left them.
    pub(crate) fn fit(&self, glyph: &mut Zone, code: &[u8], left: &mut u64) -> bool {
        // The font may say its glyphs are not to be touched, or that they start from scratch.
        if self.gs.control & 1 != 0 {
            return true;
        }
        let mut gs = if self.gs.control & 2 != 0 { State::new() } else { self.gs.clone() };
        gs.fresh();
        let mut machine = Machine {
            code: [&self.code[FONT], &self.code[SIZE], code],
            began: GLYPH,
            which: GLYPH,
            ip: 0,
            stack: Vec::new(),
            room: self.room,
            calls: Vec::new(),
            known: Cow::Borrowed(&self.known),
            values: Cow::Borrowed(&self.values),
            store: Cow::Borrowed(&self.store),
            twilight: Cow::Borrowed(&self.twilight),
            left: *left,
            glyph: std::mem::take(glyph),
            gs,
            ppem: self.ppem,
        };
        let done = machine.run(GLYPH);
        (*glyph, *left) = (machine.glyph, machine.left);
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A font's programs, with room for sixteen kept values, sixteen points of its own and a stack of 64.
    fn programs(font: &[u8], size: &[u8], values: &[i16]) -> Option<Programs> {
        let mut limits = [0u8; 32];
        limits[16..18].copy_from_slice(&16u16.to_be_bytes());
        limits[18..20].copy_from_slice(&16u16.to_be_bytes());
        limits[24..26].copy_from_slice(&64u16.to_be_bytes());
        let values: Vec<u8> = values.iter().flat_map(|v| v.to_be_bytes()).collect();
        Programs::new(font, size, &values, &limits, 1000)
    }

    /// A box with a point half way along its foot, a smaller box inside it, and the four side points.
    fn boxes() -> Zone {
        let mut zone = Zone::default();
        let outline = [[0, 0], [50, 0], [100, 0], [100, 100], [0, 100], [40, 40], [60, 40], [60, 60], [40, 60]];
        for [x, y] in outline.into_iter().chain([[0, 0], [120, 0], [0, 100], [0, -20]]) {
            zone.push([x * PIXEL, y * PIXEL], ON);
        }
        zone.ends = vec![4, 8];
        zone
    }

    fn fit(programs: &Programs, code: &[u8]) -> Option<Zone> {
        let (mut zone, mut left) = (boxes(), 10_000);
        programs.fit(&mut zone, code, &mut left).then_some(zone)
    }

    /// Where the points are across, in units, after a program.
    fn across(programs: &Programs, code: &[u8]) -> Vec<i32> {
        fit(programs, code).expect("the program runs to its end").now.iter().map(|at| at[0] / PIXEL).collect()
    }

    /// What a program leaves on top of the stack, seen as where the first point is put across by it.
    fn top_of(programs: &Programs, code: &[u8]) -> Option<i32> {
        // The point's number has to be under the value, so it goes on first.
        Some(fit(programs, &[&[0xB0, 0], code, &[0x48]].concat())?.now[0][0])
    }

    fn top(code: &[u8]) -> Option<i32> {
        top_of(&programs(&[], &[], &[])?, code)
    }

    /// The instruction that puts these bytes on the stack, and them.
    fn b(values: &[u8]) -> Vec<u8> {
        [&[0xB0 + values.len() as u8 - 1], values].concat()
    }

    /// The same for values that do not fit in a byte.
    fn w(values: &[i16]) -> Vec<u8> {
        let wide: Vec<u8> = values.iter().flat_map(|v| v.to_be_bytes()).collect();
        [&[0xB8 + values.len() as u8 - 1][..], &wide].concat()
    }

    fn after(values: &[u8], ops: &[u8]) -> Option<i32> {
        top(&[&b(values)[..], ops].concat())
    }

    #[test]
    fn sums() {
        assert_eq!(after(&[3, 4], &[0x60]), Some(7));
        assert_eq!(after(&[5, 3], &[0x61]), Some(2));
        assert_eq!(after(&[192, 128], &[0x62]), Some(96));
        assert_eq!(after(&[96, 128], &[0x63]), Some(192));
        assert_eq!(after(&[5], &[0x65]), Some(-5));
        assert_eq!(after(&[5], &[0x65, 0x64]), Some(5));
        assert_eq!(after(&[100], &[0x66]), Some(64));
        assert_eq!(after(&[100], &[0x67]), Some(128));
        assert_eq!(after(&[3, 9], &[0x8B]), Some(9));
        assert_eq!(after(&[3, 9], &[0x8C]), Some(3));
        // Dividing by nothing is where a program stops.
        assert_eq!(after(&[3, 0], &[0x62]), None);
    }

    #[test]
    fn comparisons() {
        for (values, op, is) in [
            ([1, 2], 0x50, 1),
            ([2, 2], 0x50, 0),
            ([2, 2], 0x51, 1),
            ([3, 2], 0x52, 1),
            ([2, 3], 0x53, 0),
            ([2, 2], 0x54, 1),
            ([2, 2], 0x55, 0),
            ([1, 0], 0x5A, 0),
            ([1, 0], 0x5B, 1),
        ] {
            assert_eq!(after(&values, &[op]), Some(is), "{op:#x} on {values:?}");
        }
        assert_eq!(after(&[0], &[0x5C]), Some(1));
        assert_eq!(after(&[7], &[0x5C]), Some(0));
    }

    #[test]
    fn rounding() {
        assert_eq!(after(&[100], &[0x68]), Some(128));
        assert_eq!(after(&[95], &[0x68]), Some(64));
        assert_eq!(top(&[&[0x19][..], &b(&[100]), &[0x68]].concat()), Some(96));
        assert_eq!(top(&[&[0x7D][..], &b(&[100]), &[0x68]].concat()), Some(64));
        assert_eq!(top(&[&[0x7C][..], &b(&[70]), &[0x68]].concat()), Some(128));
        assert_eq!(top(&[&[0x3D][..], &b(&[100]), &[0x68]].concat()), Some(96));
        assert_eq!(top(&[&[0x7A][..], &b(&[100]), &[0x68]].concat()), Some(100));
        assert_eq!(after(&[100], &[0x6C]), Some(100));
        // A grid of the program's own: a pixel wide, from half way up; then the same a quarter of a pixel off.
        assert_eq!(top(&[&b(&[0x48])[..], &[0x76], &b(&[100]), &[0x68]].concat()), Some(128));
        assert_eq!(top(&[&b(&[0x58])[..], &[0x76], &b(&[100]), &[0x68]].concat()), Some(80));
        // Odd and even are said of the rounded value.
        assert_eq!(after(&[70], &[0x56]), Some(1));
        assert_eq!(after(&[100], &[0x56]), Some(0));
        assert_eq!(after(&[100], &[0x57]), Some(1));
        // A negative value rounds as far from nothing as a positive one.
        assert_eq!(top(&[&w(&[-100])[..], &[0x68]].concat()), Some(-128));
    }

    #[test]
    fn the_stack() {
        assert_eq!(after(&[1, 2, 3], &[0x8A, 0x23, 0x21, 0x23, 0x21]), Some(1));
        assert_eq!(after(&[7], &[0x20, 0x60]), Some(14));
        assert_eq!(after(&[5, 3], &[0x23, 0x61]), Some(-2));
        assert_eq!(after(&[9, 9], &[0x24, 0x23, 0x21, 0x23, 0x21]), Some(3));
        assert_eq!(after(&[7, 8, 2], &[0x25, 0x60, 0x60]), Some(22));
        assert_eq!(after(&[7, 8, 2], &[0x26, 0x61]), Some(1));
        assert_eq!(after(&[7, 8], &[0x22]), Some(0));
        // A program that takes more than there is gets nothing.
        assert_eq!(top(&[0x60, 0x60]), Some(0));
        // Values wider than a byte, and many at once.
        assert_eq!(top(&[&w(&[-300, 1000])[..], &[0x60]].concat()), Some(700));
        assert_eq!(top(&[0x40, 3, 1, 2, 3, 0x60, 0x60]), Some(6));
        assert_eq!(top(&[0x41, 2, 0x01, 0x00, 0xFF, 0xFF, 0x60]), Some(255));
    }

    #[test]
    fn which_way_it_goes() {
        let choose = |when: u8| top(&[&b(&[when])[..], &[0x58], &b(&[5]), &[0x1B], &b(&[6]), &[0x59]].concat());
        assert_eq!(choose(1), Some(5));
        assert_eq!(choose(0), Some(6));
        // What is passed over may have choices of its own.
        let nested = [&b(&[0])[..], &[0x58], &b(&[1]), &[0x58], &b(&[5]), &[0x1B], &b(&[7]), &[0x59, 0x1B], &b(&[6]), &[0x59]];
        assert_eq!(top(&nested.concat()), Some(6));
        // Jumps are counted from the instruction that makes them.
        assert_eq!(top(&[0xB0, 3, 0x1C, 0xB0, 99, 0xB0, 5]), Some(5));
        assert_eq!(top(&[0xB1, 3, 1, 0x78, 0xB0, 99, 0xB0, 5]), Some(5));
        assert_eq!(top(&[0xB1, 3, 0, 0x79, 0xB0, 99, 0xB0, 5]), Some(5));
        assert_eq!(top(&[0xB1, 3, 0, 0x78, 0xB0, 5]), Some(5));
    }

    #[test]
    fn functions() {
        // Function 0 adds one; instruction 0x91 doubles.
        let font = [&b(&[0])[..], &[0x2C], &b(&[1]), &[0x60, 0x2D], &b(&[0x91]), &[0x89], &b(&[128]), &[0x63, 0x2D]].concat();
        let known = programs(&font, &[], &[]).unwrap();
        assert_eq!(top_of(&known, &[&b(&[10, 0])[..], &[0x2B]].concat()), Some(11));
        assert_eq!(top_of(&known, &[&b(&[10, 5, 0])[..], &[0x2A]].concat()), Some(15));
        assert_eq!(top_of(&known, &[&b(&[5])[..], &[0x91]].concat()), Some(10));
        // A function nobody defined, an instruction nobody knows.
        assert_eq!(top_of(&known, &[&b(&[10, 1])[..], &[0x2B]].concat()), None);
        assert_eq!(top_of(&known, &[0x92]), None);
        // Only the font's own programs say what its functions are.
        assert!(fit(&known, &[&b(&[1])[..], &[0x2C, 0x2D]].concat()).is_none());
        // A definition that never ends is no font's program.
        assert!(programs(&[0xB0, 0, 0x2C, 0xB0, 1], &[], &[]).is_none());
    }

    #[test]
    fn what_the_font_keeps() {
        let size = [&b(&[3, 77])[..], &[0x42]].concat();
        let kept = programs(&[], &size, &[100, -20]).unwrap();
        assert_eq!(top_of(&kept, &[&b(&[3])[..], &[0x43]].concat()), Some(77));
        assert_eq!(top_of(&kept, &[&b(&[0])[..], &[0x45]].concat()), Some(6400));
        assert_eq!(top_of(&kept, &[&b(&[1])[..], &[0x45]].concat()), Some(-1280));
        assert_eq!(top_of(&kept, &[&b(&[1, 7])[..], &[0x70], &b(&[1]), &[0x45]].concat()), Some(448));
        assert_eq!(top_of(&kept, &[&b(&[1, 7])[..], &[0x44], &b(&[1]), &[0x45]].concat()), Some(7));
        // Beyond what the font has, nothing is kept and nothing is read.
        assert_eq!(top_of(&kept, &[&b(&[99, 7])[..], &[0x42], &b(&[99]), &[0x43]].concat()), Some(0));
        // What one glyph writes, the next does not find.
        assert!(fit(&kept, &[&b(&[3, 1])[..], &[0x42], &b(&[0, 1]), &[0x44]].concat()).is_some());
        assert_eq!(top_of(&kept, &[&b(&[3])[..], &[0x43]].concat()), Some(77));
        assert_eq!(top_of(&kept, &[&b(&[0])[..], &[0x45]].concat()), Some(6400));
    }

    #[test]
    fn what_a_program_can_find_out() {
        assert_eq!(after(&[1], &[0x88]), Some(35));
        assert_eq!(top(&[0x4B]), Some(1000));
        // Where a point is, and how far two are apart, now and before.
        let moved = [&b(&[2, 128])[..], &[0x38]].concat();
        assert_eq!(top(&[&moved[..], &b(&[2]), &[0x46]].concat()), Some(6528));
        assert_eq!(top(&[&moved[..], &b(&[2]), &[0x47]].concat()), Some(6400));
        assert_eq!(top(&[&moved[..], &b(&[2, 1]), &[0x49]].concat()), Some(3328));
        assert_eq!(top(&[&moved[..], &b(&[2, 1]), &[0x4A]].concat()), Some(3200));
        // Along the line from the first corner to the one opposite, the corner between them is as far as
        // the side is long over the root of two.
        assert_eq!(top(&[&b(&[3, 0])[..], &[0x06], &b(&[2]), &[0x46, 0x01]].concat()), Some(4525));
    }

    #[test]
    fn points_moved_one_at_a_time() {
        let plain = programs(&[], &[], &[30]).unwrap();
        let x = |code: &[&[u8]]| across(&plain, &code.concat());
        assert_eq!(x(&[&b(&[2, 128]), &[0x38]])[2], 102);
        // Up and down instead of across.
        let up = fit(&plain, &[&[0x00][..], &b(&[2, 128]), &[0x38]].concat()).unwrap();
        assert_eq!(up.now[2], [100 * PIXEL, 128]);
        // So far from another point.
        assert_eq!(x(&[&b(&[0]), &[0x10], &b(&[2]), &w(&[3200]), &[0x3A]])[2], 50);
        // Where one of the font's values says, from nothing or from another point.
        assert_eq!(x(&[&b(&[2, 0]), &[0x3E]])[2], 30);
        assert_eq!(x(&[&b(&[0]), &[0x10], &b(&[2, 0]), &[0xE0]])[2], 30);
        // The value goes the way the outline went, unless the program says not to turn it.
        assert_eq!(x(&[&b(&[2]), &[0x10], &b(&[0, 0]), &[0xE0]])[0], 70);
        assert_eq!(x(&[&[0x4E], &b(&[2]), &[0x10], &b(&[0, 0]), &[0xE0]])[0], 130);
        // As far from a point that moved as it was.
        assert_eq!(x(&[&b(&[0]), &w(&[640]), &[0x38], &b(&[0]), &[0x10], &b(&[2]), &[0xC0]])[2], 110);
        // In line with another.
        assert_eq!(x(&[&b(&[5]), &[0x10], &b(&[0]), &[0x3C]])[0], 40);
        // Half way between two that moved apart, as it was.
        assert_eq!(x(&[&b(&[2]), &w(&[6400]), &[0x38], &b(&[0]), &[0x11], &b(&[2]), &[0x12], &b(&[1]), &[0x39]])[1], 100);
        // Where two lines cross.
        let crossed = fit(&plain, &[&b(&[5, 0, 3, 2, 4])[..], &[0x0F]].concat()).unwrap();
        assert_eq!(crossed.now[5], [50 * PIXEL, 50 * PIXEL]);
        // Two points brought half way to each other.
        assert_eq!(x(&[&b(&[0, 2]), &[0x27]])[..3], [50, 50, 50]);
    }

    #[test]
    fn points_moved_several_at_a_time() {
        let plain = programs(&[], &[], &[]).unwrap();
        let x = |code: &[&[u8]]| across(&plain, &code.concat());
        assert_eq!(x(&[&b(&[2]), &[0x17], &b(&[1, 2, 64]), &[0x38]])[..4], [0, 51, 101, 100]);
        // The points nobody set go along with those on either side of them that were.
        let smoothed = x(&[&b(&[2]), &w(&[6400]), &[0x38], &b(&[0]), &[0x2E, 0x31]]);
        assert_eq!(smoothed[..9], [0, 100, 200, 200, 0, 40, 60, 60, 40]);
        // One outline goes as far as a point of another went, and then all of them do.
        let nudged = [&b(&[0])[..], &w(&[640]), &[0x38], &b(&[0]), &[0x12]].concat();
        assert_eq!(x(&[&nudged, &b(&[1]), &[0x34]])[..9], [10, 50, 100, 100, 0, 50, 70, 70, 50]);
        assert_eq!(x(&[&nudged, &b(&[1]), &[0x36]]), [10, 60, 110, 110, 10, 50, 70, 70, 50, 0, 120, 0, 0]);
        // A point goes as far as another did.
        assert_eq!(x(&[&nudged, &b(&[7]), &[0x32]])[7], 70);
    }

    #[test]
    fn points_of_its_own() {
        let plain = programs(&[], &[], &[30]).unwrap();
        // A point of the font's own is put where a value says; a glyph's point is then brought in line with it.
        let code = [&b(&[0])[..], &[0x13], &b(&[3, 0]), &[0x3E], &b(&[1]), &[0x14], &b(&[2]), &[0x3C]].concat();
        assert_eq!(across(&plain, &code)[2], 30);
        // Where it was put is not there for the next glyph.
        assert_eq!(top_of(&plain, &[&b(&[0])[..], &[0x16], &b(&[3]), &[0x46], &b(&[1]), &[0x16]].concat()), Some(0));
    }

    #[test]
    fn programs_that_cannot_be_run_to_their_end() {
        let plain = programs(&[], &[], &[]).unwrap();
        // Round and round: it stops when it has taken the steps it was allowed.
        let (mut zone, mut left) = (boxes(), 1000);
        assert!(!plain.fit(&mut zone, &[&w(&[-3])[..], &[0x1C]].concat(), &mut left));
        assert!(left < 8);
        // What a program takes comes out of what the next one has.
        let mut left = 1000;
        assert!(plain.fit(&mut zone, &[&b(&[1])[..], &[0x21]].concat(), &mut left));
        assert!((990..1000).contains(&left));
        // More on the stack than the font said it would need.
        let font = [&b(&[0])[..], &[0x2C], &b(&[1]), &[0x2D], &b(&[1]), &[0x2C], &b(&[1]), &[0x2B, 0x2D]].concat();
        let known = programs(&font, &[], &[]).unwrap();
        assert!(fit(&known, &[&w(&[1000])[..], &b(&[0]), &[0x2A]].concat()).is_none());
        // A function that calls itself.
        assert!(fit(&known, &[&b(&[1])[..], &[0x2B]].concat()).is_none());
        // A zone that is neither the font's nor the glyph's.
        assert!(fit(&plain, &[&b(&[2])[..], &[0x16]].concat()).is_none());
        // An end with nothing to end.
        assert!(fit(&plain, &[0x2D]).is_none());
    }

    #[test]
    fn a_font_that_wants_its_glyphs_left_alone() {
        let size = [&b(&[1, 1])[..], &[0x8E]].concat();
        let alone = programs(&[], &size, &[]).unwrap();
        assert_eq!(across(&alone, &[&b(&[2, 128])[..], &[0x38]].concat())[2], 100);
        // It is for the size's program to say, not for a glyph's.
        let plain = programs(&[], &[], &[]).unwrap();
        assert!(fit(&plain, &size).is_some());
        assert_eq!(across(&plain, &[&b(&[2, 128])[..], &[0x38]].concat())[2], 102);
    }
}
