//! An open document as the viewer sees it: sizes, images and text of its pages, outline, links.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use h1_core::doc::Document;
use h1_core::geom::IRect;
use h1_core::meta::{self, Destination, DocumentInfo, LinkTarget, OutlineItem, PageLabels, PageObjMap};
use h1_render::region::{MAX_REGION_SIDE, PageFrame};
use h1_render::{Fine, PageText, Renderer, TextExtractor};

use crate::desk::{Answer, Desk, Key, Rush};
use crate::json;
use crate::png::bitmap;
use crate::search::Phrase;

/// Side of a tile in pixels. The page script has the same number.
pub const TILE: usize = 512;
/// Pages up to this many pixels are drawn whole and cut into tiles afterwards, which makes the
/// tiles fit each other exactly and costs little more than a single one of them.
const WHOLE: usize = 12 << 20;
/// Bigger ones are drawn in squares of this side, a multiple of the tile's.
const SHEET: usize = 4 * TILE;
/// Bytes of drawn pages and of text kept.
const SHEET_ROOM: usize = 256 << 20;
const TEXT_ROOM: usize = 64 << 20;
/// What a page may take. What there is by then is shown.
const DRAW_TIME: Duration = Duration::from_secs(30);
const TEXT_TIME: Duration = Duration::from_secs(10);
/// Pages a renderer draws before it starts afresh, so that fonts and images seen long ago go away.
const FRESH: usize = 64;
/// Longest side of a page as it is shown, in points: what browsers can still lay out.
const LONGEST: f64 = 20_000.0;
const MAX_PAGES: usize = 200_000;
/// Time for measuring the pages; the rest are taken to be like the last one.
const MEASURE_TIME: Duration = Duration::from_secs(5);
/// A batch of matches is sent off after this long or when it has this many.
const SEARCH_TIME: Duration = Duration::from_millis(120);
const SEARCH_BATCH: usize = 400;
/// Deep but legal nesting recurses; the stack is only committed as it is used.
const STACK: usize = 1 << 30;

/// What the renderer draws in one go.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SheetKey {
    page: u32,
    /// Longest side of the whole page in pixels.
    side: u32,
    /// Square of the page, or 0, 0 with all of it.
    col: u32,
    row: u32,
}

impl Key for SheetKey {
    fn group(&self) -> u64 {
        u64::from(self.page)
    }
}

struct Sheet {
    width: usize,
    height: usize,
    rgb: Vec<u8>,
    partial: bool,
}

/// How a page is shown: its size in points and what those are multiplied by to be reasonable.
#[derive(Clone, Copy, PartialEq)]
struct Shown {
    w: f64,
    h: f64,
    k: f64,
}

impl Shown {
    fn of(size: [f64; 2]) -> Shown {
        let long = size[0].max(size[1]);
        let k = if long.is_finite() && long > 0.0 { long.clamp(1.0, LONGEST) / long } else { 1.0 };
        let fix = |v: f64| if v.is_finite() { (v * k).clamp(0.01, LONGEST) } else { 1.0 };
        Shown { w: fix(size[0]), h: fix(size[1]), k }
    }
}

pub struct Tile {
    /// A Windows bitmap.
    pub image: Vec<u8>,
    /// Time ran out before the page was finished.
    pub partial: bool,
}

pub struct Book {
    doc: Arc<Document>,
    pub info: DocumentInfo,
    pages: Vec<Shown>,
    map: PageObjMap,
    labels: PageLabels,
    sheets: Desk<SheetKey, Sheet>,
    texts: Desk<u32, PageText>,
}

impl Book {
    /// Prepares a document and starts the threads that draw and read it.
    pub fn new(doc: Document) -> Arc<Book> {
        let doc = Arc::new(doc);
        let mut pages: Vec<Shown> = Vec::new();
        let letter = Shown { w: 612.0, h: 792.0, k: 1.0 };
        meta::for_each_page(&doc, MEASURE_TIME, |i, page| {
            if i < MAX_PAGES {
                let last = *pages.last().unwrap_or(&letter);
                pages.push(page.map_or(last, |p| Shown::of(PageFrame::of(&p).size())));
            }
        });
        let last = *pages.last().unwrap_or(&letter);
        pages.resize(doc.page_count().min(MAX_PAGES), last);
        let book = Arc::new(Book {
            info: DocumentInfo::read(&doc),
            map: PageObjMap::build(&doc),
            labels: PageLabels::read(&doc),
            pages,
            sheets: Desk::new(SHEET_ROOM),
            texts: Desk::new(TEXT_ROOM),
            doc,
        });
        let cores = thread::available_parallelism().map_or(2, |n| n.get());
        for _ in 0..cores.clamp(2, 4) {
            let b = book.clone();
            spawn(move || b.draw());
        }
        for _ in 0..2 {
            let b = book.clone();
            spawn(move || b.read());
        }
        book
    }

    /// Lets the threads go. Whoever is waiting for something gets nothing.
    pub fn close(&self) {
        self.sheets.close();
        self.texts.close();
    }

    fn draw(&self) {
        struct Hand {
            renderer: Renderer,
            pages: usize,
            last: u32,
        }
        let make = |hand: &mut Hand, key: &SheetKey| {
            let r = &mut hand.renderer;
            if key.page != hand.last {
                hand.last = key.page;
                hand.pages += 1;
                if hand.pages % FRESH == 0 {
                    r.reset();
                }
            }
            let until = Some(Instant::now() + DRAW_TIME);
            let page = self.doc.page(key.page as usize).map_err(|e| e.msg)?;
            let (w, h) = PageFrame::of(&page).pixels(key.side);
            let out = if whole(w, h) {
                r.render(key.page as usize, key.side, until)
            } else {
                let (x, y) = (key.col as i32 * SHEET as i32, key.row as i32 * SHEET as i32);
                r.render_region(key.page as usize, key.side, IRect::new(x, y, x + SHEET as i32, y + SHEET as i32), until)
            };
            let out = out.map_err(|e| e.msg)?;
            let bytes = out.rgb.len();
            Ok((Sheet { width: out.width, height: out.height, rgb: out.rgb, partial: out.partial }, bytes))
        };
        // On screen a page comes at once or not at all: no second, finer drawing.
        let mut renderer = Renderer::shared(self.doc.clone());
        renderer.fine = Fine::Never;
        let hand = Hand { renderer, pages: 0, last: u32::MAX };
        self.sheets.serve(hand, make, |hand| hand.renderer.reset());
    }

    fn read(&self) {
        let make = |t: &mut TextExtractor, page: &u32| {
            let text = t.page(*page as usize, Some(Instant::now() + TEXT_TIME)).map_err(|e| e.msg)?;
            let bytes = text.lines.iter().map(|l| l.text.len() + l.chars.len() * 20 + 96).sum::<usize>() + 256;
            Ok((text, bytes))
        };
        self.texts.serve(TextExtractor::new(self.doc.clone()), make, TextExtractor::reset);
    }

    /// Whether the document has a page with this index, from 0.
    pub fn has(&self, page: usize) -> bool {
        page < self.pages.len()
    }

    /// The tile `x, y` of a page whose longest side takes `side` pixels.
    pub fn tile(&self, page: usize, side: u32, [x, y]: [usize; 2], rush: Rush, gone: impl FnMut() -> bool) -> Answer<Tile> {
        let no = |why: &str| Answer::Failed(why.to_string());
        if page >= self.pages.len() || side == 0 || side > MAX_REGION_SIDE {
            return no("no existe");
        }
        let (w, h) = match self.doc.page(page) {
            Ok(p) => PageFrame::of(&p).pixels(side),
            Err(e) => return Answer::Failed(e.msg),
        };
        if x > w / TILE || y > h / TILE {
            return no("fuera de la página");
        }
        let (px, py) = (x * TILE, y * TILE);
        let (col, row) = if whole(w, h) { (0, 0) } else { (px / SHEET, py / SHEET) };
        let key = SheetKey { page: page as u32, side, col: col as u32, row: row as u32 };
        let sheet = match self.sheets.get(&key, rush, gone) {
            Answer::Ready(s) => s,
            Answer::Failed(e) => return Answer::Failed(e),
            Answer::Gone => return Answer::Gone,
        };
        let (px, py) = (px - col * SHEET, py - row * SHEET);
        if px >= sheet.width || py >= sheet.height {
            return no("fuera de la página");
        }
        let cut = [px, py, TILE.min(sheet.width - px), TILE.min(sheet.height - py)];
        Answer::Ready(Arc::new(Tile { image: bitmap(&sheet.rgb, 3 * sheet.width, cut), partial: sheet.partial }))
    }

    pub fn text(&self, page: usize, rush: Rush, gone: impl FnMut() -> bool) -> Answer<PageText> {
        if page >= self.pages.len() {
            return Answer::Failed("no existe".to_string());
        }
        self.texts.get(&(page as u32), rush, gone)
    }

    /// Name, sizes and data of the document.
    pub fn describe(&self, name: &str) -> String {
        let mut out = String::from("{\"nombre\":");
        json::string(&mut out, name);
        // Equal pages in a row go together: width, height and how many.
        let mut runs: Vec<(Shown, usize)> = Vec::new();
        for p in &self.pages {
            match runs.last_mut() {
                Some((q, n)) if q == p => *n += 1,
                _ => runs.push((*p, 1)),
            }
        }
        out.push_str(",\"paginas\":");
        json::list(&mut out, runs, |out, (p, n)| out.push_str(&format!("[{:.4},{:.4},{n}]", p.w, p.h)));
        if !self.labels.is_empty() {
            out.push_str(",\"etiquetas\":");
            json::list(&mut out, 0..self.pages.len(), |out, i| json::string(out, &self.labels.label_for(i)));
        }
        out.push_str(&format!(",\"indice\":{},\"datos\":", self.info.has_outline));
        let i = &self.info;
        let date = |d: &Option<String>| d.as_deref().map(meta::format_pdf_date);
        let facts = [
            ("Título", &i.title),
            ("Autor", &i.author),
            ("Asunto", &i.subject),
            ("Palabras clave", &i.keywords),
            ("Creado con", &i.creator),
            ("Generado por", &i.producer),
            ("Creado", &date(&i.creation_date)),
            ("Modificado", &date(&i.mod_date)),
            ("Versión de PDF", &Some(i.pdf_version.clone())),
            ("Cifrado", &i.encryption_desc),
        ];
        let facts = facts.into_iter().filter_map(|(name, v)| Some((name, v.as_deref()?)));
        json::list(&mut out, facts.filter(|(_, v)| !v.trim().is_empty()), |out, (name, v)| {
            json::list(out, [name, v], json::string)
        });
        out.push('}');
        out
    }

    /// Where a destination is on its page as shown.
    fn place(&self, d: &Destination) -> [Option<f64>; 3] {
        let at = match (self.pages.get(d.page), self.doc.page(d.page)) {
            (Some(s), Ok(p)) if d.x.is_some() || d.y.is_some() => {
                let bx = p.crop_box;
                // On a turned page one of the two gives the height, whichever is there.
                let turned = matches!(p.rotate, 90 | 270);
                let useful = if turned { d.x.is_some() } else { d.y.is_some() };
                let at = PageFrame::of(&p).view_matrix().apply(d.x.unwrap_or(bx.x0), d.y.unwrap_or(bx.y1));
                [(at.x * s.k).clamp(0.0, s.w), (at.y * s.k).clamp(0.0, s.h)].map(|v| (useful && v.is_finite()).then_some(v))
            }
            _ => [None, None],
        };
        [(d.page < self.pages.len()).then_some(d.page as f64), at[0], at[1]]
    }

    fn put_place(&self, out: &mut String, d: Option<&Destination>) {
        let place = d.map_or([None; 3], |d| self.place(d));
        json::list(out, place, |out, v| match v {
            Some(v) => json::number(out, v),
            None => out.push_str("null"),
        });
    }

    /// The outline: `[title, [page, x, y], uri, open, children]` for every entry.
    pub fn outline(&self) -> String {
        fn put(book: &Book, out: &mut String, items: &[OutlineItem]) {
            json::list(out, items, |out, i| {
                out.push('[');
                json::string(out, &i.title);
                out.push(',');
                book.put_place(out, i.dest.as_ref());
                out.push(',');
                match i.uri.as_deref().filter(|u| meta::is_safe_uri(u)) {
                    Some(u) => json::string(out, u),
                    None => out.push_str("null"),
                }
                out.push_str(if i.open { ",true," } else { ",false," });
                put(book, out, &i.children);
                out.push(']');
            });
        }
        let mut out = String::new();
        put(self, &mut out, &meta::outline(&self.doc, &self.map));
        out
    }

    /// What lies over the image of a page: `lineas`, each `[angle, top, height, begins a paragraph,
    /// [word, from, to, ...]]`, and `enlaces`, each `[x, y, width, height, [page, x, y], uri]`.
    pub fn layer(&self, page: usize, rush: Rush, gone: impl FnMut() -> bool) -> Answer<String> {
        let text = match self.text(page, rush, gone) {
            Answer::Ready(t) => Some(t),
            // The links may work even so.
            Answer::Failed(_) => None,
            Answer::Gone => return Answer::Gone,
        };
        let Some(shown) = self.pages.get(page) else { return Answer::Failed("no existe".to_string()) };
        let k = shown.k;
        let mut out = String::from("{\"lineas\":");
        let lines = text.as_ref().map_or(&[][..], |t| &t.lines);
        json::list(&mut out, lines, |out, l| {
            out.push('[');
            json::number(out, f64::from(l.angle()));
            for v in [l.top, l.bottom - l.top] {
                out.push(',');
                json::number(out, f64::from(v) * k);
            }
            out.push_str(if l.apart { ",1," } else { ",0," });
            let words = l.words().filter_map(|w| Some((w.clone(), l.span(w)?)));
            json::list(out, words, |out, (w, s)| {
                json::string(out, &l.text[w]);
                for v in [s[0], s[2]] {
                    out.push(',');
                    json::number(out, f64::from(v) * k);
                }
            });
            out.push(']');
        });
        out.push_str(",\"enlaces\":");
        let links = self.doc.page(page).map_or(Vec::new(), |p| {
            let m = PageFrame::of(&p).view_matrix();
            let links = meta::page_links(&self.doc, &p, &self.map).into_iter();
            links.map(|l| (m.transform_rect(&l.rect), l.target)).collect()
        });
        json::list(&mut out, links, |out, (r, target)| {
            out.push('[');
            for v in [r.x0, r.y0, r.width(), r.height()] {
                json::number(out, v * k);
                out.push(',');
            }
            let (dest, uri) = match target {
                LinkTarget::GoTo(d) => (Some(d), None),
                LinkTarget::Uri(u) => (None, Some(u)),
                LinkTarget::Named(n) => {
                    let to = match n.as_str() {
                        "NextPage" => Some(page + 1),
                        "PrevPage" => page.checked_sub(1),
                        "FirstPage" => Some(0),
                        "LastPage" => self.pages.len().checked_sub(1),
                        _ => None,
                    };
                    (to.map(|page| Destination { page, x: None, y: None, zoom: None }), None)
                }
            };
            self.put_place(out, dest.as_ref());
            out.push(',');
            match uri.filter(|u| meta::is_safe_uri(u)) {
                Some(u) => json::string(out, &u),
                None => out.push_str("null"),
            }
            out.push(']');
        });
        out.push('}');
        Answer::Ready(Arc::new(out))
    }

    /// Looks for a phrase from page `from` on for a moment. `hallados` has, for each match, its page
    /// and its boxes `[angle, u0, top, u1, bottom, ...]`; `sigue` is the page to go on from.
    pub fn search(&self, phrase: &Phrase, from: usize, mut gone: impl FnMut() -> bool) -> Answer<String> {
        let start = Instant::now();
        let mut out = String::from("{\"hallados\":[");
        let mut count = 0;
        let mut page = from;
        while page < self.pages.len() {
            if page > from && (count >= SEARCH_BATCH || start.elapsed() > SEARCH_TIME) {
                break;
            }
            for next in page + 1..(page + 4).min(self.pages.len()) {
                self.texts.ahead(&(next as u32));
            }
            let text = match self.text(page, Rush::Soon, &mut gone) {
                Answer::Ready(t) => t,
                Answer::Failed(_) => {
                    page += 1;
                    continue;
                }
                Answer::Gone => return Answer::Gone,
            };
            let k = self.pages[page].k;
            for m in phrase.find(&text) {
                if count > 0 {
                    out.push(',');
                }
                count += 1;
                out.push_str(&format!("[{page},"));
                let boxes = m.into_iter().filter_map(|(line, r)| {
                    let l = text.lines.get(line)?;
                    let [u0, top, u1, bottom] = l.span(r)?.map(|v| f64::from(v) * k);
                    Some([f64::from(l.angle()), u0, top, u1, bottom])
                });
                json::numbers(&mut out, boxes.flatten());
                out.push(']');
            }
            page += 1;
        }
        out.push_str("],\"sigue\":");
        match page < self.pages.len() {
            true => out.push_str(&page.to_string()),
            false => out.push_str("null"),
        }
        out.push('}');
        Answer::Ready(Arc::new(out))
    }

    /// All the text of the document, for a while at most.
    pub fn all_text(&self, mut gone: impl FnMut() -> bool) -> Answer<String> {
        let mut out = String::new();
        for page in 0..self.pages.len() {
            for next in page + 1..(page + 4).min(self.pages.len()) {
                self.texts.ahead(&(next as u32));
            }
            match self.text(page, Rush::Soon, &mut gone) {
                Answer::Ready(t) => out.push_str(&t.plain()),
                Answer::Failed(_) => {}
                Answer::Gone => return Answer::Gone,
            }
            out.push('\n');
            if out.len() > TEXT_ROOM {
                break;
            }
        }
        Answer::Ready(Arc::new(out))
    }
}

fn whole(w: usize, h: usize) -> bool {
    w.saturating_mul(h) <= WHOLE && w.max(h) <= h1_render::page::MAX_SIDE as usize
}

/// Starts a thread with plenty of stack, or with less where there is no address space for it.
fn spawn(f: impl Fn() + Send + Sync + 'static) {
    let f = Arc::new(f);
    for size in [STACK, 64 << 20] {
        let f = f.clone();
        if thread::Builder::new().stack_size(size).spawn(move || f()).is_ok() {
            return;
        }
    }
}
