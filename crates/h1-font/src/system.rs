//! Lazy lookup of fonts installed on the system, by file name in the usual directories.

use crate::cmap::Ordering;
use crate::faces::{Family, SystemFont};
use crate::program::{Bytes, Program};
use h1_core::sys::FileData;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

/// Limits of the directory walk: directories opened, entries read and nesting.
const MAX_DIRS: usize = 4000;
const MAX_ENTRIES: usize = 200_000;
const MAX_DEPTH: usize = 6;
/// Largest font file read; the biggest CJK collections are around 100 MB.
const MAX_FILE: u64 = 160 << 20;

/// File names (lower case) and face index within the file, best first.
fn candidates(font: SystemFont) -> &'static [(&'static str, u32)] {
    match font {
        SystemFont::Symbol => &[
            ("symbol.ttf", 0),
            ("standardsymbolsps.otf", 0),
            ("standardsymbolsps.ttf", 0),
            ("standardsymbolsps.t1", 0),
            ("standardsymbolsps-regular.otf", 0),
            ("s050000l.pfb", 0),
            ("standardsymbolsl.otf", 0),
        ],
        SystemFont::Dingbats => &[
            ("zapfdingbats.ttf", 0),
            ("d050000l.otf", 0),
            ("d050000l.ttf", 0),
            ("d050000l.t1", 0),
            ("d050000l.pfb", 0),
            ("dingbats.ttf", 0),
            ("dejavusans.ttf", 0),
            ("notosanssymbols2-regular.ttf", 0),
            ("notosanssymbols2-regular.otf", 0),
            ("freeserif.ttf", 0),
            ("freeserif.otf", 0),
        ],
        SystemFont::Cjk(Ordering::Japan1, Family::Serif) => &[
            ("notoserifcjk-regular.ttc", 0),
            ("notoserifcjkjp-regular.otf", 0),
            ("notoserifjp-regular.otf", 0),
            ("sourcehanserif-regular.ttc", 0),
            ("ヒラギノ明朝 pron.ttc", 0),
            ("ipamp.ttf", 0),
            ("ipam.ttf", 0),
            ("ipaexm.ttf", 0),
            ("takaomincho.ttf", 0),
            ("msmincho.ttc", 0),
            ("yumin.ttf", 0),
            ("notosanscjk-regular.ttc", 0),
        ],
        SystemFont::Cjk(Ordering::Japan1, _) => &[
            ("notosanscjk-regular.ttc", 0),
            ("notosanscjkjp-regular.otf", 0),
            ("notosansjp-regular.otf", 0),
            ("notosansjp-regular.ttf", 0),
            ("sourcehansans-regular.ttc", 0),
            ("ヒラギノ角ゴシック w3.ttc", 0),
            ("hiragino sans gb.ttc", 0),
            ("ipag.ttf", 0),
            ("ipagp.ttf", 0),
            ("ipaexg.ttf", 0),
            ("takaogothic.ttf", 0),
            ("takaopgothic.ttf", 0),
            ("vl-gothic-regular.ttf", 0),
            ("msgothic.ttc", 0),
            ("yugothm.ttc", 0),
            ("droidsansfallbackfull.ttf", 0),
            ("droidsansfallback.ttf", 0),
            ("arial unicode.ttf", 0),
            ("unifont.otf", 0),
        ],
        SystemFont::Cjk(Ordering::Gb1, Family::Serif) => &[
            ("notoserifcjk-regular.ttc", 2),
            ("notoserifcjksc-regular.otf", 0),
            ("notoserifsc-regular.otf", 0),
            ("songti.ttc", 0),
            ("uming.ttc", 0),
            ("simsun.ttc", 0),
            ("notosanscjk-regular.ttc", 2),
        ],
        SystemFont::Cjk(Ordering::Gb1, _) => &[
            ("notosanscjk-regular.ttc", 2),
            ("notosanscjksc-regular.otf", 0),
            ("notosanssc-regular.otf", 0),
            ("hiragino sans gb.ttc", 0),
            ("pingfang.ttc", 0),
            ("stheiti light.ttc", 0),
            ("wqy-microhei.ttc", 0),
            ("wqy-zenhei.ttc", 0),
            ("msyh.ttc", 0),
            ("simhei.ttf", 0),
            ("droidsansfallbackfull.ttf", 0),
            ("droidsansfallback.ttf", 0),
            ("uming.ttc", 0),
            ("arial unicode.ttf", 0),
            ("unifont.otf", 0),
        ],
        SystemFont::Cjk(Ordering::Cns1, Family::Serif) => &[
            ("notoserifcjk-regular.ttc", 3),
            ("notoserifcjktc-regular.otf", 0),
            ("songti.ttc", 0),
            ("uming.ttc", 0),
            ("mingliu.ttc", 0),
            ("notosanscjk-regular.ttc", 3),
        ],
        SystemFont::Cjk(Ordering::Cns1, _) => &[
            ("notosanscjk-regular.ttc", 3),
            ("notosanscjktc-regular.otf", 0),
            ("notosanstc-regular.otf", 0),
            ("pingfang.ttc", 0),
            ("stheiti light.ttc", 0),
            ("msjh.ttc", 0),
            ("wqy-microhei.ttc", 0),
            ("wqy-zenhei.ttc", 0),
            ("droidsansfallbackfull.ttf", 0),
            ("uming.ttc", 0),
            ("arial unicode.ttf", 0),
            ("unifont.otf", 0),
        ],
        SystemFont::Cjk(Ordering::Korea1, Family::Serif) => &[
            ("notoserifcjk-regular.ttc", 1),
            ("notoserifcjkkr-regular.otf", 0),
            ("applemyungjo.ttf", 0),
            ("nanummyeongjo.ttf", 0),
            ("unbatang.ttf", 0),
            ("batang.ttc", 0),
            ("notosanscjk-regular.ttc", 1),
        ],
        SystemFont::Cjk(Ordering::Korea1, _) => &[
            ("notosanscjk-regular.ttc", 1),
            ("notosanscjkkr-regular.otf", 0),
            ("notosanskr-regular.otf", 0),
            ("applesdgothicneo.ttc", 0),
            ("applegothic.ttf", 0),
            ("nanumgothic.ttf", 0),
            ("undotum.ttf", 0),
            ("malgun.ttf", 0),
            ("gulim.ttc", 0),
            ("droidsansfallbackfull.ttf", 0),
            ("arial unicode.ttf", 0),
            ("unifont.otf", 0),
        ],
        SystemFont::Fallback(0) => &[("dejavusans.ttf", 0), ("arial unicode.ttf", 0)],
        SystemFont::Fallback(1) => &[("freeserif.ttf", 0), ("freeserif.otf", 0), ("times new roman.ttf", 0), ("times.ttf", 0)],
        SystemFont::Fallback(2) => &[("notosans-regular.ttf", 0), ("notosans-regular.otf", 0), ("seguisym.ttf", 0)],
        SystemFont::Fallback(_) => &[
            ("notosanssymbols2-regular.ttf", 0),
            ("notosanssymbols-regular.ttf", 0),
            ("apple symbols.ttf", 0),
            ("notosansmath-regular.ttf", 0),
        ],
    }
}

/// The first installed candidate that can be drawn. The bytes stay for the life of the process: the
/// result is cached per slot, so this happens at most once per slot.
pub fn load(font: SystemFont) -> Option<Program> {
    let index = file_index();
    candidates(font).iter().find_map(|(name, face)| {
        program(read(index.names.get(*name)?)?, *face)
    })
}

/// The bytes of a font file, which stay for the life of the process. Each file is opened once: a
/// document may ask for thousands of faces that a collection does not have. Where the system can
/// show a file in memory without reading it, that is what is done: of a collection of a hundred
/// megabytes a page uses the tables of one face and the outlines of the letters it shows, and
/// only those parts are ever read.
fn read(path: &Path) -> Option<&'static [u8]> {
    static READ: Mutex<Option<HashMap<PathBuf, Option<&'static [u8]>>>> = Mutex::new(None);
    let mut files = READ.lock().unwrap_or_else(PoisonError::into_inner);
    *files.get_or_insert_default().entry(path.to_path_buf()).or_insert_with(|| {
        if std::fs::metadata(path).ok()?.len() > MAX_FILE {
            return None;
        }
        let file: &'static FileData = Box::leak(Box::new(FileData::open(path).ok()?));
        Some(&**file)
    })
}

fn program(data: &'static [u8], face: u32) -> Option<Program> {
    if matches!(data.get(..2), Some(b"%!" | [0x80, 1])) {
        return Program::from_type1(data, None, None);
    }
    Program::from_sfnt(Bytes::Static(data), face)
}

/// Names Windows gives its files: the family as [`plain`] writes it, then the regular face, the
/// bold, the italic and the bold italic.
const WINDOWS: &[(&str, [&str; 4])] = &[
    ("arial", ["arial", "arialbd", "ariali", "arialbi"]),
    ("arialblack", ["ariblk", "", "", ""]),
    ("arialnarrow", ["arialn", "arialnb", "arialni", "arialnbi"]),
    ("timesnewroman", ["times", "timesbd", "timesi", "timesbi"]),
    ("couriernew", ["cour", "courbd", "couri", "courbi"]),
    ("verdana", ["verdana", "verdanab", "verdanai", "verdanaz"]),
    ("georgia", ["georgia", "georgiab", "georgiai", "georgiaz"]),
    ("trebuchetms", ["trebuc", "trebucbd", "trebucit", "trebucbi"]),
    ("tahoma", ["tahoma", "tahomabd", "", ""]),
    ("comicsansms", ["comic", "comicbd", "comici", "comicz"]),
    ("calibri", ["calibri", "calibrib", "calibrii", "calibriz"]),
    ("cambria", ["cambria", "cambriab", "cambriai", "cambriaz"]),
    ("candara", ["candara", "candarab", "candarai", "candaraz"]),
    ("consolas", ["consola", "consolab", "consolai", "consolaz"]),
    ("constantia", ["constan", "constanb", "constani", "constanz"]),
    ("corbel", ["corbel", "corbelb", "corbeli", "corbelz"]),
    ("segoeui", ["segoeui", "segoeuib", "segoeuii", "segoeuiz"]),
    ("lucidaconsole", ["lucon", "", "", ""]),
    ("lucidasansunicode", ["l_10646", "", "", ""]),
    ("palatinolinotype", ["pala", "palab", "palai", "palabi"]),
    ("garamond", ["gara", "garabd", "garait", ""]),
    ("bookantiqua", ["bkant", "antquab", "antquai", "antquabi"]),
    ("bookmanoldstyle", ["bookos", "bookosb", "bookosi", "bookosbi"]),
    ("centurygothic", ["gothic", "gothicb", "gothici", "gothicbi"]),
    ("century", ["century", "", "", ""]),
    ("franklingothicmedium", ["framd", "", "framdit", ""]),
];

/// A font name with nothing but its letters and digits, in lower case.
fn plain(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).take(100).collect()
}

/// Takes the style off the end of a plain name: the family, and whether it said bold and italic.
fn family_of(name: &str) -> (&str, bool, bool) {
    const STYLES: [(&str, bool, bool); 5] =
        [("bold", true, false), ("italic", false, true), ("oblique", false, true), ("regular", false, false), ("normal", false, false)];
    let (mut rest, mut bold, mut italic) = (name, false, false);
    while let Some((cut, b, i)) = STYLES.iter().find_map(|(w, b, i)| Some((rest.strip_suffix(w).filter(|r| !r.is_empty())?, b, i))) {
        (rest, bold, italic) = (cut, bold | b, italic | i);
    }
    (rest, bold, italic)
}

/// The installed font a document names, if it is there under that name. `bold` and `italic` are
/// what is known of its style besides.
pub fn named(name: &str, bold: bool, italic: bool) -> Option<Program> {
    search(file_index(), name, bold, italic)
}

fn search(index: &Index, name: &str, bold: bool, italic: bool) -> Option<Program> {
    // `TimesNewRomanPS-BoldMT` is the bold face of Times New Roman.
    let whole = plain(name).replace("newromanps", "newroman").replace("couriernewps", "couriernew");
    if whole.is_empty() {
        return None;
    }
    let short = whole.strip_suffix("mt").filter(|s| !s.is_empty()).unwrap_or(&whole);
    let single = |stem: &str| -> Option<Program> {
        let path = index.stems.get(stem)?;
        program(read(path)?, 0)
    };
    for full in [whole.as_str(), short] {
        let (family, b, i) = family_of(full);
        // The style the document tells apart from the name may be only a way to say how dark it is.
        let mut styles = vec![(b || bold, i || italic)];
        if styles[0] != (b, i) {
            styles.push((b, i));
        }
        for (b, i) in styles {
            let suffixes: &[&str] = match (b, i) {
                (false, false) => &["", "regular"],
                (true, false) => &["bold"],
                (false, true) => &["italic", "oblique"],
                (true, true) => &["bolditalic", "boldoblique"],
            };
            if let Some(p) = suffixes.iter().find_map(|s| single(&format!("{family}{s}"))) {
                return Some(p);
            }
            let at = usize::from(b) + 2 * usize::from(i);
            let short = WINDOWS.iter().find(|w| w.0 == family).map(|w| w.1[at]).filter(|s| !s.is_empty());
            if let Some(p) = short.and_then(single) {
                return Some(p);
            }
            if let Some(p) = index.sets.get(family).and_then(|path| member(read(path)?, |ps, style| ps == full || style == (b, i))) {
                return Some(p);
            }
        }
    }
    // `HelveticaNeue-Medium`, one of the faces of a collection named for the family.
    let family = plain(name.split(['-', ',']).next()?);
    member(read(index.sets.get(&family)?)?, |ps, _| ps == whole)
}

/// The face of a collection that `fits` by its plain name and its being bold and italic: best the
/// first test alone, with a style no face has.
fn member(data: &'static [u8], fits: impl Fn(&str, (bool, bool)) -> bool) -> Option<Program> {
    let mut found = None;
    for face in 0..64 {
        let Ok(font) = h1_ttf::Font::parse(data, face) else { break };
        let style = font.table(b"head").and_then(|t| t.get(45)).map_or(0, |b| *b);
        let ps = font.table(b"name").and_then(postscript_name).unwrap_or_default();
        if fits(&plain(&ps), (style & 1 != 0, style & 2 != 0)) {
            found = Some(face);
            break;
        }
    }
    program(data, found?)
}

/// Name 6 of a `name` table: the one PDF files know a font by.
fn postscript_name(t: &[u8]) -> Option<String> {
    let u16_at = |at: usize| Some(usize::from(u16::from_be_bytes([*t.get(at)?, *t.get(at + 1)?])));
    let (count, strings) = (u16_at(2)?, u16_at(4)?);
    (0..count).find_map(|k| {
        let at = 6 + 12 * k;
        let (platform, id, len, off) = (u16_at(at)?, u16_at(at + 6)?, u16_at(at + 8)?, u16_at(at + 10)?);
        let text = t.get(strings + off..)?.get(..len).filter(|_| id == 6)?;
        // Two bytes to a character except on the old Macintosh; all of it is ASCII.
        Some(text.iter().skip(usize::from(platform != 1)).step_by(if platform == 1 { 1 } else { 2 }).map(|b| char::from(*b)).collect())
    })
}

fn directories() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        "/System/Library/Fonts",
        "/Library/Fonts",
        "/usr/share/fonts",
        "/usr/local/share/fonts",
        "/usr/share/ghostscript/fonts",
        "/run/current-system/sw/share/X11/fonts",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) {
        for d in [".fonts", ".local/share/fonts", "Library/Fonts", ".nix-profile/share/fonts"] {
            dirs.push(home.join(d));
        }
    }
    if let Some(windows) = std::env::var_os("WINDIR").filter(|h| !h.is_empty()) {
        dirs.push(PathBuf::from(windows).join("Fonts"));
    }
    // Systems without a common directory (NixOS) list their font packages for fontconfig.
    let mut configs = vec![PathBuf::from("/etc/fonts/fonts.conf")];
    if let Ok(entries) = std::fs::read_dir("/etc/fonts/conf.d") {
        configs.extend(entries.flatten().take(500).map(|e| e.path()));
    }
    configs.sort();
    for text in configs.iter().filter_map(|p| std::fs::read_to_string(p).ok()) {
        for d in text.split("<dir>").skip(1).filter_map(|s| s.split("</dir>").next()) {
            if d.starts_with('/') && dirs.len() < 200 {
                dirs.push(PathBuf::from(d));
            }
        }
    }
    dirs
}

/// The font files installed.
#[derive(Default)]
struct Index {
    /// By lower-case file name.
    names: HashMap<String, PathBuf>,
    /// Those of one font, by [`plain`] name without extension.
    stems: HashMap<String, PathBuf>,
    /// The collections, likewise.
    sets: HashMap<String, PathBuf>,
}

fn file_index() -> &'static Index {
    static INDEX: OnceLock<Index> = OnceLock::new();
    INDEX.get_or_init(|| {
        let _p = h1_core::prof!("font.files");
        scan(directories())
    })
}

/// Bounded, iterative walk; the first file found for a name wins.
fn scan(roots: Vec<PathBuf>) -> Index {
    let mut found = Index::default();
    let mut stack: Vec<(PathBuf, usize)> = roots.into_iter().rev().map(|d| (d, 0)).collect();
    let (mut dirs, mut entries) = (0usize, 0usize);
    while let Some((dir, depth)) = stack.pop() {
        dirs += 1;
        if dirs > MAX_DIRS || entries > MAX_ENTRIES {
            break;
        }
        let Ok(list) = std::fs::read_dir(&dir) else { continue };
        for e in list.flatten() {
            entries += 1;
            if entries > MAX_ENTRIES {
                break;
            }
            let path = e.path();
            if has_font_extension(&path) {
                let name = e.file_name().to_string_lossy().to_lowercase();
                let (stem, ext) = name.rsplit_once('.').unwrap_or((&name, ""));
                let by_stem = match ext {
                    "ttf" | "otf" | "t1" | "pfb" | "pfa" => Some(&mut found.stems),
                    "ttc" | "otc" => Some(&mut found.sets),
                    _ => None,
                };
                if let Some(map) = by_stem {
                    map.entry(plain(stem)).or_insert_with(|| path.clone());
                }
                found.names.entry(name).or_insert(path);
            } else if depth < MAX_DEPTH && e.file_type().is_ok_and(|t| t.is_dir() || t.is_symlink() && path.is_dir()) {
                // What an entry is comes with its name; only a link has to be asked where it leads.
                stack.push((path, depth + 1));
            }
        }
    }
    found
}

fn has_font_extension(p: &Path) -> bool {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "ttf" | "otf" | "ttc" | "otc" | "pfb" | "pfa" | "afm" | "pfm" | "t1" | "gz" | "pcf" | "bdf" | "woff" | "woff2")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of fonts that goes when it is no longer used.
    struct Dir(PathBuf);

    impl Dir {
        fn new(what: &str, files: &[(&str, &[u8])]) -> Dir {
            let root = std::env::temp_dir().join(format!("h1-font-{what}-{}", std::process::id()));
            for (name, data) in files {
                let path = root.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, data).unwrap();
            }
            Dir(root)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn scan_finds_names_in_any_case_and_stops_at_loops() {
        let dir = Dir::new("scan", &[("truetype/deep/Symbol.TTF", b"x"), ("truetype/deep/readme.txt", b"x")]);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&dir.0, dir.0.join("truetype/deep/loop")).unwrap();
        let found = scan(vec![dir.0.join("missing"), dir.0.clone()]);
        assert_eq!(found.names.len(), 1);
        assert!(found.names["symbol.ttf"].ends_with("Symbol.TTF"));
        assert!(found.stems.contains_key("symbol"));
    }

    #[test]
    fn candidate_names_are_lower_case() {
        for f in [SystemFont::Symbol, SystemFont::Dingbats, SystemFont::Cjk(Ordering::Gb1, Family::Sans), SystemFont::Fallback(3)] {
            assert!(candidates(f).iter().all(|c| c.0 == c.0.to_lowercase()));
        }
    }

    #[test]
    fn installed_fonts_by_the_names_documents_use() {
        const SANS: &[u8] = include_bytes!("../fonts/LiberationSans-Regular.ttf");
        const BOLD: &[u8] = include_bytes!("../fonts/LiberationSans-Bold.ttf");
        const SERIF: &[u8] = include_bytes!("../fonts/LiberationSerif-Regular.ttf");
        const ITALIC: &[u8] = include_bytes!("../fonts/LiberationSerif-BoldItalic.ttf");
        let mac = Dir::new("mac", &[
            ("Arial.ttf", SANS),
            ("Arial Bold.ttf", BOLD),
            ("Supplemental/Times New Roman.ttf", SERIF),
            ("Supplemental/Times New Roman Bold Italic.ttf", ITALIC),
        ]);
        let windows = Dir::new("windows", &[("arial.ttf", SANS), ("arialbd.ttf", BOLD), ("times.ttf", SERIF), ("timesbi.ttf", ITALIC)]);
        let advance = |p: Program| (p.advance(p.glyph_by_unicode(0x57).unwrap()).unwrap() * 1000.0).round();
        let width = |file: &'static [u8]| advance(program(file, 0).unwrap());
        for index in [scan(vec![mac.0.clone()]), scan(vec![windows.0.clone()])] {
            let get = |name: &str, bold: bool, italic: bool| search(&index, name, bold, italic).map(advance);
            for (name, bold, italic, file) in [
                ("Arial", false, false, SANS),
                ("ArialMT", false, false, SANS),
                ("Arial,Bold", true, false, BOLD),
                ("Arial-BoldMT", true, false, BOLD),
                ("Arial", true, false, BOLD),
                ("TimesNewRoman", false, false, SERIF),
                ("Times New Roman", false, false, SERIF),
                ("TimesNewRomanPSMT", false, false, SERIF),
                ("TimesNewRomanPS-BoldItalicMT", true, true, ITALIC),
                ("TimesNewRoman,BoldItalic", true, true, ITALIC),
            ] {
                assert_eq!(get(name, bold, italic), Some(width(file)), "{name}");
            }
            // The family is there, the face is not; or nothing at all.
            assert_eq!(get("Arial-ItalicMT", false, true), None);
            assert_eq!(get("Impact", false, false), None);
            assert_eq!(get("", false, false), None);
        }
    }

    #[test]
    fn a_file_is_read_once() {
        let dir = Dir::new("once", &[("Big.ttc", include_bytes!("../fonts/LiberationSans-Regular.ttf"))]);
        let index = scan(vec![dir.0.clone()]);
        assert!(search(&index, "Big-Light", false, false).is_none());
        let first = read(&index.sets["big"]).unwrap();
        assert!(search(&index, "Big-Medium", false, false).is_none());
        assert!(std::ptr::eq(first, read(&index.sets["big"]).unwrap()));
    }

    #[test]
    fn a_font_read_again_from_its_plan_is_the_same_font() {
        let font: &[u8] = include_bytes!("../fonts/LiberationSans-BoldItalic.ttf");
        let t = h1_ttf::Font::parse(font, 0).unwrap();
        let again = h1_ttf::Font::again(font, &t.plan()).unwrap();
        assert_eq!(format!("{t:?}"), format!("{again:?}"));
        assert_eq!(again.table(b"name"), t.table(b"name"));
        for ch in [0x41, 0x61, 0xf1, 0x20ac, 0x10ffff] {
            assert_eq!(again.glyph_for_unicode(ch), t.glyph_for_unicode(ch));
        }
        // Other bytes are not read with it.
        assert!(h1_ttf::Font::again(&font[1..], &t.plan()).is_none());
    }

    #[test]
    fn names_of_the_faces_of_a_collection() {
        let font = include_bytes!("../fonts/LiberationSans-BoldItalic.ttf");
        let t = h1_ttf::Font::parse(font, 0).unwrap();
        assert_eq!(postscript_name(t.table(b"name").unwrap()).as_deref(), Some("LiberationSans-BoldItalic"));
        assert_eq!(family_of("arialbolditalic"), ("arial", true, true));
        assert_eq!(family_of("bold"), ("bold", false, false));
        // One font is a collection of one.
        let got = member(font, |ps, style| ps == "liberationsansbolditalic" && style == (true, true));
        assert!(got.is_some());
        assert!(member(font, |ps, _| ps == "other").is_none());
    }
}
