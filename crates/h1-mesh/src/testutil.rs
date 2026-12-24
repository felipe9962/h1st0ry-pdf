//! Helpers shared by the unit tests.

use crate::{Mesh, MeshParams, rasterize};

pub const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// xorshift64.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 16) % n
    }

    /// Uniform in [0, 1).
    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// MSB-first bit packer.
#[derive(Default)]
pub struct BitWriter {
    pub bytes: Vec<u8>,
    free: u32,
}

impl BitWriter {
    pub fn put(&mut self, n: u32, v: u32) {
        for k in (0..n).rev() {
            if self.free == 0 {
                self.bytes.push(0);
                self.free = 8;
            }
            self.free -= 1;
            *self.bytes.last_mut().unwrap() |= ((v >> k & 1) as u8) << self.free;
        }
    }

    pub fn align(&mut self) {
        self.free = 0;
    }
}

/// 8-bit flags, coordinates and components; coordinates decode to 0..255, components to 0..1.
pub fn params8(shading_type: u8, ncomp: usize) -> MeshParams {
    let mut decode = vec![0.0, 255.0, 0.0, 255.0];
    for _ in 0..ncomp {
        decode.extend([0.0, 1.0]);
    }
    MeshParams {
        shading_type,
        bits_per_coordinate: 8,
        bits_per_component: 8,
        bits_per_flag: 8,
        vertices_per_row: 2,
        decode,
        ncomp,
    }
}

pub struct Picture {
    pub w: usize,
    pub n: usize,
    pub out: Vec<f32>,
    pub mask: Vec<u8>,
}

impl Picture {
    pub fn new(mesh: &Mesh, m: [f32; 6], x0: i32, y0: i32, w: usize, h: usize) -> Self {
        let n = mesh.ncomp;
        let mut p = Picture { w, n, out: vec![-1.0; w * h * n], mask: vec![0; w * h] };
        rasterize(mesh, m, x0, y0, w, h, &mut p.out, &mut p.mask);
        p
    }

    pub fn at(&self, x: usize, y: usize) -> Option<&[f32]> {
        let i = y * self.w + x;
        (self.mask[i] == 1).then(|| &self.out[i * self.n..(i + 1) * self.n])
    }

    pub fn painted(&self) -> usize {
        self.mask.iter().filter(|&&m| m == 1).count()
    }
}

/// The corners of the triangles of a mesh, also of a lattice.
pub fn triangles(mesh: &Mesh) -> Vec<[u32; 3]> {
    let mut all = mesh.tris.clone();
    let (n, w) = (mesh.vertices() as u64, mesh.per_row as u64);
    if w >= 2 {
        // `v` is the last vertex of a cell.
        for v in (w + 1..n).filter(|v| v % w != 0) {
            all.extend([[v - w - 1, v - w, v - 1], [v - w, v - 1, v]].map(|t| t.map(|i| i as u32)));
        }
    }
    all
}

/// The x, y of vertex `i`.
pub fn xy(mesh: &Mesh, i: u32) -> [f32; 2] {
    let k = i as usize * (mesh.ncomp + 2);
    [mesh.verts[k], mesh.verts[k + 1]]
}
