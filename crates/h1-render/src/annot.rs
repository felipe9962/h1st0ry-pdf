//! Annotations: their normal appearance streams, laid over the page. The marks that bring none
//! (a highlight, a rectangle, an arrow, a line drawn by hand) are drawn from what their
//! dictionaries say; form fields and notes of text are written in `field.rs`.

use std::fmt::Write;
use std::sync::Arc;

use h1_core::doc::Document;
use h1_core::geom::{Matrix, Rect};
use h1_core::object::Dict;

use super::{Form, GState, Group, Interp};
use crate::canvas::{Blend, Clip};

/// Annotations drawn on one page at most.
const MAX_ANNOTS: usize = 20_000;
/// Annotation flags that keep it off the screen.
const HIDDEN: i64 = 1 << 1;
const NO_VIEW: i64 = 1 << 5;
/// The annotation flag that keeps it upright on a page that is shown turned.
const NO_ROTATE: i64 = 1 << 4;

impl Interp<'_> {
    /// Draws the annotations of a page over its content; `ctm` is the page matrix.
    pub fn annotations(&mut self, page: &Dict, ctm: Matrix) {
        let doc = self.doc;
        let list = doc.resolve_key(page, b"Annots");
        let Some(list) = list.as_array() else { return };
        for raw in list.iter().take(MAX_ANNOTS) {
            if self.stopped {
                break;
            }
            let a = doc.resolve(raw);
            if let Some(a) = a.as_dict() {
                self.annotation(a, ctm);
            }
        }
    }

    fn annotation(&mut self, a: &Dict, ctm: Matrix) {
        let doc = self.doc;
        if doc.resolve_key(a, b"Subtype").is_name(b"Popup") {
            return;
        }
        let flags = doc.key_int(a, b"F").unwrap_or(0);
        if flags & (HIDDEN | NO_VIEW) != 0 {
            return;
        }
        if a.get(b"OC").is_some_and(|o| !self.layers.visible(doc, o)) {
            return;
        }
        let ctm = if flags & NO_ROTATE != 0 { upright(doc, a, ctm) } else { ctm };
        let ap = doc.key_dict(a, b"AP");
        let mut normal = ap.as_ref().map(|ap| doc.resolve_key(ap, b"N")).unwrap_or_default();
        if normal.is_null() || self.stale(a) {
            return self.drawn(a, ctm);
        }
        if normal.as_stream().is_none() {
            // One appearance for each state, chosen by /AS.
            let Some(states) = normal.as_dict() else { return };
            let state = doc.resolve_key(a, b"AS");
            let Some(state) = state.as_name() else { return };
            normal = doc.resolve_key(states, state);
        }
        let Some(stream) = normal.as_stream() else { return };
        let Some(r) = doc.key_nums(a, b"Rect").filter(|v| v.len() >= 4) else { return };
        let rect = Rect::from_corners(r[0], r[1], r[2], r[3]);
        let form = self.form(stream);
        if form.oc.as_ref().is_some_and(|o| !self.layers.visible(doc, o)) {
            return;
        }
        // The box of the form, through its matrix, is fitted to the rectangle.
        let b = form.matrix.transform_rect(&form.bbox);
        let (bw, bh) = (b.width(), b.height());
        if !(bw > 0.0 && bh > 0.0 && bw.is_finite() && bh.is_finite()) || !(rect.width() > 0.0 && rect.height() > 0.0) {
            return;
        }
        let fit = Matrix::translate(-b.x0, -b.y0)
            .then(&Matrix::scale(rect.width() / bw, rect.height() / bh))
            .then(&Matrix::translate(rect.x0, rect.y0));
        let m = fit.then(&ctm);
        if !m.is_finite() {
            return;
        }
        self.clean(m, ctm);
        self.do_form(&form, false);
    }

    /// Each appearance starts from a clean graphics state.
    fn clean(&mut self, m: Matrix, ctm: Matrix) {
        let t = &mut self.t;
        t.gs = GState::new(m, Clip::rect(t.canvas.rect()), &self.gray);
        t.saved.clear();
        t.floor = 0;
        t.unsaved = 0;
        t.hidden = 0;
        t.marks.clear();
        t.path.clear();
        t.pending_clip = None;
        t.no_color = false;
        self.base = ctm;
    }

    /// An annotation without an appearance of its own, as its dictionary describes it.
    fn drawn(&mut self, a: &Dict, ctm: Matrix) {
        let Some(mark) = Mark::of(self.doc, a).or_else(|| self.written(a)) else { return };
        let form = Arc::new(Form {
            key: self.cache.fresh_key(),
            content: Arc::from(mark.content.into_bytes()),
            heavy: None,
            resources: mark.resources,
            matrix: Matrix::IDENTITY,
            bbox: Rect::INFINITE,
            // The whole mark is laid over the page at once, with its opacity.
            group: Some(Group { isolated: false, knockout: false, cs: None }),
            oc: None,
        });
        self.clean(ctm, ctm);
        self.t.gs.fill_alpha = mark.alpha;
        self.t.gs.blend = mark.blend;
        self.do_form(&form, false);
    }
}

/// The page matrix for an annotation that does not turn with the page: the upper left corner of
/// its rectangle stays where the page puts it, and the rest hangs from there as on a page that
/// is not turned.
fn upright(doc: &Document, a: &Dict, ctm: Matrix) -> Matrix {
    if ctm.b == 0.0 && ctm.c == 0.0 && ctm.a > 0.0 {
        return ctm;
    }
    let Some(r) = doc.key_nums(a, b"Rect").filter(|v| v.len() >= 4) else { return ctm };
    let rect = Rect::from_corners(r[0], r[1], r[2], r[3]);
    let det = ctm.det();
    let k = det.abs().sqrt();
    let corner = ctm.apply(rect.x0, rect.y1);
    let down = if det < 0.0 { -k } else { k };
    let m = Matrix::new(k, 0.0, 0.0, down, corner.x - k * rect.x0, corner.y - down * rect.y1);
    if m.is_finite() && k > 0.0 { m } else { ctm }
}

/// Numbers read from one array of an annotation, at most.
const MAX_NUMBERS: usize = 1 << 16;

/// What an annotation without an appearance looks like: page content, and how it meets the page.
pub(super) struct Mark {
    pub(super) content: String,
    /// Where the content finds what it names: only text names anything.
    pub(super) resources: Option<Arc<Dict>>,
    pub(super) alpha: f32,
    pub(super) blend: Blend,
}

type Point = (f64, f64);

impl Mark {
    fn of(doc: &Document, a: &Dict) -> Option<Mark> {
        let kind = doc.resolve_key(a, b"Subtype");
        let kind = kind.as_name()?;
        let mut out = String::new();
        let mut blend = Blend::Normal;
        match kind {
            b"Highlight" => {
                paint(&mut out, &color(doc, a, b"C").unwrap_or_else(|| vec![1.0, 1.0, 0.0]), false);
                for [ul, ur, ll, lr] in quads(doc, a) {
                    polygon(&mut out, &[ul, ur, lr, ll]);
                    out.push_str("f\n");
                }
                blend = Blend::Multiply;
            }
            b"Underline" | b"StrikeOut" | b"Squiggly" => {
                paint(&mut out, &color(doc, a, b"C").unwrap_or_else(|| vec![0.0]), true);
                // How far up the line of text the stroke goes.
                let up = if kind == b"StrikeOut" { 3.0 / 7.0 } else { 1.0 / 7.0 };
                for [ul, ur, ll, lr] in quads(doc, a) {
                    let (from, to) = (lerp(ll, ul, up), lerp(lr, ur, up));
                    let height = dist(ll, ul);
                    let _ = writeln!(out, "{} w", num(height / 16.0));
                    if kind == b"Squiggly" {
                        squiggle(&mut out, from, to, height / 14.0);
                    } else {
                        segment(&mut out, from, to);
                    }
                }
            }
            b"Square" | b"Circle" => {
                let border = Border::of(doc, a);
                let r = doc.key_nums(a, b"Rect").filter(|v| v.len() >= 4 && v.iter().all(|x| x.is_finite()))?;
                let rect = Rect::from_corners(r[0], r[1], r[2], r[3]);
                // The shape sits inside the rectangle by /RD, and its border inside the shape.
                let rd = doc.key_nums(a, b"RD").filter(|v| v.len() >= 4 && v.iter().all(|x| x.is_finite() && *x >= 0.0));
                let rd = rd.unwrap_or_else(|| vec![0.0; 4]);
                let half = border.width / 2.0;
                let (x0, y0, x1, y1) = (rect.x0 + rd[0] + half, rect.y0 + rd[1] + half, rect.x1 - rd[2] - half, rect.y1 - rd[3] - half);
                if !(x1 > x0 && y1 > y0) {
                    return None;
                }
                let op = border.set(&mut out, doc, a)?;
                if kind == b"Square" {
                    let _ = writeln!(out, "{} {} {} {} re", num(x0), num(y0), num(x1 - x0), num(y1 - y0));
                } else {
                    ellipse(&mut out, ((x0 + x1) / 2.0, (y0 + y1) / 2.0), (x1 - x0) / 2.0, (y1 - y0) / 2.0);
                }
                out.push_str(op);
            }
            b"Polygon" | b"PolyLine" => {
                let border = Border::of(doc, a);
                let v = points(&doc.key_nums(a, b"Vertices")?);
                if v.len() < 2 {
                    return None;
                }
                let op = border.set(&mut out, doc, a)?;
                polygon(&mut out, &v);
                if kind == b"Polygon" {
                    out.push_str(op);
                } else if border.width > 0.0 {
                    // An open line has no inside, whatever /IC says.
                    out.push_str("S\n");
                    border.endings(&mut out, doc, a, v[1], v[0], v[v.len() - 2], v[v.len() - 1]);
                }
            }
            b"Line" => {
                let border = Border::of(doc, a);
                let l = points(&doc.key_nums(a, b"L")?);
                if l.len() < 2 || border.width <= 0.0 {
                    return None;
                }
                border.set(&mut out, doc, a)?;
                segment(&mut out, l[0], l[1]);
                border.endings(&mut out, doc, a, l[1], l[0], l[0], l[1]);
            }
            b"Ink" => {
                let border = Border::of(doc, a);
                if border.width <= 0.0 {
                    return None;
                }
                border.set(&mut out, doc, a)?;
                out.push_str("1 J 1 j\n");
                let lists = doc.resolve_key(a, b"InkList");
                let mut budget = MAX_NUMBERS;
                for list in lists.as_array()?.iter() {
                    let list = doc.resolve(list);
                    let Some(list) = list.as_array() else { continue };
                    let nums: Vec<f64> = list.iter().take(budget).filter_map(|o| doc.resolve(o).as_num()).collect();
                    budget -= nums.len();
                    let v = points(&nums);
                    match v.len() {
                        0 => {}
                        // A dot, where the pen touched and left.
                        1 => segment(&mut out, v[0], v[0]),
                        _ => {
                            polygon(&mut out, &v);
                            out.push_str("S\n");
                        }
                    }
                }
            }
            _ => return None,
        }
        if out.is_empty() {
            return None;
        }
        let alpha = doc.key_num(a, b"CA").filter(|v| v.is_finite()).unwrap_or(1.0).clamp(0.0, 1.0) as f32;
        Some(Mark { content: out, resources: None, alpha, blend })
    }
}

/// The border of a shape: /BS, or the older /Border.
pub(super) struct Border {
    pub(super) width: f64,
    pub(super) dash: Vec<f64>,
}

impl Border {
    pub(super) fn of(doc: &Document, a: &Dict) -> Border {
        let good = |v: &f64| v.is_finite() && *v >= 0.0;
        let old = doc.key_nums(a, b"Border").unwrap_or_default();
        let mut border = Border { width: old.get(2).copied().filter(good).unwrap_or(1.0), dash: Vec::new() };
        if let Some(d) = doc.resolve_key(a, b"Border").as_array().and_then(|b| b.get(3)) {
            border.dash = doc.resolve(d).as_array().map(|d| d.iter().filter_map(|o| doc.resolve(o).as_num()).collect()).unwrap_or_default();
        }
        if let Some(bs) = doc.key_dict(a, b"BS") {
            if let Some(w) = doc.key_num(&bs, b"W").filter(good) {
                border.width = w;
            }
            border.dash = match doc.resolve_key(&bs, b"S").as_name() {
                Some(b"D") => doc.key_nums(&bs, b"D").unwrap_or_else(|| vec![3.0]),
                _ => Vec::new(),
            };
        }
        border.dash.truncate(16);
        if !border.dash.iter().all(good) || border.dash.iter().sum::<f64>() <= 0.0 {
            border.dash.clear();
        }
        border.width = border.width.min(1e4);
        border
    }

    /// Sets the line and the colours of a shape, and gives the operator that paints it: the inside
    /// with /IC and the border with /C, black when it is not said. `None` when nothing would show.
    fn set(&self, out: &mut String, doc: &Document, a: &Dict) -> Option<&'static str> {
        let stroke = color(doc, a, b"C").unwrap_or_else(|| vec![0.0]);
        let fill = color(doc, a, b"IC").unwrap_or_default();
        let stroked = self.width > 0.0 && !stroke.is_empty();
        if stroked {
            paint(out, &stroke, true);
            let _ = writeln!(out, "{} w", num(self.width));
            if !self.dash.is_empty() {
                out.push('[');
                for d in &self.dash {
                    let _ = write!(out, "{} ", num(*d));
                }
                out.push_str("] 0 d\n");
            }
        }
        if !fill.is_empty() {
            paint(out, &fill, false);
        }
        match (stroked, !fill.is_empty()) {
            (true, true) => Some("b\n"),
            (true, false) => Some("s\n"),
            (false, true) => Some("f\n"),
            (false, false) => None,
        }
    }

    /// The ends of a line, from /LE: the first where the line starts at `start` coming from
    /// `after`, the second where it ends at `end` coming from `before`.
    fn endings(&self, out: &mut String, doc: &Document, a: &Dict, after: Point, start: Point, before: Point, end: Point) {
        let le = doc.resolve_key(a, b"LE");
        let Some(le) = le.as_array() else { return };
        let filled = color(doc, a, b"IC").is_some_and(|c| !c.is_empty());
        out.push_str("[] 0 d\n");
        for (i, (tip, from)) in [(start, after), (end, before)].into_iter().enumerate() {
            let kind = le.get(i).map(|o| doc.resolve(o));
            let Some(kind) = kind.as_ref().and_then(|k| k.as_name()) else { continue };
            let len = dist(from, tip);
            if len <= 0.0 {
                continue;
            }
            // Along the line towards its end, and across it.
            let along = ((tip.0 - from.0) / len, (tip.1 - from.1) / len);
            let across = (-along.1, along.0);
            let at = |u: f64, v: f64| (tip.0 + along.0 * u + across.0 * v, tip.1 + along.1 * u + across.1 * v);
            let w = self.width.max(1.0);
            let close = if filled { "b\n" } else { "s\n" };
            match kind {
                b"OpenArrow" | b"ClosedArrow" | b"ROpenArrow" | b"RClosedArrow" => {
                    let back = if kind.starts_with(b"R") { 8.8 * w } else { -8.8 * w };
                    polygon(out, &[at(back, 4.5 * w), tip, at(back, -4.5 * w)]);
                    out.push_str(if kind.ends_with(b"OpenArrow") { "S\n" } else { close });
                }
                b"Butt" => segment(out, at(0.0, 3.0 * w), at(0.0, -3.0 * w)),
                b"Slash" => segment(out, at(1.5 * w, 2.6 * w), at(-1.5 * w, -2.6 * w)),
                b"Square" => {
                    let r = 2.5 * w;
                    polygon(out, &[at(r, r), at(-r, r), at(-r, -r), at(r, -r)]);
                    out.push_str(close);
                }
                b"Diamond" => {
                    let r = 2.5 * w;
                    polygon(out, &[at(r, 0.0), at(0.0, r), at(-r, 0.0), at(0.0, -r)]);
                    out.push_str(close);
                }
                b"Circle" => {
                    ellipse(out, tip, 2.5 * w, 2.5 * w);
                    out.push_str(close);
                }
                _ => {}
            }
        }
    }
}

/// A number as page content takes it.
pub(super) fn num(v: f64) -> String {
    let v = if v.is_finite() { v.clamp(-1e9, 1e9) } else { 0.0 };
    format!("{v:.4}")
}

/// A colour of an annotation: no components for none at all, else gray, RGB or CMYK.
pub(super) fn color(doc: &Document, a: &Dict, key: &[u8]) -> Option<Vec<f64>> {
    let c = doc.key_nums(a, key)?;
    matches!(c.len(), 0 | 1 | 3 | 4).then(|| c.iter().map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }).collect())
}

pub(super) fn paint(out: &mut String, c: &[f64], stroke: bool) {
    let op = match (c.len(), stroke) {
        (1, false) => "g",
        (1, true) => "G",
        (3, false) => "rg",
        (3, true) => "RG",
        (4, false) => "k",
        (4, true) => "K",
        _ => return,
    };
    for v in c {
        let _ = write!(out, "{} ", num(*v));
    }
    let _ = writeln!(out, "{op}");
}

pub(super) fn points(nums: &[f64]) -> Vec<Point> {
    nums.chunks_exact(2).take(MAX_NUMBERS / 2).filter(|p| p[0].is_finite() && p[1].is_finite()).map(|p| (p[0], p[1])).collect()
}

/// The quadrilaterals of a text markup, each as upper left, upper right, lower left, lower right:
/// the order every writer uses.
fn quads(doc: &Document, a: &Dict) -> Vec<[Point; 4]> {
    let p = points(&doc.key_nums(a, b"QuadPoints").unwrap_or_default());
    p.chunks_exact(4).map(|q| [q[0], q[1], q[2], q[3]]).collect()
}

fn lerp(a: Point, b: Point, t: f64) -> Point {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

fn dist(a: Point, b: Point) -> f64 {
    (b.0 - a.0).hypot(b.1 - a.1)
}

pub(super) fn polygon(out: &mut String, v: &[Point]) {
    for (i, p) in v.iter().enumerate() {
        let _ = writeln!(out, "{} {} {}", num(p.0), num(p.1), if i == 0 { "m" } else { "l" });
    }
}

fn segment(out: &mut String, a: Point, b: Point) {
    polygon(out, &[a, b]);
    out.push_str("S\n");
}

pub(super) fn ellipse(out: &mut String, c: Point, rx: f64, ry: f64) {
    // How far the handles of a quarter of a circle go.
    const K: f64 = 0.552_284_749_830_793_4;
    let (kx, ky) = (rx * K, ry * K);
    let _ = writeln!(out, "{} {} m", num(c.0 + rx), num(c.1));
    let mut arc = |a: Point, b: Point, e: Point| {
        let _ = writeln!(out, "{} {} {} {} {} {} c", num(a.0), num(a.1), num(b.0), num(b.1), num(e.0), num(e.1));
    };
    arc((c.0 + rx, c.1 + ky), (c.0 + kx, c.1 + ry), (c.0, c.1 + ry));
    arc((c.0 - kx, c.1 + ry), (c.0 - rx, c.1 + ky), (c.0 - rx, c.1));
    arc((c.0 - rx, c.1 - ky), (c.0 - kx, c.1 - ry), (c.0, c.1 - ry));
    arc((c.0 + kx, c.1 - ry), (c.0 + rx, c.1 - ky), (c.0 + rx, c.1));
}

/// A line that goes up and down by `step` on its way from `a` to `b`.
fn squiggle(out: &mut String, a: Point, b: Point, step: f64) {
    let len = dist(a, b);
    if !(step > 0.0 && len > 0.0) {
        return;
    }
    let n = ((len / step).ceil() as usize).clamp(1, 4096);
    let across = (-(b.1 - a.1) / len * step, (b.0 - a.0) / len * step);
    let v: Vec<Point> = (0..=n)
        .map(|i| {
            let p = lerp(a, b, i as f64 / n as f64);
            if i % 2 == 1 { (p.0 + across.0, p.1 + across.1) } else { p }
        })
        .collect();
    polygon(out, &v);
    out.push_str("S\n");
}
