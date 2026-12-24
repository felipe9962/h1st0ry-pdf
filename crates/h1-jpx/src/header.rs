//! Codestream syntax (ITU-T T.800 Annex A): main header, tile-part headers, tile-part scan.

use std::sync::Arc;

use crate::error::Error;

pub(crate) const MARKER_SOC: u16 = 0xFF4F;
pub(crate) const MARKER_SIZ: u16 = 0xFF51;
const MARKER_COD: u16 = 0xFF52;
const MARKER_COC: u16 = 0xFF53;
const MARKER_QCD: u16 = 0xFF5C;
const MARKER_QCC: u16 = 0xFF5D;
const MARKER_RGN: u16 = 0xFF5E;
const MARKER_POC: u16 = 0xFF5F;
const MARKER_PPM: u16 = 0xFF60;
const MARKER_PPT: u16 = 0xFF61;
const MARKER_SOT: u16 = 0xFF90;
const MARKER_SOD: u16 = 0xFF93;
const MARKER_EOC: u16 = 0xFFD9;

// Code-block style flags (Table A.19). Predictable termination (0x10) needs nothing from a decoder.
pub(crate) const CBLK_BYPASS: u8 = 0x01;
pub(crate) const CBLK_RESET: u8 = 0x02;
pub(crate) const CBLK_TERMALL: u8 = 0x04;
pub(crate) const CBLK_VSC: u8 = 0x08;
pub(crate) const CBLK_SEGSYM: u8 = 0x20;
const CBLK_HT: u8 = 0x40;

/// The standard allows 16384 components; no PDF image has more than a few dozen.
const MAX_COMPONENTS: u16 = 1024;
/// `Isot` has 16 bits and 65535 is reserved.
const MAX_TILES: u64 = 65535;
/// Bound on tiles × components, which is what per-tile bookkeeping costs.
const MAX_TILE_COMPONENTS: u64 = 1 << 20;
/// Progression volumes kept per header; encoders write a handful.
const MAX_VOLUMES: usize = 512;
/// Unreadable tile-part headers tolerated before the rest of the codestream is given up.
const MAX_BAD_TILE_PARTS: usize = 64;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ComponentInfo {
    /// 1..=38.
    pub bits: u8,
    pub signed: bool,
    /// 1..=255.
    pub xrsiz: u8,
    pub yrsiz: u8,
}

#[derive(Debug, Clone)]
pub(crate) struct Siz {
    pub xsiz: u32,
    pub ysiz: u32,
    pub xosiz: u32,
    pub yosiz: u32,
    xtsiz: u32,
    ytsiz: u32,
    xtosiz: u32,
    ytosiz: u32,
    pub components: Vec<ComponentInfo>,
    num_x_tiles: u32,
    pub num_tiles: u32,
}

impl Siz {
    pub fn image_width(&self) -> u32 {
        self.xsiz - self.xosiz
    }

    pub fn image_height(&self) -> u32 {
        self.ysiz - self.yosiz
    }

    /// Reference grid rectangle `(tx0, ty0, tx1, ty1)` of a tile (Annex B.3).
    pub fn tile_bounds(&self, tile_idx: u32) -> (u64, u64, u64, u64) {
        let p = u64::from(tile_idx % self.num_x_tiles);
        let q = u64::from(tile_idx / self.num_x_tiles);
        let span = |index: u64, origin: u32, size: u32, lo: u32, hi: u32| {
            let start = u64::from(origin) + index * u64::from(size);
            (
                start.max(u64::from(lo)),
                (start + u64::from(size)).min(u64::from(hi)),
            )
        };
        let (tx0, tx1) = span(p, self.xtosiz, self.xtsiz, self.xosiz, self.xsiz);
        let (ty0, ty1) = span(q, self.ytosiz, self.ytsiz, self.yosiz, self.ysiz);
        (tx0, ty0, tx1, ty1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transform {
    Irreversible97,
    Reversible53,
}

/// The per-component part of COD / COC.
#[derive(Debug)]
pub(crate) struct Coding {
    /// Number of decomposition levels, 0..=32.
    pub levels: u8,
    /// Code-block width and height exponents, 2..=10, sum at most 12.
    pub xcb: u8,
    pub ycb: u8,
    pub cblk_style: u8,
    pub transform: Transform,
    /// `(PPx, PPy)` for each of the `levels + 1` resolutions.
    pub precincts: Vec<(u8, u8)>,
}

/// The tile-wide part of COD (SGcod).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Global {
    pub progression: u8,
    pub layers: u16,
    pub mct: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuantStyle {
    None,
    Derived,
    Expounded,
}

#[derive(Debug)]
pub(crate) struct Quant {
    style: QuantStyle,
    pub guard_bits: u8,
    /// `(exponent, mantissa)`; never empty.
    steps: Vec<(u8, u16)>,
}

impl Quant {
    /// `(exponent, mantissa)` of sub-band `index` (0 = LL, then HL, LH, HH of each resolution), at
    /// decomposition level `nb` of `levels`.
    pub fn step(&self, index: usize, levels: u8, nb: u8) -> (i32, u16) {
        let index = if self.style == QuantStyle::Derived {
            0
        } else {
            index
        };
        // A table that is too short is damage: repeat its last entry.
        let (exp, mant) = self
            .steps
            .get(index)
            .or(self.steps.last())
            .copied()
            .unwrap_or((8, 0));
        match self.style {
            QuantStyle::None => (i32::from(exp), 0),
            // Equation E-5.
            QuantStyle::Derived => (i32::from(exp) - i32::from(levels) + i32::from(nb), mant),
            QuantStyle::Expounded => (i32::from(exp), mant),
        }
    }
}

/// One progression volume of a POC marker segment.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Volume {
    pub res_start: u8,
    pub res_end: u8,
    pub comp_start: u16,
    pub comp_end: u16,
    pub layer_end: u16,
    pub progression: u8,
}

/// Coding parameters in force for the main header or for one tile, resolved per component.
#[derive(Debug, Clone)]
pub(crate) struct Params {
    pub global: Global,
    pub coding: Vec<Arc<Coding>>,
    pub quant: Vec<Arc<Quant>>,
    pub roi_shift: Vec<u8>,
    pub volumes: Vec<Volume>,
}

impl Params {
    /// Apply the marker segments of a header on top of the parameters it inherits.
    /// Component-specific segments win over COD/QCD whatever their order (Annex A.6).
    fn overlay(&mut self, set: &MarkerSet<'_>) {
        if let Some((global, coding)) = &set.cod {
            self.global = *global;
            self.coding.fill(Arc::clone(coding));
        }
        for (c, coding) in &set.cocs {
            if let Some(slot) = self.coding.get_mut(usize::from(*c)) {
                *slot = Arc::clone(coding);
            }
        }
        if let Some(quant) = &set.qcd {
            self.quant.fill(Arc::clone(quant));
        }
        for (c, quant) in &set.qccs {
            if let Some(slot) = self.quant.get_mut(usize::from(*c)) {
                *slot = Arc::clone(quant);
            }
        }
        for &(c, shift) in &set.rgns {
            if let Some(slot) = self.roi_shift.get_mut(usize::from(c)) {
                *slot = shift;
            }
        }
        if !set.volumes.is_empty() {
            self.volumes.clone_from(&set.volumes);
        }
    }

    pub fn min_levels(&self) -> u8 {
        self.coding.iter().map(|c| c.levels).min().unwrap_or(0)
    }
}

pub(crate) struct MainHeader<'a> {
    pub siz: Siz,
    pub params: Params,
    /// `(Zppm, data)` of each PPM marker segment.
    ppm: Vec<(u8, &'a [u8])>,
}

/// Marker segments of one header, before inheritance is resolved.
#[derive(Default)]
pub(crate) struct MarkerSet<'a> {
    cod: Option<(Global, Arc<Coding>)>,
    cocs: Vec<(u16, Arc<Coding>)>,
    qcd: Option<Arc<Quant>>,
    qccs: Vec<(u16, Arc<Quant>)>,
    rgns: Vec<(u16, u8)>,
    volumes: Vec<Volume>,
    packed_headers: Vec<(u8, &'a [u8])>,
}

pub(crate) struct TilePart<'a> {
    pub tile_idx: u16,
    /// Position of this tile-part in its tile (TPsot).
    index: u8,
    /// `None` when the header holds nothing but SOT and SOD, which is the usual case.
    markers: Option<Box<MarkerSet<'a>>>,
    /// Packet data that follows SOD.
    pub body: &'a [u8],
}

impl<'a> TilePart<'a> {
    /// PPT data of this tile-part in `Zppt` order.
    pub fn packed_headers(&self) -> Vec<&'a [u8]> {
        let mut chunks = match &self.markers {
            Some(m) => m.packed_headers.clone(),
            None => Vec::new(),
        };
        chunks.sort_by_key(|&(z, _)| z);
        chunks.into_iter().map(|(_, data)| data).collect()
    }
}

/// Big-endian field reader over one marker segment.
struct Fields<'a> {
    data: &'a [u8],
}

impl<'a> Fields<'a> {
    fn u8(&mut self) -> Result<u8, Error> {
        let (&first, rest) = self
            .data
            .split_first()
            .ok_or(Error::InvalidMarker("marker segment too short"))?;
        self.data = rest;
        Ok(first)
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes([self.u8()?, self.u8()?]))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes([
            self.u8()?,
            self.u8()?,
            self.u8()?,
            self.u8()?,
        ]))
    }

    /// Component index: one byte below 257 components, two otherwise.
    fn component(&mut self, csiz: u16) -> Result<u16, Error> {
        if csiz < 257 {
            Ok(u16::from(self.u8()?))
        } else {
            self.u16()
        }
    }
}

fn u16_at(data: &[u8], pos: usize) -> Option<u16> {
    let bytes = data.get(pos..pos.checked_add(2)?)?;
    Some(u16::from_be_bytes([*bytes.first()?, *bytes.get(1)?]))
}

fn parse_siz(payload: &[u8]) -> Result<Siz, Error> {
    let mut f = Fields { data: payload };
    f.u16()?; // Rsiz: capabilities, of no use to a decoder that supports all of Part 1.
    let xsiz = f.u32()?;
    let ysiz = f.u32()?;
    let xosiz = f.u32()?;
    let yosiz = f.u32()?;
    let xtsiz = f.u32()?;
    let ytsiz = f.u32()?;
    let xtosiz = f.u32()?;
    let ytosiz = f.u32()?;
    let csiz = f.u16()?;

    if xosiz >= xsiz || yosiz >= ysiz {
        return Err(Error::InvalidMarker("SIZ describes an empty image"));
    }
    if xtsiz == 0 || ytsiz == 0 {
        return Err(Error::InvalidMarker("SIZ tile size is 0"));
    }
    if xtosiz > xosiz
        || ytosiz > yosiz
        || u64::from(xtosiz) + u64::from(xtsiz) <= u64::from(xosiz)
        || u64::from(ytosiz) + u64::from(ytsiz) <= u64::from(yosiz)
    {
        return Err(Error::InvalidMarker("SIZ first tile misses the image"));
    }
    if csiz == 0 || csiz > 16384 {
        return Err(Error::InvalidMarker("SIZ component count out of range"));
    }
    if csiz > MAX_COMPONENTS {
        return Err(Error::LimitExceeded("too many components"));
    }

    let num_x_tiles = u64::from(xsiz - xtosiz).div_ceil(u64::from(xtsiz));
    let num_y_tiles = u64::from(ysiz - ytosiz).div_ceil(u64::from(ytsiz));
    // Both factors fit in 32 bits, so the product fits in 64.
    let num_tiles = num_x_tiles * num_y_tiles;
    if num_tiles > MAX_TILES {
        return Err(Error::LimitExceeded("too many tiles"));
    }
    if num_tiles * u64::from(csiz) > MAX_TILE_COMPONENTS {
        return Err(Error::LimitExceeded("too many tile-components"));
    }

    let mut components = Vec::with_capacity(usize::from(csiz));
    for _ in 0..csiz {
        let ssiz = f.u8()?;
        let info = ComponentInfo {
            bits: (ssiz & 0x7F) + 1,
            signed: ssiz & 0x80 != 0,
            xrsiz: f.u8()?,
            yrsiz: f.u8()?,
        };
        if info.bits > 38 {
            return Err(Error::InvalidMarker("SIZ bit depth above 38"));
        }
        if info.xrsiz == 0 || info.yrsiz == 0 {
            return Err(Error::InvalidMarker("SIZ sub-sampling factor is 0"));
        }
        components.push(info);
    }

    Ok(Siz {
        xsiz,
        ysiz,
        xosiz,
        yosiz,
        xtsiz,
        ytsiz,
        xtosiz,
        ytosiz,
        components,
        num_x_tiles: num_x_tiles as u32,
        num_tiles: num_tiles as u32,
    })
}

/// SPcod / SPcoc (Table A.15).
fn parse_coding(f: &mut Fields<'_>, custom_precincts: bool) -> Result<Arc<Coding>, Error> {
    let levels = f.u8()?;
    if levels > 32 {
        return Err(Error::InvalidMarker("more than 32 decomposition levels"));
    }
    let xcb = (f.u8()? & 0x0F) + 2;
    let ycb = (f.u8()? & 0x0F) + 2;
    if xcb > 10 || ycb > 10 || xcb + ycb > 12 {
        return Err(Error::InvalidMarker("code-block size out of range"));
    }
    let cblk_style = f.u8()?;
    if cblk_style & CBLK_HT != 0 {
        return Err(Error::Unsupported("high-throughput coding (Part 15)"));
    }
    let transform = match f.u8()? {
        0 => Transform::Irreversible97,
        1 => Transform::Reversible53,
        _ => {
            return Err(Error::Unsupported(
                "wavelet transform other than 9-7 and 5-3",
            ));
        }
    };
    let mut precincts = Vec::with_capacity(usize::from(levels) + 1);
    for r in 0..=levels {
        let (ppx, ppy) = if custom_precincts {
            let b = f.u8()?;
            (b & 0x0F, b >> 4)
        } else {
            (15, 15)
        };
        if r > 0 && (ppx == 0 || ppy == 0) {
            return Err(Error::InvalidMarker(
                "precinct exponent 0 above resolution 0",
            ));
        }
        precincts.push((ppx, ppy));
    }
    Ok(Arc::new(Coding {
        levels,
        xcb,
        ycb,
        cblk_style,
        transform,
        precincts,
    }))
}

fn parse_cod(payload: &[u8]) -> Result<(Global, Arc<Coding>), Error> {
    let mut f = Fields { data: payload };
    // Bits 1 and 2 announce SOP and EPH markers; they are recognised wherever they appear.
    let scod = f.u8()?;
    let progression = f.u8()?;
    if progression > 4 {
        return Err(Error::InvalidMarker("COD progression order out of range"));
    }
    let layers = f.u16()?;
    if layers == 0 {
        return Err(Error::InvalidMarker("COD layer count is 0"));
    }
    let mct = match f.u8()? {
        0 => false,
        1 => true,
        _ => return Err(Error::Unsupported("Part 2 multiple component transform")),
    };
    let coding = parse_coding(&mut f, scod & 1 != 0)?;
    Ok((
        Global {
            progression,
            layers,
            mct,
        },
        coding,
    ))
}

fn parse_quant(f: &mut Fields<'_>) -> Result<Arc<Quant>, Error> {
    let sq = f.u8()?;
    let split = |v: u16| ((v >> 11) as u8, v & 0x07FF);
    let (style, steps) = match sq & 0x1F {
        0 => (
            QuantStyle::None,
            f.data.iter().map(|&b| (b >> 3, 0)).collect::<Vec<_>>(),
        ),
        1 => (QuantStyle::Derived, vec![split(f.u16()?)]),
        2 => (
            QuantStyle::Expounded,
            f.data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| split(p.iter().fold(0, |v, &b| (v << 8) | u16::from(b))))
                .collect(),
        ),
        _ => return Err(Error::InvalidMarker("unknown quantisation style")),
    };
    if steps.is_empty() {
        return Err(Error::InvalidMarker("quantisation segment has no steps"));
    }
    Ok(Arc::new(Quant {
        style,
        guard_bits: sq >> 5,
        steps,
    }))
}

/// Volumes that can match no packet are dropped.
fn parse_poc(payload: &[u8], csiz: u16, volumes: &mut Vec<Volume>) -> Result<(), Error> {
    let mut f = Fields { data: payload };
    while !f.data.is_empty() {
        let res_start = f.u8()?;
        let comp_start = f.component(csiz)?;
        let layer_end = f.u16()?;
        let res_end = f.u8()?.min(33);
        let mut comp_end = f.component(csiz)?;
        if comp_end == 0 && csiz < 257 {
            comp_end = 256;
        }
        let progression = f.u8()?;
        if progression > 4 {
            return Err(Error::InvalidMarker("POC progression order out of range"));
        }
        let comp_end = comp_end.min(csiz);
        let useful = res_start < res_end && comp_start < comp_end && layer_end > 0;
        if useful && volumes.len() < MAX_VOLUMES {
            volumes.push(Volume {
                res_start,
                res_end,
                comp_start,
                comp_end,
                layer_end,
                progression,
            });
        }
    }
    Ok(())
}

impl<'a> MarkerSet<'a> {
    /// Record one marker segment; unknown and informational ones are ignored.
    fn add(&mut self, marker: u16, payload: &'a [u8], csiz: u16) -> Result<(), Error> {
        let mut f = Fields { data: payload };
        match marker {
            MARKER_COD => self.cod = Some(parse_cod(payload)?),
            MARKER_COC => {
                let c = f.component(csiz)?;
                let custom_precincts = f.u8()? & 1 != 0;
                self.cocs.push((c, parse_coding(&mut f, custom_precincts)?));
            }
            MARKER_QCD => self.qcd = Some(parse_quant(&mut f)?),
            MARKER_QCC => {
                let c = f.component(csiz)?;
                self.qccs.push((c, parse_quant(&mut f)?));
            }
            MARKER_RGN => {
                let c = f.component(csiz)?;
                let style = f.u8()?;
                let shift = f.u8()?;
                if style != 0 || shift > 37 {
                    return Err(Error::InvalidMarker("RGN style or shift out of range"));
                }
                self.rgns.push((c, shift));
            }
            MARKER_POC => parse_poc(payload, csiz, &mut self.volumes)?,
            MARKER_PPM | MARKER_PPT => {
                let z = f.u8()?;
                self.packed_headers.push((z, f.data));
            }
            _ => {}
        }
        Ok(())
    }
}

/// Read marker segments from `pos` until `stop(marker)`, and return the position of that marker.
/// Segments with unusable contents are skipped; the error is for losing the way, at the position
/// given. The first reason to complain is left in `complaint` in either case.
fn read_segments<'a>(
    data: &'a [u8],
    mut pos: usize,
    csiz: u16,
    set: &mut MarkerSet<'a>,
    complaint: &mut Option<Error>,
    stop: impl Fn(u16) -> bool,
) -> Result<usize, usize> {
    loop {
        let reason = match u16_at(data, pos) {
            None => Error::UnexpectedEof,
            Some(marker) if stop(marker) => return Ok(pos),
            // Reserved markers without a length field (Table A.1).
            Some(0xFF30..=0xFF3F) => {
                pos += 2;
                continue;
            }
            Some(0..=0xFEFF) => Error::InvalidMarker("marker expected in header"),
            Some(marker) => match u16_at(data, pos + 2).map(usize::from) {
                None => Error::UnexpectedEof,
                Some(0 | 1) => Error::InvalidMarker("marker segment length below 2"),
                Some(len) => {
                    let end = pos + 2 + len;
                    if let Some(payload) = data.get(pos + 4..end) {
                        if let Err(error) = set.add(marker, payload, csiz) {
                            complaint.get_or_insert(error);
                        }
                        pos = end;
                        continue;
                    }
                    Error::UnexpectedEof
                }
            },
        };
        complaint.get_or_insert(reason);
        return Err(pos);
    }
}

/// Parse the main header. Returns it with the position of the first tile-part.
pub(crate) fn parse_main_header(data: &[u8]) -> Result<(MainHeader<'_>, usize), Error> {
    if u16_at(data, 0) != Some(MARKER_SOC) {
        return Err(Error::InvalidFormat("codestream does not start with SOC"));
    }
    if u16_at(data, 2).ok_or(Error::UnexpectedEof)? != MARKER_SIZ {
        return Err(Error::MissingMarker("SIZ"));
    }
    let siz_end = 4 + usize::from(u16_at(data, 4).ok_or(Error::UnexpectedEof)?);
    let siz = parse_siz(data.get(6..siz_end).ok_or(Error::UnexpectedEof)?)?;
    let csiz = siz.components.len() as u16;

    let mut set = MarkerSet::default();
    let mut complaint = None;
    let is_end = |m| m == MARKER_SOT || m == MARKER_EOC;
    let end = read_segments(data, siz_end, csiz, &mut set, &mut complaint, is_end);
    // When lost, the next tile-part is the only thing that can be recognised.
    let pos = end.unwrap_or_else(|at| find_sot(data, at, siz.num_tiles).unwrap_or(data.len()));

    // The essential segments decide whether the header was readable.
    let missing = |name| complaint.clone().unwrap_or(Error::MissingMarker(name));
    let Some((global, coding)) = set.cod.clone() else {
        return Err(missing("COD"));
    };
    let Some(quant) = set.qcd.clone() else {
        return Err(missing("QCD"));
    };
    let n = usize::from(csiz);
    let mut params = Params {
        global,
        coding: vec![coding; n],
        quant: vec![quant; n],
        roi_shift: vec![0; n],
        volumes: Vec::new(),
    };
    params.overlay(&set);
    let header = MainHeader {
        siz,
        params,
        ppm: set.packed_headers,
    };
    Ok((header, pos))
}

/// Find the next plausible SOT marker segment. Inside packet data 0xFF is never followed by a byte
/// above 0x8F, so a match is not a coincidence.
fn find_sot(data: &[u8], from: usize, num_tiles: u32) -> Option<usize> {
    let rest = data.get(from..)?;
    rest.windows(12)
        .position(|w| {
            w.starts_with(&[0xFF, 0x90, 0x00, 0x0A])
                && u16_at(w, 4).is_some_and(|isot| u32::from(isot) < num_tiles)
        })
        .map(|i| from + i)
}

/// Collect the tile-parts in codestream order. Damage never fails: it loses the tile-parts that
/// cannot be recognised and no others.
pub(crate) fn scan_tile_parts<'a>(
    data: &'a [u8],
    start: usize,
    main: &MainHeader<'a>,
) -> Vec<TilePart<'a>> {
    let csiz = main.siz.components.len() as u16;
    let num_tiles = main.siz.num_tiles;
    let mut parts = Vec::new();
    let mut pos = start;
    let mut bad = 0;

    while let Some(marker) = u16_at(data, pos) {
        if marker == MARKER_EOC {
            break;
        }
        let sot = (marker == MARKER_SOT && u16_at(data, pos + 2) == Some(10))
            .then(|| data.get(pos + 4..pos + 12))
            .flatten();
        let Some(&[i0, i1, p0, p1, p2, p3, index, _]) = sot else {
            let Some(next) = find_sot(data, pos + 1, num_tiles) else {
                break;
            };
            pos = next;
            continue;
        };
        let tile_idx = u16::from_be_bytes([i0, i1]);
        let length = u32::from_be_bytes([p0, p1, p2, p3]) as usize;

        // Psot 0 means "up to the end of the codestream".
        let declared_end = match length {
            0 => data.len(),
            n => pos.saturating_add(n).min(data.len()),
        };
        let mut set = MarkerSet::default();
        let header = data.get(..declared_end).unwrap_or(data);
        let is_end = |m| m == MARKER_SOD;
        let header_end = read_segments(header, pos + 12, csiz, &mut set, &mut None, is_end);
        let Ok(sod) = header_end else {
            bad += 1;
            match find_sot(data, pos + 12, num_tiles) {
                Some(next) if bad <= MAX_BAD_TILE_PARTS => {
                    pos = next;
                    continue;
                }
                _ => break,
            }
        };
        let body_start = sod + 2;

        // A length that does not lead to a marker is wrong: end at the next tile-part instead.
        let follows = u16_at(data, declared_end);
        let end = if declared_end == data.len()
            || follows == Some(MARKER_SOT)
            || follows == Some(MARKER_EOC)
        {
            declared_end
        } else {
            find_sot(data, body_start, num_tiles).unwrap_or(declared_end)
        };
        let mut body = data.get(body_start..end).unwrap_or(&[]);
        if length == 0 {
            body = body.strip_suffix(&[0xFF, 0xD9]).unwrap_or(body);
        }

        if u32::from(tile_idx) < num_tiles {
            let has_markers = set.cod.is_some()
                || set.qcd.is_some()
                || !(set.cocs.is_empty()
                    && set.qccs.is_empty()
                    && set.rgns.is_empty()
                    && set.volumes.is_empty()
                    && set.packed_headers.is_empty());
            parts.push(TilePart {
                tile_idx,
                index,
                markers: has_markers.then(|| Box::new(set)),
                body,
            });
        }
        pos = end.max(body_start);
    }
    parts
}

/// Parameters in force for a tile, given its tile-parts in order.
pub(crate) fn tile_params(main: &Params, parts: &[&TilePart<'_>]) -> Params {
    let mut params = main.clone();
    for (i, part) in parts.iter().enumerate() {
        let Some(set) = &part.markers else { continue };
        if i == 0 {
            params.overlay(set);
        } else {
            // Only POC may appear past the first tile-part: it adds volumes after the known ones.
            let room = MAX_VOLUMES.saturating_sub(params.volumes.len());
            params.volumes.extend(set.volumes.iter().take(room));
        }
    }
    params
}

/// Stable order by TPsot, for streams that store the tile-parts of a tile out of order.
pub(crate) fn sort_tile_parts<T>(parts: &mut [(&TilePart<'_>, T)]) {
    parts.sort_by_key(|(part, _)| part.index);
}

/// Packet headers relocated to the main header (PPM), split by tile-part.
pub(crate) struct PackedMainHeaders {
    data: Vec<u8>,
    /// Start and end of each tile-part's headers within `data`.
    ranges: Vec<(usize, usize)>,
}

impl PackedMainHeaders {
    /// `None` when the codestream has no PPM marker segment.
    pub fn new(main: &MainHeader<'_>) -> Option<Self> {
        if main.ppm.is_empty() {
            return None;
        }
        let mut chunks = main.ppm.clone();
        chunks.sort_by_key(|&(z, _)| z);
        // Nppm and Ippm run on from one marker segment to the next.
        let mut data = Vec::with_capacity(chunks.iter().map(|(_, d)| d.len()).sum());
        for (_, chunk) in chunks {
            data.extend_from_slice(chunk);
        }
        let mut ranges = Vec::new();
        let mut pos = 0usize;
        while let Some(&[a, b, c, d]) = data.get(pos..pos + 4) {
            let start = pos + 4;
            let len = u32::from_be_bytes([a, b, c, d]) as usize;
            pos = start.saturating_add(len).min(data.len());
            ranges.push((start, pos));
        }
        Some(Self { data, ranges })
    }

    /// Headers of the `n`th tile-part of the codestream.
    pub fn tile_part(&self, n: usize) -> &[u8] {
        self.ranges
            .get(n)
            .and_then(|&(start, end)| self.data.get(start..end))
            .unwrap_or(&[])
    }
}
