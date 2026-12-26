//! JPEG marker constants, header parsers (SOF, DQT, DHT, DRI, DNL, SOS, APP0, APP14),
//! and standard ITU-T T.81 Annex K Huffman tables.

use crate::Error;

pub const M_SOF0: u8 = 0xC0;
pub const M_SOF1: u8 = 0xC1;
pub const M_SOF2: u8 = 0xC2;
pub const M_SOF3: u8 = 0xC3;
pub const M_DHT: u8 = 0xC4;
pub const M_SOF5: u8 = 0xC5;
pub const M_SOF6: u8 = 0xC6;
pub const M_SOF7: u8 = 0xC7;
pub const M_JPG: u8 = 0xC8;
pub const M_SOF9: u8 = 0xC9;
pub const M_SOF10: u8 = 0xCA;
pub const M_SOF11: u8 = 0xCB;
pub const M_DAC: u8 = 0xCC;
pub const M_SOF13: u8 = 0xCD;
pub const M_SOF14: u8 = 0xCE;
pub const M_SOF15: u8 = 0xCF;

pub const M_RST0: u8 = 0xD0;
pub const M_RST7: u8 = 0xD7;
pub const M_SOI: u8 = 0xD8;
pub const M_EOI: u8 = 0xD9;
pub const M_SOS: u8 = 0xDA;
pub const M_DQT: u8 = 0xDB;
pub const M_DNL: u8 = 0xDC;
pub const M_DRI: u8 = 0xDD;
pub const M_DHP: u8 = 0xDE;

pub const M_APP0: u8 = 0xE0;
pub const M_APP14: u8 = 0xEE;
pub const M_TEM: u8 = 0x01;

/// Natural (row-major 8x8) index corresponding to each zigzag scan index `0..64`.
pub const ZIGZAG_TO_NATURAL: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10,
    17, 24, 32, 25, 18, 11, 4, 5,
    12, 19, 26, 33, 40, 48, 41, 34,
    27, 20, 13, 6, 7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36,
    29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46,
    53, 60, 61, 54, 47, 55, 62, 63,
];

#[derive(Debug, Clone, Copy)]
pub struct ComponentSpec {
    pub id: u8,
    pub h_samp: u8,
    pub v_samp: u8,
    pub qtable_id: u8,
}

#[derive(Debug, Clone)]
pub struct FrameHeader {
    pub width: u32,
    pub height: u32,
    pub precision: u8,
    pub progressive: bool,
    pub components: Vec<ComponentSpec>,
    pub h_max: u8,
    pub v_max: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct ScanComponent {
    /// Index into `FrameHeader::components`.
    pub comp_idx: usize,
    pub dc_table: u8,
    pub ac_table: u8,
}

#[derive(Debug, Clone)]
pub struct ScanHeader {
    pub components: Vec<ScanComponent>,
    pub ss: u8,
    pub se: u8,
    pub ah: u8,
    pub al: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct QuantTable {
    /// Stored in **natural (row-major)** 8x8 order for progressive dequantization.
    pub values: [u16; 64],
    /// Stored in **zigzag scan** order for fast sequential dequantization.
    pub zigzag: [u16; 64],
}

impl Default for QuantTable {
    fn default() -> Self {
        Self {
            values: [1; 64],
            zigzag: [1; 64],
        }
    }
}

/// Returns true if the marker has no length/payload segment.
#[inline]
pub fn is_standalone_marker(m: u8) -> bool {
    m == M_SOI || m == M_EOI || m == M_TEM || (M_RST0..=M_RST7).contains(&m)
}

/// Returns true if the marker is a supported SOF (SOF0, SOF1, SOF2).
#[inline]
pub fn is_supported_sof(m: u8) -> bool {
    m == M_SOF0 || m == M_SOF1 || m == M_SOF2
}

/// Returns true if the marker is an unsupported SOF (lossless, differential, arithmetic, DHP).
#[inline]
pub fn is_unsupported_sof(m: u8) -> bool {
    matches!(
        m,
        M_SOF3
            | M_SOF5
            | M_SOF6
            | M_SOF7
            | M_JPG
            | M_SOF9
            | M_SOF10
            | M_SOF11
            | M_SOF13
            | M_SOF14
            | M_SOF15
            | M_DHP
    )
}

/// Where the first `0xFF` at or after `from` is, or the length of `data` when there is none:
/// eight bytes at a look.
fn next_ff(data: &[u8], from: usize) -> usize {
    const LOW: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let mut p = from.min(data.len());
    while let Some(eight) = data.get(p..p + 8) {
        let w = u64::from_le_bytes([eight[0], eight[1], eight[2], eight[3], eight[4], eight[5], eight[6], eight[7]]);
        // A byte of `!w` is zero where one of `w` is 0xFF: the lowest such byte is marked, and no
        // byte below it is.
        let hit = (!w).wrapping_sub(LOW) & w & HIGH;
        if hit != 0 {
            return p + (hit.trailing_zeros() >> 3) as usize;
        }
        p += 8;
    }
    while p < data.len() && data[p] != 0xFF {
        p += 1;
    }
    p
}

/// Scans forward in `data` starting at `*pos` to find the next JPEG marker byte.
/// Skips garbage bytes, stuffed `0xFF 0x00`, and consecutive `0xFF` fill bytes.
/// Returns `Ok(Some(marker))` with `*pos` pointing immediately after the marker byte,
/// or `Ok(None)` if EOF is reached.
pub fn next_marker(data: &[u8], pos: &mut usize) -> Option<u8> {
    let mut p = *pos;
    let len = data.len();
    while p < len {
        // Scan for 0xFF
        if data[p] != 0xFF {
            p = next_ff(data, p + 1);
            continue;
        }
        // Skip consecutive 0xFF fill bytes
        while p < len && data[p] == 0xFF {
            p += 1;
        }
        if p >= len {
            *pos = len;
            return None;
        }
        let m = data[p];
        p += 1;
        if m == 0x00 {
            // Stuffed byte, not a marker; keep scanning
            continue;
        }
        *pos = p;
        return Some(m);
    }
    *pos = len;
    None
}

/// Reads the 2-byte segment length and returns the payload slice (of length `Lp - 2`),
/// advancing `*pos` past the segment.
/// Returns `Ok(None)` if truncated by EOF, or `Err` if `Lp < 2`.
pub fn read_segment<'a>(data: &'a [u8], pos: &mut usize) -> Result<Option<&'a [u8]>, Error> {
    if *pos + 2 > data.len() {
        *pos = data.len();
        return Ok(None);
    }
    let seg_len = u16::from_be_bytes([data[*pos], data[*pos + 1]]) as usize;
    if seg_len < 2 {
        return Err(Error::InvalidFormat("marker segment length < 2"));
    }
    let payload_start = *pos + 2;
    let payload_len = seg_len - 2;
    let Some(end) = payload_start.checked_add(payload_len) else {
        *pos = data.len();
        return Ok(None);
    };
    if end > data.len() {
        *pos = data.len();
        return Ok(None);
    }
    *pos = end;
    Ok(Some(&data[payload_start..end]))
}

pub fn parse_sof(marker: u8, payload: &[u8]) -> Result<FrameHeader, Error> {
    if payload.len() < 6 {
        return Err(Error::InvalidFormat("SOF segment too short"));
    }
    let precision = payload[0];
    let height = u16::from_be_bytes([payload[1], payload[2]]) as u32;
    let width = u16::from_be_bytes([payload[3], payload[4]]) as u32;
    let num_comp = payload[5] as usize;

    if precision == 0 {
        return Err(Error::InvalidFormat("SOF precision is zero"));
    }
    if width == 0 {
        return Err(Error::InvalidFormat("SOF width is zero"));
    }
    if num_comp == 0 {
        return Err(Error::InvalidFormat("SOF has zero components"));
    }
    if payload.len() != 6 + num_comp * 3 {
        return Err(Error::InvalidFormat("SOF length mismatch"));
    }

    let mut components = Vec::with_capacity(num_comp);
    let mut h_max = 1u8;
    let mut v_max = 1u8;

    for i in 0..num_comp {
        let base = 6 + i * 3;
        let id = payload[base];
        let hv = payload[base + 1];
        let h_samp = hv >> 4;
        let v_samp = hv & 0x0F;
        let qtable_id = payload[base + 2];

        if !(1..=4).contains(&h_samp) || !(1..=4).contains(&v_samp) {
            return Err(Error::InvalidFormat("sampling factor out of 1..=4 range"));
        }
        if qtable_id > 3 {
            return Err(Error::InvalidFormat("quantization table selector > 3"));
        }
        if components.iter().any(|c: &ComponentSpec| c.id == id) {
            return Err(Error::InvalidFormat("duplicate component ID in SOF"));
        }

        h_max = h_max.max(h_samp);
        v_max = v_max.max(v_samp);
        components.push(ComponentSpec {
            id,
            h_samp,
            v_samp,
            qtable_id,
        });
    }

    Ok(FrameHeader {
        width,
        height,
        precision,
        progressive: marker == M_SOF2,
        components,
        h_max,
        v_max,
    })
}

pub fn parse_dqt(payload: &[u8], qtables: &mut [Option<QuantTable>; 4]) -> Result<(), Error> {
    let mut p = 0;
    while p < payload.len() {
        let pq_tq = payload[p];
        p += 1;
        let pq = pq_tq >> 4;
        let tq = (pq_tq & 0x0F) as usize;
        if tq > 3 {
            return Err(Error::InvalidFormat("DQT table id > 3"));
        }
        let mut table = QuantTable {
            values: [0; 64],
            zigzag: [0; 64],
        };
        match pq {
            0 => {
                if p + 64 > payload.len() {
                    return Err(Error::InvalidFormat("truncated 8-bit DQT table"));
                }
                for k in 0..64 {
                    let v = u16::from(payload[p + k]);
                    if v == 0 {
                        return Err(Error::InvalidFormat("zero entry in DQT table"));
                    }
                    table.zigzag[k] = v;
                    table.values[ZIGZAG_TO_NATURAL[k] as usize] = v;
                }
                p += 64;
            }
            1 => {
                if p + 128 > payload.len() {
                    return Err(Error::InvalidFormat("truncated 16-bit DQT table"));
                }
                for k in 0..64 {
                    let v = u16::from_be_bytes([payload[p + 2 * k], payload[p + 2 * k + 1]]);
                    if v == 0 {
                        return Err(Error::InvalidFormat("zero entry in 16-bit DQT table"));
                    }
                    table.zigzag[k] = v;
                    table.values[ZIGZAG_TO_NATURAL[k] as usize] = v;
                }
                p += 128;
            }
            _ => return Err(Error::InvalidFormat("invalid DQT precision")),
        }
        qtables[tq] = Some(table);
    }
    Ok(())
}

pub fn parse_dri(payload: &[u8]) -> Result<u32, Error> {
    if payload.len() != 2 {
        return Err(Error::InvalidFormat("DRI segment length != 4"));
    }
    Ok(u32::from(u16::from_be_bytes([payload[0], payload[1]])))
}

pub fn parse_dnl(payload: &[u8]) -> Result<u32, Error> {
    if payload.len() != 2 {
        return Err(Error::InvalidFormat("DNL segment length != 4"));
    }
    Ok(u32::from(u16::from_be_bytes([payload[0], payload[1]])))
}

pub fn parse_app0_jfif(payload: &[u8]) -> bool {
    payload.len() >= 14 && &payload[0..5] == b"JFIF\0"
}

pub fn parse_app14_adobe(payload: &[u8]) -> Option<u8> {
    if payload.len() >= 12 && &payload[0..5] == b"Adobe" {
        Some(payload[11])
    } else {
        None
    }
}

pub fn parse_sos(payload: &[u8], frame: &FrameHeader) -> Result<ScanHeader, Error> {
    if payload.is_empty() {
        return Err(Error::InvalidFormat("empty SOS segment"));
    }
    let ns = payload[0] as usize;
    if ns == 0 || ns > 4 || ns > frame.components.len() {
        return Err(Error::InvalidFormat("invalid component count in SOS"));
    }
    if payload.len() != 1 + ns * 2 + 3 {
        return Err(Error::InvalidFormat("SOS length mismatch"));
    }

    let mut components = Vec::with_capacity(ns);
    for i in 0..ns {
        let cs = payload[1 + i * 2];
        let td_ta = payload[2 + i * 2];
        let dc_table = td_ta >> 4;
        let ac_table = td_ta & 0x0F;
        if dc_table > 3 || ac_table > 3 {
            return Err(Error::InvalidFormat("Huffman table selector > 3 in SOS"));
        }
        let Some(comp_idx) = frame.components.iter().position(|c| c.id == cs) else {
            return Err(Error::InvalidFormat("SOS references unknown component ID"));
        };
        if components
            .iter()
            .any(|sc: &ScanComponent| sc.comp_idx == comp_idx)
        {
            return Err(Error::InvalidFormat("duplicate component in SOS"));
        }
        components.push(ScanComponent {
            comp_idx,
            dc_table,
            ac_table,
        });
    }

    let tail = 1 + ns * 2;
    let mut ss = payload[tail];
    let mut se = payload[tail + 1];
    let ah_al = payload[tail + 2];
    let mut ah = ah_al >> 4;
    let mut al = ah_al & 0x0F;

    if frame.progressive {
        if ss > 63 || se > 63 || ss > se {
            return Err(Error::InvalidFormat("invalid progressive spectral range"));
        }
        if ss == 0 && se != 0 {
            return Err(Error::InvalidFormat("progressive DC scan must have Se == 0"));
        }
        if ss > 0 && ns != 1 {
            return Err(Error::InvalidFormat("progressive AC scan must have Ns == 1"));
        }
        if ah > 13 || al > 13 {
            return Err(Error::InvalidFormat("invalid progressive bit position"));
        }
        if ah > 0 && ah != al + 1 {
            return Err(Error::InvalidFormat(
                "progressive refinement scan must have Ah == Al + 1",
            ));
        }
    } else {
        // A sequential scan always codes the whole block at full precision; writers that leave
        // other values here are read by every decoder as if they had written these.
        (ss, se, ah, al) = (0, 63, 0, 0);
    }

    Ok(ScanHeader {
        components,
        ss,
        se,
        ah,
        al,
    })
}

// ============================================================================
// Standard ITU-T T.81 Annex K Huffman tables (fallback when DHT is absent)
// ============================================================================

/// Table K.3: Luminance DC differences
pub const STD_DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
pub const STD_DC_LUMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

/// Table K.4: Chrominance DC differences
pub const STD_DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
pub const STD_DC_CHROMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

/// Table K.5: Luminance AC coefficients
pub const STD_AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
pub const STD_AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12,
    0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08,
    0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16,
    0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
    0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59,
    0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79,
    0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98,
    0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6,
    0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4,
    0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA,
    0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

/// Table K.6: Chrominance AC coefficients
pub const STD_AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
pub const STD_AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21,
    0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91,
    0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34,
    0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38,
    0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58,
    0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78,
    0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96,
    0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4,
    0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2,
    0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9,
    0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];
