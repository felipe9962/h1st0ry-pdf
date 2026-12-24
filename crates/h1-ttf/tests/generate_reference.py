#!/usr/bin/env python3
"""Generate small subsetted test fonts and compact fontTools reference dumps for h1-ttf.

Run with fontTools on PYTHONPATH, e.g.:
    nix --extra-experimental-features 'nix-command flakes' shell nixpkgs#python3Packages.fonttools ...
    # or PYTHONPATH=<fonttools-site-packages> python3 tests/generate_reference.py
"""

from __future__ import annotations

import glob
import os
import shutil
import struct
import sys
from pathlib import Path

from fontTools.pens.basePen import BasePen
from fontTools.subset import Options, Subsetter
from fontTools.ttLib import TTFont, newTable
from fontTools.ttLib.tables._c_m_a_p import CmapSubtable
from fontTools.ttLib.tables._g_l_y_f import Glyph

ROOT = Path(__file__).resolve().parent
DATA_DIR = ROOT / "data"

NOTO_PATH = Path(
    "/tmp/claude-1000/-home-felipe--t3-projects-h1st0ry-pdf/"
    "322b3390-4368-45b1-85b5-b54ad488e46b/scratchpad/arena/repo/fuentes/NotoSans-Regular.ttf"
)
NOTO_LICENSE = NOTO_PATH.parent / "OFL.txt"


def find_nix_file(pattern: str) -> Path:
    matches = sorted(glob.glob(pattern))
    if not matches:
        raise FileNotFoundError(f"Could not locate {pattern}")
    return Path(matches[0])


def subset_font(src: Path, dst: Path, glyphs: list[str], extra_drop: list[str] | None = None) -> TTFont:
    font = TTFont(str(src))
    opts = Options()
    opts.glyph_names = True
    opts.notdef_outline = True
    opts.notdef_glyph = True
    opts.recommended_glyphs = False
    opts.layout_closure = False
    opts.layout_features = []
    opts.hinting = False
    opts.legacy_kern = False
    opts.drop_tables += [
        "GSUB", "GPOS", "GDEF", "DSIG", "kern", "gasp", "FFTM", "prep", "fpgm", "cvt ",
        "VDMX", "hdmx", "LTSH", "PCLT", "STAT", "meta", "morx", "feat",
    ]
    if extra_drop:
        opts.drop_tables += extra_drop

    existing = set(font.getGlyphOrder())
    requested = [g for g in glyphs if g in existing]
    missing = [g for g in glyphs if g not in existing]
    if missing:
        print(f"Note: {src.name} missing requested glyphs: {missing}", file=sys.stderr)

    subsetter = Subsetter(options=opts)
    subsetter.populate(glyphs=requested)
    subsetter.subset(font)
    font.save(str(dst))
    return TTFont(str(dst))


class RecordingQuadPen(BasePen):
    """Collect explicit closed contour segments (M/L/Q/Z) from fontTools glyphSet.draw."""

    def __init__(self, glyph_set):
        super().__init__(glyph_set)
        self.contours: list[list[tuple]] = []
        self._cur_contour: list[tuple] = []
        self._start: tuple[float, float] | None = None
        self._cur: tuple[float, float] | None = None

    def _moveTo(self, p):
        self._cur_contour = [("M", float(p[0]), float(p[1]))]
        self._start = (float(p[0]), float(p[1]))
        self._cur = self._start

    def _lineTo(self, p):
        pt = (float(p[0]), float(p[1]))
        self._cur_contour.append(("L", pt[0], pt[1]))
        self._cur = pt

    def _qCurveToOne(self, c, p):
        cpt = (float(c[0]), float(c[1]))
        pt = (float(p[0]), float(p[1]))
        self._cur_contour.append(("Q", cpt[0], cpt[1], pt[0], pt[1]))
        self._cur = pt

    def _closePath(self):
        if self._start is not None and len(self._cur_contour) > 1:
            if self._cur != self._start:
                self._cur_contour.append(("L", self._start[0], self._start[1]))
            self._cur_contour.append(("Z",))
            self.contours.append(self._cur_contour)
        self._cur_contour = []
        self._start = None
        self._cur = None


def contours_from_glyf_coords(font: TTFont, gname: str) -> list[list[tuple]]:
    """Convert fontTools glyf.getCoordinates() output into explicit M/L/Q/Z segments.

    Using getCoordinates handles SCALED_COMPONENT_OFFSET and anchor point matching
    accurately in fontTools.
    """
    glyf = font["glyf"]
    g = glyf[gname]
    coords, end_pts, flags = g.getCoordinates(glyf)
    if not end_pts:
        return []

    contours: list[list[tuple]] = []
    start_idx = 0
    for end_idx in end_pts:
        pts = [(float(coords[i][0]), float(coords[i][1]), bool(flags[i] & 1)) for i in range(start_idx, end_idx + 1)]
        start_idx = end_idx + 1
        if len(pts) < 2:
            continue

        first = pts[0]
        last = pts[-1]
        if first[2]:
            start = (first[0], first[1])
            walk = pts[1:]
        elif last[2]:
            start = (last[0], last[1])
            walk = pts[:-1]
        else:
            start = ((last[0] + first[0]) * 0.5, (last[1] + first[1]) * 0.5)
            walk = pts

        ops: list[tuple] = [("M", start[0], start[1])]
        prev_off: tuple[float, float] | None = None
        cur = start

        for px, py, on_curve in walk:
            if on_curve:
                if prev_off is not None:
                    ops.append(("Q", prev_off[0], prev_off[1], px, py))
                    prev_off = None
                else:
                    ops.append(("L", px, py))
                cur = (px, py)
            else:
                if prev_off is not None:
                    mx = (prev_off[0] + px) * 0.5
                    my = (prev_off[1] + py) * 0.5
                    ops.append(("Q", prev_off[0], prev_off[1], mx, my))
                    cur = (mx, my)
                prev_off = (px, py)

        if prev_off is not None:
            ops.append(("Q", prev_off[0], prev_off[1], start[0], start[1]))
        elif cur != start:
            ops.append(("L", start[0], start[1]))
        ops.append(("Z",))
        contours.append(ops)

    return contours


def fmt_num(v: float) -> str:
    if v == int(v):
        return str(int(v))
    return f"{v:.6g}"


def canonical_edges(contour: list[tuple]) -> list[tuple]:
    """Turn an M/L/Q/Z contour into its sequence of directed edges for cross-checking."""
    edges = []
    cur = (contour[0][1], contour[0][2])
    for op in contour[1:]:
        if op[0] == "L":
            nxt = (op[1], op[2])
            edges.append(("L", round(cur[0], 3), round(cur[1], 3), round(nxt[0], 3), round(nxt[1], 3)))
            cur = nxt
        elif op[0] == "Q":
            nxt = (op[3], op[4])
            edges.append(("Q", round(cur[0], 3), round(cur[1], 3), round(op[1], 3), round(op[2], 3), round(nxt[0], 3), round(nxt[1], 3)))
            cur = nxt
    return edges


def contours_cyclically_equal(c1: list[tuple], c2: list[tuple]) -> bool:
    e1 = canonical_edges(c1)
    e2 = canonical_edges(c2)
    if len(e1) != len(e2):
        return False
    n = len(e1)
    for shift in range(n):
        if e1 == e2[shift:] + e2[:shift]:
            return True
    return False


def dump_reference(font: TTFont, out_path: Path, verify_draw_pen: bool = True) -> None:
    """Dump font metadata, metrics, cmap subtables, and per-glyph outlines to a compact text file."""
    order = font.getGlyphOrder()
    glyf = font["glyf"]
    hmtx = font["hmtx"]
    hhea = font["hhea"]
    head = font["head"]
    gs = font.getGlyphSet()

    lines: list[str] = []
    lines.append(
        f"FONT upem={head.unitsPerEm} num_glyphs={len(order)} "
        f"ascender={hhea.ascent} descender={hhea.descent}"
    )

    for st in font["cmap"].tables:
        lines.append(f"CMAP {st.platformID} {st.platEncID} {st.format}")
        for cp, gname in sorted(st.cmap.items()):
            gid = font.getGlyphID(gname)
            if gid != 0:
                lines.append(f"MAP {cp} {gid}")

    for gid, gname in enumerate(order):
        aw, lsb = hmtx[gname]
        g = glyf[gname]
        g.expand(glyf)
        if g.numberOfContours != 0:
            bbox_s = f"{g.xMin},{g.yMin},{g.xMax},{g.yMax}"
        else:
            bbox_s = "none"
        lines.append(f"GLYPH {gid} {gname} aw={aw} lsb={lsb} bbox={bbox_s}")

        contours = contours_from_glyf_coords(font, gname)

        # Cross-check against fontTools's own BasePen draw() whenever SCALED_COMPONENT_OFFSET
        # and point-matching aren't used (since BasePen's DecomposingPen ignores SCALED_COMPONENT_OFFSET).
        has_special_comp = g.isComposite() and any(
            (c.flags & 0x0800) or not (c.flags & 0x0002) for c in g.components
        )
        if verify_draw_pen and not has_special_comp:
            pen = RecordingQuadPen(gs)
            gs[gname].draw(pen)
            assert len(contours) == len(pen.contours), (
                f"{out_path.name} glyph {gname}: contour count mismatch "
                f"{len(contours)} vs {len(pen.contours)}"
            )
            for idx, (c_a, c_b) in enumerate(zip(contours, pen.contours)):
                assert contours_cyclically_equal(c_a, c_b), (
                    f"{out_path.name} glyph {gname} contour {idx} mismatch:\n  {c_a}\n  {c_b}"
                )

        for contour in contours:
            for op in contour:
                if op[0] == "M":
                    lines.append(f"M {fmt_num(op[1])} {fmt_num(op[2])}")
                elif op[0] == "L":
                    lines.append(f"L {fmt_num(op[1])} {fmt_num(op[2])}")
                elif op[0] == "Q":
                    lines.append(
                        f"Q {fmt_num(op[1])} {fmt_num(op[2])} {fmt_num(op[3])} {fmt_num(op[4])}"
                    )
                elif op[0] == "Z":
                    lines.append("Z")

    out_path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def build_xform_and_multicmap_font(dejavu_mono_bold: Path, out_ttf: Path) -> TTFont:
    """Create a small subset of DejaVuSansMono-Bold enriched with 2x2/scaled/point-match
    composite glyphs and all fontTools-writable cmap formats (0, 2, 4, 6, 12, 13) + symbol (3,0)."""
    base = subset_font(
        dejavu_mono_bold,
        out_ttf,
        ["space", "A", "B", "d", "o", "zero", "one", "dcaron", "dlLtcaron"],
    )

    order = list(base.getGlyphOrder())
    glyf = base["glyf"]
    hmtx = base["hmtx"]

    gid_A = base.getGlyphID("A")
    gid_o = base.getGlyphID("o")

    def add_composite(name: str, raw: bytes, aw: int, lsb: int):
        order.append(name)
        g = Glyph(raw)
        glyf[name] = g
        hmtx[name] = (aw, lsb)

    # 1. Uniform scale: 0.75 (12288) + offset (100, -50)
    raw_scale = struct.pack(
        ">hhhhhHHhhh",
        -1, 0, -50, 1000, 1200,
        0x0001 | 0x0002 | 0x0008 | 0x1000,
        gid_A, 100, -50, 12288,
    )
    add_composite("comp_scale", raw_scale, 1233, 40)

    # 2. 2x2 matrix (1.0, 0.25, -0.5, 0.75) + UNSCALED offset (200, 100)
    raw_2x2_unscaled = struct.pack(
        ">hhhhhHHhh4h",
        -1, -600, 0, 1500, 1500,
        0x0001 | 0x0002 | 0x0080 | 0x1000,
        gid_A, 200, 100, 16384, 4096, -8192, 12288,
    )
    add_composite("comp_2x2_unscaled", raw_2x2_unscaled, 1233, 0)

    # 3. 2x2 matrix (1.0, 0.25, -0.5, 0.75) + SCALED offset (200, 100)
    raw_2x2_scaled = struct.pack(
        ">hhhhhHHhh4h",
        -1, -600, 0, 1500, 1500,
        0x0001 | 0x0002 | 0x0080 | 0x0800,
        gid_A, 200, 100, 16384, 4096, -8192, 12288,
    )
    add_composite("comp_2x2_scaled", raw_2x2_scaled, 1233, 0)

    # 4. Anchor point matching: base A at (0,0), plus o scaled by 0.5 matching parent pt 0 to child pt 0
    raw_pt_match = struct.pack(
        ">hhhhhHHbbHHBBh",
        -1, 0, 0, 1500, 2000,
        0x0002 | 0x0020 | 0x1000,  # byte XY (0, 0), MORE_COMPONENTS
        gid_A, 0, 0,
        0x0008,  # byte point indices (!ARGS_ARE_XY_VALUES), WE_HAVE_A_SCALE
        gid_o, 0, 0, 8192,
    )
    add_composite("comp_pt_match", raw_pt_match, 1233, 50)

    base.setGlyphOrder(order)
    base["maxp"].numGlyphs = len(order)

    # Build a rich cmap table covering formats 0, 2, 4, 6, 12, 13 plus symbol (3, 0)
    cmap = newTable("cmap")
    cmap.tableVersion = 0
    cmap.tables = []

    def make_sub(fmt: int, pid: int, eid: int, mapping: dict[int, str]):
        st = CmapSubtable.newSubtable(fmt)
        st.platformID = pid
        st.platEncID = eid
        st.language = 0
        st.cmap = mapping
        cmap.tables.append(st)

    make_sub(0, 1, 0, {0x20: "space", 0x30: "zero", 0x31: "one", 0x41: "A", 0x42: "B", 0x64: "d", 0x6F: "o"})
    make_sub(2, 3, 2, {0x41: "A", 0x42: "B", 0x8140: "d", 0x8141: "o", 0x8260: "dcaron"})
    make_sub(
        4, 3, 1,
        {
            0x20: "space", 0x30: "zero", 0x31: "one", 0x41: "A", 0x42: "B",
            0x64: "d", 0x6F: "o", 0x010F: "dcaron",
            0xE001: "comp_scale", 0xE002: "comp_2x2_unscaled",
            0xE003: "comp_2x2_scaled", 0xE004: "comp_pt_match",
        },
    )
    make_sub(6, 1, 1, {0x41: "A", 0x42: "B", 0x64: "d"})
    make_sub(
        12, 3, 10,
        {
            0x20: "space", 0x30: "zero", 0x31: "one", 0x41: "A", 0x42: "B",
            0x64: "d", 0x6F: "o", 0x010F: "dcaron",
            0x1F600: "comp_2x2_unscaled", 0x1F601: "comp_2x2_scaled",
            0x1F602: "comp_pt_match", 0x1F603: "comp_scale",
        },
    )
    make_sub(13, 0, 6, {cp: "A" for cp in range(0x20000, 0x20006)})
    # Symbol subtable (3, 0): direct, 0xF000, 0xF100, 0xF200 ranges
    make_sub(4, 3, 0, {0x20: "space", 0xF041: "A", 0xF142: "B", 0xF230: "zero"})

    base["cmap"] = cmap
    # Ensure post 2.0 preserves custom glyph names
    base["post"].formatType = 2.0
    base["post"].extraNames = []
    base["post"].mapping = {}

    base.save(str(out_ttf))
    return TTFont(str(out_ttf))


def main() -> None:
    DATA_DIR.mkdir(parents=True, exist_ok=True)

    dejavu_sans = find_nix_file("/nix/store/*-dejavu-fonts-*/share/fonts/truetype/DejaVuSans.ttf")
    dejavu_mono_bold = find_nix_file(
        "/nix/store/*-dejavu-fonts-*/share/fonts/truetype/DejaVuSansMono-Bold.ttf"
    )
    liberation_serif = find_nix_file(
        "/nix/store/*-liberation-fonts-*/share/fonts/truetype/LiberationSerif-Regular.ttf"
    )
    liberation_license = find_nix_file(
        "/nix/store/*-liberation-fonts-*/share/doc/liberation-fonts-*/LICENSE"
    )

    # Copy licenses alongside test fonts
    shutil.copyfile(NOTO_LICENSE, DATA_DIR / "OFL-NotoSans.txt")
    shutil.copyfile(liberation_license, DATA_DIR / "LICENSE-Liberation.txt")
    dj_src = TTFont(str(dejavu_sans))
    dj_lic = ""
    for rec in dj_src["name"].names:
        if rec.nameID == 13 and rec.platformID == 3:
            dj_lic = rec.toUnicode()
            break
    (DATA_DIR / "LICENSE-DejaVu.txt").write_text(dj_lic + "\n", encoding="utf-8")

    # 1. DejaVuSans subset: ASCII, 1-pt contour ('u'), composites, nested composites,
    # off-curve start (uni0221), all-off-curve contour (uni035A), astral plane (u10300, u10301)
    dj = subset_font(
        dejavu_sans,
        DATA_DIR / "dejavu_sans_sub.ttf",
        [
            "space", "A", "B", "g", "o", "u", "zero", "eight",
            "Aacute", "eacute", "ntilde", "Aring", "uacute", "Ccedilla",
            "napostrophe", "Aringacute", "uni0221", "uni035A",
            "u10300", "u10301",
        ],
    )
    dump_reference(dj, DATA_DIR / "dejavu_sans_sub.ref.txt")

    # 2. NotoSans-Regular subset: ASCII, composites, Euro, astral plane
    noto = subset_font(
        NOTO_PATH,
        DATA_DIR / "noto_sans_sub.ttf",
        [
            "space", "A", "H", "S", "e", "m", "s", "zero", "nine", "Euro",
            "Aacute", "Egrave", "Ocircumflex", "udieresis", "Ccedilla", "ntilde",
            "Aring", "Oslash", "germandbls", "u10780", "u10781",
        ],
    )
    dump_reference(noto, DATA_DIR / "noto_sans_sub.ref.txt")

    # 3. LiberationSerif-Regular subset: serif outlines, composites, off-curve start (uni047C)
    lib = subset_font(
        liberation_serif,
        DATA_DIR / "liberation_serif_sub.ttf",
        [
            "space", "A", "Q", "R", "a", "f", "g", "zero", "five",
            "ampersand", "question", "Agrave", "Eacute", "Icircumflex",
            "Odieresis", "Uacute", "ccedilla", "ntilde", "uni047C",
        ],
    )
    dump_reference(lib, DATA_DIR / "liberation_serif_sub.ref.txt")

    # 4. DejaVuSansMono-Bold subset + 2x2 / scaled / unscaled / point-match composites + multi-cmap
    xform = build_xform_and_multicmap_font(dejavu_mono_bold, DATA_DIR / "dejavu_mono_xform.ttf")
    dump_reference(xform, DATA_DIR / "dejavu_mono_xform.ref.txt")

    for p in sorted(DATA_DIR.iterdir()):
        print(f"  {p.name:30s} {p.stat().st_size:7d} bytes")


if __name__ == "__main__":
    main()
