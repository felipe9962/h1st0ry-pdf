//! Test-only encoders for text regions, symbol dictionaries, halftone regions and whole streams, and
//! renderers that follow the steps of the standard to the letter to know what they should look like.

use std::collections::HashMap;

use super::{
    BitWriter, GenericEncoder, Image, IntEncoder, MqEncoder, RefinementEncoder, SymbolIdEncoder,
};
use crate::bitmap::CombineOp;
use crate::huffman::tests::CodeBook;
use crate::mmr::tests::encode as encode_mmr;
use crate::text_region::TextParams;

/// The values coded in symbol dictionaries and text regions.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Field {
    /// Strip T.
    Dt,
    /// First S, next S and T inside of a strip.
    Fs,
    Ds,
    It,
    /// Whether the instance is refined, and how.
    Ri,
    Rdw,
    Rdh,
    Rdx,
    Rdy,
    /// Of symbol dictionaries: height, width, number of instances and export run.
    Dh,
    Dw,
    Instances,
    Export,
    /// Sizes of the bitmap of a height class and of refinement data, with Huffman coding.
    Bitmap,
    Refinement,
}

/// Where text regions and symbol dictionaries are written.
pub trait Out {
    fn value(&mut self, field: Field, value: Option<i64>);
    fn id(&mut self, id: usize);
    fn refine(&mut self, image: &Image, reference: &Image, offset: (i64, i64));
    /// A symbol on its own, or all those of a height class with Huffman coding.
    fn bitmap(&mut self, image: &Image);
}

pub struct ArithmeticOut {
    pub mq: MqEncoder,
    pub fields: HashMap<Field, IntEncoder>,
    pub ids: SymbolIdEncoder,
    pub generic: GenericEncoder,
    pub refinement: RefinementEncoder,
}

impl Out for ArithmeticOut {
    fn value(&mut self, field: Field, value: Option<i64>) {
        let encoder = self.fields.entry(field).or_insert_with(IntEncoder::new);
        encoder.encode(&mut self.mq, value);
    }

    fn id(&mut self, id: usize) {
        self.ids.encode(&mut self.mq, id);
    }

    fn refine(&mut self, image: &Image, reference: &Image, offset: (i64, i64)) {
        self.refinement
            .encode(&mut self.mq, image, reference, offset);
    }

    fn bitmap(&mut self, image: &Image) {
        self.generic.encode(&mut self.mq, image, None);
    }
}

pub struct HuffmanOut {
    pub bits: BitWriter,
    pub books: HashMap<Field, CodeBook>,
    pub ids: CodeBook,
    pub log_strips: u32,
    /// Whether height classes are coded with MMR.
    pub mmr: bool,
    pub refinement: RefinementEncoder,
}

impl Out for HuffmanOut {
    fn value(&mut self, field: Field, value: Option<i64>) {
        match (field, value) {
            (Field::It, Some(value)) => self.bits.bits(value as u64, self.log_strips),
            (Field::Ri, Some(value)) => self.bits.bits(value as u64, 1),
            _ => self.books[&field].encode(&mut self.bits, value),
        }
    }

    fn id(&mut self, id: usize) {
        self.ids.encode(&mut self.bits, Some(id as i64));
    }

    fn refine(&mut self, image: &Image, reference: &Image, offset: (i64, i64)) {
        let mut mq = MqEncoder::new();
        self.refinement.encode(&mut mq, image, reference, offset);
        let data = mq.finish();
        self.value(Field::Refinement, Some(data.len() as i64));
        self.bits.bytes(&data);
    }

    fn bitmap(&mut self, image: &Image) {
        if self.mmr {
            let mut bits = BitWriter::default();
            encode_mmr(image, &mut bits);
            let data = bits.finish();
            self.value(Field::Bitmap, Some(data.len() as i64));
            self.bits.bytes(&data);
        } else {
            self.value(Field::Bitmap, Some(0));
            self.bits.bytes(&image.to_bytes());
        }
    }
}

/// A strip of a text region. The values are those that get coded.
#[derive(Clone, Debug)]
pub struct Strip {
    pub delta_t: i64,
    pub first_s: i64,
    pub instances: Vec<Instance>,
}

#[derive(Clone, Debug)]
pub struct Instance {
    /// Not used in the first instance of a strip.
    pub delta_s: i64,
    pub offset_t: i64,
    pub id: usize,
    pub refined: Option<Refined>,
}

#[derive(Clone, Debug)]
pub struct Refined {
    pub image: Image,
    pub dx: i64,
    pub dy: i64,
}

pub fn count_instances(strips: &[Strip]) -> u32 {
    strips
        .iter()
        .map(|strip| strip.instances.len() as u32)
        .sum()
}

/// Encodes the strips of a text region. `before` is the initial distance above it, in strips.
pub fn encode_text(
    out: &mut impl Out,
    params: &TextParams,
    before: i64,
    strips: &[Strip],
    symbols: &[Image],
) {
    out.value(Field::Dt, Some(before));
    for strip in strips {
        out.value(Field::Dt, Some(strip.delta_t));
        out.value(Field::Fs, Some(strip.first_s));
        for (i, instance) in strip.instances.iter().enumerate() {
            if i > 0 {
                out.value(Field::Ds, Some(instance.delta_s));
            }
            if params.log_strips > 0 {
                out.value(Field::It, Some(instance.offset_t));
            }
            out.id(instance.id);
            if !params.refine {
                continue;
            }
            out.value(Field::Ri, Some(instance.refined.is_some().into()));
            if let Some(Refined { image, dx, dy }) = &instance.refined {
                let symbol = &symbols[instance.id];
                let (dw, dh) = (image.width - symbol.width, image.height - symbol.height);
                out.value(Field::Rdw, Some(dw));
                out.value(Field::Rdh, Some(dh));
                out.value(Field::Rdx, Some(*dx));
                out.value(Field::Rdy, Some(*dy));
                let offset = (dw.div_euclid(2) + dx, dh.div_euclid(2) + dy);
                out.refine(image, symbol, offset);
            }
        }
        out.value(Field::Ds, None);
    }
}

/// Draws a text region like 6.4.5.
pub fn render_text(
    params: &TextParams,
    before: i64,
    strips: &[Strip],
    symbols: &[Image],
    region: &mut Image,
) {
    let strip_height = 1 << params.log_strips;
    let (right, bottom) = (params.corner.right, params.corner.bottom);
    let mut strip_t = -before * strip_height;
    let mut first_s = 0;
    for strip in strips {
        strip_t += strip.delta_t * strip_height;
        first_s += strip.first_s;
        let mut current_s = first_s;
        for (i, instance) in strip.instances.iter().enumerate() {
            if i > 0 {
                current_s += instance.delta_s + params.gap;
            }
            let t = strip_t + instance.offset_t;
            let image = match &instance.refined {
                Some(refined) => &refined.image,
                None => &symbols[instance.id],
            };
            // Step vi.
            if !params.transposed && right {
                current_s += image.width - 1;
            } else if params.transposed && bottom {
                current_s += image.height - 1;
            }
            // Steps vii to ix.
            let (x, y) = if params.transposed {
                (t, current_s)
            } else {
                (current_s, t)
            };
            let left = if right { x - (image.width - 1) } else { x };
            let top = if bottom { y - (image.height - 1) } else { y };
            region.draw(image, left, top, params.op);
            // Step x.
            if !params.transposed && !right {
                current_s += image.width - 1;
            } else if params.transposed && !bottom {
                current_s += image.height - 1;
            }
        }
    }
}

/// How a symbol of a dictionary is coded.
#[derive(Clone, Debug)]
pub enum Symbol {
    Plain(Image),
    /// As a refinement of an earlier one.
    Refined {
        image: Image,
        id: usize,
        dx: i64,
        dy: i64,
    },
    /// As some instances of earlier ones, any number but one.
    Aggregate {
        width: i64,
        height: i64,
        strips: Vec<Strip>,
    },
}

/// Encodes the symbols of a dictionary, by height classes, and the export flags. `symbols` has the
/// imported symbols and gets the new ones.
pub fn encode_symbols(
    out: &mut impl Out,
    collective: bool,
    aggregate_params: &TextParams,
    classes: &[Vec<Symbol>],
    symbols: &mut Vec<Image>,
    exported: impl Fn(usize) -> bool,
) {
    let mut height = 0;
    for class in classes {
        let first = symbols.len();
        let mut width = 0;
        for (i, symbol) in class.iter().enumerate() {
            let image = match symbol {
                Symbol::Plain(image) | Symbol::Refined { image, .. } => image.clone(),
                Symbol::Aggregate {
                    width,
                    height,
                    strips,
                } => {
                    let mut image = Image::from_fn(*width, *height, |_, _| false);
                    render_text(aggregate_params, 1, strips, symbols, &mut image);
                    image
                }
            };
            if i == 0 {
                out.value(Field::Dh, Some(image.height - height));
                height = image.height;
            }
            assert_eq!(image.height, height);
            out.value(Field::Dw, Some(image.width - width));
            width = image.width;
            match symbol {
                Symbol::Plain(_) if collective => {}
                Symbol::Plain(image) => out.bitmap(image),
                Symbol::Refined { image, id, dx, dy } => {
                    out.value(Field::Instances, Some(1));
                    out.id(*id);
                    out.value(Field::Rdx, Some(*dx));
                    out.value(Field::Rdy, Some(*dy));
                    out.refine(image, &symbols[*id], (*dx, *dy));
                }
                Symbol::Aggregate { strips, .. } => {
                    out.value(Field::Instances, Some(count_instances(strips).into()));
                    encode_text(out, aggregate_params, 1, strips, symbols);
                }
            }
            symbols.push(image);
        }
        out.value(Field::Dw, None);
        if collective {
            let all = &symbols[first..];
            let total = all.iter().map(|image| image.width).sum();
            let mut bitmap = Image::from_fn(total, height, |_, _| false);
            let mut x = 0;
            for image in all {
                bitmap.draw(image, x, 0, CombineOp::Or);
                x += image.width;
            }
            out.bitmap(&bitmap);
        }
    }
    let mut done = 0;
    let mut flag = false;
    while done < symbols.len() {
        let run = (done..symbols.len())
            .take_while(|&i| exported(i) == flag)
            .count();
        out.value(Field::Export, Some(run as i64));
        done += run;
        flag = !flag;
    }
}

/// The halftone grid, with the field names of 7.4.5.1.
#[derive(Clone, Copy, Debug)]
pub struct HalftoneGrid {
    pub x: i32,
    pub y: i32,
    pub step_x: u16,
    pub step_y: u16,
}

impl HalftoneGrid {
    /// Position of the cell in row `m` and column `n` (6.6.5.2).
    pub fn cell(&self, m: i64, n: i64) -> (i64, i64) {
        let (x, y) = (i64::from(self.x), i64::from(self.y));
        let (step_x, step_y) = (i64::from(self.step_x), i64::from(self.step_y));
        (
            (x + m * step_y + n * step_x).div_euclid(256),
            (y + m * step_x - n * step_y).div_euclid(256),
        )
    }
}

/// The bit planes of the Gray code of `width` × `height` values, most significant first (C.5).
pub fn gray_planes(
    width: i64,
    height: i64,
    bits: u32,
    value: impl Fn(i64, i64) -> u32,
) -> Vec<Image> {
    (0..bits)
        .rev()
        .map(|bit| {
            Image::from_fn(width, height, |x, y| {
                let gray = value(x, y) ^ value(x, y) >> 1;
                gray >> bit & 1 == 1
            })
        })
        .collect()
}

/// A region segment information field.
pub fn region_info(image: &Image, x: i32, y: i32, op: CombineOp) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend((image.width as u32).to_be_bytes());
    data.extend((image.height as u32).to_be_bytes());
    data.extend(x.to_be_bytes());
    data.extend(y.to_be_bytes());
    data.push(op as u8);
    data
}

pub fn push_positions(data: &mut Vec<u8>, at: &[(i8, i8)]) {
    for (x, y) in at {
        data.extend([*x as u8, *y as u8]);
    }
}

/// A stream of segments in the embedded organisation.
#[derive(Clone, Default)]
pub struct Stream {
    pub bytes: Vec<u8>,
    /// Number of the next segment.
    pub next: u32,
    /// Page association of the next segment: 1 once there is a page.
    pub page: u8,
}

impl Stream {
    /// Appends a segment and gives its number.
    pub fn add(&mut self, kind: u8, references: &[u32], data: &[u8]) -> u32 {
        self.add_header(kind, references, data.len() as u32);
        self.bytes.extend(data);
        self.next - 1
    }

    /// The header alone. References take one byte, so there cannot be more than 256 segments.
    pub fn add_header(&mut self, kind: u8, references: &[u32], len: u32) {
        assert!(self.next <= 256);
        self.bytes.extend(self.next.to_be_bytes());
        self.bytes.push(kind);
        let count = references.len() as u32;
        if count <= 4 {
            self.bytes.push((count as u8) << 5);
        } else {
            self.bytes.extend((7 << 29 | count).to_be_bytes());
            self.bytes
                .extend(vec![0; (references.len() + 1).div_ceil(8)]);
        }
        self.bytes.extend(references.iter().map(|&n| n as u8));
        self.bytes.push(self.page);
        self.bytes.extend(len.to_be_bytes());
        self.next += 1;
    }

    /// Appends a page information segment.
    pub fn add_page(&mut self, width: u32, height: u32, flags: u8, striping: u16) {
        self.page = 1;
        let mut data = Vec::new();
        data.extend(width.to_be_bytes());
        data.extend(height.to_be_bytes());
        data.extend([0; 8]);
        data.push(flags);
        data.extend(striping.to_be_bytes());
        self.add(crate::segment::kind::PAGE_INFORMATION, &[], &data);
    }
}
