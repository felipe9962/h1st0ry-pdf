//! Text that reads from right to left, for what this reader writes itself (the values of form
//! fields and notes): the level of each character of a line, which says what is turned round
//! when it is shown, and the shapes Arabic letters take from their neighbours.
//!
//! This is the plain part of the Unicode bidirectional algorithm: letters, digits and what lies
//! between them. Embeddings and overrides written into the text are not followed.

/// A character of a line as it is to be shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sign {
    /// The character: an Arabic letter in the shape it takes here, a bracket turned when it is
    /// read from the right.
    pub c: char,
    /// What to write when the font does not have `c`: the letter in no shape, or the two letters
    /// of a ligature. `'\0'` where there is none.
    pub plain: [char; 2],
    /// 0 for text read from the left, 1 from the right, 2 from the left inside text read from
    /// the right.
    pub level: u8,
}

/// How a character counts when the direction of a line is worked out.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    Left,
    Right,
    Digit,
    /// A mark over or under a letter: it goes with the letter.
    Mark,
    Other,
}

fn way(c: char) -> Way {
    match u32::from(c) {
        0x30..=0x39 | 0x660..=0x669 | 0x6f0..=0x6f9 => Way::Digit,
        _ if is_mark(c) => Way::Mark,
        0x590..=0x8ff | 0xfb1d..=0xfdff | 0xfe70..=0xfeff | 0x10800..=0x10fff | 0x1e800..=0x1efff => Way::Right,
        _ if c.is_alphabetic() => Way::Left,
        _ => Way::Other,
    }
}

/// The points of Hebrew and the vowel signs of Arabic.
fn is_mark(c: char) -> bool {
    matches!(
        u32::from(c),
        0x591..=0x5bd | 0x5bf | 0x5c1..=0x5c2 | 0x5c4..=0x5c5 | 0x5c7 | 0x610..=0x61a | 0x64b..=0x65f | 0x670 | 0x6d6..=0x6dc | 0x6df..=0x6e4 | 0x6e7..=0x6e8 | 0x6ea..=0x6ed
    )
}

/// The level of each character of `line`. A line without a letter read from the right is all 0.
fn levels(line: &[char]) -> Vec<u8> {
    let n = line.len();
    let mut ways: Vec<Way> = line.iter().map(|c| way(*c)).collect();
    if !ways.contains(&Way::Right) {
        return vec![0; n];
    }
    // What separates the parts of a number belongs to the number.
    for i in 1..n.saturating_sub(1) {
        if ways[i] == Way::Other && matches!(line[i], '.' | ',' | ':' | '/') && ways[i - 1] == Way::Digit && ways[i + 1] == Way::Digit {
            ways[i] = Way::Digit;
        }
    }
    // The line reads the way its first letter does.
    let base = ways.iter().find(|w| matches!(w, Way::Left | Way::Right)) == Some(&Way::Right);
    // Which side each character is on: true for the right. Digits are on the side of the last
    // letter, and marks on that of what they sit on.
    let mut side: Vec<Option<bool>> = vec![None; n];
    let mut last = base;
    for i in 0..n {
        side[i] = match ways[i] {
            Way::Left => Some(false),
            Way::Right => Some(true),
            Way::Digit => Some(last),
            Way::Mark => i.checked_sub(1).and_then(|p| side[p]),
            Way::Other => None,
        };
        if matches!(ways[i], Way::Left | Way::Right) {
            last = ways[i] == Way::Right;
        }
    }
    // What lies between takes the side its neighbours share, or else that of the line.
    let mut i = 0;
    while i < n {
        if side[i].is_some() {
            i += 1;
            continue;
        }
        let j = (i..n).find(|&j| side[j].is_some()).unwrap_or(n);
        let before = i.checked_sub(1).and_then(|p| side[p]).unwrap_or(base);
        let after = side.get(j).copied().flatten().unwrap_or(base);
        side[i..j].fill(Some(if before == after { before } else { base }));
        i = j;
    }
    (0..n)
        .map(|i| match (side[i].unwrap_or(base), ways[i]) {
            // A number is read from the left wherever it stands.
            (true, Way::Digit) => 2,
            (true, _) => 1,
            (false, _) if base => 2,
            (false, _) => 0,
        })
        .collect()
}

/// How an Arabic letter meets its neighbours.
#[derive(Clone, Copy, PartialEq)]
enum Joins {
    No,
    /// Only the letter before it.
    Before,
    Both,
    /// The stroke that lengthens a word: it joins both and has one shape.
    Through,
    /// A vowel sign: the letters at its sides join as if it were not there.
    Mark,
}

/// Where the shapes of an Arabic letter are among the presentation forms, and how many: the
/// letter alone; then the end of a word; then, for those that join the next letter, the start
/// and the middle.
fn shapes(c: char) -> Option<(u32, u8)> {
    // Hamza to ghain, and feh to yeh: their shapes follow one another in this order.
    const FIRST: [u8; 26] = [1, 2, 2, 2, 2, 4, 2, 4, 2, 4, 4, 4, 4, 4, 2, 2, 2, 2, 4, 4, 4, 4, 4, 4, 4, 4];
    const SECOND: [u8; 10] = [4, 4, 4, 4, 4, 4, 4, 2, 2, 4];
    let u = u32::from(c);
    let run = |from: u32, start: u32, counts: &[u8]| {
        let i = (u - from) as usize;
        (start + counts[..i].iter().map(|n| u32::from(*n)).sum::<u32>(), counts[i])
    };
    match u {
        0x621..=0x63a => Some(run(0x621, 0xfe80, &FIRST)),
        0x641..=0x64a => Some(run(0x641, 0xfed1, &SECOND)),
        // The letters Persian adds: peh, tcheh, jeh, keheh, gaf and its own yeh.
        0x67e => Some((0xfb56, 4)),
        0x686 => Some((0xfb7a, 4)),
        0x698 => Some((0xfb8a, 2)),
        0x6a9 => Some((0xfb8e, 4)),
        0x6af => Some((0xfb92, 4)),
        0x6cc => Some((0xfbfc, 4)),
        _ => None,
    }
}

fn joins(c: char) -> Joins {
    if c == '\u{640}' {
        return Joins::Through;
    }
    if is_mark(c) {
        return Joins::Mark;
    }
    match shapes(c) {
        Some((_, 4)) => Joins::Both,
        Some((_, 2)) => Joins::Before,
        _ => Joins::No,
    }
}

/// The ligature lam makes with the alef `c`, alone.
fn lam_alef(c: char) -> Option<u32> {
    match c {
        '\u{622}' => Some(0xfef5),
        '\u{623}' => Some(0xfef7),
        '\u{625}' => Some(0xfef9),
        '\u{627}' => Some(0xfefb),
        _ => None,
    }
}

/// A bracket as it looks in text read from the right.
fn turned(c: char) -> char {
    match c {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        c => c,
    }
}

/// The characters of one line, in the order they were typed, as they are to be shown.
pub fn signs(line: &[char]) -> Vec<Sign> {
    let levels = levels(line);
    let mut out = Vec::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        let (c, level) = (line[i], levels[i]);
        let Some((alone, count)) = shapes(c) else {
            out.push(Sign { c: if level % 2 == 1 { turned(c) } else { c }, plain: ['\0'; 2], level });
            i += 1;
            continue;
        };
        let shaped = |form: u32, plain: [char; 2]| Sign { c: char::from_u32(form).unwrap_or(c), plain, level };
        let before = line[..i].iter().rev().map(|c| joins(*c)).find(|j| *j != Joins::Mark);
        let joined_before = count >= 2 && matches!(before, Some(Joins::Both | Joins::Through));
        let next = (i + 1..line.len()).find(|&j| joins(line[j]) != Joins::Mark);
        if c == '\u{644}'
            && let Some(j) = next
            && let Some(tie) = lam_alef(line[j])
        {
            out.push(shaped(tie + u32::from(joined_before), [c, line[j]]));
            // Vowel signs between the two stay, after the pair.
            out.extend((i + 1..j).map(|k| Sign { c: line[k], plain: ['\0'; 2], level: levels[k] }));
            i = j + 1;
            continue;
        }
        let joined_after = count == 4 && next.is_some_and(|j| matches!(joins(line[j]), Joins::Both | Joins::Before | Joins::Through));
        let shape = match (joined_before, joined_after) {
            (false, false) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (true, true) => 3,
        };
        out.push(shaped(alone + shape, [c, '\0']));
        i += 1;
    }
    out
}

/// The items of a row in the order they are seen from left to right; `level` gives the level
/// of each.
pub fn seen<T: Clone>(row: &[T], level: impl Fn(&T) -> u8) -> Vec<T> {
    let mut out = row.to_vec();
    let highest = row.iter().map(&level).max().unwrap_or(0);
    for l in (1..=highest).rev() {
        let mut i = 0;
        while i < out.len() {
            if level(&out[i]) < l {
                i += 1;
                continue;
            }
            let j = (i..out.len()).find(|&j| level(&out[j]) < l).unwrap_or(out.len());
            out[i..j].reverse();
            i = j;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line as it is seen, with the characters that were written.
    fn shown(line: &str) -> String {
        let chars: Vec<char> = line.chars().collect();
        seen(&signs(&chars), |s| s.level).iter().map(|s| s.c).collect()
    }

    #[test]
    fn text_from_the_left_is_left_alone() {
        for line in ["", "Hello, world (1.5)", "ñandú 42", "  "] {
            let chars: Vec<char> = line.chars().collect();
            let signs = signs(&chars);
            assert!(signs.iter().all(|s| s.level == 0 && s.plain == ['\0'; 2]));
            assert_eq!(shown(line), line);
        }
    }

    #[test]
    fn hebrew_is_turned_round_and_numbers_are_not() {
        // Capitals stand for Hebrew letters here: alef, bet, gimel.
        let h = |s: &str| s.replace('A', "\u{5d0}").replace('B', "\u{5d1}").replace('G', "\u{5d2}");
        assert_eq!(shown(&h("ABG")), h("GBA"));
        assert_eq!(shown(&h("AB GA")), h("AG BA"));
        // A number keeps its order, with what separates its parts.
        assert_eq!(shown(&h("AB 12.5 G")), h("G 12.5 BA"));
        // Latin words inside keep theirs, and brackets are turned.
        assert_eq!(shown(&h("AB (pdf file) G")), h("G (pdf file) BA"));
        assert_eq!(shown(&h("AB (G)")), h("(G) BA"));
        // In a line that starts from the left only the Hebrew is turned.
        assert_eq!(shown(&h("see ABG now")), h("see GBA now"));
        assert_eq!(shown(&h("see AB GA.")), h("see AG BA."));
        // What ends the line is on the side of the line.
        assert_eq!(shown(&h("AB!")), h("!BA"));
    }

    #[test]
    fn arabic_letters_take_their_shapes() {
        let forms = |line: &str| -> Vec<u32> { signs(&line.chars().collect::<Vec<_>>()).iter().map(|s| u32::from(s.c)).collect() };
        // beh, beh, beh: start, middle, end.
        assert_eq!(forms("\u{628}\u{628}\u{628}"), [0xfe91, 0xfe92, 0xfe90]);
        // A letter alone, and hamza, which never joins.
        assert_eq!(forms("\u{628}"), [0xfe8f]);
        assert_eq!(forms("\u{628}\u{621}\u{628}"), [0xfe8f, 0xfe80, 0xfe8f]);
        // Dal joins the letter before it only: beh, dal, beh.
        assert_eq!(forms("\u{628}\u{62f}\u{628}"), [0xfe91, 0xfeaa, 0xfe8f]);
        // The last letters of each run of the table: ghain, and yeh after feh.
        assert_eq!(forms("\u{63a}"), [0xfecd]);
        assert_eq!(forms("\u{641}\u{64a}"), [0xfed3, 0xfef2]);
        // A vowel sign does not come between: beh, fatha, beh.
        assert_eq!(forms("\u{628}\u{64e}\u{628}"), [0xfe91, 0x64e, 0xfe90]);
        // The stroke that lengthens joins on both sides.
        assert_eq!(forms("\u{628}\u{640}\u{628}"), [0xfe91, 0x640, 0xfe90]);
        // Lam and alef are one sign, alone or after a letter that joins; what follows starts anew.
        assert_eq!(forms("\u{644}\u{627}\u{628}"), [0xfefb, 0xfe8f]);
        assert_eq!(forms("\u{628}\u{644}\u{623}"), [0xfe91, 0xfef8]);
        let tie = signs(&['\u{644}', '\u{627}']);
        assert_eq!(tie, [Sign { c: '\u{fefb}', plain: ['\u{644}', '\u{627}'], level: 1 }]);
        // Persian: peh and gaf join both ways, jeh only the letter before it.
        assert_eq!(forms("\u{67e}\u{6af}\u{698}\u{67e}"), [0xfb58, 0xfb95, 0xfb8b, 0xfb56]);
        // A word between spaces, and next to Latin text.
        assert_eq!(forms("a \u{628}\u{628} b"), [0x61, 0x20, 0xfe91, 0xfe90, 0x20, 0x62]);
    }

    #[test]
    fn rows_of_anything_are_put_in_the_order_they_are_seen() {
        let row = [(0, 'a'), (1, 'B'), (1, 'C'), (2, '1'), (2, '2'), (1, 'D'), (0, 'e')];
        let seen: String = seen(&row, |r| r.0).iter().map(|r| r.1).collect();
        assert_eq!(seen, "aD12CBe");
        assert!(super::seen(&[] as &[(u8, char)], |r| r.0).is_empty());
    }
}
