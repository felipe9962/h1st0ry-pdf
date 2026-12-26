//! Executes the segments of a stream and composes the page (T.88 clause 8).

use std::collections::HashMap;
use std::rc::Rc;

use crate::arith::MqDecoder;
use crate::bitmap::Plane;
use crate::bits::{BitReader, ByteReader};
use crate::budget::{Budget, Charge, Held};
use crate::generic::{self, GenericContexts, GenericParams};
use crate::halftone::{HalftoneSegment, PatternDict};
use crate::huffman::HuffmanTable;
use crate::mmr;
use crate::refinement::{self, Reference, RefinementContexts, RefinementParams};
use crate::segment::{GenericFlags, Header, RegionInfo, Segment, Segments, kind};
use crate::symbol_dict::{self, SymbolDict};
use crate::text_region::TextSegment;
use crate::{Bitmap, Error, Limits};

/// Decodes one page.
///
/// `data` is the contents of a PDF image stream with `/JBIG2Decode`: segments in the embedded
/// organisation, without a file header. `globals` is the contents of its `/JBIG2Globals` stream, if any.
///
/// In the result a 1 bit is black, which is the opposite of what PDF expects from an image filter.
///
/// Damaged data gives the page with everything that could be decoded, as long as there is a page: a
/// region cut short is composed up to that point and the segments after it are still used.
///
/// # Errors
///
/// Fails if there is no page to give back, for the first reason found: the page information is missing
/// or damaged, or the page is larger than `limits` allow. Fails too if the time in `limits` is over
/// before the page is: a page that is not all there is not given back.
pub fn decode(data: &[u8], globals: Option<&[u8]>, limits: &Limits) -> Result<Bitmap, Error> {
    let mut decoder = Decoder {
        budget: Budget::new(limits),
        stored: HashMap::new(),
        page: None,
        error: None,
    };
    if let Some(globals) = globals {
        decoder.run(globals, true);
    }
    decoder.run(data, false);
    if decoder.budget.late() {
        return Err(Error::LimitExceeded("time"));
    }
    match decoder.page {
        Some(page) => Ok(page.finish()),
        None => Err(decoder.error.unwrap_or(Error::NoPage)),
    }
}

/// What a segment leaves for the segments that refer to it.
enum Stored {
    Symbols(SymbolDict),
    Patterns(PatternDict),
    Table(Rc<HuffmanTable>),
    /// The bitmap of an intermediate region.
    Region(Plane),
    /// The segment could not be decoded.
    Damaged,
}

struct Decoder {
    budget: Budget,
    stored: HashMap<u32, (Stored, Charge)>,
    page: Option<Page>,
    /// The first error found.
    error: Option<Error>,
}

struct Page {
    /// Page association of the segment that created the page.
    number: u32,
    plane: Plane,
    background: bool,
    /// The height is not known yet: the page grows with its regions and stripes.
    open_ended: bool,
    /// Where the last stripe ends, as long as nothing has been drawn after it.
    stripe_end: Option<u32>,
}

impl Page {
    /// An empty page. Without a height it is open-ended.
    fn new(
        number: u32,
        width: u32,
        height: Option<u32>,
        background: bool,
        budget: &Budget,
    ) -> Result<Self, Error> {
        // Not even one row would fit in an open-ended page that is too wide.
        budget.check_pixels(width, 1)?;
        Ok(Self {
            number,
            plane: Plane::new(width, height.unwrap_or(0), background, budget)?,
            background,
            open_ended: height.is_none(),
            stripe_end: None,
        })
    }

    fn draw(&mut self, region: &Plane, info: &RegionInfo) -> Result<(), Error> {
        let bottom = i64::from(info.y) + i64::from(region.height());
        let mut result = Ok(());
        if self.open_ended && bottom > 0 {
            self.stripe_end = None;
            let bottom = u32::try_from(bottom).unwrap_or(u32::MAX);
            result = self.plane.grow(bottom, self.background);
        }
        // What has been decoded is worth showing, even if nothing else can be decoded after it.
        let drawn = self
            .plane
            .draw_anyway(region, info.x.into(), info.y.into(), info.op);
        result.and(drawn)
    }

    fn finish(mut self) -> Bitmap {
        if let Some(end) = self.stripe_end {
            self.plane.truncate(end);
        }
        self.plane.into_bitmap()
    }
}

impl Decoder {
    /// Executes the segments of a stream. Those that draw are ignored in `globals`.
    fn run(&mut self, stream: &[u8], globals: bool) {
        let segments = match Segments::new(stream) {
            Ok(segments) => segments,
            Err(error) => return self.report(error),
        };
        for segment in segments {
            let result = match segment {
                Ok(segment) => {
                    if self.ends_page(&segment.header) {
                        return;
                    }
                    self.execute(&segment, globals)
                }
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                self.report(error);
            }
        }
    }

    fn report(&mut self, error: Error) {
        self.error.get_or_insert(error);
    }

    /// Whether the page is complete. The page association of regions is not checked: PDF streams hold
    /// a single page, so if it does not match it is wrong.
    fn ends_page(&self, header: &Header<'_>) -> bool {
        match (&self.page, header.kind) {
            (Some(_), kind::END_OF_PAGE) => true,
            (Some(page), kind::PAGE_INFORMATION) => page.number != header.page,
            _ => false,
        }
    }

    fn execute(&mut self, segment: &Segment<'_>, globals: bool) -> Result<(), Error> {
        let number = segment.header.number;
        match segment.header.kind {
            kind::SYMBOL_DICTIONARY => {
                let result = self.symbol_dictionary(segment).map(Stored::Symbols);
                self.store(number, result)
            }
            kind::PATTERN_DICTIONARY => {
                let result = PatternDict::decode(segment.data, segment.truncated, &self.budget)
                    .map(Stored::Patterns);
                self.store(number, result)
            }
            kind::TABLES => {
                let result = HuffmanTable::parse(segment.data, &self.budget)
                    .map(|table| Stored::Table(Rc::new(table)));
                self.store(number, result)
            }
            kind::INTERMEDIATE_TEXT
            | kind::INTERMEDIATE_HALFTONE
            | kind::INTERMEDIATE_GENERIC
            | kind::INTERMEDIATE_REFINEMENT => {
                let (region, result) = match self.region(segment) {
                    Ok((region, _, result)) => (Ok(Stored::Region(region)), result),
                    Err(error) => (Err(error), Ok(())),
                };
                self.store(number, region).and(result)
            }
            kind::IMMEDIATE_TEXT
            | kind::IMMEDIATE_LOSSLESS_TEXT
            | kind::IMMEDIATE_HALFTONE
            | kind::IMMEDIATE_LOSSLESS_HALFTONE
            | kind::IMMEDIATE_GENERIC
            | kind::IMMEDIATE_LOSSLESS_GENERIC
            | kind::IMMEDIATE_REFINEMENT
            | kind::IMMEDIATE_LOSSLESS_REFINEMENT
                if !globals =>
            {
                let (region, info, result) = self.region(segment)?;
                let drawn = self
                    .page_for(&segment.header, &info)
                    .and_then(|page| page.draw(&region, &info));
                result.and(drawn)
            }
            kind::PAGE_INFORMATION if !globals => self.page_information(segment),
            kind::END_OF_STRIPE if !globals => self.end_of_stripe(segment),
            // Profiles, extensions and types yet to be defined.
            _ => Ok(()),
        }
    }

    /// Keeps the result of a segment, or the fact that there is none.
    fn store(&mut self, number: u32, result: Result<Stored, Error>) -> Result<(), Error> {
        let (stored, result) = match result {
            Ok(stored) => (stored, Ok(())),
            Err(error) => (Stored::Damaged, Err(error)),
        };
        // A hash table can have as many free slots as used ones.
        let charge = self
            .budget
            .hold(2 * size_of::<(u32, (Stored, Charge))>() as u64)?;
        self.stored.insert(number, (stored, charge));
        result
    }

    fn page_information(&mut self, segment: &Segment<'_>) -> Result<(), Error> {
        if self.page.is_some() {
            return Err(Error::InvalidSegment("repeated page information"));
        }
        let mut fields = ByteReader::new(segment.data);
        let width = fields.u32()?;
        let height = fields.u32()?;
        // Resolution.
        fields.take(8)?;
        let background = fields.u8()? & 4 != 0;
        // The field that follows, on stripes, only announces what end-of-stripe segments say.
        let height = Some(height).filter(|&height| height != u32::MAX);
        let number = segment.header.page;
        self.page = Some(Page::new(number, width, height, background, &self.budget)?);
        Ok(())
    }

    /// The page, which is made up from the first region if there is no page information.
    fn page_for(&mut self, header: &Header<'_>, info: &RegionInfo) -> Result<&mut Page, Error> {
        if self.page.is_none() {
            let width = i64::from(info.x) + i64::from(info.width);
            let width = u32::try_from(width)
                .map_err(|_| Error::InvalidSegment("region outside of the page"))?;
            self.page = Some(Page::new(header.page, width, None, false, &self.budget)?);
        }
        self.page.as_mut().ok_or(Error::NoPage)
    }

    fn end_of_stripe(&mut self, segment: &Segment<'_>) -> Result<(), Error> {
        let last_row = ByteReader::new(segment.data).u32()?;
        if let Some(page) = &mut self.page
            && page.open_ended
        {
            let end = last_row.saturating_add(1);
            page.plane.grow(end, page.background)?;
            page.stripe_end = Some(end);
        }
        Ok(())
    }

    /// Decodes a region. If the data is damaged gives what could be decoded and the error.
    fn region(
        &self,
        segment: &Segment<'_>,
    ) -> Result<(Plane, RegionInfo, Result<(), Error>), Error> {
        let mut fields = ByteReader::new(segment.data);
        let mut info = RegionInfo::parse(&mut fields)?;
        if let Some(rows) = segment.rows {
            info.height = info.height.min(rows);
        }
        let new_plane = |background| Plane::new(info.width, info.height, background, &self.budget);
        let (region, result) = match segment.header.kind {
            kind::INTERMEDIATE_TEXT | kind::IMMEDIATE_TEXT | kind::IMMEDIATE_LOSSLESS_TEXT => {
                let text = TextSegment::parse(fields, segment.truncated)?;
                let (symbols, tables) = self.referred_symbols(&segment.header)?;
                let mut region = new_plane(text.background())?;
                let result = text.decode(&symbols, &tables, &mut region);
                (region, result)
            }
            kind::INTERMEDIATE_HALFTONE
            | kind::IMMEDIATE_HALFTONE
            | kind::IMMEDIATE_LOSSLESS_HALFTONE => {
                let halftone = HalftoneSegment::parse(fields, segment.truncated)?;
                let patterns = self
                    .referred(&segment.header)
                    .find_map(|stored| match stored {
                        Some(Stored::Patterns(patterns)) => Some(patterns),
                        _ => None,
                    })
                    .ok_or(Error::InvalidSegment("halftone region without patterns"))?;
                let mut region = new_plane(halftone.background())?;
                let result = halftone.decode(patterns, &mut region);
                (region, result)
            }
            kind::INTERMEDIATE_REFINEMENT
            | kind::IMMEDIATE_REFINEMENT
            | kind::IMMEDIATE_LOSSLESS_REFINEMENT => {
                let mut region = new_plane(false)?;
                let result = self.refinement_region(segment, &info, fields, &mut region)?;
                (region, result)
            }
            _ => {
                let mut region = new_plane(false)?;
                let result = self.generic_region(segment, fields, &mut region)?;
                (region, result)
            }
        };
        Ok((region, info, result))
    }

    /// The data part of 7.4.6 after the region information.
    fn generic_region(
        &self,
        segment: &Segment<'_>,
        mut fields: ByteReader<'_>,
        region: &mut Plane,
    ) -> Result<Result<(), Error>, Error> {
        let flags = GenericFlags(fields.u8()?);
        if flags.mmr() {
            return Ok(mmr::decode(&mut BitReader::new(fields.rest()), region));
        }
        if flags.extended() {
            return Err(Error::InvalidSegment(
                "extended generic region templates are not supported",
            ));
        }
        let mut at = [(0, 0); 4];
        for at in at.iter_mut().take(flags.adaptive_pixels()) {
            [*at] = fields.positions()?;
        }
        let params = GenericParams {
            template: flags.template(),
            typical: flags.typical(),
            at,
        };
        let mut mq = MqDecoder::new(fields.rest(), segment.truncated);
        let mut contexts = GenericContexts::new(params.template, &self.budget)?;
        Ok(generic::decode(
            &mut mq,
            &params,
            None,
            &mut contexts,
            region,
        ))
    }

    /// The data part of 7.4.7 after the region information.
    fn refinement_region(
        &self,
        segment: &Segment<'_>,
        info: &RegionInfo,
        mut fields: ByteReader<'_>,
        region: &mut Plane,
    ) -> Result<Result<(), Error>, Error> {
        let flags = fields.u8()?;
        let template = flags & 1;
        let params = RefinementParams {
            template,
            typical: flags & 2 != 0,
            at: match template {
                0 => fields.positions()?,
                _ => [(-1, -1); 2],
            },
        };
        // Without a region to refine it is the page itself that is refined.
        let from_page;
        let mut bitmap = None;
        for stored in self.referred(&segment.header) {
            match stored {
                Some(Stored::Region(plane)) => bitmap = Some(plane),
                Some(Stored::Damaged) | None => {
                    return Err(Error::InvalidSegment("the region to refine is missing"));
                }
                _ => {}
            }
        }
        let bitmap = match (bitmap, &self.page) {
            (Some(plane), _) => plane,
            (None, Some(page)) => {
                let (x, y) = (info.x.into(), info.y.into());
                from_page = page.plane.crop(x, y, info.width, info.height)?;
                &from_page
            }
            (None, None) => return Err(Error::InvalidSegment("there is nothing to refine")),
        };
        let reference = Reference {
            bitmap,
            dx: 0,
            dy: 0,
        };
        let mut mq = MqDecoder::new(fields.rest(), segment.truncated);
        let mut contexts = RefinementContexts::new(template, &self.budget)?;
        Ok(refinement::decode(
            &mut mq,
            &params,
            reference,
            &mut contexts,
            region,
        ))
    }

    fn symbol_dictionary(&self, segment: &Segment<'_>) -> Result<SymbolDict, Error> {
        let (symbols, tables) = self.referred_symbols(&segment.header)?;
        let mut last_dictionary = None;
        for stored in self.referred(&segment.header) {
            if let Some(Stored::Symbols(dictionary)) = stored {
                last_dictionary = Some(dictionary);
            }
        }
        symbol_dict::decode(
            segment.data,
            segment.truncated,
            symbols,
            &tables,
            last_dictionary.and_then(|dictionary| dictionary.retained.as_ref()),
            &self.budget,
        )
    }

    /// What the segments that `header` refers to left, or `None` for those that never appeared.
    fn referred(&self, header: &Header<'_>) -> impl Iterator<Item = Option<&Stored>> {
        header
            .references()
            .map(|number| self.stored.get(&number).map(|(stored, _)| stored))
    }

    /// All the symbols and Huffman tables that a segment refers to. If some are missing the rest are
    /// useless, since symbols go by position.
    #[allow(clippy::type_complexity)]
    fn referred_symbols(
        &self,
        header: &Header<'_>,
    ) -> Result<(Held<Rc<Plane>>, Held<Rc<HuffmanTable>>), Error> {
        let mut symbols = Held::new(&self.budget);
        let mut tables = Held::new(&self.budget);
        for stored in self.referred(header) {
            match stored {
                Some(Stored::Symbols(dictionary)) => {
                    self.budget.spend(4 * dictionary.symbols.len() as u64)?;
                    for symbol in dictionary.symbols.iter() {
                        symbols.push(Rc::clone(symbol))?;
                    }
                }
                Some(Stored::Table(table)) => tables.push(Rc::clone(table))?,
                Some(Stored::Damaged) | None => {
                    return Err(Error::InvalidSegment(
                        "a segment that this one refers to is missing",
                    ));
                }
                Some(Stored::Patterns(_) | Stored::Region(_)) => {}
            }
        }
        Ok((symbols, tables))
    }
}
