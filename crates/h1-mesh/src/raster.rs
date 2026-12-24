//! Rasterisation of a triangle mesh into raw colour values.
//!
//! Triangles are scan-converted row by row: on each row the crossing of an edge is a function of the
//! edge's two end points and the row alone, computed from the upper end point to the lower one. Two
//! triangles that share an edge therefore get the very same crossing, so there can be neither gaps
//! nor double hits between them because of rounding. Colours are interpolated along the edges
//! and then along the row, which equals barycentric interpolation but needs no division by the area
//! and never leaves the range of the vertices, however thin the triangle is.
//!
//! The mesh is painted backwards, from the last triangle to the first, and only where nothing has
//! been painted yet. The result is that of painting in order, but each pixel is written once: a
//! file with thousands of triangles that cover the page cannot make the cost explode. What is left,
//! looking for free pixels on every row of every triangle, is bounded by [`BASE_WORK`].

use std::sync::Mutex;

use crate::{Each, Mesh, in_order};

/// Triangles with a vertex farther than this from the origin of device space are skipped: beyond
/// it a pixel is too close to the resolution of `f64` for the coverage to mean anything.
const MAX_COORDINATE: f64 = 1e12;

/// Rows of triangles that a call may visit, in addition to four per pixel of the canvas. Only a mesh
/// that paints over itself hundreds of times gets there, and what it loses are its first triangles,
/// the ones that the rest cover.
const BASE_WORK: usize = 1 << 27;
/// The share of it that each row of a small canvas has: a picture painted in many pieces must not
/// take many times the work of one painted whole.
const ROW_WORK: usize = 1 << 18;

/// Triangles, or cells of a row of a lattice, whose bounds are kept together.
const GROUP: usize = 32;
/// Groups whose bounds are worked out in one go.
const GROUP_BLOCK: usize = 1 << 11;

/// Rasterises the mesh into `out`, a buffer of `width × height × ncomp` floats that covers the
/// device rectangle whose top-left pixel is (x0, y0); `mask` (`width × height` bytes) is set to 1
/// for every pixel written and left untouched elsewhere. Triangles are painted in order, later
/// ones over earlier ones. A pixel belongs to a triangle when its centre (x + 0.5, y + 0.5) is
/// inside it, with a consistent tie rule on shared edges so that adjacent triangles neither
/// leave gaps nor paint a pixel twice. Colour values are interpolated linearly (barycentric).
///
/// `to_device` is as in [`crate::decode`]. If `out` or `mask` are too short, only the rows that fit
/// in both are painted. Triangles with a coordinate that is not finite or that is absurdly far away
/// (more than 1e12 pixels), or with an index out of range, are skipped. The work is bounded: in a
/// mesh of many large triangles on top of each other (over a hundred million rows of pixels in all)
/// the first triangles, the ones at the bottom, may be left out.
#[allow(clippy::too_many_arguments)]
pub fn rasterize(
    mesh: &Mesh,
    to_device: [f32; 6],
    x0: i32,
    y0: i32,
    width: usize,
    height: usize,
    out: &mut [f32],
    mask: &mut [u8],
) {
    Placed::new(&in_order, mesh, to_device).rasterize(x0, y0, width, height, out, mask);
}

/// A mesh with its place on the device worked out, to be rasterised in pieces, which can be painted
/// on several threads and are just what they would be in the whole.
pub struct Placed<'a> {
    mesh: &'a Mesh,
    m: [f64; 6],
    /// Floats per vertex; 0 if the mesh cannot be painted.
    stride: usize,
    groups: Vec<Bounds>,
}

/// What the corners of a group of triangles that can be painted take up on the device.
#[derive(Clone, Copy)]
struct Bounds {
    min: [f64; 2],
    max: [f64; 2],
}

const NOTHING: Bounds = Bounds { min: [f64::INFINITY; 2], max: [f64::NEG_INFINITY; 2] };

impl<'a> Placed<'a> {
    pub fn new(each: Each, mesh: &'a Mesh, to_device: [f32; 6]) -> Self {
        let stride = if mesh.ncomp == 0 { 0 } else { mesh.ncomp.checked_add(2).unwrap_or(0) };
        let mut placed = Placed { mesh, m: to_device.map(f64::from), stride, groups: Vec::new() };
        if stride == 0 {
            return placed;
        }
        let mut groups = vec![NOTHING; placed.group_count()];
        {
            let blocks: Vec<_> = groups.chunks_mut(GROUP_BLOCK).map(Mutex::new).collect();
            each(blocks.len(), &|b| {
                let Ok(mut block) = blocks[b].lock() else { return };
                for (i, bounds) in block.iter_mut().enumerate() {
                    *bounds = placed.bounds(b * GROUP_BLOCK + i);
                }
            });
        }
        placed.groups = groups;
        placed
    }

    /// The part of the device that holds everything the mesh paints: left, top, right and bottom,
    /// or `None` if it paints nothing.
    pub fn extent(&self) -> Option<[f64; 4]> {
        let all = self.groups.iter().fold(NOTHING, |a, b| Bounds {
            min: [a.min[0].min(b.min[0]), a.min[1].min(b.min[1])],
            max: [a.max[0].max(b.max[0]), a.max[1].max(b.max[1])],
        });
        (all.min[0] <= all.max[0]).then_some([all.min[0], all.min[1], all.max[0], all.max[1]])
    }

    /// Cells of a lattice in a row, and groups they make.
    fn lattice_row(&self) -> (usize, usize) {
        let cells = self.mesh.per_row - 1;
        (cells, cells.div_ceil(GROUP))
    }

    fn group_count(&self) -> usize {
        if self.mesh.per_row < 2 {
            return self.mesh.tris.len().div_ceil(GROUP);
        }
        self.mesh.vertices().div_ceil(self.mesh.per_row).saturating_sub(1) * self.lattice_row().1
    }

    /// Of a group of a lattice: the vertex at the start of its first cell and how many cells it has.
    fn cells(&self, group: usize) -> (usize, usize) {
        let (cells, groups) = self.lattice_row();
        let (row, at) = (group / groups, group % groups * GROUP);
        let first = row * self.mesh.per_row + at;
        // The last row may be short of vertices: a cell needs the one below and to the right.
        let below = self.mesh.vertices().saturating_sub(first + self.mesh.per_row + 1);
        (first, below.min(cells - at).min(GROUP))
    }

    fn triangles(&self, group: usize) -> &'a [[u32; 3]] {
        let tris = &self.mesh.tris;
        &tris[(group * GROUP).min(tris.len())..((group + 1) * GROUP).min(tris.len())]
    }

    /// Where a vertex falls, if it exists and is somewhere usable.
    #[inline(always)]
    fn corner(&self, i: usize) -> Option<Corner> {
        let at = i.checked_mul(self.stride)?;
        let &[x, y] = self.mesh.verts.get(at..at + self.stride)?.first_chunk()?;
        let (x, y, m) = (f64::from(x), f64::from(y), &self.m);
        let (x, y) = (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]);
        (x.abs() <= MAX_COORDINATE && y.abs() <= MAX_COORDINATE).then_some(Corner { x, y, colour: at + 2 })
    }

    fn bounds(&self, group: usize) -> Bounds {
        let mut b = NOTHING;
        let mut add = |i: usize| {
            if let Some(c) = self.corner(i) {
                b.min = [b.min[0].min(c.x), b.min[1].min(c.y)];
                b.max = [b.max[0].max(c.x), b.max[1].max(c.y)];
            }
        };
        if self.mesh.per_row >= 2 {
            let (first, n) = self.cells(group);
            if n > 0 {
                (first..=first + n).for_each(|i| {
                    add(i);
                    add(i + self.mesh.per_row);
                });
            }
        } else {
            self.triangles(group).iter().flatten().for_each(|&i| add(usize::try_from(i).unwrap_or(usize::MAX)));
        }
        b
    }

    /// See [`rasterize`].
    pub fn rasterize(&self, x0: i32, y0: i32, width: usize, height: usize, out: &mut [f32], mask: &mut [u8]) {
        let Some(row_len) = self.mesh.ncomp.checked_mul(width) else { return };
        if row_len == 0 {
            return;
        }
        let height = height.min(out.len() / row_len).min(mask.len() / width);
        if height == 0 {
            return;
        }
        let canvas = Canvas {
            width,
            x0: i64::from(x0),
            y0: i64::from(y0),
            out,
            mask,
            words: width.div_ceil(64),
            painted: vec![0; width.div_ceil(64) * height],
            free: vec![width; height],
            open: 0..height,
            work: width.saturating_mul(height).saturating_mul(4).saturating_add(height.saturating_mul(ROW_WORK).min(BASE_WORK)),
        };
        // A constant number of components lets the compiler specialise the inner loops.
        match self.mesh.ncomp {
            1 => self.paint(canvas, 1),
            3 => self.paint(canvas, 3),
            4 => self.paint(canvas, 4),
            n => self.paint(canvas, n),
        }
    }

    #[inline(always)]
    fn paint(&self, mut canvas: Canvas, n: usize) {
        let verts = &self.mesh.verts[..];
        let per_row = self.mesh.per_row;
        for (group, bounds) in self.groups.iter().enumerate().rev() {
            if canvas.open.is_empty() || canvas.work == 0 {
                break;
            }
            if !canvas.has_room(bounds) {
                continue;
            }
            if per_row < 2 {
                for tri in self.triangles(group).iter().rev() {
                    let [Some(a), Some(b), Some(c)] = tri.map(|i| self.corner(usize::try_from(i).ok()?)) else { continue };
                    canvas.triangle(verts, a, b, c, n);
                }
                continue;
            }
            let (first, cells) = self.cells(group);
            if cells == 0 {
                continue;
            }
            // The right side of a cell is the left one of the cell painted before.
            let side = |k: usize| [self.corner(first + k), self.corner(first + k + per_row)];
            let mut right = side(cells);
            for k in (0..cells).rev() {
                let left = side(k);
                if let (Some(b), Some(c)) = (right[0], left[1]) {
                    if let Some(d) = right[1] {
                        canvas.triangle(verts, b, c, d, n);
                    }
                    if let Some(a) = left[0] {
                        canvas.triangle(verts, a, b, c, n);
                    }
                }
                right = left;
            }
        }
    }
}

/// A vertex in device space; `colour` is where its colour values start in `Mesh::verts`.
#[derive(Clone, Copy)]
struct Corner {
    x: f64,
    y: f64,
    colour: usize,
}

/// An edge that goes down the page.
#[derive(Clone, Copy)]
struct Edge {
    from: Corner,
    to: Corner,
    /// 1 / (to.y - from.y).
    inverse: f64,
}

/// Where an edge crosses the centre line of a row.
#[derive(Clone, Copy)]
struct Crossing {
    x: f64,
    /// Fraction of the edge, from 0 to 1.
    s: f64,
    from: usize,
    to: usize,
}

impl Edge {
    fn new(from: Corner, to: Corner) -> Self {
        Edge { from, to, inverse: 1.0 / (to.y - from.y) }
    }

    /// `y` must be in `from.y .. to.y`.
    #[inline]
    fn crossing(&self, y: f64) -> Crossing {
        let s = ((y - self.from.y) * self.inverse).min(1.0);
        let x = self.from.x + (self.to.x - self.from.x) * s;
        Crossing { x, s, from: self.from.colour, to: self.to.colour }
    }
}

impl Crossing {
    /// Value of colour component `c` at the crossing.
    #[inline]
    fn value(&self, verts: &[f32], c: usize) -> f64 {
        let at = |k: usize| verts.get(k + c).map_or(0.0, |&v| f64::from(v));
        let from = at(self.from);
        from + (at(self.to) - from) * self.s
    }
}

struct Canvas<'a> {
    width: usize,
    x0: i64,
    y0: i64,
    out: &'a mut [f32],
    mask: &'a mut [u8],
    /// Words of `painted` per row.
    words: usize,
    /// One bit per pixel, the lowest one first: already painted by a later triangle.
    painted: Vec<u64>,
    /// Pixels not painted yet, per row.
    free: Vec<usize>,
    /// The rows outside this range have no free pixels.
    open: std::ops::Range<usize>,
    /// Rows that may still be visited.
    work: usize,
}

/// The first pixel in `range` whose centre is at `v` or after it, or the end of the range. The range
/// must not be decreasing. Same as `(v - 0.5).ceil()`, but that is a function call on baseline x86-64.
#[inline(always)]
fn first_centre(v: f64, range: std::ops::Range<i64>) -> i64 {
    let v = (v - 0.5).max(range.start as f64).min(range.end as f64);
    let whole = v as i64;
    whole + i64::from((whole as f64) < v)
}

impl Canvas<'_> {
    /// The first row (relative to the canvas) whose centre is at `y` or below, within the open rows.
    #[inline(always)]
    fn row(&self, y: f64) -> usize {
        let open = self.y0 + self.open.start as i64..self.y0 + self.open.end as i64;
        (first_centre(y, open) - self.y0) as usize
    }

    /// The first column whose centre is at `x` or to its right.
    #[inline(always)]
    fn column(&self, x: f64) -> usize {
        (first_centre(x, self.x0..self.x0 + self.width as i64) - self.x0) as usize
    }

    /// Whether something within these bounds may be left to paint.
    #[inline]
    fn has_room(&self, b: &Bounds) -> bool {
        let rows = self.row(b.min[1])..self.row(b.max[1]);
        if rows.is_empty() {
            return false;
        }
        let (start, end) = (self.column(b.min[0]), self.column(b.max[0]));
        if start >= end {
            return false;
        }
        if rows.len() > 16 {
            return true;
        }
        let (first, last) = (start / 64, (end - 1) / 64);
        rows.into_iter().any(|row| {
            let words = &self.painted[row * self.words + first..=row * self.words + last];
            self.free[row] > 0
                && words.iter().enumerate().any(|(i, w)| {
                    let mut free = !w;
                    if i == 0 {
                        free &= u64::MAX << (start % 64);
                    }
                    if first + i == last {
                        free &= u64::MAX >> (63 - (end - 1) % 64);
                    }
                    free != 0
                })
        })
    }

    /// Paints a triangle where nothing has been painted. The coordinates are finite, and `n` is
    /// the number of colour values per vertex.
    #[inline(always)]
    fn triangle(&mut self, verts: &[f32], mut a: Corner, mut b: Corner, mut c: Corner, n: usize) {
        if a.y > b.y {
            (a, b) = (b, a);
        }
        if b.y > c.y {
            (b, c) = (c, b);
        }
        if a.y > b.y {
            (a, b) = (b, a);
        }
        let (first, middle, last) = (self.row(a.y), self.row(b.y), self.row(c.y));
        if first >= last {
            return;
        }
        let (start, end) = (self.column(a.x.min(b.x).min(c.x)), self.column(a.x.max(b.x).max(c.x)));
        if start >= end {
            return;
        }
        // Wide rows take a little longer to search for free pixels.
        self.work = self.work.saturating_sub((last - first) * (1 + (end - start) / 512));
        let long = Edge::new(a, c);
        self.rows(verts, first..middle, long, Edge::new(a, b), n);
        self.rows(verts, middle..last, long, Edge::new(b, c), n);
        while !self.open.is_empty() && self.free[self.open.start] == 0 {
            self.open.start += 1;
        }
        while !self.open.is_empty() && self.free[self.open.end - 1] == 0 {
            self.open.end -= 1;
        }
    }

    /// Paints the rows between two edges, both of which cross all of them.
    #[inline(always)]
    fn rows(&mut self, verts: &[f32], rows: std::ops::Range<usize>, e: Edge, f: Edge, n: usize) {
        for row in rows {
            if self.free[row] == 0 {
                continue;
            }
            let y = (self.y0 + row as i64) as f64 + 0.5;
            let (mut left, mut right) = (e.crossing(y), f.crossing(y));
            if left.x > right.x {
                (left, right) = (right, left);
            }
            let (mut at, end) = (self.column(left.x), self.column(right.x));
            while at < end {
                let Some(run) = self.take_free_run(row, at, end) else { break };
                at = run.end;
                self.paint(verts, row, run, &left, &right, n);
            }
        }
    }

    /// Finds the first run of free pixels in `at..end` and marks it as painted.
    #[inline]
    fn take_free_run(&mut self, row: usize, mut at: usize, end: usize) -> Option<std::ops::Range<usize>> {
        let words = &mut self.painted[row * self.words..(row + 1) * self.words];
        let start = loop {
            if at >= end {
                return None;
            }
            let free = !words[at / 64] >> (at % 64);
            if free != 0 {
                break at + free.trailing_zeros() as usize;
            }
            at = (at / 64 + 1) * 64;
        };
        if start >= end {
            return None;
        }
        let mut stop = start;
        while stop < end {
            let bit = stop % 64;
            let len = ((words[stop / 64] >> bit).trailing_zeros() as usize).min(64 - bit).min(end - stop);
            if len == 0 {
                break;
            }
            words[stop / 64] |= (u64::MAX >> (64 - len)) << bit;
            stop += len;
        }
        self.free[row] -= stop - start;
        Some(start..stop)
    }

    #[inline(always)]
    fn paint(
        &mut self,
        verts: &[f32],
        row: usize,
        run: std::ops::Range<usize>,
        left: &Crossing,
        right: &Crossing,
        n: usize,
    ) {
        let base = row * self.width;
        self.mask[base + run.start..base + run.end].fill(1);
        let pixels = &mut self.out[(base + run.start) * n..(base + run.end) * n];
        // There is a pixel centre in left.x .. right.x, so the difference cannot be zero, nor so
        // small that its inverse overflows.
        let inverse = 1.0 / (right.x - left.x);
        let t = ((self.x0 + run.start as i64) as f64 + 0.5 - left.x) * inverse;
        for c in 0..n {
            let (l, r) = (left.value(verts, c), right.value(verts, c));
            let start = (l + (r - l) * t) as f32;
            let step = ((r - l) * inverse) as f32;
            let (low, high) = (l.min(r) as f32, l.max(r) as f32);
            for (i, pixel) in pixels.chunks_exact_mut(n).enumerate() {
                // `max` and `min` instead of `clamp`, which panics on NaN.
                pixel[c] = (start + i as f32 * step).max(low).min(high);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{IDENTITY, Picture, Rng, triangles};

    /// A mesh with one colour value per vertex.
    fn grey(verts: &[[f32; 3]], tris: &[[u32; 3]]) -> Mesh {
        Mesh { ncomp: 1, verts: verts.concat(), tris: tris.to_vec(), per_row: 0 }
    }

    fn only(mesh: &Mesh, k: usize) -> Mesh {
        Mesh { tris: vec![mesh.tris[k]], ..mesh.clone() }
    }

    /// How many triangles cover each pixel, painting them one at a time.
    fn hits(mesh: &Mesh, w: usize, h: usize) -> Vec<u32> {
        let mut hits = vec![0; w * h];
        for k in 0..mesh.tris.len() {
            for (n, m) in hits.iter_mut().zip(Picture::new(&only(mesh, k), IDENTITY, 0, 0, w, h).mask) {
                *n += u32::from(m);
            }
        }
        hits
    }

    #[test]
    fn rectangle_of_two_triangles() {
        // Three components, each one a plane.
        let plane = |x: f32, y: f32| [x / 40.0, y / 30.0, 0.25 + x / 80.0 - y / 120.0];
        let corners = [[0.0, 0.0], [40.0, 0.0], [40.0, 30.0], [0.0, 30.0]];
        let mut verts = Vec::new();
        for [x, y] in corners {
            verts.extend([x, y]);
            verts.extend(plane(x, y));
        }
        for tris in [vec![[0, 1, 2], [0, 2, 3]], vec![[3, 1, 0], [1, 3, 2]]] {
            let mesh = Mesh { ncomp: 3, verts: verts.clone(), tris, per_row: 0 };
            assert!(hits(&mesh, 40, 30).iter().all(|&n| n == 1));
            let p = Picture::new(&mesh, IDENTITY, 0, 0, 40, 30);
            for y in 0..30 {
                for x in 0..40 {
                    let expected = plane(x as f32 + 0.5, y as f32 + 0.5);
                    for (a, b) in p.at(x, y).unwrap().iter().zip(expected) {
                        assert!((a - b).abs() < 1e-6, "({x}, {y}): {a} {b}");
                    }
                }
            }
            // Nothing outside the rectangle.
            let p = Picture::new(&mesh, IDENTITY, -5, -7, 60, 50);
            assert_eq!(p.painted(), 40 * 30);
            assert!(p.at(4, 7).is_none() && p.at(5, 6).is_none());
            assert!(p.at(5, 7).is_some() && p.at(44, 36).is_some());
            assert!(p.at(45, 36).is_none() && p.at(44, 37).is_none());
        }
    }

    #[test]
    fn matrix_and_pixel_centres() {
        // Flipped page at twice the size: the square 10..20 x 10..20 lands on 20..40 x 60..80.
        let mesh = grey(
            &[[10.0, 10.0, 0.0], [20.0, 10.0, 0.0], [20.0, 20.0, 1.0], [10.0, 20.0, 1.0]],
            &[[0, 1, 2], [0, 2, 3]],
        );
        let p = Picture::new(&mesh, [2.0, 0.0, 0.0, -2.0, 0.0, 100.0], 0, 0, 100, 100);
        assert_eq!(p.painted(), 400);
        assert!(p.at(20, 60).is_some() && p.at(39, 79).is_some());
        assert!((p.at(30, 60).unwrap()[0] - 0.975).abs() < 1e-6);
        assert!((p.at(30, 79).unwrap()[0] - 0.025).abs() < 1e-6);

        // Centres exactly on the left and top sides belong; those on the right and bottom do not.
        let mesh = grey(
            &[[0.5, 0.5, 0.0], [2.5, 0.5, 0.0], [2.5, 2.5, 0.0], [0.5, 2.5, 0.0]],
            &[[0, 1, 2], [0, 2, 3]],
        );
        let p = Picture::new(&mesh, IDENTITY, 0, 0, 5, 5);
        assert_eq!(p.painted(), 4);
        assert!(p.at(0, 0).is_some() && p.at(1, 1).is_some());
    }

    #[test]
    fn fans_are_watertight() {
        let mut rng = Rng(0x1234_5678);
        let mut checked = 0;
        for round in 0..400 {
            // On odd rounds the vertices sit on pixel centres, to provoke ties.
            let place = |v: f64| if round % 2 == 1 { v.floor() + 0.5 } else { v };
            let (w, h) = (90, 80);
            let mut angles: Vec<f64> = (0..3 + rng.below(30)).map(|_| rng.unit()).collect();
            angles.extend([0.0, 0.3, 0.6]);
            angles.sort_by(f64::total_cmp);
            let mut verts = vec![[place(45.0 + rng.unit()) as f32, place(40.0 + rng.unit()) as f32, 0.0]];
            for a in &angles {
                let (sin, cos) = (a * std::f64::consts::TAU).sin_cos();
                let r = 25.0 + 10.0 * rng.unit();
                verts.push([place(45.0 + r * cos) as f32, place(40.0 + r * sin) as f32, 1.0]);
            }
            let n = angles.len() as u32;
            let tris: Vec<[u32; 3]> = (0..n).map(|k| [0, 1 + k, 1 + (k + 1) % n]).collect();
            let mesh = grey(&verts, &tris);
            // Moving the vertices may fold the fan over itself; then nothing can be said.
            let area = |t: &[u32; 3]| {
                let [a, b, c] = t.map(|i| verts[i as usize].map(f64::from));
                (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
            };
            if tris.iter().any(|t| area(t) < 0.0) {
                continue;
            }
            let flat = tris.iter().any(|t| area(t) == 0.0);
            checked += u32::from(!flat);

            // Reference: the crossing number of the outline (its vertices go around the centre).
            let ring = &verts[1..];
            for (i, hits) in hits(&mesh, w, h).into_iter().enumerate() {
                let (x, y) = ((i % w) as f64 + 0.5, (i / w) as f64 + 0.5);
                let (mut inside, mut margin) = (false, f64::MAX);
                for k in 0..ring.len() {
                    let ([ax, ay, _], [bx, by, _]) = (ring[k], ring[(k + 1) % ring.len()]);
                    let (ax, ay, bx, by) = (f64::from(ax), f64::from(ay), f64::from(bx), f64::from(by));
                    if (ay <= y) != (by <= y) {
                        let cross = ax + (y - ay) / (by - ay) * (bx - ax);
                        inside ^= cross <= x;
                        margin = margin.min((cross - x).abs());
                    }
                }
                if flat {
                    // Two sides on the same line but with different ends: their crossings are
                    // rounded differently, so a pixel right on them may be hit twice, never missed.
                    assert!(hits >= u32::from(inside && margin > 1e-9), "round {round}, pixel ({x}, {y})");
                } else if margin > 1e-9 {
                    assert_eq!(hits, u32::from(inside), "round {round}, pixel ({x}, {y})");
                } else {
                    assert!(hits <= 1, "round {round}, pixel ({x}, {y})");
                }
            }
        }
        assert!(checked > 230, "{checked}");
    }

    #[test]
    fn later_triangles_win() {
        // The result has to be that of painting the triangles one by one in order.
        let mut rng = Rng(99);
        for _ in 0..200 {
            let (w, h) = (1 + rng.below(150) as usize, 1 + rng.below(40) as usize);
            let count = 1 + rng.below(40);
            let verts: Vec<[f32; 3]> = (0..count * 3)
                .map(|_| [rng.unit() * 200.0 - 25.0, rng.unit() * 60.0 - 10.0, rng.unit()].map(|v| v as f32))
                .collect();
            let tris: Vec<[u32; 3]> = (0..count as u32).map(|k| [3 * k, 3 * k + 1, 3 * k + 2]).collect();
            let mesh = grey(&verts, &tris);
            let whole = Picture::new(&mesh, IDENTITY, 0, 0, w, h);
            let mut reference = Picture { w, n: 1, out: vec![-1.0; w * h], mask: vec![0; w * h] };
            for k in 0..mesh.tris.len() {
                rasterize(&only(&mesh, k), IDENTITY, 0, 0, w, h, &mut reference.out, &mut reference.mask);
            }
            assert_eq!(whole.mask, reference.mask);
            // A run may start at another pixel, so the last bits of the colour can differ.
            assert!(whole.out.iter().zip(&reference.out).all(|(a, b)| (a - b).abs() < 1e-5));

            // Two tiles give the same picture as the whole.
            let cut = w / 3;
            let left = Picture::new(&mesh, IDENTITY, 0, 0, cut, h);
            let right = Picture::new(&mesh, IDENTITY, cut as i32, 0, w - cut, h);
            for y in 0..h {
                for x in 0..w {
                    let tile = if x < cut { left.at(x, y) } else { right.at(x - cut, y) };
                    assert_eq!(tile.is_some(), whole.at(x, y).is_some());
                    if let (Some(a), Some(b)) = (tile, whole.at(x, y)) {
                        assert!((a[0] - b[0]).abs() < 1e-5);
                    }
                }
            }
        }
    }

    #[test]
    fn slivers_stay_in_range() {
        let mut rng = Rng(5);
        for _ in 0..20000 {
            let (x, y) = (rng.unit() * 20.0, rng.unit() * 20.0);
            let tiny = 1e-6 * rng.unit();
            let verts = [[x, y, 0.2], [20.0 - x, 20.0 - y, 0.7], [x + tiny, y - tiny, 0.5]];
            let mesh = grey(&verts.map(|v| v.map(|c| c as f32)), &[[0, 1, 2]]);
            let p = Picture::new(&mesh, IDENTITY, 0, 0, 20, 20);
            for (v, m) in p.out.iter().zip(&p.mask) {
                assert!(*m == 0 || (0.2..=0.7).contains(v), "{v}");
            }
        }
    }

    #[test]
    fn hostile_coordinates_and_indices() {
        let good = [[0.0, 0.0, 0.5], [30.0, 0.0, 0.5], [0.0, 30.0, 0.5]];
        let reference = Picture::new(&grey(&good, &[[0, 1, 2]]), IDENTITY, 0, 0, 20, 20).painted();
        assert!(reference > 100);
        for bad in [1e30, -1e30, f32::MAX, f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
            for k in 0..6 {
                let mut verts = good.to_vec();
                verts.extend(good);
                verts[3 + k / 2][k % 2] = bad;
                let mesh = grey(&verts, &[[0, 1, 2], [3, 4, 5], [0, 1, 6], [u32::MAX, 0, 1]]);
                let p = Picture::new(&mesh, IDENTITY, 0, 0, 20, 20);
                assert_eq!(p.painted(), reference);
                assert!(p.out.iter().all(|&v| v == 0.5 || v == -1.0));
            }
            let mut m = IDENTITY;
            m[4] = bad;
            assert_eq!(Picture::new(&grey(&good, &[[0, 1, 2]]), m, 0, 0, 20, 20).painted(), 0);
            // A colour that is not a number is the caller's problem, but not a panic.
            let mut verts = good;
            verts[1][2] = bad;
            Picture::new(&grey(&verts, &[[0, 1, 2]]), IDENTITY, 0, 0, 20, 20);
        }
        // Large but usable coordinates, and canvases at the ends of the integer range.
        let far = grey(&[[-1e9, -1e9, 0.0], [3e9, -1e9, 0.0], [-1e9, 3e9, 0.0]], &[[0, 1, 2]]);
        assert_eq!(Picture::new(&far, IDENTITY, 0, 0, 33, 20).painted(), 33 * 20);
        assert_eq!(Picture::new(&far, IDENTITY, i32::MAX, 0, 9, 9).painted(), 0);
        assert_eq!(Picture::new(&far, IDENTITY, i32::MIN, i32::MIN, 9, 9).painted(), 0);
    }

    #[test]
    fn buffers_that_do_not_match() {
        let mesh = grey(&[[-99.0, -99.0, 0.5], [500.0, -99.0, 0.5], [-99.0, 500.0, 0.5]], &[[0, 1, 2]]);
        let (mut out, mut mask) = (vec![0.0; 35], vec![7; 100]);
        rasterize(&mesh, IDENTITY, 0, 0, 10, 10, &mut out, &mut mask);
        // Three whole rows fit in `out`.
        assert!(mask[..30].iter().all(|&m| m == 1) && mask[30..].iter().all(|&m| m == 7));
        let (mut out, mut mask) = (vec![0.0; 100], vec![7; 9]);
        rasterize(&mesh, IDENTITY, 0, 0, 10, 10, &mut out, &mut mask);
        assert!(mask.iter().all(|&m| m == 7));
        rasterize(&mesh, IDENTITY, 0, 0, usize::MAX, usize::MAX, &mut out, &mut mask);
        rasterize(&mesh, IDENTITY, 0, 0, 0, 5, &mut out, &mut mask);
        rasterize(&mesh, IDENTITY, 0, 0, 5, 0, &mut [], &mut []);
        for ncomp in [0, usize::MAX, usize::MAX - 2] {
            rasterize(&Mesh { ncomp, ..mesh.clone() }, IDENTITY, 0, 0, 3, 3, &mut out, &mut mask);
        }
        let ragged = Mesh { verts: mesh.verts[..8].to_vec(), ..mesh.clone() };
        rasterize(&ragged, IDENTITY, 0, 0, 3, 3, &mut out, &mut mask);
        assert!(mask.iter().all(|&m| m == 7));
    }

    #[test]
    fn lattices_and_pieces_of_them() {
        // A lattice paints what its triangles, written out, paint; and so do the pieces of either.
        let mut rng = Rng(77);
        for round in 0..150 {
            let (w, h) = (1 + rng.below(90) as usize, 1 + rng.below(70) as usize);
            let (across, down) = (2 + rng.below(80) as usize, 2 + rng.below(30) as usize);
            // Up to folded over itself, some vertices nowhere, and the last row not whole.
            let fold = [0.1, 1.0, 6.0][round % 3];
            let mut verts = Vec::new();
            for k in 0..(across * down).saturating_sub(rng.below(across as u64) as usize) {
                let (x, y) = ((k % across) as f64 / (across - 1) as f64, (k / across) as f64 / (down - 1) as f64);
                let wave = |a: f64, b: f64| fold * 10.0 * (a * 7.0 + b * 3.0).sin();
                let x = if rng.below(300) == 0 { f64::NAN } else { x * w as f64 * 1.2 - 5.0 + wave(x, y) };
                verts.extend([x as f32, (y * h as f64 * 1.2 - 5.0 + wave(y, x)) as f32, rng.unit() as f32]);
            }
            let lattice = Mesh { ncomp: 1, verts, tris: Vec::new(), per_row: across };
            let loose = Mesh { tris: triangles(&lattice), per_row: 0, ..lattice.clone() };
            let whole = Picture::new(&loose, IDENTITY, 0, 0, w, h);
            let same = Picture::new(&lattice, IDENTITY, 0, 0, w, h);
            assert_eq!(whole.mask, same.mask);
            assert!(whole.out.iter().zip(&same.out).all(|(a, b)| (a - b).abs() < 1e-5));
            for mesh in [&loose, &lattice] {
                let placed = Placed::new(&in_order, mesh, IDENTITY);
                let mut bands = Picture { w, n: 1, out: vec![-1.0; w * h], mask: vec![0; w * h] };
                let rows = 1 + rng.below(9) as usize;
                for (i, (out, mask)) in bands.out.chunks_mut(rows * w).zip(bands.mask.chunks_mut(rows * w)).enumerate() {
                    placed.rasterize(0, (i * rows) as i32, w, out.len() / w, out, mask);
                }
                assert_eq!(whole.mask, bands.mask);
                assert_eq!(same.out, bands.out);
                if let Some([x0, y0, x1, y1]) = placed.extent() {
                    let inside = |i: usize| (x0..=x1).contains(&((i % w) as f64 + 0.5)) && (y0..=y1).contains(&((i / w) as f64 + 0.5));
                    assert!(whole.mask.iter().enumerate().all(|(i, &m)| m == 0 || inside(i)));
                } else {
                    assert_eq!(whole.painted(), 0);
                }
            }
        }
    }

    #[test]
    fn overdraw_is_cheap() {
        // Without the painted-pixel bookkeeping this would write 4e12 floats.
        let verts = [[-10.0, -10.0, 0.0], [9000.0, -10.0, 0.5], [-10.0, 9000.0, 1.0]];
        let mesh = grey(&verts, &vec![[0, 1, 2]; 1_000_000]);
        assert_eq!(Picture::new(&mesh, IDENTITY, 0, 0, 2000, 2000).painted(), 4_000_000);
    }

    #[test]
    fn pieces_do_not_multiply_the_work() {
        // Slanted, so there is always room in the box around them, and one below that would fill it.
        let verts = [[0.0, 0.0, 0.5], [9.0, 0.0, 0.5], [9.0, 16.0, 0.5], [-9.0, -9.0, 1.0], [90.0, -9.0, 1.0], [-9.0, 90.0, 1.0]];
        let below = |count: usize| {
            let mut tris = vec![[0, 1, 2]; count];
            tris[0] = [3, 4, 5];
            let mesh = grey(&verts, &tris);
            let mut p = Picture { w: 9, n: 1, out: vec![0.0; 9 * 16], mask: vec![0; 9 * 16] };
            Placed::new(&in_order, &mesh, IDENTITY).rasterize(0, 0, 9, 16, &mut p.out, &mut p.mask);
            p.out.contains(&1.0)
        };
        assert!(below(100_000));
        assert!(!below(1_000_000));
    }
}
