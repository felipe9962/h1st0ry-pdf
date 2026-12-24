#!/usr/bin/env python3
"""Generates crates/h1-font/src/data.rs: the standard PDF encodings and the Adobe Glyph List.

Input: a directory with PostScript encoding resources in the layout Ghostscript ships
(gs_std_e.ps, gs_il1_e.ps, gs_wan_e.ps, gs_mro_e.ps, gs_mex_e.ps, gs_sym_e.ps, gs_dbt_e.ps, gs_agl.ps).
Only the tables (plain facts from the PDF specification and Adobe's glyph list) are read.

  python3 tools/gen_fontdata.py RESOURCE_INIT_DIR > crates/h1-font/src/data.rs
"""
import re
import sys

src = sys.argv[1]
encs = {}


def tokens(name):
    out = []
    for line in open(f"{src}/{name}", encoding="latin-1"):
        line = line.split("%", 1)[0]
        out += line.split()
    return out


def encoding(fname, ename):
    t = tokens(fname)
    i = t.index("/" + ename) + 1
    names = []
    while i < len(t) and len(names) < 256:
        tok = t[i]
        if tok.startswith("/"):
            names.append(tok[1:])
            i += 1
        elif tok in encs and t[i + 3] == "getinterval":
            a, n = int(t[i + 1]), int(t[i + 2])
            names += encs[tok][a:a + n]
            i += 6
        else:
            break
    assert len(names) == 256, (ename, len(names))
    encs[ename] = names
    return names


encoding("gs_std_e.ps", "StandardEncoding")
encoding("gs_il1_e.ps", "ISOLatin1Encoding")
encoding("gs_wan_e.ps", "WinAnsiEncoding")
encoding("gs_mro_e.ps", "MacRomanEncoding")
encoding("gs_mex_e.ps", "MacExpertEncoding")
encoding("gs_sym_e.ps", "SymbolEncoding")
encoding("gs_dbt_e.ps", "DingbatsEncoding")

agl = {}
for m in re.finditer(r"^/(\S+)\s+16#([0-9A-Fa-f]+)\s*$", open(f"{src}/gs_agl.ps", encoding="latin-1").read(), re.M):
    agl[m.group(1)] = int(m.group(2), 16)

# ZapfDingbats glyph names (Adobe's zapfdingbats.txt): code point per name, by the font's own encoding order.
DINGBATS = {
    "a1": 0x2701, "a2": 0x2702, "a202": 0x2703, "a3": 0x2704, "a4": 0x260E, "a5": 0x2706, "a119": 0x2707,
    "a118": 0x2708, "a117": 0x2709, "a11": 0x261B, "a12": 0x261E, "a13": 0x270C, "a14": 0x270D, "a15": 0x270E,
    "a16": 0x270F, "a105": 0x2710, "a17": 0x2711, "a18": 0x2712, "a19": 0x2713, "a20": 0x2714, "a21": 0x2715,
    "a22": 0x2716, "a23": 0x2717, "a24": 0x2718, "a25": 0x2719, "a26": 0x271A, "a27": 0x271B, "a28": 0x271C,
    "a6": 0x271D, "a7": 0x271E, "a8": 0x271F, "a9": 0x2720, "a10": 0x2721, "a29": 0x2722, "a30": 0x2723,
    "a31": 0x2724, "a32": 0x2725, "a33": 0x2726, "a34": 0x2727, "a35": 0x2605, "a36": 0x2729, "a37": 0x272A,
    "a38": 0x272B, "a39": 0x272C, "a40": 0x272D, "a41": 0x272E, "a42": 0x272F, "a43": 0x2730, "a44": 0x2731,
    "a45": 0x2732, "a46": 0x2733, "a47": 0x2734, "a48": 0x2735, "a49": 0x2736, "a50": 0x2737, "a51": 0x2738,
    "a52": 0x2739, "a53": 0x273A, "a54": 0x273B, "a55": 0x273C, "a56": 0x273D, "a57": 0x273E, "a58": 0x273F,
    "a59": 0x2740, "a60": 0x2741, "a61": 0x2742, "a62": 0x2743, "a63": 0x2744, "a64": 0x2745, "a65": 0x2746,
    "a66": 0x2747, "a67": 0x2748, "a68": 0x2749, "a69": 0x274A, "a70": 0x274B, "a71": 0x25CF, "a72": 0x274D,
    "a73": 0x25A0, "a74": 0x274F, "a203": 0x2750, "a75": 0x2751, "a204": 0x2752, "a76": 0x25B2, "a77": 0x25BC,
    "a78": 0x25C6, "a79": 0x2756, "a81": 0x25D7, "a82": 0x2758, "a83": 0x2759, "a84": 0x275A, "a97": 0x275B,
    "a98": 0x275C, "a99": 0x275D, "a100": 0x275E, "a101": 0x2761, "a102": 0x2762, "a103": 0x2763,
    "a104": 0x2764, "a106": 0x2765, "a107": 0x2766, "a108": 0x2767, "a112": 0x2663, "a111": 0x2666,
    "a110": 0x2665, "a109": 0x2660, "a120": 0x2460, "a121": 0x2461, "a122": 0x2462, "a123": 0x2463,
    "a124": 0x2464, "a125": 0x2465, "a126": 0x2466, "a127": 0x2467, "a128": 0x2468, "a129": 0x2469,
    "a130": 0x2776, "a131": 0x2777, "a132": 0x2778, "a133": 0x2779, "a134": 0x277A, "a135": 0x277B,
    "a136": 0x277C, "a137": 0x277D, "a138": 0x277E, "a139": 0x277F, "a140": 0x2780, "a141": 0x2781,
    "a142": 0x2782, "a143": 0x2783, "a144": 0x2784, "a145": 0x2785, "a146": 0x2786, "a147": 0x2787,
    "a148": 0x2788, "a149": 0x2789, "a150": 0x278A, "a151": 0x278B, "a152": 0x278C, "a153": 0x278D,
    "a154": 0x278E, "a155": 0x278F, "a156": 0x2790, "a157": 0x2791, "a158": 0x2792, "a159": 0x2793,
    "a160": 0x2794, "a161": 0x2192, "a163": 0x2194, "a164": 0x2195, "a196": 0x2798, "a165": 0x2799,
    "a192": 0x279A, "a166": 0x279B, "a167": 0x279C, "a168": 0x279D, "a169": 0x279E, "a170": 0x279F,
    "a171": 0x27A0, "a172": 0x27A1, "a173": 0x27A2, "a162": 0x27A3, "a174": 0x27A4, "a175": 0x27A5,
    "a176": 0x27A6, "a177": 0x27A7, "a178": 0x27A8, "a179": 0x27A9, "a193": 0x27AA, "a180": 0x27AB,
    "a199": 0x27AC, "a181": 0x27AD, "a200": 0x27AE, "a182": 0x27AF, "a201": 0x27B1, "a183": 0x27B2,
    "a184": 0x27B3, "a197": 0x27B4, "a185": 0x27B5, "a194": 0x27B6, "a198": 0x27B7, "a186": 0x27B8,
    "a195": 0x27B9, "a187": 0x27BA, "a188": 0x27BB, "a189": 0x27BC, "a190": 0x27BD, "a191": 0x27BE,
    "a89": 0x2768, "a90": 0x2769, "a93": 0x276A, "a94": 0x276B, "a91": 0x276C, "a92": 0x276D, "a205": 0x276E,
    "a85": 0x276F, "a206": 0x2770, "a86": 0x2771, "a87": 0x2772, "a88": 0x2773, "a95": 0x2774, "a96": 0x2775,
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
        print("    " + " ".join('"%s",' % ("" if n == ".notdef" else n) for n in names[i:i + 8]))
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
items = sorted(DINGBATS.items(), key=lambda kv: kv[0].encode())
print(f"pub static DINGBATS: [(&str, u32); {len(items)}] = [")
for n, c in items:
    print(f'    ("{n}", 0x{c:04X}),')
print("];")
