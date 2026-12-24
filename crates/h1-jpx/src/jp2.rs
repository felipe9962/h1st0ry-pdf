//! The JP2 container (ITU-T T.800 Annex I), and what JPX files (T.801 Annex M) share with it.
//!
//! Only the codestream is indispensable. Everything else is read with tolerance: a box that makes
//! no sense is ignored.

use crate::ColorSpace;
use crate::error::Error;

/// Superbox nesting followed: `jp2h`, or `jplh` with `cgrp` in JPX files.
const MAX_DEPTH: u8 = 2;
/// A palette has at most 255 columns, and channels beyond a handful serve no purpose here.
const MAX_CHANNELS: usize = 1024;

/// What the `colr` boxes say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorSpec {
    Unknown,
    Enumerated(ColorSpace),
    /// Data colour space signature of an ICC profile, if the profile is long enough to have one.
    Icc(Option<[u8; 4]>),
}

/// The `pclr` box.
#[derive(Debug, Clone)]
pub(crate) struct Palette {
    /// Columns of 8-bit values, all of the same length, at least 1.
    pub columns: Vec<Vec<u8>>,
}

/// An entry of the `cmap` box.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mapping {
    pub component: u16,
    /// `None` for a component used as it is.
    pub palette_column: Option<u8>,
}

/// An entry of the `cdef` box.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Definition {
    pub channel: u16,
    /// 0 colour, 1 opacity, 2 premultiplied opacity, 65535 unspecified.
    pub kind: u16,
    /// 0 the whole image, 1.. the number of a colour, 65535 nothing.
    pub association: u16,
}

#[derive(Debug, Clone)]
pub(crate) struct Container<'a> {
    pub color: ColorSpec,
    pub palette: Option<Palette>,
    pub mappings: Vec<Mapping>,
    pub definitions: Vec<Definition>,
    pub codestream: &'a [u8],
}

/// Locate the codestream in `data`, and read what a container says about its components.
pub(crate) fn parse_container(data: &[u8]) -> Result<Container<'_>, Error> {
    let mut file = Container {
        color: ColorSpec::Unknown,
        palette: None,
        mappings: Vec::new(),
        definitions: Vec::new(),
        codestream: data,
    };
    if data.starts_with(&[0xFF, 0x4F]) {
        return Ok(file);
    }
    if data.len() < 12 {
        return Err(Error::UnexpectedEof);
    }

    let mut codestream = None;
    for (kind, payload) in Boxes(data) {
        match &kind {
            b"jp2c" if codestream.is_none() && payload.starts_with(&[0xFF, 0x4F]) => {
                codestream = Some(payload);
            }
            _ => file.read_header_box(kind, payload, 0),
        }
    }
    // With damaged boxes, look for SOC followed by SIZ.
    let codestream = codestream.or_else(|| {
        let start = data
            .windows(4)
            .position(|w| w == [0xFF, 0x4F, 0xFF, 0x51])?;
        data.get(start..)
    });
    file.codestream = codestream.ok_or(Error::InvalidFormat("no JPEG 2000 codestream"))?;
    Ok(file)
}

/// The boxes of a superbox or file: `(type, contents)`. Lengths that run past the end are cut.
struct Boxes<'a>(&'a [u8]);

impl<'a> Iterator for Boxes<'a> {
    type Item = ([u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let data = self.0;
        let &[l0, l1, l2, l3, t0, t1, t2, t3] = data.get(..8)? else {
            return None;
        };
        let (header, length) = match u32::from_be_bytes([l0, l1, l2, l3]) {
            0 => (8, data.len()),
            1 => {
                let bytes: [u8; 8] = data.get(8..16)?.try_into().ok()?;
                let length = u64::from_be_bytes(bytes);
                (16, usize::try_from(length).unwrap_or(usize::MAX))
            }
            n => (8, n as usize),
        };
        if length < header {
            return None;
        }
        let end = length.min(data.len());
        let payload = data.get(header..end)?;
        self.0 = data.get(end..)?;
        Some(([t0, t1, t2, t3], payload))
    }
}

fn u16_at(data: &[u8], pos: usize) -> Option<u16> {
    let bytes = data.get(pos..pos + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

impl Container<'_> {
    /// Read a box that describes the image; the first one of each type counts.
    ///
    /// `ihdr` and `bpcc` repeat what the codestream says, and the codestream is right.
    fn read_header_box(&mut self, kind: [u8; 4], payload: &[u8], depth: u8) {
        match &kind {
            b"jp2h" | b"jpch" | b"jplh" | b"cgrp" if depth < MAX_DEPTH => {
                for (kind, payload) in Boxes(payload) {
                    self.read_header_box(kind, payload, depth + 1);
                }
            }
            b"colr" if self.color == ColorSpec::Unknown => {
                self.color = parse_colr(payload).unwrap_or(ColorSpec::Unknown);
            }
            b"pclr" if self.palette.is_none() => self.palette = parse_pclr(payload),
            b"cmap" if self.mappings.is_empty() => {
                self.mappings = payload
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take(MAX_CHANNELS)
                    .filter_map(|e| {
                        Some(Mapping {
                            component: u16_at(e, 0)?,
                            palette_column: (*e.get(2)? == 1).then_some(*e.get(3)?),
                        })
                    })
                    .collect();
            }
            b"cdef" if self.definitions.is_empty() => {
                let count = usize::from(u16_at(payload, 0).unwrap_or(0));
                self.definitions = payload
                    .get(2..)
                    .unwrap_or(&[])
                    .as_chunks::<6>()
                    .0
                    .iter()
                    .take(count.min(MAX_CHANNELS))
                    .filter_map(|e| {
                        Some(Definition {
                            channel: u16_at(e, 0)?,
                            kind: u16_at(e, 2)?,
                            association: u16_at(e, 4)?,
                        })
                    })
                    .collect();
            }
            _ => {}
        }
    }
}

fn parse_colr(payload: &[u8]) -> Option<ColorSpec> {
    let (header, rest) = payload.split_at_checked(3)?;
    match header.first()? {
        1 => {
            let value: [u8; 4] = rest.get(..4)?.try_into().ok()?;
            let space = match u32::from_be_bytes(value) {
                12 => ColorSpace::Cmyk,
                14 => ColorSpace::Lab,
                16 => ColorSpace::Rgb,
                17 => ColorSpace::Gray,
                18 => ColorSpace::Ycc,
                _ => return None,
            };
            Some(ColorSpec::Enumerated(space))
        }
        // Restricted and any ICC profile.
        2 | 3 => {
            let signature = rest.get(16..20).and_then(|s| s.try_into().ok());
            Some(ColorSpec::Icc(signature))
        }
        _ => None,
    }
}

fn parse_pclr(payload: &[u8]) -> Option<Palette> {
    let entries = usize::from(u16_at(payload, 0)?);
    let count = usize::from(*payload.get(2)?);
    if !(1..=1024).contains(&entries) || count == 0 {
        return None;
    }
    let depths = payload.get(3..3 + count)?;
    let data = payload.get(3 + count..)?;

    let mut row_len = 0;
    let mut layout = Vec::with_capacity(count);
    for &b in depths {
        let bits = (b & 0x7F) + 1;
        if bits > 38 {
            return None;
        }
        let bytes = usize::from(bits.div_ceil(8));
        layout.push((row_len..row_len + bytes, bits, b & 0x80 != 0));
        row_len += bytes;
    }
    let columns: Vec<Vec<u8>> = layout
        .into_iter()
        .map(|(range, bits, signed)| {
            data.chunks_exact(row_len)
                .take(entries)
                .filter_map(|row| row.get(range.clone()))
                .map(|field| {
                    let value = field.iter().fold(0, |v, &b| (v << 8) | u64::from(b));
                    let max = (1 << bits) - 1;
                    // Moving the range of a signed value up is flipping its top bit.
                    let value = (value & max) ^ (u64::from(signed) << (bits - 1));
                    crate::color::scale_to_u8(value, max)
                })
                .collect()
        })
        .collect();
    columns
        .first()
        .is_some_and(|c| !c.is_empty())
        .then_some(Palette { columns })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxes_stop_at_nonsense_and_cut_long_ones() {
        let mut data = vec![0, 0, 0, 9, b'a', b'b', b'c', b'd', 7];
        data.extend([0, 0, 1, 0, b'l', b'o', b'n', b'g', 1, 2]);
        let boxes: Vec<_> = Boxes(&data).collect();
        assert_eq!(boxes, [(*b"abcd", &[7][..]), (*b"long", &[1, 2][..])]);
        assert_eq!(Boxes(&[0, 0, 0, 5, 1, 2, 3, 4, 5]).count(), 0);
        assert_eq!(Boxes(&[0, 0, 0, 1, 1, 2, 3, 4, 0]).count(), 0);
    }

    #[test]
    fn palette_columns_are_scaled_and_signed() {
        // Two entries; columns: 4 bits unsigned, 8 bits signed, 12 bits unsigned.
        let payload = [0, 2, 3, 3, 0x87, 11, 15, 0x80, 0x0F, 0xFF, 0, 0x7F, 0, 0];
        let palette = parse_pclr(&payload).unwrap();
        assert_eq!(palette.columns, [[255, 0], [0, 255], [255, 0]]);
    }
}
