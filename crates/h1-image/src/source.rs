//! From a stream to its samples: filters, predictors, image codecs, and the cache of the result.

use crate::convert::Converter;
use crate::unfilter::{is_png, unpredict};
use h1_color::ColorSpace;
use h1_core::doc::Document;
use h1_core::filters::{self, PredictorParams};
use h1_core::inflate;
use h1_core::object::{Dict, Name, Object, Stream};
use std::borrow::Cow;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Flate data that decodes to more than this is worked through in pieces, and never kept.
pub const STREAMED: usize = 64 << 20;
/// The same for masks: opacity goes with the colour of each sample, for which the mask of an image that
/// is worked through in pieces has to be at hand.
const STREAMED_MASK: usize = 512 << 20;
/// The most that is decoded into memory at once.
const MAX_BYTES: usize = 1 << 30;
/// The most that is kept from one `render` to the next: samples that are easy to get back, and those
/// that came out of an image codec.
const KEEP_PLAIN: usize = STREAMED;
const KEEP_CODED: usize = 256 << 20;
/// The most pixels of samples that are decoded before their turn (see [`Layer::wanting`]): they wait
/// in memory, with those of the other images of the page, for the image to be drawn.
const AHEAD_PIXELS: u64 = 1 << 24;
/// Longest row accepted, in components: each thread holds a few unpacked.
const MAX_ROW: u64 = 1 << 24;
const MAX_PIXELS: u64 = 1 << 28;
const MAX_FAX_COLUMNS: u32 = 1 << 22;

/// The most pixels to make out of `len` bytes for an image codec. The codecs cannot be interrupted, and
/// a few bytes of header are enough to ask for hundreds of millions of pixels that hold nothing. A JPEG
/// has 512 pixels per byte at most, one bit for each block; JPEG 2000 has no such bound, but its images
/// can be shrunk to this many.
fn believable(len: usize) -> u64 {
    (1 << 24) + ((len as u64) << 10).min(MAX_PIXELS - (1 << 24))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// Packed samples after the generic filters.
    Raw,
    Dct,
    Fax,
    Jbig2,
    Jpx,
}

/// What the samples stand for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Colour,
    /// One bit: 0 paints, or 1 when inverted.
    Stencil {
        inverted: bool,
    },
    /// Greys that are opacities.
    Opacity,
}

/// Samples in memory, or how to get at them.
pub enum Body<'d> {
    Bytes(Cow<'d, [u8]>),
    /// Flate data, still compressed, that decodes to the rows, with a predictor whose rows are theirs.
    Flate {
        data: Cow<'d, [u8]>,
        predictor: PredictorParams,
    },
}

pub struct Samples<'d> {
    pub body: Body<'d>,
    /// Samples there are, across and down.
    pub width: u32,
    pub height: u32,
    /// The size of the image in units of these samples. Less than `width` when a codec shrank it and
    /// its last sample stands for less than the others.
    pub extent: [f64; 2],
    /// Sample `i` begins at `i - shift`: wavelets keep the even samples, which are not in the middle of
    /// the ones that they stand for.
    pub shift: f64,
    pub stride: usize,
    pub conv: Converter,
    pub role: Role,
    /// Opacity from the codestream, a byte per sample, and whether colours are multiplied by it.
    pub alpha: Option<(Vec<u8>, bool)>,
    /// How far a codec shrank it: by `2^level`.
    level: u8,
}

impl<'d> Samples<'d> {
    /// Colours, a sample for each unit of the image.
    pub fn plain(body: Body<'d>, width: u32, height: u32, conv: Converter) -> Samples<'d> {
        Samples {
            body,
            width,
            height,
            extent: [width as f64, height as f64],
            shift: 0.0,
            stride: conv.packing.stride(width),
            conv,
            role: Role::Colour,
            alpha: None,
            level: 0,
        }
    }

    /// Whether the samples of both are in the same places.
    pub fn same_grid(&self, other: &Samples<'_>) -> bool {
        let of = |s: &Samples<'_>| (s.width, s.height, s.extent, s.shift);
        of(self) == of(other)
    }

    /// Bytes they take.
    fn bytes(&self) -> usize {
        let body = match &self.body {
            Body::Bytes(b) => b.len(),
            Body::Flate { data, .. } => data.len(),
        };
        body + self.alpha.as_ref().map_or(0, |a| a.0.len())
    }

    /// To be shared with later calls, with nothing borrowed, if it takes up to `most` bytes.
    fn keep(self, most: usize) -> Access<'d> {
        let Samples { body, width, height, extent, shift, stride, conv, role, alpha, level } = self;
        match body {
            Body::Bytes(b) if b.len() <= most => {
                let body = Body::Bytes(Cow::Owned(b.into_owned()));
                let s = Samples { body, width, height, extent, shift, stride, conv, role, alpha, level };
                Access::Kept(Arc::new(s))
            }
            _ => {
                Access::Once(Box::new(Samples { body, width, height, extent, shift, stride, conv, role, alpha, level }))
            }
        }
    }

    /// Rows of which there is something.
    pub fn rows(&self) -> u32 {
        match &self.body {
            Body::Bytes(b) => (b.len().div_ceil(self.stride) as u64).min(self.height as u64) as u32,
            Body::Flate { .. } => self.height,
        }
    }

    /// What missing samples at the end of a row are filled with: black, transparent or not painted.
    pub fn filler(&self) -> u8 {
        if self.role == (Role::Stencil { inverted: false }) { 0xff } else { 0 }
    }

    /// A row of samples in memory. Row `rows() - 1` may need `tmp` to be completed.
    pub fn row<'a>(&'a self, y: u32, tmp: &'a mut Vec<u8>) -> &'a [u8] {
        let Body::Bytes(b) = &self.body else { return &[] };
        let at = y as usize * self.stride;
        if at + self.stride <= b.len() {
            return &b[at..at + self.stride];
        }
        tmp.clear();
        tmp.extend_from_slice(b.get(at..).unwrap_or(&[]));
        tmp.resize(self.stride, self.filler());
        tmp
    }
}

pub enum Access<'d> {
    Kept(Arc<Samples<'static>>),
    Once(Box<Samples<'d>>),
}

impl<'d> Access<'d> {
    pub fn samples(&self) -> &Samples<'_> {
        match self {
            Access::Kept(s) => s,
            Access::Once(s) => s,
        }
    }
}

enum Cache {
    Empty,
    Busy,
    Failed,
    Full(Arc<Samples<'static>>),
}

type Stage = (Name, Option<Arc<Dict>>);

/// The samples of one stream, and what they mean.
pub struct Layer {
    stream: Arc<Stream>,
    /// Size according to the dictionary, or to the codestream without one.
    pub width: u32,
    pub height: u32,
    pub codec: Codec,
    /// Generic filters before the image codec.
    stages: Vec<Stage>,
    codec_params: Option<Arc<Dict>>,
    bpc: u32,
    cs: Option<Arc<ColorSpace>>,
    decode: Option<Vec<f64>>,
    key: Option<Vec<(u32, u32)>>,
    pub role: Role,
    /// Whether it is the mask of another one.
    as_mask: bool,
    /// /SMaskInData.
    pub in_data: i64,
    cache: Mutex<Cache>,
    done: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Pixels below which a JPEG is not worth asking for smaller.
const DCT_FLOOR: u64 = 1 << 16;

/// The room to give a Flate stage before it starts. `size` is what comes out of it when that is
/// known, which is only for the last stage of samples that come without a codec, and it counts the
/// byte that a predictor puts before each row: room that falls short by those is room to ask for
/// again, and to copy. Deflate expands by 1032 at most, so less data than that says there will be
/// less. With no size, what comes out is for a codec or for another filter: data that were packed
/// already, which deflate hardly shrinks, so a little more than what goes in is asked for, and the
/// stage asks for more if it runs out. Room asked for by the most that could come is a thousand
/// times what is used, and not every system hands over room that large without going over all of
/// it first.
pub(crate) fn flate_room(coded: usize, size: Option<usize>) -> usize {
    match size {
        Some(size) => size.min(coded.saturating_mul(1032).saturating_add(64)),
        None => coded.saturating_add(coded / 4).saturating_add(4096),
    }
}

pub fn expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// Puts the cache back to empty if decoding panics, so that nobody waits forever.
struct Unlock<'a>(&'a Layer);
impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        let mut st = lock(&self.0.cache);
        if matches!(*st, Cache::Busy) {
            *st = Cache::Empty;
        }
        drop(st);
        self.0.done.notify_all();
    }
}

impl Layer {
    /// Reads the dictionary. `None` when there is no telling what the samples are.
    pub fn load(doc: &Document, stream: &Arc<Stream>, res: Option<&Dict>, role: Option<Role>) -> Option<Layer> {
        let d = &stream.dict;
        let mut stages = doc.filter_chain(d);
        let codec_of = |s: &Stage| match s.0.as_bytes() {
            b"DCTDecode" | b"DCT" => Some(Codec::Dct),
            b"CCITTFaxDecode" | b"CCF" => Some(Codec::Fax),
            b"JBIG2Decode" => Some(Codec::Jbig2),
            b"JPXDecode" => Some(Codec::Jpx),
            _ => None,
        };
        let mut codec = Codec::Raw;
        let mut codec_params = None;
        if let Some(at) = stages.iter().position(|s| codec_of(s).is_some()) {
            codec = codec_of(&stages[at]).unwrap_or(Codec::Raw);
            codec_params = stages[at].1.clone();
            stages.truncate(at);
        }
        stages.retain(|s| {
            matches!(
                s.0.as_bytes(),
                b"FlateDecode"
                    | b"Fl"
                    | b"LZWDecode"
                    | b"LZW"
                    | b"ASCII85Decode"
                    | b"A85"
                    | b"ASCIIHexDecode"
                    | b"AHx"
                    | b"RunLengthDecode"
                    | b"RL"
                    | b"BrotliDecode"
                    | b"Br"
            )
        });
        let decode = doc.key_nums(d, b"Decode");
        let inverted = decode.as_ref().is_some_and(|d| d.len() >= 2 && d[0] > d[1]);
        let mask = doc.resolve_key(d, b"ImageMask").as_bool() == Some(true);
        let bits = doc.key_int(d, b"BitsPerComponent");
        let as_mask = role.is_some();
        let role = match role {
            Some(Role::Stencil { .. }) if mask => Role::Stencil { inverted },
            // An explicit mask that is not an image mask is an ordinary image, and viewers read
            // it as they would a soft mask: white shows the image, black hides it. That is the
            // opposite of what the same bits would mean in a stencil.
            Some(Role::Stencil { .. }) if bits == Some(1) || matches!(codec, Codec::Fax | Codec::Jbig2) => Role::Opacity,
            Some(Role::Stencil { .. }) => return None,
            Some(r) => r,
            None if mask => Role::Stencil { inverted },
            None => Role::Colour,
        };

        let mut layer = Layer {
            stream: stream.clone(),
            width: 0,
            height: 0,
            codec,
            stages,
            codec_params,
            bpc: 8,
            cs: None,
            decode,
            key: None,
            role,
            as_mask,
            in_data: 0,
            cache: Mutex::new(Cache::Empty),
            done: Condvar::new(),
        };
        let size = |k: &[u8]| doc.key_num(d, k).filter(|v| *v >= 1.0 && *v <= i32::MAX as f64).map(|v| v as u32);
        match (size(b"Width"), size(b"Height")) {
            (Some(w), Some(h)) => (layer.width, layer.height) = (w, h),
            // The codestream knows. A size that is there but makes no sense is another matter.
            (w, h) if matches!(codec, Codec::Dct | Codec::Jpx) => {
                let data = layer.coded(doc)?;
                let own = if codec == Codec::Dct {
                    h1_jpeg::info(&data).ok().map(|i| (i.width, i.height))
                } else {
                    h1_jpx::info(&data).ok().map(|i| (i.width, i.height))
                }?;
                if own.0 == 0 || own.1 == 0 {
                    return None;
                }
                (layer.width, layer.height) = (w.unwrap_or(own.0), h.unwrap_or(own.1));
            }
            _ => return None,
        }
        layer.bpc = match codec {
            _ if matches!(layer.role, Role::Stencil { .. }) => 1,
            Codec::Fax | Codec::Jbig2 => 1,
            Codec::Dct | Codec::Jpx => 8,
            Codec::Raw => match bits {
                Some(b @ (1 | 2 | 4 | 8 | 16)) => b as u32,
                Some(_) => return None,
                // Required, but 8 is by far the likeliest.
                None => 8,
            },
        };
        if layer.role != (Role::Stencil { inverted }) {
            let cs = d.get(b"ColorSpace").map(|o| doc.resolve(o)).filter(|o| !o.is_null());
            layer.cs = cs.and_then(|o| {
                // The name itself, if it is one, so that it is looked up in the resources.
                let own = d.get(b"ColorSpace").filter(|o| o.as_name().is_some()).unwrap_or(&o);
                ColorSpace::load(doc, own, res)
            });
            layer.cs = layer.cs.take().filter(|c| !c.is_pattern() && c.ncomp() > 0);
            if layer.cs.is_none() && codec == Codec::Raw {
                layer.cs = Some(layer.guess_space(doc)?);
            }
            if layer.role == Role::Colour {
                let key = d.get(b"Mask").map(|o| doc.resolve(o));
                if let Some(Object::Array(a)) = key {
                    let v: Vec<Option<i64>> = a.iter().map(|o| doc.resolve(o).as_num().map(|v| v as i64)).collect();
                    let pair = |p: &[Option<i64>; 2]| {
                        let c = |v: i64| v.clamp(0, u32::MAX as i64) as u32;
                        // A range below zero holds nothing.
                        p[1].filter(|v| *v >= 0).and(Some((c(p[0]?), c(p[1]?))))
                    };
                    layer.key =
                        v.as_chunks::<2>().0.iter().map(pair).collect::<Option<Vec<_>>>().filter(|k| !k.is_empty());
                }
                if codec == Codec::Jpx {
                    layer.in_data = doc.key_int(d, b"SMaskInData").filter(|v| matches!(v, 1 | 2)).unwrap_or(0);
                }
            }
        }
        // Those of the other codecs are as long as the codestream says.
        let nc = layer.cs.as_ref().filter(|_| codec == Codec::Raw).map_or(1, |c| c.ncomp());
        let own_rows = matches!(codec, Codec::Dct | Codec::Jpx);
        (own_rows || layer.width as u64 * nc as u64 <= MAX_ROW).then_some(layer)
    }

    pub fn has_key(&self) -> bool {
        self.key.is_some()
    }

    /// Device RGB of a colour in the space of the image.
    pub fn to_rgb(&self, c: &[f64]) -> Option<[f32; 3]> {
        let own = || ColorSpace::device(c.len());
        let cs = self.cs.clone().unwrap_or_else(own);
        let c: Vec<f32> = c.iter().map(|v| *v as f32).collect();
        (c.len() == cs.ncomp()).then(|| cs.to_rgb(&c))
    }

    /// For images whose colour space is missing or broken: from the predictor, or else from the length
    /// of the data when there are no filters.
    fn guess_space(&self, doc: &Document) -> Option<Arc<ColorSpace>> {
        if let Some((_, parms)) = self.stages.last() {
            let p = doc.predictor_params(parms);
            if p.predictor > 1 && p.columns == self.width && matches!(p.colors, 1 | 3 | 4) {
                return Some(ColorSpace::device(p.colors as usize));
            }
        } else {
            let len = doc.stream_file_slice(&self.stream).map_or(0, |s| s.len()) as u64;
            for nc in [4u64, 3] {
                if (self.width as u64 * nc * self.bpc as u64).div_ceil(8).checked_mul(self.height as u64) == Some(len) {
                    return Some(ColorSpace::device(nc as usize));
                }
            }
        }
        Some(ColorSpace::device(1))
    }

    fn raw<'d>(&self, doc: &'d Document) -> Cow<'d, [u8]> {
        match doc.stream_file_slice(&self.stream) {
            Some(s) => Cow::Borrowed(s),
            None => Cow::Owned(doc.stream_raw(&self.stream).0.into_owned()),
        }
    }

    /// The data that the image codec is to decode.
    fn coded<'d>(&self, doc: &'d Document) -> Option<Cow<'d, [u8]>> {
        self.run_stages(doc, self.stages.len(), MAX_BYTES, None)
    }

    /// The data after `n` of the generic filters, the last of which gives `max` bytes at most: the
    /// bytes of the samples when they come straight out of it, and that is the room it is given from
    /// the start. Before a codec, or another filter, nothing says how much there is to come.
    fn run_stages<'d>(
        &self,
        doc: &'d Document,
        n: usize,
        max: usize,
        deadline: Option<Instant>,
    ) -> Option<Cow<'d, [u8]>> {
        let mut data = self.raw(doc);
        for (i, (name, parms)) in self.stages[..n].iter().enumerate() {
            if expired(deadline) {
                return None;
            }
            let p = doc.predictor_params(parms);
            let mut most = if i + 1 == n { max } else { MAX_BYTES };
            if is_png(&p) {
                most = most.saturating_add(most / p.row_bytes().max(1) + 1);
            }
            let out = match name.as_bytes() {
                b"FlateDecode" | b"Fl" => {
                    // What the samples take is known only when they come straight out of the last stage.
                    let size = (i + 1 == n && max < MAX_BYTES).then_some(most);
                    unpredict(inflate::inflate(&data, true, flate_room(data.len(), size), most).0, &p)
                }
                b"LZWDecode" | b"LZW" => {
                    let early = parms.as_ref().and_then(|d| doc.key_int(d, b"EarlyChange")).unwrap_or(1) != 0;
                    unpredict(filters::lzw(&data, early, most), &p)
                }
                b"BrotliDecode" | b"Br" => unpredict(doc.brotli(&data, parms, most), &p),
                b"ASCII85Decode" | b"A85" => filters::ascii85(&data),
                b"ASCIIHexDecode" | b"AHx" => filters::ascii_hex(&data),
                _ => filters::run_length(&data, most),
            };
            data = Cow::Owned(out);
        }
        Some(data)
    }

    /// Bytes of the samples it keeps for the next time they are asked for.
    pub fn kept(&self) -> usize {
        match &*lock(&self.cache) {
            Cache::Full(s) => s.bytes(),
            _ => 0,
        }
    }

    /// What there is to decode before the samples can be shown `scale` times smaller, in pixels of
    /// them, when they are not there and are of those that are kept once they are: what
    /// [`Layer::samples`] would make now and keep. `None` when there is nothing to make, or what
    /// there is would not wait in memory, or cannot be made.
    pub fn wanting(&self, doc: &Document, scale: f64) -> Option<u64> {
        let level = self.level_for(doc, scale);
        let pixels = (self.width as u64 * self.height as u64) >> (2 * level);
        if pixels == 0 || pixels > AHEAD_PIXELS {
            return None;
        }
        match &*lock(&self.cache) {
            Cache::Empty => Some(pixels),
            Cache::Full(s) if s.level > level => Some(pixels),
            _ => None,
        }
    }

    /// The samples, to be shown `scale` times smaller. Those that fit are kept for the next time.
    pub fn samples<'d>(&self, doc: &'d Document, scale: f64, deadline: Option<Instant>) -> Option<Access<'d>> {
        let level = self.level_for(doc, scale);
        let mut st = lock(&self.cache);
        loop {
            match &*st {
                Cache::Full(s) if s.level <= level => return Some(Access::Kept(s.clone())),
                Cache::Failed => return None,
                Cache::Busy => {
                    if expired(deadline) {
                        return None;
                    }
                    let nap = Duration::from_millis(50);
                    st = self.done.wait_timeout(st, nap).map_or_else(|e| e.into_inner().0, |r| r.0);
                }
                _ => break,
            }
        }
        *st = Cache::Busy;
        drop(st);
        let guard = Unlock(self);
        let got = self.decode(doc, level, deadline);
        let keep = if self.codec == Codec::Raw { KEEP_PLAIN } else { KEEP_CODED };
        let got = got.map(|s| s.keep(keep));
        let mut st = lock(&self.cache);
        *st = match &got {
            Some(Access::Kept(s)) => Cache::Full(s.clone()),
            None if !expired(deadline) => Cache::Failed,
            _ => Cache::Empty,
        };
        drop(st);
        drop(guard);
        got
    }

    /// How much a codec may shrink the image, as a power of two. A JPEG is shrunk as far as leaves a
    /// sample for every output pixel: its codec makes the smaller picture out of the low frequencies of
    /// each block, which is the picture with the detail that would not show taken away, and a fraction
    /// of the work. A JPEG 2000 is shrunk only when it is large, and so that there are still a few
    /// samples per output pixel to take the exact average of. Beyond that, only when there is too
    /// little data for so many pixels to have any detail.
    fn level_for(&self, doc: &Document, scale: f64) -> u8 {
        if self.key.is_some() {
            return 0;
        }
        let pixels = self.width as u64 * self.height as u64;
        let (floor, spare, most) = match self.codec {
            Codec::Jpx => (1 << 20, 4.0, 5),
            Codec::Dct => (DCT_FLOOR, 1.0, 3),
            _ => return 0,
        };
        let mut level = 0;
        while level < most && pixels >> (2 * level) > floor && scale / (2u32 << level) as f64 >= spare {
            level += 1;
        }
        if pixels >> (2 * level) > believable(0) {
            let limit = believable(self.raw(doc).len());
            while level < most && pixels >> (2 * level) > limit {
                level += 1;
            }
        }
        level
    }

    pub fn decode<'d>(&self, doc: &'d Document, level: u8, deadline: Option<Instant>) -> Option<Samples<'d>> {
        match self.codec {
            Codec::Raw => self.decode_raw(doc, deadline),
            Codec::Dct => self.decode_dct(doc, level, deadline),
            Codec::Jpx => self.decode_jpx(doc, level, deadline),
            Codec::Fax => self.decode_fax(doc, deadline),
            Codec::Jbig2 => self.decode_jbig2(doc, deadline),
        }
    }

    fn converter(&self, cs: &Arc<ColorSpace>, bpc: u32, decode: bool) -> Converter {
        if matches!(self.role, Role::Stencil { .. }) {
            return Converter::bits();
        }
        let decode = self.decode.as_deref().filter(|_| decode);
        Converter::new(cs, bpc, decode, self.key.as_deref())
    }

    /// Packed samples whose grid is the one in the dictionary.
    fn packed<'d>(&self, body: Body<'d>, conv: Converter) -> Samples<'d> {
        Samples { role: self.role, ..Samples::plain(body, self.width, self.height, conv) }
    }

    fn decode_raw<'d>(&self, doc: &'d Document, deadline: Option<Instant>) -> Option<Samples<'d>> {
        let cs = self.cs.clone().unwrap_or_else(|| ColorSpace::device(1));
        let conv = self.converter(&cs, self.bpc, true);
        let stride = conv.packing.stride(self.width);
        let total = (stride as u64 * self.height as u64).min(usize::MAX as u64 / 2) as usize;
        let n = self.stages.len();
        let most = if self.as_mask { STREAMED_MASK } else { STREAMED };
        if total > most
            && let Some((name, parms)) = self.stages.last()
            && matches!(name.as_bytes(), b"FlateDecode" | b"Fl")
        {
            let p = doc.predictor_params(parms).checked().unwrap_or_default();
            let fits = p.is_identity() || p.row_bytes() == stride;
            let data = self.run_stages(doc, n - 1, MAX_BYTES, deadline)?;
            if fits && data.len() > STREAMED / 1032 {
                return Some(self.packed(Body::Flate { data, predictor: p }, conv));
            }
        }
        let mut data = self.run_stages(doc, n, total.min(MAX_BYTES), deadline)?;
        match &mut data {
            Cow::Borrowed(b) => *b = &b[..b.len().min(total)],
            Cow::Owned(v) => v.truncate(total),
        }
        Some(self.packed(Body::Bytes(data), conv))
    }

    /// The colour space for `nc` decoded components: the one in the dictionary if it fits, or else
    /// `own`. When it needs fewer components than there are, the first ones are taken from `data`.
    fn space_for(&self, nc: usize, own: Arc<ColorSpace>, data: &mut Vec<u8>) -> Option<Arc<ColorSpace>> {
        let cs = match &self.cs {
            Some(cs) if cs.ncomp() <= nc => cs.clone(),
            _ => own,
        };
        let keep = cs.ncomp();
        if keep > nc || nc == 0 {
            return None;
        }
        if keep < nc {
            let n = data.len() / nc;
            for i in 0..n {
                for k in 0..keep {
                    data[i * keep + k] = data[i * nc + k];
                }
            }
            data.truncate(n * keep);
        }
        Some(cs)
    }

    fn decode_dct<'d>(&self, doc: &'d Document, level: u8, deadline: Option<Instant>) -> Option<Samples<'d>> {
        let data = self.run_stages(doc, self.stages.len(), MAX_BYTES, deadline)?;
        let info = h1_jpeg::info(&data).ok();
        let transform = self.codec_params.as_ref().and_then(|d| doc.key_int(d, b"ColorTransform")).map(|v| v != 0);
        let limits = h1_jpeg::Limits { max_pixels: believable(data.len()), max_alloc_bytes: MAX_BYTES, until: deadline };
        let pool = h1_core::sys::pool();
        let out = h1_jpeg::decode_abreast(&data, transform, 1 << level, &limits, pool.width(), &|n, f| pool.run(n, f)).ok()?;
        let nc = out.components as usize;
        let mut bytes = out.data;
        let cs = self.space_for(nc, ColorSpace::device(if nc == 2 { 1 } else { nc }), &mut bytes)?;
        let whole = info.map_or([out.width as f64, out.height as f64], |i| {
            // The height may come after the first scan, and is not known to `info` then.
            let shrink = (1u32 << level) as f64;
            let fit = |full: u32, got: u32| {
                let e = full as f64 / shrink;
                if e.ceil() == got as f64 { e } else { got as f64 }
            };
            [fit(i.width, out.width), fit(i.height, out.height)]
        });
        let conv = self.converter(&cs, 8, true);
        self.coded_samples(bytes, out.width, out.height, whole, conv, None, level)
    }

    #[allow(clippy::too_many_arguments)]
    fn coded_samples<'d>(
        &self,
        mut bytes: Vec<u8>,
        width: u32,
        height: u32,
        extent: [f64; 2],
        conv: Converter,
        alpha: Option<(Vec<u8>, bool)>,
        level: u8,
    ) -> Option<Samples<'d>> {
        if width == 0 || height == 0 {
            return None;
        }
        if conv.packing.bpc == 1 && self.bpc == 1 && matches!(self.codec, Codec::Dct | Codec::Jpx) {
            // A stencil that comes out of a codec for greys.
            let w = width as usize;
            bytes = bytes
                .chunks(w)
                .flat_map(|r| r.chunks(8).map(|b| b.iter().enumerate().fold(0, |a, (i, &v)| a | (v >> 7) << (7 - i))))
                .collect();
        }
        let stride = conv.packing.stride(width);
        let role = self.role;
        let shift = if self.codec == Codec::Jpx { 0.5 - 0.5 / (1u32 << level) as f64 } else { 0.0 };
        let body = Body::Bytes(Cow::Owned(bytes));
        Some(Samples { body, width, height, extent, shift, stride, conv, role, alpha, level })
    }

    fn decode_jpx<'d>(&self, doc: &'d Document, level: u8, deadline: Option<Instant>) -> Option<Samples<'d>> {
        use h1_jpx::ColorSpace as Own;
        let data = self.run_stages(doc, self.stages.len(), MAX_BYTES, deadline)?;
        let info = h1_jpx::info(&data).ok()?;
        let limits = h1_jpx::Limits { max_pixels: believable(data.len()), max_alloc_bytes: 2 * MAX_BYTES, until: deadline };
        // A palette of the document's replaces the one in the file: the samples are its indices.
        let indexed = matches!(self.cs.as_deref(), Some(ColorSpace::Indexed { .. }));
        let plain = indexed && info.has_palette;
        let decode = if plain { h1_jpx::decode_components } else { h1_jpx::decode };
        let mut out = decode(&data, level, &limits).ok()?;
        let nc = out.components as usize;
        let own = match out.color_space {
            Own::Gray => ColorSpace::device(1),
            Own::Rgb | Own::Ycc => ColorSpace::device(3),
            Own::Cmyk => ColorSpace::device(4),
            // The default ranges of enumerated CIELab: a* and b* have their zero off the middle.
            Own::Lab => Arc::new(ColorSpace::Lab {
                white: [0.9642, 1.0, 0.8249],
                range: [-128.0 / 1.5, 127.0 / 1.5, -96.0 / 1.275, 159.0 / 1.275],
            }),
            Own::IccOrUnknown => ColorSpace::device(if nc == 2 { 1 } else { nc }),
        };
        if out.color_space == Own::Ycc && nc == 3 {
            ycc_to_rgb(&mut out.data);
        }
        let mut bytes = std::mem::take(&mut out.data);
        let cs = self.space_for(nc, own, &mut bytes)?;
        if matches!(&*cs, ColorSpace::Indexed { .. }) && (plain || !info.has_palette) {
            // Indices come scaled to eight bits, as if they were greys.
            if let Some(&bits @ 1..8) = info.bits.first() {
                let max = (1u32 << bits) - 1;
                bytes.iter_mut().for_each(|v| *v = ((*v as u32 * max + 127) / 255) as u8);
            }
        }
        // The levels asked for may have been too many.
        let fits = |l: &u8| info.width.div_ceil(1 << l) == out.width && info.height.div_ceil(1 << l) == out.height;
        let (level, extent) = match (0..=level).rev().find(fits) {
            Some(l) => (l, [info.width as f64 / (1u32 << l) as f64, info.height as f64 / (1u32 << l) as f64]),
            None => (0, [out.width as f64, out.height as f64]),
        };
        let alpha = out.alpha.filter(|a| self.in_data != 0 && a.len() == out.width as usize * out.height as usize);
        // /Decode is for masks only in this format.
        let conv = self.converter(&cs, 8, self.role != Role::Colour);
        self.coded_samples(bytes, out.width, out.height, extent, conv, alpha.map(|a| (a, self.in_data == 2)), level)
    }

    /// One-bit rows from a codec that has a single component.
    fn bilevel<'d>(&self, bytes: Vec<u8>) -> Samples<'d> {
        let cs = self.cs.clone().filter(|c| c.ncomp() == 1).unwrap_or_else(|| ColorSpace::device(1));
        let conv = self.converter(&cs, 1, true);
        self.packed(Body::Bytes(Cow::Owned(bytes)), conv)
    }

    fn decode_fax<'d>(&self, doc: &'d Document, deadline: Option<Instant>) -> Option<Samples<'d>> {
        let data = self.run_stages(doc, self.stages.len(), MAX_BYTES, deadline)?;
        let none = Arc::new(Dict::new());
        let d = self.codec_params.as_ref().unwrap_or(&none);
        let int = |k: &[u8], default: i64| doc.key_int(d, k).unwrap_or(default);
        let flag = |k: &[u8], default: bool| match doc.resolve_key(d, k) {
            Object::Bool(b) => b,
            Object::Int(v) => v != 0,
            _ => default,
        };
        let black_is_1 = flag(b"BlackIs1", false);
        let params = h1_fax::Params {
            k: int(b"K", 0).clamp(-1, 1) as i32,
            columns: int(b"Columns", 1728).clamp(0, u32::MAX as i64) as u32,
            rows: int(b"Rows", 0).clamp(0, u32::MAX as i64) as u32,
            black_is_1,
            encoded_byte_align: flag(b"EncodedByteAlign", false),
            end_of_line: flag(b"EndOfLine", false),
            end_of_block: flag(b"EndOfBlock", true),
            damaged_rows_before_error: int(b"DamagedRowsBeforeError", 0).clamp(0, u32::MAX as i64) as u32,
        };
        let mut dec = h1_fax::Decoder::new(&data, params, MAX_FAX_COLUMNS).ok()?;
        let stride = (self.width as usize).div_ceil(8);
        let take = stride.min(dec.row_bytes());
        // Columns that the image has and the data does not are white.
        let white = if black_is_1 { 0 } else { 0xff };
        let mut row = vec![0u8; dec.row_bytes()];
        let mut out: Vec<u8> = Vec::new();
        for y in 0..self.height {
            if out.len() + stride > MAX_BYTES || (y % 64 == 0 && expired(deadline)) {
                break;
            }
            if !dec.next_row(&mut row).unwrap_or(false) {
                break;
            }
            out.extend_from_slice(&row[..take]);
            out.resize(out.len() + stride - take, white);
        }
        if expired(deadline) {
            return None;
        }
        Some(self.bilevel(out))
    }

    fn decode_jbig2<'d>(&self, doc: &'d Document, deadline: Option<Instant>) -> Option<Samples<'d>> {
        let data = self.run_stages(doc, self.stages.len(), MAX_BYTES, deadline)?;
        let globals = self.codec_params.as_ref().map(|d| doc.resolve_key(d, b"JBIG2Globals"));
        let globals = globals.as_ref().and_then(|o| o.as_stream()).map(|s| doc.stream_bytes(s));
        // The size the image declares bounds the work a hostile stream can ask for.
        let declared = u64::from(self.width) * u64::from(self.height);
        let limits = h1_jbig2::Limits {
            max_pixels: declared.saturating_mul(2).clamp(1 << 24, 1 << 30),
            max_alloc_bytes: MAX_BYTES as _,
            until: deadline,
        };
        let mut out = h1_jbig2::decode(&data, globals.as_deref(), &limits).ok()?;
        // There 1 is black; in a PDF the filter gives 0 for black.
        out.data.iter_mut().for_each(|v| *v = !*v);
        let extent = [out.width as f64, out.height as f64];
        let conv = self.bilevel(Vec::new()).conv;
        self.coded_samples(out.data, out.width, out.height, extent, conv, None, 0)
    }

    /// Whether samples of this packing are kept in memory, for the tests.
    #[cfg(test)]
    pub fn is_cached(&self) -> bool {
        matches!(*lock(&self.cache), Cache::Full(_))
    }
}

fn ycc_to_rgb(data: &mut [u8]) {
    for p in data.as_chunks_mut::<3>().0 {
        let (y, cb, cr) = (p[0] as f32, p[1] as f32 - 128.0, p[2] as f32 - 128.0);
        let v = [y + 1.402 * cr, y - 0.344_136 * cb - 0.714_136 * cr, y + 1.772 * cb];
        *p = v.map(|v| (v + 0.5).clamp(0.0, 255.0) as u8);
    }
}
