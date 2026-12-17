//! HTML #drawing-model steps 4–7 and Filter Effects 1 §§9, 10, 12.
//! Device pixels are premultiplied f32 throughout the filter chain. CSS
//! functions operate in sRGB. Shadows use the alpha of the filtered image
//! and the context's shadow color, and are a *separate* composite.
//!
//! Pull just the samples needed for a tile, even when the shadow's source
//! is far outside the canvas. SVG reference boxes cover the canvas and are
//! evaluated once per drawing operation, never once per tile.

use super::bitmap::{Format, Pixel, premultiply};
use super::composite::Op;
use super::{MAX_BITMAP_BYTES, Rect, sk};
use crate::canvas_filter::{MAX_SIGMA, Region, Resolved, blur_margin, svg_filter};
use crate::canvas_shadow::Shadow;
use crate::render::filter_graph::{FilterImage, PixelSpace, apply_filters, paint_color};
use crate::render::{Affine2d, CssFilter};

const MAX_SAMPLES: usize = MAX_BITMAP_BYTES / size_of::<Pixel>();
const SPACE: PixelSpace = PixelSpace {
    to_pixel: Affine2d::IDENTITY,
};

type Source<'a> = dyn Fn(Region) -> Option<Vec<Pixel>> + 'a;

pub(super) struct Effects<'a> {
    source: &'a Source<'a>,
    bounds: Rect,
    format: Format,
    steps: &'a [Resolved],
    reference: Option<(Region, FilterImage)>,
    srgb: bool,
}

fn image(region: Region, data: Vec<Pixel>) -> FilterImage {
    FilterImage {
        width: region.width as usize,
        height: region.height as usize,
        data,
    }
}

fn empty(region: Region) -> FilterImage {
    FilterImage::new(region.width as usize, region.height as usize)
}

fn size(region: Region) -> Option<usize> {
    (region.width as usize)
        .checked_mul(region.height as usize)
        .filter(|&n| n <= MAX_SAMPLES)
}

/// Copy a rectangle with transparent padding. Input and output share
/// their device origin, except for the requested source offset (x, y).
fn crop(input: &FilterImage, r: Region, x: i64, y: i64) -> FilterImage {
    let mut out = empty(r);
    let x0 = x.saturating_neg().max(0) as usize;
    let x1 = (input.width as i64)
        .saturating_sub(x)
        .clamp(0, out.width as i64) as usize;
    if x0 >= x1 {
        return out;
    }
    for (j, row) in out.data.chunks_exact_mut(out.width).enumerate() {
        let line = y.saturating_add(j as i64);
        if (0..input.height as i64).contains(&line) {
            let start = line as usize * input.width + (x + x0 as i64) as usize;
            row[x0..x1].copy_from_slice(&input.data[start..start + x1 - x0]);
        }
    }
    out
}

impl<'a> Effects<'a> {
    pub fn new(
        source: &'a Source<'a>,
        bounds: Rect,
        format: Format,
        steps: &'a [Resolved],
        canvas: Region,
    ) -> Option<Self> {
        let mut effects = Self {
            source,
            bounds,
            format,
            steps,
            reference: None,
            srgb: !steps.is_empty(),
        };
        // SVG primitive coordinate systems and percentage reference boxes
        // refer to the whole canvas, including when mixed with CSS functions.
        for (index, step) in steps.iter().enumerate() {
            if matches!(step, Resolved::Function(f) if !matches!(f, CssFilter::Graph(_))) {
                continue;
            }
            let count = effects.steps.len() - (steps.len() - index);
            // Filter Effects 1 #FilterRegion clips the intermediate
            // primitives, not the canvas edge. A later offset can bring
            // pixels back into view. Keep the device origin of the result
            // so subsequent references and shadows read the right samples.
            let region = match step {
                Resolved::Function(CssFilter::Graph(graph)) => {
                    let r = graph.region;
                    let (x, y) = (f64::from(r.x), f64::from(r.y));
                    Region::covering(Rect::new(
                        x,
                        y,
                        x + f64::from(r.width),
                        y + f64::from(r.height),
                    ))
                    .filter(|r| r.width > 0 && r.height > 0 && size(*r).is_some())
                    .unwrap_or(canvas)
                }
                _ => canvas,
            };
            let mut input = effects.eval(&effects.steps[..count], region, &mut Budget::new())?;
            match step {
                Resolved::Function(f) => apply_filters(
                    &mut input,
                    std::slice::from_ref(f),
                    &PixelSpace {
                        to_pixel: Affine2d::translate(-(region.x as f32), -(region.y as f32)),
                    },
                    Default::default(),
                ),
                Resolved::Svg { markup, id } => {
                    let bytes = input.to_premultiplied_rgba8();
                    let pix = sk::Pixmap::from_vec(
                        bytes,
                        sk::IntSize::from_wh(canvas.width, canvas.height)?,
                    )?;
                    if let Some(filtered) = svg_filter(&pix, markup, id) {
                        input = FilterImage::from_premultiplied_rgba8(
                            input.width,
                            input.height,
                            filtered.data(),
                        );
                    }
                }
            }
            effects.reference = Some((region, input));
            effects.steps = &steps[index + 1..];
        }
        Some(effects)
    }

    pub fn draw(&self, r: Region) -> Option<Vec<Pixel>> {
        if !self.srgb {
            return (self.source)(r);
        }
        let mut result = self.eval(self.steps, r, &mut Budget::new())?;
        if self.format.space != 0 {
            for pixel in &mut result.data {
                *pixel = self.format.premul_from(0, *pixel);
            }
        }
        Some(result.data)
    }

    pub fn shadow(&self, r: Region, shadow: &Shadow) -> Option<Vec<Pixel>> {
        self.tint(
            self.steps,
            r,
            shadow.offset,
            (shadow.blur * 0.5).min(64.) as f32,
            shadow.color,
            &mut Budget::new(),
        )
        .map(|image| image.data)
    }

    fn eval(&self, steps: &[Resolved], r: Region, budget: &mut Budget) -> Option<FilterImage> {
        let count = size(r)?;
        let Some((step, rest)) = steps.split_last() else {
            budget.allocate(count)?;
            if let Some((origin, input)) = &self.reference {
                return Some(crop(
                    input,
                    r,
                    r.x.saturating_sub(origin.x),
                    r.y.saturating_sub(origin.y),
                ));
            }
            if !r.intersects(self.bounds) {
                return Some(empty(r));
            }
            let mut layer = image(r, (self.source)(r)?);
            if self.srgb && self.format.space != 0 {
                for pixel in &mut layer.data {
                    *pixel = Format::default().premul_from(self.format.space, *pixel);
                }
            }
            return Some(layer);
        };
        if steps.len() > 128 {
            return None;
        }
        match step {
            Resolved::Function(f @ CssFilter::ColorMatrix(_)) => {
                let mut layer = self.eval(rest, r, budget)?;
                apply_filters(
                    &mut layer,
                    std::slice::from_ref(f),
                    &SPACE,
                    Default::default(),
                );
                Some(layer)
            }
            Resolved::Function(CssFilter::Blur(sigma)) => {
                let sigma = sigma.clamp(0., MAX_SIGMA);
                if sigma < 0.01 {
                    return self.eval(rest, r, budget);
                }
                let margin = blur_margin(sigma);
                let mut layer = self.eval(rest, r.inflate(margin), budget)?;
                layer.blur_padded(sigma);
                budget.allocate(count)?;
                Some(crop(&layer, r, margin.into(), margin.into()))
            }
            Resolved::Function(CssFilter::DropShadow {
                dx,
                dy,
                std_deviation,
                color,
            }) => {
                let mut layer = self.eval(rest, r, budget)?;
                let shadow = self.tint(
                    rest,
                    r,
                    [(*dx).into(), (*dy).into()],
                    std_deviation.clamp(0., MAX_SIGMA),
                    paint_color(*color),
                    budget,
                )?;
                let op = Op::from(sk::BlendMode::SourceOver);
                for (pixel, under) in layer.data.iter_mut().zip(shadow.data) {
                    *pixel = op.composite(*pixel, under);
                }
                Some(layer)
            }
            // Reference steps were consumed by new().
            _ => self.eval(rest, r, budget),
        }
    }

    fn tint(
        &self,
        steps: &[Resolved],
        r: Region,
        [dx, dy]: [f64; 2],
        sigma: f32,
        color: Pixel,
        budget: &mut Budget,
    ) -> Option<FilterImage> {
        budget.allocate(size(r)?)?;
        let mut out = empty(r);
        if color[3] == 0. || dx.abs() > 1.0e15 || dy.abs() > 1.0e15 {
            return Some(out);
        }
        let margin = blur_margin(sigma);
        let area = Region::new(
            r.x.saturating_sub(dx.ceil() as i64),
            r.y.saturating_sub(dy.ceil() as i64),
            r.width.checked_add(1)?,
            r.height.checked_add(1)?,
        )
        .inflate(margin);
        if steps.is_empty() && self.reference.is_none() && !area.intersects(self.bounds) {
            return Some(out);
        }
        let mut layer = self.eval(steps, area, budget)?;
        layer.blur_padded(sigma);
        let tint = premultiply(color);
        let (tx, ty) = ((dx.ceil() - dx) as f32, (dy.ceil() - dy) as f32);
        let alpha = |p: usize| layer.data[p][3] * (1. - tx) + layer.data[p + 1][3] * tx;
        for (j, row) in out.data.chunks_exact_mut(out.width).enumerate() {
            let start = (j + margin as usize) * layer.width + margin as usize;
            for (i, pixel) in row.iter_mut().enumerate() {
                let coverage = alpha(start + i) * (1. - ty) + alpha(start + i + layer.width) * ty;
                *pixel = tint.map(|c| c * coverage);
            }
        }
        Some(out)
    }
}

/// Limit cumulative tile work as well as individual allocations: successive
/// offset shadows could otherwise double the number of input requests.
struct Budget(usize);
impl Budget {
    fn new() -> Self {
        Self(MAX_SAMPLES)
    }
    fn allocate(&mut self, pixels: usize) -> Option<()> {
        self.0 = self.0.checked_sub(pixels)?;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::Canvas;
    use crate::render::PaintColor;

    fn canvas(space: u8) -> Canvas {
        let mut canvas = Canvas::new(0, 0, true).unwrap();
        canvas.format = Format::new(space, true);
        canvas.resize(512, 8).unwrap();
        canvas
    }

    #[test]
    fn canvas_float_filters_before_shadow_across_tile_and_canvas_boundaries() {
        let mut c = canvas(2);
        c.state.shadow.color = [1.5, 0., 0., 0.5];
        c.state.shadow.offset = [257.5, 0.];
        c.state.alpha = 0.5;
        c.filter_chain = Some(crate::canvas_filter::Chain {
            steps: vec![Resolved::Function(CssFilter::ColorMatrix([
                1., 0., 0., 0., 0., 0., 1., 0., 0., 0., 0., 0., 1., 0., 0., 0., 0., 0., 0.5, 0.,
            ]))],
            sensitive: false,
        });
        c.rectangle("fillRect", &[-2., 0., 1., 1.]);
        let b = c.bitmap.as_ref().unwrap();
        for i in [255, 256] {
            assert_eq!(b.at(i), [0.09375, 0., 0., 0.0625]);
        }
        assert_eq!(b.at(254), [0.; 4]);
        assert_eq!(b.at(257), [0.; 4]);
        c.rectangle("clearRect", &[255., 0., 1., 1.]);
        let b = c.bitmap.as_ref().unwrap();
        assert_eq!(b.at(255), [0.; 4]);
        assert_eq!(b.at(256), [0.09375, 0., 0., 0.0625]);
    }

    #[test]
    fn canvas_float_blur_is_seamless_and_drop_shadow_respects_working_space() {
        let mut c = canvas(1);
        c.state.fill = [0.25, 0., 0., 1.];
        c.filter_chain = Some(crate::canvas_filter::Chain {
            steps: vec![
                Resolved::Function(CssFilter::DropShadow {
                    dx: 10.,
                    dy: 0.,
                    std_deviation: 0.,
                    color: PaintColor::Rgba(0, 128, 0, 255),
                }),
                Resolved::Function(CssFilter::Blur(0.75)),
            ],
            sensitive: false,
        });
        c.rectangle("fillRect", &[255., 3., 2., 2.]);
        let b = c.bitmap.as_ref().unwrap();
        for i in 0..3 {
            assert_eq!(b.at(3 * 512 + 255 - i)[0], b.at(3 * 512 + 256 + i)[0]);
        }
        let [r, _, _, a] = b.at(3 * 512 + 255);
        assert!((r / a - 0.25).abs() < 0.001 && a > 0.45 && a < 0.9);
        let [_, g, _, a] = b.at(3 * 512 + 265);
        assert!((g / a - 0.21586).abs() < 0.001);
        c.state.shadow.color = [1.; 4];
        c.state.shadow.blur = 10.;
        c.state.shadow.offset = [-1e40, 1e40];
        c.rectangle("fillRect", &[0., 0., 1., 1.]);
        assert!(c.bitmap.as_ref().unwrap().at(0)[3] > 0.);
    }
}
