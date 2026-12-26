//! Geometry primitives. Everything is f64: pages can be 381 km wide and zoomed 10^20 times.

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    #[inline]
    pub const fn new(x: f64, y: f64) -> Point {
        Point { x, y }
    }
}

/// Affine transform in the PDF convention: `[x' y' 1] = [x y 1] × M`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matrix {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Matrix {
    pub const IDENTITY: Matrix = Matrix { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: 0.0, f: 0.0 };

    #[inline]
    pub const fn new(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Matrix {
        Matrix { a, b, c, d, e, f }
    }

    #[inline]
    pub const fn translate(tx: f64, ty: f64) -> Matrix {
        Matrix::new(1.0, 0.0, 0.0, 1.0, tx, ty)
    }

    #[inline]
    pub const fn scale(sx: f64, sy: f64) -> Matrix {
        Matrix::new(sx, 0.0, 0.0, sy, 0.0, 0.0)
    }

    pub fn from_slice(v: &[f64]) -> Option<Matrix> {
        if v.len() < 6 {
            return None;
        }
        let m = Matrix::new(v[0], v[1], v[2], v[3], v[4], v[5]);
        if m.is_finite() { Some(m) } else { None }
    }

    /// `self × other`: apply `self` first, then `other`.
    #[inline]
    pub fn then(&self, o: &Matrix) -> Matrix {
        Matrix {
            a: self.a * o.a + self.b * o.c,
            b: self.a * o.b + self.b * o.d,
            c: self.c * o.a + self.d * o.c,
            d: self.c * o.b + self.d * o.d,
            e: self.e * o.a + self.f * o.c + o.e,
            f: self.e * o.b + self.f * o.d + o.f,
        }
    }

    #[inline]
    pub fn apply(&self, x: f64, y: f64) -> Point {
        Point { x: x * self.a + y * self.c + self.e, y: x * self.b + y * self.d + self.f }
    }

    /// Transform a vector (no translation).
    #[inline]
    pub fn apply_vec(&self, x: f64, y: f64) -> Point {
        Point { x: x * self.a + y * self.c, y: x * self.b + y * self.d }
    }

    #[inline]
    pub fn det(&self) -> f64 {
        self.a * self.d - self.b * self.c
    }

    pub fn is_finite(&self) -> bool {
        self.a.is_finite()
            && self.b.is_finite()
            && self.c.is_finite()
            && self.d.is_finite()
            && self.e.is_finite()
            && self.f.is_finite()
    }

    pub fn invert(&self) -> Option<Matrix> {
        let det = self.det();
        if det == 0.0 || !det.is_finite() {
            return None;
        }
        let inv = 1.0 / det;
        if !inv.is_finite() {
            return None;
        }
        let a = self.d * inv;
        let b = -self.b * inv;
        let c = -self.c * inv;
        let d = self.a * inv;
        let e = -(self.e * a + self.f * c);
        let f = -(self.e * b + self.f * d);
        let m = Matrix { a, b, c, d, e, f };
        if m.is_finite() { Some(m) } else { None }
    }

    /// Largest singular value: how much the matrix can stretch a unit vector.
    pub fn max_scale(&self) -> f64 {
        let (a, b, c, d) = (self.a, self.b, self.c, self.d);
        let s1 = a * a + b * b + c * c + d * d;
        let s2 = ((a * a + b * b - c * c - d * d).powi(2) + 4.0 * (a * c + b * d).powi(2)).sqrt();
        ((s1 + s2) * 0.5).max(0.0).sqrt()
    }

    /// The smallest factor by which a length is scaled, in whatever direction that is.
    pub fn min_scale(&self) -> f64 {
        let (a, b, c, d) = (self.a, self.b, self.c, self.d);
        let s1 = a * a + b * b + c * c + d * d;
        let s2 = ((a * a + b * b - c * c - d * d).powi(2) + 4.0 * (a * c + b * d).powi(2)).sqrt();
        ((s1 - s2) * 0.5).max(0.0).sqrt()
    }

    /// Geometric mean scale (sqrt of |det|): the linear size factor for areas.
    pub fn mean_scale(&self) -> f64 {
        self.det().abs().sqrt()
    }

    /// True when the matrix maps axis-aligned rectangles to axis-aligned rectangles.
    pub fn is_rectilinear(&self) -> bool {
        (self.b == 0.0 && self.c == 0.0) || (self.a == 0.0 && self.d == 0.0)
    }

    pub fn transform_rect(&self, r: &Rect) -> Rect {
        let p0 = self.apply(r.x0, r.y0);
        let p1 = self.apply(r.x1, r.y0);
        let p2 = self.apply(r.x1, r.y1);
        let p3 = self.apply(r.x0, r.y1);
        Rect {
            x0: p0.x.min(p1.x).min(p2.x).min(p3.x),
            y0: p0.y.min(p1.y).min(p2.y).min(p3.y),
            x1: p0.x.max(p1.x).max(p2.x).max(p3.x),
            y1: p0.y.max(p1.y).max(p2.y).max(p3.y),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Rect {
    pub const EMPTY: Rect = Rect { x0: f64::INFINITY, y0: f64::INFINITY, x1: f64::NEG_INFINITY, y1: f64::NEG_INFINITY };
    pub const INFINITE: Rect =
        Rect { x0: f64::NEG_INFINITY, y0: f64::NEG_INFINITY, x1: f64::INFINITY, y1: f64::INFINITY };

    #[inline]
    pub const fn new(x0: f64, y0: f64, x1: f64, y1: f64) -> Rect {
        Rect { x0, y0, x1, y1 }
    }

    /// Normalised rectangle from any two opposite corners.
    pub fn from_corners(xa: f64, ya: f64, xb: f64, yb: f64) -> Rect {
        Rect { x0: xa.min(xb), y0: ya.min(yb), x1: xa.max(xb), y1: ya.max(yb) }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        // Written so that NaN bounds count as empty.
        !(self.x1 > self.x0 && self.y1 > self.y0)
    }

    #[inline]
    pub fn width(&self) -> f64 {
        self.x1 - self.x0
    }

    #[inline]
    pub fn height(&self) -> f64 {
        self.y1 - self.y0
    }

    #[inline]
    pub fn intersect(&self, o: &Rect) -> Rect {
        Rect { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) }
    }

    #[inline]
    pub fn union(&self, o: &Rect) -> Rect {
        Rect { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }

    #[inline]
    pub fn add_point(&mut self, x: f64, y: f64) {
        self.x0 = self.x0.min(x);
        self.y0 = self.y0.min(y);
        self.x1 = self.x1.max(x);
        self.y1 = self.y1.max(y);
    }

    #[inline]
    pub fn intersects(&self, o: &Rect) -> bool {
        self.x0 < o.x1 && o.x0 < self.x1 && self.y0 < o.y1 && o.y0 < self.y1
    }

    pub fn expand(&self, d: f64) -> Rect {
        Rect { x0: self.x0 - d, y0: self.y0 - d, x1: self.x1 + d, y1: self.y1 + d }
    }
}

/// Integer pixel rectangle, half-open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct IRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl IRect {
    pub const EMPTY: IRect = IRect { x0: 0, y0: 0, x1: 0, y1: 0 };

    #[inline]
    pub const fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> IRect {
        IRect { x0, y0, x1, y1 }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    #[inline]
    pub fn width(&self) -> i32 {
        (self.x1 - self.x0).max(0)
    }

    #[inline]
    pub fn height(&self) -> i32 {
        (self.y1 - self.y0).max(0)
    }

    #[inline]
    pub fn intersect(&self, o: &IRect) -> IRect {
        IRect { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) }
    }

    /// Smallest pixel rectangle containing `r`, clamped to a sane range.
    pub fn covering(r: &Rect) -> IRect {
        if r.is_empty() {
            return IRect::EMPTY;
        }
        const LIM: f64 = 1.0e9;
        IRect {
            x0: r.x0.clamp(-LIM, LIM).floor() as i32,
            y0: r.y0.clamp(-LIM, LIM).floor() as i32,
            x1: r.x1.clamp(-LIM, LIM).ceil() as i32,
            y1: r.y1.clamp(-LIM, LIM).ceil() as i32,
        }
    }

    pub fn to_rect(&self) -> Rect {
        Rect { x0: self.x0 as f64, y0: self.y0 as f64, x1: self.x1 as f64, y1: self.y1 as f64 }
    }
}
