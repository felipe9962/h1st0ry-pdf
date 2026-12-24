//! Text regions (T.88 6.4 and 7.4.3): bitmaps composed of symbol instances.

use std::rc::Rc;

use crate::Error;
use crate::arith::{IntDecoder, MqDecoder, SymbolIdDecoder};
use crate::bitmap::{CombineOp, Plane};
use crate::bits::{BitReader, ByteReader};
use crate::budget::{Budget, Held};
use crate::huffman::HuffmanTable;
use crate::refinement::{self, Reference, RefinementContexts, RefinementParams};

/// The parameters of the procedure that do not depend on the coding (Table 9).
#[derive(Clone, Copy, Debug)]
pub(crate) struct TextParams {
    /// SBNUMINSTANCES.
    pub instances: u32,
    /// LOGSBSTRIPS: base 2 logarithm of the height of a strip.
    pub log_strips: u32,
    /// SBDSOFFSET.
    pub gap: i64,
    pub op: CombineOp,
    pub transposed: bool,
    pub corner: Corner,
    /// SBREFINE: instances may be coded as a refinement of their symbol.
    pub refine: bool,
}

/// REFCORNER: the corner of the instances that their coordinates give.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Corner {
    pub right: bool,
    pub bottom: bool,
}

impl Corner {
    pub const TOP_LEFT: Self = Self {
        right: false,
        bottom: false,
    };

    fn from_code(code: u16) -> Self {
        Self {
            right: code & 2 != 0,
            bottom: code & 1 == 0,
        }
    }
}

/// How the values that make up a text region are coded.
pub(crate) trait TextCoder {
    /// Vertical distance between strips, in strips.
    fn strip_delta(&mut self) -> Result<i64, Error>;
    /// Position of the first instance of a strip relative to the first one of the previous strip.
    fn first_s(&mut self) -> Result<i64, Error>;
    /// Distance to the previous instance, or `None` at the end of the strip.
    fn delta_s(&mut self) -> Result<Option<i64>, Error>;
    /// Position inside a strip of 2^`log_strips` rows, two or more.
    fn offset_t(&mut self, log_strips: u32) -> Result<i64, Error>;
    fn symbol_id(&mut self) -> Result<usize, Error>;
    /// Whether the instance is coded as a refinement of its symbol.
    fn refined(&mut self) -> Result<bool, Error>;
    /// Size and position of a refined instance relative to its symbol.
    fn refinement_deltas(&mut self) -> Result<Deltas, Error>;
    /// Decodes the pixels of a refined instance.
    fn refine(&mut self, reference: Reference<'_>, out: &mut Plane) -> Result<(), Error>;
}

pub(crate) struct Deltas {
    pub width: i64,
    pub height: i64,
    pub x: i64,
    pub y: i64,
}

/// Work charged for each instance on top of drawing it.
const INSTANCE_WORK: u64 = 32;

/// Decodes a text region into `out`, which already has its background colour. When this fails `out`
/// has the instances that could be decoded.
pub(crate) fn decode(
    coder: &mut impl TextCoder,
    params: &TextParams,
    symbols: &[Rc<Plane>],
    out: &mut Plane,
) -> Result<(), Error> {
    let budget = out.budget().clone();
    budget.check_work(u64::from(params.instances) * INSTANCE_WORK)?;

    // All of these are sums of at most 2^32 numbers of 34 bits, whose overflow only takes a
    // malicious stream: saturating is enough.
    let strips = 1i64 << params.log_strips;
    let mut strip_t = coder.strip_delta()?.saturating_mul(-strips);
    let mut first_s = 0i64;
    let mut done = 0;
    while done < params.instances {
        strip_t = strip_t.saturating_add(coder.strip_delta()?.saturating_mul(strips));
        first_s = first_s.saturating_add(coder.first_s()?);
        let mut s = first_s;
        loop {
            budget.spend(INSTANCE_WORK)?;
            let offset_t = match params.log_strips {
                0 => 0,
                log_strips => coder.offset_t(log_strips)?,
            };
            let t = strip_t.saturating_add(offset_t);
            let id = coder.symbol_id()?;
            let symbol = symbols
                .get(id)
                .ok_or(Error::InvalidData("symbol ID out of range"))?;
            if params.refine && coder.refined()? {
                let deltas = coder.refinement_deltas()?;
                let instance = decode_refined(coder, symbol, &deltas)?;
                s = place(params, &instance, s, t, out)?;
            } else {
                s = place(params, symbol, s, t, out)?;
            }
            done += 1;
            match coder.delta_s() {
                Ok(Some(delta)) if done < params.instances => {
                    s = s.saturating_add(delta).saturating_add(params.gap);
                }
                // The last strip ends like the others, but nothing depends on it.
                Err(error) if done < params.instances => return Err(error),
                _ => break,
            }
        }
    }
    Ok(())
}

/// Decodes the bitmap of an instance coded as a refinement (6.4.11).
fn decode_refined(
    coder: &mut impl TextCoder,
    symbol: &Plane,
    deltas: &Deltas,
) -> Result<Plane, Error> {
    let size = |size: u32, delta: i64| {
        u32::try_from(i64::from(size) + delta)
            .map_err(|_| Error::InvalidData("invalid size of a refined symbol"))
    };
    let mut out = Plane::new(
        size(symbol.width(), deltas.width)?,
        size(symbol.height(), deltas.height)?,
        false,
        symbol.budget(),
    )?;
    let reference = Reference {
        bitmap: symbol,
        dx: (deltas.width >> 1) + deltas.x,
        dy: (deltas.height >> 1) + deltas.y,
    };
    coder.refine(reference, &mut out)?;
    Ok(out)
}

/// Draws an instance and gives the updated CURS (6.4.5, steps 3c vi to x).
///
/// In every case of the standard the instance starts at `s` along the S axis and CURS ends on its
/// last row or column, so the corner only matters across that axis.
fn place(
    params: &TextParams,
    instance: &Plane,
    s: i64,
    t: i64,
    out: &mut Plane,
) -> Result<i64, Error> {
    let last_column = i64::from(instance.width()) - 1;
    let last_row = i64::from(instance.height()) - 1;
    let Corner { right, bottom } = params.corner;
    if params.transposed {
        let x = if right {
            t.saturating_sub(last_column)
        } else {
            t
        };
        out.draw(instance, x, s, params.op)?;
        Ok(s.saturating_add(last_row))
    } else {
        let y = if bottom {
            t.saturating_sub(last_row)
        } else {
            t
        };
        out.draw(instance, s, y, params.op)?;
        Ok(s.saturating_add(last_column))
    }
}

/// The contexts of all the integer decoding procedures of a text region.
pub(crate) struct ArithmeticContexts {
    dt: IntDecoder,
    fs: IntDecoder,
    ds: IntDecoder,
    it: IntDecoder,
    ri: IntDecoder,
    rdw: IntDecoder,
    rdh: IntDecoder,
    pub rdx: IntDecoder,
    pub rdy: IntDecoder,
    pub id: SymbolIdDecoder,
}

impl ArithmeticContexts {
    pub fn new(id_bits: u32, budget: &Budget) -> Result<Self, Error> {
        Ok(Self {
            dt: IntDecoder::new(),
            fs: IntDecoder::new(),
            ds: IntDecoder::new(),
            it: IntDecoder::new(),
            ri: IntDecoder::new(),
            rdw: IntDecoder::new(),
            rdh: IntDecoder::new(),
            rdx: IntDecoder::new(),
            rdy: IntDecoder::new(),
            id: SymbolIdDecoder::new(id_bits, budget)?,
        })
    }
}

/// How refined instances are coded: the parameters and the contexts, which the whole segment shares.
pub(crate) struct Refiner {
    pub params: RefinementParams,
    pub contexts: RefinementContexts,
}

/// [`TextCoder`] for arithmetic coding.
pub(crate) struct ArithmeticText<'a, 'd> {
    pub mq: &'a mut MqDecoder<'d>,
    pub contexts: &'a mut ArithmeticContexts,
    pub refiner: Option<&'a mut Refiner>,
}

impl ArithmeticText<'_, '_> {
    /// Values decoded past the end of truncated data are made up.
    fn checked<T>(&self, value: Result<T, Error>) -> Result<T, Error> {
        if self.mq.exhausted() {
            return Err(Error::UnexpectedEof);
        }
        value
    }
}

impl TextCoder for ArithmeticText<'_, '_> {
    fn strip_delta(&mut self) -> Result<i64, Error> {
        let value = self.contexts.dt.decode_value(self.mq);
        self.checked(value)
    }

    fn first_s(&mut self) -> Result<i64, Error> {
        let value = self.contexts.fs.decode_value(self.mq);
        self.checked(value)
    }

    fn delta_s(&mut self) -> Result<Option<i64>, Error> {
        let value = self.contexts.ds.decode(self.mq);
        self.checked(Ok(value))
    }

    fn offset_t(&mut self, _log_strips: u32) -> Result<i64, Error> {
        let value = self.contexts.it.decode_value(self.mq);
        self.checked(value)
    }

    fn symbol_id(&mut self) -> Result<usize, Error> {
        let id = self.contexts.id.decode(self.mq);
        self.checked(Ok(id))
    }

    fn refined(&mut self) -> Result<bool, Error> {
        let value = self.contexts.ri.decode_value(self.mq);
        self.checked(value).map(|value| value != 0)
    }

    fn refinement_deltas(&mut self) -> Result<Deltas, Error> {
        let contexts = &mut *self.contexts;
        let deltas = Deltas {
            width: contexts.rdw.decode_value(self.mq)?,
            height: contexts.rdh.decode_value(self.mq)?,
            x: contexts.rdx.decode_value(self.mq)?,
            y: contexts.rdy.decode_value(self.mq)?,
        };
        self.checked(Ok(deltas))
    }

    fn refine(&mut self, reference: Reference<'_>, out: &mut Plane) -> Result<(), Error> {
        let refiner = self.refiner.as_deref_mut().ok_or(NO_REFINER)?;
        let Refiner { params, contexts } = refiner;
        refinement::decode(self.mq, params, reference, contexts, out)
    }
}

const NO_REFINER: Error = Error::InvalidData("refined symbol where none is allowed");

/// The Huffman tables of a text region.
pub(crate) struct TextTables {
    pub fs: Rc<HuffmanTable>,
    pub ds: Rc<HuffmanTable>,
    pub dt: Rc<HuffmanTable>,
    pub rdw: Rc<HuffmanTable>,
    pub rdh: Rc<HuffmanTable>,
    pub rdx: Rc<HuffmanTable>,
    pub rdy: Rc<HuffmanTable>,
    pub rsize: Rc<HuffmanTable>,
}

/// How symbol IDs are coded with Huffman coding.
pub(crate) enum SymbolCodes {
    Table(Box<HuffmanTable>),
    /// Plain numbers of this many bits.
    Fixed(u32),
}

/// [`TextCoder`] for Huffman coding.
pub(crate) struct HuffmanText<'a, 'd> {
    pub bits: &'a mut BitReader<'d>,
    pub tables: &'a TextTables,
    pub ids: &'a SymbolCodes,
    pub refiner: Option<&'a mut Refiner>,
}

impl TextCoder for HuffmanText<'_, '_> {
    fn strip_delta(&mut self) -> Result<i64, Error> {
        self.tables.dt.decode_value(self.bits)
    }

    fn first_s(&mut self) -> Result<i64, Error> {
        self.tables.fs.decode_value(self.bits)
    }

    fn delta_s(&mut self) -> Result<Option<i64>, Error> {
        self.tables.ds.decode(self.bits)
    }

    fn offset_t(&mut self, log_strips: u32) -> Result<i64, Error> {
        self.bits.read(log_strips).map(i64::from)
    }

    fn symbol_id(&mut self) -> Result<usize, Error> {
        match self.ids {
            SymbolCodes::Table(table) => Ok(table.decode_value(self.bits)? as usize),
            SymbolCodes::Fixed(len) => Ok(self.bits.read(*len)? as usize),
        }
    }

    fn refined(&mut self) -> Result<bool, Error> {
        self.bits.read(1).map(|bit| bit == 1)
    }

    fn refinement_deltas(&mut self) -> Result<Deltas, Error> {
        Ok(Deltas {
            width: self.tables.rdw.decode_value(self.bits)?,
            height: self.tables.rdh.decode_value(self.bits)?,
            x: self.tables.rdx.decode_value(self.bits)?,
            y: self.tables.rdy.decode_value(self.bits)?,
        })
    }

    fn refine(&mut self, reference: Reference<'_>, out: &mut Plane) -> Result<(), Error> {
        let refiner = self.refiner.as_deref_mut().ok_or(NO_REFINER)?;
        refine_embedded(self.bits, &self.tables.rsize, refiner, reference, out)
    }
}

/// Decodes a refinement bitmap embedded in Huffman-coded data: its size in bytes, then arithmetic
/// data between byte boundaries.
pub(crate) fn refine_embedded(
    bits: &mut BitReader<'_>,
    size_table: &HuffmanTable,
    refiner: &mut Refiner,
    reference: Reference<'_>,
    out: &mut Plane,
) -> Result<(), Error> {
    let size = usize::try_from(size_table.decode_value(bits)?)
        .map_err(|_| Error::InvalidData("negative size of refinement data"))?;
    let (data, truncated) = bits.take_up_to(size);
    let mut mq = MqDecoder::new(data, truncated);
    let Refiner { params, contexts } = refiner;
    refinement::decode(&mut mq, params, reference, contexts, out)
}

/// Gives out the custom tables that a segment refers to, in order.
pub(crate) struct TableSelector<'a> {
    pub custom: std::slice::Iter<'a, Rc<HuffmanTable>>,
    pub budget: &'a Budget,
}

impl TableSelector<'_> {
    /// The table for a selection field: one of the `standard` ones, or the next custom table if the
    /// field has its highest value, 3 or `custom` for fields of a single bit.
    pub fn select(
        &mut self,
        field: u16,
        custom: u16,
        standard: &[u8],
    ) -> Result<Rc<HuffmanTable>, Error> {
        if field == custom {
            return self
                .custom
                .next()
                .cloned()
                .ok_or(Error::InvalidSegment("missing custom Huffman table"));
        }
        let number = standard
            .get(usize::from(field))
            .ok_or(Error::InvalidSegment("unknown Huffman table selection"))?;
        HuffmanTable::standard(*number, self.budget).map(Rc::new)
    }
}

/// ceil(log2(`count`)): the length of the symbol IDs with arithmetic coding.
pub(crate) fn id_bits(count: usize) -> u32 {
    usize::BITS - count.saturating_sub(1).leading_zeros()
}

/// The data of a text region segment, after the region information field.
pub(crate) struct TextSegment<'a> {
    params: TextParams,
    background: bool,
    refinement: RefinementParams,
    /// Selection flags, if the coding is Huffman.
    huffman: Option<u16>,
    data: &'a [u8],
    truncated: bool,
}

impl<'a> TextSegment<'a> {
    /// Reads the fields of 7.4.3.1 up to the number of instances.
    pub fn parse(mut fields: ByteReader<'a>, truncated: bool) -> Result<Self, Error> {
        let flags = fields.u16()?;
        let huffman = match flags & 1 {
            0 => None,
            _ => Some(fields.u16()?),
        };
        let refine = flags & 2 != 0;
        let template = (flags >> 15) as u8;
        let at = if refine && template == 0 {
            fields.positions()?
        } else {
            [(-1, -1); 2]
        };
        // SBDSOFFSET is a signed number of 5 bits.
        let gap = i64::from((flags >> 10 & 31) as i8 ^ 16) - 16;
        Ok(Self {
            params: TextParams {
                instances: fields.u32()?,
                log_strips: u32::from(flags >> 2 & 3),
                gap,
                op: CombineOp::from_code((flags >> 7 & 3) as u8)?,
                transposed: flags & 0x40 != 0,
                corner: Corner::from_code(flags >> 4 & 3),
                refine,
            },
            background: flags & 0x200 != 0,
            refinement: RefinementParams {
                template,
                typical: false,
                at,
            },
            huffman,
            data: fields.rest(),
            truncated,
        })
    }

    /// SBDEFPIXEL, the colour that the bitmap starts with.
    pub fn background(&self) -> bool {
        self.background
    }

    /// Decodes the region into `out`, which must have the background colour.
    pub fn decode(
        &self,
        symbols: &[Rc<Plane>],
        custom_tables: &[Rc<HuffmanTable>],
        out: &mut Plane,
    ) -> Result<(), Error> {
        let budget = &out.budget().clone();
        let mut refiner = if self.params.refine {
            Some(Refiner {
                params: self.refinement,
                contexts: RefinementContexts::new(self.refinement.template, budget)?,
            })
        } else {
            None
        };
        let refiner = refiner.as_mut();
        let Some(flags) = self.huffman else {
            let mut coder = ArithmeticText {
                mq: &mut MqDecoder::new(self.data, self.truncated),
                contexts: &mut ArithmeticContexts::new(id_bits(symbols.len()), budget)?,
                refiner,
            };
            return decode(&mut coder, &self.params, symbols, out);
        };

        let mut selector = TableSelector {
            custom: custom_tables.iter(),
            budget,
        };
        let tables = &TextTables {
            fs: selector.select(flags & 3, 3, &[6, 7])?,
            ds: selector.select(flags >> 2 & 3, 3, &[8, 9, 10])?,
            dt: selector.select(flags >> 4 & 3, 3, &[11, 12, 13])?,
            rdw: selector.select(flags >> 6 & 3, 3, &[14, 15])?,
            rdh: selector.select(flags >> 8 & 3, 3, &[14, 15])?,
            rdx: selector.select(flags >> 10 & 3, 3, &[14, 15])?,
            rdy: selector.select(flags >> 12 & 3, 3, &[14, 15])?,
            rsize: selector.select(flags >> 14 & 1, 1, &[1])?,
        };
        let bits = &mut BitReader::new(self.data);
        let ids = read_symbol_codes(bits, symbols.len(), budget)?;
        let ids = &SymbolCodes::Table(Box::new(ids));
        let mut coder = HuffmanText {
            bits,
            tables,
            ids,
            refiner,
        };
        decode(&mut coder, &self.params, symbols, out)
    }
}

/// Reads the symbol ID Huffman table of a text region (7.4.3.1.7).
fn read_symbol_codes(
    bits: &mut BitReader<'_>,
    symbols: usize,
    budget: &Budget,
) -> Result<HuffmanTable, Error> {
    let mut run_lens = [0u8; 35];
    for len in &mut run_lens {
        *len = bits.read(4)? as u8;
    }
    let runs = HuffmanTable::from_prefix_lengths(&run_lens, budget)?;

    let mut lens: Held<u8> = Held::new(budget);
    while lens.len() < symbols {
        let code = runs.decode_value(bits)?;
        let (len, count) = match code {
            32 => {
                let last = *lens
                    .last()
                    .ok_or(Error::InvalidData("no symbol code length to repeat"))?;
                (last, 3 + bits.read(2)?)
            }
            33 => (0, 3 + bits.read(3)?),
            34 => (0, 11 + bits.read(7)?),
            len => (len as u8, 1),
        };
        let end = (lens.len() + count as usize).min(symbols);
        lens.extend_to(end, len)?;
    }
    bits.align();
    HuffmanTable::from_prefix_lengths(&lens, budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::huffman::tests::CodeBook;
    use crate::test_support::{BitWriter, big_budget};

    /// Writes the lengths of the run codes, all of 6 bits.
    fn run_code_lengths(out: &mut BitWriter) {
        for _ in 0..35 {
            out.bits(6, 4);
        }
    }

    #[test]
    fn symbol_code_lengths_use_the_run_codes() {
        // Example 1 of 7.4.3.1.7.
        let data = [
            0x50, 0x03, 0x35, 0x32, 0x53, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x35, 0x0F, 0x8B, 0x30, 0x9E, 0xB8, 0x5F, 0x1D, 0xD2, 0x83, 0x00,
        ];
        let lens = [
            0, 0, 0, 9, 6, 6, 6, 6, 3, 4, 4, 4, 4, 4, 4, 0, 7, 9, 8, 7, 5, 5, 5, 5, 5, 5, 3, 6, 7,
            4, 7, 7,
        ];
        let budget = big_budget();
        let mut bits = BitReader::new(&data);
        let table = read_symbol_codes(&mut bits, lens.len(), &budget).unwrap();
        assert!(bits.read(1).is_err(), "all of the data is used");

        let book = CodeBook::from_lengths(&lens);
        let used = (0..lens.len()).filter(|&i| lens[i] > 0);
        let mut coded = BitWriter::default();
        for id in used.clone() {
            book.encode(&mut coded, Some(id as i64));
        }
        let coded = coded.finish();
        let mut bits = BitReader::new(&coded);
        for id in used {
            assert_eq!(table.decode_value(&mut bits).unwrap(), id as i64);
        }
    }

    #[test]
    fn symbol_code_lengths_repeat() {
        // Every run code has 6 bits, so its code is its number: 5, repeat it 3 + 2 times, 3 + 1
        // zeros, 11 + 2 zeros, 5 and a repetition that goes on past the last symbol.
        let mut data = BitWriter::default();
        run_code_lengths(&mut data);
        for (value, len) in [(5, 6), (32, 6), (2, 2), (33, 6), (1, 3), (34, 6), (2, 7)] {
            data.bits(value, len);
        }
        for (value, len) in [(5, 6), (32, 6), (3, 2)] {
            data.bits(value, len);
        }
        let data = data.finish();
        let budget = big_budget();
        let mut lens = [0; 26];
        lens[..6].fill(5);
        lens[23..].fill(5);
        let table = read_symbol_codes(&mut BitReader::new(&data), 26, &budget).unwrap();
        for (code, id) in (0..6).chain(23..26).enumerate() {
            let coded = [(code as u8) << 3];
            let value = table.decode_value(&mut BitReader::new(&coded)).unwrap();
            assert_eq!(value, id);
        }
        assert!(
            table
                .decode_value(&mut BitReader::new(&[0xFF, 0xFF]))
                .is_err()
        );
        assert_eq!(lens.iter().filter(|&&len| len > 0).count(), 9);
    }

    #[test]
    fn symbol_code_lengths_cannot_begin_with_a_repetition() {
        let mut data = BitWriter::default();
        run_code_lengths(&mut data);
        data.bits(32, 6);
        data.bits(0, 2);
        let data = data.finish();
        let budget = big_budget();
        assert!(read_symbol_codes(&mut BitReader::new(&data), 9, &budget).is_err());
    }
}
