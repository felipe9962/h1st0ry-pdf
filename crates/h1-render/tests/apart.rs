//! A large page is painted in blocks of memory apart and handed over in pieces. Put one after
//! another, the pieces are the page as it comes in one piece, to the last byte.

use h1_core::doc::Document;
use h1_core::sys::pool;
use h1_render::{Fine, Pixels, Renderer};

/// A page of 100 by 100 points: paint of several kinds in its lower half, and nothing above.
fn document() -> Document {
    let content = "0.2 0.4 0.8 rg 10 10 30 30 re f
1 0 0 RG 2 w 5 45 m 95 12 l S
0 0.6 0.2 rg 50 20 m 90 20 90 48 70 48 c f
0.5 g 3 3 94 3 re f
q 0.9 0.8 0.1 rg 60 5 m 80 30 l 40 30 l h f Q";
    let pdf = format!(
        "%PDF-1.7
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents 4 0 R/Resources<<>>>>endobj
4 0 obj<</Length {}>>stream
{content}
endstream endobj
trailer<</Root 1 0 R>>
%%EOF",
        content.len(),
    );
    Document::from_bytes(pdf.into_bytes()).unwrap()
}

/// The page at `side` pixels both ways: in one piece, and as it comes in pieces.
fn both(side: u32, fine: Fine) -> (Vec<u8>, Pixels) {
    let mut renderer = Renderer::new(document());
    renderer.fine = fine;
    let whole = renderer.render(0, side, None).unwrap();
    let pieces = renderer.render_in_pieces(0, side, None).unwrap();
    assert_eq!((whole.width, whole.height), (side as usize, side as usize));
    assert_eq!((pieces.width, pieces.height, pieces.partial, pieces.fine), (whole.width, whole.height, whole.partial, whole.fine));
    assert_eq!(whole.rgb.len(), side as usize * side as usize * 3);
    (whole.rgb, pieces.rgb)
}

#[test]
fn a_large_page_in_pieces_is_the_page() {
    for (side, fine) in [(2000, Fine::Never), (1300, Fine::Always), (1201, Fine::Auto)] {
        let (whole, pieces) = both(side, fine);
        assert_eq!(pieces.len(), whole.len());
        // With more than one thread it is apart, and no piece is more than a few rows.
        if pool().threads() >= 2 {
            assert!(matches!(pieces, Pixels::Apart(_)), "side {side}");
            let n = pieces.pieces().count();
            assert!(n >= side as usize / 64, "side {side}: {n} pieces");
            assert!(pieces.pieces().all(|p| !p.is_empty() && p.len() % (side as usize * 3) == 0), "side {side}");
        }
        let mut joined = Vec::new();
        pieces.pieces().for_each(|p| joined.extend_from_slice(p));
        assert!(joined == whole, "side {side}: the pieces are not the page");
        let mut written = Vec::new();
        pieces.write_to(&mut written).unwrap();
        assert!(written == whole, "side {side}: what is written is not the page");
        // Paint below, paper above.
        let row = side as usize * 3;
        assert!(whole[..row * (side as usize / 4)].iter().all(|&v| v == 255), "side {side}");
        assert!(whole[row * (side as usize / 2)..].iter().any(|&v| v != 255), "side {side}");
        assert!(pieces.into_vec() == whole, "side {side}");
    }
}

#[test]
fn a_small_page_stays_in_one_piece() {
    for side in [1, 37, 300, 1000] {
        let (whole, pieces) = both(side, Fine::Never);
        assert!(matches!(pieces, Pixels::Whole(_)), "side {side}");
        assert_eq!(pieces.pieces().count(), 1);
        assert!(pieces.into_vec() == whole, "side {side}");
    }
}

/// One page after another, and the same page again: what a thread has left of a block of one
/// page is never where it paints the next.
#[test]
fn pages_laid_one_after_another_do_not_mix() {
    let mut renderer = Renderer::new(document());
    renderer.fine = Fine::Never;
    let whole = renderer.render(0, 1500, None).unwrap().rgb;
    let first = renderer.render_in_pieces(0, 1500, None).unwrap().rgb;
    let second = renderer.render_in_pieces(0, 1500, None).unwrap().rgb;
    let third = renderer.render_in_pieces(0, 1400, None).unwrap().rgb;
    // The first is still whole after the others were painted, and is dropped before they are read.
    assert!(first.into_vec() == whole);
    assert!(second.into_vec() == whole);
    assert_eq!(third.len(), 1400 * 1400 * 3);
    let again = renderer.render(0, 1400, None).unwrap().rgb;
    assert!(third.into_vec() == again);
}
