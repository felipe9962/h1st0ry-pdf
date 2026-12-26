//! Tests of whole streams, made with the encoders of [`crate::test_support`], through [`decode`].

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::bitmap::CombineOp;
use crate::huffman::tests::CodeBook;
use crate::mmr::tests::encode as encode_mmr;
use crate::segment::kind;
use crate::test_support::segments::*;
use crate::test_support::*;
use crate::text_region::{Corner, TextParams, id_bits};
use crate::{Error, Limits, decode};

const OPERATORS: [CombineOp; 5] = [
    CombineOp::Or,
    CombineOp::And,
    CombineOp::Xor,
    CombineOp::Xnor,
    CombineOp::Replace,
];

fn blank(width: i64, height: i64) -> Image {
    Image::from_fn(width, height, |_, _| false)
}

/// A copy of `data` with a random kind of damage.
fn damaged(data: &[u8], rng: &mut XorShift) -> Vec<u8> {
    let mut data = data.to_vec();
    let len = data.len() as u32;
    let kind = rng.below(5);
    for _ in 0..1 + rng.below(4) {
        let i = rng.below(len) as usize;
        match kind {
            0 => data[i] ^= 1 << rng.below(8),
            1 => data[i] = [0, 0x7F, 0x80, 0xFF][rng.below(4) as usize],
            2 => data[i] = rng.next() as u8,
            3 => data.copy_within(i.., rng.below(i as u32 + 1) as usize),
            _ => data.truncate(i.max(1)),
        }
    }
    data
}

/// Decodes damaged copies of a stream: there must be no panic, and any page must be within the limits.
fn check_damaged(stream: &[u8], globals: Option<&[u8]>) {
    let limits = Limits {
        max_pixels: 1 << 18,
        max_alloc_bytes: 1 << 22,
        until: None,
    };
    let mut rng = XorShift::new(stream.len() as u64);
    for i in 0..30 {
        let result = match globals {
            Some(globals) if i % 2 == 0 => {
                decode(stream, Some(&damaged(globals, &mut rng)), &limits)
            }
            _ => decode(&damaged(stream, &mut rng), globals, &limits),
        };
        if let Ok(page) = result {
            assert!(u64::from(page.width) * u64::from(page.height) <= limits.max_pixels);
            let row_bytes = page.width.div_ceil(8) as usize;
            assert_eq!(page.data.len(), row_bytes * page.height as usize);
        }
    }
}

/// Decodes a stream and compares the page with `expected`. Tries damaged copies of the stream too.
#[track_caller]
fn check(name: &str, stream: &Stream, globals: Option<&Stream>, expected: &Image) {
    let globals = globals.map(|globals| &globals.bytes[..]);
    let page = decode(&stream.bytes, globals, &Limits::default()).unwrap();
    assert_eq!(
        (page.width.into(), page.height.into()),
        (expected.width, expected.height),
        "{name}"
    );
    assert!(page.data == expected.to_bytes(), "{name}: wrong pixels");
    check_damaged(&stream.bytes, globals);
}

/// The positions of the adaptive pixels: the nominal ones or, sometimes, others.
fn some_positions(template: u8, rng: &mut XorShift) -> Vec<(i8, i8)> {
    let mut at = nominal_at(template);
    if rng.below(3) == 0 {
        for at in &mut at {
            *at = match rng.below(3) {
                0 => (-1 - rng.below(20) as i8, 0),
                1 => (rng.below(40) as i8 - 20, -1 - rng.below(6) as i8),
                _ => *at,
            };
        }
    }
    at
}

fn some_refinement_positions(rng: &mut XorShift) -> [(i8, i8); 2] {
    match rng.below(2) {
        0 => [(-1, -1); 2],
        _ => [
            (rng.below(9) as i8 - 4, -1 - rng.below(3) as i8),
            (rng.below(9) as i8 - 4, rng.below(9) as i8 - 4),
        ],
    }
}

/// The data of a generic region segment.
fn generic_region(
    image: &Image,
    (x, y): (i32, i32),
    op: CombineOp,
    template: Option<u8>,
    typical: bool,
    rng: &mut XorShift,
) -> Vec<u8> {
    let mut data = region_info(image, x, y, op);
    match template {
        Some(template) => {
            data.push(template << 1 | u8::from(typical) << 3);
            let at = some_positions(template, rng);
            push_positions(&mut data, &at);
            let mut mq = MqEncoder::new();
            GenericEncoder::new(template, &at, typical).encode(&mut mq, image, None);
            data.extend(mq.finish());
        }
        None => {
            data.push(1);
            let mut bits = BitWriter::default();
            encode_mmr(image, &mut bits);
            bits.code("000000000001000000000001");
            data.extend(bits.finish());
        }
    }
    data
}

/// The data of a generic refinement region segment.
fn refinement_region(
    image: &Image,
    (x, y): (i32, i32),
    op: CombineOp,
    reference: &Image,
    rng: &mut XorShift,
) -> Vec<u8> {
    let (template, typical) = (rng.below(2) as u8, rng.below(2) == 1);
    let at = some_refinement_positions(rng);
    let mut data = region_info(image, x, y, op);
    data.push(template | u8::from(typical) << 1);
    if template == 0 {
        push_positions(&mut data, &at);
    }
    let mut mq = MqEncoder::new();
    RefinementEncoder::new(template, &at, typical).encode(&mut mq, image, reference, (0, 0));
    data.extend(mq.finish());
    data
}

/// `image` with some pixels changed.
fn noisy(image: &Image, rng: &mut XorShift) -> Image {
    Image::from_fn(image.width, image.height, |x, y| {
        (image.get(x, y) ^ u32::from(rng.below(20) == 0)) == 1
    })
}

#[test]
fn generic_regions() {
    let mut rng = XorShift::new(1);
    for case in 0..60 {
        let background = rng.below(2);
        let (width, height) = (1 + rng.below(200), 1 + rng.below(60));
        let mut page = Image::from_fn(width.into(), height.into(), |_, _| background == 1);
        let mut stream = Stream::default();
        stream.add_page(width, height, (background << 2) as u8, 0);
        for i in 0..5 {
            let image = Image::random(
                (1 + rng.below(100)).into(),
                (1 + rng.below(60)).into(),
                &mut rng,
            );
            let (x, y) = (rng.below(width + 20), rng.below(height + 10));
            let (x, y) = (x as i32, y as i32);
            let op = OPERATORS[(case + i) % 5];
            let template = [Some(0), Some(1), Some(2), Some(3), None][case % 5];
            let data = generic_region(&image, (x, y), op, template, case % 2 == 1, &mut rng);
            let kind = [kind::IMMEDIATE_GENERIC, kind::IMMEDIATE_LOSSLESS_GENERIC][i % 2];
            stream.add(kind, &[], &data);
            page.draw(&image, x.into(), y.into(), op);
        }
        stream.add(kind::END_OF_PAGE, &[], &[]);
        check(&format!("generic-{case}"), &stream, None, &page);
    }
}

#[test]
fn refinement_regions() {
    let mut rng = XorShift::new(2);
    for case in 0..60 {
        let (width, height) = (60 + rng.below(100), 40 + rng.below(60));
        let mut stream = Stream::default();
        stream.add_page(width, height, 0, 0);
        let first = Image::random(width.into(), height.into(), &mut rng);
        let data = generic_region(&first, (0, 0), CombineOp::Or, Some(1), true, &mut rng);
        stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
        let mut page = first;

        let (x, y) = (rng.below(20), rng.below(20));
        let (part_width, part_height) = (1 + rng.below(width - x), 1 + rng.below(height - y));
        let part = Image::from_fn(part_width.into(), part_height.into(), |i, j| {
            page.get(i64::from(x) + i, j + i64::from(y)) == 1
        });
        let at = (x as i32, y as i32);
        let refined;
        if case % 2 == 0 {
            // Refines the page.
            refined = noisy(&part, &mut rng);
            let data = refinement_region(&refined, at, CombineOp::Replace, &part, &mut rng);
            stream.add(kind::IMMEDIATE_REFINEMENT, &[], &data);
        } else {
            // Refines an intermediate region that was never drawn, twice.
            let first = Image::random(part.width, part.height, &mut rng);
            let second = noisy(&first, &mut rng);
            refined = noisy(&second, &mut rng);
            let op = CombineOp::Replace;
            let data = generic_region(&first, at, op, Some(0), false, &mut rng);
            let number = stream.add(kind::INTERMEDIATE_GENERIC, &[], &data);
            let data = refinement_region(&second, at, op, &first, &mut rng);
            let number = stream.add(kind::INTERMEDIATE_REFINEMENT, &[number], &data);
            let data = refinement_region(&refined, at, op, &second, &mut rng);
            stream.add(kind::IMMEDIATE_LOSSLESS_REFINEMENT, &[number], &data);
        }
        page.draw(&refined, x.into(), y.into(), CombineOp::Replace);
        check(&format!("refinement-{case}"), &stream, None, &page);
    }
}

/// Table 17.
const AGGREGATE_PARAMS: TextParams = TextParams {
    instances: 0,
    log_strips: 0,
    gap: 0,
    op: CombineOp::Or,
    transposed: false,
    corner: Corner::TOP_LEFT,
    refine: true,
};

/// Random strips that cover more or less a region of this size.
fn some_strips(
    params: &TextParams,
    (width, height): (i64, i64),
    symbols: &[Image],
    rng: &mut XorShift,
) -> Vec<Strip> {
    let (along, across) = match params.transposed {
        false => (width, height),
        true => (height, width),
    };
    let mut strips = Vec::new();
    let mut t = 0;
    let mut first_s = 0;
    while strips.is_empty() || t < across >> params.log_strips {
        // At least 1 for the sake of tables B.11 to B.13.
        let delta_t = 1 + i64::from(rng.below(6));
        t += delta_t;
        let start = i64::from(rng.below(12)) - 4;
        let mut s = start;
        let mut instances = Vec::new();
        while instances.is_empty() || (s < along && rng.below(12) > 0) {
            let id = rng.below(symbols.len() as u32) as usize;
            let mut size = (symbols[id].width, symbols[id].height);
            let refined = (params.refine && rng.below(3) == 0).then(|| {
                let mut near = |n: i64| (n + i64::from(rng.below(5)) - 2).max(1);
                size = (near(size.0), near(size.1));
                let (dx, dy) = (i64::from(rng.below(5)) - 2, i64::from(rng.below(5)) - 2);
                let image = noisy(
                    &Image::from_fn(size.0, size.1, |x, y| symbols[id].get(x - dx, y - dy) == 1),
                    rng,
                );
                Refined { image, dx, dy }
            });
            let delta_s = i64::from(rng.below(9)) - 2;
            s += delta_s + params.gap + if params.transposed { size.1 } else { size.0 };
            instances.push(Instance {
                delta_s,
                offset_t: rng.below(1 << params.log_strips).into(),
                id,
                refined,
            });
        }
        strips.push(Strip {
            delta_t,
            first_s: start - first_s,
            instances,
        });
        first_s = start;
    }
    strips
}

/// Height classes of symbols coded on their own.
fn plain_symbols(rng: &mut XorShift) -> Vec<Vec<Symbol>> {
    let mut height = 0;
    (0..1 + rng.below(6))
        .map(|_| {
            height += 1 + i64::from(rng.below(6));
            let mut width = 0;
            (0..1 + rng.below(7))
                .map(|_| {
                    width += i64::from(rng.below(6));
                    width = width.max(1);
                    Symbol::Plain(Image::random(width, height, rng))
                })
                .collect()
        })
        .collect()
}

/// Height classes of symbols made of others.
fn derived_symbols(symbols: &[Image], rng: &mut XorShift) -> Vec<Vec<Symbol>> {
    let mut symbols = symbols.to_vec();
    let mut height = 0;
    (0..1 + rng.below(4))
        .map(|_| {
            height += 2 + i64::from(rng.below(6));
            let mut width = 0;
            (0..1 + rng.below(4))
                .map(|_| {
                    width += 1 + i64::from(rng.below(9));
                    let mut image = blank(width, height);
                    let symbol = if rng.below(2) == 0 {
                        let id = rng.below(symbols.len() as u32) as usize;
                        let (dx, dy) = (i64::from(rng.below(5)) - 2, i64::from(rng.below(5)) - 2);
                        image.draw(&symbols[id], dx, dy, CombineOp::Or);
                        image = noisy(&image, rng);
                        let image = image.clone();
                        Symbol::Refined { image, id, dx, dy }
                    } else {
                        let params = &AGGREGATE_PARAMS;
                        let mut strips = some_strips(params, (width, height), &symbols, rng);
                        if count_instances(&strips) == 1 {
                            let mut instance = strips[0].instances[0].clone();
                            instance.delta_s = 1;
                            strips[0].instances.push(instance);
                        }
                        render_text(params, 1, &strips, &symbols, &mut image);
                        Symbol::Aggregate {
                            width,
                            height,
                            strips,
                        }
                    };
                    symbols.push(image);
                    symbol
                })
                .collect()
        })
        .collect()
}

/// A table that has a code for any value: the data of its segment and the codes.
fn some_custom_table(rng: &mut XorShift, out_of_band: bool) -> (Vec<u8>, CodeBook) {
    let short = rng.below(11);
    let mut lens = (0..11).map(|i| if i == short { 2 } else { 4 });
    let ranges: Vec<_> = lens.by_ref().take(8).map(|len| (len, 4)).collect();
    let edges = (lens.next().unwrap(), lens.next().unwrap());
    CodeBook::custom(-40, &ranges, edges, lens.next().filter(|_| out_of_band))
}

/// Picks the Huffman tables of a segment.
struct TablePicker<'a> {
    rng: &'a mut XorShift,
    stream: &'a mut Stream,
    /// The table segments to refer to.
    references: Vec<u32>,
}

impl TablePicker<'_> {
    /// One of the `standard` tables or a custom one, whose selection code is `custom`: the code and the
    /// table.
    fn pick(&mut self, standard: &[usize], custom: u16, out_of_band: bool) -> (u16, CodeBook) {
        let choice = self.rng.below(standard.len() as u32 + 1) as usize;
        match standard.get(choice) {
            Some(&number) => (choice as u16, CodeBook::standard(number)),
            None => {
                let (data, book) = some_custom_table(self.rng, out_of_band);
                self.references
                    .push(self.stream.add(kind::TABLES, &[], &data));
                (custom, book)
            }
        }
    }
}

/// What a symbol dictionary leaves behind for the next one with arithmetic coding.
struct Kept {
    aggregate: bool,
    template: u8,
    at: Vec<(i8, i8)>,
    generic: GenericEncoder,
    refinement_template: u8,
    refinement_at: [(i8, i8); 2],
    refinement: RefinementEncoder,
}

impl Kept {
    /// Random parameters and new contexts.
    fn new(aggregate: bool, rng: &mut XorShift) -> Self {
        let (template, refinement_template) = (rng.below(4) as u8, rng.below(2) as u8);
        let at = some_positions(template, rng);
        let refinement_at = some_refinement_positions(rng);
        Self {
            aggregate,
            template,
            generic: GenericEncoder::new(template, &at, false),
            at,
            refinement_template,
            refinement_at,
            refinement: RefinementEncoder::new(refinement_template, &refinement_at, false),
        }
    }
}

/// Adds a symbol dictionary to a stream; gives its segment number and what it exports.
fn add_dictionary(
    stream: &mut Stream,
    huffman: bool,
    imported: &[(u32, Vec<Image>)],
    kept: &mut Option<Kept>,
    rng: &mut XorShift,
) -> (u32, Vec<Image>) {
    let mut references: Vec<u32> = imported.iter().map(|(number, _)| *number).collect();
    let mut symbols: Vec<Image> = imported.iter().flat_map(|(_, s)| s.clone()).collect();
    let mut flags = u16::from(huffman);
    let coding = match kept.take() {
        Some(kept) => {
            flags |= 0x100;
            kept
        }
        None => Kept::new(!symbols.is_empty() && rng.below(3) > 0, rng),
    };
    let aggregate = coding.aggregate;
    let classes = if aggregate {
        derived_symbols(&symbols, rng)
    } else {
        plain_symbols(rng)
    };
    let new = classes.iter().map(Vec::len).sum::<usize>();
    let total = symbols.len() + new;
    let export_mask = if rng.below(3) == 0 {
        u64::MAX
    } else {
        rng.next()
    };
    let exported = |i: usize| i + 1 == total || export_mask >> (i % 64) & 1 == 1;
    let export_count = (0..total).filter(|&i| exported(i)).count();

    if aggregate {
        flags |= 2 | u16::from(coding.refinement_template) << 12;
    }
    let mut data = Vec::new();
    let coded;
    if huffman {
        let mut picker = TablePicker {
            rng: &mut *rng,
            stream: &mut *stream,
            references: Vec::new(),
        };
        let mut books = HashMap::new();
        let mut pick = |field, shift: u32, standard: &[usize], custom| {
            let (code, book) = picker.pick(standard, custom, field == Field::Dw);
            flags |= code << shift;
            books.insert(field, book);
        };
        pick(Field::Dh, 2, &[4, 5], 3);
        pick(Field::Dw, 4, &[2, 3], 3);
        if aggregate {
            pick(Field::Instances, 7, &[1], 1);
            books.insert(Field::Bitmap, CodeBook::standard(1));
        } else {
            pick(Field::Bitmap, 6, &[1], 1);
        }
        references.extend(picker.references);
        for (field, number) in [
            (Field::Export, 1),
            (Field::Fs, 6),
            (Field::Ds, 8),
            (Field::Dt, 11),
            (Field::Rdw, 15),
            (Field::Rdh, 15),
            (Field::Rdx, 15),
            (Field::Rdy, 15),
            (Field::Refinement, 1),
        ] {
            books.insert(field, CodeBook::standard(number));
        }
        let mut out = HuffmanOut {
            bits: BitWriter::default(),
            books,
            ids: CodeBook::from_lengths(&vec![id_bits(total).max(1) as u8; total]),
            log_strips: 0,
            mmr: rng.below(2) == 0,
            refinement: coding.refinement,
        };
        encode_symbols(
            &mut out,
            !aggregate,
            &AGGREGATE_PARAMS,
            &classes,
            &mut symbols,
            exported,
        );
        coded = out.bits.finish();
    } else {
        flags |= u16::from(coding.template) << 10 | 0x200;
        let mut out = ArithmeticOut {
            mq: MqEncoder::new(),
            fields: HashMap::new(),
            ids: SymbolIdEncoder::new(id_bits(total)),
            generic: coding.generic,
            refinement: coding.refinement,
        };
        encode_symbols(
            &mut out,
            false,
            &AGGREGATE_PARAMS,
            &classes,
            &mut symbols,
            exported,
        );
        coded = out.mq.finish();
        *kept = Some(Kept {
            generic: out.generic,
            refinement: out.refinement,
            at: coding.at.clone(),
            ..coding
        });
    }
    data.extend(flags.to_be_bytes());
    if !huffman {
        push_positions(&mut data, &coding.at);
    }
    if aggregate && coding.refinement_template == 0 {
        push_positions(&mut data, &coding.refinement_at);
    }
    data.extend((export_count as u32).to_be_bytes());
    data.extend((new as u32).to_be_bytes());
    data.extend(coded);
    let number = stream.add(kind::SYMBOL_DICTIONARY, &references, &data);
    let symbols = symbols.into_iter().enumerate();
    let symbols = symbols.filter(|(i, _)| exported(*i)).map(|(_, s)| s);
    (number, symbols.collect())
}

/// Writes the lengths of the symbol ID codes (7.4.3.1.7), repeating where possible.
fn write_id_lengths(bits: &mut BitWriter, lens: &[u8]) {
    let runs = CodeBook::from_lengths(&[6; 35]);
    for _ in 0..35 {
        bits.bits(6, 4);
    }
    let mut i = 0;
    while i < lens.len() {
        let same = lens[i..].iter().take_while(|&&len| len == lens[i]).count();
        let repeated = match lens[i] {
            0 if same >= 11 => {
                let run = same.min(138);
                runs.encode(bits, Some(34));
                bits.bits(run as u64 - 11, 7);
                run
            }
            0 if same >= 3 => {
                let run = same.min(10);
                runs.encode(bits, Some(33));
                bits.bits(run as u64 - 3, 3);
                run
            }
            len => {
                runs.encode(bits, Some(len.into()));
                if same >= 4 {
                    let run = (same - 1).min(6);
                    runs.encode(bits, Some(32));
                    bits.bits(run as u64 - 3, 2);
                    run + 1
                } else {
                    1
                }
            }
        };
        i += repeated;
    }
    bits.bytes(&[]);
}

/// Adds a text region to a stream and draws it on `page`.
fn add_text(
    stream: &mut Stream,
    page: &mut Image,
    huffman: bool,
    dictionaries: &[(u32, Vec<Image>)],
    case: u32,
    rng: &mut XorShift,
) {
    let mut references: Vec<u32> = dictionaries.iter().map(|(number, _)| *number).collect();
    let symbols: Vec<Image> = dictionaries.iter().flat_map(|(_, s)| s.clone()).collect();
    let mut params = TextParams {
        instances: 0,
        log_strips: rng.below(4),
        gap: i64::from(rng.below(12)) - 4,
        op: OPERATORS[rng.below(4) as usize],
        transposed: case & 1 == 1,
        corner: Corner {
            right: case & 2 == 2,
            bottom: case & 4 == 4,
        },
        refine: rng.below(2) == 1,
    };
    let background = rng.below(2);
    let (width, height) = (
        20 + i64::from(rng.below(100)),
        20 + i64::from(rng.below(100)),
    );
    let mut region = Image::from_fn(width, height, |_, _| background == 1);
    let strips = some_strips(&params, (width, height), &symbols, rng);
    params.instances = count_instances(&strips);
    let before = 1 + i64::from(rng.below(3));
    render_text(&params, before, &strips, &symbols, &mut region);

    let refinement_template = rng.below(2) as u8;
    let refinement_at = some_refinement_positions(rng);
    let refinement = RefinementEncoder::new(refinement_template, &refinement_at, false);
    let corner_code = match (params.corner.right, params.corner.bottom) {
        (false, true) => 0,
        (false, false) => 1,
        (true, true) => 2,
        (true, false) => 3,
    };
    let mut flags = u16::from(huffman)
        | u16::from(params.refine) << 1
        | (params.log_strips as u16) << 2
        | corner_code << 4
        | u16::from(params.transposed) << 6
        | (params.op as u16) << 7
        | (background as u16) << 9
        | (params.gap as u16 & 31) << 10;
    if params.refine {
        flags |= u16::from(refinement_template) << 15;
    }
    let mut table_flags = 0u16;
    let coded = if huffman {
        let mut picker = TablePicker {
            rng: &mut *rng,
            stream: &mut *stream,
            references: Vec::new(),
        };
        let mut books = HashMap::new();
        let mut pick = |field, shift: u32, standard: &[usize], custom| {
            let (code, book) = picker.pick(standard, custom, field == Field::Ds);
            table_flags |= code << shift;
            books.insert(field, book);
        };
        pick(Field::Fs, 0, &[6, 7], 3);
        pick(Field::Ds, 2, &[8, 9, 10], 3);
        pick(Field::Dt, 4, &[11, 12, 13], 3);
        if params.refine {
            pick(Field::Rdw, 6, &[14, 15], 3);
            pick(Field::Rdh, 8, &[14, 15], 3);
            pick(Field::Rdx, 10, &[14, 15], 3);
            pick(Field::Rdy, 12, &[14, 15], 3);
            pick(Field::Refinement, 14, &[1], 1);
        }
        references.extend(picker.references);

        // Symbols that are not used get no code, and one gets a shorter code than the rest.
        let instances = || strips.iter().flat_map(|strip| &strip.instances);
        let short = strips[0].instances[0].id;
        let lens: Vec<u8> = (0..symbols.len())
            .map(|id| match instances().any(|instance| instance.id == id) {
                true if id == short => 1,
                true => 1 + id_bits(symbols.len()) as u8,
                false => 0,
            })
            .collect();
        let mut bits = BitWriter::default();
        write_id_lengths(&mut bits, &lens);
        let mut out = HuffmanOut {
            bits,
            books,
            ids: CodeBook::from_lengths(&lens),
            log_strips: params.log_strips,
            mmr: false,
            refinement,
        };
        encode_text(&mut out, &params, before, &strips, &symbols);
        out.bits.finish()
    } else {
        let mut out = ArithmeticOut {
            mq: MqEncoder::new(),
            fields: HashMap::new(),
            ids: SymbolIdEncoder::new(id_bits(symbols.len())),
            generic: GenericEncoder::new(3, &nominal_at(3), false),
            refinement,
        };
        encode_text(&mut out, &params, before, &strips, &symbols);
        out.mq.finish()
    };

    let (x, y) = (rng.below(30) as i32, rng.below(30) as i32);
    let op = OPERATORS[rng.below(5) as usize];
    let mut data = region_info(&region, x, y, op);
    data.extend(flags.to_be_bytes());
    if huffman {
        data.extend(table_flags.to_be_bytes());
    }
    if params.refine && refinement_template == 0 {
        push_positions(&mut data, &refinement_at);
    }
    data.extend(params.instances.to_be_bytes());
    data.extend(coded);
    stream.add(kind::IMMEDIATE_TEXT, &references, &data);
    page.draw(&region, x.into(), y.into(), op);
}

/// Pages of text with one to three dictionaries, the first of them in the globals.
fn text_pages(huffman: bool) {
    let name = if huffman { "huffman" } else { "arithmetic" };
    for case in 0..160 {
        let mut rng = XorShift::new(1000 + u64::from(case));
        let rng = &mut rng;
        let mut globals = Stream::default();
        let mut kept = None;
        let mut dictionaries = vec![add_dictionary(&mut globals, huffman, &[], &mut kept, rng)];
        let mut stream = Stream {
            next: globals.next,
            ..Stream::default()
        };
        stream.add_page(150, 150, 0, 0);
        let mut page = blank(150, 150);
        for _ in 0..rng.below(3) {
            // Only some arithmetic dictionaries reuse the contexts of the previous one.
            if huffman || rng.below(2) == 0 {
                kept = None;
            }
            let from = dictionaries.len() - 1;
            let new = add_dictionary(&mut stream, huffman, &dictionaries[from..], &mut kept, rng);
            dictionaries.push(new);
        }
        let from = dictionaries.len().saturating_sub(1 + rng.below(2) as usize);
        add_text(
            &mut stream,
            &mut page,
            huffman,
            &dictionaries[from..],
            case,
            rng,
        );
        check(&format!("{name}-{case}"), &stream, Some(&globals), &page);
    }
}

#[test]
fn arithmetic_text() {
    text_pages(false);
}

#[test]
fn huffman_text() {
    text_pages(true);
}

/// Encodes bitmaps one after the other like pattern dictionaries and halftone regions do.
fn encode_bitmaps(
    images: &[Image],
    template: Option<u8>,
    first_at: (i8, i8),
    skip: Option<&Image>,
) -> Vec<u8> {
    let Some(template) = template else {
        let mut bits = BitWriter::default();
        for image in images {
            encode_mmr(image, &mut bits);
            bits.code("000000000001000000000001");
            bits.bytes(&[]);
        }
        return bits.finish();
    };
    let mut mq = MqEncoder::new();
    let at = [first_at, (-3, -1), (2, -2), (-2, -2)];
    let mut encoder = GenericEncoder::new(template, &at, false);
    for image in images {
        encoder.encode(&mut mq, image, skip);
    }
    mq.finish()
}

#[test]
fn halftone_regions() {
    let mut rng = XorShift::new(4);
    for case in 0..100 {
        let rng = &mut rng;
        let mut stream = Stream::default();
        stream.add_page(120, 120, 0, 0);
        let (pattern_width, pattern_height) = (1 + rng.below(9), 1 + rng.below(9));
        let count = 1 + rng.below(20);
        let all_patterns =
            Image::random(i64::from(pattern_width * count), pattern_height.into(), rng);
        let template = [Some(0), Some(1), Some(2), Some(3), None][rng.below(5) as usize];
        let flags = template.map_or(1, |template| template << 1);
        let mut data = vec![flags, pattern_width as u8, pattern_height as u8];
        data.extend((count - 1).to_be_bytes());
        let at = (-(pattern_width as i8), 0);
        let images = std::slice::from_ref(&all_patterns);
        data.extend(encode_bitmaps(images, template, at, None));
        let dictionary = stream.add(kind::PATTERN_DICTIONARY, &[], &data);

        let background = rng.below(2);
        let (width, height) = (1 + rng.below(100), 1 + rng.below(100));
        let mut region = Image::from_fn(width.into(), height.into(), |_, _| background == 1);
        let (grid_width, grid_height) = (1 + rng.below(20), 1 + rng.below(20));
        let grid = HalftoneGrid {
            x: rng.below(40 << 8) as i32 - (10 << 8),
            y: rng.below(80 << 8) as i32 - (10 << 8),
            step_x: rng.below(10 << 8) as u16,
            step_y: rng.below(10 << 8) as u16,
        };
        let template = [Some(0), Some(1), Some(2), Some(3), None][rng.below(5) as usize];
        // 6.6.5.1.
        let skip = (template.is_some() && rng.below(2) == 0).then(|| {
            Image::from_fn(grid_width.into(), grid_height.into(), |n, m| {
                let (x, y) = grid.cell(m, n);
                x + i64::from(pattern_width) <= 0
                    || x >= width.into()
                    || y + i64::from(pattern_height) <= 0
                    || y >= height.into()
            })
        });
        let cells = grid_width * grid_height;
        let values: Vec<u32> = (0..cells).map(|_| rng.below(count)).collect();
        let value = |n: i64, m: i64| match &skip {
            Some(skip) if skip.get(n, m) == 1 => 0,
            _ => values[(m * i64::from(grid_width) + n) as usize],
        };
        let op = OPERATORS[rng.below(5) as usize];
        for m in 0..grid_height.into() {
            for n in 0..grid_width.into() {
                let first = i64::from(value(n, m) * pattern_width);
                let pattern =
                    Image::from_fn(pattern_width.into(), pattern_height.into(), |x, y| {
                        all_patterns.get(first + x, y) == 1
                    });
                let (x, y) = grid.cell(m, n);
                region.draw(&pattern, x, y, op);
            }
        }

        let (x, y) = (rng.below(30) as i32, rng.below(30) as i32);
        let mut data = region_info(&region, x, y, CombineOp::Or);
        data.push(
            template.map_or(1, |template| template << 1)
                | u8::from(skip.is_some()) << 3
                | (op as u8) << 4
                | (background << 7) as u8,
        );
        data.extend(grid_width.to_be_bytes());
        data.extend(grid_height.to_be_bytes());
        data.extend(grid.x.to_be_bytes());
        data.extend(grid.y.to_be_bytes());
        data.extend(grid.step_x.to_be_bytes());
        data.extend(grid.step_y.to_be_bytes());
        let bits = id_bits(count as usize);
        let planes = gray_planes(grid_width.into(), grid_height.into(), bits, value);
        // Table C.4.
        let at = (
            if template.is_some_and(|t| t > 1) {
                2
            } else {
                3
            },
            -1,
        );
        data.extend(encode_bitmaps(&planes, template, at, skip.as_ref()));
        stream.add(kind::IMMEDIATE_HALFTONE, &[dictionary], &data);

        let mut page = blank(120, 120);
        page.draw(&region, x.into(), y.into(), CombineOp::Or);
        check(&format!("halftone-{case}"), &stream, None, &page);
    }
}

#[test]
fn gray_values_beyond_the_patterns_use_the_last_one() {
    let mut rng = XorShift::new(12);
    let mut stream = Stream::default();
    stream.add_page(16, 4, 0, 0);
    // Three patterns of 4 × 4, so that gray values have two bits.
    let patterns = Image::random(12, 4, &mut rng);
    let mut data = vec![0, 4, 4];
    data.extend(2u32.to_be_bytes());
    data.extend(encode_bitmaps(
        std::slice::from_ref(&patterns),
        Some(0),
        (-4, 0),
        None,
    ));
    let dictionary = stream.add(kind::PATTERN_DICTIONARY, &[], &data);

    let mut data = region_info(&blank(16, 4), 0, 0, CombineOp::Or);
    data.push(0);
    data.extend(4u32.to_be_bytes());
    data.extend(1u32.to_be_bytes());
    data.extend([0; 8]);
    data.extend((4u16 << 8).to_be_bytes());
    data.extend(0u16.to_be_bytes());
    let planes = gray_planes(4, 1, 2, |n, _| n as u32);
    data.extend(encode_bitmaps(&planes, Some(0), (3, -1), None));
    stream.add(kind::IMMEDIATE_HALFTONE, &[dictionary], &data);
    let page = Image::from_fn(16, 4, |x, y| {
        patterns.get((x / 4).min(2) * 4 + x % 4, y) == 1
    });
    check("halftone-clamped", &stream, None, &page);
}

fn end_of_stripe(stream: &mut Stream, last_row: u32) {
    stream.add(kind::END_OF_STRIPE, &[], &last_row.to_be_bytes());
}

/// A stream of a page of 40 × 30 with a region that covers it, and the region.
fn simple_page(rng: &mut XorShift) -> (Stream, Image) {
    let mut stream = Stream::default();
    stream.add_page(40, 30, 0, 0);
    let image = Image::random(40, 30, rng);
    let data = generic_region(&image, (0, 0), CombineOp::Or, Some(0), false, rng);
    stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
    (stream, image)
}

#[test]
fn striped_page_of_unknown_height() {
    let mut rng = XorShift::new(5);
    let mut stream = Stream::default();
    // Black by default, stripes of 20 rows at most.
    stream.add_page(50, u32::MAX, 4, 0x8000 | 20);
    let mut page = Image::from_fn(50, 55, |_, _| true);
    for stripe in 0..3 {
        let image = Image::random(30, 12, &mut rng);
        // The second stripe is empty.
        if stripe != 1 {
            let at = (5, stripe * 20 + 1);
            let op = CombineOp::Xor;
            let data = generic_region(&image, at, op, Some(2), false, &mut rng);
            stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
            page.draw(&image, 5, at.1.into(), op);
        }
        end_of_stripe(&mut stream, [19, 39, 54][stripe as usize]);
    }
    let without_end = stream.clone();
    stream.add(kind::END_OF_PAGE, &[], &[]);
    check("stripes", &stream, None, &page);
    check("stripes-without-end", &without_end, None, &page);

    // If the last stripe has no end, the page goes on up to the last region.
    let image = Image::random(10, 4, &mut rng);
    let mut stream = without_end;
    let data = generic_region(&image, (0, 58), CombineOp::Or, None, false, &mut rng);
    stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
    let mut longer = Image::from_fn(50, 62, |_, _| true);
    longer.draw(&page, 0, 0, CombineOp::Replace);
    longer.draw(&image, 0, 58, CombineOp::Or);
    check("stripes-unfinished", &stream, None, &longer);
}

#[test]
fn the_last_stripe_gives_the_height() {
    let mut rng = XorShift::new(11);
    let mut stream = Stream::default();
    stream.add_page(20, u32::MAX, 0, 0x8000 | 20);
    let image = Image::random(20, 30, &mut rng);
    let data = generic_region(&image, (0, 0), CombineOp::Or, Some(0), false, &mut rng);
    stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
    // The region sticks out of the page.
    end_of_stripe(&mut stream, 24);
    let page = Image::from_fn(20, 25, |x, y| image.get(x, y) == 1);
    check("stripes-cut", &stream, None, &page);
}

#[test]
fn stripes_do_not_change_a_known_height() {
    let mut rng = XorShift::new(6);
    let (mut stream, image) = simple_page(&mut rng);
    end_of_stripe(&mut stream, 9);
    end_of_stripe(&mut stream, 500);
    check("stripes-known-height", &stream, None, &image);
}

#[test]
fn generic_regions_of_unknown_length() {
    let mut rng = XorShift::new(7);
    for template in [Some(0), Some(3), None] {
        let image = Image::random(33, 21, &mut rng);
        // The height announced is larger than the real one, given at the end.
        let mut data = generic_region(&image, (2, 3), CombineOp::Or, template, false, &mut rng);
        data[4..8].copy_from_slice(&100u32.to_be_bytes());
        if template.is_none() {
            data.extend([0, 0]);
        }
        data.extend(21u32.to_be_bytes());
        let mut stream = Stream::default();
        stream.add_page(40, 30, 0, 0);
        stream.add_header(kind::IMMEDIATE_GENERIC, &[], u32::MAX);
        stream.bytes.extend(data);
        // Something after it, to check that the end is found.
        let mark = Image::from_fn(3, 3, |_, _| true);
        let data = generic_region(&mark, (0, 0), CombineOp::Or, Some(1), false, &mut rng);
        stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
        let mut page = blank(40, 30);
        page.draw(&image, 2, 3, CombineOp::Or);
        page.draw(&mark, 0, 0, CombineOp::Or);
        check(
            &format!("unknown-length-{template:?}"),
            &stream,
            None,
            &page,
        );
    }
}

#[test]
fn segments_after_the_end_of_the_page_are_ignored() {
    let mut rng = XorShift::new(8);
    let (stream, image) = simple_page(&mut rng);
    let black = Image::from_fn(40, 30, |_, _| true);
    let data = generic_region(&black, (0, 0), CombineOp::Or, Some(0), false, &mut rng);
    let mut ended = stream.clone();
    ended.add(kind::END_OF_PAGE, &[], &[]);
    ended.add(kind::IMMEDIATE_GENERIC, &[], &data);
    check("after-end-of-page", &ended, None, &image);
    let mut ended = stream.clone();
    ended.add(kind::END_OF_FILE, &[], &[]);
    ended.add(kind::IMMEDIATE_GENERIC, &[], &data);
    check("after-end-of-file", &ended, None, &image);
    // The information of another page ends this one as well.
    let mut ended = stream.clone();
    ended.page = 2;
    let info = [&[0, 0, 0, 40, 0, 0, 0, 30][..], &[0; 11]].concat();
    ended.add(kind::PAGE_INFORMATION, &[], &info);
    ended.add(kind::IMMEDIATE_GENERIC, &[], &data);
    check("another-page", &ended, None, &image);
    // Unknown and informative segments, on the other hand, are skipped.
    let mut commented = stream;
    commented.add(62, &[], &[0x20, 0, 0, 0, 1, 2, 3]);
    commented.add(52, &[], &[0; 7]);
    commented.add(33, &[], &[1; 9]);
    let mut page = image;
    let mark = Image::from_fn(3, 3, |_, _| true);
    let data = generic_region(&mark, (0, 0), CombineOp::Xor, Some(0), false, &mut rng);
    commented.add(kind::IMMEDIATE_GENERIC, &[], &data);
    page.draw(&mark, 0, 0, CombineOp::Xor);
    check("extensions", &commented, None, &page);
}

#[test]
fn globals_cannot_draw() {
    let mut rng = XorShift::new(9);
    let (globals, _) = simple_page(&mut rng);
    let mut stream = Stream {
        next: 10,
        ..Stream::default()
    };
    stream.add_page(7, 5, 0, 0);
    check("globals-with-page", &stream, Some(&globals), &blank(7, 5));
}

#[test]
fn files_with_a_header() {
    let mut rng = XorShift::new(10);
    let (mut stream, image) = simple_page(&mut rng);
    stream.add(kind::END_OF_PAGE, &[], &[]);
    stream.add(kind::END_OF_FILE, &[], &[]);
    let id = [0x97, 0x4A, 0x42, 0x32, 0x0D, 0x0A, 0x1A, 0x0A];
    let sequential = Stream {
        bytes: [&id[..], &[1, 0, 0, 0, 1], &stream.bytes].concat(),
        ..Stream::default()
    };
    check("file-sequential", &sequential, None, &image);

    // The same segments with the headers first, and an unknown number of pages.
    let mut headers = Vec::new();
    let mut data = Vec::new();
    let mut rest = &stream.bytes[..];
    while !rest.is_empty() {
        let (header, tail) = rest.split_at(11);
        let len = u32::from_be_bytes(header[7..].try_into().unwrap());
        let (body, tail) = tail.split_at(len as usize);
        headers.extend(header);
        data.extend(body);
        rest = tail;
    }
    let random_access = Stream {
        bytes: [&id[..], &[2], &headers, &data].concat(),
        ..Stream::default()
    };
    check("file-random-access", &random_access, None, &image);
}

#[test]
fn missing_page_information() {
    let limits = Limits::default();
    assert_eq!(decode(&[], None, &limits).unwrap_err(), Error::NoPage);
    assert_eq!(
        decode(&[1, 2, 3], None, &limits).unwrap_err(),
        Error::UnexpectedEof
    );
    // The first region gives the page its size.
    let mut rng = XorShift::new(11);
    let mut stream = Stream::default();
    let mut page = blank(25, 14);
    for (width, height, x, y) in [(20, 10, 5, 0), (12, 4, 1, 10)] {
        let image = Image::random(width, height, &mut rng);
        let data = generic_region(&image, (x, y), CombineOp::Or, Some(0), true, &mut rng);
        stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
        page.draw(&image, x.into(), y.into(), CombineOp::Or);
    }
    check("no-page-information", &stream, None, &page);
}

/// The page of a damaged stream.
fn decode_damaged(bytes: &[u8]) -> Vec<u8> {
    decode(bytes, None, &Limits::default()).unwrap().data
}

#[test]
fn truncated_regions_keep_the_rows_decoded() {
    let mut rng = XorShift::new(12);
    for template in [Some(0), Some(1), Some(2), Some(3), None] {
        let image = Image::from_fn(64, 200, |_, _| rng.below(3) == 0);
        let mut stream = Stream::default();
        stream.add_page(64, 200, 0, 0);
        let data = generic_region(&image, (0, 0), CombineOp::Or, template, false, &mut rng);
        let start = stream.bytes.len();
        stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
        let expected = image.to_bytes();
        let total = stream.bytes.len();
        for kept in [start, start + 40, (start + total) / 2, total - 200] {
            let page = decode_damaged(&stream.bytes[..kept]);
            // Rows are right up to the cut, where one or two can be made up, and white from there on.
            let good = page
                .chunks(8)
                .zip(expected.chunks(8))
                .take_while(|(a, b)| a == b)
                .count();
            let after = page.chunks(8).skip(good + 2);
            assert!(after.flatten().all(|&byte| byte == 0));
            let fraction = kept.saturating_sub(start + 40) as f64 / (total - start) as f64;
            assert!(good as f64 >= fraction * 200.0 - 8.0, "{good} rows");
        }
    }
}

#[test]
fn segments_after_a_damaged_one_are_used() {
    let mut rng = XorShift::new(13);
    let (mut stream, mut page) = simple_page(&mut rng);
    // A text region whose dictionary does not exist, a dictionary that makes no sense, a region with
    // an invalid operator, and one that is too large.
    let region = blank(10, 10);
    let mut data = region_info(&region, 0, 0, CombineOp::Or);
    data.extend([0; 40]);
    stream.add(kind::IMMEDIATE_TEXT, &[200], &data);
    let dictionary = stream.add(kind::SYMBOL_DICTIONARY, &[], &[0xFF; 12]);
    stream.add(kind::IMMEDIATE_TEXT, &[dictionary], &data);
    data[16] = 7;
    stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
    data[16] = 0;
    data[0..8].fill(0xFF);
    stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
    let mark = Image::from_fn(3, 3, |_, _| true);
    let data = generic_region(&mark, (30, 20), CombineOp::Xor, Some(0), false, &mut rng);
    stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
    page.draw(&mark, 30, 20, CombineOp::Xor);
    check("damaged-segments", &stream, None, &page);
}

#[test]
fn limits_are_enforced() {
    let mut rng = XorShift::new(14);
    let (stream, image) = simple_page(&mut rng);
    let limits = |max_pixels, max_alloc_bytes| Limits {
        max_pixels,
        max_alloc_bytes,
        until: None,
    };
    let page = decode(&stream.bytes, None, &limits(1200, 200_000)).unwrap();
    assert!(page.data == image.to_bytes());
    for limits in [limits(1199, 200_000), limits(1200, 100), limits(0, 0)] {
        let result = decode(&stream.bytes, None, &limits);
        assert!(matches!(result, Err(Error::LimitExceeded(_))));
    }
    // Enough for the page, but not for the contexts of the region.
    let page = decode(&stream.bytes, None, &limits(1200, 10_000)).unwrap();
    assert!(page.data.iter().all(|&byte| byte == 0));
}

#[test]
fn a_page_is_given_up_when_its_time_is_over() {
    let mut rng = XorShift::new(31);
    let mut stream = Stream::default();
    // Enough rows for the clock to be looked at before the last.
    stream.add_page(1200, 1000, 0, 0);
    let image = Image::random(1200, 1000, &mut rng);
    let data = generic_region(&image, (0, 0), CombineOp::Or, Some(0), false, &mut rng);
    stream.add(kind::IMMEDIATE_GENERIC, &[], &data);
    let limits = |until| Limits {
        max_pixels: 1 << 22,
        max_alloc_bytes: 1 << 26,
        until,
    };
    let late = decode(&stream.bytes, None, &limits(Some(Instant::now())));
    assert_eq!(late.err(), Some(Error::LimitExceeded("time")));
    let soon = Instant::now() + Duration::from_secs(3600);
    let page = decode(&stream.bytes, None, &limits(Some(soon))).unwrap();
    assert!(page.data == image.to_bytes());
}
