//! From component samples to 8-bit output channels.

use crate::ColorSpace;
use crate::budget::filled;
use crate::dwt::{Plane, Samples};
use crate::error::Error;
use crate::header::{ComponentInfo, Siz};
use crate::jp2::{ColorSpec, Container};
use crate::packet::Rect;

/// Where the samples of a channel come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Channel {
    pub component: usize,
    pub palette_column: Option<usize>,
}

/// The channels to output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layout {
    /// 1, 3 or 4, in the order of the colour space.
    pub colour: Vec<Channel>,
    pub alpha: Option<Channel>,
    pub premultiplied: bool,
    pub color_space: ColorSpace,
}

fn colour_count(space: ColorSpace) -> Option<usize> {
    match space {
        ColorSpace::Gray => Some(1),
        ColorSpace::Rgb | ColorSpace::Ycc | ColorSpace::Lab => Some(3),
        ColorSpace::Cmyk => Some(4),
        ColorSpace::IccOrUnknown => None,
    }
}

impl Layout {
    /// Combine palette, component mapping, channel definitions and colour space. References to
    /// things that do not exist are ignored.
    pub fn new(file: &Container<'_>, components: usize) -> Self {
        let columns = file.palette.as_ref().map_or(0, |p| p.columns.len());
        let direct = |component| Channel {
            component,
            palette_column: None,
        };
        // `None` keeps the place of a bad mapping, as `cdef` refers to channels by position.
        let mut channels: Vec<Option<Channel>> = file
            .mappings
            .iter()
            .map(|m| {
                let channel = Channel {
                    component: usize::from(m.component),
                    palette_column: m.palette_column.map(usize::from),
                };
                let valid = channel.component < components
                    && channel.palette_column.is_none_or(|c| c < columns);
                valid.then_some(channel)
            })
            .collect();
        if channels.iter().all(Option::is_none) {
            channels = if columns > 0 {
                (0..columns)
                    .map(|c| {
                        Some(Channel {
                            component: 0,
                            palette_column: Some(c),
                        })
                    })
                    .collect()
            } else {
                (0..components).map(|c| Some(direct(c))).collect()
            };
        }

        let mut alpha: Option<(Channel, bool)> = None;
        // Colour channels with the number of their colour; unnumbered ones go last.
        let mut colour: Vec<(u16, Channel)> = Vec::new();
        let mut whole_image_alpha = false;
        for (i, channel) in channels.iter().enumerate() {
            let Some(channel) = *channel else { continue };
            let definition = file
                .definitions
                .iter()
                .find(|d| usize::from(d.channel) == i);
            match definition.map(|d| (d.kind, d.association)) {
                None | Some((0, 0)) => colour.push((u16::MAX, channel)),
                Some((0, number)) => colour.push((number, channel)),
                Some((kind @ (1 | 2), association)) => {
                    // Opacity of the whole image beats opacity of one colour.
                    if alpha.is_none() || (association == 0 && !whole_image_alpha) {
                        alpha = Some((channel, kind == 2));
                        whole_image_alpha = association == 0;
                    }
                }
                Some(_) => {}
            }
        }
        colour.sort_by_key(|&(number, _)| number);
        let mut colour: Vec<Channel> = colour.into_iter().map(|(_, c)| c).collect();
        if colour.is_empty() {
            let any = channels.iter().flatten().next().copied();
            colour.push(any.unwrap_or(direct(0)));
        }

        let available = colour.len();
        let space = match file.color {
            ColorSpec::Unknown => ColorSpace::IccOrUnknown,
            ColorSpec::Enumerated(space) => space,
            ColorSpec::Icc(Some(signature)) => match &signature {
                b"GRAY" => ColorSpace::Gray,
                b"RGB " => ColorSpace::Rgb,
                b"CMYK" => ColorSpace::Cmyk,
                _ => ColorSpace::IccOrUnknown,
            },
            ColorSpec::Icc(None) => match available {
                1 | 2 => ColorSpace::Gray,
                3 => ColorSpace::Rgb,
                4 => ColorSpace::Cmyk,
                _ => ColorSpace::IccOrUnknown,
            },
        };
        let (count, color_space) = match colour_count(space) {
            Some(count) if count <= available => (count, space),
            _ => {
                let count = match available {
                    1 | 2 => 1,
                    4 => 4,
                    _ => 3,
                };
                (count, ColorSpace::IccOrUnknown)
            }
        };
        if available == 2 && count == 1 && file.definitions.is_empty() {
            alpha = colour.get(1).map(|&c| (c, false));
        }
        colour.truncate(count);

        Self {
            colour,
            alpha: alpha.map(|(channel, _)| channel),
            premultiplied: alpha.is_some_and(|(_, premultiplied)| premultiplied),
            color_space,
        }
    }

    pub fn has_palette(&self) -> bool {
        self.colour
            .iter()
            .chain(&self.alpha)
            .any(|c| c.palette_column.is_some())
    }

    pub fn uses(&self, component: usize) -> bool {
        self.colour
            .iter()
            .chain(&self.alpha)
            .any(|c| c.component == component)
    }
}

/// `value` out of `max` as a fraction of 255, rounded to nearest. `max` is below 2^38.
pub(crate) fn scale_to_u8(value: u64, max: u64) -> u8 {
    ((value.min(max) * 255 + max / 2) / max) as u8
}

/// Inverse multiple component transform (Annex G.2 and G.3) on the first three components. Does
/// nothing when they differ in size or arithmetic, which a valid stream rules out.
pub(crate) fn inverse_mct(first: &mut Plane, second: &mut Plane, third: &mut Plane) {
    macro_rules! reversible {
        ($a:expr, $b:expr, $c:expr) => {
            for ((a, b), c) in $a.iter_mut().zip($b.iter_mut()).zip($c.iter_mut()) {
                let green = a.wrapping_sub(b.wrapping_add(*c) >> 2);
                (*a, *b, *c) = (c.wrapping_add(green), green, b.wrapping_add(green));
            }
        };
    }
    let size = |p: &Plane| (p.rect.width(), p.rect.height());
    if size(first) != size(second) || size(first) != size(third) {
        return;
    }
    match (&mut first.samples, &mut second.samples, &mut third.samples) {
        (Samples::Int(a), Samples::Int(b), Samples::Int(c)) => reversible!(a, b, c),
        (Samples::Long(a), Samples::Long(b), Samples::Long(c)) => reversible!(a, b, c),
        (Samples::Real(a), Samples::Real(b), Samples::Real(c)) => {
            for ((a, b), c) in a.iter_mut().zip(b.iter_mut()).zip(c.iter_mut()) {
                let (y, cb, cr) = (*a, *b, *c);
                *a = y + 1.402 * cr;
                *b = y - 0.344_136 * cb - 0.714_136 * cr;
                *c = y + 1.772 * cb;
            }
        }
        _ => {}
    }
}

/// From a sample, before the level shift, to an 8-bit value.
///
/// Signed and unsigned samples both become a level in `0..=max`: the level shift of the former is
/// what moves the range of the latter.
struct Converter {
    half: i64,
    max: i64,
    table: Table,
}

enum Table {
    /// 8-bit samples.
    Identity,
    /// By level, for up to 16 bits.
    Levels(Vec<u8>),
    /// Deeper samples: a palette column with the level of its first entry, or plain scaling.
    Deep(Option<(Vec<u8>, i64)>),
}

impl Converter {
    fn new(info: ComponentInfo, column: Option<&[u8]>) -> Self {
        let half = 1i64 << (info.bits - 1);
        let max = 2 * half - 1;
        let first = if info.signed { half } else { 0 };
        let table = match column {
            None if info.bits == 8 => Table::Identity,
            _ if info.bits > 16 => Table::Deep(column.map(|c| (c.to_vec(), first))),
            None => Table::Levels(
                (0..=max)
                    .map(|l| scale_to_u8(l as u64, max as u64))
                    .collect(),
            ),
            Some(column) => Table::Levels((0..=max).map(|l| look_up(column, l - first)).collect()),
        };
        Self { half, max, table }
    }

    fn level_to_u8(&self, level: i64) -> u8 {
        let level = level.clamp(0, self.max);
        match &self.table {
            Table::Identity => level as u8,
            Table::Levels(table) => table.get(level as usize).copied().unwrap_or(0),
            Table::Deep(None) => scale_to_u8(level as u64, self.max as u64),
            Table::Deep(Some((column, first))) => look_up(column, level - first),
        }
    }

    /// What a zero coefficient becomes.
    fn blank(&self) -> u8 {
        self.level_to_u8(self.half)
    }

    /// Convert samples `at..at + len`.
    fn convert<'o>(
        &self,
        samples: &Samples,
        at: usize,
        len: usize,
        out: impl Iterator<Item = &'o mut u8>,
    ) {
        fn put<'o, T: Copy>(
            from: &[T],
            at: usize,
            len: usize,
            out: impl Iterator<Item = &'o mut u8>,
            f: impl Fn(T) -> u8,
        ) {
            for (to, &v) in out.zip(from.get(at..at + len).unwrap_or(&[])) {
                *to = f(v);
            }
        }

        // `Int` planes have at most 20 bits, and so do the levels of tables.
        let (half, max) = (self.half as i32, self.max as i32);
        let round = self.half as f32 + 0.5;
        let level = |table: &[u8], level: i32| {
            let level = level.clamp(0, max) as usize;
            table.get(level).copied().unwrap_or(0)
        };
        match (samples, &self.table) {
            (Samples::Int(from), Table::Identity) => {
                put(from, at, len, out, |v| {
                    v.saturating_add(128).clamp(0, 255) as u8
                });
            }
            (Samples::Real(from), Table::Identity) => {
                // The cast truncates towards 0 and saturates.
                put(from, at, len, out, |v| (v + 128.5) as u8);
            }
            (Samples::Int(from), Table::Levels(table)) => {
                put(from, at, len, out, |v| level(table, v.saturating_add(half)));
            }
            (Samples::Real(from), Table::Levels(table)) => {
                put(from, at, len, out, |v| level(table, (v + round) as i32));
            }
            (Samples::Int(from), Table::Deep(_)) => {
                put(from, at, len, out, |v| {
                    self.level_to_u8(i64::from(v) + self.half)
                });
            }
            (Samples::Long(from), _) => {
                put(from, at, len, out, |v| {
                    self.level_to_u8(v.saturating_add(self.half))
                });
            }
            (Samples::Real(from), Table::Deep(_)) => {
                let round = self.half as f64 + 0.5;
                put(from, at, len, out, |v| {
                    self.level_to_u8((f64::from(v) + round) as i64)
                });
            }
        }
    }
}

/// Palette entry `index`, or the nearest one that exists.
fn look_up(column: &[u8], index: i64) -> u8 {
    let last = column.len().saturating_sub(1);
    let index = usize::try_from(index).unwrap_or(0).min(last);
    column.get(index).copied().unwrap_or(0)
}

/// An output channel under construction.
struct Output {
    component: usize,
    converter: Converter,
    /// `None` for the opacity channel.
    colour: Option<usize>,
    /// For a sub-sampled component: its area at the reduced resolution, and its values there.
    small: Option<(Rect, Vec<u8>)>,
}

/// The output image, filled tile by tile.
pub(crate) struct Canvas<'s> {
    siz: &'s Siz,
    /// Image area at the reduced resolution.
    rect: Rect,
    pub data: Vec<u8>,
    pub alpha: Option<Vec<u8>>,
    /// Bytes per pixel of `data`.
    pixel: usize,
    outputs: Vec<Output>,
}

/// Image area on the reference grid.
fn image_rect(siz: &Siz) -> Rect {
    Rect {
        x0: u64::from(siz.xosiz),
        y0: u64::from(siz.yosiz),
        x1: u64::from(siz.xsiz),
        y1: u64::from(siz.ysiz),
    }
}

fn is_small(info: ComponentInfo) -> bool {
    (info.xrsiz, info.yrsiz) != (1, 1)
}

impl<'s> Canvas<'s> {
    /// Output size at `1 / 2^reduce`.
    pub fn size(siz: &Siz, reduce: u8) -> (u64, u64) {
        let rect = image_rect(siz).reduce(reduce);
        (rect.x1 - rect.x0, rect.y1 - rect.y0)
    }

    /// Bytes that [`Canvas::new`] allocates for an output of `pixels`.
    pub fn memory(siz: &Siz, layout: &Layout, pixels: u64) -> u64 {
        let channels = layout.colour.iter().chain(&layout.alpha);
        let small = channels
            .filter(|c| {
                siz.components
                    .get(c.component)
                    .is_some_and(|&i| is_small(i))
            })
            .count();
        let planes = layout.colour.len() + usize::from(layout.alpha.is_some()) + small;
        pixels.saturating_mul(planes as u64)
    }

    /// Every pixel starts as the value of a zero coefficient.
    pub fn new(
        siz: &'s Siz,
        file: &Container<'_>,
        layout: &Layout,
        reduce: u8,
    ) -> Result<Self, Error> {
        let rect = image_rect(siz).reduce(reduce);
        let area = rect.width().saturating_mul(rect.height());
        let mut outputs = Vec::new();
        let channels = layout.colour.iter().enumerate().map(|(i, c)| (Some(i), c));
        for (colour, channel) in channels.chain(layout.alpha.iter().map(|c| (None, c))) {
            let Some(&info) = siz.components.get(channel.component) else {
                continue;
            };
            let column = channel.palette_column.and_then(|c| {
                let palette = file.palette.as_ref()?;
                palette.columns.get(c).map(Vec::as_slice)
            });
            let converter = Converter::new(info, column);
            let small = if is_small(info) {
                let rect = image_rect(siz)
                    .subsample(info.xrsiz, info.yrsiz)
                    .reduce(reduce);
                // No larger than the image, which the caller has checked.
                let values = filled(converter.blank(), rect.width() * rect.height())?;
                Some((rect, values))
            } else {
                None
            };
            outputs.push(Output {
                component: channel.component,
                converter,
                colour,
                small,
            });
        }

        let blank: Vec<u8> = outputs
            .iter()
            .filter(|o| o.colour.is_some())
            .map(|o| o.converter.blank())
            .collect();
        let mut data = filled(0, area.saturating_mul(blank.len()))?;
        for pixel in data.chunks_exact_mut(blank.len().max(1)) {
            pixel.copy_from_slice(&blank);
        }
        let alpha = match outputs.iter().find(|o| o.colour.is_none()) {
            Some(output) => Some(filled(output.converter.blank(), area)?),
            None => None,
        };
        Ok(Self {
            siz,
            rect,
            data,
            alpha,
            pixel: blank.len(),
            outputs,
        })
    }

    /// Store a decoded component of a tile in the channels that show it.
    pub fn write(&mut self, component: usize, plane: &Plane) {
        let Self {
            rect,
            data,
            alpha,
            pixel,
            outputs,
            ..
        } = self;
        for output in outputs.iter_mut().filter(|o| o.component == component) {
            // Target buffer, its area, and its distance between neighbours.
            let (area, target, offset, step) = match (&mut output.small, output.colour) {
                (Some((area, values)), _) => (*area, values, 0, 1),
                (None, Some(colour)) => (*rect, &mut *data, colour, *pixel),
                (None, None) => match alpha {
                    Some(alpha) => (*rect, alpha, 0, 1),
                    None => continue,
                },
            };
            let from = &plane.rect;
            let inside = from.x0 >= area.x0
                && from.y0 >= area.y0
                && from.x1 <= area.x1
                && from.y1 <= area.y1;
            if from.is_empty() || !inside {
                continue;
            }
            let left = (from.x0 - area.x0) as usize * step + offset;
            let rows = target
                .chunks_exact_mut(area.width() * step)
                .skip((from.y0 - area.y0) as usize);
            for (y, row) in rows.take(from.height()).enumerate() {
                let out = row.iter_mut().skip(left).step_by(step);
                output
                    .converter
                    .convert(&plane.samples, y * from.width(), from.width(), out);
            }
        }
    }

    /// Spread sub-sampled components over the image: each sample covers the pixels from its
    /// position on the reference grid up to the next sample.
    pub fn finish(&mut self) {
        let (width, rect) = (self.rect.width(), self.rect);
        for output in &self.outputs {
            let (Some((area, values)), Some(info)) =
                (&output.small, self.siz.components.get(output.component))
            else {
                continue;
            };
            let (target, offset, step) = match (output.colour, &mut self.alpha) {
                (Some(colour), _) => (&mut self.data, colour, self.pixel),
                (None, Some(alpha)) => (alpha, 0, 1),
                (None, None) => continue,
            };
            if area.is_empty() || rect.is_empty() {
                continue;
            }
            let index = |v: u64, sub: u8, lo: u64, hi: u64| {
                ((v / u64::from(sub)).clamp(lo, hi - 1) - lo) as usize
            };
            for (y, row) in (rect.y0..).zip(target.chunks_exact_mut(width * step)) {
                let from = index(y, info.yrsiz, area.y0, area.y1) * area.width();
                let from = values.get(from..from + area.width()).unwrap_or(&[]);
                for (x, to) in (rect.x0..).zip(row.iter_mut().skip(offset).step_by(step)) {
                    let i = index(x, info.xrsiz, area.x0, area.x1);
                    *to = from.get(i).copied().unwrap_or(0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jp2::{Definition, Mapping, Palette};

    fn file(color: ColorSpec) -> Container<'static> {
        Container {
            color,
            palette: None,
            mappings: Vec::new(),
            definitions: Vec::new(),
            codestream: &[],
        }
    }

    fn define(channel: u16, kind: u16, association: u16) -> Definition {
        Definition {
            channel,
            kind,
            association,
        }
    }

    fn components(layout: &Layout) -> (Vec<usize>, Option<usize>) {
        (
            layout.colour.iter().map(|c| c.component).collect(),
            layout.alpha.map(|c| c.component),
        )
    }

    #[test]
    fn channel_definitions_order_colours_and_find_opacity() {
        let mut f = file(ColorSpec::Enumerated(ColorSpace::Rgb));
        f.definitions = vec![
            define(0, 2, 0),
            define(1, 0, 3),
            define(2, 0, 2),
            define(3, 0, 1),
        ];
        let layout = Layout::new(&f, 4);
        assert_eq!(components(&layout), (vec![3, 2, 1], Some(0)));
        assert!(layout.premultiplied);
        assert_eq!(layout.color_space, ColorSpace::Rgb);
    }

    #[test]
    fn channel_count_follows_the_colour_space() {
        use ColorSpace::*;
        let cases = [
            (ColorSpec::Unknown, 1, 1, false, IccOrUnknown),
            (ColorSpec::Unknown, 2, 1, true, IccOrUnknown),
            (ColorSpec::Unknown, 4, 4, false, IccOrUnknown),
            (ColorSpec::Unknown, 7, 3, false, IccOrUnknown),
            (ColorSpec::Enumerated(Gray), 2, 1, true, Gray),
            (ColorSpec::Enumerated(Rgb), 4, 3, false, Rgb),
            (ColorSpec::Enumerated(Cmyk), 3, 3, false, IccOrUnknown),
            (ColorSpec::Icc(Some(*b"RGB ")), 3, 3, false, Rgb),
            (ColorSpec::Icc(Some(*b"Lab ")), 3, 3, false, IccOrUnknown),
            (ColorSpec::Icc(None), 4, 4, false, Cmyk),
        ];
        for (spec, count, colours, alpha, space) in cases {
            let layout = Layout::new(&file(spec), count);
            assert_eq!(layout.colour.len(), colours, "{spec:?} × {count}");
            assert_eq!(layout.alpha.is_some(), alpha, "{spec:?} × {count}");
            assert_eq!(layout.color_space, space, "{spec:?} × {count}");
        }
    }

    #[test]
    fn bad_references_are_ignored() {
        let mut f = file(ColorSpec::Enumerated(ColorSpace::Rgb));
        f.mappings = vec![Mapping {
            component: 9,
            palette_column: Some(0),
        }];
        f.definitions = vec![define(77, 1, 0)];
        assert_eq!(components(&Layout::new(&f, 3)), (vec![0, 1, 2], None));
        // A palette that nothing maps applies to the first component.
        f.palette = Some(Palette {
            columns: vec![vec![1], vec![2], vec![3]],
        });
        let layout = Layout::new(&f, 1);
        assert_eq!(components(&layout), (vec![0, 0, 0], None));
        assert!(layout.has_palette());
    }

    #[test]
    fn samples_are_scaled_from_their_own_range() {
        let info = |bits, signed| ComponentInfo {
            bits,
            signed,
            xrsiz: 1,
            yrsiz: 1,
        };
        for bits in [1u8, 2, 7, 8, 12, 16, 17, 25, 38] {
            for signed in [false, true] {
                let converter = Converter::new(info(bits, signed), None);
                let half = 1i64 << (bits - 1);
                let samples = Samples::Long(vec![-half, half - 1, i64::MIN, i64::MAX]);
                let mut out = [7; 4];
                converter.convert(&samples, 0, 4, out.iter_mut());
                assert_eq!(out, [0, 255, 0, 255], "{bits} bits");
            }
        }
        let converter = Converter::new(info(12, false), None);
        let mut out = [7; 4];
        let samples = Samples::Real(vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.4]);
        converter.convert(&samples, 0, 4, out.iter_mut());
        assert_eq!(out, [0, 255, 0, 128]);
    }
}
