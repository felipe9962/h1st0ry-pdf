#!/usr/bin/env python3
"""
Generate small freely-licensed CFF and Type 1 subset test fonts and fontTools
RecordingPen oracle files under tests/data/.

Usage (on NixOS with nixpkgs fonttools & t1utils):
    python3 tests/generate_oracle.py \
        --source-sans /path/to/SourceSans3-Regular.otf \
        --source-han-sans /path/to/SourceHanSans.ttc \
        --gs-fonts /path/to/ghostscript-fonts/share/fonts \
        --t1utils-bin /path/to/t1utils/bin
"""

import argparse
import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

from fontTools.pens.recordingPen import DecomposingRecordingPen
from fontTools.subset import Options, Subsetter
from fontTools.t1Lib import T1Font
from fontTools.ttLib import TTFont


def fmt_num(v):
    f = float(v)
    if f == 0.0:
        return "0"
    if f.is_integer() and abs(f) < 1e12:
        return str(int(f))
    return f"{f:.6g}"


def concat_matrix(a, b):
    a0, a1, a2, a3, a4, a5 = [float(x) for x in a]
    b0, b1, b2, b3, b4, b5 = [float(x) for x in b]
    return [
        a0 * b0 + a1 * b2,
        a0 * b1 + a1 * b3,
        a2 * b0 + a3 * b2,
        a2 * b1 + a3 * b3,
        a4 * b0 + a5 * b2 + b4,
        a4 * b1 + a5 * b3 + b5,
    ]


def write_pen_ops(out, ops):
    for op, args in ops:
        if op == "moveTo":
            (x, y) = args[0]
            out.append(f"M {fmt_num(x)} {fmt_num(y)}")
        elif op == "lineTo":
            (x, y) = args[0]
            out.append(f"L {fmt_num(x)} {fmt_num(y)}")
        elif op == "curveTo":
            (x1, y1), (x2, y2), (x3, y3) = args
            out.append(
                f"C {fmt_num(x1)} {fmt_num(y1)} {fmt_num(x2)} {fmt_num(y2)} {fmt_num(x3)} {fmt_num(y3)}"
            )
        elif op in ("closePath", "endPath"):
            out.append("Z")
        else:
            raise ValueError(f"Unexpected RecordingPen op: {op} {args}")


def generate_cff_subset_and_oracle(
    otf_path: Path,
    font_number: int | None,
    unicodes: list[int],
    extra_glyphs: list[str],
    out_cff: Path,
    out_oracle: Path,
    out_license: Path | None = None,
):
    tt = TTFont(str(otf_path), fontNumber=font_number if font_number is not None else -1)

    if out_license is not None and not out_license.exists():
        # Extract SIL OFL license text from name table ID 13
        lic = tt["name"].getDebugName(13)
        if lic:
            out_license.write_text(lic.strip() + "\n", encoding="utf-8")

    opts = Options()
    opts.desubroutinize = False
    opts.notdef_outline = True
    opts.retain_gids = False
    opts.glyph_names = True
    opts.drop_tables = []
    subsetter = Subsetter(options=opts)
    subsetter.populate(unicodes=unicodes, glyphs=extra_glyphs)
    subsetter.subset(tt)

    # Save subset OTF to temp file and reload so CFF binary is cleanly serialized
    with tempfile.NamedTemporaryFile(suffix=".otf", delete=False) as tf:
        tmp_otf = Path(tf.name)
    try:
        tt.save(str(tmp_otf))
        sub = TTFont(str(tmp_otf))
        cff_bytes = sub.getTableData("CFF ")
        out_cff.write_bytes(cff_bytes)

        cff = sub["CFF "].cff
        td = cff.topDictIndex[0]
        is_cid = hasattr(td, "ROS")
        top_mat = list(getattr(td, "FontMatrix", [0.001, 0, 0, 0.001, 0, 0]))
        charset = td.charset
        cs_index = td.CharStrings.charStringsIndex

        lines = [
            f"# CFF oracle for {out_cff.name}",
            "MATRIX " + " ".join(fmt_num(x) for x in top_mat),
            f"CID {1 if is_cid else 0}",
            f"NUM_GLYPHS {len(charset)}",
        ]

        # Built-in CFF Encoding (for non-CID fonts)
        if not is_cid:
            enc = td.Encoding
            if enc == "StandardEncoding":
                from fontTools.encodings.StandardEncoding import StandardEncoding
                enc_list = StandardEncoding
            elif isinstance(enc, list):
                enc_list = enc
            else:
                enc_list = []
            name_to_gid = {g: i for i, g in enumerate(charset)}
            for code, gname in enumerate(enc_list):
                if gname != ".notdef" and gname in name_to_gid:
                    lines.append(f"ENCODING {code} {name_to_gid[gname]}")

        # Build glyph set for DecomposingRecordingPen (in case of CFF seac)
        glyph_set = sub.getGlyphSet()

        for gid, gname in enumerate(charset):
            cs = cs_index[gid]
            pen = DecomposingRecordingPen(glyph_set)
            cs.draw(pen)
            width = cs.width
            if is_cid:
                cid = 0 if gid == 0 else int(gname[3:]) if gname.startswith("cid") else -1
                fd_idx = td.FDSelect[gid]
                fd = td.FDArray[fd_idx]
                fd_mat = getattr(fd, "FontMatrix", None)
                eff_mat = concat_matrix(fd_mat, top_mat) if fd_mat is not None else top_mat
                name_field = "-"
                cid_field = str(cid)
            else:
                eff_mat = top_mat
                name_field = gname
                cid_field = "-"

            w_field = "-" if width is None else fmt_num(width)
            mat_str = " ".join(fmt_num(x) for x in eff_mat)
            lines.append(f"GLYPH {gid} {name_field} {cid_field} {w_field} {mat_str}")
            write_pen_ops(lines, pen.value)
            lines.append("ENDGLYPH")

        out_oracle.write_text("\n".join(lines) + "\n", encoding="utf-8")
        print(
            f"Wrote {out_cff.name} ({len(cff_bytes)} bytes, {len(charset)} glyphs, CID={is_cid})"
        )
    finally:
        tmp_otf.unlink(missing_ok=True)


def subset_type1_via_t1utils(
    src_path: Path,
    keep_glyphs: set[str],
    out_path: Path,
    as_pfb: bool,
    t1utils_bin: Path,
):
    """Disassemble a Type 1 font with t1disasm, keep selected glyphs (and all subrs they call),
    and reassemble with t1asm."""
    t1disasm = str(t1utils_bin / "t1disasm")
    t1asm = str(t1utils_bin / "t1asm")

    dis = subprocess.check_output([t1disasm, str(src_path)], text=True)

    # Split out /CharStrings block and filter glyph definitions
    cs_start_re = re.compile(r"^([^\n]*?/CharStrings\s+\d+\s+dict\s+dup\s+begin[ \t]*\n)", re.M)
    m = cs_start_re.search(dis)
    if not m:
        raise RuntimeError(f"Could not find /CharStrings in {src_path}")

    prefix = dis[: m.start()]
    # Preserve everything before `/CharStrings` (e.g. `2 index `)
    before_cs = m.group(1).split("/CharStrings", 1)[0]
    rest = dis[m.end() :]

    # Parse individual glyph definitions `/name { ... } ND` (or `}ND` / `|-`)
    glyph_re = re.compile(r"^/(\S+)\s*\{.*?\n\t\}\s*(?:ND|\|-)[ \t]*\n", re.M | re.S)
    end_marker_re = re.compile(r"^end(?:\s|$)", re.M)
    end_m = end_marker_re.search(rest)
    if not end_m:
        raise RuntimeError(f"Could not find CharStrings end in {src_path}")

    cs_body = rest[: end_m.start()]
    suffix = rest[end_m.start() :]

    kept_blocks = []
    kept_names = set()
    for gm in glyph_re.finditer(cs_body):
        gname = gm.group(1)
        if gname in keep_glyphs:
            kept_blocks.append(gm.group(0))
            kept_names.add(gname)

    new_cs_header = f"{before_cs}/CharStrings {len(kept_blocks)} dict dup begin\n"
    new_dis = prefix + new_cs_header + "".join(kept_blocks) + suffix

    cmd = [t1asm, "-b"] if as_pfb else [t1asm, "-a"]
    asm_bytes = subprocess.check_output(cmd, input=new_dis.encode("latin-1"))
    out_path.write_bytes(asm_bytes)
    print(f"Wrote {out_path.name} ({len(asm_bytes)} bytes, {len(kept_names)} glyphs)")


def generate_type1_oracle(t1_path: Path, out_oracle: Path):
    t1 = T1Font(str(t1_path))
    t1.parse()
    font = t1.font
    matrix = font.get("FontMatrix", [0.001, 0, 0, 0.001, 0, 0])
    enc = font.get("Encoding", "StandardEncoding")
    cs = font["CharStrings"]
    gs = t1.getGlyphSet()

    lines = [
        f"# Type 1 oracle for {t1_path.name}",
        "MATRIX " + " ".join(fmt_num(x) for x in matrix),
    ]

    if enc == "StandardEncoding":
        from fontTools.encodings.StandardEncoding import StandardEncoding
        enc_list = StandardEncoding
    else:
        enc_list = enc

    for code, gname in enumerate(enc_list):
        if gname and gname != ".notdef":
            lines.append(f"ENCODING {code} {gname}")

    for gname in sorted(cs.keys()):
        gcs = cs[gname]
        gcs.decompile()
        # Extract width from hsbw / sbw
        width = None
        prog = gcs.program
        for i, tok in enumerate(prog):
            if tok == "hsbw" and i >= 2:
                width = prog[i - 1]
                break
            if tok == "sbw" and i >= 4:
                width = prog[i - 2]
                break
        w_field = "-" if width is None else fmt_num(width)
        lines.append(f"GLYPH {gname} {w_field}")
        pen = DecomposingRecordingPen(gs)
        gs[gname].draw(pen)
        write_pen_ops(lines, pen.value)
        lines.append("ENDGLYPH")

    out_oracle.write_text("\n".join(lines) + "\n", encoding="utf-8")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--source-sans", required=True, type=Path)
    p.add_argument("--source-han-sans", required=True, type=Path)
    p.add_argument("--gs-fonts", required=True, type=Path)
    p.add_argument("--t1utils-bin", required=True, type=Path)
    args = p.parse_args()

    data_dir = Path(__file__).resolve().parent / "data"
    data_dir.mkdir(parents=True, exist_ok=True)

    # 1. Name-keyed CFF: Source Sans 3 Regular subset (~55 glyphs)
    latin_chars = (
        " !\"#$%&'()*+,-./0123456789:;?@ABCDEFGHIKLMNOPRSTUVWXYZ"
        "abcdefghiklmnopqrstuvwxyz{}~"
        "\u00C1\u00E9\u00C7\u00DF\u2014\u20AC"
    )
    generate_cff_subset_and_oracle(
        otf_path=args.source_sans,
        font_number=None,
        unicodes=[ord(c) for c in latin_chars],
        extra_glyphs=["fi", "fl"],
        out_cff=data_dir / "source_sans_subset.cff",
        out_oracle=data_dir / "source_sans_subset.oracle.txt",
        out_license=data_dir / "LICENSE-OFL-1.1.txt",
    )

    # 2. CID-keyed CFF: Source Han Sans font 0 subset (~45 glyphs spanning multiple FDs:
    #    Latin/Alphabetic, CJK ideographs, Hiragana, Katakana, Hangul, CJK punctuation)
    cid_chars = (
        " 01239ABGMSabegm&@"
        "\u4E00\u4E2D\u6587\u6C38\u9F8D\u5B57\u6F22\u8A9E\u672C\u96FB"
        "\u3042\u3044\u3046\u3048\u304A\u30A2\u30AB\u30B5\u30BF"
        "\uAC00\uD55C\uAE00\u3001\u3002\u300C\u300D"
    )
    generate_cff_subset_and_oracle(
        otf_path=args.source_han_sans,
        font_number=0,
        unicodes=[ord(c) for c in cid_chars],
        extra_glyphs=[],
        out_cff=data_dir / "source_han_sans_cid_subset.cff",
        out_oracle=data_dir / "source_han_sans_cid_subset.oracle.txt",
    )

    # 3. Type 1 PFB: URW Gothic L Demi Oblique (a010035l.pfb)
    #    Includes StandardEncoding, Flex (braceleft/braceright), Hint Replacement (percent/S/eight),
    #    and seac composites (uni0400 = E + grave, afii10017 = A + space, etc.)
    t1_gothic_glyphs = {
        ".notdef",
        "space",
        "exclam",
        "percent",
        "ampersand",
        "parenleft",
        "parenright",
        "zero",
        "two",
        "three",
        "eight",
        "question",
        "at",
        "A",
        "B",
        "C",
        "E",
        "G",
        "M",
        "O",
        "Q",
        "R",
        "S",
        "W",
        "a",
        "b",
        "e",
        "g",
        "m",
        "o",
        "s",
        "w",
        "braceleft",
        "braceright",
        "grave",
        "acute",
        "dieresis",
        "Aacute",
        "eacute",
        "Ccedilla",
        "germandbls",
        "uni0400",
        "afii10017",
    }
    subset_type1_via_t1utils(
        src_path=args.gs_fonts / "a010035l.pfb",
        keep_glyphs=t1_gothic_glyphs,
        out_path=data_dir / "urw_gothic_subset.pfb",
        as_pfb=True,
        t1utils_bin=args.t1utils_bin,
    )
    generate_type1_oracle(
        t1_path=data_dir / "urw_gothic_subset.pfb",
        out_oracle=data_dir / "urw_gothic_subset.oracle.txt",
    )

    # 4. Type 1 PFA: URW Standard Symbols L (s050000l.pfb -> assembled as ASCII hex PFA)
    #    Includes custom `dup N /name put` /Encoding, Greek letters, and math symbols
    t1_symbol_glyphs = {
        ".notdef",
        "space",
        "exclam",
        "universal",
        "existential",
        "percent",
        "ampersand",
        "suchthat",
        "plus",
        "minus",
        "equal",
        "Alpha",
        "Beta",
        "Gamma",
        "Delta",
        "Theta",
        "Lambda",
        "Pi",
        "Sigma",
        "Phi",
        "Psi",
        "Omega",
        "alpha",
        "beta",
        "gamma",
        "delta",
        "epsilon",
        "theta",
        "lambda",
        "mu",
        "pi",
        "sigma",
        "phi",
        "omega",
        "infinity",
        "integral",
        "summation",
        "radical",
        "approxequal",
        "notequal",
        "lessequal",
        "greaterequal",
    }
    subset_type1_via_t1utils(
        src_path=args.gs_fonts / "s050000l.pfb",
        keep_glyphs=t1_symbol_glyphs,
        out_path=data_dir / "urw_symbol_subset.pfa",
        as_pfb=False,
        t1utils_bin=args.t1utils_bin,
    )
    generate_type1_oracle(
        t1_path=data_dir / "urw_symbol_subset.pfa",
        out_oracle=data_dir / "urw_symbol_subset.oracle.txt",
    )

    # Copy GPL v2 license for URW Ghostscript fonts
    gpl_src = args.gs_fonts / "COPYING"
    if gpl_src.exists():
        shutil.copyfile(gpl_src, data_dir / "LICENSE-GPL-2.0.txt")


if __name__ == "__main__":
    main()
