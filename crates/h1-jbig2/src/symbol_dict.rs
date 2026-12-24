//! Symbol dictionaries (T.88 6.5 and 7.4.2).

use std::rc::Rc;

use crate::Error;
use crate::arith::{IntDecoder, MqDecoder};
use crate::bitmap::{CombineOp, PLANE_OVERHEAD, Plane};
use crate::bits::{BitReader, ByteReader};
use crate::budget::{Budget, Held};
use crate::generic::{self, GenericContexts, GenericParams};
use crate::huffman::HuffmanTable;
use crate::mmr;
use crate::refinement::{Reference, RefinementContexts, RefinementParams};
use crate::text_region::{
    self, ArithmeticContexts, ArithmeticText, Corner, HuffmanText, Refiner, SymbolCodes,
    TableSelector, TextCoder, TextParams, TextTables, refine_embedded,
};

/// The result of decoding a symbol dictionary segment.
pub(crate) struct SymbolDict {
    /// The exported symbols.
    pub symbols: Held<Rc<Plane>>,
    /// The contexts kept for dictionaries that refer to this one, if the segment says so.
    pub retained: Option<Contexts>,
}

/// The contexts that one dictionary can hand to another (7.4.2.2, steps 3 and 7).
pub(crate) struct Contexts {
    generic: Option<GenericContexts>,
    refinement: Option<RefinementContexts>,
}

impl Contexts {
    fn try_clone(&self) -> Result<Self, Error> {
        let generic = self.generic.as_ref();
        let refinement = self.refinement.as_ref();
        Ok(Self {
            generic: generic.map(GenericContexts::try_clone).transpose()?,
            refinement: refinement.map(RefinementContexts::try_clone).transpose()?,
        })
    }
}

/// The parameters of a symbol dictionary segment (7.4.2.1).
struct Header {
    huffman: bool,
    /// SDREFAGG: symbols are coded as refinements or aggregates of other symbols.
    aggregate: bool,
    /// Selection of the Huffman tables for DH, DW, BMSIZE and AGGINST.
    table_flags: u16,
    inherit_contexts: bool,
    retain_contexts: bool,
    generic: GenericParams,
    refinement: RefinementParams,
    /// SDNUMNEWSYMS. SDNUMEXSYMS is not used: the export flags say it all.
    new: u32,
}

impl Header {
    fn parse(fields: &mut ByteReader<'_>) -> Result<Self, Error> {
        let flags = fields.u16()?;
        let huffman = flags & 1 != 0;
        let aggregate = flags & 2 != 0;
        let template = (flags >> 10 & 3) as u8;
        let mut at = [(0, 0); 4];
        if !huffman {
            if template == 0 {
                at = fields.positions()?;
            } else {
                [at[0]] = fields.positions()?;
            }
        }
        let refinement_template = (flags >> 12 & 1) as u8;
        let refinement_at = if aggregate && refinement_template == 0 {
            fields.positions()?
        } else {
            [(-1, -1); 2]
        };
        let _exported = fields.u32()?;
        Ok(Self {
            huffman,
            aggregate,
            table_flags: flags,
            inherit_contexts: flags & 0x100 != 0,
            retain_contexts: flags & 0x200 != 0,
            generic: GenericParams {
                template,
                typical: false,
                at,
            },
            refinement: RefinementParams {
                template: refinement_template,
                typical: false,
                at: refinement_at,
            },
            new: fields.u32()?,
        })
    }
}

/// Decodes a symbol dictionary segment.
///
/// `imported` are the symbols of the dictionaries it refers to, `custom_tables` the Huffman tables, and
/// `inherited` the contexts kept by the last of those dictionaries.
pub(crate) fn decode(
    data: &[u8],
    truncated: bool,
    imported: Held<Rc<Plane>>,
    custom_tables: &[Rc<HuffmanTable>],
    inherited: Option<&Contexts>,
    budget: &Budget,
) -> Result<SymbolDict, Error> {
    let mut fields = ByteReader::new(data);
    let header = Header::parse(&mut fields)?;
    let data = fields.rest();

    // Every symbol takes at least this much memory, so refuse impossible counts right away.
    let symbol_size = PLANE_OVERHEAD + size_of::<Rc<Plane>>() as u64;
    budget.check_bytes(u64::from(header.new) * symbol_size)?;
    let total = imported.len() + header.new as usize;

    let mut contexts = match (header.inherit_contexts, inherited) {
        (true, Some(contexts)) => contexts.try_clone()?,
        // If the flag asks for contexts that nobody kept, new ones are the best guess.
        _ => Contexts {
            generic: None,
            refinement: None,
        },
    };
    if !header.huffman && contexts.generic.is_none() {
        contexts.generic = Some(GenericContexts::new(header.generic.template, budget)?);
    }
    let mut refiner = None;
    if header.aggregate {
        refiner = Some(Refiner {
            params: header.refinement,
            contexts: match contexts.refinement.take() {
                Some(contexts) => contexts,
                None => RefinementContexts::new(header.refinement.template, budget)?,
            },
        });
    }

    let id_bits = text_region::id_bits(total);
    let decoder = Decoder {
        header: &header,
        symbols: imported,
        total,
        budget,
    };
    let symbols = if header.huffman {
        let mut selector = TableSelector {
            custom: custom_tables.iter(),
            budget,
        };
        let flags = header.table_flags;
        let mut coder = HuffmanCoder {
            bits: BitReader::new(data),
            delta_height: selector.select(flags >> 2 & 3, 3, &[4, 5])?,
            delta_width: selector.select(flags >> 4 & 3, 3, &[2, 3])?,
            bitmap_size: selector.select(flags >> 6 & 1, 1, &[1])?,
            instances: selector.select(flags >> 7 & 1, 1, &[1])?,
            export_run: HuffmanTable::standard(1, budget)?,
            ids: SymbolCodes::Fixed(id_bits),
            text_tables: match header.aggregate {
                true => Some(aggregate_tables(budget)?),
                false => None,
            },
            refiner: refiner.as_mut(),
        };
        decoder.decode(&mut coder)?
    } else {
        let mut coder = ArithmeticCoder {
            mq: MqDecoder::new(data, truncated),
            delta_height: IntDecoder::new(),
            delta_width: IntDecoder::new(),
            instances: IntDecoder::new(),
            export_run: IntDecoder::new(),
            text: match header.aggregate {
                true => Some(ArithmeticContexts::new(id_bits, budget)?),
                false => None,
            },
            params: header.generic,
            contexts: contexts.generic.as_mut(),
            refiner: refiner.as_mut(),
        };
        decoder.decode(&mut coder)?
    };

    if let Some(refiner) = refiner {
        contexts.refinement = Some(refiner.contexts);
    }
    Ok(SymbolDict {
        symbols,
        retained: header.retain_contexts.then_some(contexts),
    })
}

/// How the values that make up a symbol dictionary are coded.
trait SymbolCoder {
    /// Difference in height to the previous height class.
    fn delta_height(&mut self) -> Result<i64, Error>;
    /// Difference in width to the previous symbol, or `None` at the end of the height class.
    fn delta_width(&mut self) -> Result<Option<i64>, Error>;
    /// REFAGGNINST: number of symbol instances in an aggregate.
    fn instances(&mut self) -> Result<i64, Error>;
    /// Length of a run of symbols with the same export flag.
    fn export_run(&mut self) -> Result<i64, Error>;
    /// The symbol ID and position of an aggregate with a single instance.
    fn single_instance(&mut self) -> Result<(usize, i64, i64), Error>;
    /// Decodes the pixels of an aggregate with a single instance.
    fn refine(&mut self, reference: Reference<'_>, out: &mut Plane) -> Result<(), Error>;
    /// Decodes an aggregate with any other number of instances.
    fn aggregate(
        &mut self,
        params: &TextParams,
        symbols: &[Rc<Plane>],
        out: &mut Plane,
    ) -> Result<(), Error>;
    /// Decodes a symbol coded on its own.
    fn symbol(&mut self, out: &mut Plane) -> Result<(), Error>;
    /// Decodes the bitmap that holds all the symbols of a height class.
    fn collective(&mut self, out: &mut Plane) -> Result<(), Error>;
}

/// Work charged for each symbol and each height class on top of decoding bitmaps.
const SYMBOL_WORK: u64 = 32;

struct Decoder<'a> {
    header: &'a Header,
    /// The imported symbols followed by the new ones decoded so far.
    symbols: Held<Rc<Plane>>,
    /// Number of symbols there will be at the end.
    total: usize,
    budget: &'a Budget,
}

impl Decoder<'_> {
    /// The decoding procedure of 6.5.5; gives the exported symbols.
    fn decode(mut self, coder: &mut impl SymbolCoder) -> Result<Held<Rc<Plane>>, Error> {
        let collective = self.header.huffman && !self.header.aggregate;
        let mut widths = Held::new(self.budget);
        let mut height = 0i64;
        while self.symbols.len() < self.total {
            self.budget.spend(SYMBOL_WORK)?;
            height = height.saturating_add(coder.delta_height()?);
            let class_height = dimension(height)?;
            let mut width = 0i64;
            let mut total_width = 0i64;
            widths.truncate(0);
            while let Some(delta) = coder.delta_width()? {
                self.budget.spend(SYMBOL_WORK)?;
                if self.symbols.len() + widths.len() >= self.total {
                    return Err(Error::InvalidData("too many symbols in dictionary"));
                }
                width = width.saturating_add(delta);
                let symbol_width = dimension(width)?;
                if collective {
                    total_width += width;
                    widths.push(symbol_width)?;
                } else {
                    let mut symbol = Plane::new(symbol_width, class_height, false, self.budget)?;
                    if self.header.aggregate {
                        self.decode_aggregate(coder, &mut symbol)?;
                    } else {
                        coder.symbol(&mut symbol)?;
                    }
                    self.symbols.push(Rc::new(symbol))?;
                }
            }
            if !widths.is_empty() {
                let mut bitmap =
                    Plane::new(dimension(total_width)?, class_height, false, self.budget)?;
                coder.collective(&mut bitmap)?;
                let mut x = 0i64;
                for &width in widths.iter() {
                    let symbol = bitmap.crop(x, 0, width, class_height)?;
                    self.symbols.push(Rc::new(symbol))?;
                    x += i64::from(width);
                }
            }
        }
        self.export(coder)
    }

    /// Decodes a symbol made of instances of the previous ones (6.5.8.2).
    fn decode_aggregate(&self, coder: &mut impl SymbolCoder, out: &mut Plane) -> Result<(), Error> {
        let instances = u32::try_from(coder.instances()?)
            .map_err(|_| Error::InvalidData("invalid number of symbol instances"))?;
        if instances == 1 {
            let (id, dx, dy) = coder.single_instance()?;
            let bitmap = self
                .symbols
                .get(id)
                .ok_or(Error::InvalidData("symbol ID out of range"))?;
            return coder.refine(Reference { bitmap, dx, dy }, out);
        }
        // Table 17.
        let params = TextParams {
            instances,
            log_strips: 0,
            gap: 0,
            op: CombineOp::Or,
            transposed: false,
            corner: Corner::TOP_LEFT,
            refine: true,
        };
        coder.aggregate(&params, &self.symbols, out)
    }

    /// Decodes the export flags and picks the exported symbols (6.5.10).
    fn export(&self, coder: &mut impl SymbolCoder) -> Result<Held<Rc<Plane>>, Error> {
        let mut exported = Held::new(self.budget);
        let mut rest = &self.symbols[..];
        let mut export = false;
        while !rest.is_empty() {
            self.budget.spend(SYMBOL_WORK)?;
            let (run, tail) = usize::try_from(coder.export_run()?)
                .ok()
                .and_then(|run| rest.split_at_checked(run))
                .ok_or(Error::InvalidData("invalid run of export flags"))?;
            if export {
                self.budget.spend(4 * run.len() as u64)?;
                for symbol in run {
                    exported.push(Rc::clone(symbol))?;
                }
            }
            rest = tail;
            export = !export;
        }
        Ok(exported)
    }
}

/// Checks the width or height of a symbol.
fn dimension(value: i64) -> Result<u32, Error> {
    u32::try_from(value).map_err(|_| Error::InvalidData("invalid symbol size"))
}

const NO_AGGREGATES: Error = Error::InvalidData("aggregate symbol where none is allowed");

struct ArithmeticCoder<'a> {
    mq: MqDecoder<'a>,
    delta_height: IntDecoder,
    delta_width: IntDecoder,
    instances: IntDecoder,
    export_run: IntDecoder,
    text: Option<ArithmeticContexts>,
    params: GenericParams,
    contexts: Option<&'a mut GenericContexts>,
    refiner: Option<&'a mut Refiner>,
}

impl ArithmeticCoder<'_> {
    /// Values decoded past the end of truncated data are made up.
    fn checked<T>(&self, value: Result<T, Error>) -> Result<T, Error> {
        if self.mq.exhausted() {
            return Err(Error::UnexpectedEof);
        }
        value
    }
}

impl SymbolCoder for ArithmeticCoder<'_> {
    fn delta_height(&mut self) -> Result<i64, Error> {
        let value = self.delta_height.decode_value(&mut self.mq);
        self.checked(value)
    }

    fn delta_width(&mut self) -> Result<Option<i64>, Error> {
        let value = self.delta_width.decode(&mut self.mq);
        self.checked(Ok(value))
    }

    fn instances(&mut self) -> Result<i64, Error> {
        let value = self.instances.decode_value(&mut self.mq);
        self.checked(value)
    }

    fn export_run(&mut self) -> Result<i64, Error> {
        let value = self.export_run.decode_value(&mut self.mq);
        self.checked(value)
    }

    fn single_instance(&mut self) -> Result<(usize, i64, i64), Error> {
        let text = self.text.as_mut().ok_or(NO_AGGREGATES)?;
        let instance = (
            text.id.decode(&mut self.mq),
            text.rdx.decode_value(&mut self.mq)?,
            text.rdy.decode_value(&mut self.mq)?,
        );
        self.checked(Ok(instance))
    }

    fn refine(&mut self, reference: Reference<'_>, out: &mut Plane) -> Result<(), Error> {
        let mut text = ArithmeticText {
            mq: &mut self.mq,
            contexts: self.text.as_mut().ok_or(NO_AGGREGATES)?,
            refiner: self.refiner.as_deref_mut(),
        };
        text.refine(reference, out)
    }

    fn aggregate(
        &mut self,
        params: &TextParams,
        symbols: &[Rc<Plane>],
        out: &mut Plane,
    ) -> Result<(), Error> {
        let mut text = ArithmeticText {
            mq: &mut self.mq,
            contexts: self.text.as_mut().ok_or(NO_AGGREGATES)?,
            refiner: self.refiner.as_deref_mut(),
        };
        text_region::decode(&mut text, params, symbols, out)
    }

    fn symbol(&mut self, out: &mut Plane) -> Result<(), Error> {
        let contexts = self
            .contexts
            .as_deref_mut()
            .ok_or(Error::InvalidSegment("no contexts for symbols"))?;
        generic::decode(&mut self.mq, &self.params, None, contexts, out)
    }

    fn collective(&mut self, _out: &mut Plane) -> Result<(), Error> {
        Err(Error::InvalidData("collective bitmap in arithmetic data"))
    }
}

struct HuffmanCoder<'a> {
    bits: BitReader<'a>,
    delta_height: Rc<HuffmanTable>,
    delta_width: Rc<HuffmanTable>,
    bitmap_size: Rc<HuffmanTable>,
    instances: Rc<HuffmanTable>,
    export_run: HuffmanTable,
    ids: SymbolCodes,
    text_tables: Option<TextTables>,
    refiner: Option<&'a mut Refiner>,
}

/// The tables of aggregate symbols (Table 17 and 6.5.8.2.2).
fn aggregate_tables(budget: &Budget) -> Result<TextTables, Error> {
    let table = |number| HuffmanTable::standard(number, budget).map(Rc::new);
    let delta = table(15)?;
    Ok(TextTables {
        fs: table(6)?,
        ds: table(8)?,
        dt: table(11)?,
        rdw: Rc::clone(&delta),
        rdh: Rc::clone(&delta),
        rdx: Rc::clone(&delta),
        rdy: delta,
        rsize: table(1)?,
    })
}

impl SymbolCoder for HuffmanCoder<'_> {
    fn delta_height(&mut self) -> Result<i64, Error> {
        self.delta_height.decode_value(&mut self.bits)
    }

    fn delta_width(&mut self) -> Result<Option<i64>, Error> {
        self.delta_width.decode(&mut self.bits)
    }

    fn instances(&mut self) -> Result<i64, Error> {
        self.instances.decode_value(&mut self.bits)
    }

    fn export_run(&mut self) -> Result<i64, Error> {
        self.export_run.decode_value(&mut self.bits)
    }

    fn single_instance(&mut self) -> Result<(usize, i64, i64), Error> {
        let mut text = HuffmanText {
            bits: &mut self.bits,
            tables: self.text_tables.as_ref().ok_or(NO_AGGREGATES)?,
            ids: &self.ids,
            refiner: None,
        };
        let id = text.symbol_id()?;
        let dx = text.tables.rdx.decode_value(text.bits)?;
        let dy = text.tables.rdy.decode_value(text.bits)?;
        Ok((id, dx, dy))
    }

    fn refine(&mut self, reference: Reference<'_>, out: &mut Plane) -> Result<(), Error> {
        let tables = self.text_tables.as_ref().ok_or(NO_AGGREGATES)?;
        let refiner = self.refiner.as_deref_mut().ok_or(NO_AGGREGATES)?;
        refine_embedded(&mut self.bits, &tables.rsize, refiner, reference, out)
    }

    fn aggregate(
        &mut self,
        params: &TextParams,
        symbols: &[Rc<Plane>],
        out: &mut Plane,
    ) -> Result<(), Error> {
        let mut text = HuffmanText {
            bits: &mut self.bits,
            tables: self.text_tables.as_ref().ok_or(NO_AGGREGATES)?,
            ids: &self.ids,
            refiner: self.refiner.as_deref_mut(),
        };
        text_region::decode(&mut text, params, symbols, out)
    }

    fn symbol(&mut self, _out: &mut Plane) -> Result<(), Error> {
        Err(Error::InvalidData("arithmetic symbol in Huffman data"))
    }

    /// The bitmap of a height class (6.5.9): its size in bytes, then MMR data, or the pixels as they
    /// are if the size is 0.
    fn collective(&mut self, out: &mut Plane) -> Result<(), Error> {
        let size = usize::try_from(self.bitmap_size.decode_value(&mut self.bits)?)
            .map_err(|_| Error::InvalidData("negative size of collective bitmap"))?;
        if size > 0 {
            let data = self.bits.take(size)?;
            return mmr::decode(&mut BitReader::new(data), out);
        }
        let pixels = self.bits.take(out.data_mut().len())?;
        out.set_data(pixels);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::huffman::tests::CodeBook;
    use crate::test_support::{BitWriter, Image, XorShift, big_budget};

    #[test]
    fn height_classes_can_go_down() {
        // Table B.5 for the heights, which unlike B.4 has negative numbers, B.3 for the widths, which
        // has them too, and B.1 for the rest.
        let flags: u16 = 1 | 1 << 2 | 1 << 4;
        let [heights, widths, sizes] = [5, 3, 1].map(CodeBook::standard);
        let mut rng = XorShift::new(1);
        let classes = [[(9, 80), (4, 80)], [(12, 3), (5, 3)]];
        let mut bits = BitWriter::default();
        let mut expected = Vec::new();
        let mut last_height = 0;
        for class in classes {
            let height = class[0].1;
            heights.encode(&mut bits, Some(height - last_height));
            last_height = height;
            let total_width = class.iter().map(|&(width, _)| width).sum();
            let collective = Image::random(total_width, height, &mut rng);
            let mut start = 0;
            for (width, height) in class {
                widths.encode(
                    &mut bits,
                    Some(if start == 0 { width } else { width - start }),
                );
                let symbol = |x, y| collective.get(start + x, y) == 1;
                expected.push(Image::from_fn(width, height, symbol));
                start += width;
            }
            widths.encode(&mut bits, None);
            // Not compressed.
            sizes.encode(&mut bits, Some(0));
            bits.bytes(&collective.to_bytes());
        }
        sizes.encode(&mut bits, Some(0));
        sizes.encode(&mut bits, Some(4));

        let mut data = flags.to_be_bytes().to_vec();
        data.extend(4u32.to_be_bytes());
        data.extend(4u32.to_be_bytes());
        data.extend(bits.finish());
        let budget = big_budget();
        let dictionary = decode(&data, false, Held::new(&budget), &[], None, &budget).unwrap();
        let symbols: Vec<_> = dictionary
            .symbols
            .iter()
            .map(|s| Image::from_plane(s))
            .collect();
        assert_eq!(symbols, expected);
        assert!(dictionary.retained.is_none(), "it was not asked for");
    }
}
