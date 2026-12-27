//! Glyphs found by name.

/// How many places are looked at for a name before the names are put in order instead.
const MOST_LOOKS: usize = 24;

/// A number made of the letters of a name, the same for the same name.
fn sum(name: &[u8]) -> usize {
    let mut h = 0x811c_9dc5u32;
    for b in name {
        h = (h ^ u32::from(*b)).wrapping_mul(0x0100_0193);
    }
    // Only the low bits are used, and the last letters alone would decide them.
    (h ^ (h >> 15)) as usize
}

/// Where the glyphs of a font are by name: of those of one name, the first.
#[derive(Debug)]
pub(crate) enum Named {
    /// Each glyph, plus one, in the place the sum of the letters of its name gives or in one of
    /// the few after it; zero where there is none. Made in one pass over the names, where
    /// putting a thousand of them in order compared them ten thousand times.
    Placed(Box<[u32]>),
    /// The glyphs in the order of their names, for a font written so that too many of its names
    /// crowd the same places: however a font is made, finding its glyphs by name takes little
    /// more than reading the names.
    Sorted(Box<[u32]>),
}

impl Named {
    /// `name` gives the name of each of `count` glyphs, or nothing for one that has none.
    pub(crate) fn new<'a>(count: u32, name: impl Fn(u32) -> Option<&'a [u8]>) -> Named {
        if let Some(placed) = Named::placed(count, &name) {
            return placed;
        }
        let mut glyphs: Vec<u32> = (0..count).filter(|g| name(*g).is_some()).collect();
        glyphs.sort_by(|a, b| name(*a).unwrap_or(&[]).cmp(name(*b).unwrap_or(&[])).then_with(|| a.cmp(b)));
        Named::Sorted(glyphs.into_boxed_slice())
    }

    fn placed<'a>(count: u32, name: &impl Fn(u32) -> Option<&'a [u8]>) -> Option<Named> {
        let size = usize::try_from(count).ok()?.checked_mul(2)?.checked_next_power_of_two()?.max(8);
        let mut places = vec![0u32; size].into_boxed_slice();
        'glyphs: for g in 0..count {
            let Some(own) = name(g) else { continue };
            let mut k = sum(own) & (size - 1);
            for _ in 0..MOST_LOOKS {
                let there = places.get_mut(k)?;
                if *there == 0 {
                    *there = g.checked_add(1)?;
                    continue 'glyphs;
                }
                if name(*there - 1) == Some(own) {
                    // An earlier glyph has the name.
                    continue 'glyphs;
                }
                k = (k + 1) & (size - 1);
            }
            return None;
        }
        Some(Named::Placed(places))
    }

    /// The first glyph named `target`; `name` is what the places were made with.
    pub(crate) fn find<'a>(&self, target: &[u8], name: impl Fn(u32) -> Option<&'a [u8]>) -> Option<u32> {
        match self {
            Named::Placed(places) => {
                let mut k = sum(target) & places.len().checked_sub(1)?;
                // A name that is here is within so many places of its own: none was put farther.
                for _ in 0..MOST_LOOKS {
                    let g = places.get(k)?.checked_sub(1)?;
                    if name(g) == Some(target) {
                        return Some(g);
                    }
                    k = (k + 1) & (places.len() - 1);
                }
                None
            }
            Named::Sorted(glyphs) => {
                let at = glyphs.partition_point(|g| name(*g).unwrap_or(&[]) < target);
                glyphs.get(at).copied().filter(|g| name(*g) == Some(target))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever the names, a name leads to the first glyph that has it.
    fn check(names: &[Option<Vec<u8>>], placed: bool) {
        let name = |g: u32| names.get(g as usize)?.as_deref();
        let named = Named::new(names.len() as u32, name);
        assert_eq!(matches!(named, Named::Placed(_)), placed);
        let first = |target: &[u8]| (0..names.len() as u32).find(|g| name(*g) == Some(target));
        for own in names.iter().flatten() {
            assert_eq!(named.find(own, name), first(own), "{:?}", String::from_utf8_lossy(own));
            for other in [[own.as_slice(), b"!"].concat(), own[..own.len().saturating_sub(1)].to_vec()] {
                assert_eq!(named.find(&other, name), first(&other), "{:?}", String::from_utf8_lossy(&other));
            }
        }
        assert_eq!(named.find(b"", name), first(b""));
        assert_eq!(named.find(b"no such name", name), None);
    }

    #[test]
    fn the_first_glyph_of_a_name_however_they_are_kept() {
        check(&[], true);
        check(&[None, None], true);
        // Names as fonts have them: some twice, some glyphs without, one with no letters.
        let mut x = 0x9e37_79b9u32;
        let mut next = |n: u32| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x % n
        };
        for count in [1usize, 2, 7, 300, 5000] {
            let names: Vec<Option<Vec<u8>>> = (0..count)
                .map(|g| match next(10) {
                    0 => None,
                    1 => Some(Vec::new()),
                    2 => Some(format!("glyph{}", next(40)).into_bytes()),
                    _ => Some(format!("g{g}.{}", next(1000)).into_bytes()),
                })
                .collect();
            check(&names, true);
        }
        // One name for every glyph takes one place.
        check(&vec![Some(b"same".to_vec()); 4000], true);
        // Names made to share a place: they are told apart in order.
        let count = 200usize;
        let size = (2 * count).next_power_of_two();
        let mut crowd: Vec<Option<Vec<u8>>> = (0u32..).map(|i| format!("n{i}").into_bytes()).filter(|n| sum(n) & (size - 1) == 5).take(count).map(Some).collect();
        check(&crowd, false);
        crowd.extend(crowd.clone());
        crowd.insert(3, None);
        let size = (2 * crowd.len()).next_power_of_two();
        if crowd.iter().flatten().all(|n| sum(n) & (size - 1) == 5) {
            check(&crowd, false);
        }
        // A few that share a place are still found there.
        let few: Vec<Option<Vec<u8>>> = (0u32..).map(|i| format!("m{i}").into_bytes()).filter(|n| sum(n) & 63 == 9).take(MOST_LOOKS).map(Some).collect();
        check(&few, true);
    }
}
