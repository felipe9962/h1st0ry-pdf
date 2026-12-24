//! Lazy lookup of fonts installed on the system, by well-known file names in the usual directories.

use crate::cmap::Ordering;
use crate::faces::{Family, SystemFont};
use crate::program::{Bytes, Program};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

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
        let path = index.get(*name)?;
        if std::fs::metadata(path).ok()?.len() > MAX_FILE {
            return None;
        }
        let data: &'static [u8] = Box::leak(std::fs::read(path).ok()?.into_boxed_slice());
        if matches!(data.get(..2), Some(b"%!" | [0x80, 1])) {
            return Program::from_type1(data, None, None);
        }
        Program::from_sfnt(Bytes::Static(data), *face)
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

/// Paths of the wanted files that exist, by lower-case name.
fn file_index() -> &'static HashMap<&'static str, PathBuf> {
    static INDEX: OnceLock<HashMap<&'static str, PathBuf>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let families = [Family::Sans, Family::Serif];
        let orderings = [Ordering::Japan1, Ordering::Gb1, Ordering::Cns1, Ordering::Korea1];
        let wanted: HashMap<&'static str, ()> = [SystemFont::Symbol, SystemFont::Dingbats]
            .into_iter()
            .chain(orderings.into_iter().flat_map(|o| families.map(|f| SystemFont::Cjk(o, f))))
            .chain((0..crate::faces::FALLBACKS).map(SystemFont::Fallback))
            .flat_map(|f| candidates(f).iter().map(|c| (c.0, ())))
            .collect();
        scan(directories(), &wanted)
    })
}

/// Bounded, iterative walk; the first file found for a name wins.
fn scan(roots: Vec<PathBuf>, wanted: &HashMap<&'static str, ()>) -> HashMap<&'static str, PathBuf> {
    let mut found = HashMap::new();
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
            let name = e.file_name().to_string_lossy().to_lowercase();
            if let Some((known, ())) = wanted.get_key_value(name.as_str()) {
                found.entry(*known).or_insert(path);
            } else if depth < MAX_DEPTH && !has_font_extension(&path) && path.is_dir() {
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

    #[test]
    fn scan_finds_names_in_any_case_and_stops_at_loops() {
        let root = std::env::temp_dir().join(format!("h1-font-scan-{}", std::process::id()));
        let sub = root.join("truetype/deep");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("Symbol.TTF"), b"x").unwrap();
        std::fs::write(sub.join("other.ttf"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, sub.join("loop")).unwrap();
        let wanted = HashMap::from([("symbol.ttf", ()), ("unifont.otf", ())]);
        let found = scan(vec![root.join("missing"), root.clone()], &wanted);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found["symbol.ttf"].ends_with("Symbol.TTF"));
    }

    #[test]
    fn candidate_names_are_lower_case() {
        for f in [SystemFont::Symbol, SystemFont::Dingbats, SystemFont::Cjk(Ordering::Gb1, Family::Sans), SystemFont::Fallback(3)] {
            assert!(candidates(f).iter().all(|c| c.0 == c.0.to_lowercase()));
        }
    }
}
