#!/usr/bin/env python3
"""Packs the predefined CMaps of ISO 32000-1 table 118 into data/cmaps.bin.

usage: gen_cmaps.py <Adobe cmap-resources tree, e.g. .../share/poppler/cMap> <output file>

Input: the Adobe CMap resources (BSD-3-Clause, see data/LICENSE-CMAPS). Output format, all numbers
LEB128 varints unless noted:

  count, then per CMap: name length, name bytes, ordering (index into ORDERINGS), wmode,
  parent (0 = none, else index + 1 of an earlier CMap), body length, body bytes
  body: codespace count, { byte length, low, high }*, notdefrange list, cidrange list
  range list: for each code length 1..4: count, { low - previous high - 1, high - low,
  zigzag(cid - (previous cid + previous length)) }*
"""
import os
import re
import sys

ORDERINGS = ["Japan1", "GB1", "CNS1", "Korea1"]
NAMES = {
    "GB1": "GB-EUC-H GB-EUC-V GBpc-EUC-H GBpc-EUC-V GBK-EUC-H GBK-EUC-V GBKp-EUC-H GBKp-EUC-V "
           "GBK2K-H GBK2K-V UniGB-UTF16-H UniGB-UTF16-V UniGB-UCS2-H UniGB-UCS2-V",
    "CNS1": "B5pc-H B5pc-V HKscs-B5-H HKscs-B5-V ETen-B5-H ETen-B5-V ETenms-B5-H ETenms-B5-V "
            "CNS-EUC-H CNS-EUC-V UniCNS-UTF16-H UniCNS-UTF16-V UniCNS-UCS2-H UniCNS-UCS2-V",
    "Japan1": "83pv-RKSJ-H 90ms-RKSJ-H 90ms-RKSJ-V 90msp-RKSJ-H 90msp-RKSJ-V 90pv-RKSJ-H "
              "Add-RKSJ-H Add-RKSJ-V EUC-H EUC-V Ext-RKSJ-H Ext-RKSJ-V H V UniJIS-UTF16-H UniJIS-UTF16-V "
              "UniJIS-UCS2-H UniJIS-UCS2-V UniJIS-UCS2-HW-H UniJIS-UCS2-HW-V",
    "Korea1": "KSC-EUC-H KSC-EUC-V KSCms-UHC-H KSCms-UHC-V KSCms-UHC-HW-H KSCms-UHC-HW-V KSCpc-EUC-H "
              "UniKS-UTF16-H UniKS-UTF16-V UniKS-UCS2-H UniKS-UCS2-V",
}


def varint(n):
    out = bytearray()
    while n >= 0x80:
        out.append(n & 0x7F | 0x80)
        n >>= 7
    out.append(n)
    return bytes(out)


def zigzag(n):
    return varint(n * 2 if n >= 0 else -n * 2 - 1)


def section(text, op, fields):
    rows = []
    for block in re.findall(r"begin%s\b(.*?)end%s\b" % (op, op), text, re.S):
        toks = re.findall(r"<[0-9A-Fa-f]+>|\d+", block)
        assert len(toks) % fields == 0
        rows += [toks[i : i + fields] for i in range(0, len(toks), fields)]
    return rows


def code(tok):
    return len(tok) // 2 - 1, int(tok[1:-1], 16)


def pack_ranges(rows):
    out = b""
    for length in range(1, 5):
        rs = sorted((lo, hi, cid) for n, lo, hi, cid in rows if n == length)
        merged = []
        for lo, hi, cid in rs:
            if merged:
                assert lo > merged[-1][1], "overlap"
                a, b, c = merged[-1]
                if lo == b + 1 and cid == c + lo - a:
                    merged[-1] = (a, hi, c)
                    continue
            merged.append((lo, hi, cid))
        out += varint(len(merged))
        prev, expect = -1, 0
        for lo, hi, cid in merged:
            out += varint(lo - prev - 1) + varint(hi - lo) + zigzag(cid - expect)
            prev, expect = hi, cid + hi - lo + 1
    return out


def main():
    tree, output = sys.argv[1:]
    index, blob = {}, b""
    todo = [(o, n) for o in ORDERINGS for n in NAMES[o].split()]
    for ordering, name in todo:
        text = open(os.path.join(tree, "Adobe-" + ordering, name), encoding="latin-1").read()
        text = re.sub(r"%[^\n]*", "", text)
        parent = re.search(r"/(\S+)\s+usecmap", text)
        parent = index[parent.group(1)] + 1 if parent else 0
        wmode = int(re.search(r"/WMode\s+(\d)", text).group(1))
        spaces = [(*code(a), code(b)[1]) for a, b in section(text, "codespacerange", 2)]
        cid = [(*code(a), code(b)[1], int(c)) for a, b, c in section(text, "cidrange", 3)]
        cid += [(*code(a), code(a)[1], int(c)) for a, c in section(text, "cidchar", 2)]
        nd = [(*code(a), code(b)[1], int(c)) for a, b, c in section(text, "notdefrange", 3)]
        body = varint(len(spaces)) + b"".join(varint(n) + varint(lo) + varint(hi) for n, lo, hi in spaces)
        body += pack_ranges(nd) + pack_ranges(cid)
        index[name] = len(index)
        blob += varint(len(name)) + name.encode() + varint(ORDERINGS.index(ordering)) + varint(wmode)
        blob += varint(parent) + varint(len(body)) + body
        print(name, len(body), "parent", parent, "ranges", len(cid), file=sys.stderr)
    open(output, "wb").write(varint(len(index)) + blob)


main()
