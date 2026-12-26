//! Glyphs that a program of the font's puts together.
//!
//! A glyph made of others is drawn the way its programs leave it when the font gives it some
//! other box than that of its parts as recorded, and the way its record lays it when the font
//! gives it that box, or the programs cannot be run.

use h1_ttf::{Font, OutlineSink};

#[derive(Default)]
struct Sink {
    ops: Vec<(char, [f32; 4])>,
}

impl OutlineSink for Sink {
    fn move_to(&mut self, x: f32, y: f32) {
        self.ops.push(('M', [x, y, 0.0, 0.0]));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.ops.push(('L', [x, y, 0.0, 0.0]));
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.ops.push(('Q', [cx, cy, x, y]));
    }
    fn close(&mut self) {
        self.ops.push(('Z', [0.0; 4]));
    }
}

fn be(values: &[i16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// A triangle, (0,0), (100,0), (50,100), with a program of its own.
fn triangle(program: &[u8]) -> Vec<u8> {
    let mut glyph = be(&[1, 0, 0, 100, 100, 2, program.len() as i16]);
    glyph.extend_from_slice(program);
    glyph.extend_from_slice(&[0x31, 0x33, 0x27, 100, 50, 100]);
    glyph
}

/// Two triangles, one on top of the other, and a program that says what to do with them. The font says the
/// glyph fills a box that the two as recorded do not.
fn pair(program: &[u8]) -> Vec<u8> {
    pair_in([0, 0, 1000, 1000], program)
}

/// The same, in a box of the font's choosing.
fn pair_in(sides: [i16; 4], program: &[u8]) -> Vec<u8> {
    let mut glyph = be(&[-1]);
    glyph.extend_from_slice(&be(&sides));
    glyph.extend_from_slice(&be(&[0x0023, 1, 0, 0, 0x0103, 1, 0, 0, program.len() as i16]));
    glyph.extend_from_slice(program);
    glyph
}

/// A font of these glyphs, each a thousand units wide, with the program that runs before all of theirs.
fn font(glyphs: &[Vec<u8>], first: &[u8]) -> Vec<u8> {
    let mut head = vec![0u8; 54];
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[50..52].copy_from_slice(&1i16.to_be_bytes());
    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&(glyphs.len() as u16).to_be_bytes());
    maxp[24..26].copy_from_slice(&64u16.to_be_bytes());
    let mut hhea = vec![0u8; 36];
    hhea[4..8].copy_from_slice(&be(&[800, -200]));
    hhea[34..36].copy_from_slice(&1u16.to_be_bytes());
    let hmtx = be(&[1000, 0]);
    let (mut loca, mut glyf) = (Vec::new(), Vec::new());
    for glyph in glyphs {
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
        glyf.extend_from_slice(glyph);
        glyf.resize(glyf.len().next_multiple_of(4), 0);
    }
    loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());

    let tables: [(&[u8; 4], &[u8]); 7] =
        [(b"fpgm", first), (b"glyf", &glyf), (b"head", &head), (b"hhea", &hhea), (b"hmtx", &hmtx), (b"loca", &loca), (b"maxp", &maxp)];
    let mut out = vec![0, 1, 0, 0, 0, tables.len() as u8, 0, 0, 0, 0, 0, 0];
    let mut at = out.len() + 16 * tables.len();
    for (tag, table) in tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(at as u32).to_be_bytes());
        out.extend_from_slice(&(table.len() as u32).to_be_bytes());
        at += table.len().next_multiple_of(4);
    }
    for (_, table) in tables {
        out.extend_from_slice(table);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

fn drawn(font: &Font, glyph: u16) -> Vec<(char, [f32; 4])> {
    let mut sink = Sink::default();
    font.outline(glyph, &mut sink).unwrap();
    sink.ops
}

/// The triangle twice: where it is, and `far` to the right of there.
fn apart(font: &Font, far: f32) -> Vec<(char, [f32; 4])> {
    let one = drawn(font, 1);
    let moved = one.iter().map(|&(op, [x, y, ..])| (op, [if op == 'Z' { 0.0 } else { x + far }, y, 0.0, 0.0]));
    one.iter().copied().chain(moved).collect()
}

/// Moves the three points of the second triangle `far` sixty-fourths of a unit to the right.
fn slide(far: i16) -> Vec<u8> {
    let mut program = vec![0xB0, 3, 0x17, 0xBB];
    program.extend_from_slice(&be(&[3, 4, 5, far]));
    program.push(0x38);
    program
}

#[test]
fn a_program_that_puts_the_parts_in_place_is_run() {
    let bytes = font(&[Vec::new(), triangle(&[]), pair(&slide(300 * 64))], &[]);
    let font = Font::parse(&bytes, 0).unwrap();
    assert_eq!(drawn(&font, 2), apart(&font, 300.0));
    // The same glyph, asked for again or first, is the same glyph.
    assert_eq!(drawn(&font, 2), apart(&font, 300.0));
    assert_eq!(drawn(&Font::parse(&bytes, 0).unwrap(), 2), apart(&font, 300.0));
}

#[test]
fn a_program_may_do_it_with_a_function_of_the_fonts() {
    // Function 0 moves the points it is given as far as it is told.
    let first = [0xB0, 0, 0x2C, 0x38, 0x2D];
    let mut program = slide(300 * 64);
    program.pop();
    program.extend_from_slice(&[0xB0, 0, 0x2B]);
    let bytes = font(&[Vec::new(), triangle(&[]), pair(&program)], &first);
    let font = Font::parse(&bytes, 0).unwrap();
    assert_eq!(drawn(&font, 2), apart(&font, 300.0));
}

#[test]
fn a_glyph_that_fills_the_box_its_font_gives_it_is_drawn_as_recorded() {
    // The two triangles as recorded fill (0,0) to (100,100). Said exactly, and said a unit off on every side.
    let glyphs = [
        Vec::new(),
        triangle(&[]),
        pair_in([0, 0, 100, 100], &slide(300 * 64)),
        pair_in([-1, -1, 101, 101], &slide(300 * 64)),
        pair_in([1, 1, 99, 99], &slide(300 * 64)),
    ];
    let bytes = font(&glyphs, &[]);
    let font = Font::parse(&bytes, 0).unwrap();
    for glyph in 2..5 {
        assert_eq!(drawn(&font, glyph), apart(&font, 0.0), "glyph {glyph}");
    }
}

#[test]
fn a_glyph_that_does_not_goes_where_its_program_puts_it_however_near() {
    // One side of the box further off than rounding takes it, each side in turn; and a program that moves
    // the second triangle two units is heeded as much as one that moves it three hundred.
    let mut glyphs = vec![Vec::new(), triangle(&[])];
    for side in 0..4 {
        let mut sides = [0, 0, 100, 100];
        sides[side] += if side < 2 { -2 } else { 2 };
        glyphs.push(pair_in(sides, &slide(300 * 64)));
    }
    glyphs.push(pair_in([0, 0, 100, 98], &slide(2 * 64)));
    let bytes = font(&glyphs, &[]);
    let font = Font::parse(&bytes, 0).unwrap();
    for glyph in 2..6 {
        assert_eq!(drawn(&font, glyph), apart(&font, 300.0), "glyph {glyph}");
    }
    assert_eq!(drawn(&font, 6), apart(&font, 2.0));
}

#[test]
fn a_program_that_cannot_be_run_changes_nothing() {
    // One that goes round and round after moving the points, one that calls a function nobody defined, and
    // one cut short.
    let mut endless = slide(300 * 64);
    endless.extend_from_slice(&[0xB8, 0xFF, 0xFD, 0x1C]);
    let mut lost = slide(300 * 64);
    lost.extend_from_slice(&[0xB0, 9, 0x2B]);
    let mut short = pair(&slide(300 * 64));
    short.truncate(short.len() - 3);
    let bytes = font(&[Vec::new(), triangle(&[]), pair(&endless), pair(&lost), short], &[]);
    let font = Font::parse(&bytes, 0).unwrap();
    for glyph in 2..5 {
        assert_eq!(drawn(&font, glyph), apart(&font, 0.0), "glyph {glyph}");
    }
}

#[test]
fn a_font_whose_own_program_cannot_be_run_is_drawn_as_its_records_say() {
    let bytes = font(&[Vec::new(), triangle(&[]), pair(&slide(300 * 64))], &[0xB0, 9, 0x2B]);
    let font = Font::parse(&bytes, 0).unwrap();
    assert_eq!(drawn(&font, 2), apart(&font, 0.0));
}

#[test]
fn the_parts_come_with_what_their_own_programs_did() {
    // The triangle's own program moves its top a long way. Alone it is drawn as recorded, but under a glyph
    // that its programs put together it is how the part is meant.
    let top = [0xB0, 2, 0xB8, 0x19, 0x00, 0x38];
    let bytes = font(&[Vec::new(), triangle(&top), pair(&slide(300 * 64)), triangle(&[])], &[]);
    let font = Font::parse(&bytes, 0).unwrap();
    assert_eq!(drawn(&font, 1), drawn(&font, 3));
    let (whole, each) = (drawn(&font, 2), drawn(&font, 3).len());
    assert_eq!(whole[2], ('L', [150.0, 100.0, 0.0, 0.0]));
    assert_eq!(whole[each + 2], ('L', [450.0, 100.0, 0.0, 0.0]));
}

#[test]
fn functions_that_never_come_back_change_nothing() {
    // Function 0 calls itself; function 1 moves the points and is called more times than anyone can wait.
    let first = [0xB0, 0, 0x2C, 0xB0, 0, 0x2B, 0x2D, 0xB0, 1, 0x2C, 0x20, 0x38, 0x2D];
    let itself = [0xB0, 0, 0x2B];
    let mut again = vec![0xB0, 3, 0x17, 0xBB];
    again.extend_from_slice(&be(&[3, 4, 5, 64]));
    again.extend_from_slice(&[0xB9, 0x7F, 0xFF, 0, 1, 0x2A]);
    let bytes = font(&[Vec::new(), triangle(&[]), pair(&itself), pair(&again)], &first);
    let font = Font::parse(&bytes, 0).unwrap();
    for glyph in 2..4 {
        assert_eq!(drawn(&font, glyph), apart(&font, 0.0), "glyph {glyph}");
    }
}

struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, bound: u64) -> u64 {
        self.roll() % bound
    }
    /// A program of about `len` bytes: numbers a program of this font could mean something by, numbers at
    /// all, and instructions of every kind, in no order.
    fn program(&mut self, len: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while (out.len() as u64) < len {
            match self.below(8) {
                0..=2 => {
                    let more = self.below(4) as u8;
                    out.push(0xB0 + more);
                    out.extend((0..=more).map(|_| self.below(14) as u8));
                }
                3 => {
                    out.push(0xB8);
                    out.extend_from_slice(&(self.roll() as u16).to_be_bytes());
                }
                // The bytes that are no instruction end a program at once, and so would nearly every one of
                // these: they stand for instructions that move a point from another instead.
                _ => match self.roll() as u8 {
                    none @ (0x28 | 0x7B | 0x8F..=0xAF) => out.push(none | 0xC0),
                    some => out.push(some),
                },
            }
        }
        out
    }
}

/// Lets the programs of a font keep things and have points of their own, as real ones are let.
fn with_room(mut bytes: Vec<u8>) -> Vec<u8> {
    let tables = usize::from(bytes[5]);
    let entry = (0..tables).map(|k| 12 + 16 * k).find(|&at| &bytes[at..at + 4] == b"maxp").unwrap();
    let maxp = u32::from_be_bytes(bytes[entry + 8..entry + 12].try_into().unwrap()) as usize;
    for (at, value) in [(14, 2u16), (16, 16), (18, 16), (20, 16), (22, 4)] {
        bytes[maxp + at..maxp + at + 2].copy_from_slice(&value.to_be_bytes());
    }
    bytes
}

#[test]
fn programs_of_any_bytes_at_all_end_and_leave_a_glyph_to_draw() {
    let mut dice = Dice(0x9E37_79B9_7F4A_7C15);
    let (rounds, mut moved) = (40_000, 0);
    for round in 0..rounds {
        let mut first = Vec::new();
        for function in 0..dice.below(4) as u8 {
            first.extend_from_slice(&[0xB0, function, 0x2C]);
            let len = dice.below(12);
            first.extend_from_slice(&dice.program(len));
            first.push(0x2D);
        }
        let len = dice.below(6);
        first.extend_from_slice(&dice.program(len));
        let (own, whole) = (dice.below(24), dice.below(48));
        let glyphs = [Vec::new(), triangle(&dice.program(own)), pair(&dice.program(whole))];
        let bytes = with_room(font(&glyphs, &first));
        let font = Font::parse(&bytes, 0).unwrap();
        let once = drawn(&font, 2);
        assert!(once.iter().all(|(_, at)| at.iter().all(|v| v.is_finite())), "round {round}");
        assert!(!once.is_empty(), "round {round}");
        moved += usize::from(once != apart(&font, 0.0));
        // Asked again, and asked of the font read anew, it is the same glyph.
        assert_eq!(drawn(&font, 2), once, "round {round}");
        assert_eq!(drawn(&Font::parse(&bytes, 0).unwrap(), 2), once, "round {round}");
    }
    // Enough of them ran to their end and moved the glyph for this to have tried what running one does.
    assert!(moved > rounds / 16, "{moved} of {rounds}");
}
