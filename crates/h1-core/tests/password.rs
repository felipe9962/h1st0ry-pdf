//! Opening encrypted documents with and without the password.

use h1_core::doc::Document;
use h1_core::meta::DocumentInfo;

/// RC4 with 40 bits; the user password is `hola` and the owner's `jefe`. The keys were computed with
/// an implementation of the algorithms of ISO 32000-1, 7.6 independent of this one.
const ENCRYPTED: &str = "%PDF-1.4
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Contents 4 0 R>>endobj
4 0 obj<</Length 66/Filter/ASCIIHexDecode/Plain true>>stream
ecefbabe8719207f864e192eb0e0566abb8216d0f9089bef60444ece7133f2621a
endstream endobj
5 0 obj<</Title<7bff6e47087297>>>endobj
6 0 obj<</Filter/Standard/V 1/R 2/P -4
/O<edf67c8adb8e6558aa1a30e2429065d139696f82c33feff3695d21ffaf63970b>
/U<6a657848fdba532c7a8ef5a1739ad38e6bd103f6118426a50a04df7d649bc6c0>>>endobj
trailer<</Root 1 0 R/Info 5 0 R/Encrypt 6 0 R/ID[<30313233343536373839616263646566><30>]>>
%%EOF";

#[test]
fn needs_the_password() {
    let open = |p: &[u8]| Document::from_bytes_with_password(ENCRYPTED.as_bytes().to_vec(), p);
    for wrong in [&b""[..], b"Hola", b"otra"] {
        let e = open(wrong).err().expect("a wrong password does not open it");
        assert!(Document::is_password_error(&e), "{e}");
    }
    let e = Document::from_bytes(ENCRYPTED.as_bytes().to_vec()).err().unwrap();
    assert!(Document::is_password_error(&e));
    for right in [&b"hola"[..], b"jefe"] {
        let doc = open(right).unwrap();
        assert!(doc.is_encrypted());
        assert_eq!(doc.page_count(), 1);
        let info = DocumentInfo::read(&doc);
        assert_eq!(info.title.as_deref(), Some("Secreto"));
        assert_eq!(info.encryption_desc.as_deref(), Some("RC4-40 (V1 R2)"));
    }
}

#[test]
fn other_errors_are_not_about_the_password() {
    let e = Document::from_bytes(b"not a document at all".to_vec()).err().unwrap();
    assert!(!Document::is_password_error(&e));
    let handler = ENCRYPTED.replace("/Filter/Standard", "/Filter/Vendedor");
    let e = Document::from_bytes_with_password(handler.into_bytes(), b"hola").err().unwrap();
    assert!(!Document::is_password_error(&e));
}
