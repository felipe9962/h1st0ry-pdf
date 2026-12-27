//! Pieces of a page at any scale: what a viewer shows when the whole page would be too many pixels.

use std::time::Instant;

use h1_core::doc::PageInfo;
use h1_core::error::{Error, Result};
use h1_core::geom::{IRect, Matrix, Rect};

use crate::page::{Pass, Rendered, Renderer, fit};

/// Largest side of the page a region can be cut from.
pub const MAX_REGION_SIDE: u32 = 1 << 18;
/// Pixels of one region at most.
pub const MAX_REGION_PIXELS: usize = 64 << 20;

/// How a page sits in its view: the box that shows, turned by /Rotate, from the top left corner.
/// [`Renderer::render`] places pages the same way.
#[derive(Clone, Copy, Debug)]
pub struct PageFrame {
    bx: Rect,
    rotate: i32,
    unit: f64,
}

impl PageFrame {
    pub fn of(page: &PageInfo) -> PageFrame {
        let good = |r: &Rect| !r.is_empty() && r.width() > 0.0 && r.height() > 0.0;
        let mut bx = page.crop_box.intersect(&page.media_box);
        if !good(&bx) {
            bx = page.media_box;
        }
        if !good(&bx) || !bx.width().is_finite() || !bx.height().is_finite() {
            bx = Rect::new(0.0, 0.0, 612.0, 792.0);
        }
        let unit = if page.user_unit.is_finite() && page.user_unit > 0.0 { page.user_unit } else { 1.0 };
        PageFrame { bx, rotate: page.rotate, unit }
    }

    fn turned(&self) -> [f64; 2] {
        let (w, h) = (self.bx.width(), self.bx.height());
        if matches!(self.rotate, 90 | 270) { [h, w] } else { [w, h] }
    }

    /// Size of the view in points, /UserUnit applied: `Rendered::pt`.
    pub fn size(&self) -> [f64; 2] {
        self.turned().map(|v| v * self.unit)
    }

    /// Pixels of the view when its longest side takes `side` of them.
    pub fn pixels(&self, side: u32) -> (usize, usize) {
        let [w, h] = self.turned();
        fit(w, h, side)
    }

    /// User space to view space in points, y down.
    pub fn view_matrix(&self) -> Matrix {
        self.matrix(self.unit)
    }

    /// User space to the pixels of a view `side` pixels long.
    pub fn pixel_matrix(&self, side: u32) -> Matrix {
        let [w, h] = self.turned();
        self.matrix(f64::from(side) / w.max(h))
    }

    fn matrix(&self, k: f64) -> Matrix {
        let bx = &self.bx;
        match self.rotate {
            90 => Matrix::new(0.0, k, k, 0.0, -bx.y0 * k, -bx.x0 * k),
            180 => Matrix::new(-k, 0.0, 0.0, k, bx.x1 * k, -bx.y0 * k),
            270 => Matrix::new(0.0, -k, -k, 0.0, bx.y1 * k, bx.x1 * k),
            _ => Matrix::new(k, 0.0, 0.0, -k, -bx.x0 * k, bx.y1 * k),
        }
    }
}

impl Renderer {
    /// Draws the pixels `rect` of page `index` as [`Renderer::render`] would with this `side`.
    ///
    /// The part of `rect` outside the page is cut off; the image covers what is left.
    pub fn render_region(&mut self, index: usize, side: u32, rect: IRect, deadline: Option<Instant>) -> Result<Rendered> {
        if side == 0 || side > MAX_REGION_SIDE {
            return Err(Error::new("image side out of range"));
        }
        crate::clip::new_page();
        let page = self.doc.page(index)?;
        let frame = PageFrame::of(&page);
        let (w, h) = frame.pixels(side);
        let r = rect.intersect(&IRect { x0: 0, y0: 0, x1: w as i32, y1: h as i32 });
        if r.is_empty() {
            return Err(Error::new("region outside the page"));
        }
        let (rw, rh) = (r.width() as usize, r.height() as usize);
        if rw.saturating_mul(rh) > MAX_REGION_PIXELS {
            return Err(Error::new("region too large"));
        }
        // Whole pixels, so everything lands on the same fractions of a pixel as in the full page.
        let ctm = frame.pixel_matrix(side).then(&Matrix::translate(-f64::from(r.x0), -f64::from(r.y0)));
        let (partial, canvas) = self.draw(&page, rw, rh, ctm, 1.0, None, deadline, Pass::Plain);
        let painted = canvas.into_rgb8_of(1);
        Ok(Rendered { width: rw, height: rh, rgb: painted.rgb, pt: frame.size(), partial: partial || painted.late, met: 0, work: 0, fine: false })
    }
}
