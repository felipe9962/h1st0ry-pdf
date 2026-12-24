//! Streams compressed with Brotli (`/BrotliDecode`), with and without a dictionary.

use h1_core::doc::Document;
use h1_core::object::{ObjRef, Object};

const TEXT: &[u8] = b"the quick brown fox jumps over the lazy dog, twice over the lazy dog";
/// `TEXT` as `brotli -q 11` writes it.
const ALONE: &str = "a1180200ef4cb07142bdbbe13599191b9d0639c3d3936f68610d5236971736e0c02181fc05b761038e3ce971b91f21eca028c51dedd4074f549f00";
/// The same when the dictionary holds all but its last words (`brotli -q 11 -D`).
const AFTER: &str = "a11802c02f0150c11c532818310a";
const DICTIONARY: &str = "the quick brown fox jumps over the lazy dog, twice over";

fn document() -> Document {
    // In hexadecimal on the outside: the file stays text.
    let pdf = format!(
        "%PDF-2.0
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[]/Count 0>>endobj
3 0 obj<</Length {}/Filter[/ASCIIHexDecode/BrotliDecode]>>stream
{ALONE}
endstream endobj
4 0 obj<</Length {}/Filter[/AHx/Br]/DecodeParms[null<</D 5 0 R>>]>>stream
{AFTER}
endstream endobj
5 0 obj<</Length {}>>stream
{DICTIONARY}
endstream endobj
6 0 obj<</Length {}/Filter[/ASCIIHexDecode/BrotliDecode]/DecodeParms[null<</D 6 0 R>>]>>stream
{AFTER}
endstream endobj
7 0 obj<</Length {}/Filter[/ASCIIHexDecode/BrotliDecode]>>stream
{}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        ALONE.len(),
        AFTER.len(),
        DICTIONARY.len(),
        AFTER.len(),
        ALONE.len() - 20,
        &ALONE[..ALONE.len() - 20],
    );
    Document::from_bytes(pdf.into_bytes()).unwrap()
}

fn bytes(doc: &Document, num: u32) -> (Vec<u8>, bool) {
    let Object::Stream(s) = doc.resolve(&Object::Ref(ObjRef { num, generation: 0 })) else { panic!("{num} is not a stream") };
    let d = doc.decode_stream(&s);
    (d.data.into_owned(), d.ok)
}

#[test]
fn decodes_brotli() {
    let doc = document();
    assert_eq!(bytes(&doc, 3), (TEXT.to_vec(), true));
    assert_eq!(bytes(&doc, 4), (TEXT.to_vec(), true));
}

#[test]
fn damaged_brotli_gives_what_there_is() {
    let doc = document();
    // A dictionary that is the stream itself: no dictionary at all, and the copies from it fail.
    let (got, ok) = bytes(&doc, 6);
    assert!(!ok && got.len() < TEXT.len());
    // Cut short: the beginning, and the news that something is missing.
    let (got, ok) = bytes(&doc, 7);
    assert!(!ok && !got.is_empty() && TEXT.starts_with(&got), "{got:?}");
}
