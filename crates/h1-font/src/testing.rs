//! Builders of small documents for the unit tests.

use h1_core::doc::Document;
use h1_core::object::{Dict, ObjRef};
use std::sync::Arc;

/// A PDF with a catalog and an empty page tree plus the given objects, `N 0 obj ... endobj` text
/// starting at object 3. The missing cross-reference table makes the reader scan for objects.
pub fn doc_bytes(objects: &[u8]) -> Document {
    let mut v = b"%PDF-1.7\n1 0 obj\n<</Type/Catalog/Pages 2 0 R>>\nendobj\n2 0 obj\n<</Type/Pages/Kids[]/Count 0>>\nendobj\n".to_vec();
    v.extend_from_slice(objects);
    v.extend_from_slice(b"\ntrailer\n<</Root 1 0 R/Size 1000>>\n%%EOF\n");
    Document::from_bytes(v).unwrap()
}

pub fn doc(objects: &str) -> Document {
    doc_bytes(objects.as_bytes())
}

/// One stream object.
pub fn stream(num: u32, dict: &str, data: &[u8]) -> Vec<u8> {
    let mut v = format!("{num} 0 obj\n<<{dict}/Length {}>>\nstream\n", data.len()).into_bytes();
    v.extend_from_slice(data);
    v.extend_from_slice(b"\nendstream\nendobj\n");
    v
}

pub fn dict(doc: &Document, num: u32) -> Arc<Dict> {
    match doc.get(ObjRef { num, generation: 0 }) {
        h1_core::object::Object::Dict(d) => d,
        o => panic!("object {num} is {o:?}"),
    }
}
