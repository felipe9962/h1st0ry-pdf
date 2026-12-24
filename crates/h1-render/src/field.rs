//! Form fields and free text notes that bring no appearance of their own: what they say is laid
//! out and drawn from their dictionaries, the way the programs that fill forms in do it.

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

use h1_core::doc::Document;
use h1_core::geom::Rect;
use h1_core::meta::decode_pdf_text_string;
use h1_core::object::{Dict, Object};
use h1_font::{FontText, Glyph, NO_GLYPH};

use super::Interp;
use super::annot::{Border, Mark, color, ellipse, num, paint, points, polygon};
use crate::canvas::Blend;
use crate::content::ContentLexer;
use crate::rtl::{self, Sign};

/// Field flags (/Ff): what kind of text, choice or button field it is.
const MULTILINE: i64 = 1 << 12;
const PASSWORD: i64 = 1 << 13;
const RADIO: i64 = 1 << 15;
const PUSH_BUTTON: i64 = 1 << 16;
const COMBO: i64 = 1 << 17;
const COMB: i64 = 1 << 24;

/// How far up the tree of fields a value is looked for.
const MAX_PARENTS: usize = 32;
/// Characters of one field that are laid out.
const MAX_TEXT: usize = 20_000;
/// Rows of a list that are read.
const MAX_ROWS: usize = 4096;
/// Fonts the fields of one document are drawn with before the first ones are forgotten.
const MAX_FACES: usize = 64;
/// Operators read from a default appearance string.
const MAX_STYLE_OPS: usize = 64;

/// The size of text that is left to the reader to choose, where lines wrap.
const WRAPPED_SIZE: f64 = 12.0;
/// The smallest size the reader chooses by itself.
const SMALLEST_SIZE: f64 = 4.0;
/// The height of a line of text for its size, when the size has to be found from the height.
const LINE: f64 = 1.15;
/// The height of capital letters for the size of the text, near enough for any text font.
const CAPITALS: f64 = 0.7;
/// How far below the base line letters go, for the size of the text.
const DESCENT: f64 = 0.21;
/// The colour behind the chosen rows of a list.
const CHOSEN: &str = "0.6 0.757 0.855 rg\n";

/// What the fields of a document share: the defaults of its form, and the fonts fields have
/// been written with so far.
#[derive(Default)]
pub struct Book {
    loaded: bool,
    /// The form asks for the appearances of its fields to be made anew from their values.
    renew: bool,
    style: Vec<u8>,
    align: i64,
    fonts: Option<Arc<Dict>>,
    faces: HashMap<Vec<u8>, Option<Arc<Face>>>,
}

impl Book {
    fn load(&mut self, doc: &Document) {
        if std::mem::replace(&mut self.loaded, true) {
            return;
        }
        let Some(form) = doc.key_dict(doc.catalog(), b"AcroForm") else { return };
        self.renew = doc.resolve_key(&form, b"NeedAppearances").as_bool().unwrap_or(false);
        self.style = doc.resolve_key(&form, b"DA").as_str().unwrap_or_default().to_vec();
        self.align = doc.key_int(&form, b"Q").unwrap_or(0);
        self.fonts = doc.key_dict(&form, b"DR").and_then(|r| doc.key_dict(&r, b"Font"));
    }

    /// The font a default appearance names: the one of the form's resources, or else the standard
    /// font that goes by that name.
    fn face(&mut self, interp: &mut Interp, name: &[u8]) -> Option<Arc<Face>> {
        if let Some(f) = self.faces.get(name) {
            return f.clone();
        }
        let own = self.fonts.as_ref().and_then(|f| f.get(name)).cloned();
        let face = own.and_then(|raw| Face::new(interp, &raw, &[])).or_else(|| Face::new(interp, &standard(name), &[])).map(Arc::new);
        if self.faces.len() >= MAX_FACES {
            self.faces.clear();
        }
        self.faces.insert(name.to_vec(), face.clone());
        face
    }

    /// `text` as the font called `name` writes it, one list of letters for each line it was
    /// typed in. When that font lacks some of its characters, or the shapes they take, the
    /// standard font of that name writes it if it has more of them: with the Latin encoding
    /// first, and then with an encoding made for this text.
    fn script(&mut self, interp: &mut Interp, name: &[u8], text: &str) -> Option<Script> {
        let face = self.face(interp, name)?;
        let typed = typed(text);
        let (lines, missing) = face.letters(&typed);
        let mut best = (Script { face, lines }, missing);
        for tailored in [false, true] {
            if best.1 == (0, 0) {
                break;
            }
            let other = if tailored { self.tailored(interp, name, &typed) } else { self.face(interp, b"Helv") };
            if let Some(face) = other {
                let (lines, missing) = face.letters(&typed);
                if missing < best.1 {
                    best = (Script { face, lines }, missing);
                }
            }
        }
        Some(best.0)
    }

    /// The standard font that goes by `name`, with a code for each character of `typed`, as
    /// many as there are codes: first the characters as they are to be shown, and then what
    /// stands for those the font may not have.
    fn tailored(&mut self, interp: &mut Interp, name: &[u8], typed: &[Vec<Sign>]) -> Option<Arc<Face>> {
        let signs = || typed.iter().flatten();
        let mut chars: Vec<char> = signs().map(|s| s.c).filter(|c| !c.is_control()).collect();
        chars.sort_unstable();
        chars.dedup();
        chars.truncate(255);
        let mut plain: Vec<char> = signs().flat_map(|s| s.plain).filter(|c| *c != '\0' && chars.binary_search(c).is_err()).collect();
        plain.sort_unstable();
        plain.dedup();
        plain.truncate(255 - chars.len());
        chars.extend(plain);
        let mut key = b"\0".to_vec();
        key.extend_from_slice(name);
        key.push(0);
        key.extend_from_slice(chars.iter().collect::<String>().as_bytes());
        if let Some(f) = self.faces.get(&key) {
            return f.clone();
        }
        let Object::Dict(font) = standard(name) else { return None };
        let mut font = Dict::clone(&font);
        let names = chars.iter().map(|c| {
            let u = u32::from(*c);
            Object::name(if u > 0xffff { format!("u{u:X}") } else { format!("uni{u:04X}") }.as_bytes())
        });
        let mut encoding = Dict::new();
        encoding.insert(b"Type", Object::name(b"Encoding"));
        encoding.insert(b"Differences", Object::array(std::iter::once(Object::Int(1)).chain(names).collect()));
        font.insert(b"Encoding", Object::dict(encoding));
        let face = Face::new(interp, &Object::dict(font), &chars).map(Arc::new);
        if self.faces.len() >= MAX_FACES {
            self.faces.clear();
        }
        self.faces.insert(key, face.clone());
        face
    }
}

/// The font dictionary of the standard font a form calls `name`.
fn standard(name: &[u8]) -> Object {
    let base: &[u8] = match name {
        b"" | b"Helv" => b"Helvetica",
        b"HeBo" => b"Helvetica-Bold",
        b"HeOb" => b"Helvetica-Oblique",
        b"HeBO" => b"Helvetica-BoldOblique",
        b"Cour" => b"Courier",
        b"CoBo" => b"Courier-Bold",
        b"CoOb" => b"Courier-Oblique",
        b"CoBO" => b"Courier-BoldOblique",
        b"TiRo" => b"Times-Roman",
        b"TiBo" => b"Times-Bold",
        b"TiIt" => b"Times-Italic",
        b"TiBI" => b"Times-BoldItalic",
        b"Symb" => b"Symbol",
        b"ZaDb" => b"ZapfDingbats",
        other => other,
    };
    let mut font = Dict::new();
    font.insert(b"Type", Object::name(b"Font"));
    font.insert(b"Subtype", Object::name(b"Type1"));
    font.insert(b"BaseFont", Object::name(base));
    if !matches!(base, b"Symbol" | b"ZapfDingbats") {
        font.insert(b"Encoding", Object::name(b"WinAnsiEncoding"));
    }
    Object::dict(font)
}

/// A font fields are written with.
struct Face {
    /// Resources where the font is called /F.
    resources: Arc<Dict>,
    /// Each character the font can write: its code, the bytes of the code, and how far it
    /// advances at size 1.
    codes: HashMap<char, (u32, u8, f32)>,
}

/// One character of a field, as its font writes it.
#[derive(Clone, Copy)]
struct Letter {
    code: u32,
    len: u8,
    advance: f64,
    space: bool,
    /// Which way it is read, as `rtl::Sign` has it.
    level: u8,
}

/// Text ready to be shown: its letters, line by line as it was typed, and their font.
struct Script {
    face: Arc<Face>,
    lines: Vec<Vec<Letter>>,
}

impl Face {
    /// The font of the dictionary `raw`. `made` is not empty for a font whose encoding was made
    /// here: the characters of its codes from 1 on, which need not be what the font takes the
    /// names of their glyphs to say.
    fn new(interp: &mut Interp, raw: &Object, made: &[char]) -> Option<Face> {
        let doc = interp.doc;
        let font = interp.font(raw)?;
        let dict = doc.resolve(raw);
        let text = FontText::load(doc, dict.as_dict()?, &font);
        let mut codes = HashMap::new();
        let mut learn = |len: u8, g: &Glyph, s: &str| {
            let mut chars = s.chars();
            let said = if let (Some(c), None) = (chars.next(), chars.next()) { Some(c) } else { None };
            let c = if made.is_empty() { said } else { (g.code as usize).checked_sub(1).and_then(|i| made.get(i)).copied() };
            if let Some(c) = c
                && (g.glyph != NO_GLYPH || c == ' ')
            {
                // The lowest code is the plain one: the space before the space that does not break.
                codes.entry(c).or_insert((g.code, len, g.advance));
            }
        };
        if font.simple().is_some() || font.type3().is_some() {
            let all: Vec<u8> = (0..=u8::MAX).collect();
            text.decode(&font, &all, |g, s| learn(1, g, s));
        } else {
            let all: Vec<u8> = (0..=u16::MAX).flat_map(u16::to_be_bytes).collect();
            let mut read = 0usize;
            text.decode(&font, &all, |g, s| {
                read += 1;
                learn(2, g, s);
            });
            // A font whose codes are not all two bytes long was not read code by code.
            if read != usize::from(u16::MAX) + 1 {
                codes.clear();
            }
        }
        if codes.is_empty() {
            return None;
        }
        let mut fonts = Dict::new();
        fonts.insert(b"F", raw.clone());
        let mut resources = Dict::new();
        resources.insert(b"Font", Object::dict(fonts));
        Some(Face { resources: Arc::new(resources), codes })
    }

    /// The letters of the lines of a text, and how many of its characters the font cannot
    /// write, and how many it writes in their plain shape for want of the one they take.
    fn letters(&self, typed: &[Vec<Sign>]) -> (Vec<Vec<Letter>>, (usize, usize)) {
        let (mut missing, mut plain) = (0, 0);
        let letter = |c: char, level: u8| {
            let &(code, len, advance) = self.codes.get(&c)?;
            Some(Letter { code, len, advance: f64::from(advance), space: c == ' ', level })
        };
        let mut line = |signs: &Vec<Sign>| {
            let mut letters = Vec::with_capacity(signs.len());
            for s in signs {
                if let Some(l) = letter(s.c, s.level) {
                    letters.push(l);
                    continue;
                }
                let instead: Option<Vec<Letter>> = s.plain.iter().filter(|c| **c != '\0').map(|c| letter(*c, s.level)).collect();
                match instead {
                    Some(instead) if !instead.is_empty() => {
                        letters.extend(instead);
                        plain += 1;
                    }
                    _ => missing += 1,
                }
            }
            letters
        };
        let lines = typed.iter().map(&mut line).collect();
        (lines, (missing, plain))
    }
}

/// The characters of `text` as they are to be shown, cut where it has line ends.
fn typed(text: &str) -> Vec<Vec<Sign>> {
    let mut lines = vec![Vec::new()];
    let mut chars = text.chars().take(MAX_TEXT).peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' | '\n' | '\u{2028}' | '\u{2029}' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(Vec::new());
            }
            '\t' | '\u{a0}' => lines.last_mut().expect("there is always a line").push(' '),
            c => lines.last_mut().expect("there is always a line").push(c),
        }
    }
    lines.iter().map(|l| rtl::signs(l)).collect()
}

/// `text` with a space where it has line ends, for a box of one line.
fn in_one_line(text: &str) -> String {
    text.replace("\r\n", " ").replace(['\r', '\n', '\u{2028}', '\u{2029}'], " ")
}

/// What a default appearance string asks for: a font by name, a size (0 leaves it to the
/// reader) and a colour.
struct Style {
    font: Vec<u8>,
    size: f64,
    color: Vec<f64>,
}

impl Style {
    fn of(da: &[u8]) -> Style {
        let mut style = Style { font: Vec::new(), size: 0.0, color: vec![0.0] };
        let mut lexer = ContentLexer::new(da);
        let mut stack = Vec::new();
        for _ in 0..MAX_STYLE_OPS {
            let Some(op) = lexer.next_op(&mut stack) else { break };
            let wanted = match op {
                b"g" => 1,
                b"rg" => 3,
                b"k" => 4,
                _ => 0,
            };
            if op == b"Tf" && stack.len() >= 2 {
                if let Some(name) = stack[stack.len() - 2].as_name() {
                    style.font = name.to_vec();
                }
                let size = stack[stack.len() - 1].as_num().unwrap_or(0.0);
                style.size = if size.is_finite() { size.abs().min(1000.0) } else { 0.0 };
            } else if wanted > 0 && stack.len() >= wanted {
                let c = stack[stack.len() - wanted..].iter().map(|o| o.as_num().unwrap_or(0.0));
                style.color = c.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }).collect();
            }
            stack.clear();
        }
        style
    }
}

/// The background and the border of a field.
struct Edge {
    width: f64,
    dash: Vec<f64>,
    /// /S of the border style: S solid, D dashed, B bevelled, I inset, U underlined.
    kind: u8,
    back: Vec<f64>,
    line: Vec<f64>,
}

impl Edge {
    fn of(doc: &Document, a: &Dict, back: Vec<f64>, line: Vec<f64>) -> Edge {
        let border = Border::of(doc, a);
        let kind = doc.key_dict(a, b"BS").and_then(|bs| doc.resolve_key(&bs, b"S").as_name().and_then(|s| s.first().copied()));
        Edge { width: border.width, dash: border.dash, kind: kind.unwrap_or(b'S'), back, line }
    }

    fn raised(&self) -> bool {
        matches!(self.kind, b'B' | b'I')
    }

    /// How far inside the box anything written in it is cut.
    fn pad(&self) -> f64 {
        (if self.raised() { 2.0 * self.width } else { self.width }).max(1.0)
    }

    /// Paints the box, `w` by `h` with its corner at the origin. True when anything was painted.
    fn frame(&self, out: &mut String, w: f64, h: f64) -> bool {
        let from = out.len();
        if !self.back.is_empty() {
            paint(out, &self.back, false);
            let _ = writeln!(out, "0 0 {} {} re f", num(w), num(h));
        }
        let b = self.width;
        if b <= 0.0 || 2.0 * b >= w.min(h) {
            return out.len() > from;
        }
        if self.raised() && 4.0 * b < w.min(h) {
            // Light from the upper left on a button that stands out, shade there on one that is sunk.
            let (first, second) = if self.kind == b'B' { ("1 g\n", "0.5 g\n") } else { ("0.5 g\n", "0.75 g\n") };
            out.push_str(first);
            polygon(out, &[(b, b), (b, h - b), (w - b, h - b), (w - 2.0 * b, h - 2.0 * b), (2.0 * b, h - 2.0 * b), (2.0 * b, 2.0 * b)]);
            out.push_str("f\n");
            out.push_str(second);
            polygon(out, &[(w - b, h - b), (w - b, b), (b, b), (2.0 * b, 2.0 * b), (w - 2.0 * b, 2.0 * b), (w - 2.0 * b, h - 2.0 * b)]);
            out.push_str("f\n");
        }
        if !self.line.is_empty() {
            paint(out, &self.line, true);
            let _ = writeln!(out, "{} w", num(b));
            if self.kind == b'U' {
                let _ = writeln!(out, "0 {y} m {} {y} l S", num(w), y = num(b / 2.0));
            } else {
                if self.kind == b'D' {
                    out.push('[');
                    for d in if self.dash.is_empty() { &[3.0][..] } else { &self.dash[..] } {
                        let _ = write!(out, "{} ", num(*d));
                    }
                    out.push_str("] 0 d\n");
                }
                let _ = writeln!(out, "{} {} {} {} re S", num(b / 2.0), num(b / 2.0), num(w - b), num(h - b));
            }
        }
        out.len() > from
    }
}

/// The box text is written in: `w` by `h` with its corner at the origin, cut `pad` inside.
struct Sheet<'a> {
    out: &'a mut String,
    w: f64,
    h: f64,
    pad: f64,
    /// 0 from the left, 1 centred, 2 from the right.
    align: i64,
}

impl Sheet<'_> {
    /// The room for text: twice the cut from each side.
    fn room(&self) -> (f64, f64) {
        ((self.w - 4.0 * self.pad).max(1.0), (self.h - 4.0 * self.pad).max(1.0))
    }

    fn open(&mut self, style: &Style, size: f64) {
        let (p, w, h) = (self.pad, self.w - 2.0 * self.pad, self.h - 2.0 * self.pad);
        let _ = writeln!(self.out, "q\n{} {} {} {} re W n\nBT\n/F {} Tf", num(p), num(p), num(w.max(0.0)), num(h.max(0.0)), num(size));
        paint(self.out, &style.color, false);
    }

    fn close(&mut self) {
        self.out.push_str("ET\nQ\n");
    }

    fn show(&mut self, x: f64, y: f64, letters: &[Letter]) {
        if letters.is_empty() {
            return;
        }
        let _ = write!(self.out, "1 0 0 1 {} {} Tm <", num(x), num(y));
        // What is read from the right is written from its end.
        let seen;
        let letters = if letters.iter().any(|l| l.level > 0) {
            seen = rtl::seen(letters, |l| l.level);
            &seen[..]
        } else {
            letters
        };
        for l in letters {
            let _ = if l.len == 2 { write!(self.out, "{:04x}", l.code & 0xffff) } else { write!(self.out, "{:02x}", l.code & 0xff) };
        }
        self.out.push_str("> Tj\n");
    }

    /// Where a row of letters of `size` starts for the alignment of the box, which is the same
    /// whichever way the row reads.
    fn start(&self, row: &[Letter], size: f64) -> f64 {
        let wide = width(row) * size;
        match self.align {
            1 => (self.w - wide) / 2.0,
            2 => self.w - 2.0 * self.pad - wide,
            _ => 2.0 * self.pad,
        }
    }

    /// The base line that puts capital letters of `size` half way up the box, or as low as the
    /// box allows when they do not fit.
    fn middle(&self, size: f64) -> f64 {
        if CAPITALS * size > self.h - 2.0 * self.pad { self.pad + DESCENT * size } else { (self.h - CAPITALS * size) / 2.0 }
    }

    /// One line of text, half way up the box. A size of 0 fills the height, less when the line
    /// is too long for it.
    fn line(&mut self, style: &Style, letters: &[Letter]) {
        let wide = width(letters);
        let (rw, rh) = self.room();
        let size = if style.size > 0.0 {
            style.size
        } else {
            let fit = if wide > 0.0 { rw / wide } else { f64::MAX };
            (rh / LINE).min(fit).max(SMALLEST_SIZE)
        };
        self.open(style, size);
        self.show(self.start(letters, size), self.middle(size), letters);
        self.close();
    }

    /// One letter in each of `cells` equal parts of the box.
    fn comb(&mut self, style: &Style, letters: &[Letter], cells: usize) {
        let cell = self.w / cells as f64;
        let size = if style.size > 0.0 { style.size } else { (self.room().1 / LINE).min(cell).max(SMALLEST_SIZE) };
        self.open(style, size);
        let y = self.middle(size);
        for (i, l) in rtl::seen(&letters[..letters.len().min(cells)], |l| l.level).iter().enumerate() {
            self.show(cell * i as f64 + (cell - l.advance * size) / 2.0, y, std::slice::from_ref(l));
        }
        self.close();
    }

    /// Lines of text from the top of the box, wrapped where they do not fit; the first base
    /// line is `drop` sizes below the top and each next one `lead` sizes further down. A size
    /// of 0 is 12, or the largest below it at which all the lines fit.
    fn block(&mut self, style: &Style, lines: &[Vec<Letter>], drop: f64, lead: f64) {
        let (rw, rh) = self.room();
        let mut size = if style.size > 0.0 { style.size } else { WRAPPED_SIZE };
        let mut rows = wrap(lines, rw / size);
        while style.size <= 0.0 && size > SMALLEST_SIZE && rows.len() as f64 * lead * size > rh {
            size -= 1.0;
            rows = wrap(lines, rw / size);
        }
        self.open(style, size);
        // A box too low for one line still shows it whole.
        let top = (self.h - 2.0 * self.pad - drop * size).max((2.0 * self.pad + DESCENT * size).min(self.h - CAPITALS * size));
        for (i, row) in rows.iter().enumerate() {
            let y = top - i as f64 * lead * size;
            if y < -size {
                break;
            }
            self.show(self.start(row, size), y, row);
        }
        self.close();
    }

    /// The rows of a list from the one at `first`, the chosen ones on a coloured band.
    fn list(&mut self, style: &Style, rows: &[(Vec<Letter>, bool)], first: usize) {
        let size = if style.size > 0.0 { style.size } else { WRAPPED_SIZE };
        let row = LINE * size;
        let top = self.h - self.pad;
        let shown = rows.iter().skip(first).take(((self.h / row).ceil() as usize).min(MAX_ROWS));
        let shown: Vec<&(Vec<Letter>, bool)> = shown.collect();
        for (i, (_, chosen)) in shown.iter().enumerate() {
            if *chosen {
                self.out.push_str(CHOSEN);
                let y = top - (i + 1) as f64 * row;
                let _ = writeln!(self.out, "{} {} {} {} re f", num(self.pad), num(y), num(self.w - 2.0 * self.pad), num(row));
            }
        }
        self.open(style, size);
        for (i, (letters, _)) in shown.iter().enumerate() {
            let y = top - (i + 1) as f64 * row + (row - CAPITALS * size) / 2.0;
            self.show(self.start(letters, size), y, letters);
        }
        self.close();
    }
}

/// The mark of a check box or a radio button that is on, in the middle of its box of `w` by
/// `h`. `shape` is the character of ZapfDingbats the field asks for: a check, a cross, a
/// circle, a square, a diamond or a star. They are drawn here, so that the font is not needed.
fn tick(out: &mut String, color: &[f64], w: f64, h: f64, pad: f64, shape: u8) {
    let side = (w.min(h) - 2.0 * pad).max(1.0);
    // Places in a square of side 1 that is in the middle of the box.
    let at = |x: f64, y: f64| (w / 2.0 + (x - 0.5) * side, h / 2.0 + (y - 0.5) * side);
    paint(out, color, false);
    paint(out, color, true);
    let _ = writeln!(out, "{} w 1 J 1 j", num(0.12 * side));
    match shape {
        b'l' => ellipse(out, at(0.5, 0.5), 0.25 * side, 0.25 * side),
        b'n' => polygon(out, &[at(0.25, 0.25), at(0.75, 0.25), at(0.75, 0.75), at(0.25, 0.75)]),
        b'u' => polygon(out, &[at(0.5, 0.15), at(0.85, 0.5), at(0.5, 0.85), at(0.15, 0.5)]),
        b'H' => {
            // Five points, the first one up, and the five corners between them.
            let corner = |i: usize| {
                let turn = std::f64::consts::PI * (0.5 + i as f64 / 5.0);
                let far = if i % 2 == 0 { 0.42 } else { 0.17 };
                at(0.5 + far * turn.cos(), 0.5 + far * turn.sin())
            };
            polygon(out, &(0..10).map(corner).collect::<Vec<_>>());
        }
        b'8' => {
            polygon(out, &[at(0.2, 0.2), at(0.8, 0.8)]);
            polygon(out, &[at(0.2, 0.8), at(0.8, 0.2)]);
        }
        _ => polygon(out, &[at(0.2, 0.44), at(0.37, 0.22), at(0.84, 0.86)]),
    }
    out.push_str(if matches!(shape, b'l' | b'n' | b'u' | b'H') { "f\n" } else { "S\n" });
}

/// How wide letters are at size 1.
fn width(letters: &[Letter]) -> f64 {
    letters.iter().map(|l| l.advance).sum()
}

/// Cuts each line where it would pass `room` (at size 1): after the last space that fits, or
/// in the middle of a word longer than the whole line. The spaces a line ends in stay out.
fn wrap(lines: &[Vec<Letter>], room: f64) -> Vec<&[Letter]> {
    let mut rows = Vec::new();
    for line in lines {
        let (mut from, mut wide, mut space) = (0, 0.0, None);
        let mut i = 0;
        while i < line.len() {
            let l = &line[i];
            if wide + l.advance > room && i > from && !l.space {
                let end = space.map_or(i, |s: usize| s + 1);
                rows.push(trimmed(&line[from..end]));
                from = end;
                wide = width(&line[from..i]);
                space = None;
            }
            if l.space {
                space = Some(i);
            }
            wide += l.advance;
            i += 1;
        }
        rows.push(trimmed(&line[from..]));
    }
    rows
}

fn trimmed(row: &[Letter]) -> &[Letter] {
    let end = row.iter().rposition(|l| !l.space).map_or(0, |p| p + 1);
    &row[..end]
}

/// A value of the field, its own or the nearest one up the tree of fields.
fn inherited(doc: &Document, a: &Dict, key: &[u8]) -> Object {
    let own = doc.resolve_key(a, key);
    if !own.is_null() {
        return own;
    }
    let mut node = doc.key_dict(a, b"Parent");
    for _ in 0..MAX_PARENTS {
        let Some(n) = node else { break };
        let v = doc.resolve_key(&n, key);
        if !v.is_null() {
            return v;
        }
        node = doc.key_dict(&n, b"Parent");
    }
    Object::Null
}

/// The text of a text string, or of a stream that holds one.
fn text(doc: &Document, o: &Object) -> Option<String> {
    match o {
        Object::Str(s) => Some(decode_pdf_text_string(s)),
        Object::Stream(s) => Some(decode_pdf_text_string(&doc.stream_bytes(s))),
        _ => None,
    }
}

/// The rows of a choice field: what each one stands for and what it shows.
fn options(doc: &Document, a: &Dict) -> Vec<(String, String)> {
    let list = inherited(doc, a, b"Opt");
    let Some(list) = list.as_array() else { return Vec::new() };
    let row = |o: &Object| {
        let o = doc.resolve(o);
        if let Some(pair) = o.as_array() {
            let value = text(doc, &doc.resolve(pair.first()?))?;
            let shown = pair.get(1).and_then(|s| text(doc, &doc.resolve(s))).unwrap_or_else(|| value.clone());
            return Some((value, shown));
        }
        text(doc, &o).map(|s| (s.clone(), s))
    };
    list.iter().take(MAX_ROWS).filter_map(row).collect()
}

/// The values of a field: one text, or several for a list where more than one row is chosen.
fn values(doc: &Document, a: &Dict) -> Vec<String> {
    let v = inherited(doc, a, b"V");
    match v.as_array() {
        Some(list) => list.iter().take(MAX_ROWS).filter_map(|o| text(doc, &doc.resolve(o))).collect(),
        None => text(doc, &v).into_iter().collect(),
    }
}

/// The rows of a choice field that are chosen. /I tells them apart when several stand for the
/// same value, as long as it agrees with the values of the field; without it each value chooses
/// the first row that stands for it and is still free.
fn chosen(doc: &Document, a: &Dict, rows: &[(String, String)], values: &[String]) -> Vec<usize> {
    let marks = inherited(doc, a, b"I");
    let marks: Vec<usize> = marks.as_array().unwrap_or_default().iter().take(MAX_ROWS).filter_map(|o| usize::try_from(doc.resolve(o).as_int()?).ok()).collect();
    let agree = marks.iter().all(|&i| rows.get(i).is_some_and(|r| values.is_empty() || values.contains(&r.0)))
        && values.iter().all(|v| marks.iter().any(|&i| rows[i].0 == *v));
    if !marks.is_empty() && agree {
        return marks;
    }
    let mut chosen = Vec::new();
    for v in values {
        if let Some(i) = (0..rows.len()).find(|i| rows[*i].0 == *v && !chosen.contains(i)) {
            chosen.push(i);
        }
    }
    chosen
}

impl Interp<'_> {
    /// Whether the appearance a field brings is to be left aside: the form says that the values
    /// of its fields were set without drawing them again, which is what programs that fill
    /// forms in do. Only text and choices are written from their value.
    pub(super) fn stale(&mut self, a: &Dict) -> bool {
        let doc = self.doc;
        self.cache.book.load(doc);
        self.cache.book.renew
            && doc.resolve_key(a, b"Subtype").is_name(b"Widget")
            && matches!(inherited(doc, a, b"FT").as_name(), Some(b"Tx" | b"Ch"))
    }

    /// What a form field's widget or a free text note without an appearance looks like.
    pub(super) fn written(&mut self, a: &Dict) -> Option<Mark> {
        let doc = self.doc;
        let kind = doc.resolve_key(a, b"Subtype");
        let free = match kind.as_name()? {
            b"Widget" => false,
            b"FreeText" => true,
            _ => return None,
        };
        let r = doc.key_nums(a, b"Rect").filter(|v| v.len() >= 4 && v.iter().all(|x| x.is_finite() && x.abs() < 1e7))?;
        let rect = Rect::from_corners(r[0], r[1], r[2], r[3]);
        if !(rect.width() > 0.0 && rect.height() > 0.0) {
            return None;
        }
        let mut book = std::mem::take(&mut self.cache.book);
        book.load(doc);
        let mark = if free { self.note(&mut book, a, rect) } else { self.widget(&mut book, a, rect) };
        self.cache.book = book;
        mark
    }

    fn widget(&mut self, book: &mut Book, a: &Dict, rect: Rect) -> Option<Mark> {
        let doc = self.doc;
        let kind = inherited(doc, a, b"FT");
        let kind = kind.as_name()?;
        let flags = inherited(doc, a, b"Ff").as_int().unwrap_or(0);
        let look = doc.key_dict(a, b"MK");
        let look_color = |key: &[u8]| look.as_ref().and_then(|m| color(doc, m, key)).unwrap_or_default();
        // The box may be turned in its rectangle, a quarter of a turn at a time.
        let turn = look.as_ref().and_then(|m| doc.key_int(m, b"R")).unwrap_or(0).rem_euclid(360);
        let (rw, rh) = (rect.width(), rect.height());
        let (w, h, place) = match turn {
            90 => (rh, rw, format!("0 1 -1 0 {} {} cm", num(rect.x1), num(rect.y0))),
            180 => (rw, rh, format!("-1 0 0 -1 {} {} cm", num(rect.x1), num(rect.y1))),
            270 => (rh, rw, format!("0 -1 1 0 {} {} cm", num(rect.x0), num(rect.y1))),
            _ => (rw, rh, format!("1 0 0 1 {} {} cm", num(rect.x0), num(rect.y0))),
        };
        let mut out = format!("q\n{place}\n");
        let edge = Edge::of(doc, a, look_color(b"BG"), look_color(b"BC"));
        let mut painted = edge.frame(&mut out, w, h);

        let da = inherited(doc, a, b"DA");
        let style = Style::of(da.as_str().unwrap_or(&book.style));
        let align = inherited(doc, a, b"Q").as_int().unwrap_or(book.align);
        let mut sheet = Sheet { out: &mut out, w, h, pad: edge.pad(), align };
        let mut resources = None;
        match kind {
            b"Tx" => {
                let mut value = values(doc, a).into_iter().next().unwrap_or_default();
                if flags & PASSWORD != 0 {
                    value = "*".repeat(value.chars().count().min(MAX_TEXT));
                }
                if flags & MULTILINE == 0 {
                    value = in_one_line(&value);
                }
                let cells = inherited(doc, a, b"MaxLen").as_int().unwrap_or(0).clamp(0, 4096) as usize;
                if let Some(script) = book.script(self, &style.font, &value).filter(|s| s.lines.iter().any(|l| !l.is_empty())) {
                    if flags & MULTILINE != 0 {
                        sheet.block(&style, &script.lines, 1.116, 1.116);
                    } else if flags & COMB != 0 && cells > 0 {
                        sheet.comb(&style, &script.lines.concat(), cells);
                    } else {
                        sheet.line(&style, &script.lines.concat());
                    }
                    resources = Some(script.face.resources.clone());
                }
            }
            b"Ch" => {
                let rows = options(doc, a);
                let typed = values(doc, a);
                let chosen = chosen(doc, a, &rows, &typed);
                if flags & COMBO != 0 || rows.is_empty() {
                    // The row that is chosen shows what it says, which need not be what it stands
                    // for; a box one can type in may hold what no row says.
                    let shown = chosen.first().map(|&i| rows[i].1.as_str()).or(typed.first().map(String::as_str)).unwrap_or_default();
                    if let Some(script) = book.script(self, &style.font, shown).filter(|s| s.lines.iter().any(|l| !l.is_empty())) {
                        sheet.line(&style, &script.lines.concat());
                        resources = Some(script.face.resources.clone());
                    }
                } else {
                    let first = inherited(doc, a, b"TI").as_int().unwrap_or(0).clamp(0, rows.len() as i64 - 1) as usize;
                    // All the rows are one text, so that one font writes them all.
                    let all = rows.iter().map(|r| r.1.replace(['\r', '\n'], " ")).collect::<Vec<_>>().join("\n");
                    if let Some(script) = book.script(self, &style.font, &all) {
                        let rows: Vec<(Vec<Letter>, bool)> = script.lines.iter().enumerate().take(rows.len()).map(|(i, l)| (l.clone(), chosen.contains(&i))).collect();
                        sheet.list(&style, &rows, first);
                        resources = Some(script.face.resources.clone());
                    }
                }
            }
            b"Btn" if flags & PUSH_BUTTON != 0 => {
                let caption = in_one_line(&look.as_ref().and_then(|m| text(doc, &doc.resolve_key(m, b"CA"))).unwrap_or_default());
                if let Some(script) = book.script(self, &style.font, &caption).filter(|s| s.lines.iter().any(|l| !l.is_empty())) {
                    sheet.align = 1;
                    sheet.line(&style, &script.lines.concat());
                    resources = Some(script.face.resources.clone());
                }
            }
            b"Btn" => {
                // A check box or a radio button says in /AS whether it is on; a check box that
                // does not is as its value says.
                let state = doc.resolve_key(a, b"AS");
                let state = if state.is_null() && flags & RADIO == 0 { inherited(doc, a, b"V") } else { state };
                if state.as_name().is_some_and(|s| s != b"Off") {
                    let asked = look.as_ref().map(|m| doc.resolve_key(m, b"CA"));
                    let asked = asked.as_ref().and_then(|c| c.as_str()).and_then(|c| c.first().copied());
                    let shape = asked.unwrap_or(if flags & RADIO != 0 { b'l' } else { b'4' });
                    tick(sheet.out, &style.color, w, h, edge.pad(), shape);
                    painted = true;
                }
            }
            _ => {}
        }
        painted |= resources.is_some();
        out.push_str("Q\n");
        painted.then_some(Mark { content: out, resources, alpha: 1.0, blend: Blend::Normal })
    }

    /// A note written on the page itself: /Contents in the box, over its colour, as near the
    /// border as the border is wide.
    fn note(&mut self, book: &mut Book, a: &Dict, rect: Rect) -> Option<Mark> {
        let doc = self.doc;
        let da = doc.resolve_key(a, b"DA");
        let mut style = Style::of(da.as_str().unwrap_or(&book.style));
        if style.size <= 0.0 {
            style.size = WRAPPED_SIZE;
        }
        let mut out = String::from("q\n");
        // A line from the box to what the note is about.
        let callout = points(&doc.key_nums(a, b"CL").unwrap_or_default());
        let line = Border::of(doc, a).width;
        if callout.len() >= 2 && line > 0.0 {
            paint(&mut out, &style.color, true);
            let _ = writeln!(out, "{} w", num(line));
            polygon(&mut out, &callout);
            out.push_str("S\n");
        }
        // The box is the rectangle less what /RD takes from each side.
        let rd = doc.key_nums(a, b"RD").filter(|v| v.len() >= 4 && v.iter().all(|x| x.is_finite() && *x >= 0.0));
        let rd = rd.unwrap_or_else(|| vec![0.0; 4]);
        let (x0, y0, x1, y1) = (rect.x0 + rd[0], rect.y0 + rd[1], rect.x1 - rd[2], rect.y1 - rd[3]);
        let (x0, y0, x1, y1) = if x1 > x0 && y1 > y0 { (x0, y0, x1, y1) } else { (rect.x0, rect.y0, rect.x1, rect.y1) };
        let _ = writeln!(out, "1 0 0 1 {} {} cm", num(x0), num(y0));
        let (w, h) = (x1 - x0, y1 - y0);
        let edge = Edge::of(doc, a, color(doc, a, b"C").unwrap_or_default(), style.color.clone());
        let mut painted = edge.frame(&mut out, w, h) || out.len() > 40;
        let contents = text(doc, &doc.resolve_key(a, b"Contents")).unwrap_or_default();
        let mut resources = None;
        if let Some(script) = book.script(self, &style.font, &contents).filter(|s| s.lines.iter().any(|l| !l.is_empty())) {
            let align = doc.key_int(a, b"Q").unwrap_or(0);
            let mut sheet = Sheet { out: &mut out, w, h, pad: edge.width / 2.0, align };
            sheet.block(&style, &script.lines, 0.8, 1.2);
            resources = Some(script.face.resources.clone());
            painted = true;
        }
        out.push_str("Q\n");
        let alpha = doc.key_num(a, b"CA").filter(|v| v.is_finite()).unwrap_or(1.0).clamp(0.0, 1.0) as f32;
        painted.then_some(Mark { content: out, resources, alpha, blend: Blend::Normal })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A font that writes each of `has` with the code of its place and advances 0.5.
    fn face(has: &str) -> Face {
        let codes = has.chars().enumerate().map(|(i, c)| (c, (i as u32, 1, 0.5))).collect();
        Face { resources: Arc::new(Dict::new()), codes }
    }

    fn codes(line: &[Letter]) -> Vec<u32> {
        line.iter().map(|l| l.code).collect()
    }

    #[test]
    fn lines_as_they_were_typed() {
        let font = face("ab ");
        let (lines, cost) = font.letters(&typed("ab\r\na\tb\u{a0}\rb\n\u{2028}a"));
        let lines: Vec<Vec<u32>> = lines.iter().map(|l| codes(l)).collect();
        assert_eq!(lines, [vec![0, 1], vec![0, 2, 1, 2], vec![1], vec![], vec![0]]);
        assert_eq!(cost, (0, 0));
        assert!(font.letters(&typed("a b")).0[0].iter().map(|l| l.space).eq([false, true, false]));
        assert_eq!(in_one_line("a\r\nb\rc\nd\u{2029}e"), "a b c d e");
        // What the font does not have is left out and counted.
        let (lines, cost) = font.letters(&typed("axb\u{1}"));
        assert_eq!((codes(&lines[0]), cost), (vec![0, 1], (2, 0)));
        let (lines, cost) = font.letters(&typed(""));
        assert_eq!((lines.len(), lines[0].len(), cost), (1, 0, (0, 0)));
    }

    #[test]
    fn shapes_the_font_does_not_have() {
        // Beh at the start of a word, and beh, lam and alef in no shape.
        let font = face("\u{fe91}\u{628}\u{644}\u{627}");
        // Beh, beh: the second one has only its plain shape. Both read from the right.
        let (lines, cost) = font.letters(&typed("\u{628}\u{628}"));
        assert_eq!((codes(&lines[0]), cost), (vec![0, 1], (0, 1)));
        assert!(lines[0].iter().all(|l| l.level == 1));
        // Lam and alef, which are one sign, are written as the two letters.
        let (lines, cost) = font.letters(&typed("\u{644}\u{627}"));
        assert_eq!((codes(&lines[0]), cost), (vec![2, 3], (0, 1)));
        // With only one of the two the sign is missing.
        let (lines, cost) = face("\u{644}").letters(&typed("\u{644}\u{627}"));
        assert_eq!((codes(&lines[0]), cost), (vec![], (1, 0)));
    }
}
