//! Coons (type 6) and tensor-product (type 7) patch meshes: decoding and tessellation.
//!
//! Each patch becomes a grid of triangles. To keep neighbouring patches watertight whatever the
//! density of each one, a side of a patch is divided into a number of segments that depends on
//! nothing but the control points of that side: the inner grid has at least that many columns (or
//! rows), and its vertices on the side collapse onto the nearest vertex of the side's own division.
//! The long triangles that this leaves along a side reproduce the twist of the surface poorly, so
//! where it matters an extra line of the grid very close to the side keeps them thin.

use crate::decode::{Layout, Samples};
use crate::{Limits, MAX_COMPONENTS, MAX_VERTEX_FLOATS, Mesh};

type Point = [f64; 2];

/// Most divisions of a patch along u or v.
const MAX_DIVISIONS: u32 = 128;

/// Largest distance, in pixels, between a curve and its chords, both taken at the same parameter.
const CURVE_TOLERANCE: f64 = 0.25;

/// Largest displacement, in pixels, that the twist of the surface may cause inside a cell.
const TWIST_TOLERANCE: f64 = 0.5;

/// Largest error of a colour value inside a cell, relative to its /Decode interval: half of the
/// step between two 8-bit values. Two triangles cannot reproduce a bilinear cell exactly.
const COLOUR_TOLERANCE: f64 = 1.0 / 512.0;

/// Cells are not made smaller than this, in pixels, only to follow the twist.
const MIN_CELL: f64 = 2.0;

/// Meshes are tessellated more coarsely than the tolerances ask for if they would need more
/// triangles than this. A mesh with more patches than half of it still gets two per patch.
const TARGET_TRIANGLES: u64 = 2_000_000;

/// Position in the 4 x 4 grid (column i along u, row j along v) of the control points in the order
/// of the data stream: first the twelve of the boundary, then the four inner ones of type 7.
#[rustfmt::skip]
const STREAM_ORDER: [(usize, usize); 16] = [
    (0, 0), (0, 1), (0, 2), (0, 3), (1, 3), (2, 3), (3, 3), (3, 2),
    (3, 1), (3, 0), (2, 0), (1, 0), (1, 1), (1, 2), (2, 2), (2, 1),
];

pub(crate) fn decode(
    layout: &Layout,
    data: &[u8],
    tensor: bool,
    to_device: [f32; 6],
    limits: &Limits,
    mesh: &mut Mesh,
) {
    let to_device = to_device.map(f64::from);
    let hard = limits.max_triangles as u64;
    let max_floats = MAX_VERTEX_FLOATS as u64;
    let stride = layout.ncomp as u64 + 2;
    // A patch takes at least two triangles and four vertices: no more than these can fit, and the
    // rest of the data is not even read.
    let max_patches = (hard / 2).min(max_floats / (4 * stride));

    // The scale that makes everything fit is the same for the whole mesh, so that shared sides
    // keep being divided alike.
    let target = Need { triangles: hard.min(TARGET_TRIANGLES), floats: max_floats };
    let mut ideal = Need::default();
    let mut reader = Reader::new(layout, data, tensor);
    for _ in 0..max_patches {
        let Some(patch) = reader.next() else { break };
        ideal.add(&patch.division(&to_device, layout), stride);
        if !ideal.fits(&target) {
            break;
        }
    }
    let mut scale = Some(1.0);
    if !ideal.fits(&target) {
        // Half as many cells at each step. If none is enough, every patch is a single cell.
        let scales: [f64; 14] = std::array::from_fn(|k| 0.5f64.powf(k as f64 / 2.0));
        let mut needs = [Need::default(); 14];
        let mut reader = Reader::new(layout, data, tensor);
        for _ in 0..max_patches {
            let Some(patch) = reader.next() else { break };
            if !needs[13].fits(&target) {
                break;
            }
            let division = patch.division(&to_device, layout);
            for (need, &s) in needs.iter_mut().zip(&scales) {
                need.add(&division.scaled(s), stride);
            }
        }
        scale = needs.iter().position(|need| need.fits(&target)).map(|best| scales[best]);
    }

    let mut scratch = Default::default();
    let mut reader = Reader::new(layout, data, tensor);
    while let Some(patch) = reader.next() {
        let division = match scale {
            Some(scale) => patch.division(&to_device, layout).scaled(scale),
            None => SINGLE_CELL,
        };
        let mut need = Need { triangles: mesh.tris.len() as u64, floats: mesh.verts.len() as u64 };
        need.add(&division, stride);
        if !need.fits(&Need { triangles: hard, floats: max_floats }) {
            return;
        }
        patch.tessellate(&division, &mut scratch, mesh);
    }
}

/// Room taken in the mesh.
#[derive(Clone, Copy, Default)]
struct Need {
    triangles: u64,
    floats: u64,
}

impl Need {
    /// Cannot overflow: a patch adds less than 2^17 * 34, and there are not 2^40 patches in memory.
    fn add(&mut self, d: &Division, stride: u64) {
        self.triangles += d.triangles();
        self.floats += d.vertices() * stride;
    }

    fn fits(&self, room: &Need) -> bool {
        self.triangles <= room.triangles && self.floats <= room.floats
    }
}

struct Patch {
    /// Control points in stream order (the inner ones too, also for type 6).
    points: [Point; 16],
    /// Colours of the corners (u, v) = (0,0), (0,1), (1,1), (1,0).
    colours: [[f32; MAX_COMPONENTS]; 4],
}

/// Reads the patches one by one. Only the current one is kept: the next may refer to it.
struct Reader<'a> {
    samples: Samples<'a>,
    tensor: bool,
    patch: Patch,
    first: bool,
}

impl<'a> Reader<'a> {
    fn new(layout: &'a Layout, data: &'a [u8], tensor: bool) -> Self {
        let patch = Patch { points: [[0.0; 2]; 16], colours: [[0.0; MAX_COMPONENTS]; 4] };
        Reader { samples: Samples::new(layout, data), tensor, patch, first: true }
    }

    fn next(&mut self) -> Option<&Patch> {
        let flag = self.samples.flag()?;
        // The first patch has nothing to connect to, whatever its flag says.
        let flag = if self.first { 0 } else { flag as usize };
        self.first = false;
        let Patch { points, colours } = &mut self.patch;
        let (mut known_points, mut known_colours) = (0, 0);
        if flag > 0 {
            // Side `flag` of the previous patch (points 4..7, 7..10 or 10..1) becomes points 1..4.
            let (old_points, old_colours) = (*points, *colours);
            for k in 0..4 {
                points[k] = old_points[(3 * flag + k) % 12];
            }
            for k in 0..2 {
                colours[k] = old_colours[(flag + k) % 4];
            }
            (known_points, known_colours) = (4, 2);
        }
        let given = if self.tensor { 16 } else { 12 };
        for p in &mut points[known_points..given] {
            *p = self.samples.point()?;
        }
        for c in &mut colours[known_colours..] {
            self.samples.colour(c)?;
        }
        self.samples.align();
        if !self.tensor {
            coons_interior(points);
        }
        Some(&self.patch)
    }
}

/// The inner control points of the tensor-product patch equivalent to a Coons patch.
fn coons_interior(points: &mut [Point; 16]) {
    let p = grid(points);
    // For the inner point next to corner (ci, cj): (oi, oj) is the opposite corner, and `i`, `j`
    // the column and the row of the inner point.
    let inner = |i: usize, j: usize| {
        let (ci, cj) = (if i == 1 { 0 } else { 3 }, if j == 1 { 0 } else { 3 });
        let (oi, oj) = (3 - ci, 3 - cj);
        std::array::from_fn(|k| {
            (-4.0 * p[ci][cj][k] + 6.0 * (p[ci][j][k] + p[i][cj][k]) - 2.0 * (p[ci][oj][k] + p[oi][cj][k])
                + 3.0 * (p[oi][j][k] + p[i][oj][k])
                - p[oi][oj][k])
                / 9.0
        })
    };
    for (point, &(i, j)) in points.iter_mut().zip(&STREAM_ORDER).skip(12) {
        *point = inner(i, j);
    }
}

/// Stream order to `[column i][row j]`.
fn grid(points: &[Point; 16]) -> [[Point; 4]; 4] {
    let mut p = [[[0.0; 2]; 4]; 4];
    for (&(i, j), &point) in STREAM_ORDER.iter().zip(points) {
        p[i][j] = point;
    }
    p
}

/// How a patch is divided.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Division {
    nu: u32,
    nv: u32,
    /// Segments of the sides v = 0, v = 1 (at most `nu`), u = 0 and u = 1 (at most `nv`).
    bottom: u32,
    top: u32,
    left: u32,
    right: u32,
    /// Cells of equal size that the twist of the surface and of the colours requires. At most
    /// `nu * nv`.
    cells: f64,
}

const SINGLE_CELL: Division = Division { nu: 1, nv: 1, bottom: 1, top: 1, left: 1, right: 1, cells: 1.0 };

impl Division {
    /// Distances (in v) from the sides v = 0 and v = 1 of the extra lines next to them.
    fn guards_v(&self) -> [Option<f64>; 2] {
        [self.bottom, self.top].map(|side| guard(side, self.nv, self.cells))
    }

    /// The same for u = 0 and u = 1.
    fn guards_u(&self) -> [Option<f64>; 2] {
        [self.left, self.right].map(|side| guard(side, self.nu, self.cells))
    }

    /// Columns and rows of the grid, with the extra ones.
    fn size(&self) -> [u64; 2] {
        let extra = |guards: [Option<f64>; 2]| guards.iter().flatten().count() as u64;
        [u64::from(self.nu) + extra(self.guards_u()), u64::from(self.nv) + extra(self.guards_v())]
    }

    /// Upper bound of the number of triangles (some may collapse).
    fn triangles(&self) -> u64 {
        let [columns, rows] = self.size();
        2 * columns * rows
    }

    fn vertices(&self) -> u64 {
        let [columns, rows] = self.size();
        (columns + 1) * (rows + 1)
    }

    /// Monotonic in the divisions, so the sides never get more segments than the grid.
    fn scaled(&self, s: f64) -> Division {
        let f = |n: u32| ((f64::from(n) * s) as u32).max(1);
        Division {
            nu: f(self.nu),
            nv: f(self.nv),
            bottom: f(self.bottom),
            top: f(self.top),
            left: f(self.left),
            right: f(self.right),
            cells: self.cells * s * s,
        }
    }
}

/// The strip next to a side with `segments` segments, in a grid with `n` strips in that direction,
/// has cells as long as the segments. If that makes them larger than required, returns the width
/// that the strip must have.
fn guard(segments: u32, n: u32, cells: f64) -> Option<f64> {
    let (segments, n) = (f64::from(segments), f64::from(n));
    // The second bound keeps the lines of the grid in order.
    (segments * n < cells).then(|| (segments / cells).min(0.25 / n))
}

/// A line of the grid.
struct Line {
    /// Position from 0 to 1.
    t: f64,
    weights: [f64; 4],
    /// The nearest of the lines k / n.
    k: u32,
}

/// The lines k / n and the ones added next to the first and the last.
fn lines(n: u32, guards: [Option<f64>; 2], out: &mut Vec<Line>) {
    let line = |t: f64, k| Line { t, weights: bernstein(t, 1.0 - t), k };
    out.clear();
    out.push(line(0.0, 0));
    out.extend(guards[0].map(|d| line(d, 0)));
    out.extend((1..n).map(|k| line(f64::from(k) / f64::from(n), k)));
    out.extend(guards[1].map(|d| line(1.0 - d, n)));
    out.push(line(1.0, n));
}

/// Divisions for a number that may be anything (NaN gives 1).
fn divisions(n: f64) -> u32 {
    (n.ceil() as u32).clamp(1, MAX_DIVISIONS)
}

/// Segments needed by a cubic whose largest second difference of control points is `d` pixels long:
/// the chords are off by at most |B''| / (8 n²), and |B''| <= 6 d.
fn curve_segments(d: f64) -> f64 {
    (0.75 * d / CURVE_TOLERANCE).sqrt()
}

/// Much faster than `f64::hypot`; products of two `f32` do not overflow when squared.
fn length(x: f64, y: f64) -> f64 {
    (x * x + y * y).sqrt()
}

/// Largest second difference and length of the control polygon of a cubic. The result is exactly
/// the same when the curve is given in the opposite direction.
fn bend_and_length(c: [Point; 4]) -> (f64, f64) {
    let second = |a: Point, b: Point, c: Point| length(a[0] + c[0] - 2.0 * b[0], a[1] + c[1] - 2.0 * b[1]);
    let dist = |a: Point, b: Point| length(a[0] - b[0], a[1] - b[1]);
    let bend = second(c[0], c[1], c[2]).max(second(c[1], c[2], c[3]));
    (bend, dist(c[0], c[1]) + dist(c[1], c[2]) + dist(c[2], c[3]))
}

/// Bernstein polynomials at `t`, with `s` = 1 - `t`. Exchanging them gives exactly the same values
/// in reverse order.
fn bernstein(t: f64, s: f64) -> [f64; 4] {
    [s * s * s, 3.0 * (s * s * t), 3.0 * (t * t * s), t * t * t]
}

/// Point k / n of a side.
fn side_point(k: u32, n: u32, c: &[Point; 4]) -> Point {
    combine(&bernstein(f64::from(k) / f64::from(n), f64::from(n - k) / f64::from(n)), c)
}

/// Combines four control points. Exactly symmetric, so that a side shared by two patches yields
/// the same vertices in both even if they traverse it in opposite directions.
fn combine(w: &[f64; 4], c: &[Point; 4]) -> Point {
    std::array::from_fn(|k| (w[0] * c[0][k] + w[3] * c[3][k]) + (w[1] * c[1][k] + w[2] * c[2][k]))
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

/// The vertex of a side with `segments` segments that vertex `k` of `n` of the grid collapses onto.
/// Every one of them is reached, because `segments <= n`.
fn snap(k: u32, n: u32, segments: u32) -> u32 {
    (2 * k * segments + n) / (2 * n)
}

impl Patch {
    fn division(&self, m: &[f64; 6], layout: &Layout) -> Division {
        let device = self.points.map(|[x, y]| [m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]]);
        let q = grid(&device);
        // Curves along u (rows of the grid) and along v (columns).
        let along_u: [_; 4] = std::array::from_fn(|j| bend_and_length([q[0][j], q[1][j], q[2][j], q[3][j]]));
        let along_v: [_; 4] = std::array::from_fn(|i| bend_and_length(q[i]));
        let max = |c: &[(f64, f64); 4]| c.iter().fold((0.0f64, 0.0f64), |a, b| (a.0.max(b.0), a.1.max(b.1)));
        let ((bend_u, len_u), (bend_v, len_v)) = (max(&along_u), max(&along_v));
        let mut nu = divisions(curve_segments(bend_u));
        let mut nv = divisions(curve_segments(bend_v));

        // The mixed term: two triangles differ from a cell of a bilinear surface by up to a quarter
        // of the cell's twist, and the twist of the patch is spread over nu * nv cells.
        let mut twist = 0.0f64;
        for i in 0..3 {
            for j in 0..3 {
                let d = |k: usize| (q[i][j][k] + q[i + 1][j + 1][k]) - (q[i + 1][j][k] + q[i][j + 1][k]);
                twist = twist.max(length(d(0), d(1)));
            }
        }
        let mut cells = 9.0 * twist / (4.0 * TWIST_TOLERANCE);
        let [c00, c01, c11, c10] = &self.colours;
        for c in 0..layout.ncomp {
            let twist = f64::from(c00[c]) + f64::from(c11[c]) - f64::from(c01[c]) - f64::from(c10[c]);
            let range = layout.comp_range(c);
            if range > 0.0 {
                cells = cells.max(twist.abs() / range / (4.0 * COLOUR_TOLERANCE));
            }
        }
        let (len_u, len_v) = ((len_u / MIN_CELL).max(1.0), (len_v / MIN_CELL).max(1.0));
        cells = cells.min(len_u * len_v);
        if f64::from(nu) * f64::from(nv) < cells {
            nu = nu.max(divisions((cells * len_u / len_v).sqrt()));
            nv = nv.max(divisions(cells / f64::from(nu)));
        }

        let side = |c: (f64, f64)| divisions(curve_segments(c.0));
        Division {
            nu,
            nv,
            bottom: side(along_u[0]).min(nu),
            top: side(along_u[3]).min(nu),
            left: side(along_v[0]).min(nv),
            right: side(along_v[3]).min(nv),
            cells: cells.min(f64::from(nu) * f64::from(nv)),
        }
    }

    /// Appends the grid of triangles. `scratch` is storage that can be reused.
    fn tessellate(&self, d: &Division, scratch: &mut [Vec<Line>; 2], mesh: &mut Mesh) {
        let p = grid(&self.points);
        let row = |j: usize| [p[0][j], p[1][j], p[2][j], p[3][j]];
        let [columns, rows] = scratch;
        lines(d.nu, d.guards_u(), columns);
        lines(d.nv, d.guards_v(), rows);
        let (last_i, last_j) = (columns.len() - 1, rows.len() - 1);

        let base = mesh.verts.len() / (mesh.ncomp + 2);
        for (j, v) in rows.iter().enumerate() {
            let curve: [Point; 4] = std::array::from_fn(|i| combine(&v.weights, &p[i]));
            for (i, u) in columns.iter().enumerate() {
                // Vertices of the sides follow the division of the side; corners belong to two
                // sides and come out the same from both.
                let on_row = |segments: u32, j: usize| {
                    let k = snap(u.k, d.nu, segments);
                    (side_point(k, segments, &row(j)), f64::from(k) / f64::from(segments), v.t)
                };
                let on_column = |segments: u32, i: usize| {
                    let k = snap(v.k, d.nv, segments);
                    (side_point(k, segments, &p[i]), u.t, f64::from(k) / f64::from(segments))
                };
                let (point, u, v) = if j == 0 {
                    on_row(d.bottom, 0)
                } else if j == last_j {
                    on_row(d.top, 3)
                } else if i == 0 {
                    on_column(d.left, 0)
                } else if i == last_i {
                    on_column(d.right, 3)
                } else {
                    (combine(&u.weights, &curve), u.t, v.t)
                };
                self.vertex(point, u, v, mesh);
            }
        }

        let stride = mesh.ncomp + 2;
        let Mesh { verts, tris, .. } = mesh;
        let position = |k: usize| verts.get(k * stride..k * stride + 2);
        // If several (u, v) map to the same place, the one with the largest v wins, and then the
        // one with the largest u: that is the order in which the cells are painted.
        for j in 0..last_j {
            for i in 0..last_i {
                let a = base + j * (last_i + 1) + i;
                let (b, c) = (a + 1, a + last_i + 1);
                for t in [[a, b, c], [b, c + 1, c]] {
                    // Collapsed triangles cover nothing.
                    let [p0, p1, p2] = t.map(position);
                    if p0 != p1 && p1 != p2 && p2 != p0 {
                        // MAX_VERTEX_FLOATS keeps the indices far below u32::MAX.
                        tris.push(t.map(|k| k as u32));
                    }
                }
            }
        }
    }

    fn vertex(&self, [x, y]: Point, u: f64, v: f64, mesh: &mut Mesh) {
        let [c00, c01, c11, c10] = &self.colours;
        mesh.verts.extend([x as f32, y as f32]);
        mesh.verts.extend((0..mesh.ncomp).map(|c| {
            let low = lerp(c00[c].into(), c10[c].into(), u);
            let high = lerp(c01[c].into(), c11[c].into(), u);
            lerp(low, high, v) as f32
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{IDENTITY, Picture, Rng, params8, xy};
    use crate::{MeshParams, decode};
    use std::collections::HashMap;

    /// The twelve points of the square x0..x0 + 3 * third, y0..y0 + 3 * third, in stream order.
    fn square(x0: u8, y0: u8, third: u8) -> Vec<[u8; 2]> {
        STREAM_ORDER[..12].iter().map(|&(i, j)| [x0 + i as u8 * third, y0 + j as u8 * third]).collect()
    }

    fn record(flag: u8, points: &[[u8; 2]], colours: &[u8]) -> Vec<u8> {
        [&[flag], points.as_flattened(), colours].concat()
    }

    fn run(p: &MeshParams, data: &[u8]) -> Mesh {
        decode(p, data, IDENTITY, &Limits::default()).unwrap()
    }

    fn random_patch(rng: &mut Rng, size: f64) -> Patch {
        let mut points: [Point; 16] = std::array::from_fn(|_| [rng.unit() * size, rng.unit() * size]);
        coons_interior(&mut points);
        Patch { points, colours: [[0.0; MAX_COMPONENTS]; 4] }
    }

    fn layout() -> impl Fn(&Patch, [f64; 6]) -> Division {
        // `division` only needs the /Decode ranges, so any valid parameters do.
        |patch, m| {
            let p = params8(6, 1);
            patch.division(&m, &crate::decode::Layout::new(&p).unwrap())
        }
    }

    const IDENTITY64: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

    #[test]
    fn coons_interior_formula() {
        // The four equations of the specification, written out.
        let mut rng = Rng(3);
        let patch = random_patch(&mut rng, 10.0);
        let p = grid(&patch.points);
        for k in 0..2 {
            let p = |i: usize, j: usize| p[i][j][k];
            let expected = [
                (
                    1,
                    1,
                    -4.0 * p(0, 0) + 6.0 * (p(0, 1) + p(1, 0)) - 2.0 * (p(0, 3) + p(3, 0))
                        + 3.0 * (p(3, 1) + p(1, 3))
                        - p(3, 3),
                ),
                (
                    1,
                    2,
                    -4.0 * p(0, 3) + 6.0 * (p(0, 2) + p(1, 3)) - 2.0 * (p(0, 0) + p(3, 3))
                        + 3.0 * (p(3, 2) + p(1, 0))
                        - p(3, 0),
                ),
                (
                    2,
                    1,
                    -4.0 * p(3, 0) + 6.0 * (p(3, 1) + p(2, 0)) - 2.0 * (p(3, 3) + p(0, 0))
                        + 3.0 * (p(0, 1) + p(2, 3))
                        - p(0, 3),
                ),
                (
                    2,
                    2,
                    -4.0 * p(3, 3) + 6.0 * (p(3, 2) + p(2, 3)) - 2.0 * (p(3, 0) + p(0, 3))
                        + 3.0 * (p(0, 2) + p(2, 0))
                        - p(0, 0),
                ),
            ];
            for (i, j, e) in expected {
                assert!((p(i, j) - e / 9.0).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn coons_interior_gives_the_coons_surface() {
        // S = SC + SD - SB, evaluated from the four boundary curves, is the tensor-product surface.
        let mut rng = Rng(11);
        for _ in 0..50 {
            let patch = random_patch(&mut rng, 100.0);
            let p = grid(&patch.points);
            let row = |j: usize| [p[0][j], p[1][j], p[2][j], p[3][j]];
            for (k, l) in (0..=8).flat_map(|k| (0..=8).map(move |l| (k, l))) {
                let (u, v) = (f64::from(k) / 8.0, f64::from(l) / 8.0);
                let (wu, wv) = (bernstein(u, 1.0 - u), bernstein(v, 1.0 - v));
                let (c1, c2) = (combine(&wu, &row(0)), combine(&wu, &row(3)));
                let (d1, d2) = (combine(&wv, &p[0]), combine(&wv, &p[3]));
                let s: Point = combine(&wu, &std::array::from_fn(|i| combine(&wv, &p[i])));
                for a in 0..2 {
                    let sc = (1.0 - v) * c1[a] + v * c2[a];
                    let sd = (1.0 - u) * d1[a] + u * d2[a];
                    let sb = (1.0 - v) * ((1.0 - u) * p[0][0][a] + u * p[3][0][a])
                        + v * ((1.0 - u) * p[0][3][a] + u * p[3][3][a]);
                    assert!((s[a] - (sc + sd - sb)).abs() < 1e-9);
                }
            }
        }
    }

    #[test]
    fn square_patch_is_bilinear() {
        // 120 x 120 pixels at (10, 20). Corner colours in the order (0,0), (0,1), (1,1), (1,0).
        let colours = [0u8, 255, 0, 255, 255, 51, 0, 0];
        let inner = [[50, 60], [50, 100], [90, 100], [90, 60]];
        for kind in [6, 7] {
            let mut points = square(10, 20, 40);
            if kind == 7 {
                points.extend(inner);
            }
            let mesh = run(&params8(kind, 2), &record(0, &points, &colours));
            let p = Picture::new(&mesh, IDENTITY, 0, 0, 150, 160);
            assert_eq!(p.painted(), 120 * 120);
            for y in 0..120 {
                for x in 0..120 {
                    let (u, v) = ((x as f32 + 0.5) / 120.0, (y as f32 + 0.5) / 120.0);
                    let c = p.at(10 + x, 20 + y).unwrap();
                    // Component 0 is u(1-v)·0 + ... with c = 0, 0, 1, 0; component 1 is 1, 1, 0.2, 0.
                    let expected = [u * v, (1.0 - u) + u * v * 0.2];
                    for (a, b) in c.iter().zip(expected) {
                        assert!((a - b).abs() < 1.01 / 512.0, "({x}, {y}): {a} {b}");
                    }
                }
            }
        }
    }

    #[test]
    fn planar_colours_and_straight_sides_need_two_triangles() {
        let mesh = run(&params8(6, 1), &record(0, &square(0, 0, 80), &[0, 0, 255, 255]));
        assert_eq!(mesh.tris, [[0, 1, 2], [1, 3, 2]]);
        assert_eq!(mesh.verts, [0.0, 0.0, 0.0, 240.0, 0.0, 1.0, 0.0, 240.0, 0.0, 240.0, 240.0, 1.0]);
    }

    /// Tables 85 and 86: which points and colours of the previous patch (numbered from 1) are the
    /// implicit x1..x4 and c1, c2 of the next one.
    const IMPLICIT: [([usize; 4], [usize; 2]); 3] =
        [([4, 5, 6, 7], [2, 3]), ([7, 8, 9, 10], [3, 4]), ([10, 11, 12, 1], [4, 1])];

    #[test]
    fn edge_flags_match_explicit_patches() {
        let mut rng = Rng(21);
        for kind in [6u8, 7] {
            let total = if kind == 6 { 12 } else { 16 };
            for _ in 0..30 {
                let mut short = Vec::new();
                let mut explicit = Vec::new();
                let mut previous: Option<(Vec<[u8; 2]>, Vec<u8>)> = None;
                for _ in 0..12 {
                    let mut points: Vec<[u8; 2]> =
                        (0..total).map(|_| [rng.next() as u8, (rng.next() >> 9) as u8]).collect();
                    let mut colours: Vec<u8> = (0..4).map(|_| rng.next() as u8).collect();
                    let mut flag = 0;
                    if let Some((old_points, old_colours)) = &previous {
                        flag = rng.below(4) as usize;
                        if flag > 0 {
                            let (p, c) = IMPLICIT[flag - 1];
                            points.splice(..4, p.map(|k| old_points[k - 1]));
                            colours.splice(..2, c.map(|k| old_colours[k - 1]));
                        }
                    }
                    let (p, c) = if flag == 0 { (0, 0) } else { (4, 2) };
                    // The bits of the flag above the second one do not count.
                    short.extend(record(flag as u8 | 0xA4, &points[p..], &colours[c..]));
                    explicit.extend(record(0, &points, &colours));
                    previous = Some((points, colours));
                }
                let (a, b) = (run(&params8(kind, 1), &short), run(&params8(kind, 1), &explicit));
                assert!(!a.tris.is_empty());
                assert_eq!(a.tris, b.tris);
                assert_eq!(a.verts, b.verts);
            }
        }
    }

    #[test]
    fn first_patch_with_a_flag_and_truncated_data() {
        let p = params8(6, 1);
        let one = record(0, &square(0, 0, 20), &[1, 2, 3, 4]);
        let two = record(1, &square(60, 60, 20)[4..], &[5, 6]);
        let reference = run(&p, &one);
        for flag in 1..4 {
            let mut data = one.clone();
            data[0] = flag;
            assert_eq!(run(&p, &data).verts, reference.verts);
        }
        let both = [&one[..], &two[..]].concat();
        assert!(run(&p, &both).tris.len() > reference.tris.len());
        for len in 0..both.len() {
            let mesh = run(&p, &both[..len]);
            let expected = if len < one.len() { 0 } else { reference.tris.len() };
            assert_eq!(mesh.tris.len(), expected, "{len} bytes");
        }
    }

    #[test]
    fn patches_are_padded_to_a_byte() {
        // 2 + 12 * 2 * 4 + 4 * 1 = 102 bits, padded to 104.
        let p =
            MeshParams { bits_per_flag: 2, bits_per_coordinate: 4, bits_per_component: 1, ..params8(6, 1) };
        let mut w = crate::testutil::BitWriter::default();
        for _ in 0..2 {
            w.put(2, 0);
            for [x, y] in square(0, 0, 5) {
                w.put(4, x.into());
                w.put(4, y.into());
            }
            w.put(4, 0b0011);
            w.put(2, 0b11);
        }
        assert_eq!(w.bytes.len(), 26);
        let mesh = run(&p, &w.bytes);
        assert_eq!(mesh.tris.len(), 4);
        assert_eq!(mesh.verts[..12], mesh.verts[12..]);
        assert_eq!(mesh.verts[..6], [0.0, 0.0, 0.0, 255.0, 0.0, 1.0]);
    }

    #[test]
    fn boundary_is_accurate() {
        let division = layout();
        let mut rng = Rng(77);
        for size in [3.0, 40.0, 700.0] {
            for _ in 0..40 {
                let patch = random_patch(&mut rng, size);
                let n = division(&patch, IDENTITY64).left;
                let side = grid(&patch.points)[0];
                for k in 0..n {
                    let (a, b) = (side_point(k, n, &side), side_point(k + 1, n, &side));
                    for step in 1..16 {
                        let c = side_point(16 * k + step, 16 * n, &side);
                        let f = f64::from(step) / 16.0;
                        let off = f64::hypot(lerp(a[0], b[0], f) - c[0], lerp(a[1], b[1], f) - c[1]);
                        assert!(off <= CURVE_TOLERANCE + 1e-9, "{off}");
                    }
                }
            }
        }
        // The density follows the size in device space, up to the cap.
        let patch = random_patch(&mut rng, 100.0);
        let cells = |s: f64| division(&patch, [s, 0.0, 0.0, s, 0.0, 0.0]).triangles();
        assert!(cells(0.0) == 2 && cells(0.1) < cells(1.0) && cells(1.0) < cells(10.0));
        assert_eq!(cells(1e30), 2 * u64::from(MAX_DIVISIONS).pow(2));
        assert_eq!(cells(f64::NAN), 2);
        assert!(cells(f64::INFINITY) <= 2 * u64::from(MAX_DIVISIONS).pow(2));
    }

    #[test]
    fn shared_sides_have_no_cracks() {
        let division = layout();
        let mut rng = Rng(42);
        for round in 0..200 {
            // The left side of `b` is a side of `a`, on odd rounds backwards, and everything else in
            // `b` is much larger, so that the two grids have nothing to do with each other.
            let a = random_patch(&mut rng, 30.0);
            let mut b = random_patch(&mut rng, 900.0);
            let shared: [Point; 4] = std::array::from_fn(|k| a.points[3 + k]);
            for k in 0..4 {
                b.points[k] = shared[if round % 2 == 0 { k } else { 3 - k }];
            }
            coons_interior(&mut b.points);
            let (da, db) = (division(&a, IDENTITY64), division(&b, IDENTITY64));
            for scale in [1.0, 0.5, 0.01] {
                let (da, db) = (da.scaled(scale), db.scaled(scale));
                assert_eq!(da.top, db.left);
                let mut mesh = Mesh { ncomp: 1, ..Mesh::default() };
                let mut scratch = Default::default();
                a.tessellate(&da, &mut scratch, &mut mesh);
                b.tessellate(&db, &mut scratch, &mut mesh);
                // Every segment of the shared side is a side of exactly two triangles.
                let mut uses: HashMap<[[u32; 2]; 2], u32> = HashMap::new();
                for t in &mesh.tris {
                    let p = t.map(|i| xy(&mesh, i).map(f32::to_bits));
                    for k in 0..3 {
                        let mut edge = [p[k], p[(k + 1) % 3]];
                        edge.sort();
                        *uses.entry(edge).or_default() += 1;
                    }
                }
                for k in 0..da.top {
                    let mut edge =
                        [k, k + 1].map(|k| side_point(k, da.top, &shared).map(|c| (c as f32).to_bits()));
                    edge.sort();
                    assert_eq!(uses.get(&edge), Some(&2), "round {round}, scale {scale}, segment {k}");
                }
            }
        }
    }

    #[test]
    fn grids_are_topologically_closed() {
        // Whatever the four sides are divided into, the grid is a disc whose boundary is the sides.
        let mut rng = Rng(8);
        let patch = random_patch(&mut rng, 300.0);
        for _ in 0..300 {
            let (nu, nv) = (1 + rng.below(12) as u32, 1 + rng.below(12) as u32);
            let mut part = |n: u32| 1 + rng.below(n.into()) as u32;
            let (bottom, top, left, right) = (part(nu), part(nu), part(nv), part(nv));
            let cells = rng.unit() * f64::from(nu * nv);
            let d = Division { nu, nv, bottom, top, left, right, cells };
            let mut mesh = Mesh { ncomp: 1, ..Mesh::default() };
            patch.tessellate(&d, &mut Default::default(), &mut mesh);
            let mut balance: HashMap<[[u32; 2]; 2], i32> = HashMap::new();
            for t in &mesh.tris {
                let p = t.map(|i| xy(&mesh, i).map(f32::to_bits));
                for k in 0..3 {
                    let (a, b) = (p[k], p[(k + 1) % 3]);
                    let (key, sign) = if a < b { ([a, b], 1) } else { ([b, a], -1) };
                    *balance.entry(key).or_default() += sign;
                }
            }
            // Inner edges are walked once in each direction, the ones of the boundary only once.
            assert!(balance.values().all(|b| b.abs() <= 1));
            let boundary = balance.values().filter(|&&b| b != 0).count() as u32;
            assert_eq!(boundary, d.bottom + d.top + d.left + d.right, "{d:?}");
        }
    }

    #[test]
    fn folds_show_the_largest_v() {
        // x = 200 u; y = 3 (v (1-v)² + v² (1-v)) * 200 = 600 v (1-v) goes up to 150 and comes back.
        let ys = [0.0, 200.0, 200.0, 0.0];
        let mut points = [[0.0; 2]; 16];
        for (p, &(i, j)) in points.iter_mut().zip(&STREAM_ORDER) {
            *p = [200.0 / 3.0 * i as f64, ys[j]];
        }
        // The colour is v.
        let colours = [0.0, 1.0, 1.0, 0.0].map(|c| [c; MAX_COMPONENTS]);
        let patch = Patch { points, colours };
        let mut mesh = Mesh { ncomp: 1, ..Mesh::default() };
        patch.tessellate(&layout()(&patch, IDENTITY64), &mut Default::default(), &mut mesh);
        let p = Picture::new(&mesh, IDENTITY, 0, 0, 200, 200);
        assert!((149 * 200..=150 * 200).contains(&p.painted()));
        for y in 0..149 {
            let v = 0.5 + (0.25 - (y as f32 + 0.5) / 600.0).sqrt();
            let c = p.at(100, y).unwrap()[0];
            // Near the top of the fold a small error in y is a large one in v.
            let slope = 600.0 * (2.0 * v - 1.0);
            assert!(c > 0.5 && (c - v).abs() < 0.3 / slope + 1e-3, "row {y}: {c} {v}");
        }
    }

    #[test]
    fn degenerate_patches() {
        let p = params8(6, 1);
        // Everything on one point: nothing to paint.
        assert!(run(&p, &record(0, &[[9, 9]; 12], &[0, 80, 160, 240])).tris.is_empty());
        // One side collapsed to a point: a triangle, painted whole.
        let mut points = square(0, 0, 30);
        for k in [9, 10, 11, 0] {
            points[k] = [45, 0];
        }
        points[1] = [30, 30];
        points[2] = [15, 60];
        points[7] = [75, 60];
        points[8] = [60, 30];
        let mesh = run(&p, &record(0, &points, &[0, 255, 0, 255]));
        let picture = Picture::new(&mesh, IDENTITY, 0, 0, 90, 90);
        assert_eq!(picture.painted(), 90 * 90 / 2);
    }

    #[test]
    fn limits_make_the_tessellation_coarser() {
        // 100 patches with twisted colours and a curved side, magnified a thousand times.
        let p = params8(6, 1);
        let mut points = square(0, 0, 60);
        points[1] = [90, 60];
        let one = record(0, &points, &[0, 255, 0, 255]);
        let data = one.repeat(100);
        let m = [1000.0, 0.0, 0.0, 1000.0, 0.0, 0.0];
        let count = |max_triangles: usize| {
            let mesh = decode(&p, &data, m, &Limits { max_triangles }).unwrap();
            assert!(mesh.tris.len() <= max_triangles);
            mesh.tris.len()
        };
        let full = count(8_000_000);
        assert!(full as u64 > TARGET_TRIANGLES / 4 && full as u64 <= TARGET_TRIANGLES);
        assert!(count(50_000) > 10_000);
        // Two triangles for each patch is the least; from there on patches are dropped.
        assert_eq!(count(200), 200);
        assert_eq!(count(77), 76);
        assert_eq!(count(1), 0);
        assert_eq!(count(0), 0);
    }
}
