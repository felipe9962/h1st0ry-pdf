//! JPEG 2000 Part 1 decoder (ITU-T T.800 | ISO/IEC 15444-1), for the `JPXDecode` filter of PDF.
//!
//! [`decode`] takes a JP2 file or a bare codestream and returns 8-bit samples; [`info`] reads the
//! headers only. Both accept arbitrary bytes: damage costs image quality or yields an [`Error`],
//! never a panic, and [`Limits`] bounds the memory that a file can ask for.

#![forbid(unsafe_code)]

mod budget;
mod color;
mod dwt;
mod error;
mod header;
mod jp2;
mod mq;
mod packet;
mod parallel;
mod t1;

pub use error::Error;

use budget::Budget;
use color::{Canvas, Layout, inverse_mct};
use dwt::{Source, reconstruct};
use header::{
    PackedMainHeaders, TilePart, parse_main_header, scan_tile_parts, sort_tile_parts, tile_params,
};
use jp2::parse_container;
use packet::{HeaderSource, Tile, read_packets};

/// Bounds on what a file can make [`decode`] allocate.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Pixels of the output image, after `reduce`.
    pub max_pixels: u64,
    /// Bytes in use at one time, output included.
    pub max_alloc_bytes: usize,
    /// When to give up, however little is left to do: nobody waits for the picture after that.
    /// It is looked at between tiles.
    pub until: Option<std::time::Instant>,
}

impl Default for Limits {
    /// 2^28 pixels and 2 GiB.
    fn default() -> Self {
        Self {
            max_pixels: 1 << 28,
            max_alloc_bytes: 2 << 30,
            until: None,
        }
    }
}

/// Colour space of the decoded samples, as the file declares it. No conversion takes place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSpace {
    /// Enumerated greyscale (17), or an ICC profile for grey.
    Gray,
    /// Enumerated sRGB (16), or an ICC profile for RGB.
    Rgb,
    /// Enumerated CMYK (12), or an ICC profile for CMYK.
    Cmyk,
    /// Enumerated sYCC (18): the samples are luma and chroma, not RGB.
    Ycc,
    /// Enumerated CIELab (14), with the samples as coded: L*, a*, b* over the full 8-bit range.
    Lab,
    /// Anything else: a bare codestream, another kind of ICC profile or enumerated space, or a
    /// colour space that needs more channels than the file has.
    IccOrUnknown,
}

/// What the headers say about an image.
#[derive(Debug, Clone)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    /// Components of the codestream, before palette expansion and including opacity.
    pub components: u16,
    /// Bit depth of each component.
    pub bits: Vec<u8>,
    /// Whether the samples of each component are signed.
    pub signed: Vec<bool>,
    /// The same as [`Decoded::color_space`].
    pub color_space: ColorSpace,
    pub has_palette: bool,
    /// [`Decoded::alpha`] will be present.
    pub has_alpha: bool,
}

/// A decoded image.
#[derive(Debug, Clone)]
pub struct Decoded {
    pub width: u32,
    pub height: u32,
    /// Colour channels after palette expansion, excluding alpha: 1, 3 or 4.
    pub components: u8,
    pub color_space: ColorSpace,
    /// 8 bits per sample, interleaved, row by row, `components` bytes per pixel.
    pub data: Vec<u8>,
    /// One byte per pixel, if the file has an opacity channel: one that `cdef` declares, or the
    /// second of two channels without `cdef`.
    pub alpha: Option<Vec<u8>>,
    /// The colours are already multiplied by `alpha`.
    pub premultiplied_alpha: bool,
}

/// Read the headers of a JP2 file or codestream.
pub fn info(data: &[u8]) -> Result<Info, Error> {
    let file = parse_container(data)?;
    let (main, _) = parse_main_header(file.codestream)?;
    let siz = &main.siz;
    let layout = Layout::new(&file, siz.components.len());
    Ok(Info {
        width: siz.image_width(),
        height: siz.image_height(),
        components: siz.components.len() as u16,
        bits: siz.components.iter().map(|c| c.bits).collect(),
        signed: siz.components.iter().map(|c| c.signed).collect(),
        color_space: layout.color_space,
        has_palette: layout.has_palette(),
        has_alpha: layout.alpha.is_some(),
    })
}

/// Decode a JP2 file or codestream.
///
/// `reduce` discards that many of the highest resolution levels, or as many as every
/// tile-component has if that is less: the output is the image at `1 / 2^reduce`, rounded up. It
/// has at least one pixel.
///
/// Damage after the main header is not an error: what cannot be decoded is left at zero
/// coefficients, which is mid-range in a missing tile and blur in a truncated one.
pub fn decode(data: &[u8], reduce: u8, limits: &Limits) -> Result<Decoded, Error> {
    decode_as(data, reduce, limits, false)
}

/// [`decode`] without the palette, component mapping and channel definitions of the file: the
/// components of the codestream as they are. It is what a container that brings its own palette
/// for the samples (an `/Indexed` colour space in PDF) asks for.
pub fn decode_components(data: &[u8], reduce: u8, limits: &Limits) -> Result<Decoded, Error> {
    decode_as(data, reduce, limits, true)
}

fn decode_as(data: &[u8], reduce: u8, limits: &Limits, plain: bool) -> Result<Decoded, Error> {
    let mut file = parse_container(data)?;
    if plain {
        file.palette = None;
        file.mappings.clear();
        file.definitions.clear();
    }
    let (main, tiles_start) = parse_main_header(file.codestream)?;
    let siz = &main.siz;
    let layout = Layout::new(&file, siz.components.len());

    // Tile-parts by tile, with their position in the codestream, which PPM refers to.
    let parts = scan_tile_parts(file.codestream, tiles_start, &main);
    let mut tiles: Vec<Vec<(&TilePart<'_>, usize)>> = vec![Vec::new(); siz.num_tiles as usize];
    for (n, part) in parts.iter().enumerate() {
        if let Some(tile) = tiles.get_mut(usize::from(part.tile_idx)) {
            tile.push((part, n));
        }
    }
    for tile in &mut tiles {
        sort_tile_parts(tile);
    }
    let params_of = |tile: &[(&TilePart<'_>, usize)]| {
        let parts: Vec<&TilePart<'_>> = tile.iter().map(|&(part, _)| part).collect();
        tile_params(&main.params, &parts)
    };
    let used = tiles.iter().filter(|t| !t.is_empty());
    let levels = used.map(|t| params_of(t).min_levels()).min();
    let mut reduce = reduce.min(levels.unwrap_or(main.params.min_levels()));
    // A small image away from the origin of the reference grid can fall between the samples.
    while reduce > 0 && matches!(Canvas::size(siz, reduce), (0, _) | (_, 0)) {
        reduce -= 1;
    }

    let (width, height) = Canvas::size(siz, reduce);
    let pixels = width.saturating_mul(height);
    if pixels > limits.max_pixels {
        return Err(Error::LimitExceeded("image pixels"));
    }
    let output_memory = usize::try_from(Canvas::memory(siz, &layout, pixels)).ok();
    let tile_memory = output_memory
        .and_then(|bytes| limits.max_alloc_bytes.checked_sub(bytes))
        .ok_or(Error::LimitExceeded("output image memory"))?;
    let mut canvas = Canvas::new(siz, &file, &layout, reduce)?;

    let packed_main = PackedMainHeaders::new(&main);
    let threads = parallel::available_threads();
    let mut budget = Budget::new(tile_memory, file.codestream.len());
    for (tile_idx, tile_parts) in (0u32..).zip(&tiles) {
        if tile_parts.is_empty() {
            continue;
        }
        if limits.until.is_some_and(|until| std::time::Instant::now() >= until) {
            return Err(Error::LimitExceeded("time"));
        }
        budget.reset_memory(tile_memory);
        let packed_tile = || {
            let chunks = tile_parts
                .iter()
                .flat_map(|(part, _)| part.packed_headers());
            chunks.collect::<Vec<_>>().concat()
        };
        let headers = match &packed_main {
            Some(packed) => {
                let chunks = tile_parts.iter().map(|&(_, n)| packed.tile_part(n));
                HeaderSource::Packed(chunks.collect::<Vec<_>>().concat())
            }
            None => match packed_tile() {
                headers if headers.is_empty() => HeaderSource::InBody,
                headers => HeaderSource::Packed(headers),
            },
        };
        let bodies: Vec<&[u8]> = tile_parts.iter().map(|(part, _)| part.body).collect();
        let Some(mut tile) = Tile::new(siz, tile_idx, params_of(tile_parts), &mut budget) else {
            // The file has used up all the work it can ask for.
            break;
        };
        read_packets(&mut tile, &bodies, &headers, reduce, &mut budget)?;

        // Components to decode: those that are shown, and those that they are mixed with.
        let mixed = tile.uses_mct() && siz.components.len() >= 3 && (0..3).any(|c| layout.uses(c));
        let mut wanted = Vec::new();
        let mut sources = Vec::new();
        for (c, (component, info)) in tile.components.iter().zip(&siz.components).enumerate() {
            if layout.uses(c) || (mixed && c < 3) {
                wanted.push(c);
                sources.push(Source {
                    component,
                    bits: info.bits,
                });
            }
        }
        let mut planes = reconstruct(&sources, reduce, threads, &mut budget)?;
        if mixed && let [first, second, third, ..] = planes.as_mut_slice() {
            inverse_mct(first, second, third);
        }
        for (&component, plane) in wanted.iter().zip(&planes) {
            canvas.write(component, plane);
        }
    }
    canvas.finish();

    Ok(Decoded {
        width: width as u32,
        height: height as u32,
        components: layout.colour.len() as u8,
        color_space: layout.color_space,
        data: canvas.data,
        alpha: canvas.alpha,
        premultiplied_alpha: layout.premultiplied,
    })
}
