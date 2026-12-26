//! H1st0ry PDF engine core.

pub mod cov;
pub mod doc;
pub mod error;
pub mod filters;
mod flat;
pub mod geom;
pub mod inflate;
pub mod later;
pub mod lexer;
pub mod meta;
pub mod object;
pub mod path;
pub mod pflate;
pub mod prof;
pub mod raster;
pub mod scan;
pub mod simd;
pub mod stroke;
pub mod sys;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
