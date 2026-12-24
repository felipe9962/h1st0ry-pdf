//! Text extraction through the interpreter: with a sink in place, content is walked as for drawing
//! but only the operators that move or show text run, and the glyphs shown are recorded instead of
//! painted. Without one, drawing pays a null check for each stream, form and string.

use std::collections::HashMap;
use std::sync::Arc;

use h1_core::doc::Document;
use h1_core::geom::Matrix;
use h1_core::meta::decode_pdf_text_string;
use h1_core::object::{Dict, Object};
use h1_font::{Font, FontText};

use super::{MAX_FONTS, Show};
use crate::content::ContentLexer;
use crate::interp::{Cat, Form, Interp, Res};

/// Glyphs recorded from one page; what comes after them is dropped.
const MAX_GLYPHS: usize = 1 << 20;
/// Bytes of text recorded from one page: a hostile font can give every glyph dozens of characters.
const MAX_TEXT: usize = 16 << 20;
/// Marked-content sequences followed inside each other.
const MAX_MARKS: usize = 1 << 12;

/// What the glyphs of one shown string have in common, in device space.
#[derive(Clone, Copy, Debug)]
pub struct Run {
    /// Unit vector along which the text advances.
    pub dir: [f32; 2],
    /// Length of an em along the advance; the yardstick for gaps.
    pub em: f32,
    /// Extent of the glyphs across the advance: towards the top of the letters, and towards the
    /// next line (both measured from the baseline, normally positive).
    pub above: f32,
    pub below: f32,
}

/// One glyph as shown.
#[derive(Clone, Copy, Debug)]
pub struct Shown {
    pub run: u32,
    /// Its text: a range of `TextSink::text`.
    pub from: u32,
    pub to: u32,
    /// Pen position on the baseline.
    pub at: [f32; 2],
    /// Advance of the glyph itself along the run.
    pub advance: f32,
    /// Extra advance from character and word spacing.
    pub pad: f32,
}

/// Collects the text of a page.
#[derive(Default)]
pub struct TextSink {
    pub runs: Vec<Run>,
    pub shown: Vec<Shown>,
    pub text: String,
    /// Something was left out for want of room.
    pub full: bool,
    /// Kept from page to page, like the fonts themselves.
    fonts: HashMap<usize, (Arc<Font>, Arc<FontText>)>,
    /// Open marked-content sequences: the first glyph and the replacement text of those that have one.
    marks: Vec<Option<(usize, String)>>,
}

impl TextSink {
    /// Forgets the page but not the fonts.
    pub fn clear(&mut self) {
        self.runs.clear();
        self.shown.clear();
        self.text.clear();
        self.marks.clear();
        self.full = false;
    }

    /// Reads the textual side of a font that has just been loaded.
    pub fn learn(&mut self, doc: &Document, dict: &Dict, font: &Arc<Font>) -> Arc<FontText> {
        if self.fonts.len() >= MAX_FONTS {
            self.fonts.clear();
        }
        let t = Arc::new(FontText::load(doc, dict, font));
        // Keyed by address, so the font is kept alive beside it.
        self.fonts.insert(Arc::as_ptr(font) as usize, (font.clone(), t.clone()));
        t
    }

    fn open_mark(&mut self, text: Option<String>) {
        if self.marks.len() < MAX_MARKS {
            // Only the outermost replacement counts: it already covers what is inside.
            let nested = self.marks.iter().any(Option::is_some);
            self.marks.push(text.filter(|_| !nested).map(|t| (self.shown.len(), t)));
        }
    }

    /// Ends a marked-content sequence; /ActualText is shared out among the glyphs it stands for, so
    /// that each character still has a place on the page.
    fn close_mark(&mut self) {
        let Some(Some((from, actual))) = self.marks.pop() else { return };
        let glyphs = self.shown.get_mut(from..).unwrap_or(&mut []);
        let count = glyphs.len();
        let Some(first) = glyphs.first() else { return };
        if self.text.get(first.from as usize..) == Some(actual.as_str()) || self.text.len() + actual.len() > MAX_TEXT {
            return;
        }
        let letters = actual.chars().count().max(1);
        let mut chars = actual.chars().enumerate().peekable();
        for (i, g) in glyphs.iter_mut().enumerate() {
            g.from = self.text.len() as u32;
            while let Some((_, c)) = chars.next_if(|(k, _)| k * count / letters <= i) {
                self.text.push(match c {
                    '\u{ad}' => '-',
                    c if c.is_whitespace() => ' ',
                    c => c,
                });
            }
            g.to = self.text.len() as u32;
        }
    }
}

impl Interp<'_> {
    /// `run` for text: skips paths, paint and images, which make up most of the work of a page.
    pub(in crate::interp) fn run_text(&mut self, data: &[u8]) {
        let mut lx = ContentLexer::new(data);
        let mut st: Vec<Object> = Vec::with_capacity(16);
        while let Some(op) = lx.next_op(&mut st) {
            self.ops += 1;
            if self.ops & 0x3ff == 0 && self.deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                self.stopped = true;
            }
            if self.stopped {
                break;
            }
            match op {
                b"q" | b"Q" | b"cm" | b"gs" | b"BMC" => {
                    if op == b"BMC"
                        && let Some(s) = self.sink.as_deref_mut()
                    {
                        s.open_mark(None);
                    }
                    self.op(op, &st, &mut lx);
                }
                b"BDC" => {
                    let actual = self.actual_text(st.last());
                    if let Some(s) = self.sink.as_deref_mut() {
                        s.open_mark(actual);
                    }
                    self.op(op, &st, &mut lx);
                }
                b"EMC" => {
                    if let Some(s) = self.sink.as_deref_mut() {
                        s.close_mark();
                    }
                    self.op(op, &st, &mut lx);
                }
                b"Do" => {
                    if let Some(Object::Name(n)) = st.last()
                        && !self.hidden()
                        && let Res::Form(f) = self.lookup(Cat::XObject, n)
                        && f.oc.as_ref().is_none_or(|o| self.layers.visible(self.doc, o))
                    {
                        self.do_form(&f, false);
                    }
                }
                b"BI" => {
                    // Hidden images are stepped over without being decoded.
                    self.t.hidden += 1;
                    self.op(op, &st, &mut lx);
                    self.t.hidden -= 1;
                }
                _ if op.first().is_some_and(|c| matches!(c, b'T' | b'B' | b'E' | b'\'' | b'"')) => self.text_op(op, &st),
                _ => {}
            }
            st.clear();
        }
    }

    /// The /ActualText of a marked-content property list.
    fn actual_text(&mut self, props: Option<&Object>) -> Option<String> {
        let props = match props? {
            Object::Name(n) => match self.lookup(Cat::Properties, n) {
                Res::Props(o) => self.doc.resolve(&o),
                _ => return None,
            },
            o => o.clone(),
        };
        match self.doc.resolve_key(props.as_dict()?, b"ActualText") {
            Object::Str(s) => Some(decode_pdf_text_string(&s)),
            _ => None,
        }
    }

    /// `do_form` for text: neither clip nor groups matter.
    pub(in crate::interp) fn form_text(&mut self, form: &Arc<Form>) {
        let saved = self.t.gs.clone();
        self.t.gs.ctm = form.matrix.then(&saved.ctm);
        if self.t.gs.ctm.is_finite() {
            let marks = self.sink.as_deref_mut().map(|s| std::mem::take(&mut s.marks));
            self.run_form(form);
            if let (Some(s), Some(m)) = (self.sink.as_deref_mut(), marks) {
                s.marks = m;
            }
        }
        self.t.gs = saved;
    }

    /// `show_str` for text: records the glyphs and moves the pen just the same.
    pub(super) fn record(&mut self, cx: &mut Show, s: &[u8]) {
        let hidden = self.hidden();
        let Some(mut sink) = self.sink.take() else { return };
        let meaning = match sink.fonts.get(&(Arc::as_ptr(&cx.font) as usize)) {
            Some((_, t)) => t.clone(),
            // The stand-in for a missing font has no dictionary.
            None => sink.learn(self.doc, &Dict::new(), &cx.font),
        };
        let (fs, th) = (cx.ts.size, cx.ts.h_scale);
        let m = self.text.tm.then(&cx.ctm);
        let run = run_of(cx, &m, &meaning);
        let index = sink.runs.len() as u32;
        let room = sink.shown.len() < MAX_GLYPHS && sink.text.len() < MAX_TEXT;
        let keep = !hidden && run.is_some() && room;
        sink.full |= !hidden && !room;
        // Text space to device lengths along the advance.
        let along = if cx.vertical { fs * m.c.hypot(m.d) } else { fs * th * m.a.hypot(m.b) }.abs();
        let unit = if fs != 0.0 { along / fs.abs() } else { 0.0 };
        let tm = &mut self.text.tm;
        let mut any = false;
        meaning.decode(&cx.font, s, |g, text| {
            let space = cx.ts.char_space + if g.is_space { cx.ts.word_space } else { 0.0 };
            if keep && sink.shown.len() < MAX_GLYPHS && sink.text.len() < MAX_TEXT {
                let p = tm.then(&cx.ctm);
                let at = [(cx.ts.rise * p.c + p.e) as f32, (cx.ts.rise * p.d + p.f) as f32];
                let advance = if cx.vertical { g.v_advance.abs() } else { g.advance };
                // Down the page is the way of vertical text whatever the sign of its advance.
                let pad = if cx.vertical { -space } else { space * fs.signum() };
                if at.iter().all(|v| v.is_finite()) {
                    let from = sink.text.len() as u32;
                    sink.text.push_str(text);
                    let to = sink.text.len() as u32;
                    sink.shown.push(Shown {
                        run: index,
                        from,
                        to,
                        at,
                        advance: (advance as f64 * along) as f32,
                        pad: (pad * unit) as f32,
                    });
                    any = true;
                }
            }
            let (e, f) = if cx.vertical {
                let ty = g.v_advance as f64 * fs + space;
                (ty * tm.c + tm.e, ty * tm.d + tm.f)
            } else {
                let tx = (g.advance as f64 * fs + space) * th;
                (tx * tm.a + tm.e, tx * tm.b + tm.f)
            };
            if e.is_finite() && f.is_finite() {
                tm.e = e;
                tm.f = f;
            }
        });
        if any && let Some(r) = run {
            sink.runs.push(r);
        }
        self.sink = Some(sink);
    }
}

/// Direction and size of the text about to be shown; `None` when it would have none.
fn run_of(cx: &Show, m: &Matrix, meaning: &FontText) -> Option<Run> {
    let (fs, th) = (cx.ts.size, cx.ts.h_scale);
    // The advance, and the way up across it, for one em.
    let (ax, ay, ux, uy) = if cx.vertical {
        (-fs * m.c, -fs * m.d, fs * th * m.a, fs * th * m.b)
    } else {
        (fs * th * m.a, fs * th * m.b, fs * m.c, fs * m.d)
    };
    let em = ax.hypot(ay);
    if !(em.is_finite() && em > 1e-6 && ux.is_finite() && uy.is_finite()) {
        return None;
    }
    let dir = [ax / em, ay / em];
    // Only what stands across the advance counts, so slanted letters keep their height. With y
    // down, up is to the left of the advance; mirrored text has it on the other side.
    let up = ux * dir[1] - uy * dir[0];
    let (mut above, mut below) = if cx.vertical {
        // Glyphs of vertical text are centred on the line.
        (0.5 * up, 0.5 * up)
    } else {
        (f64::from(meaning.ascent) * up, -f64::from(meaning.descent) * up)
    };
    if up < 0.0 {
        (above, below) = (-below, -above);
        if cx.vertical {
            (above, below) = (above.abs(), below.abs());
        }
    }
    let tall = above + below;
    if !(tall.is_finite() && tall > 1e-6) {
        return None;
    }
    // Glyph procedures work in units of their own: there the height of the letters is the em.
    let em = if cx.type3 { tall } else { em };
    Some(Run { dir: dir.map(|v| v as f32), em: em as f32, above: above as f32, below: below as f32 })
}
