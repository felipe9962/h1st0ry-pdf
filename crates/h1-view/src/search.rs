//! Looking for a phrase in the text of a page.
//!
//! Upper and lower case are the same unless asked otherwise, and a plain letter also finds the
//! accented ones (an accented one only itself). A line end counts as a space, or as nothing after
//! a hyphen that splits a word.

use std::ops::Range;

use h1_render::{PageText, TextLine};

/// Longest phrase, in characters.
const MAX_PHRASE: usize = 200;
/// Matches reported on one page.
const MAX_MATCHES: usize = 5000;

pub struct Phrase {
    chars: Vec<char>,
    pub exact_case: bool,
    pub whole_words: bool,
}

/// A character of the page the way it is compared.
#[derive(Clone, Copy)]
struct Seen {
    c: char,
    /// The same without its accent.
    plain: char,
    line: u32,
    from: u32,
    to: u32,
    /// A hyphen at the end of a line, which may only be there because of it.
    soft: bool,
}

/// Where a match is: the line and its bytes there.
pub type Match = Vec<(usize, Range<usize>)>;

impl Phrase {
    /// `None` when there is nothing to look for.
    pub fn new(text: &str, exact_case: bool, whole_words: bool) -> Option<Phrase> {
        let mut chars: Vec<char> = Vec::new();
        for c in text.chars().filter(|c| !is_mark(*c)) {
            if c.is_whitespace() {
                if chars.last().is_some_and(|l| *l != ' ') {
                    chars.push(' ');
                }
            } else if exact_case {
                chars.push(c);
            } else {
                chars.extend(c.to_lowercase());
            }
        }
        while chars.last() == Some(&' ') {
            chars.pop();
        }
        chars.truncate(MAX_PHRASE);
        (!chars.is_empty()).then_some(Phrase { chars, exact_case, whole_words })
    }

    /// Every match on a page, in reading order and apart from each other.
    pub fn find(&self, page: &PageText) -> Vec<Match> {
        let seen = self.read(&page.lines);
        let mut out = Vec::new();
        let mut i = 0;
        while i < seen.len() && out.len() < MAX_MATCHES {
            match self.at(&seen, i) {
                Some(end) if !self.whole_words || alone(&seen, i, end) => {
                    let mut m: Match = Vec::new();
                    for s in seen[i..end].iter().filter(|s| s.to > s.from) {
                        match m.last_mut() {
                            Some((line, r)) if *line == s.line as usize => {
                                r.start = r.start.min(s.from as usize);
                                r.end = r.end.max(s.to as usize);
                            }
                            _ => m.push((s.line as usize, s.from as usize..s.to as usize)),
                        }
                    }
                    out.push(m);
                    i = end;
                }
                _ => i += 1,
            }
        }
        out
    }

    /// The end of the match that starts at `i`.
    fn at(&self, seen: &[Seen], i: usize) -> Option<usize> {
        let mut at = i;
        for want in &self.chars {
            let mut s = seen.get(at)?;
            // A match does not start with the end of the word before.
            if s.soft && *want != s.c && at > i {
                at += 1;
                s = seen.get(at)?;
            }
            if s.c != *want && s.plain != *want {
                return None;
            }
            at += 1;
        }
        Some(at)
    }

    fn read(&self, lines: &[TextLine]) -> Vec<Seen> {
        let mut out: Vec<Seen> = Vec::with_capacity(lines.iter().map(|l| l.text.len() + 1).sum());
        for (n, l) in lines.iter().enumerate() {
            let line = n as u32;
            for (from, c) in l.text.char_indices() {
                let (from, to) = (from as u32, (from + c.len_utf8()) as u32);
                if is_mark(c) {
                    if let Some(s) = out.last_mut().filter(|s| s.line == line) {
                        s.c = join(s.c, c);
                        s.to = to;
                    }
                    continue;
                }
                let mut put = |c: char| out.push(Seen { c, plain: plain(c), line, from, to, soft: false });
                if self.exact_case {
                    put(c);
                } else {
                    c.to_lowercase().for_each(put);
                }
            }
            let next = lines.get(n + 1).and_then(|l| l.text.chars().next());
            let split = !l.text.ends_with(" -") && next.is_some_and(char::is_lowercase);
            match out.last_mut() {
                Some(s) if split && s.line == line && matches!(s.c, '-' | '\u{2010}') => s.soft = true,
                _ => out.push(Seen { c: ' ', plain: ' ', line, from: 0, to: 0, soft: false }),
            }
        }
        out
    }
}

/// No letters or digits on either side.
fn alone(seen: &[Seen], from: usize, to: usize) -> bool {
    let part = |s: Option<&Seen>| s.is_some_and(|s| s.c.is_alphanumeric() || s.c == '_' || s.soft);
    let inner = |s: &Seen| s.c.is_alphanumeric() || s.c == '_';
    !(part(from.checked_sub(1).and_then(|i| seen.get(i))) && inner(&seen[from])) && !(part(seen.get(to)) && inner(&seen[to - 1]))
}

/// Accents, each with the letters that take it: plain and accented by turns.
const ACCENTS: [(char, &str); 13] = [
    ('\u{300}', "aàeèiìoòuùnǹAÀEÈIÌOÒUÙNǸ"),
    ('\u{301}', "aáeéiíoóuúyýcćnńsśzźlĺrŕAÁEÉIÍOÓUÚYÝCĆNŃSŚZŹLĹRŔ"),
    ('\u{302}', "aâeêiîoôuûcĉgĝhĥjĵsŝwŵyŷAÂEÊIÎOÔUÛCĈGĜHĤJĴSŜWŴYŶ"),
    ('\u{303}', "aãnñoõiĩuũAÃNÑOÕIĨUŨ"),
    ('\u{304}', "aāeēiīoōuūAĀEĒIĪOŌUŪ"),
    ('\u{306}', "aăeĕgğiĭoŏuŭAĂEĔGĞIĬOŎUŬ"),
    ('\u{307}', "cċeėgġzżCĊEĖGĠZŻIİ"),
    ('\u{308}', "aäeëiïoöuüyÿAÄEËIÏOÖUÜYŸ"),
    ('\u{30a}', "aåuůAÅUŮ"),
    ('\u{30b}', "oőuűOŐUŰ"),
    ('\u{30c}', "cčdďeěnňrřsštťzžCČDĎEĚNŇRŘSŠTŤZŽ"),
    ('\u{327}', "cçsştţkķlļnņgģrŗCÇSŞTŢKĶLĻNŅGĢRŖ"),
    ('\u{328}', "aąeęiįuųAĄEĘIĮUŲ"),
];

fn is_mark(c: char) -> bool {
    ('\u{300}'..='\u{36f}').contains(&c)
}

fn pairs() -> impl Iterator<Item = (char, char, char)> {
    ACCENTS.iter().flat_map(|(mark, letters)| {
        let mut it = letters.chars();
        std::iter::from_fn(move || Some((*mark, it.next()?, it.next()?)))
    })
}

/// A letter and the accent that follows it as one character, where there is one.
fn join(c: char, mark: char) -> char {
    pairs().find(|(m, p, _)| *m == mark && *p == c).map_or(c, |(.., a)| a)
}

/// What to type to find `c` without fuss.
fn plain(c: char) -> char {
    match c {
        '\0'..='~' => c,
        '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{2032}' | '´' => '\'',
        '\u{201c}'..='\u{201e}' | '«' | '»' | '\u{2033}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        'ø' => 'o',
        'Ø' => 'O',
        'ł' => 'l',
        'Ł' => 'L',
        'đ' => 'd',
        'Đ' => 'D',
        'ı' => 'i',
        '\u{c0}'..='\u{17f}' | 'Ǹ' | 'ǹ' => pairs().find(|(.., a)| *a == c).map_or(c, |(_, p, _)| p),
        c => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(lines: &[&str]) -> PageText {
        let line = |t: &&str| TextLine { text: t.to_string(), chars: Vec::new(), dir: [1.0, 0.0], top: 0.0, bottom: 1.0, apart: false };
        PageText { size: [1.0; 2], lines: lines.iter().map(line).collect(), partial: false }
    }

    fn find(lines: &[&str], what: &str) -> Vec<Match> {
        Phrase::new(what, false, false).unwrap().find(&page(lines))
    }

    fn found(lines: &[&str], what: &str) -> Vec<Vec<String>> {
        find(lines, what).iter().map(|m| m.iter().map(|(l, r)| lines[*l][r.clone()].to_string()).collect()).collect()
    }

    #[test]
    fn case_and_accents() {
        let text = ["La INFORMACIÓN y la información; nin\u{303}o, niño, nino"];
        assert_eq!(found(&text, "informacion"), [["INFORMACIÓN"], ["información"]]);
        assert_eq!(found(&text, "Información").len(), 2);
        assert_eq!(found(&text, "nino"), [["nin\u{303}o"], ["niño"], ["nino"]]);
        assert_eq!(found(&text, "niño"), [["nin\u{303}o"], ["niño"]]);
        assert_eq!(found(&["l\u{2019}\u{e9}t\u{e9} \u{201c}oui\u{201d} a\u{2013}b"], "l'ete \"oui\" a-b").len(), 1);
        let exact = Phrase::new("información", true, false).unwrap();
        assert_eq!(exact.find(&page(&text)).len(), 1);
        assert_eq!(found(&["\u{130}stanbul STRASSE"], "stanbul").len(), 1);
    }

    #[test]
    fn across_lines() {
        assert_eq!(found(&["uno dos", "tres"], " dos  tres "), [["dos", "tres"]]);
        assert_eq!(found(&["infor-", "mación"], "información"), [["infor-", "mación"]]);
        assert_eq!(found(&["bien-", "estar"], "bien-estar"), [["bien-", "estar"]]);
        // The hyphen of a name is not the end of a word.
        assert_eq!(found(&["Garc\u{ed}a-", "Lorca"], "garcialorca"), Vec::<Vec<String>>::new());
        assert_eq!(found(&["a-", "b"], "b"), [["b"]]);
    }

    #[test]
    fn whole_words() {
        let words = |t: &str| Phrase::new("sol", false, true).unwrap().find(&page(&[t])).len();
        assert_eq!(words("sol, (sol) girasol soles sol"), 3);
        assert_eq!(Phrase::new("(sol", false, true).unwrap().find(&page(&["a(sol)"])).len(), 1);
    }

    #[test]
    fn odd_phrases() {
        assert!(Phrase::new(" \n\t", false, false).is_none());
        assert!(Phrase::new("\u{301}", false, false).is_none());
        assert_eq!(found(&["aaaaa"], "aa").len(), 2);
        assert_eq!(found(&[], "a").len(), 0);
        assert_eq!(find(&["x".repeat(9000).as_str()], "x").len(), MAX_MATCHES);
        assert!(find(&["corto"], &"largo".repeat(1000)).is_empty());
    }
}
