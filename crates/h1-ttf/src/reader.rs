//! Bounds-checked big-endian binary reading helpers.

#[inline]
pub(crate) fn read_u8(data: &[u8], offset: usize) -> Option<u8> {
    data.get(offset).copied()
}

#[inline]
pub(crate) fn read_i8(data: &[u8], offset: usize) -> Option<i8> {
    data.get(offset).map(|&b| b as i8)
}

#[inline]
pub(crate) fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let bytes: [u8; 2] = data.get(offset..end)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

#[inline]
pub(crate) fn read_i16(data: &[u8], offset: usize) -> Option<i16> {
    read_u16(data, offset).map(|v| v as i16)
}

#[inline]
pub(crate) fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

#[inline]
pub(crate) fn read_tag(data: &[u8], offset: usize) -> Option<[u8; 4]> {
    let end = offset.checked_add(4)?;
    data.get(offset..end)?.try_into().ok()
}

/// Convert a TrueType F2DOT14 fixed-point value (signed 2.14) to f64.
#[inline]
pub(crate) fn f2dot14_to_f64(raw: i16) -> f64 {
    f64::from(raw) / 16384.0
}

/// Sequential cursor over a byte slice.
pub(crate) struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    #[inline]
    pub(crate) fn with_offset(data: &'a [u8], pos: usize) -> Self {
        Self {
            data,
            pos: pos.min(data.len()),
        }
    }

    #[inline]
    pub(crate) fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    #[inline]
    pub(crate) fn read_u8(&mut self) -> Option<u8> {
        let v = read_u8(self.data, self.pos)?;
        self.pos += 1;
        Some(v)
    }

    #[inline]
    pub(crate) fn read_u16(&mut self) -> Option<u16> {
        let v = read_u16(self.data, self.pos)?;
        self.pos += 2;
        Some(v)
    }

    #[inline]
    pub(crate) fn read_i16(&mut self) -> Option<i16> {
        self.read_u16().map(|v| v as i16)
    }
}
