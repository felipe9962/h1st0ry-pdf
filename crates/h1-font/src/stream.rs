//! Stream decoding with an upper bound on the output.

use h1_core::doc::Document;
use h1_core::inflate;
use h1_core::object::Stream;

/// Decoded bytes of a stream, at most `max` of them. A lone Flate filter without predictor, which is
/// how practically every font and CMap is stored, never expands past the limit; other filter chains
/// are decoded whole and cut.
pub fn bytes(doc: &Document, s: &Stream, max: usize) -> Vec<u8> {
    let filters = doc.filter_chain(&s.dict);
    if let [(name, parms)] = filters.as_slice()
        && matches!(name.as_bytes(), b"FlateDecode" | b"Fl")
        && parms.as_ref().is_none_or(|p| doc.key_int(p, b"Predictor").unwrap_or(1) <= 1)
    {
        let (raw, _) = doc.stream_raw(s);
        return inflate::inflate(&raw, true, 0, max).0;
    }
    let mut v = doc.stream_bytes(s);
    v.truncate(max);
    v
}
