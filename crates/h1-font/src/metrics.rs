//! Widths of simple fonts and the horizontal and vertical metrics of CID fonts.

use crate::rangemap::RangeMap;
use h1_core::doc::Document;
use h1_core::object::{Dict, Object};

const MAX_CID: i64 = 0xffff;
/// Elements read from the inner arrays of /W and /W2 altogether. Inner arrays can be shared by
/// reference, so the size of the file does not bound their number.
const MAX_ELEMENTS: usize = 4 << 20;

/// A metric in thousandths of an em as an `f32` in ems; damaged numbers become 0.
fn em(v: f64) -> f32 {
    if v.is_finite() { (v / 1000.0).clamp(-1e5, 1e5) as f32 } else { 0.0 }
}

/// Raw /Widths of a simple font per character code; `None` where the array says nothing.
pub struct Widths {
    /// False when the font has no /Widths array at all.
    pub present: bool,
    pub values: Vec<Option<f64>>,
}

pub fn simple(doc: &Document, font: &Dict) -> Widths {
    let list = doc.resolve_key(font, b"Widths");
    let mut values = vec![None; 256];
    let Some(list) = list.as_array() else { return Widths { present: false, values } };
    let first = doc.key_int(font, b"FirstChar").unwrap_or(0);
    for (code, slot) in (0i64..).zip(values.iter_mut()) {
        let i = code.checked_sub(first).and_then(|i| usize::try_from(i).ok());
        *slot = i.and_then(|i| list.get(i)).and_then(|o| doc.resolve(o).as_num()).filter(|w| w.is_finite());
    }
    Widths { present: values.iter().any(Option::is_some), values }
}

/// /DW and /W.
#[derive(Debug)]
pub struct CidWidths {
    default: f32,
    map: RangeMap<f32>,
}

impl CidWidths {
    pub fn load(doc: &Document, cid_font: &Dict) -> CidWidths {
        let mut ranges = Vec::new();
        walk::<1>(doc, &doc.resolve_key(cid_font, b"W"), &mut |lo, hi, [w]| ranges.push((lo, hi, em(w))));
        CidWidths { default: em(doc.key_num(cid_font, b"DW").unwrap_or(1000.0)), map: RangeMap::build(&ranges) }
    }

    /// Width in ems and whether /W gives it explicitly.
    pub fn get(&self, cid: u32) -> (f32, bool) {
        self.map.get(cid).map_or((self.default, false), |(_, w)| (w, true))
    }
}

/// /DW2 and /W2.
#[derive(Debug)]
pub struct VerticalMetrics {
    origin_y: f32,
    advance: f32,
    map: RangeMap<[f32; 3]>,
}

impl VerticalMetrics {
    pub fn load(doc: &Document, cid_font: &Dict) -> VerticalMetrics {
        let mut ranges = Vec::new();
        walk::<3>(doc, &doc.resolve_key(cid_font, b"W2"), &mut |lo, hi, v| ranges.push((lo, hi, v.map(em))));
        let dw2 = doc.key_nums(cid_font, b"DW2").unwrap_or_default();
        let at = |i: usize, default: f64| em(dw2.get(i).copied().unwrap_or(default));
        VerticalMetrics { origin_y: at(0, 880.0), advance: at(1, -1000.0), map: RangeMap::build(&ranges) }
    }

    /// Vertical advance and position vector, in ems, of a CID with horizontal width `w0`.
    pub fn get(&self, cid: u32, w0: f32) -> (f32, [f32; 2]) {
        match self.map.get(cid) {
            Some((_, [w1, vx, vy])) => (w1, [vx, vy]),
            None => (self.advance, [w0 / 2.0, self.origin_y]),
        }
    }
}

/// Reads the two forms `c [v ...]` and `first last v ...` with `N` numbers per CID.
fn walk<const N: usize>(doc: &Document, list: &Object, out: &mut dyn FnMut(u32, u32, [f64; N])) {
    let Some(list) = list.as_array() else { return };
    let mut budget = MAX_ELEMENTS;
    let mut i = 0usize;
    let item = |i: usize| list.get(i).map(|o| doc.resolve(o));
    while i < list.len() {
        let Some(first) = item(i).and_then(|o| o.as_int()) else {
            i += 1;
            continue;
        };
        match item(i + 1) {
            Some(Object::Array(inner)) => {
                i += 2;
                let mut cid = first;
                for group in inner.chunks_exact(N) {
                    if cid > MAX_CID || budget < N {
                        break;
                    }
                    budget -= N;
                    let v: [f64; N] = std::array::from_fn(|k| {
                        group.get(k).and_then(|o| doc.resolve(o).as_num()).unwrap_or(0.0)
                    });
                    if let Ok(c) = u32::try_from(cid) {
                        out(c, c, v);
                    }
                    cid = cid.saturating_add(1);
                }
            }
            Some(last) => {
                let Some(last) = last.as_int() else {
                    i += 1;
                    continue;
                };
                let v: [Option<f64>; N] = std::array::from_fn(|k| item(i + 2 + k).and_then(|o| o.as_num()));
                i += 2 + N;
                if v.iter().all(Option::is_some) && last >= 0 && first <= MAX_CID && first <= last {
                    let clamp = |c: i64| c.clamp(0, MAX_CID) as u32;
                    out(clamp(first), clamp(last), v.map(|x| x.unwrap_or(0.0)));
                }
            }
            None => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use h1_core::lexer::parse_object;

    fn dict(text: &str) -> Object {
        parse_object(text.as_bytes()).unwrap()
    }

    fn cid(text: &str) -> (CidWidths, VerticalMetrics) {
        let doc = crate::testing::doc("");
        let o = dict(text);
        let d = o.as_dict().unwrap();
        (CidWidths::load(&doc, d), VerticalMetrics::load(&doc, d))
    }

    #[test]
    fn both_forms_of_w() {
        let (w, _) = cid("<</DW 750/W[1[100 200 300]10 20 400 15 15 450 65534[1 2 3 4]]>>");
        assert_eq!(w.get(0), (0.75, false));
        assert_eq!(w.get(1), (0.1, true));
        assert_eq!(w.get(3), (0.3, true));
        assert_eq!(w.get(4), (0.75, false));
        assert_eq!(w.get(20), (0.4, true));
        assert_eq!(w.get(15), (0.45, true));
        assert_eq!(w.get(65535), (0.002, true));
        assert_eq!(cid("<<>>").0.get(7), (1.0, false));
    }

    #[test]
    fn vertical() {
        let (_, v) = cid("<<>>");
        assert_eq!(v.get(5, 0.6), (-1.0, [0.3, 0.88]));
        let (_, v) = cid("<</DW2[900 -500]/W2[7[-250 300 800 -300 400 700]20 30 -900 500 600]>>");
        assert_eq!(v.get(5, 1.0), (-0.5, [0.5, 0.9]));
        assert_eq!(v.get(7, 1.0), (-0.25, [0.3, 0.8]));
        assert_eq!(v.get(8, 1.0), (-0.3, [0.4, 0.7]));
        assert_eq!(v.get(25, 1.0), (-0.9, [0.5, 0.6]));
    }

    #[test]
    fn damaged_w() {
        let (w, _) = cid("<</DW(x)/W[/A 3[10]null 5 6 20 -4[1 2 3 4 5 6]9 8 77 -9 -8 1 1 99999999999 30 7[/x 5]12]>>");
        assert_eq!(w.get(3), (0.03, true));
        assert_eq!(w.get(0), (0.005, true));
        assert_eq!(w.get(65535), (0.03, true));
        assert_eq!(w.get(7), (0.0, true));
        assert_eq!(w.get(8), (0.005, true));
        for text in ["<</W[1]>>", "<</W[1 2]>>", "<</W[]>>", "<</W 1>>", "<</W[[1][2]]>>"] {
            assert_eq!(cid(text).0.get(1), (1.0, false), "{text}");
        }
    }

    #[test]
    fn simple_widths() {
        let doc = crate::testing::doc("");
        let load = |t: &str| simple(&doc, dict(t).as_dict().unwrap());
        let w = load("<</FirstChar 65/LastChar 90/Widths[500 null 600]>>");
        assert!(w.present);
        assert_eq!((w.values[64], w.values[65], w.values[66], w.values[67], w.values[68]), (None, Some(500.0), None, Some(600.0), None));
        let w = load("<</FirstChar -9007199254740991/Widths[1 2]>>");
        assert!(!w.present);
        let w = load("<</FirstChar 9007199254740991/LastChar -7/Widths[1 2]>>");
        assert!(!w.present && w.values.iter().all(Option::is_none));
        let w = load("<</FirstChar -2/Widths[1 2 3]>>");
        assert_eq!((w.values[0], w.values[1]), (Some(3.0), None));
        assert!(!load("<<>>").present);
    }
}
