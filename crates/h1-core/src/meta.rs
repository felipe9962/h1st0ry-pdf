//! Document-level metadata, outline (bookmarks), link annotations and page labels
//! (ISO 32000-1 §§7.9.2.2, 12.3, 12.4.2, 12.5.6.5, 14.3.3).

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::doc::{Document, PageInfo};
use crate::geom::Rect;
use crate::object::{Dict, ObjRef, Object};

/// Upper bounds against hostile cyclic or gigantic document trees.
const MAX_OUTLINE_ITEMS: usize = 50_000;
const MAX_OUTLINE_DEPTH: usize = 64;
const MAX_ANNOTS: usize = 10_000;
const MAX_TREE_NODES: usize = 100_000;
const MAX_TREE_DEPTH: usize = 64;
const MAX_NAMED_DESTS: usize = 500_000;
/// Destinations wrapped in destinations.
const MAX_DEST_DEPTH: usize = 8;
/// Characters kept of a bookmark title and of a page label prefix.
const MAX_TITLE: usize = 1000;
const MAX_LABEL_PREFIX: usize = 64;
/// Reading a page tree made to be slow stops here; the pages after that point have no links to them.
const MAX_MAP_TIME: Duration = Duration::from_secs(10);

/// Decodes a PDF text string (UTF-16BE/LE with BOM, UTF-8 with BOM, or PDFDocEncoding).
pub fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&bytes[2..], true);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&bytes[2..], false);
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let u = pdf_doc_encoding(b);
        if u != 0 {
            if let Some(c) = char::from_u32(u as u32) {
                out.push(c);
            }
        }
    }
    out
}

fn decode_utf16(bytes: &[u8], big_endian: bool) -> String {
    let units = bytes.chunks_exact(2).map(|c| {
        if big_endian {
            u16::from_be_bytes([c[0], c[1]])
        } else {
            u16::from_le_bytes([c[0], c[1]])
        }
    });
    // An escape character opens and closes a language code, which is not part of the text.
    let mut in_escape = false;
    char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .filter(|&c| {
            if c == '\u{1B}' {
                in_escape = !in_escape;
                return false;
            }
            !in_escape && c != '\0'
        })
        .collect()
}

/// Turns a PDF date (`D:YYYYMMDDHHmmSSOHH'mm'`) into `YYYY-MM-DD HH:mm:SS +HH:mm`, as far as the parts
/// are there. Anything else comes back as it is.
pub fn format_pdf_date(s: &str) -> String {
    let body = s.strip_prefix("D:").unwrap_or(s).as_bytes();
    let digits = body.iter().take(14).take_while(|b| b.is_ascii_digit()).count();
    let part = |a: usize, b: usize| body.get(a..b).filter(|_| b <= digits).and_then(|p| std::str::from_utf8(p).ok());
    let Some(year) = part(0, 4) else { return s.to_string() };
    let mut out = year.to_string();
    let (Some(month), rest) = (part(4, 6), body.get(digits..).unwrap_or(&[])) else { return out };
    out.push('-');
    out.push_str(month);
    let Some(day) = part(6, 8) else { return out };
    out.push('-');
    out.push_str(day);
    let Some(hour) = part(8, 10) else { return out };
    out.push(' ');
    out.push_str(hour);
    out.push(':');
    out.push_str(part(10, 12).unwrap_or("00"));
    if let Some(sec) = part(12, 14) {
        out.push(':');
        out.push_str(sec);
    }
    match rest {
        [b'Z', ..] => out.push_str(" UTC"),
        [sign @ (b'+' | b'-'), a, b, tail @ ..] if a.is_ascii_digit() && b.is_ascii_digit() => {
            let minutes = tail.strip_prefix(b"'").unwrap_or(tail);
            out.push(' ');
            out.push(char::from(*sign));
            out.push(char::from(*a));
            out.push(char::from(*b));
            out.push(':');
            match minutes {
                [m, n, ..] if m.is_ascii_digit() && n.is_ascii_digit() => {
                    out.push(char::from(*m));
                    out.push(char::from(*n));
                }
                _ => out.push_str("00"),
            }
        }
        _ => {}
    }
    out
}

/// At most `max` characters of a string.
fn clipped(s: String, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s.get(..i).unwrap_or_default().to_string(),
        None => s,
    }
}

fn pdf_doc_encoding(b: u8) -> u16 {
    match b {
        0x09 | 0x0A | 0x0D | 0x20..=0x7E => b as u16,
        0x18 => 0x02D8,
        0x19 => 0x02C7,
        0x1A => 0x02C6,
        0x1B => 0x02D9,
        0x1C => 0x02DD,
        0x1D => 0x02DB,
        0x1E => 0x02DA,
        0x1F => 0x02DC,
        0x80 => 0x2022,
        0x81 => 0x2020,
        0x82 => 0x2021,
        0x83 => 0x2026,
        0x84 => 0x2014,
        0x85 => 0x2013,
        0x86 => 0x0192,
        0x87 => 0x2044,
        0x88 => 0x2039,
        0x89 => 0x203A,
        0x8A => 0x2212,
        0x8B => 0x2030,
        0x8C => 0x201E,
        0x8D => 0x201C,
        0x8E => 0x201D,
        0x8F => 0x2018,
        0x90 => 0x2019,
        0x91 => 0x201A,
        0x92 => 0x2122,
        0x93 => 0xFB01,
        0x94 => 0xFB02,
        0x95 => 0x0141,
        0x96 => 0x0152,
        0x97 => 0x0160,
        0x98 => 0x0178,
        0x99 => 0x017D,
        0x9A => 0x0131,
        0x9B => 0x0142,
        0x9C => 0x0153,
        0x9D => 0x0161,
        0x9E => 0x017E,
        0x9F => 0,
        0xA0 => 0x20AC,
        0xA1..=0xFF => b as u16,
        _ => 0,
    }
}

/// Summary metadata of an opened PDF document.
#[derive(Clone, Debug)]
pub struct DocumentInfo {
    pub pdf_version: String,
    pub page_count: usize,
    pub encrypted: bool,
    pub encryption_desc: Option<String>,
    pub has_outline: bool,
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub keywords: Option<String>,
    pub creator: Option<String>,
    pub producer: Option<String>,
    pub creation_date: Option<String>,
    pub mod_date: Option<String>,
}

impl DocumentInfo {
    pub fn read(doc: &Document) -> DocumentInfo {
        let pdf_version = read_pdf_version(doc);
        let encrypted = doc.is_encrypted() || doc.trailer().contains(b"Encrypt");
        let encryption_desc = read_encryption_desc(doc);
        let has_outline = has_outline(doc);
        let info = doc.key_dict(doc.trailer(), b"Info");
        let field = |k: &[u8]| -> Option<String> {
            let d = info.as_deref()?;
            let s = doc.resolve_key(d, k);
            let bytes = s.as_str()?;
            let decoded = decode_pdf_text_string(bytes);
            let trimmed = decoded.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        DocumentInfo {
            pdf_version,
            page_count: doc.page_count(),
            encrypted,
            encryption_desc,
            has_outline,
            title: field(b"Title"),
            author: field(b"Author"),
            subject: field(b"Subject"),
            keywords: field(b"Keywords"),
            creator: field(b"Creator"),
            producer: field(b"Producer"),
            creation_date: field(b"CreationDate"),
            mod_date: field(b"ModDate"),
        }
    }
}

fn parse_ver_pair(b: &[u8]) -> Option<(u8, u8)> {
    if b.len() >= 3 && b[0].is_ascii_digit() && b[1] == b'.' && b[2].is_ascii_digit() {
        Some((b[0] - b'0', b[2] - b'0'))
    } else {
        None
    }
}

fn read_pdf_version(doc: &Document) -> String {
    let slice = doc.file().get(doc.header_offset()..).unwrap_or(&[]);
    let header = slice
        .strip_prefix(b"%PDF-")
        .and_then(|rest| parse_ver_pair(rest));
    let catalog = doc
        .resolve_key(doc.catalog(), b"Version")
        .as_name()
        .and_then(parse_ver_pair);
    let chosen = match (header, catalog) {
        (Some(h), Some(c)) if c > h => c,
        (Some(h), _) => h,
        (None, Some(c)) => c,
        (None, None) => return "desconocida".to_string(),
    };
    format!("{}.{}", chosen.0, chosen.1)
}

fn read_encryption_desc(doc: &Document) -> Option<String> {
    let enc = doc.key_dict(doc.trailer(), b"Encrypt")?;
    let v = doc.key_int(&enc, b"V").unwrap_or(0);
    let r = doc.key_int(&enc, b"R").unwrap_or(2);
    let mut bits = doc.key_int(&enc, b"Length").unwrap_or(40);
    let algo = match v {
        1 => "RC4-40",
        2 => "RC4",
        4 => {
            if bits == 40 {
                bits = 128;
            }
            let stmf = doc.resolve_key(&enc, b"StmF");
            let cfm = stmf
                .as_name()
                .and_then(|n| doc.key_dict(&enc, b"CF").map(|cf| doc.resolve_key(&cf, n)))
                .and_then(|f| f.as_dict().map(|d| doc.resolve_key(d, b"CFM")));
            match cfm.as_ref().and_then(|o| o.as_name()) {
                Some(b"AESV2") => "AES-128",
                Some(b"AESV3") => "AES-256",
                Some(b"V2") => "RC4-128",
                Some(b"None") => "sin cifrar",
                _ => "V4",
            }
        }
        5 => {
            bits = 256;
            "AES-256"
        }
        _ => "estándar",
    };
    if v == 2 {
        Some(format!("{algo}-{bits} (V{v} R{r})"))
    } else {
        Some(format!("{algo} (V{v} R{r})"))
    }
}

/// Gives every page in order to `f`, or `None` for those that cannot be read, for a limited time.
/// Returns how many it got to.
pub fn for_each_page(doc: &Document, limit: Duration, mut f: impl FnMut(usize, Option<PageInfo>)) -> usize {
    let start = Instant::now();
    let mut next = 0;
    let mut late = false;
    doc.each_page(|page| {
        f(next, page.ok());
        next += 1;
        late = start.elapsed() > limit;
        !late
    });
    while !late && next < doc.page_count() {
        f(next, doc.page(next).ok());
        next += 1;
        late = start.elapsed() > limit;
    }
    next
}

/// What it takes to follow a destination: which page each page object is, and the named destinations.
#[derive(Debug, Default)]
pub struct PageObjMap {
    by_num: HashMap<u32, usize>,
    page_count: usize,
    /// Read when the first named destination is asked for. One pass over the name tree serves every
    /// lookup, so a big tree and many links do not multiply.
    named: OnceLock<HashMap<Vec<u8>, Object>>,
}

impl PageObjMap {
    /// Asks the document for every page, so that the numbering is the one of [`Document::page`] by
    /// construction, damaged trees included.
    pub fn build(doc: &Document) -> PageObjMap {
        let page_count = doc.page_count();
        let mut by_num = HashMap::with_capacity(page_count.min(1 << 16));
        for_each_page(doc, MAX_MAP_TIME, |i, page| {
            if let Some(p) = page {
                by_num.entry(p.id.num).or_insert(i);
            }
        });
        PageObjMap { by_num, page_count, named: OnceLock::new() }
    }

    pub fn page_index(&self, obj_num: u32) -> Option<usize> {
        self.by_num.get(&obj_num).copied()
    }

    pub fn page_count(&self) -> usize {
        self.page_count
    }

    fn named(&self, doc: &Document, key: &[u8]) -> Option<Object> {
        let all = self.named.get_or_init(|| {
            let mut out = HashMap::new();
            // PDF 1.1 kept them in a dictionary of the catalog, later versions in a name tree.
            if let Some(dests) = doc.key_dict(doc.catalog(), b"Dests") {
                for (k, v) in dests.iter().take(MAX_NAMED_DESTS) {
                    out.insert(k.as_bytes().to_vec(), v.clone());
                }
            }
            let tree = doc.key_dict(doc.catalog(), b"Names").and_then(|n| doc.key_dict(&n, b"Dests"));
            if let Some(tree) = tree {
                collect_names(doc, &tree, 0, &mut HashSet::new(), &mut out);
            }
            out
        });
        all.get(key).cloned()
    }
}

fn collect_names(
    doc: &Document,
    node: &Dict,
    depth: usize,
    visited: &mut HashSet<ObjRef>,
    out: &mut HashMap<Vec<u8>, Object>,
) {
    if depth >= MAX_TREE_DEPTH || visited.len() >= MAX_TREE_NODES {
        return;
    }
    if let Some(names) = doc.resolve_key(node, b"Names").as_array() {
        for pair in names.chunks_exact(2) {
            if out.len() >= MAX_NAMED_DESTS {
                return;
            }
            if let Some(k) = doc.resolve(&pair[0]).as_str() {
                out.entry(k.to_vec()).or_insert_with(|| pair[1].clone());
            }
        }
    }
    if let Some(kids) = doc.resolve_key(node, b"Kids").as_array() {
        for kid in kids.iter() {
            // A kid that is not a reference could only repeat by nesting, which `depth` bounds.
            if kid.as_ref().is_some_and(|r| !visited.insert(r)) || out.len() >= MAX_NAMED_DESTS {
                continue;
            }
            if let Some(kd) = doc.resolve(kid).as_dict() {
                collect_names(doc, kd, depth + 1, visited, out);
            }
        }
    }
}

/// Resolved internal document destination.
#[derive(Clone, Debug, PartialEq)]
pub struct Destination {
    pub page: usize,
    /// Optional x coordinate in PDF user space.
    pub x: Option<f64>,
    /// Optional y coordinate in PDF user space.
    pub y: Option<f64>,
    /// Optional zoom factor (only when > 0).
    pub zoom: Option<f64>,
}

/// One node in the document outline (bookmarks).
#[derive(Clone, Debug)]
pub struct OutlineItem {
    pub title: String,
    pub dest: Option<Destination>,
    pub uri: Option<String>,
    pub open: bool,
    pub children: Vec<OutlineItem>,
}

/// True when the catalog has a non-empty `/Outlines` tree.
pub fn has_outline(doc: &Document) -> bool {
    let Some(outlines) = doc.key_dict(doc.catalog(), b"Outlines") else {
        return false;
    };
    !doc.resolve_key(&outlines, b"First").is_null()
}

/// Reads the document outline tree, guarded against cycles and huge structures.
pub fn outline(doc: &Document, pages: &PageObjMap) -> Vec<OutlineItem> {
    let Some(root) = doc.key_dict(doc.catalog(), b"Outlines") else {
        return Vec::new();
    };
    let Some(first) = root.get(b"First").cloned() else {
        return Vec::new();
    };
    let mut visited: HashSet<ObjRef> = HashSet::new();
    let mut remaining = MAX_OUTLINE_ITEMS;
    read_outline_siblings(doc, pages, first, 0, &mut visited, &mut remaining)
}

fn read_outline_siblings(
    doc: &Document,
    pages: &PageObjMap,
    mut cur: Object,
    depth: usize,
    visited: &mut HashSet<ObjRef>,
    remaining: &mut usize,
) -> Vec<OutlineItem> {
    let mut items = Vec::new();
    if depth >= MAX_OUTLINE_DEPTH {
        return items;
    }
    while *remaining > 0 {
        if let Some(r) = cur.as_ref() {
            if !visited.insert(r) {
                break;
            }
        }
        let resolved = doc.resolve(&cur);
        let Some(d) = resolved.as_dict() else { break };
        *remaining -= 1;

        let title = doc
            .resolve_key(d, b"Title")
            .as_str()
            .map(|t| clipped(decode_pdf_text_string(t), MAX_TITLE))
            .unwrap_or_default();
        let (dest, uri) = resolve_item_target(doc, d, pages);
        let open = doc.key_int(d, b"Count").map_or(true, |c| c >= 0);
        let children = match d.get(b"First").cloned() {
            Some(first) if !first.is_null() => {
                read_outline_siblings(doc, pages, first, depth + 1, visited, remaining)
            }
            _ => Vec::new(),
        };
        items.push(OutlineItem { title, dest, uri, open, children });

        match d.get(b"Next").cloned() {
            Some(next) if !next.is_null() => cur = next,
            _ => break,
        }
    }
    items
}

fn resolve_item_target(doc: &Document, d: &Dict, pages: &PageObjMap) -> (Option<Destination>, Option<String>) {
    if let Some(dest_obj) = d.get(b"Dest") {
        if let Some(dest) = resolve_destination(doc, dest_obj, pages) {
            return (Some(dest), None);
        }
    }
    if let Some(action) = doc.key_dict(d, b"A") {
        match resolve_action(doc, &action, pages) {
            Some(LinkTarget::GoTo(dest)) => return (Some(dest), None),
            Some(LinkTarget::Uri(uri)) => return (None, Some(uri)),
            _ => {}
        }
    }
    (None, None)
}

/// Target of a link annotation.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
    GoTo(Destination),
    Uri(String),
    Named(String),
}

/// A clickable link annotation on a page.
#[derive(Clone, Debug)]
pub struct LinkAnnotation {
    /// Rectangle in PDF user space.
    pub rect: Rect,
    pub target: LinkTarget,
}

/// Checks whether a URI uses a safe scheme (`http:`, `https:`, `mailto:`) without control chars.
pub fn is_safe_uri(uri: &str) -> bool {
    let s = uri.trim();
    if s.is_empty() || s.len() > 8192 || s.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return false;
    }
    let lower: String = s.chars().take(8).map(|c| c.to_ascii_lowercase()).collect();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

/// Reads link annotations (`/Subtype /Link`) on a page.
pub fn page_links(doc: &Document, page: &PageInfo, pages: &PageObjMap) -> Vec<LinkAnnotation> {
    let annots = doc.resolve_key(&page.dict, b"Annots");
    let Some(list) = annots.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in list.iter().take(MAX_ANNOTS) {
        let resolved = doc.resolve(raw);
        let Some(a) = resolved.as_dict() else { continue };
        if !doc.resolve_key(a, b"Subtype").is_name(b"Link") {
            continue;
        }
        // Hidden, or not to be shown on screen.
        let flags = doc.key_int(a, b"F").unwrap_or(0);
        if flags & (2 | 32) != 0 {
            continue;
        }
        let Some(r) = doc.key_nums(a, b"Rect").filter(|v| v.len() >= 4 && v[..4].iter().all(|x| x.is_finite())) else {
            continue;
        };
        let rect = Rect::from_corners(r[0], r[1], r[2], r[3]);
        if rect.is_empty() {
            continue;
        }
        let target = if let Some(action) = doc.key_dict(a, b"A") {
            resolve_action(doc, &action, pages)
        } else if let Some(dest) = a.get(b"Dest") {
            resolve_destination(doc, dest, pages).map(LinkTarget::GoTo)
        } else {
            None
        };
        if let Some(target) = target {
            out.push(LinkAnnotation { rect, target });
        }
    }
    out
}

fn resolve_action(doc: &Document, action: &Dict, pages: &PageObjMap) -> Option<LinkTarget> {
    let s = doc.resolve_key(action, b"S");
    match s.as_name()? {
        b"GoTo" => {
            let d = action.get(b"D")?;
            resolve_destination(doc, d, pages).map(LinkTarget::GoTo)
        }
        b"URI" => {
            let raw = doc.resolve_key(action, b"URI");
            let bytes = raw.as_str()?;
            let mut uri = String::from_utf8_lossy(bytes).trim().to_string();
            if uri.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("www.")) {
                uri.insert_str(0, "http://");
            }
            is_safe_uri(&uri).then_some(LinkTarget::Uri(uri))
        }
        b"Named" => {
            let n = doc.resolve_key(action, b"N");
            let name = String::from_utf8_lossy(n.as_name()?).into_owned();
            Some(LinkTarget::Named(name))
        }
        _ => None,
    }
}

/// Resolves an explicit or named destination object.
pub fn resolve_destination(doc: &Document, raw: &Object, pages: &PageObjMap) -> Option<Destination> {
    let mut obj = doc.resolve(raw);
    // A name leads to an array or to a dictionary that holds one; anything longer is a loop.
    for _ in 0..MAX_DEST_DEPTH {
        obj = match &obj {
            Object::Array(arr) => return parse_explicit_dest(doc, arr, pages),
            Object::Name(n) => doc.resolve(&pages.named(doc, n.as_bytes())?),
            Object::Str(s) => doc.resolve(&pages.named(doc, s)?),
            Object::Dict(d) => doc.resolve_key(d, b"D"),
            _ => return None,
        };
    }
    None
}

fn parse_explicit_dest(doc: &Document, arr: &[Object], pages: &PageObjMap) -> Option<Destination> {
    let first = arr.first()?;
    let page = match first {
        Object::Ref(r) => pages.page_index(r.num)?,
        Object::Int(n) if *n >= 0 && (*n as usize) < pages.page_count() => *n as usize,
        _ => return None,
    };
    let kind = arr.get(1).map(|o| doc.resolve(o));
    let num_at = |i: usize| -> Option<f64> {
        let o = doc.resolve(arr.get(i)?);
        o.as_num().filter(|v| v.is_finite())
    };
    let (x, y, zoom) = match kind.as_ref().and_then(|o| o.as_name()) {
        Some(b"XYZ") => (num_at(2), num_at(3), num_at(4).filter(|&z| z > 0.0)),
        Some(b"FitH" | b"FitBH") => (None, num_at(2), None),
        Some(b"FitV" | b"FitBV") => (num_at(2), None, None),
        Some(b"FitR") => (num_at(2), num_at(5), None),
        _ => (None, None, None),
    };
    Some(Destination { page, x, y, zoom })
}

/// Numbering style for a `/PageLabels` range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LabelStyle {
    None,
    Decimal,
    RomanUpper,
    RomanLower,
    AlphaUpper,
    AlphaLower,
}

#[derive(Clone, Debug)]
struct LabelRange {
    start_page: usize,
    style: LabelStyle,
    prefix: String,
    start_num: u32,
}

/// Document `/PageLabels` number tree (ISO 32000-1 §12.4.2).
#[derive(Clone, Debug, Default)]
pub struct PageLabels {
    ranges: Vec<LabelRange>,
}

impl PageLabels {
    pub fn read(doc: &Document) -> PageLabels {
        let Some(tree) = doc.key_dict(doc.catalog(), b"PageLabels") else {
            return PageLabels::default();
        };
        let mut entries: Vec<(usize, Object)> = Vec::new();
        let mut visited: HashSet<ObjRef> = HashSet::new();
        collect_num_tree(doc, &tree, 0, &mut visited, &mut entries);
        entries.sort_by_key(|(k, _)| *k);
        let mut ranges = Vec::with_capacity(entries.len());
        for (start_page, val) in entries {
            let resolved = doc.resolve(&val);
            let Some(d) = resolved.as_dict() else { continue };
            let style = match doc.resolve_key(d, b"S").as_name() {
                Some(b"D") => LabelStyle::Decimal,
                Some(b"R") => LabelStyle::RomanUpper,
                Some(b"r") => LabelStyle::RomanLower,
                Some(b"A") => LabelStyle::AlphaUpper,
                Some(b"a") => LabelStyle::AlphaLower,
                _ => LabelStyle::None,
            };
            let prefix = doc
                .resolve_key(d, b"P")
                .as_str()
                .map(|t| clipped(decode_pdf_text_string(t), MAX_LABEL_PREFIX))
                .unwrap_or_default();
            let start_num = doc.key_int(d, b"St").unwrap_or(1).clamp(1, i64::from(u32::MAX)) as u32;
            ranges.push(LabelRange { start_page, style, prefix, start_num });
        }
        PageLabels { ranges }
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Formats the label of zero-based `page_index`.
    pub fn label_for(&self, page_index: usize) -> String {
        let pos = self.ranges.partition_point(|r| r.start_page <= page_index);
        if pos == 0 {
            return (page_index + 1).to_string();
        }
        let r = &self.ranges[pos - 1];
        let offset = (page_index - r.start_page).min(u32::MAX as usize) as u32;
        let num = r.start_num.saturating_add(offset);
        let mut out = r.prefix.clone();
        match r.style {
            LabelStyle::None => {}
            LabelStyle::Decimal => out.push_str(&num.to_string()),
            LabelStyle::RomanUpper => out.push_str(&to_roman(num, true)),
            LabelStyle::RomanLower => out.push_str(&to_roman(num, false)),
            LabelStyle::AlphaUpper => out.push_str(&to_alpha(num, true)),
            LabelStyle::AlphaLower => out.push_str(&to_alpha(num, false)),
        }
        if out.is_empty() {
            (page_index + 1).to_string()
        } else {
            out
        }
    }
}

fn collect_num_tree(
    doc: &Document,
    node: &Dict,
    depth: usize,
    visited: &mut HashSet<ObjRef>,
    out: &mut Vec<(usize, Object)>,
) {
    if depth >= MAX_TREE_DEPTH || out.len() >= 16_384 || visited.len() >= MAX_TREE_NODES {
        return;
    }
    if let Some(nums) = doc.resolve_key(node, b"Nums").as_array() {
        for pair in nums.chunks_exact(2) {
            if out.len() >= 16_384 {
                break;
            }
            if let Some(k) = doc.resolve(&pair[0]).as_int() {
                if k >= 0 {
                    out.push((k as usize, pair[1].clone()));
                }
            }
        }
    }
    if let Some(kids) = doc.resolve_key(node, b"Kids").as_array() {
        for kid in kids.iter() {
            if let Some(r) = kid.as_ref() {
                if !visited.insert(r) {
                    continue;
                }
            }
            let resolved = doc.resolve(kid);
            if let Some(kd) = resolved.as_dict() {
                collect_num_tree(doc, kd, depth + 1, visited, out);
            }
        }
    }
}

fn to_roman(mut n: u32, upper: bool) -> String {
    if n == 0 || n >= 4000 {
        return n.to_string();
    }
    const VALS: &[(u32, &str)] = &[
        (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"),
        (100, "C"), (90, "XC"), (50, "L"), (40, "XL"),
        (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
    ];
    let mut s = String::new();
    for &(v, sym) in VALS {
        while n >= v {
            s.push_str(sym);
            n -= v;
        }
    }
    if upper { s } else { s.to_ascii_lowercase() }
}

fn to_alpha(n: u32, upper: bool) -> String {
    if n == 0 {
        return String::new();
    }
    // ISO 32000-1 Table 159: A..Z, AA..ZZ, AAA..ZZZ...
    let idx = (n - 1) % 26;
    let rep = (((n - 1) / 26) + 1).min(32) as usize;
    let base = if upper { b'A' } else { b'a' };
    let ch = (base + idx as u8) as char;
    std::iter::repeat_n(ch, rep).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_text_strings() {
        assert_eq!(decode_pdf_text_string(b"Hola \xA0 \x93"), "Hola \u{20AC} \u{FB01}");
        assert_eq!(decode_pdf_text_string(&[0xFE, 0xFF, 0x00, b'A', 0x00, 0xE1]), "A\u{00E1}");
        assert_eq!(decode_pdf_text_string(&[0xEF, 0xBB, 0xBF, b'O', b'K']), "OK");
        assert_eq!(decode_pdf_text_string(b"\xFE\xFF\0\x1B\0e\0s\0\x1B\0A"), "A");
    }

    #[test]
    fn dates() {
        assert_eq!(format_pdf_date("D:20230704081530+02'00'"), "2023-07-04 08:15:30 +02:00");
        assert_eq!(format_pdf_date("D:20230704081530Z"), "2023-07-04 08:15:30 UTC");
        assert_eq!(format_pdf_date("D:2023"), "2023");
        assert_eq!(format_pdf_date("202307"), "2023-07");
        assert_eq!(format_pdf_date("Tue Jul 4"), "Tue Jul 4");
        assert_eq!(format_pdf_date("D:20230704ñ"), "2023-07-04");
    }

    #[test]
    fn hostile_destinations_end() {
        let pdf = b"%PDF-1.7\n\
1 0 obj<</Type/Catalog/Pages 2 0 R/Outlines 5 0 R/Names<</Dests 10 0 R>>>>endobj\n\
2 0 obj<</Type/Pages/Kids[3 0 R 3 0 R 4 0 R]/Count 3>>endobj\n\
3 0 obj<</Type/Page/Parent 2 0 R>>endobj\n\
4 0 obj<</Type/Page/Parent 2 0 R>>endobj\n\
5 0 obj<</First 6 0 R>>endobj\n\
6 0 obj<</Title(a)/Next 7 0 R/First 6 0 R/Dest 9 0 R>>endobj\n\
7 0 obj<</Title(b)/Next 6 0 R/Dest(loop)>>endobj\n\
9 0 obj<</D 9 0 R>>endobj\n\
10 0 obj<</Kids[10 0 R 11 0 R]>>endobj\n\
11 0 obj<</Names[(end)<</D[4 0 R/Fit]>>(loop)(loop)]>>endobj\n\
trailer<</Root 1 0 R>>\n%%EOF";
        let doc = Document::from_bytes(pdf.to_vec()).unwrap();
        let map = PageObjMap::build(&doc);
        // The page listed twice counts twice, as it does for `Document::page`.
        assert_eq!((map.page_index(3), map.page_index(4)), (Some(0), Some(2)));
        assert_eq!(doc.page(2).unwrap().id.num, 4);
        let items = outline(&doc, &map);
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| i.dest.is_none()));
        let end = Object::Str(b"end"[..].into());
        assert_eq!(resolve_destination(&doc, &end, &map).unwrap().page, 2);
    }

    #[test]
    fn walking_all_pages_is_the_same_as_asking_for_each() {
        // Nested nodes with inherited boxes, an empty node, a page listed twice.
        let sound = "2 0 obj<</Type/Pages/Kids[3 0 R 4 0 R 9 0 R 5 0 R]/Count 5/MediaBox[0 0 100 200]>>endobj
3 0 obj<</Type/Page>>endobj
4 0 obj<</Type/Pages/Kids[6 0 R 7 0 R 6 0 R]/Count 3/Rotate 90/MediaBox[0 0 30 40]>>endobj
5 0 obj<</Type/Page/MediaBox[0 0 7 9]>>endobj
6 0 obj<</Type/Page>>endobj
7 0 obj<</Type/Page/Rotate 0>>endobj
9 0 obj<</Type/Pages/Kids[]/Count 0>>endobj";
        // Counts that lie, a loop, kids that are not there.
        let lying = sound.replace("/Count 3", "/Count 2");
        let looped = sound.replace("[6 0 R 7 0 R 6 0 R]", "[4 0 R]");
        let missing = sound.replace("5 0 obj", "15 0 obj");
        for (k, body) in [sound, &lying, &looped, &missing].into_iter().enumerate() {
            let pdf = format!("%PDF-1.7\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n{body}\ntrailer<</Root 1 0 R>>\n%%EOF");
            let doc = Document::from_bytes(pdf.into_bytes()).unwrap();
            let show = |p: Option<PageInfo>| p.map(|p| (p.index, p.id.num, p.rotate, p.media_box.width(), p.media_box.height()));
            let mut seen = Vec::new();
            assert_eq!(for_each_page(&doc, Duration::MAX, |i, p| seen.push((i, show(p)))), doc.page_count());
            let asked: Vec<_> = (0..doc.page_count()).map(|i| (i, show(doc.page(i).ok()))).collect();
            assert_eq!(seen, asked, "tree {k}");
            assert_eq!(doc.each_page(|_| true) == doc.page_count(), k == 0, "tree {k}");
        }
        let doc = Document::from_bytes(format!("%PDF-1.7\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n{sound}\ntrailer<</Root 1 0 R>>\n%%EOF").into_bytes()).unwrap();
        assert_eq!(doc.each_page(|p| p.unwrap().index < 2), 3);
    }

    #[test]
    fn roman_and_alpha_labels() {
        assert_eq!(to_roman(4, true), "IV");
        assert_eq!(to_roman(19, false), "xix");
        assert_eq!(to_alpha(1, true), "A");
        assert_eq!(to_alpha(26, true), "Z");
        assert_eq!(to_alpha(27, false), "aa");
    }

    #[test]
    fn safe_uris() {
        assert!(is_safe_uri("https://example.com/a?b=1"));
        assert!(is_safe_uri("HTTP://example.com"));
        assert!(is_safe_uri("mailto:hola@example.com"));
        assert!(!is_safe_uri("javascript:alert(1)"));
        assert!(!is_safe_uri("file:///etc/passwd"));
        assert!(!is_safe_uri("data:text/html,hi"));
        assert!(!is_safe_uri("https://a.com\nX-Header: bad"));
    }

    #[test]
    fn outline_links_and_labels() {
        let pdf = b"%PDF-1.7\n\
1 0 obj<</Type/Catalog/Pages 2 0 R/Outlines 5 0 R/PageLabels<</Nums[0<</S/r>> 1<</S/D/P(A-)/St 10>>]>>>>endobj\n\
2 0 obj<</Type/Pages/Kids[3 0 R 4 0 R]/Count 2>>endobj\n\
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Annots[8 0 R 9 0 R]>>endobj\n\
4 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]>>endobj\n\
5 0 obj<</Type/Outlines/First 6 0 R/Last 7 0 R/Count 2>>endobj\n\
6 0 obj<</Title(Portada)/Parent 5 0 R/Next 7 0 R/Dest[3 0 R/XYZ 0 792 0]>>endobj\n\
7 0 obj<</Title(Cap\\355tulo 1)/Parent 5 0 R/Prev 6 0 R/A<</S/GoTo/D[4 0 R/FitH 500]>>>>endobj\n\
8 0 obj<</Type/Annot/Subtype/Link/Rect[10 20 100 40]/A<</S/GoTo/D[4 0 R/Fit]>>>>endobj\n\
9 0 obj<</Type/Annot/Subtype/Link/Rect[10 50 100 70]/A<</S/URI/URI(https://example.org)>>>>endobj\n\
trailer<</Root 1 0 R>>\n%%EOF";
        let doc = Document::from_bytes(pdf.to_vec()).unwrap();
        let info = DocumentInfo::read(&doc);
        assert_eq!(info.pdf_version, "1.7");
        assert_eq!(info.page_count, 2);
        assert!(info.has_outline);
        let map = PageObjMap::build(&doc);
        let ol = outline(&doc, &map);
        assert_eq!(ol.len(), 2);
        assert_eq!(ol[0].title, "Portada");
        assert_eq!(ol[0].dest.as_ref().unwrap().page, 0);
        assert_eq!(ol[1].title, "Cap\u{00ED}tulo 1");
        assert_eq!(ol[1].dest.as_ref().unwrap().page, 1);
        assert_eq!(ol[1].dest.as_ref().unwrap().y, Some(500.0));
        let p0 = doc.page(0).unwrap();
        let links = page_links(&doc, &p0, &map);
        assert_eq!(links.len(), 2);
        assert!(matches!(links[0].target, LinkTarget::GoTo(ref d) if d.page == 1));
        assert!(matches!(links[1].target, LinkTarget::Uri(ref u) if u == "https://example.org"));
        let labels = PageLabels::read(&doc);
        assert_eq!(labels.label_for(0), "i");
        assert_eq!(labels.label_for(1), "A-10");
    }
}
