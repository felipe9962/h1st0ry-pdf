#!/usr/bin/env python3
"""Generates crates/h1-font/src/data.rs: the standard PDF encodings and the Adobe Glyph List.

Sources (all plain data, no Ghostscript files):
  - Adobe Glyph List (glyphlist.txt, zapfdingbats.txt, aglfn.txt; BSD-3-Clause):
    https://github.com/adobe-type-tools/agl-aglfn
  - Unicode Consortium vendor mapping tables (stdenc.txt, symbol.txt, zdingbat.txt,
    APPLE/ROMAN.TXT, MICSFT/WINDOWS/CP1252.TXT):
    https://www.unicode.org/Public/MAPPINGS/VENDORS/
  - ISO 32000-1, Annex D (PDF-specific rules for WinAnsiEncoding, MacRomanEncoding,
    ZapfDingbats, and the MacExpertEncoding table in Annex D.4).

Usage:
  python3 -I tools/gen_fontdata.py [--offline] SRC_DIR > crates/h1-font/src/data.rs

Missing files are downloaded into SRC_DIR unless --offline is given.
"""
import os
import re
import sys
import urllib.request

AGL_BASE = "https://raw.githubusercontent.com/adobe-type-tools/agl-aglfn/master"
UNI_BASE = "https://www.unicode.org/Public/MAPPINGS/VENDORS"

SOURCES = {
    "glyphlist.txt": f"{AGL_BASE}/glyphlist.txt",
    "zapfdingbats.txt": f"{AGL_BASE}/zapfdingbats.txt",
    "aglfn.txt": f"{AGL_BASE}/aglfn.txt",
    "stdenc.txt": f"{UNI_BASE}/ADOBE/stdenc.txt",
    "symbol.txt": f"{UNI_BASE}/ADOBE/symbol.txt",
    "zdingbat.txt": f"{UNI_BASE}/ADOBE/zdingbat.txt",
    "macroman.txt": f"{UNI_BASE}/APPLE/ROMAN.TXT",
    "cp1252.txt": f"{UNI_BASE}/MICSFT/WINDOWS/CP1252.TXT",
}

MAX_DOWNLOAD_BYTES = 2 << 20
NAME_RE = re.compile(r"^[A-Za-z0-9]+$")
HEX_RE = re.compile(r"^[0-9A-Fa-f]{4,6}$")

# ISO 32000-1, Annex D.2 & Table 115: Mac OS Roman codes omitted from PDF MacRomanEncoding.
MAC_ROMAN_OMITTED = {
    0xAD, 0xB0, 0xB2, 0xB3, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xBD, 0xC3, 0xC5, 0xC6, 0xD7, 0xF0,
}

# ISO 32000-1, Annex D.4: MacExpertEncoding code -> glyph name (facts from the PDF specification).
MAC_EXPERT_ANNEX_D4 = {
    0x20: "space", 0x21: "exclamsmall", 0x22: "Hungarumlautsmall", 0x23: "centoldstyle", 0x24: "dollaroldstyle", 0x25: "dollarsuperior",
    0x26: "ampersandsmall", 0x27: "Acutesmall", 0x28: "parenleftsuperior", 0x29: "parenrightsuperior", 0x2A: "twodotenleader", 0x2B: "onedotenleader",
    0x2C: "comma", 0x2D: "hyphen", 0x2E: "period", 0x2F: "fraction", 0x30: "zerooldstyle", 0x31: "oneoldstyle",
    0x32: "twooldstyle", 0x33: "threeoldstyle", 0x34: "fouroldstyle", 0x35: "fiveoldstyle", 0x36: "sixoldstyle", 0x37: "sevenoldstyle",
    0x38: "eightoldstyle", 0x39: "nineoldstyle", 0x3A: "colon", 0x3B: "semicolon", 0x3D: "threequartersemdash", 0x3F: "questionsmall",
    0x44: "Ethsmall", 0x47: "onequarter", 0x48: "onehalf", 0x49: "threequarters", 0x4A: "oneeighth", 0x4B: "threeeighths",
    0x4C: "fiveeighths", 0x4D: "seveneighths", 0x4E: "onethird", 0x4F: "twothirds", 0x56: "ff", 0x57: "fi",
    0x58: "fl", 0x59: "ffi", 0x5A: "ffl", 0x5B: "parenleftinferior", 0x5D: "parenrightinferior", 0x5E: "Circumflexsmall",
    0x5F: "hypheninferior", 0x60: "Gravesmall", 0x61: "Asmall", 0x62: "Bsmall", 0x63: "Csmall", 0x64: "Dsmall",
    0x65: "Esmall", 0x66: "Fsmall", 0x67: "Gsmall", 0x68: "Hsmall", 0x69: "Ismall", 0x6A: "Jsmall",
    0x6B: "Ksmall", 0x6C: "Lsmall", 0x6D: "Msmall", 0x6E: "Nsmall", 0x6F: "Osmall", 0x70: "Psmall",
    0x71: "Qsmall", 0x72: "Rsmall", 0x73: "Ssmall", 0x74: "Tsmall", 0x75: "Usmall", 0x76: "Vsmall",
    0x77: "Wsmall", 0x78: "Xsmall", 0x79: "Ysmall", 0x7A: "Zsmall", 0x7B: "colonmonetary", 0x7C: "onefitted",
    0x7D: "rupiah", 0x7E: "Tildesmall", 0x81: "asuperior", 0x82: "centsuperior", 0x87: "Aacutesmall", 0x88: "Agravesmall",
    0x89: "Acircumflexsmall", 0x8A: "Adieresissmall", 0x8B: "Atildesmall", 0x8C: "Aringsmall", 0x8D: "Ccedillasmall", 0x8E: "Eacutesmall",
    0x8F: "Egravesmall", 0x90: "Ecircumflexsmall", 0x91: "Edieresissmall", 0x92: "Iacutesmall", 0x93: "Igravesmall", 0x94: "Icircumflexsmall",
    0x95: "Idieresissmall", 0x96: "Ntildesmall", 0x97: "Oacutesmall", 0x98: "Ogravesmall", 0x99: "Ocircumflexsmall", 0x9A: "Odieresissmall",
    0x9B: "Otildesmall", 0x9C: "Uacutesmall", 0x9D: "Ugravesmall", 0x9E: "Ucircumflexsmall", 0x9F: "Udieresissmall", 0xA1: "eightsuperior",
    0xA2: "fourinferior", 0xA3: "threeinferior", 0xA4: "sixinferior", 0xA5: "eightinferior", 0xA6: "seveninferior", 0xA7: "Scaronsmall",
    0xA9: "centinferior", 0xAA: "twoinferior", 0xAC: "Dieresissmall", 0xAE: "Caronsmall", 0xAF: "osuperior", 0xB0: "fiveinferior",
    0xB2: "commainferior", 0xB3: "periodinferior", 0xB4: "Yacutesmall", 0xB6: "dollarinferior", 0xB9: "Thornsmall", 0xBB: "nineinferior",
    0xBC: "zeroinferior", 0xBD: "Zcaronsmall", 0xBE: "AEsmall", 0xBF: "Oslashsmall", 0xC0: "questiondownsmall", 0xC1: "oneinferior",
    0xC2: "Lslashsmall", 0xC9: "Cedillasmall", 0xCF: "OEsmall", 0xD0: "figuredash", 0xD1: "hyphensuperior", 0xD6: "exclamdownsmall",
    0xD8: "Ydieresissmall", 0xDA: "onesuperior", 0xDB: "twosuperior", 0xDC: "threesuperior", 0xDD: "foursuperior", 0xDE: "fivesuperior",
    0xDF: "sixsuperior", 0xE0: "sevensuperior", 0xE1: "ninesuperior", 0xE2: "zerosuperior", 0xE4: "esuperior", 0xE5: "rsuperior",
    0xE6: "tsuperior", 0xE9: "isuperior", 0xEA: "ssuperior", 0xEB: "dsuperior", 0xF1: "lsuperior", 0xF2: "Ogoneksmall",
    0xF3: "Brevesmall", 0xF4: "Macronsmall", 0xF5: "bsuperior", 0xF6: "nsuperior", 0xF7: "msuperior", 0xF8: "commasuperior",
    0xF9: "periodsuperior", 0xFA: "Dotaccentsmall", 0xFB: "Ringsmall",
}


def ensure_sources(src_dir, offline):
    if not offline:
        os.makedirs(src_dir, exist_ok=True)
    for fname, url in SOURCES.items():
        path = os.path.join(src_dir, fname)
        if os.path.exists(path):
            continue
        if offline:
            raise SystemExit(f"missing {path} (run without --offline to download)")
        print(f"downloading {url} -> {path}", file=sys.stderr)
        req = urllib.request.Request(url, headers={"User-Agent": "h1st0ry-pdf-gen_fontdata"})
        with urllib.request.urlopen(req, timeout=30) as resp:
            data = resp.read(MAX_DOWNLOAD_BYTES + 1)
        if len(data) > MAX_DOWNLOAD_BYTES:
            raise SystemExit(f"{url}: response exceeds {MAX_DOWNLOAD_BYTES} bytes")
        tmp = path + ".part"
        with open(tmp, "wb") as f:
            f.write(data)
        os.replace(tmp, path)


def check_name(name, where):
    if not NAME_RE.match(name):
        raise ValueError(f"{where}: unexpected glyph name {name!r}")
    return name


def parse_agl(path):
    """Reads Adobe glyphlist.txt or zapfdingbats.txt, keeping single-codepoint mappings."""
    out = {}
    with open(path, encoding="ascii") as f:
        for lineno, raw in enumerate(f, 1):
            line = raw.strip()
            if not line or line.startswith("#"):
                continue
            parts = line.split(";")
            if len(parts) != 2:
                raise ValueError(f"{path}:{lineno}: expected 2 fields")
            name, codes = parts[0].strip(), parts[1].strip()
            check_name(name, f"{path}:{lineno}")
            if " " in codes:
                continue
            if not HEX_RE.match(codes):
                raise ValueError(f"{path}:{lineno}: bad code point {codes!r}")
            out[name] = int(codes, 16)
    return out


def parse_aglfn(path):
    """Reads Adobe aglfn.txt -> {code_point: canonical_glyph_name}."""
    out = {}
    with open(path, encoding="ascii") as f:
        for lineno, raw in enumerate(f, 1):
            line = raw.strip()
            if not line or line.startswith("#"):
                continue
            parts = line.split(";")
            if len(parts) != 3:
                raise ValueError(f"{path}:{lineno}: expected 3 fields")
            code_hex, name = parts[0].strip(), parts[1].strip()
            if not HEX_RE.match(code_hex):
                raise ValueError(f"{path}:{lineno}: bad code point {code_hex!r}")
            check_name(name, f"{path}:{lineno}")
            out[int(code_hex, 16)] = name
    return out


def unicode_to_name_map(agl, aglfn):
    """Maps Unicode scalar values to PostScript glyph names, preferring AGLFN and non-afii names."""
    u2name = {}
    for name, cp in sorted(agl.items()):
        cur = u2name.get(cp)
        if cur is None or (cur.startswith("afii") and not name.startswith("afii")):
            u2name[cp] = name
    u2name.update(aglfn)
    return u2name


def parse_adobe_vendor_encoding(path, skip_cus=False):
    """Reads Unicode Consortium ADOBE/{stdenc,symbol,zdingbat}.txt (PostScript name in field 4)."""
    names = [""] * 256
    with open(path, encoding="ascii") as f:
        for lineno, raw in enumerate(f, 1):
            line = raw.strip()
            if not line or line.startswith("#"):
                continue
            fields = line.split("\t")
            if len(fields) < 4:
                raise ValueError(f"{path}:{lineno}: expected 4 tab-separated fields")
            code = int(fields[1].strip(), 16)
            if not (0 <= code < 256):
                raise ValueError(f"{path}:{lineno}: code out of range {code:#x}")
            ps_field = fields[3].lstrip("#").strip()
            if skip_cus and "(CUS)" in ps_field:
                continue
            ps_name = check_name(ps_field.split()[0], f"{path}:{lineno}")
            if names[code] and names[code] != ps_name:
                raise ValueError(f"{path}:{lineno}: conflicting names for {code:#x}: {names[code]} vs {ps_name}")
            names[code] = ps_name
    return names


def parse_vendor_codepage(path):
    """Reads Unicode Consortium 2-column code -> Unicode tables (CP1252.TXT, APPLE/ROMAN.TXT)."""
    out = {}
    with open(path, encoding="ascii") as f:
        for lineno, raw in enumerate(f, 1):
            line = raw.split("#", 1)[0].strip()
            if not line:
                continue
            cols = line.split()
            if len(cols) < 2:
                continue
            code = int(cols[0], 16)
            cp = int(cols[1], 16)
            if not (0 <= code < 256):
                raise ValueError(f"{path}:{lineno}: code out of range {code:#x}")
            out[code] = cp
    return out


def build_win_ansi(cp1252, u2name):
    """ISO 32000-1, Annex D.2 WinAnsiEncoding from CP1252 plus PDF Annex D.2 notes 3, 5 and 6."""
    names = [""] * 256
    for code in range(0x20, 0x100):
        if code == 0xA0:
            # Annex D.2, note 6: octal 240 maps to space.
            names[code] = "space"
        elif code == 0xAD:
            # Annex D.2, note 5: octal 255 maps to hyphen.
            names[code] = "hyphen"
        elif code == 0x7F or code not in cp1252:
            # Annex D.2, note 3: unused codes above octal 040 map to bullet.
            names[code] = "bullet"
        else:
            names[code] = u2name[cp1252[code]]
    return names


def build_mac_roman(apple_roman, u2name):
    """ISO 32000-1, Annex D.2 MacRomanEncoding from Apple Roman plus PDF Annex D.2 notes 1 and 6."""
    names = [""] * 256
    for code in range(0x20, 0x100):
        if code == 0x7F or code in MAC_ROMAN_OMITTED:
            continue
        if code == 0xCA:
            # Annex D.2, note 6: octal 312 maps to space.
            names[code] = "space"
        elif code == 0xDB:
            # Annex D.2, note 1: octal 333 remains currency (changed to Euro in Mac OS 8.5).
            names[code] = "currency"
        else:
            names[code] = u2name[apple_roman[code]]
    return names


def build_mac_expert():
    names = [""] * 256
    for code, name in MAC_EXPERT_ANNEX_D4.items():
        names[code] = check_name(name, f"MAC_EXPERT_ANNEX_D4[{code:#x}]")
    return names


def main(argv):
    offline = False
    args = []
    for a in argv:
        if a == "--offline":
            offline = True
        else:
            args.append(a)
    if len(args) != 1:
        raise SystemExit("usage: python3 -I tools/gen_fontdata.py [--offline] SRC_DIR > crates/h1-font/src/data.rs")
    src_dir = args[0]
    ensure_sources(src_dir, offline)

    agl = parse_agl(os.path.join(src_dir, "glyphlist.txt"))
    dingbats = parse_agl(os.path.join(src_dir, "zapfdingbats.txt"))
    aglfn = parse_aglfn(os.path.join(src_dir, "aglfn.txt"))
    u2name = unicode_to_name_map(agl, aglfn)

    encs = {
        "StandardEncoding": parse_adobe_vendor_encoding(os.path.join(src_dir, "stdenc.txt")),
        "WinAnsiEncoding": build_win_ansi(parse_vendor_codepage(os.path.join(src_dir, "cp1252.txt")), u2name),
        "MacRomanEncoding": build_mac_roman(parse_vendor_codepage(os.path.join(src_dir, "macroman.txt")), u2name),
        "MacExpertEncoding": build_mac_expert(),
        "SymbolEncoding": parse_adobe_vendor_encoding(os.path.join(src_dir, "symbol.txt")),
        # ISO 32000-1, Annex D.6 omits the 14 NeXT/DPS Corporate Use Subarea codes (0x80..=0x8D).
        "DingbatsEncoding": parse_adobe_vendor_encoding(os.path.join(src_dir, "zdingbat.txt"), skip_cus=True),
    }

    print("//! Standard PDF encodings and the Adobe Glyph List. Generated by tools/gen_fontdata.py: do not edit.")
    print("//!")
    print("//! The glyph list is Adobe's (Adobe Glyph List 2.0 and zapfdingbats.txt, BSD 3-clause licence).")
    print()
    for rust, ename in (("STANDARD", "StandardEncoding"), ("WIN_ANSI", "WinAnsiEncoding"),
                        ("MAC_ROMAN", "MacRomanEncoding"), ("MAC_EXPERT", "MacExpertEncoding"),
                        ("SYMBOL", "SymbolEncoding"), ("ZAPF_DINGBATS", "DingbatsEncoding")):
        print(f"/// {ename}: glyph name per code; \"\" where the code is not defined.")
        print(f"pub static {rust}: [&str; 256] = [")
        names = encs[ename]
        for i in range(0, 256, 8):
            print("    " + " ".join('"%s",' % n for n in names[i:i + 8]))
        print("];")
        print()
    print("/// Adobe Glyph List: (glyph name, code point), sorted by name (byte order) for binary search.")
    items = sorted(agl.items(), key=lambda kv: kv[0].encode())
    print(f"pub static GLYPH_LIST: [(&str, u32); {len(items)}] = [")
    for n, c in items:
        print(f'    ("{n}", 0x{c:04X}),')
    print("];")
    print()
    print("/// ZapfDingbats glyph names: (name, code point), sorted by name (byte order).")
    items = sorted(dingbats.items(), key=lambda kv: kv[0].encode())
    print(f"pub static DINGBATS: [(&str, u32); {len(items)}] = [")
    for n, c in items:
        print(f'    ("{n}", 0x{c:04X}),')
    print("];")


if __name__ == "__main__":
    main(sys.argv[1:])
