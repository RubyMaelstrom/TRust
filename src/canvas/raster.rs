//! HTML #drawing-model: rasterize geometry independently of the pigment.
//! The coverage buffer contains no color data. Positions, paint, global
//! alpha, clipping and compositing have separate roles. Only the final
//! write to the backing store rounds the color components.
use super::bitmap::{Pixel, premultiply};
use super::brush::Brush;
use super::composite::{Op, lerp};
use super::*;
use crate::canvas_filter::{Region, Resolved};
const TILE: u32 = 256;

pub(super) struct Raster<'a> {
    buffer: &'a mut Bitmap,
    state: &'a State,
    alpha: bool,
    filters: Option<&'a [Resolved]>,
}

fn mask_paint() -> sk::Paint<'static> {
    let mut paint = sk::Paint::default();
    paint.set_color(sk::Color::WHITE);
    paint
}

impl Canvas {
    pub(super) fn use_filter_graph(&self) -> bool {
        self.filter_chain.as_ref().is_some_and(|chain| {
            self.format.space != 0
                || chain.steps.iter().any(|step| {
                    matches!(
                        step,
                        crate::canvas_filter::Resolved::Function(crate::render::CssFilter::Graph(
                            _
                        ))
                    )
                })
        })
    }

    pub(super) fn precision_source(&self, stroke: bool) -> bool {
        self.format.half
            || self.use_filter_graph()
            || self.state.patterns[usize::from(stroke)]
                .as_ref()
                .is_some_and(|p| p.image.format.space != self.format.space || p.image.format.half)
    }

    pub(super) fn raster(&mut self) -> Option<Raster<'_>> {
        Some(Raster {
            buffer: self.bitmap.as_mut()?,
            state: &self.state,
            alpha: self.alpha,
            filters: self.filter_chain.as_deref(),
        })
    }

    /// Interior tiles of an opaque integral rectangle need neither a
    /// coverage mask nor a read of the old destination.
    pub(super) fn solid_rectangle(&mut self, op: &str, rect: Rect) -> bool {
        if op == "strokeRect" || self.state.clip.is_some() {
            return false;
        }
        let clear = op == "clearRect";
        if !clear
            && (self.state.fill[3] != 1.
                || self.state.alpha != 1.
                || self.state.gradients[0].is_some()
                || self.state.patterns[0].is_some()
                || self.state.shadow.drawn()
                || self.filter_chain.is_some()
                || self.state.composite != "source-over")
        {
            return false;
        }
        let matrix = self.state.transform.as_coeffs();
        if matrix[1] != 0. || matrix[2] != 0. {
            return false;
        }
        let r = self.state.transform.transform_rect_bbox(rect.abs());
        if ![r.x0, r.x1, r.y0, r.y1].iter().all(|v| v.fract() == 0.) {
            return false;
        }
        let Some(b) = &mut self.bitmap else {
            return true;
        };
        let (x, y, w, h) = area(r, b.width(), b.height());
        if w == 0 || h == 0 {
            return true;
        }
        let mut pixel = if clear { [0.; 4] } else { self.state.fill };
        if !self.alpha {
            pixel[3] = 1.;
        }
        let mut bytes = [0; 8];
        self.format.store(&mut bytes, pixel);
        let stride = self.format.stride();
        let width = b.width() as usize;
        let data = b.data_mut();
        for row in y..y + h {
            let start = (row as usize * width + x as usize) * stride;
            let band = &mut data[start..start + w as usize * stride];
            if stride == 8 {
                band.as_chunks_mut::<8>().0.fill(bytes);
            } else {
                band.as_chunks_mut::<4>()
                    .0
                    .fill(bytes[..4].try_into().unwrap());
            }
        }
        self.invalidate_presentation();
        true
    }
}

fn area(rect: Rect, w: u32, h: u32) -> (u32, u32, u32, u32) {
    let x = (rect.x0.floor() as u32).min(w);
    let y = (rect.y0.floor() as u32).min(h);
    let dx = (rect.x1.ceil() as u32).min(w).saturating_sub(x);
    let dy = (rect.y1.ceil() as u32).min(h).saturating_sub(y);
    (x, y, dx, dy)
}

impl Raster<'_> {
    pub fn path(&mut self, path: BezPath, stroke: bool, evenodd: bool, clear: bool) {
        let mut bounds = path.bounding_box();
        let (path, transform) = if stroke {
            if self.state.transform.determinant() == 0. {
                return;
            }
            let (x, y) = stroke_reach(self.state);
            bounds = bounds.inflate(x, y);
            (self.state.transform.inverse() * path, self.state.transform)
        } else {
            (path, Affine::IDENTITY)
        };
        let Some(path) = sk_path(&path) else {
            return;
        };
        let paint = mask_paint();
        let rule = if evenodd {
            sk::FillRule::EvenOdd
        } else {
            sk::FillRule::Winding
        };
        let state = self.state;
        let brush = if clear {
            Brush::Solid([0., 0., 0., 1.])
        } else {
            Brush::from_state(state, stroke)
        };
        self.paint(bounds.inflate(1., 1.), brush, clear, |out, shift| {
            let matrix = sk_transform(shift * transform);
            if stroke {
                out.stroke_path(&path, &paint, &state.stroke, matrix, None);
            } else {
                out.fill_path(&path, &paint, rule, matrix, None);
            }
        });
    }

    pub fn image(&mut self, source: &Bitmap, transform: Affine, area: sk::Rect) {
        if transform.determinant() == 0. {
            return;
        }
        let bounds = Rect::new(
            area.left() as f64,
            area.top() as f64,
            area.right() as f64,
            area.bottom() as f64,
        );
        let brush = Brush::Image {
            source,
            inverse: transform.inverse(),
            repeat: None,
            smooth: self.state.smoothing,
        };
        let paint = mask_paint();
        self.paint(
            transform.transform_rect_bbox(bounds).inflate(1., 1.),
            brush,
            false,
            |out, shift| {
                out.fill_rect(area, &paint, sk_transform(shift * transform), None);
            },
        );
    }

    pub fn text(&mut self, text: &crate::canvas_text::PreparedText, n: &[f64], stroke: bool) {
        let Some(bounds) = Canvas::text_bounds(self.state, text, n, stroke) else {
            return;
        };
        let mut geometry = self.state.clone();
        geometry.gradients = [None, None];
        geometry.patterns = [None, None];
        geometry.alpha = 1.;
        geometry.stroke_color = [1.; 4];
        geometry.fill = [1.; 4];
        self.paint(
            bounds,
            Brush::from_state(self.state, stroke),
            false,
            |out, shift| {
                Canvas::text_source(out, &geometry, text, n, stroke, shift);
            },
        );
    }

    pub fn focus(&mut self, path: &sk::Path, pen: &sk::Stroke) {
        let rect = path.bounds();
        let bounds = Rect::new(
            rect.left() as f64,
            rect.top() as f64,
            rect.right() as f64,
            rect.bottom() as f64,
        );
        let paint = mask_paint();
        let color = self
            .buffer
            .format
            .straight_from(0, [0., 95. / 255., 204. / 255., 1.]);
        let plain = State {
            clip: self.state.clip.clone(),
            ..State::default()
        };
        let mut target = Raster {
            buffer: self.buffer,
            state: &plain,
            alpha: self.alpha,
            filters: None,
        };
        target.paint(
            bounds.inflate(3., 3.),
            Brush::Solid(premultiply(color)),
            false,
            |out, shift| {
                out.stroke_path(path, &paint, pen, sk_transform(shift), None);
            },
        );
    }

    fn paint(
        &mut self,
        bounds: Rect,
        brush: Brush<'_>,
        clear: bool,
        render: impl Fn(&mut sk::Pixmap, Affine),
    ) {
        let mode = if clear {
            sk::BlendMode::DestinationOut
        } else {
            blend(&self.state.composite).unwrap_or_default()
        };
        let op = Op::from(mode);
        let w = self.buffer.width();
        let h = self.buffer.height();
        let (x, y, width, height) = if needs_full_source(mode)
            || (self.filters.is_some() || self.state.shadow.drawn()) && !clear
        {
            (0, 0, w, h)
        } else {
            area(bounds, w, h)
        };
        let alpha = if clear { 1. } else { self.state.alpha };
        let dest = self.buffer.format;
        let source = |r: Region| -> Option<Vec<Pixel>> {
            let mut mask = sk::Pixmap::new(r.width, r.height)?;
            render(&mut mask, Affine::translate((-(r.x as f64), -(r.y as f64))));
            let mut pixels = Vec::with_capacity(mask.pixels().len());
            for (j, row) in mask.pixels().chunks_exact(r.width as usize).enumerate() {
                let py = r.y as f64 + j as f64 + 0.5;
                for (i, p) in row.iter().enumerate() {
                    let a = p.alpha();
                    if a == 0 {
                        pixels.push([0.; 4]);
                        continue;
                    }
                    let pos = Point::new(r.x as f64 + i as f64 + 0.5, py);
                    let factor = f32::from(a) / 255. * alpha;
                    pixels.push(brush.sample(pos, dest).map(|c| c * factor));
                }
            }
            Some(pixels)
        };
        let shadow = &self.state.shadow;
        let filters = if clear {
            &[][..]
        } else {
            self.filters.unwrap_or_default()
        };
        let Some(effects) =
            super::effects::Effects::new(&source, bounds, dest, filters, Region::new(0, 0, w, h))
        else {
            return;
        };
        for top in (y..y + height).step_by(TILE as usize) {
            for left in (x..x + width).step_by(TILE as usize) {
                let r = Region::new(
                    i64::from(left),
                    i64::from(top),
                    (width + x - left).min(TILE),
                    (height + y - top).min(TILE),
                );
                let Some(layer) = effects.draw(r) else {
                    return;
                };
                if !clear
                    && shadow.drawn()
                    && let Some(under) = effects.shadow(r, shadow)
                {
                    self.apply(r, &under, op);
                }
                self.apply(r, &layer, op);
            }
        }
    }

    fn apply(&mut self, r: Region, layer: &[Pixel], op: Op) {
        let clip = self.state.clip.as_ref().map(|c| c.data());
        let w = self.buffer.width() as usize;
        for (j, row) in layer.chunks_exact(r.width as usize).enumerate() {
            let start = (r.y as usize + j) * w + r.x as usize;
            for (i, &source) in row.iter().enumerate() {
                let index = start + i;
                let coverage = clip.map_or(255, |c| c[index]);
                if coverage == 0 {
                    continue;
                }
                let b = self.buffer.at(index);
                let mut out = op.composite(source, b);
                if coverage != 255 {
                    out = lerp(b, out, f32::from(coverage) / 255.);
                }
                if !self.alpha {
                    out[3] = 1.;
                }
                if !self.buffer.format.half {
                    let alpha = out[3];
                    for c in &mut out[..3] {
                        *c = c.clamp(0., alpha);
                    }
                }
                self.buffer.store(index, out);
            }
        }
    }
}
