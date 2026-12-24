//! Validation of the parameters, sample decoding and the two Gouraud triangle meshes (types 4, 5).

use crate::bits::BitReader;
use std::sync::Mutex;

use crate::{Each, Error, Limits, MAX_COMPONENTS, MAX_VERTEX_FLOATS, Mesh, MeshParams, in_order, patch};

/// Maps the raw samples of one channel to its /Decode interval.
#[derive(Clone, Copy)]
struct Channel {
    min: f64,
    range: f64,
    /// 2^bits - 1.
    max_raw: f64,
}

impl Channel {
    fn new(min: f32, max: f32, bits: u32) -> Self {
        Channel {
            min: f64::from(min),
            range: f64::from(max) - f64::from(min),
            max_raw: ((1u64 << bits) - 1) as f64,
        }
    }

    #[inline]
    fn value(&self, raw: u32) -> f64 {
        self.min + f64::from(raw) * self.range / self.max_raw
    }
}

/// Validated parameters.
pub(crate) struct Layout {
    pub ncomp: usize,
    flag_bits: u32,
    coord_bits: u32,
    comp_bits: u32,
    coords: [Channel; 2],
    comps: Vec<Channel>,
}

impl Layout {
    pub fn new(p: &MeshParams) -> Result<Self, Error> {
        let usable = |bits: u8| (1..=32).contains(&bits);
        if !(4..=7).contains(&p.shading_type) {
            return Err(Error::ShadingType(p.shading_type));
        }
        if !usable(p.bits_per_coordinate) {
            return Err(Error::BitsPerCoordinate(p.bits_per_coordinate));
        }
        if !usable(p.bits_per_component) {
            return Err(Error::BitsPerComponent(p.bits_per_component));
        }
        if p.shading_type != 5 && !usable(p.bits_per_flag) {
            return Err(Error::BitsPerFlag(p.bits_per_flag));
        }
        if p.shading_type == 5 && p.vertices_per_row < 2 {
            return Err(Error::VerticesPerRow(p.vertices_per_row));
        }
        if !(1..=MAX_COMPONENTS).contains(&p.ncomp) {
            return Err(Error::Components(p.ncomp));
        }
        let decode = p.decode.get(..4 + 2 * p.ncomp).ok_or(Error::Decode)?;
        if !decode.iter().all(|v| v.is_finite()) {
            return Err(Error::Decode);
        }
        let coord_bits = u32::from(p.bits_per_coordinate);
        let comp_bits = u32::from(p.bits_per_component);
        let channel = |k: usize, bits| Channel::new(decode[2 * k], decode[2 * k + 1], bits);
        Ok(Layout {
            ncomp: p.ncomp,
            flag_bits: u32::from(p.bits_per_flag),
            coord_bits,
            comp_bits,
            coords: [channel(0, coord_bits), channel(1, coord_bits)],
            comps: (2..2 + p.ncomp).map(|k| channel(k, comp_bits)).collect(),
        })
    }

    /// Width of the /Decode interval of colour value `c`.
    pub fn comp_range(&self, c: usize) -> f64 {
        self.comps.get(c).map_or(0.0, |ch| ch.range.abs())
    }
}

/// Reads flags, points and colours; every method returns `None` when the data runs out.
pub(crate) struct Samples<'a> {
    layout: &'a Layout,
    bits: BitReader<'a>,
}

impl<'a> Samples<'a> {
    pub fn new(layout: &'a Layout, data: &'a [u8]) -> Self {
        Samples { layout, bits: BitReader::new(data) }
    }

    /// An edge flag: only its two low bits count.
    pub fn flag(&mut self) -> Option<u32> {
        Some(self.bits.read(self.layout.flag_bits)? & 3)
    }

    #[inline]
    pub fn point(&mut self) -> Option<[f64; 2]> {
        let [x, y] = &self.layout.coords;
        let raw_x = self.bits.read(self.layout.coord_bits)?;
        let raw_y = self.bits.read(self.layout.coord_bits)?;
        Some([x.value(raw_x), y.value(raw_y)])
    }

    /// Reads one colour into the first `ncomp` elements of `out`.
    #[inline]
    pub fn colour(&mut self, out: &mut [f32]) -> Option<()> {
        for (o, ch) in out.iter_mut().zip(&self.layout.comps) {
            *o = ch.value(self.bits.read(self.layout.comp_bits)?) as f32;
        }
        Some(())
    }

    pub fn align(&mut self) {
        self.bits.align();
    }

    /// Reads the x, y and colour of a vertex and the padding after it into the first `2 + ncomp`
    /// elements of `out`.
    #[inline]
    fn record(&mut self, out: &mut [f32]) -> Option<()> {
        let [x, y] = self.point()?;
        let (point, colour) = out.split_at_mut_checked(2)?;
        point.copy_from_slice(&[x as f32, y as f32]);
        self.colour(colour)?;
        self.align();
        Some(())
    }

    /// Reads a vertex and appends it to the mesh. Returns its index, or `None` if the data runs out
    /// or the mesh is full.
    fn vertex(&mut self, mesh: &mut Mesh) -> Option<u32> {
        let mut vertex = [0.0; 2 + MAX_COMPONENTS];
        self.record(&mut vertex)?;
        let stride = mesh.ncomp + 2;
        if mesh.verts.len() + stride > MAX_VERTEX_FLOATS {
            return None;
        }
        let index = mesh.verts.len() / stride;
        mesh.verts.extend(vertex.iter().take(stride));
        u32::try_from(index).ok()
    }
}

/// Decodes the (already unfiltered) stream data. `to_device` is the matrix [a b c d e f] that
/// takes shading space to device pixels (x' = a·x + c·y + e, y' = b·x + d·y + f); it is used only
/// to choose how finely patches are subdivided (the returned vertices stay in shading space).
/// Truncated data yields what could be decoded (an incomplete last triangle/patch is dropped);
/// an error is returned only when the parameters themselves are unusable.
pub fn decode(params: &MeshParams, data: &[u8], to_device: [f32; 6], limits: &Limits) -> Result<Mesh, Error> {
    decode_on(&in_order, params, data, to_device, limits)
}

/// The same as [`decode`], with several threads where that pays.
pub fn decode_on(each: Each, params: &MeshParams, data: &[u8], to_device: [f32; 6], limits: &Limits) -> Result<Mesh, Error> {
    let layout = Layout::new(params)?;
    let mut mesh = Mesh { ncomp: params.ncomp, ..Mesh::default() };
    match params.shading_type {
        4 => free_form(&mut Samples::new(&layout, data), limits, &mut mesh),
        5 => {
            let per_row = usize::try_from(params.vertices_per_row).unwrap_or(usize::MAX);
            lattice(each, &layout, data, per_row, &mut mesh);
        }
        kind => patch::decode(&layout, data, kind == 7, to_device, limits, &mut mesh),
    }
    if mesh.is_empty() {
        mesh.verts = Vec::new();
    }
    Ok(mesh)
}

/// Type 4: every vertex carries a flag that says how it connects to the triangle before it.
fn free_form(samples: &mut Samples, limits: &Limits, mesh: &mut Mesh) {
    let mut last: Option<[u32; 3]> = None;
    while mesh.tris.len() < limits.max_triangles {
        let Some(flag) = samples.flag() else { return };
        let Some(new) = samples.vertex(mesh) else { return };
        let tri = match (flag, last) {
            (1, Some([_, b, c])) => [b, c, new],
            (2, Some([a, _, c])) => [a, c, new],
            // Flag 0, the invalid flag 3, or a first vertex that has nothing to connect to: this
            // vertex starts a triangle. The flags of the other two are present but mean nothing.
            _ => {
                let mut follower = || samples.flag().and_then(|_| samples.vertex(mesh));
                let (Some(b), Some(c)) = (follower(), follower()) else { return };
                [new, b, c]
            }
        };
        mesh.tris.push(tri);
        last = Some(tri);
    }
}

/// Vertices of a lattice that are read in one go.
const LATTICE_BLOCK: usize = 1 << 15;

/// Type 5: rows of `per_row` vertices without flags, whose triangles go without saying.
fn lattice(each: Each, layout: &Layout, data: &[u8], per_row: usize, mesh: &mut Mesh) {
    // Every vertex takes the same bytes, so the data can be read from any of them on.
    let record = (2 * layout.coord_bits as usize + layout.ncomp * layout.comp_bits as usize).div_ceil(8);
    let stride = layout.ncomp + 2;
    let count = (data.len() / record).min(MAX_VERTEX_FLOATS / stride);
    mesh.per_row = per_row;
    mesh.verts = vec![0.0; count * stride];
    let blocks: Vec<_> = data.chunks(LATTICE_BLOCK * record).zip(mesh.verts.chunks_mut(LATTICE_BLOCK * stride)).map(Mutex::new).collect();
    each(blocks.len(), &|i| {
        let Ok(mut block) = blocks[i].lock() else { return };
        let (data, verts) = &mut *block;
        let mut samples = Samples::new(layout, data);
        for vertex in verts.chunks_exact_mut(stride) {
            if samples.record(vertex).is_none() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{BitWriter, IDENTITY, params8, triangles, xy};

    fn run(p: &MeshParams, data: &[u8]) -> Mesh {
        decode(p, data, IDENTITY, &Limits::default()).unwrap()
    }

    /// Triangles as the x coordinates of their vertices, which the tests use as names.
    fn names(mesh: &Mesh) -> Vec<[u32; 3]> {
        triangles(mesh).iter().map(|t| t.map(|i| xy(mesh, i)[0] as u32)).collect()
    }

    #[test]
    fn twelve_bit_coordinates_and_one_bit_components() {
        let p = MeshParams {
            bits_per_coordinate: 12,
            bits_per_component: 1,
            bits_per_flag: 2,
            decode: vec![0.0, 4095.0, -4095.0, 4095.0, 0.0, 1.0, 10.0, 20.0, 1.0, 0.0],
            ..params8(4, 3)
        };
        // 2 + 24 + 3 = 29 bits per vertex, padded to 32.
        let mut w = BitWriter::default();
        for (x, y, c) in [(0xABC, 0, 0b101), (1, 4095, 0b010), (4095, 0x800, 0b111)] {
            w.put(2, 0);
            w.put(12, x);
            w.put(12, y);
            w.put(3, c);
            w.put(3, 0b111); // The padding must be ignored.
        }
        assert_eq!(w.bytes.len(), 12);
        let mesh = run(&p, &w.bytes);
        assert_eq!(mesh.tris, [[0, 1, 2]]);
        let expected =
            [[2748.0, -4095.0, 1.0, 10.0, 0.0], [1.0, 4095.0, 0.0, 20.0, 1.0], [4095.0, 1.0, 1.0, 20.0, 0.0]];
        assert_eq!(mesh.verts, expected.concat());

        // Type 5 has no flag: 27 bits padded to 32.
        let mut w = BitWriter::default();
        for (x, y, c) in [(1, 2, 0b100), (3, 4, 0b010), (5, 6, 0b001), (7, 8, 0b110)] {
            w.put(12, x);
            w.put(12, y + 2048);
            w.put(3, c);
            w.align();
        }
        assert_eq!(w.bytes.len(), 16);
        let decode = vec![0.0, 4095.0, -2048.0, 2047.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0];
        let mesh = run(&MeshParams { shading_type: 5, decode, ..p }, &w.bytes);
        assert_eq!(mesh.verts[..10], [1.0, 2.0, 1.0, 0.0, 0.0, 3.0, 4.0, 0.0, 1.0, 0.0]);
        assert_eq!(triangles(&mesh).len(), 2);
    }

    #[test]
    fn wide_coordinates_keep_their_low_bits() {
        let p = MeshParams {
            bits_per_coordinate: 32,
            bits_per_component: 16,
            // One unit of the raw value is one unit of space, around zero.
            decode: vec![-2147483648.0, 2147483648.0, 0.0, 4294967296.0, 0.0, 65535.0],
            ..params8(4, 1)
        };
        let mut w = BitWriter::default();
        for raw in [0x8000_0003u32, 0x8000_0007, 0xFFFF_FFFF] {
            w.put(8, 0);
            w.put(32, raw);
            w.put(32, raw);
            w.put(16, 0x1234);
        }
        let mesh = run(&p, &w.bytes);
        // x = -2^31 + raw * 2^32 / (2^32 - 1); in f32 the raw value alone would round to 2^31.
        assert_eq!(mesh.verts[0], 3.5);
        assert_eq!(mesh.verts[3], 7.5);
        assert_eq!(mesh.verts[6..], [2147483648.0, 4294967296.0, 4660.0]);
    }

    #[test]
    fn type4_flags() {
        // (flag, x); y and the colour do not matter.
        let stream = |v: &[(u8, u8)]| v.iter().flat_map(|&(f, x)| [f, x, 0, 0]).collect::<Vec<u8>>();
        let run4 = |v: &[(u8, u8)]| names(&run(&params8(4, 1), &stream(v)));
        // Mesh 1 of figure 26 (letters a..m as 1..13).
        let flags = [0, 0, 0, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1];
        let mesh1: Vec<(u8, u8)> = flags.iter().zip(1u8..).map(|(&f, x)| (f, x)).collect();
        assert_eq!(
            run4(&mesh1),
            [
                [1, 2, 3],
                [2, 3, 4],
                [3, 4, 5],
                [4, 5, 6],
                [5, 6, 7],
                [6, 7, 8],
                [6, 8, 9],
                [6, 9, 10],
                [6, 10, 11],
                [10, 11, 12],
                [11, 12, 13],
            ]
        );
        // The flags of the second and third vertices of a new triangle are ignored.
        assert_eq!(run4(&[(0, 1), (2, 2), (1, 3), (0, 4), (0, 5), (3, 6)]), [[1, 2, 3], [4, 5, 6]]);
        // Only the two low bits count; 3 is not valid and starts a new triangle.
        assert_eq!(run4(&[(0, 1), (0, 2), (0, 3), (0xFE, 4)]), [[1, 2, 3], [1, 3, 4]]);
        assert_eq!(run4(&[(0, 1), (0, 2), (0, 3), (3, 4), (0, 5), (0, 6)]), [[1, 2, 3], [4, 5, 6]]);
        // A first vertex with a flag has nothing to connect to.
        assert_eq!(run4(&[(1, 1), (0, 2), (0, 3), (1, 4)]), [[1, 2, 3], [2, 3, 4]]);
        // Truncated: an incomplete vertex or triangle is dropped.
        let data = stream(&mesh1[..5]);
        for (len, count) in [(20, 3), (19, 2), (16, 2), (12, 1), (11, 0), (8, 0), (1, 0), (0, 0)] {
            assert_eq!(run(&params8(4, 1), &data[..len]).tris.len(), count, "{len} bytes");
        }
        let limits = Limits { max_triangles: 2 };
        assert_eq!(decode(&params8(4, 1), &data, IDENTITY, &limits).unwrap().tris.len(), 2);
    }

    #[test]
    fn type5_lattice() {
        // 3 rows of 4 vertices named 0..11.
        let p = MeshParams { vertices_per_row: 4, ..params8(5, 1) };
        let data: Vec<u8> = (0..12).flat_map(|k| [k, 0, 0]).collect();
        let mut expected = Vec::new();
        for i in 0..2 {
            for j in 0..3 {
                let v = 4 * i + j;
                expected.extend([[v, v + 1, v + 4], [v + 1, v + 4, v + 5]]);
            }
        }
        assert_eq!(names(&run(&p, &data)), expected);
        // The last row lacks its last vertex, and half of the one before.
        assert_eq!(names(&run(&p, &data[..31])), expected[..8]);
        // Not even two rows, however long they claim to be.
        assert!(run(&p, &data[..12]).is_empty());
        assert!(run(&MeshParams { vertices_per_row: u32::MAX, ..p.clone() }, &data).is_empty());
    }

    #[test]
    fn unusable_parameters() {
        let fails = |p: MeshParams| decode(&p, &[0; 100], IDENTITY, &Limits::default()).unwrap_err();
        let p = || params8(4, 3);
        assert_eq!(fails(params8(3, 3)), Error::ShadingType(3));
        assert_eq!(fails(params8(8, 3)), Error::ShadingType(8));
        assert_eq!(fails(MeshParams { bits_per_coordinate: 0, ..p() }), Error::BitsPerCoordinate(0));
        assert_eq!(fails(MeshParams { bits_per_component: 33, ..p() }), Error::BitsPerComponent(33));
        assert_eq!(fails(MeshParams { bits_per_flag: 0, ..p() }), Error::BitsPerFlag(0));
        assert_eq!(fails(MeshParams { vertices_per_row: 1, ..params8(5, 3) }), Error::VerticesPerRow(1));
        assert_eq!(fails(MeshParams { ncomp: 0, ..p() }), Error::Components(0));
        assert_eq!(fails(MeshParams { ncomp: usize::MAX, ..p() }), Error::Components(usize::MAX));
        assert_eq!(fails(MeshParams { ncomp: 4, ..p() }), Error::Decode);
        let mut nan = p();
        nan.decode[5] = f32::NAN;
        assert_eq!(fails(nan), Error::Decode);
        // Type 5 has no flags, so their size does not matter.
        let p = MeshParams { bits_per_flag: 0, ..params8(5, 3) };
        assert!(decode(&p, &[0; 100], IDENTITY, &Limits::default()).is_ok());
    }
}
