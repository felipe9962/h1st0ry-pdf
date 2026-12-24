//! PDF mesh shadings (ISO 32000-1, 8.7.4.5.5 to 8.7.4.5.8): free-form and lattice-form Gouraud
//! triangle meshes (types 4 and 5), Coons patch meshes (type 6) and tensor-product patch meshes
//! (type 7).
//!
//! The work is split in two stages. [`decode`] turns the shading's data stream into a [`Mesh`] of
//! triangles in shading space, tessellating patches as finely as the target resolution needs.
//! [`rasterize`] paints such a mesh into a buffer of raw colour values. Colour conversion (or the
//! evaluation of the shading's /Function on the parametric value) is left to the caller.
//!
//! The input is assumed to be hostile: no value in the parameters, the data, the matrix or the mesh
//! can cause a panic, and memory is bounded by [`Limits`] and [`MAX_VERTEX_FLOATS`].
#![forbid(unsafe_code)]

mod bits;
mod decode;
mod patch;
mod raster;
#[cfg(test)]
mod testutil;

pub use decode::{decode, decode_on};
pub use raster::{Placed, rasterize};

use std::fmt;

/// Something that calls a function with every number below another, on as many threads as it likes,
/// and returns when all of them are done.
pub type Each<'a> = &'a (dyn Fn(usize, &(dyn Fn(usize) + Sync)) + 'a);

/// An [`Each`] of a single thread.
pub(crate) fn in_order(n: usize, f: &(dyn Fn(usize) + Sync)) {
    (0..n).for_each(f);
}

/// Largest number of colour values per vertex that [`decode`] accepts.
pub const MAX_COMPONENTS: usize = 32;

/// Hard cap on the number of floats that [`decode`] stores in [`Mesh::verts`] (1 GiB), on top of
/// [`Limits::max_triangles`]. A mesh that needs more is tessellated more coarsely (types 6 and 7)
/// and, if that is not enough, truncated.
pub const MAX_VERTEX_FLOATS: usize = 1 << 28;

/// What the shading dictionary says (the caller extracts it).
#[derive(Clone, Debug)]
pub struct MeshParams {
    /// 4, 5, 6 or 7.
    pub shading_type: u8,
    /// 1, 2, 4, 8, 12, 16, 24 or 32 (any other value from 1 to 32 is read as it says).
    pub bits_per_coordinate: u8,
    /// 1, 2, 4, 8, 12 or 16 (any other value from 1 to 32 is read as it says).
    pub bits_per_component: u8,
    /// 2, 4 or 8 (types 4, 6, 7; ignored for 5). Any other value from 1 to 32 is read as it says.
    pub bits_per_flag: u8,
    /// Type 5 only (>= 2).
    pub vertices_per_row: u32,
    /// /Decode: [xmin xmax ymin ymax c1min c1max ... cnmin cnmax]. Extra entries are ignored.
    pub decode: Vec<f32>,
    /// Colour values per vertex: 1 when the shading has a /Function, else the number of colour
    /// space components (1..=32).
    pub ncomp: usize,
}

/// Work limits; `Default` gives generous but safe values.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Output triangles (after tessellation). Patch meshes that would exceed it are tessellated
    /// more coarsely; what still does not fit is dropped from the end of the mesh. Lattices, whose
    /// triangles take no room, are bounded by their vertices alone.
    pub max_triangles: usize,
}

impl Default for Limits {
    fn default() -> Self {
        // Triangle meshes grow with the data, so this only stops absurd files (it is 1 GB); the
        // density of patch meshes has a lower target of its own (see `patch::TARGET_TRIANGLES`).
        Limits { max_triangles: 1 << 26 }
    }
}

/// Triangles in shading space. `verts` holds `2 + ncomp` floats per vertex: x, y, then the colour
/// values.
#[derive(Clone, Debug, Default)]
pub struct Mesh {
    pub ncomp: usize,
    pub verts: Vec<f32>,
    /// The corners of each triangle. Empty in a lattice.
    pub tris: Vec<[u32; 3]>,
    /// Vertices in each row of a lattice, or 0 if this is not one. Each cell between two rows and
    /// two columns, row by row, is two triangles, V(i,j) V(i,j+1) V(i+1,j) and then V(i,j+1)
    /// V(i+1,j) V(i+1,j+1), as long as there are vertices for them.
    pub per_row: usize,
}

impl Mesh {
    /// How many vertices there are.
    pub fn vertices(&self) -> usize {
        self.ncomp.checked_add(2).map_or(0, |stride| self.verts.len() / stride)
    }

    /// There is nothing to paint.
    pub fn is_empty(&self) -> bool {
        self.tris.is_empty() && (self.per_row < 2 || self.vertices() < self.per_row + 2)
    }
}

/// The parameters are unusable. Problems in the data are never reported as errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The shading type is not 4, 5, 6 or 7.
    ShadingType(u8),
    /// BitsPerCoordinate is 0 or greater than 32.
    BitsPerCoordinate(u8),
    /// BitsPerComponent is 0 or greater than 32.
    BitsPerComponent(u8),
    /// BitsPerFlag is 0 or greater than 32 (types 4, 6 and 7).
    BitsPerFlag(u8),
    /// VerticesPerRow is less than 2 (type 5).
    VerticesPerRow(u32),
    /// The number of colour values per vertex is not in 1..=32.
    Components(usize),
    /// /Decode has fewer than `4 + 2 * ncomp` entries, or one of them is not finite.
    Decode,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::ShadingType(v) => write!(f, "shading type {v} is not a mesh"),
            Error::BitsPerCoordinate(v) => write!(f, "invalid BitsPerCoordinate {v}"),
            Error::BitsPerComponent(v) => write!(f, "invalid BitsPerComponent {v}"),
            Error::BitsPerFlag(v) => write!(f, "invalid BitsPerFlag {v}"),
            Error::VerticesPerRow(v) => write!(f, "invalid VerticesPerRow {v}"),
            Error::Components(v) => write!(f, "invalid number of colour values per vertex: {v}"),
            Error::Decode => write!(f, "mesh /Decode array is too short or not finite"),
        }
    }
}

impl std::error::Error for Error {}
