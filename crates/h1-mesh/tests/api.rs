//! Tests through the public API: the four mesh shadings of the conformance suite, and garbage.

use h1_mesh::{Error, Limits, Mesh, MeshParams, decode, rasterize};

const SIDE: usize = 200;

/// A 200 x 200 pt page at one pixel per point, with the origin at the bottom.
const PAGE: [f32; 6] = [1.0, 0.0, 0.0, -1.0, 0.0, SIDE as f32];

/// The parameters that the generator of the suite gives to its four shadings.
fn params(shading_type: u8) -> MeshParams {
    MeshParams {
        shading_type,
        bits_per_coordinate: 16,
        bits_per_component: 8,
        bits_per_flag: 8,
        vertices_per_row: 2,
        decode: vec![0.0, 200.0, 0.0, 200.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
        ncomp: 3,
    }
}

/// Two 16-bit integers for a point of the page, given in thirds of its side.
fn point(x: u32, y: u32) -> [u8; 4] {
    let ([a, b], [c, d]) = ((21845 * x as u16).to_be_bytes(), (21845 * y as u16).to_be_bytes());
    [a, b, c, d]
}

/// Paints the mesh on the page and checks that all of it has the expected colour.
fn check_flat_page(kind: u8, data: &[u8], rgb: [u8; 3]) {
    for scale in [1usize, 3] {
        let m = PAGE.map(|v| v * scale as f32);
        let mesh = decode(&params(kind), data, m, &Limits::default()).unwrap();
        let side = SIDE * scale;
        let (mut out, mut mask) = (vec![0.0; side * side * 3], vec![0; side * side]);
        rasterize(&mesh, m, 0, 0, side, side, &mut out, &mut mask);
        assert!(mask.iter().all(|&m| m == 1), "type {kind}: unpainted pixels");
        let centre = (side / 2 * side + side / 2) * 3;
        let bytes = |p: &[f32]| [p[0], p[1], p[2]].map(|v| (v * 255.0).round() as u8);
        assert_eq!(bytes(&out[centre..centre + 3]), rgb, "type {kind}: centre");
        assert!(out.as_chunks::<3>().0.iter().all(|p| bytes(p) == rgb), "type {kind}: whole page");
    }
}

#[test]
fn suite_type4() {
    let rgb = [59, 224, 110];
    let mut data = Vec::new();
    for (x, y) in [(0, 0), (3, 0), (3, 3), (0, 0), (3, 3), (0, 3)] {
        data.push(0);
        data.extend(point(x, y));
        data.extend(rgb);
    }
    assert_eq!(data.len(), 48);
    check_flat_page(4, &data, rgb);
}

#[test]
fn suite_type5() {
    let rgb = [206, 169, 71];
    let mut data = Vec::new();
    for (x, y) in [(0, 0), (3, 0), (0, 3), (3, 3)] {
        data.extend(point(x, y));
        data.extend(rgb);
    }
    assert_eq!(data.len(), 28);
    check_flat_page(5, &data, rgb);
}

const BOUNDARY: [(u32, u32); 12] =
    [(0, 0), (0, 1), (0, 2), (0, 3), (1, 3), (2, 3), (3, 3), (3, 2), (3, 1), (3, 0), (2, 0), (1, 0)];
const INNER: [(u32, u32); 4] = [(1, 1), (1, 2), (2, 2), (2, 1)];

#[test]
fn suite_type6() {
    let rgb = [198, 72, 222];
    let mut data = vec![0];
    data.extend(BOUNDARY.iter().flat_map(|&(x, y)| point(x, y)));
    data.extend(rgb.repeat(4));
    assert_eq!(data.len(), 61);
    check_flat_page(6, &data, rgb);
}

#[test]
fn suite_type7() {
    let rgb = [135, 95, 230];
    let mut data = vec![0];
    data.extend(BOUNDARY.iter().chain(&INNER).flat_map(|&(x, y)| point(x, y)));
    data.extend(rgb.repeat(4));
    assert_eq!(data.len(), 77);
    check_flat_page(7, &data, rgb);
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 16) as usize % n
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

fn check_mesh(mesh: &Mesh, params: &MeshParams, limits: &Limits) {
    let stride = params.ncomp + 2;
    assert_eq!(mesh.ncomp, params.ncomp);
    assert!(mesh.tris.len() <= limits.max_triangles);
    assert_eq!(mesh.verts.len() % stride, 0);
    let count = mesh.verts.len() / stride;
    assert!(mesh.tris.iter().flatten().all(|&i| (i as usize) < count));
    for v in mesh.verts.chunks_exact(stride) {
        for (c, range) in v[2..].iter().zip(params.decode[4..].as_chunks::<2>().0) {
            // Interpolated corner values may be off by a rounding error.
            let (low, high) = (range[0].min(range[1]), range[0].max(range[1]));
            let slack = (high - low) * 1e-6;
            assert!((low - slack..=high + slack).contains(c), "{c} not in {low}..{high}");
        }
    }
}

#[test]
fn garbage() {
    let mut rng = Rng(0xDEAD_BEEF);
    let extremes =
        [0.0, 1.0, -1.0, 255.0, 1e-30, 1e30, -1e30, 3e38, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 7.5];
    let (mut decoded, mut painted) = (0, 0);
    for round in 0..30_000 {
        let ncomp = if round % 50 == 0 { rng.below(40) } else { rng.pick(&[1, 3, 4]) };
        let wild = round % 3 == 0;
        let mut number = |ordinary: f32| match (wild, rng.below(12)) {
            (true, 0..3) => rng.pick(&extremes),
            _ => ordinary + rng.below(100) as f32 * 0.37,
        };
        let mut intervals = vec![number(-20.0), number(40.0), number(-20.0), number(40.0)];
        for _ in 0..ncomp {
            intervals.extend([number(0.0), number(1.0)]);
        }
        let mut matrix =
            [number(5.0), number(-20.0), number(-20.0), number(5.0), number(-10.0), number(-10.0)];
        matrix[..4].iter_mut().for_each(|v| *v *= 0.05);
        intervals.truncate(if wild { rng.below(200) } else { usize::MAX });
        let params = MeshParams {
            shading_type: if wild { rng.below(10) as u8 } else { 4 + rng.below(4) as u8 },
            bits_per_coordinate: if wild {
                rng.below(40) as u8
            } else {
                rng.pick(&[1, 2, 4, 8, 12, 16, 24, 32])
            },
            bits_per_component: if wild { rng.next() as u8 } else { rng.pick(&[1, 2, 4, 8, 12, 16]) },
            bits_per_flag: rng.pick(&[2, 4, 8]),
            vertices_per_row: if wild { rng.next() as u32 } else { 2 + rng.below(5) as u32 },
            decode: intervals,
            ncomp,
        };
        let data: Vec<u8> = (0..rng.below(400)).map(|_| (rng.next() >> 24) as u8).collect();
        let limits = Limits { max_triangles: rng.pick(&[0, 1, 10, 1000, 20_000]) };
        match decode(&params, &data, matrix, &limits) {
            Ok(mesh) => {
                decoded += 1;
                check_mesh(&mesh, &params, &limits);
                let (w, h) = (rng.below(90), rng.below(40));
                let (mut out, mut mask) = (vec![0.0; w * h * ncomp], vec![0; w * h]);
                rasterize(&mesh, matrix, -15, -15, w, h, &mut out, &mut mask);
                painted += usize::from(mask.contains(&1));
                assert!(out.iter().all(|v| v.is_finite()));
            }
            Err(e) => assert!(wild || matches!(e, Error::Components(_)), "{e}"),
        }
    }
    assert!(decoded > 15_000 && painted > 3_000, "{decoded} decoded, {painted} painted");
}

#[test]
fn limits_of_the_format() {
    // The smallest possible records with the largest output each, under the default limits.
    let mut params = MeshParams {
        shading_type: 6,
        bits_per_coordinate: 1,
        bits_per_component: 1,
        bits_per_flag: 2,
        vertices_per_row: 2,
        decode: [0.0, 1e6].repeat(34),
        ncomp: 32,
    };
    let data: Vec<u8> = (0..3_000_000u32).map(|k| (k.wrapping_mul(0x9E37_79B9) >> 24) as u8).collect();
    for kind in [4, 5, 6, 7] {
        params.shading_type = kind;
        let mesh = decode(&params, &data, PAGE, &Limits::default()).unwrap();
        check_mesh(&mesh, &params, &Limits::default());
        assert!(mesh.verts.len() <= h1_mesh::MAX_VERTEX_FLOATS);
        assert!(!mesh.tris.is_empty());
    }
}
