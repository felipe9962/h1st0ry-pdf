#!/usr/bin/env python3
"""Generate the test vectors in ../data and their manifest.

The images are synthetic. They are encoded with OpenJPEG, JasPer and FFmpeg; streams with features
that none of them can write are assembled here from the packets of simpler ones. Every stream is
decoded with OpenJPEG:

* a lossless stream must give back the source image, which is then the expected result;
* the result for any other stream is what OpenJPEG makes of it.

What OpenJPEG does not output as coded (sYCC, CMYK and CIELab images) is checked on the bare
codestream.

Usage, in an environment with python3:

    nix shell nixpkgs#openjpeg nixpkgs#jasper nixpkgs#ffmpeg-headless -c python3 generate.py

Manifest lines hold: file, file with the expected samples (8 bits, interleaved, opacity last),
levels to discard, width, height, colour channels, opacity (none, straight, premultiplied), colour
space, largest difference allowed per sample.
"""

import struct
import subprocess
import tempfile
import zlib
from dataclasses import dataclass
from pathlib import Path

DATA = Path(__file__).resolve().parent.parent / "data"

SOC, SIZ, COD, COC, QCD, QCC = 0xFF4F, 0xFF51, 0xFF52, 0xFF53, 0xFF5C, 0xFF5D
RGN, POC, PPM, PPT, PLM, CRG = 0xFF5E, 0xFF5F, 0xFF60, 0xFF61, 0xFF57, 0xFF63
SOT, SOD, EOC = 0xFF90, 0xFF93, 0xFFD9
SOP, EPH = b"\xFF\x91", b"\xFF\x92"


# Images


@dataclass
class Plane:
    """Samples of a component; one sample for `dx` by `dy` points of the reference grid."""

    width: int
    height: int
    data: list
    bits: int = 8
    signed: bool = False
    dx: int = 1
    dy: int = 1

    def to_8_bits(self):
        low = -(1 << (self.bits - 1)) if self.signed else 0
        top = (1 << self.bits) - 1
        return [((v - low) * 255 + top // 2) // top for v in self.data]


def ceil_div(a, b):
    return -(-a // b)


def noise(seed):
    state = seed
    while True:
        state = (state * 1664525 + 1013904223) & 0xFFFFFFFF
        yield state >> 24


def rgb_planes(w, h, bits=8):
    """Smooth gradients, sharp edges, and texture with noise."""
    planes = ([], [], [])
    top = (1 << bits) - 1
    random = noise(0x12345678)
    for y in range(h):
        for x in range(w):
            n = next(random) & 0x1F
            if x < w // 3 and y < h // 2:
                pixel = (x * 255 // w, y * 255 // h, (x + y) * 127 // (w + h))
            elif y < h // 2:
                check = 220 if (x // 5 + y // 5) % 2 == 0 else 30
                pixel = (check, 255 - check, (x * 3 + y * 5) & 0xFF)
            else:
                pixel = (((x * 7 + y * 3) ^ (x >> 1)) & 0xFF, (x * 2 + y * 11 + n) & 0xFF, ((x ^ y) * 5 + n) & 0xFF)
            for plane, v in zip(planes, pixel):
                plane.append(v if bits == 8 else (v * top // 255) ^ (n if bits > 8 else 0))
    return [Plane(w, h, p, bits) for p in planes]


def gray_plane(w, h, bits=8, signed=False, dx=1, dy=1, seed=1):
    random = noise(0xDEADBEEF ^ seed)
    top = (1 << bits) - 1
    data = []
    for y in range(h):
        for x in range(w):
            if (x // 7 + y // 7) % 3 == 0:
                v = (x * top // max(w - 1, 1)) ^ (y & 3)
            else:
                v = x * (top // 50 + seed) + y * (top // 30 + 1) + (next(random) * top >> 10)
            data.append((v & top) - ((top + 1) // 2 if signed else 0))
    return Plane(w, h, data, bits, signed, dx, dy)


def render(planes, w, h, x0=0, y0=0, reduce=0):
    """The image as the decoder is expected to output it, opacity included."""
    scale = 1 << reduce
    left, top = ceil_div(x0, scale), ceil_div(y0, scale)
    right, bottom = ceil_div(x0 + w, scale), ceil_div(y0 + h, scale)
    out = bytearray((right - left) * (bottom - top) * len(planes))
    for c, p in enumerate(planes):
        samples = p.to_8_bits()
        px0, py0 = ceil_div(ceil_div(x0, p.dx), scale), ceil_div(ceil_div(y0, p.dy), scale)
        at = c
        for y in range(top, bottom):
            row = min(max(y // p.dy - py0, 0), p.height - 1) * p.width
            for x in range(left, right):
                out[at] = samples[row + min(max(x // p.dx - px0, 0), p.width - 1)]
                at += len(planes)
    return right - left, bottom - top, bytes(out)


# External programs


def run(*command):
    result = subprocess.run([str(c) for c in command], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if result.returncode != 0:
        raise RuntimeError(f"{command}\n{result.stdout.decode(errors='replace')}")


def raw_samples(planes):
    out = bytearray()
    for p in planes:
        size, mask = (1, 0xFF) if p.bits <= 8 else (2, 0xFFFF)
        for v in p.data:
            out += (v & mask).to_bytes(size, "big")
    return bytes(out)


class Tools:
    def __init__(self, tmp):
        self.tmp = Path(tmp)

    def opj(self, planes, w, h, *options, suffix=".j2k"):
        """Encode with OpenJPEG. All planes have the same depth."""
        source, out = self.tmp / "in.raw", self.tmp / f"out{suffix}"
        source.write_bytes(raw_samples(planes))
        sign = "s" if planes[0].signed else "u"
        sampling = ":".join(f"{p.dx}x{p.dy}" for p in planes)
        form = f"{w},{h},{len(planes)},{planes[0].bits},{sign}@{sampling}"
        if "-mct" not in options:
            options += ("-mct", "0")
        run("opj_compress", "-i", source, "-F", form, "-o", out, *options)
        return out.read_bytes()

    def opj_file(self, name, content, *options, suffix=".jp2"):
        """Encode an image file with OpenJPEG."""
        source, out = self.tmp / name, self.tmp / f"out{suffix}"
        source.write_bytes(content)
        run("opj_compress", "-i", source, "-o", out, *options)
        return out.read_bytes()

    def jasper(self, planes, w, h, *options, suffix=".jp2"):
        source, out = self.tmp / "in.pnm", self.tmp / f"out{suffix}"
        source.write_bytes(pnm(planes, w, h))
        flags = [f for o in options for f in ("--output-option", o)]
        kind = "jpc" if suffix == ".j2k" else "jp2"
        run("jasper", "--input", source, "--output", out, "--output-format", kind, *flags)
        return out.read_bytes()

    def ffmpeg(self, planes, w, h, pixel_format, *options, suffix=".j2k"):
        source, out = self.tmp / "in.yuv", self.tmp / f"out{suffix}"
        # Little-endian samples.
        size = 1 if planes[0].bits <= 8 else 2
        source.write_bytes(b"".join(v.to_bytes(size, "little") for p in planes for v in p.data))
        run("ffmpeg", "-y", "-f", "rawvideo", "-pix_fmt", pixel_format, "-s", f"{w}x{h}", "-i", source,
            "-c:v", "jpeg2000", "-format", suffix[1:], *options, "-frames:v", "1", "-update", "1", "-f", "image2", out)
        return out.read_bytes()

    def decode(self, stream, reduce=0, component=None):
        """Decode with OpenJPEG, to planes without sub-sampling information."""
        for old in self.tmp.glob("dec*"):
            old.unlink()
        source = self.tmp / ("dec.j2k" if stream[:2] == b"\xFF\x4F" else "dec.jp2")
        source.write_bytes(stream)
        options = ("-r", reduce) if component is None else ("-r", reduce, "-c", component)
        run("opj_decompress", "-i", source, "-o", self.tmp / "dec.pgx", *options)
        files = sorted(self.tmp.glob("dec_*.pgx"), key=lambda p: int(p.stem.split("_")[1]))
        return [read_pgx(f.read_bytes()) for f in files or [self.tmp / "dec.pgx"]]


def read_pgx(raw):
    header, body = raw.split(b"\n", 1)
    _, _, sign, bits, w, h = header.replace(b"+", b"+ ").replace(b"-", b"- ").split()
    size = 1 if int(bits) <= 8 else 2 if int(bits) <= 16 else 4
    data = [int.from_bytes(body[i : i + size], "big", signed=sign == b"-") for i in range(0, len(body), size)]
    return Plane(int(w), int(h), data, int(bits), sign == b"-")


def pnm(planes, w, h):
    size = 1 if planes[0].bits <= 8 else 2
    kind = "P5" if len(planes) == 1 else "P6"
    header = f"{kind}\n{w} {h}\n{(1 << planes[0].bits) - 1}\n".encode()
    return header + b"".join(v.to_bytes(size, "big") for pixel in zip(*(p.data for p in planes)) for v in pixel)


def png(planes, w, h):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    pixels = bytes(v for pixel in zip(*(p.data for p in planes)) for v in pixel)
    stride = w * len(planes)
    rows = b"".join(b"\0" + pixels[y * stride : (y + 1) * stride] for y in range(h))
    colour = {3: 2, 4: 6}[len(planes)]
    header = struct.pack(">IIBBBBB", w, h, 8, colour, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")


# Codestreams


@dataclass
class TilePart:
    tile: int
    segments: list
    body: bytes
    index: int = 0
    count: int = 0
    unknown_length: bool = False


@dataclass
class Stream:
    """A codestream taken apart: marker segments as (marker, contents)."""

    segments: list
    parts: list

    @classmethod
    def parse(cls, data):
        def read_segments(pos, last):
            segments = []
            while (marker := struct.unpack_from(">H", data, pos)[0]) != last:
                length = struct.unpack_from(">H", data, pos + 2)[0]
                segments.append((marker, data[pos + 4 : pos + 2 + length]))
                pos += 2 + length
            return segments, pos

        segments, pos = read_segments(2, SOT)
        parts = []
        while data[pos : pos + 2] == b"\xFF\x90":
            tile, length, index, count = struct.unpack_from(">HIBB", data, pos + 4)
            header, sod = read_segments(pos + 12, SOD)
            end = pos + length
            parts.append(TilePart(tile, header, data[sod + 2 : end], index, count))
            pos = end
        assert data[pos:] == b"\xFF\xD9"
        return cls(segments, parts)

    def build(self):
        def write(segments):
            return b"".join(struct.pack(">HH", m, len(p) + 2) + p for m, p in segments)

        out = struct.pack(">H", SOC) + write(self.segments)
        for part in self.parts:
            header = write(part.segments)
            length = 0 if part.unknown_length else 14 + len(header) + len(part.body)
            out += struct.pack(">HHHIBB", SOT, 10, part.tile, length, part.index, part.count)
            out += header + struct.pack(">H", SOD) + part.body
        return out + struct.pack(">H", EOC)

    def get(self, marker):
        return next(p for m, p in self.segments if m == marker)

    def without(self, *markers):
        return [(m, p) for m, p in self.segments if m not in markers]


def packets(body):
    """Split tile-part data written with SOP and EPH markers into (header with EPH, body)."""
    assert body[:2] == SOP
    out = []
    for packet in body.split(SOP + b"\x00\x04")[1:]:
        end = packet.index(EPH, 2) + 2
        out.append((packet[2:end], packet[end:]))
    return out


def pack_headers(stream, where, restart=True):
    """Move the packet headers to PPM or PPT marker segments, several of them and out of order. PPT
    segments are numbered from zero in each tile-part header unless `restart` is false."""

    def segments(marker, data, size, first=0):
        chunks = [data[i : i + size] for i in range(0, len(data), size)]
        return [(marker, bytes([z]) + chunk) for z, chunk in enumerate(chunks, first)][::-1]

    parts, gathered = [], b""
    for part in stream.parts:
        split = packets(part.body)
        headers = b"".join(h for h, _ in split)
        first = 0 if restart else 10 * part.index
        extra = segments(PPT, headers, max(len(headers) // 2, 1), first) if where == PPT else []
        gathered += struct.pack(">I", len(headers)) + headers
        body = b"".join(b for _, b in split)
        parts.append(TilePart(part.tile, part.segments + extra, body, part.index, part.count))
    main = segments(PPM, gathered, 700) if where == PPM else []
    return Stream(stream.segments + main, parts).build()


def change_progression(stream, counts, volumes):
    """Put the packets of an LRCP stream with maximal precincts in another order. `counts` are its
    layers, resolutions and components; the volumes have the fields of POC: first resolution and
    component, end of layers, resolutions and components, order. Returns POC contents and packets
    for each of them."""
    names = [(l, r, c) for l in range(counts[0]) for r in range(counts[1]) for c in range(counts[2])]
    left = dict(zip(names, packets(stream.parts[0].body), strict=True))
    segments, bodies = [], []
    for r0, c0, l1, r1, c1, order in volumes:
        kind = ["LRCP", "RLCP", "RPCL", "PCRL", "CPRL"].index(order)
        # The position has a single value.
        keys = ["lrc", "rlc", "rcl", "crl", "crl"][kind]
        volume = [n for n in left if n[0] < l1 and r0 <= n[1] < r1 and c0 <= n[2] < c1]
        volume.sort(key=lambda n: [n["lrc".index(k)] for k in keys])
        segments.append(struct.pack(">BBHBBB", r0, c0, l1, r1, c1, kind))
        bodies.append(b"".join(h + b for h, b in (left.pop(n) for n in volume)))
    assert not left
    return segments, bodies


def merge_components(streams, planes, w, h, tile):
    """One image from single-component streams of one layer and maximal precincts, each with its own
    coding parameters. In CPRL order the packets of the components follow each other."""
    parsed = [Stream.parse(s) for s in streams]
    siz = struct.pack(">HIIIIIIIIH", 0, w, h, 0, 0, *tile, 0, 0, len(planes))
    for p in planes:
        siz += bytes([p.bits - 1 | p.signed << 7, p.dx, p.dy])
    segments = [(SIZ, siz)]
    for c, s in enumerate(parsed):
        cod, qcd = s.get(COD), s.get(QCD)
        if c == 0:
            segments += [(COD, cod[:1] + b"\x04" + cod[2:]), (QCD, qcd)]
        else:
            segments += [(COC, bytes([c, cod[0] & 1]) + cod[5:]), (QCC, bytes([c]) + qcd)]
    count = len(parsed[0].parts)
    assert all(len(s.parts) == count for s in parsed)
    parts = [TilePart(t, [], b"".join(s.parts[t].body for s in parsed), 0, 1) for t in range(count)]
    return Stream(segments, parts).build()


# Containers


def box(kind, contents, extended=False, to_end=False):
    if to_end:
        return struct.pack(">I", 0) + kind + contents
    if extended:
        return struct.pack(">I", 1) + kind + struct.pack(">Q", 16 + len(contents)) + contents
    return struct.pack(">I", 8 + len(contents)) + kind + contents


def enumerated(space):
    return box(b"colr", struct.pack(">BbBI", 1, 0, 0, space))


def icc(signature, method=2):
    profile = struct.pack(">I", 128) + bytes(12) + signature + bytes(108)
    return box(b"colr", bytes([method, 0, 0]) + profile)


def jp2(codestream, colr, extra=b"", before=b"", brand=b"jp2 ", bpc=7, extended=False, to_end=False):
    siz = Stream.parse(codestream).get(SIZ)
    x1, y1, x0, y0 = struct.unpack_from(">IIII", siz, 2)
    count = struct.unpack_from(">H", siz, 34)[0]
    ihdr = box(b"ihdr", struct.pack(">IIHBBBB", y1 - y0, x1 - x0, count, bpc, 7, 0, 0))
    return (
        box(b"jP  ", b"\r\n\x87\n")
        + box(b"ftyp", brand + struct.pack(">I", 0) + b"jp2 ")
        + box(b"jp2h", ihdr + colr + extra, extended)
        + before
        + box(b"jp2c", codestream, to_end=to_end)
    )


def cdef(*entries):
    return box(b"cdef", struct.pack(">H", len(entries)) + b"".join(struct.pack(">HHH", *e) for e in entries))


def cmap(*entries):
    return box(b"cmap", b"".join(struct.pack(">HBB", *e) for e in entries))


def pclr(columns, bits):
    out = struct.pack(">HB", len(columns[0]), len(columns)) + bytes(b - 1 for b in bits)
    for row in zip(*columns):
        for v, b in zip(row, bits):
            out += v.to_bytes(ceil_div(b, 8), "big")
    return box(b"pclr", out)


class Writer:
    def __init__(self, tools):
        self.tools = tools
        self.lines = []
        self.contents = {}

    def expect(self, name, image):
        """Write expected samples, or find the file that already has them."""
        if image not in self.contents:
            self.contents[image] = name
            (DATA / name).write_bytes(image)
        return self.contents[image]

    def add(self, name, stream, planes, w, h, *, x0=0, y0=0, lossy=False, reduces=(0,), space="unknown",
            alpha="none", check=None):
        """Write a vector. `check` is the stream to give to OpenJPEG, if not the same one, or False if
        the result is known from the planes only."""
        (DATA / name).write_bytes(stream)
        for reduce in reduces:
            decoded = planes if check is False else self.decode(check or stream, planes, reduce)
            if not lossy and reduce == 0:
                assert [d.data for d in decoded] == [p.data for p in planes], f"{name}: not lossless"
            width, height, image = render(decoded, w, h, x0, y0, reduce)
            suffix = f".r{reduce}" if reduce else ""
            expected = self.expect(f"{name}{suffix}.raw", image)
            colours = len(planes) - (alpha != "none")
            self.lines.append(
                f"{name} {expected} {reduce} {width} {height} {colours} {alpha} {space} {int(lossy)}"
            )
        print(name)

    def decode(self, stream, planes, reduce):
        if len(planes) == 3 and planes[1].dx != 1:
            # OpenJPEG would take the image for sYCC and convert it.
            decoded = [self.tools.decode(stream, reduce, c)[0] for c in range(3)]
        else:
            decoded = self.tools.decode(stream, reduce)
        assert [(d.bits, d.signed) for d in decoded] == [(p.bits, p.signed) for p in planes]
        for d, p in zip(decoded, planes):
            d.dx, d.dy = p.dx, p.dy
        return decoded


# Vectors


def coding_vectors(t, out):
    w, h = 113, 89
    rgb = rgb_planes(w, h)
    ppm = pnm(rgb, w, h)
    (DATA / "src_rgb.raw").write_bytes(render(rgb, w, h)[2])
    out.contents[render(rgb, w, h)[2]] = "src_rgb.raw"

    def encode(*options, suffix=".j2k"):
        return t.opj_file("in.ppm", ppm, *options, suffix=suffix)

    def lossless(name, *options, **more):
        out.add(name, encode(*options, suffix=name[-4:]), rgb, w, h, **more)

    def lossy(name, *options, **more):
        out.add(name, encode("-I", *options, suffix=name[-4:]), rgb, w, h, lossy=True, **more)

    # Both wavelets and component transforms, whole and at reduced sizes.
    lossless("rct_53.jp2", space="rgb", reduces=(0, 1, 2, 3))
    lossy("ict_97.jp2", "-r", "10", space="rgb", reduces=(0, 1, 2, 3))
    lossless("no_mct_53.j2k", "-mct", "0")
    lossy("no_mct_97.j2k", "-mct", "0", "-r", "10")
    # Without truncation of the code-blocks, every bit-plane counts.
    lossy("fine_97.j2k")
    stream = Stream.parse(encode("-I", "-mct", "0", "-r", "10"))
    qcd = stream.get(QCD)
    stream.segments = [(m, bytes([qcd[0] & 0xE0 | 1]) + qcd[1:3] if m == QCD else p) for m, p in stream.segments]
    out.add("derived_quantisation_97.j2k", stream.build(), rgb, w, h, lossy=True)

    # Decomposition levels and code-block shapes.
    lossless("levels_0.j2k", "-n", "1")
    out.add("levels_9.j2k", t.jasper(rgb, w, h, "numrlvls=10", suffix=".j2k"), rgb, w, h, reduces=(0, 2))
    # No encoder gets 32 levels right: add two to 30. The lowest band already is a single sample.
    stream = Stream.parse(t.jasper(rgb, w, h, "numrlvls=31", "sop", "eph", suffix=".j2k"))
    deeper = []
    for m, p in stream.segments:
        if m == COD:
            p = p[:5] + bytes([32]) + p[6:]
        elif m == COC:
            p = p[:2] + bytes([32]) + p[3:]
        elif m in (QCD, QCC):
            exponents = p if m == QCD else p[1:]
            p = p[: len(p) - len(exponents)] + exponents[:2] + exponents[2:5] * 2 + exponents[2:]
        deeper.append((m, p))
    split = [h + b for h, b in packets(stream.parts[0].body)]
    split[3:3] = [b"\0" + EPH] * 6
    out.add("levels_32.j2k", Stream(deeper, [TilePart(0, [], b"".join(split), 0, 1)]).build(), rgb, w, h,
            reduces=(0, 2))
    for size in ("4,4", "16,64", "1024,4", "4,1024"):
        lossless(f"blocks_{size.replace(',', 'x')}.j2k", "-b", size)
    lossy("precincts_97.j2k", "-c", "[32,16],[16,32]", "-b", "16,16", "-n", "4", "-r", "10", "-p", "PCRL")

    # Code-block styles, each alone and all together.
    styles = {"bypass": 1, "reset": 2, "termall": 4, "causal": 8, "predictable": 16, "segsym": 32}
    for name, bit in styles.items():
        lossless(f"style_{name}.j2k", "-M", str(bit))
    lossless("style_bypass_termall.j2k", "-M", "5")
    lossless("style_all.j2k", "-M", "63")
    lossless("style_bypass_layers.j2k", "-M", "1", "-r", "20,10,1")
    lossless("style_all_layers.j2k", "-M", "63", "-r", "20,10,1", "-b", "32,32")
    lossy("style_all_97.j2k", "-M", "63", "-r", "10")

    # Layers, and progression orders with many precincts away from the origin.
    lossless("layers_5.j2k", "-r", "40,20,10,5,1")
    lossless("layers_20.j2k", "-r", ",".join(str(r) for r in range(60, 3, -3)) + ",1")
    lossy("layers_97.j2k", "-r", "40,20,10,5")
    grid = ("-r", "20,10,1", "-c", "[32,32],[16,16],[8,8]", "-b", "16,16", "-n", "4", "-d", "5,7")
    for order in ("LRCP", "RLCP", "RPCL", "PCRL", "CPRL"):
        reduces = (0, 1, 3) if order in ("LRCP", "RPCL") else (0,)
        lossless(f"order_{order.lower()}.j2k", "-p", order, *grid, x0=5, y0=7, reduces=reduces)

    # Progression order changes: one volume after the other, overlapping ones, and in tile-parts.
    small = ("-r", "20,10,1", "-n", "4")
    lossless("poc.j2k", *small, "-c", "[32,32],[16,16]", "-POC", "T1=0,0,3,2,3,RLCP/T1=2,0,3,4,3,CPRL")
    stream = Stream.parse(encode(*small, "-SOP", "-EPH"))
    volumes = [(0, 0, 1, 4, 1, "RPCL"), (0, 1, 1, 4, 3, "PCRL"), (0, 0, 3, 2, 3, "LRCP"), (1, 0, 2, 3, 2, "CPRL"),
               (0, 0, 3, 4, 3, "RLCP")]
    segments, bodies = change_progression(stream, (3, 4, 3), volumes)
    out.add("poc_overlap.j2k", Stream(stream.segments + [(POC, b"".join(segments))],
                                      [TilePart(0, [], b"".join(bodies), 0, 1)]).build(), rgb, w, h)
    parts = [TilePart(0, [(POC, p)], b, i, len(bodies)) for i, (p, b) in enumerate(zip(segments, bodies))]
    out.add("poc_tile_parts.j2k", Stream(stream.segments, parts).build(), rgb, w, h)

    # Tiles that do not divide the image, offsets, and tile-parts.
    lossless("tiles_53.jp2", "-t", "37,29", "-n", "4", space="rgb", reduces=(0, 1, 2, 3))
    lossy("tiles_97.jp2", "-t", "37,29", "-n", "4", "-r", "10", space="rgb", reduces=(0, 1, 2, 3))
    offsets = ("-d", "7,11", "-T", "3,5", "-t", "33,27", "-n", "4")
    lossless("tiles_offset_53.j2k", *offsets, x0=7, y0=11, reduces=(0, 1, 2, 3))
    lossy("tiles_offset_97.j2k", *offsets, "-r", "8", x0=7, y0=11, reduces=(0, 1, 2, 3))
    parts = ("-t", "50,40", "-n", "4", "-r", "20,10,1")
    for kind in "RLC":
        lossless(f"tile_parts_{kind.lower()}.j2k", *parts, "-TP", kind)
    stream = Stream.parse(encode(*parts, "-TP", "R", "-p", "RLCP"))
    stream.parts.sort(key=lambda p: (p.index, -p.tile))
    out.add("tile_parts_interleaved.j2k", stream.build(), rgb, w, h)
    stream.parts[-1].unknown_length = True
    out.add("tile_part_to_end.j2k", stream.build(), rgb, w, h)

    # Packet headers in the main header or in the tile-part headers.
    marked = Stream.parse(encode(*parts, "-TP", "R", "-p", "RPCL", "-c", "[32,32]", "-SOP", "-EPH"))
    out.add("ppm.j2k", pack_headers(marked, PPM), rgb, w, h)
    # OpenJPEG only takes PPT segments that are numbered throughout the tile.
    numbered = pack_headers(marked, PPT, restart=False)
    out.add("ppt_numbered.j2k", numbered, rgb, w, h)
    out.add("ppt.j2k", pack_headers(marked, PPT), rgb, w, h, check=numbered)

    # Marker segments that carry no pixels.
    lossless("sop_eph_plt_tlm.j2k", "-SOP", "-EPH", "-PLT", "-TLM", "-C", "test", "-GuardBits", "4", "-r", "10,1")

    # Region of interest, also with its marker segment in the tile-part header.
    lossless("roi_53.j2k", "-ROI", "c=0,U=5", reduces=(0, 1))
    lossless("roi_deep_53.j2k", "-ROI", "c=1,U=12")
    lossy("roi_97.j2k", "-ROI", "c=0,U=5", "-r", "10")
    stream = Stream.parse(encode("-ROI", "c=2,U=7"))
    stream.parts[0].segments.append((RGN, stream.get(RGN)))
    stream.segments = stream.without(RGN)
    out.add("roi_tile_header.j2k", stream.build(), rgb, w, h)

    # A tile with its own COD and QCD, which COC and QCC of the tile override in turn.
    split = ("-t", "64,89", "-mct", "0", "-SOP", "-EPH")
    first = Stream.parse(encode(*split, "-n", "3", "-b", "32,32"))
    second = Stream.parse(encode(*split, "-I", "-n", "5", "-b", "16,16", "-M", "8", "-r", "6"))
    cod, qcd = second.get(COD), second.get(QCD)
    own = [(QCC, b"\x01" + qcd), (COC, bytes([1, cod[0] & 1]) + cod[5:]), (COD, cod), (QCD, qcd)]
    stream = Stream(first.segments + [(COC, bytes([1, 0, 1, 1, 1, 0, 1]))], [first.parts[0], second.parts[1]])
    stream.parts[1].segments = own
    stream.parts[0].segments = [(COC, bytes([1, 0]) + first.get(COD)[5:])]
    out.add("tile_headers.j2k", stream.build(), rgb, w, h, lossy=True)

    # Containers around the same image.
    codestream = encode()
    resolution = box(b"res ", box(b"resc", struct.pack(">HHHHBB", 300, 1, 300, 1, 0, 0)))
    uuid = box(b"uuid", bytes(16) + b"to be skipped")
    out.add("boxes.jp2", jp2(codestream, enumerated(16), resolution, uuid, extended=True, to_end=True),
            rgb, w, h, space="rgb")
    out.add("brand_jpx.jp2", jp2(codestream, icc(b"RGB ", method=3), brand=b"jpx "), rgb, w, h, space="rgb",
            check=codestream)
    out.add("lab.jp2", jp2(codestream, enumerated(14)), rgb, w, h, space="lab", check=codestream)


def component_vectors(t, out):
    # Depths and signs.
    w, h = 61, 47
    for bits, signed in ((1, False), (4, False), (12, False), (16, False), (8, True), (12, True), (16, True)):
        plane = gray_plane(w, h, bits, signed)
        name = f"{'s' if signed else 'u'}{bits}"
        # OpenJPEG does not read images of 1 bit.
        stream = t.opj([plane], w, h) if bits > 1 else t.jasper([plane], w, h, suffix=".j2k")
        out.add(f"gray_{name}_53.j2k", stream, [plane], w, h, reduces=(0, 1))
        if bits >= 8:
            out.add(f"gray_{name}_97.j2k", t.opj([plane], w, h, "-I", "-r", "5"), [plane], w, h, lossy=True)
    deep = gray_plane(w, h, 24)
    pgx = b"PG ML + 24 %d %d\n" % (w, h) + b"".join(v.to_bytes(4, "big") for v in deep.data)
    out.add("gray_u24_53.j2k", t.opj_file("in.pgx", pgx, suffix=".j2k"), [deep], w, h)
    gray = gray_plane(w, h)
    pgm = pnm([gray], w, h)
    out.add("gray_53.jp2", t.opj_file("in.pgm", pgm), [gray], w, h, space="gray")
    out.add("gray_icc.jp2", jp2(t.opj([gray], w, h), icc(b"GRAY")), [gray], w, h, space="gray",
            check=t.opj([gray], w, h))
    for bits in (12, 16):
        rgb = rgb_planes(w, h, bits)
        out.add(f"rgb_u{bits}_rct_53.j2k", t.opj(rgb, w, h, "-mct", "1"), rgb, w, h, reduces=(0, 2))
        out.add(f"rgb_u{bits}_ict_97.j2k", t.opj(rgb, w, h, "-mct", "1", "-I", "-r", "8"), rgb, w, h, lossy=True)

    # Sub-sampled components, near and away from the origin.
    w, h = 80, 64
    sub = [gray_plane(w, h), gray_plane(40, 32, dx=2, dy=2, seed=2), gray_plane(40, 32, dx=2, dy=2, seed=3)]
    codestream = t.opj(sub, w, h)
    out.add("420_53.j2k", codestream, sub, w, h, reduces=(0, 1, 2))
    out.add("sycc_420.jp2", jp2(codestream, enumerated(18)), sub, w, h, space="ycc", check=codestream)
    for order in ("RPCL", "PCRL", "CPRL"):
        options = ("-p", order, "-c", "[16,16],[8,8]", "-n", "3", "-d", "3,5")
        out.add(f"420_offset_{order.lower()}.j2k", t.opj(sub, w, h, *options), sub, w, h, x0=3, y0=5, reduces=(0, 1))

    # Every component with its own size, depth, sign, levels, code-blocks, styles and wavelet.
    w, h = 101, 77
    planes = [
        gray_plane(w, h),
        gray_plane(ceil_div(w, 2), h, 12, dx=2, seed=2),
        gray_plane(ceil_div(w, 4), ceil_div(h, 2), 5, True, dx=4, dy=2, seed=3),
    ]
    options = [("-n", "5"), ("-n", "3", "-b", "8,32", "-M", "9"), ("-n", "4", "-b", "16,16", "-M", "38")]

    def mixed(tile, *more):
        streams = [
            t.opj([Plane(p.width, p.height, p.data, p.bits, p.signed)], p.width, p.height, "-t",
                  f"{tile[0] // p.dx},{tile[1] // p.dy}", *o, *(more if c == 1 else ()))
            for c, (p, o) in enumerate(zip(planes, options))
        ]
        return merge_components(streams, planes, w, h, tile)

    out.add("mixed_components_53.j2k", mixed((w * 4, h * 2)), planes, w, h, reduces=(0, 1, 2))
    out.add("mixed_components_tiles.j2k", mixed((48, 32)), planes, w, h, reduces=(0, 1))
    out.add("mixed_components_97.j2k", mixed((48, 32), "-I", "-r", "6"), planes, w, h, lossy=True)
    codestream = mixed((48, 32))
    depths = box(b"bpcc", bytes(p.bits - 1 | p.signed << 7 for p in planes))
    out.add("mixed_components.jp2", jp2(codestream, enumerated(16), depths, bpc=255), planes, w, h, space="rgb",
            check=codestream)
    # Informational segments between those that matter.
    stream = Stream.parse(codestream)
    stream.segments[1:1] = [(CRG, bytes(12)), (PLM, b"\0"), (0xFF6F, b"reserved")]
    out.add("ignored_segments.j2k", stream.build(), planes, w, h)

    # Four colours, opacity and palettes.
    w, h = 64, 48
    four = [gray_plane(w, h, seed=s) for s in range(1, 5)]
    codestream = t.opj(four, w, h)
    out.add("four_components.j2k", codestream, four, w, h)
    out.add("cmyk.jp2", jp2(codestream, enumerated(12)), four, w, h, space="cmyk", check=codestream)
    out.add("rgba.jp2", t.opj_file("in.png", png(four, w, h)), four, w, h, space="rgb", alpha="straight")
    out.add("gray_alpha.j2k", t.opj(four[:2], w, h), four[:2], w, h, alpha="straight")
    # Coded as opacity, blue, green, red. OpenJPEG only puts the colours in order.
    order = cdef((0, 2, 0), (1, 0, 3), (2, 0, 2), (3, 0, 1))
    codestream = t.opj([four[3], four[2], four[1], four[0]], w, h)
    out.add("premultiplied_abgr.jp2", jp2(codestream, enumerated(16), order), four, w, h, space="rgb",
            alpha="premultiplied", check=t.opj(four, w, h))

    def index_plane(bits):
        return Plane(w, h, [(x // 4 + y // 3 * 7) % (1 << bits) for y in range(h) for x in range(w)], bits)

    def through(columns, bits, index):
        return [Plane(w, h, [c[i] for i in index.data], b) for c, b in zip(columns, bits)]

    index = index_plane(4)
    columns = [[i * 17 for i in range(16)], [255 - i * 15 for i in range(16)], [i * 53 + 29 & 0xFF for i in range(16)]]
    boxes = pclr(columns, [8] * 3) + cmap((0, 1, 0), (0, 1, 1), (0, 1, 2))
    out.add("palette_rgb.jp2", jp2(t.opj([index], w, h), enumerated(16), boxes, bpc=3),
            through(columns, [8] * 3, index), w, h, space="rgb")
    # 12-bit colours, listed in reverse, and the opacity in a component of its own: too much for
    # OpenJPEG, but there is nothing to it that the other vectors do not check.
    index = index_plane(8)
    columns = [[i * m + 5 & 0xFFF for i in range(256)] for m in (16, 1234, 77)]
    boxes = pclr(columns, [12] * 3) + cmap((0, 1, 2), (0, 1, 1), (0, 1, 0), (1, 0, 0)) + cdef(
        (0, 0, 3), (1, 0, 2), (2, 0, 1), (3, 1, 0))
    out.add("palette_12_bits_alpha.jp2", jp2(t.opj([index, four[0]], w, h), enumerated(16), boxes),
            through(columns, [12] * 3, index) + [four[0]], w, h, space="rgb", alpha="straight", check=False)


def other_encoder_vectors(t, out):
    w, h = 113, 89
    rgb = rgb_planes(w, h)
    out.add("jasper_53.jp2", t.jasper(rgb, w, h), rgb, w, h, space="rgb", reduces=(0, 2))
    everything = ("imgareatlx=9", "imgareatly=6", "tilegrdtlx=2", "tilegrdtly=5", "tilewidth=61", "tileheight=43",
                  "prcwidth=32", "prcheight=16", "cblkwidth=16", "cblkheight=8", "prg=pcrl", "numrlvls=4", "sop", "eph",
                  "lazy", "termall", "segsym", "vcausal", "pterm", "resetprob", "ilyrrates=0.05,0.1,0.2")
    out.add("jasper_all_53.j2k", t.jasper(rgb, w, h, *everything, suffix=".j2k"), rgb, w, h, x0=9, y0=6)
    out.add("jasper_all_97.j2k", t.jasper(rgb, w, h, *everything, "mode=real", "rate=0.3", suffix=".j2k"), rgb, w, h,
            x0=9, y0=6, lossy=True)
    out.add("jasper_97.jp2", t.jasper(rgb, w, h, "mode=real", "rate=0.1"), rgb, w, h, space="rgb", lossy=True)

    # Odd sizes in 4:2:0, in tiles.
    yuv = [gray_plane(w, h), *(gray_plane(57, 45, dx=2, dy=2, seed=s) for s in (2, 3))]
    tiles = ("-tile_width", "64", "-tile_height", "64")
    out.add("ffmpeg_420_53.j2k", t.ffmpeg(yuv, w, h, "yuv420p", "-pred", "1", *tiles), yuv, w, h, lossy=True)
    out.add("ffmpeg_420_97.j2k", t.ffmpeg(yuv, w, h, "yuv420p", "-pred", "0", "-prog", "2", *tiles), yuv, w, h,
            lossy=True)


def tiny_vectors(t, out):
    """Images of a few samples at even and odd positions, for the borders of the wavelets: all in one
    file, as width, height, length of the stream, stream, and expected samples."""
    records = b""
    for lossy in (False, True):
        for w in (1, 2, 3, 5):
            for h in (1, 2, 3, 5):
                for x0, y0 in ((0, 0), (1, 0), (0, 1), (1, 1), (3, 2)):
                    plane = gray_plane(w, h, seed=w * h)
                    options = ("mode=real", "rate=1000") if lossy else ()
                    stream = t.jasper([plane], w, h, "numrlvls=4", f"imgareatlx={x0}", f"imgareatly={y0}",
                                      *options, suffix=".j2k")
                    [decoded] = t.decode(stream)
                    assert lossy or decoded.data == plane.data
                    records += struct.pack(">BBH", w, h, len(stream)) + stream + bytes(decoded.data)
    (DATA / "tiny.bin").write_bytes(records)


def main():
    DATA.mkdir(exist_ok=True)
    for old in DATA.iterdir():
        old.unlink()
    with tempfile.TemporaryDirectory() as tmp:
        tools = Tools(tmp)
        out = Writer(tools)
        coding_vectors(tools, out)
        component_vectors(tools, out)
        other_encoder_vectors(tools, out)
        tiny_vectors(tools, out)
    (DATA / "manifest.txt").write_text("\n".join(out.lines) + "\n")
    files = list(DATA.iterdir())
    print(f"{len(files)} files, {sum(f.stat().st_size for f in files) / 1024:.0f} KiB")


if __name__ == "__main__":
    main()
