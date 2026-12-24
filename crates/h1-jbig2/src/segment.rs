//! Splitting a stream into segments (T.88 7.2 and Annex D).

use crate::Error;
use crate::bitmap::CombineOp;
use crate::bits::ByteReader;

/// Segment types (7.3).
pub(crate) mod kind {
    pub const SYMBOL_DICTIONARY: u8 = 0;
    pub const INTERMEDIATE_TEXT: u8 = 4;
    pub const IMMEDIATE_TEXT: u8 = 6;
    pub const IMMEDIATE_LOSSLESS_TEXT: u8 = 7;
    pub const PATTERN_DICTIONARY: u8 = 16;
    pub const INTERMEDIATE_HALFTONE: u8 = 20;
    pub const IMMEDIATE_HALFTONE: u8 = 22;
    pub const IMMEDIATE_LOSSLESS_HALFTONE: u8 = 23;
    pub const INTERMEDIATE_GENERIC: u8 = 36;
    pub const IMMEDIATE_GENERIC: u8 = 38;
    pub const IMMEDIATE_LOSSLESS_GENERIC: u8 = 39;
    pub const INTERMEDIATE_REFINEMENT: u8 = 40;
    pub const IMMEDIATE_REFINEMENT: u8 = 42;
    pub const IMMEDIATE_LOSSLESS_REFINEMENT: u8 = 43;
    pub const PAGE_INFORMATION: u8 = 48;
    pub const END_OF_PAGE: u8 = 49;
    pub const END_OF_STRIPE: u8 = 50;
    pub const END_OF_FILE: u8 = 51;
    pub const TABLES: u8 = 53;
}

/// A segment header (7.2).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Header<'a> {
    pub number: u32,
    pub kind: u8,
    /// The page the segment belongs to; 0 for none in particular.
    pub page: u32,
    /// The numbers of the segments this one refers to, `reference_size` bytes each.
    references: &'a [u8],
    reference_size: usize,
    /// `None` when the length is unknown.
    data_len: Option<u32>,
}

impl<'a> Header<'a> {
    fn parse(fields: &mut ByteReader<'a>) -> Result<Self, Error> {
        let number = fields.u32()?;
        let flags = fields.u8()?;
        let short = fields.clone().u8()?;
        let count = match short >> 5 {
            7 => {
                let count = fields.u32()? & 0x1FFF_FFFF;
                // Retention flags, one bit for this segment and each of the others.
                fields.take((count as usize + 1).div_ceil(8))?;
                count
            }
            count @ 0..=4 => {
                fields.u8()?;
                count.into()
            }
            _ => return Err(Error::InvalidHeader("invalid count of referred segments")),
        };
        let reference_size = match number {
            0..=256 => 1,
            257..=65536 => 2,
            _ => 4,
        };
        let references = fields.take(
            (count as usize)
                .checked_mul(reference_size)
                .ok_or(Error::UnexpectedEof)?,
        )?;
        let page = match flags & 0x40 {
            0 => fields.u8()?.into(),
            _ => fields.u32()?,
        };
        let data_len = fields.u32()?;
        Ok(Self {
            number,
            kind: flags & 0x3F,
            page,
            references,
            reference_size,
            data_len: (data_len != u32::MAX).then_some(data_len),
        })
    }

    /// The numbers of the segments this one refers to.
    pub fn references(&self) -> impl Iterator<Item = u32> + use<'a> {
        self.references
            .chunks_exact(self.reference_size)
            .map(|bytes| bytes.iter().fold(0, |n, &byte| n << 8 | u32::from(byte)))
    }
}

/// A segment with its data.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Segment<'a> {
    pub header: Header<'a>,
    pub data: &'a [u8],
    /// The stream ends before the segment does.
    pub truncated: bool,
    /// Number of rows, for a generic region that was written before knowing it.
    pub rows: Option<u32>,
}

/// The segments of a stream, up to the end-of-file segment if there is one.
pub(crate) struct Segments<'a> {
    headers: ByteReader<'a>,
    /// Where the data of the next segment is, unless it follows the header.
    data: Option<ByteReader<'a>>,
    ended: bool,
}

/// The file header ID string (D.4.1).
const FILE_ID: [u8; 8] = [0x97, 0x4A, 0x42, 0x32, 0x0D, 0x0A, 0x1A, 0x0A];

impl<'a> Segments<'a> {
    /// `stream` should follow the embedded organisation, but complete files are understood too.
    pub fn new(stream: &'a [u8]) -> Result<Self, Error> {
        let mut segments = Self {
            headers: ByteReader::new(stream),
            data: None,
            ended: false,
        };
        if !stream.starts_with(&FILE_ID) {
            return Ok(segments);
        }
        let headers = &mut segments.headers;
        headers.take(FILE_ID.len())?;
        let flags = headers.u8()?;
        if flags & 2 == 0 {
            // Number of pages.
            headers.u32()?;
        }
        if flags & 1 == 0 {
            // Random access: all the headers, then all the data.
            let mut data = headers.clone();
            while Header::parse(&mut data)?.kind != kind::END_OF_FILE {}
            segments.data = Some(data);
        }
        Ok(segments)
    }

    fn read(&mut self) -> Result<Segment<'a>, Error> {
        let header = Header::parse(&mut self.headers)?;
        let source = self.data.as_mut().unwrap_or(&mut self.headers);
        let rest = source.rest();
        let mut rows = None;
        let (data_len, total_len) = match header.data_len {
            Some(len) => (len as usize, len as usize),
            None => {
                let data_len = find_end(header.kind, rest)?;
                rows = rest
                    .get(data_len..)
                    .and_then(|tail| ByteReader::new(tail).u32().ok());
                match rows {
                    Some(_) => (data_len, data_len + 4),
                    // More than there is: the segment counts as truncated.
                    None => (usize::MAX, usize::MAX),
                }
            }
        };
        source.take(total_len.min(rest.len()))?;
        Ok(Segment {
            header,
            data: rest.get(..data_len).unwrap_or(rest),
            truncated: data_len > rest.len(),
            rows,
        })
    }
}

impl<'a> Iterator for Segments<'a> {
    type Item = Result<Segment<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended || self.headers.rest().is_empty() {
            return None;
        }
        let segment = self.read();
        // There is no way to find the next header after a damaged one.
        self.ended = segment.is_err();
        if let Ok(segment) = &segment
            && segment.header.kind == kind::END_OF_FILE
        {
            return None;
        }
        Some(segment)
    }
}

/// Finds where the data of a generic region of unknown length ends: after a marker that cannot appear
/// inside (7.2.7). The number of rows follows. Gives the length of `data` if there is no marker.
fn find_end(segment_kind: u8, data: &[u8]) -> Result<usize, Error> {
    if !matches!(
        segment_kind,
        kind::INTERMEDIATE_GENERIC | kind::IMMEDIATE_GENERIC | kind::IMMEDIATE_LOSSLESS_GENERIC
    ) {
        return Err(Error::InvalidHeader(
            "unknown length of a segment that is not a generic region",
        ));
    }
    let mut fields = ByteReader::new(data);
    RegionInfo::parse(&mut fields)?;
    let region = GenericFlags(fields.u8()?);
    fields.take(2 * region.adaptive_pixels())?;
    let coded = fields.rest();
    let marker = if region.mmr() { [0, 0] } else { [0xFF, 0xAC] };
    let end = coded.windows(2).position(|bytes| bytes == marker);
    Ok(match end {
        Some(end) => data.len() - coded.len() + end + 2,
        None => data.len(),
    })
}

/// The flags of a generic region segment (7.4.6.2).
#[derive(Clone, Copy)]
pub(crate) struct GenericFlags(pub u8);

impl GenericFlags {
    pub fn mmr(self) -> bool {
        self.0 & 1 != 0
    }

    pub fn template(self) -> u8 {
        self.0 >> 1 & 3
    }

    pub fn typical(self) -> bool {
        self.0 & 8 != 0
    }

    /// EXTTEMPLATE, of later editions of the standard: template 0 with 12 adaptive pixels.
    pub fn extended(self) -> bool {
        self.0 & 0x10 != 0 && !self.mmr() && self.template() == 0
    }

    /// Number of adaptive pixel positions that follow.
    pub fn adaptive_pixels(self) -> usize {
        match self.template() {
            _ if self.mmr() => 0,
            0 if self.extended() => 12,
            0 => 4,
            _ => 1,
        }
    }
}

/// The region segment information field (7.4.1).
#[derive(Clone, Copy, Debug)]
pub(crate) struct RegionInfo {
    pub width: u32,
    pub height: u32,
    /// Position on the page. The standard does not say whether it has a sign; taking it as signed only
    /// matters to regions that would otherwise lie two thousand million pixels away.
    pub x: i32,
    pub y: i32,
    pub op: CombineOp,
}

impl RegionInfo {
    pub fn parse(fields: &mut ByteReader<'_>) -> Result<Self, Error> {
        Ok(Self {
            width: fields.u32()?,
            height: fields.u32()?,
            x: fields.i32()?,
            y: fields.i32()?,
            op: CombineOp::from_code(fields.u8()? & 7)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_header() {
        // Example 1 of 7.2.8, with two bytes of data.
        let data = [
            0, 0, 0, 0x20, 0x86, 0x6B, 0x02, 0x1E, 0x05, 0x04, 0, 0, 0, 2, 0xAA, 0xBB, 0xCC,
        ];
        let mut segments = Segments::new(&data).unwrap();
        let segment = segments.next().unwrap().unwrap();
        assert_eq!(segment.header.number, 32);
        assert_eq!(segment.header.kind, 6);
        assert_eq!(segment.header.page, 4);
        assert!(segment.header.references().eq([2, 30, 5]));
        assert_eq!(segment.data, [0xAA, 0xBB]);
        assert!(!segment.truncated);
        // A lone byte is not a header.
        assert_eq!(segments.next().unwrap().unwrap_err(), Error::UnexpectedEof);
        assert!(segments.next().is_none());
    }

    #[test]
    fn long_header() {
        // Example 2 of 7.2.8, with less data than it announces.
        let mut data = vec![0, 0, 0x02, 0x34, 0x40, 0xE0, 0, 0, 0x09, 0x02, 0xFD];
        let references = [0x100, 2, 0x1E, 5, 0x200, 0x201, 0x202, 0x203, 0x204];
        for number in references {
            data.extend((number as u16).to_be_bytes());
        }
        data.extend([0, 0, 0x04, 0x01, 0, 0, 0, 9, 1, 2, 3]);
        let segment = Segments::new(&data).unwrap().next().unwrap().unwrap();
        assert_eq!(segment.header.number, 564);
        assert_eq!(segment.header.kind, 0);
        assert_eq!(segment.header.page, 1025);
        assert!(segment.header.references().eq(references));
        assert_eq!(segment.data, [1, 2, 3]);
        assert!(segment.truncated);
    }

    #[test]
    fn huge_segment_numbers_use_four_byte_references() {
        let data = [0, 1, 0, 1, 0x30, 0x20, 0, 1, 0, 0, 1, 0, 0, 0, 0];
        let segment = Segments::new(&data).unwrap().next().unwrap().unwrap();
        assert!(segment.header.references().eq([0x10000]));
        assert!(segment.data.is_empty());
    }

    #[test]
    fn the_segment_number_gives_the_size_of_the_references() {
        for (number, size) in [(256, 1), (257, 2), (65536, 2), (65537, 4)] {
            // References to segments 7 and 8, page 3, no data.
            let mut data = u32::to_be_bytes(number).to_vec();
            data.extend([6, 2 << 5]);
            for reference in [7, 8] {
                data.extend(vec![0; size - 1]);
                data.push(reference);
            }
            data.extend([3, 0, 0, 0, 0]);
            let mut segments = Segments::new(&data).unwrap();
            let header = segments.next().unwrap().unwrap().header;
            assert!(header.references().eq([7, 8]), "segment {number}");
            assert_eq!(header.page, 3);
            assert!(segments.next().is_none());
        }
    }

    #[test]
    fn retention_flags_include_the_segment_itself() {
        // One bit for each reference and one more: the second byte is needed from 8 references on.
        for (count, flags) in [(5, 1), (7, 1), (8, 2), (15, 2), (16, 3)] {
            let mut data = vec![0, 0, 0, 200, 6, 7 << 5, 0, 0, count];
            data.extend(vec![0xFF; flags]);
            data.extend(1..=count);
            data.extend([3, 0, 0, 0, 0]);
            let mut segments = Segments::new(&data).unwrap();
            let header = segments.next().unwrap().unwrap().header;
            assert!(
                header.references().eq((1..=count).map(u32::from)),
                "{count} references"
            );
            assert_eq!(header.page, 3);
            assert!(segments.next().is_none());
        }
    }

    #[test]
    fn hostile_reference_counts_are_refused() {
        for data in [
            &[0, 0, 0, 1, 0, 0xFF, 0xFF, 0xFF, 0xFF, 1, 1, 1, 1, 1, 1][..],
            &[0, 0, 0, 1, 0, 0xA0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1][..],
        ] {
            let mut segments = Segments::new(data).unwrap();
            assert!(segments.next().unwrap().is_err());
            assert!(segments.next().is_none());
        }
    }

    fn unknown_length(flags: u8, body: &[u8]) -> Vec<u8> {
        let mut data = vec![
            0,
            0,
            0,
            0,
            kind::IMMEDIATE_GENERIC,
            0,
            1,
            0xFF,
            0xFF,
            0xFF,
            0xFF,
        ];
        data.extend([0; 16]);
        data.extend([0, flags]);
        data.extend(body);
        data
    }

    #[test]
    fn unknown_lengths() {
        // Arithmetic, template 1: the marker inside the adaptive pixel position does not count.
        let data = unknown_length(2, &[0xFF, 0xAC, 1, 2, 0xFF, 0xAC, 0, 0, 0, 7, 0x55]);
        let mut segments = Segments::new(&data).unwrap();
        let segment = segments.next().unwrap().unwrap();
        assert_eq!(segment.data.len(), 18 + 6);
        assert_eq!(segment.rows, Some(7));
        assert!(!segment.truncated);
        assert_eq!(segments.headers.rest(), [0x55]);
        // MMR.
        let data = unknown_length(1, &[0xFF, 0xAC, 1, 0, 0, 0, 0, 0, 9]);
        let segment = Segments::new(&data).unwrap().next().unwrap().unwrap();
        assert_eq!(segment.data.len(), 18 + 5);
        assert_eq!(segment.rows, Some(9));
        // Without the marker, or without the number of rows after it.
        for body in [&[1, 2, 3, 4, 5][..], &[1, 2, 0xFF, 0xAC, 0, 0]] {
            let data = unknown_length(4, body);
            let segment = Segments::new(&data).unwrap().next().unwrap().unwrap();
            assert_eq!(segment.data.len(), 18 + body.len());
            assert_eq!(segment.rows, None);
            assert!(segment.truncated);
        }
    }
}
